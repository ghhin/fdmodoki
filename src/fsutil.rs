//! ファイルシステム関連のユーティリティ

use std::cmp::Ordering;
use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf, Prefix};
use std::time::SystemTime;

use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetLogicalDrives};
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows_sys::Win32::UI::Shell::StrCmpLogicalW;

pub const ATTR_READONLY: u32 = 0x1;
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_ARCHIVE: u32 = 0x20;

#[derive(Clone)]
pub struct Entry {
    pub name: OsString,
    /// 表示用（不正なサロゲートは置換）
    pub disp: String,
    /// ソート用 UTF-16 (NUL 終端)
    pub wide: Vec<u16>,
    pub is_dir: bool,
    pub is_link: bool,
    pub is_parent: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub attrs: u32,
}

impl Entry {
    pub fn parent() -> Entry {
        Entry {
            name: OsString::from(".."),
            disp: "..".into(),
            wide: wstr(OsStr::new("..")),
            is_dir: true,
            is_link: false,
            is_parent: true,
            size: 0,
            modified: None,
            created: None,
            accessed: None,
            attrs: ATTR_DIRECTORY,
        }
    }

    /// 今のディレクトリを表す "."（".." と同じく、マーク・コピーなどの対象にはならない）
    pub fn current() -> Entry {
        let mut e = Entry::parent();
        e.name = OsString::from(".");
        e.disp = ".".into();
        e.wide = wstr(OsStr::new("."));
        e
    }

    /// "." か
    pub fn is_current(&self) -> bool {
        self.is_parent && self.name == "."
    }

    pub fn ext(&self) -> String {
        if self.is_dir {
            return String::new();
        }
        match self.disp.rfind('.') {
            Some(i) if i > 0 => self.disp[i + 1..].to_lowercase(),
            _ => String::new(),
        }
    }

    pub fn is_exec(&self) -> bool {
        matches!(self.ext().as_str(), "exe" | "com" | "bat" | "cmd" | "ps1" | "msi")
    }
}

pub fn wstr(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

pub fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Win32 API に渡すための長いパス (\\?\) 形式の UTF-16
pub fn long_path_w(p: &Path) -> Vec<u16> {
    let s: Vec<u16> = p.as_os_str().encode_wide().collect();
    let bs = b'\\' as u16;
    let starts = |pre: &str| {
        let pw: Vec<u16> = pre.encode_utf16().collect();
        s.len() >= pw.len() && s[..pw.len()] == pw[..]
    };
    let mut out: Vec<u16> = Vec::with_capacity(s.len() + 8);
    if starts(r"\\?\") || starts(r"\\.\") {
        out.extend(&s);
    } else if s.len() >= 2 && s[0] == bs && s[1] == bs {
        out.extend(r"\\?\UNC\".encode_utf16());
        out.extend(&s[2..]);
    } else if s.len() >= 3 && s[1] == b':' as u16 {
        out.extend(r"\\?\".encode_utf16());
        out.extend(&s);
    } else {
        out.extend(&s);
    }
    out.push(0);
    out
}

/// 表示用のパス文字列（\\?\ を取り除く）
/// ネットワークドライブ（Z: などに割り当てたもの）上のパスを UNC（\\server\share\...）にする。
/// 既に UNC のパスはそのまま。ローカルのドライブなど UNC にできなければ None
pub fn to_unc(p: &Path) -> Option<String> {
    use windows_sys::Win32::NetworkManagement::WNet::{WNetGetUniversalNameW, UNIVERSAL_NAME_INFOW, UNIVERSAL_NAME_INFO_LEVEL};
    let s = disp_path(p);
    if s.starts_with(r"\\") {
        return Some(s);
    }
    let w: Vec<u16> = OsStr::new(&s).encode_wide().chain(Some(0)).collect();
    // 結果は構造体（文字列へのポインタ）の後ろに文字列が続く。8 バイト境界にそろえた領域を使う
    // 長いパス（32767 文字）でも収まる大きさ
    let mut buf: Vec<u64> = vec![0; 8256];
    let mut size = (buf.len() * 8) as u32;
    let r = unsafe { WNetGetUniversalNameW(w.as_ptr(), UNIVERSAL_NAME_INFO_LEVEL, buf.as_mut_ptr() as *mut _, &mut size) };
    if r != 0 {
        return None;
    }
    let info = unsafe { &*(buf.as_ptr() as *const UNIVERSAL_NAME_INFOW) };
    if info.lpUniversalName.is_null() {
        return None;
    }
    let mut n = 0;
    while unsafe { *info.lpUniversalName.add(n) } != 0 {
        n += 1;
    }
    let name = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(info.lpUniversalName, n) });
    if name.starts_with(r"\\") { Some(name) } else { None }
}

pub fn disp_path(p: &Path) -> String {
    let s = p.to_string_lossy().to_string();
    if let Some(r) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", r)
    } else if let Some(r) = s.strip_prefix(r"\\?\") {
        r.to_string()
    } else {
        s
    }
}

/// 字句的に正規化（`.`/`..` を解決、区切りを `\` に統一）
pub fn normalize(p: &Path) -> PathBuf {
    let mut prefix: Option<OsString> = None;
    let mut parts: Vec<OsString> = Vec::new();
    for c in p.components() {
        match c {
            Component::Prefix(pre) => {
                let s = match pre.kind() {
                    Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                        OsString::from(format!("{}:", (d as char).to_ascii_uppercase()))
                    }
                    Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                        let mut s = OsString::from(r"\\");
                        s.push(server);
                        s.push(r"\");
                        s.push(share);
                        s
                    }
                    _ => pre.as_os_str().to_os_string(),
                };
                prefix = Some(s);
            }
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(n) => parts.push(n.to_os_string()),
        }
    }
    let mut s = prefix.unwrap_or_default();
    s.push(r"\");
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            s.push(r"\");
        }
        s.push(part);
    }
    PathBuf::from(s)
}

/// `input` を `base` 基準で解決
pub fn resolve(base: &Path, input: &str) -> PathBuf {
    let input = input.trim().trim_matches('"');
    let expanded = expand_env(input);
    let p = Path::new(&expanded);
    // "D:" のようなドライブ指定のみ
    if expanded.len() == 2 && expanded.as_bytes()[1] == b':' {
        return PathBuf::from(format!("{}\\", expanded.to_ascii_uppercase()));
    }
    if p.is_absolute() {
        normalize(p)
    } else if let Some(rest) = expanded.strip_prefix('\\') {
        // ルート相対
        let root: PathBuf = base.components().take(2).collect();
        normalize(&root.join(rest))
    } else {
        normalize(&base.join(p))
    }
}

/// %VAR% を展開
pub fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        if let Some(j) = after.find('%') {
            let name = &after[..j];
            match std::env::var(name) {
                Ok(v) if !name.is_empty() => out.push_str(&v),
                _ => {
                    out.push('%');
                    out.push_str(name);
                    out.push('%');
                }
            }
            rest = &after[j + 1..];
        } else {
            out.push('%');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

pub fn parent_of(p: &Path) -> Option<PathBuf> {
    let n = normalize(p);
    n.parent().map(|x| x.to_path_buf())
}

pub fn read_dir(dir: &Path, show_hidden: bool, show_system: bool) -> std::io::Result<Vec<Entry>> {
    let mut v = Vec::new();
    for de in std::fs::read_dir(dir)? {
        let de = match de {
            Ok(d) => d,
            Err(_) => continue,
        };
        let name = de.file_name();
        let ft = de.file_type().ok();
        let md = de.metadata().ok();
        let attrs = md.as_ref().map(|m| m.file_attributes()).unwrap_or(0);
        if (!show_hidden && attrs & ATTR_HIDDEN != 0) || (!show_system && attrs & ATTR_SYSTEM != 0) {
            continue;
        }
        let is_link = ft.map(|t| t.is_symlink()).unwrap_or(false);
        let is_dir = attrs & ATTR_DIRECTORY != 0
            || ft.map(|t| t.is_dir() || t.is_symlink_dir()).unwrap_or(false);
        let size = if is_dir { 0 } else { md.as_ref().map(|m| m.file_size()).unwrap_or(0) };
        let modified = md.as_ref().and_then(|m| m.modified().ok());
        v.push(Entry {
            disp: name.to_string_lossy().to_string(),
            wide: wstr(&name),
            name,
            is_dir,
            is_link,
            is_parent: false,
            size,
            modified,
            created: md.as_ref().and_then(|m| m.created().ok()),
            accessed: md.as_ref().and_then(|m| m.accessed().ok()),
            attrs,
        });
    }
    Ok(v)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Ext,
    Size,
    Date,
    None,
}

impl SortKey {
    pub fn label(self) -> &'static str {
        match self {
            SortKey::Name => "名前",
            SortKey::Ext => "拡張子",
            SortKey::Size => "サイズ",
            SortKey::Date => "日付",
            SortKey::None => "なし",
        }
    }
    pub fn from_str(s: &str) -> SortKey {
        match s {
            "ext" => SortKey::Ext,
            "size" => SortKey::Size,
            "date" => SortKey::Date,
            "none" => SortKey::None,
            _ => SortKey::Name,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            SortKey::Name => "name",
            SortKey::Ext => "ext",
            SortKey::Size => "size",
            SortKey::Date => "date",
            SortKey::None => "none",
        }
    }
}

fn cmp_name(a: &Entry, b: &Entry) -> Ordering {
    let r = unsafe { StrCmpLogicalW(a.wide.as_ptr(), b.wide.as_ptr()) };
    r.cmp(&0)
}

/// 属性で分けて並べるときのまとまり：S → H → R → 属性なし（一覧の色と同じ優先順）
fn attr_group(e: &Entry) -> u8 {
    if e.attrs & ATTR_SYSTEM != 0 {
        0
    } else if e.attrs & ATTR_HIDDEN != 0 {
        1
    } else if e.attrs & ATTR_READONLY != 0 {
        2
    } else {
        3
    }
}

/// y_attr なら属性のまとまり（S → H → R → なし）ごとに、その中でディレクトリ → ファイルの順に並べる
pub fn sort_entries(v: &mut [Entry], key: SortKey, reverse: bool, by_attr: bool) {
    if key == SortKey::None {
        return;
    }
    v.sort_by(|a, b| {
        // "." ".." の順で先頭、ディレクトリはファイルより前
        match (a.is_parent, b.is_parent) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            (true, true) => return a.name.len().cmp(&b.name.len()),
            _ => {}
        }
        if by_attr {
            match attr_group(a).cmp(&attr_group(b)) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        match (a.is_dir, b.is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }
        let o = match key {
            SortKey::Name => cmp_name(a, b),
            SortKey::Ext => a.ext().cmp(&b.ext()).then_with(|| cmp_name(a, b)),
            SortKey::Size => a.size.cmp(&b.size).then_with(|| cmp_name(a, b)),
            SortKey::Date => a.modified.cmp(&b.modified).then_with(|| cmp_name(a, b)),
            SortKey::None => Ordering::Equal,
        };
        if reverse { o.reverse() } else { o }
    });
}

/// ワイルドカード（`*`, `?`）。`;` または空白区切りで複数指定可。大文字小文字無視。
pub fn mask_match(mask: &str, name: &str) -> bool {
    let pats: Vec<&str> = mask.split([';', ' ']).filter(|s| !s.is_empty()).collect();
    if pats.is_empty() {
        return true;
    }
    let n: Vec<char> = name.to_lowercase().chars().collect();
    pats.iter().any(|p| {
        let p: Vec<char> = p.to_lowercase().chars().collect();
        wild(&p, &n)
    })
}

fn wild(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let (mut star, mut mark) = (usize::MAX, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = si;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 3 桁区切り
pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 単位付きサイズ (例: 1.5G)
pub fn human(n: u64) -> String {
    const U: [&str; 6] = ["K", "M", "G", "T", "P", "E"];
    if n < 1000 {
        return n.to_string();
    }
    let mut v = n as f64;
    let mut i = 0;
    loop {
        v /= 1024.0;
        if v < 1000.0 || i == U.len() - 1 {
            break;
        }
        i += 1;
    }
    if v < 10.0 {
        format!("{:.1}{}", v, U[i])
    } else {
        format!("{:.0}{}", v, U[i])
    }
}

/// 幅に応じたサイズ表記
pub fn size_fit(n: u64, w: usize) -> String {
    let c = commas(n);
    if c.len() <= w {
        c
    } else {
        human(n)
    }
}

pub struct LocalTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub min: u16,
    pub sec: u16,
}

pub fn local_time(t: SystemTime) -> Option<LocalTime> {
    // 1601-01-01 からの 100ns 単位
    const EPOCH_DIFF: i128 = 11_644_473_600 * 10_000_000;
    let ticks: i128 = match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128 / 100 + EPOCH_DIFF,
        Err(e) => EPOCH_DIFF - e.duration().as_nanos() as i128 / 100,
    };
    if ticks < 0 {
        return None;
    }
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        let mut lt: SYSTEMTIME = std::mem::zeroed();
        if FileTimeToSystemTime(&ft, &mut st) == 0 {
            return None;
        }
        if SystemTimeToTzSpecificLocalTime(std::ptr::null(), &st, &mut lt) == 0 {
            return None;
        }
        Some(LocalTime {
            year: lt.wYear,
            month: lt.wMonth,
            day: lt.wDay,
            hour: lt.wHour,
            min: lt.wMinute,
            sec: lt.wSecond,
        })
    }
}

/// 現地時刻 → SystemTime（`local_time` の逆。ZIP の DOS 時刻の変換に使う）
pub fn from_local_time(t: &LocalTime) -> Option<SystemTime> {
    use windows_sys::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
    unsafe {
        let mut lt: SYSTEMTIME = std::mem::zeroed();
        lt.wYear = t.year;
        lt.wMonth = t.month;
        lt.wDay = t.day;
        lt.wHour = t.hour;
        lt.wMinute = t.min;
        lt.wSecond = t.sec;
        let mut st: SYSTEMTIME = std::mem::zeroed();
        if TzSpecificLocalTimeToSystemTime(std::ptr::null(), &lt, &mut st) == 0 {
            return None;
        }
        let mut ft: FILETIME = std::mem::zeroed();
        if SystemTimeToFileTime(&st, &mut ft) == 0 {
            return None;
        }
        Some(filetime_to_system(((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64))
    }
}

/// FILETIME（1601-01-01 からの 100ns 単位、UTC）→ SystemTime
pub fn filetime_to_system(ticks: u64) -> SystemTime {
    const EPOCH_DIFF: u64 = 11_644_473_600 * 10_000_000;
    if ticks >= EPOCH_DIFF {
        SystemTime::UNIX_EPOCH + std::time::Duration::from_nanos((ticks - EPOCH_DIFF).saturating_mul(100))
    } else {
        SystemTime::UNIX_EPOCH - std::time::Duration::from_nanos((EPOCH_DIFF - ticks).saturating_mul(100))
    }
}

pub fn fmt_time_long(t: Option<SystemTime>) -> String {
    match t.and_then(local_time) {
        Some(l) => format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", l.year, l.month, l.day, l.hour, l.min, l.sec),
        None => "                   ".into(),
    }
}

/// 日時の入力（現地時刻）を読む。`2024-01-02 03:04:05`、`2024/1/2 3:04`、`2024-01-02`（0 時）など。
/// 年月日は - / . 区切り、時刻は : 区切り（秒は省略可）。正しくない日時は None
pub fn parse_local_time(s: &str) -> Option<SystemTime> {
    let s = s.trim();
    let (date, time) = match s.split_once([' ', 'T']) {
        Some((d, t)) => (d, t.trim()),
        None => (s, ""),
    };
    let num = |p: &str| -> Option<u16> {
        if p.is_empty() || p.len() > 4 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        p.parse().ok()
    };
    let d: Vec<&str> = date.split(['-', '/', '.']).collect();
    if d.len() != 3 {
        return None;
    }
    let (year, month, day) = (num(d[0])?, num(d[1])?, num(d[2])?);
    let (mut hour, mut min, mut sec) = (0, 0, 0);
    if !time.is_empty() {
        let t: Vec<&str> = time.split(':').collect();
        if t.len() < 2 || t.len() > 3 {
            return None;
        }
        hour = num(t[0])?;
        min = num(t[1])?;
        sec = if t.len() == 3 { num(t[2])? } else { 0 };
    }
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => return None,
    };
    if !(1601..=9999).contains(&year) || day == 0 || day > days_in_month || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    from_local_time(&LocalTime { year, month, day, hour, min, sec })
}

pub fn fmt_time_mid(t: Option<SystemTime>) -> String {
    match t.and_then(local_time) {
        Some(l) => format!("{:04}-{:02}-{:02} {:02}:{:02}", l.year, l.month, l.day, l.hour, l.min),
        None => "                ".into(),
    }
}

pub fn fmt_time_short(t: Option<SystemTime>) -> String {
    match t.and_then(local_time) {
        Some(l) => format!("{:02}-{:02}-{:02} {:02}:{:02}", l.year % 100, l.month, l.day, l.hour, l.min),
        None => "              ".into(),
    }
}

pub fn fmt_attrs(a: u32) -> String {
    let f = |bit: u32, c: char| if a & bit != 0 { c } else { '-' };
    [f(ATTR_READONLY, 'R'), f(ATTR_HIDDEN, 'H'), f(ATTR_SYSTEM, 'S'), f(ATTR_ARCHIVE, 'A')]
        .iter()
        .collect()
}

/// (利用可能, 合計)
pub fn disk_space(p: &Path) -> Option<(u64, u64)> {
    let w = long_path_w(p);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    let ok = unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut avail, &mut total, &mut free) };
    if ok != 0 { Some((avail, total)) } else { None }
}

pub fn drives() -> Vec<char> {
    let mask = unsafe { GetLogicalDrives() };
    (0..26).filter(|i| mask & (1 << i) != 0).map(|i| (b'A' + i as u8) as char).collect()
}

/// ネットワーク上（ネットワークドライブ・UNC パス）か。ここはごみ箱が使えない
pub fn is_remote(p: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumePathNameW};
    const DRIVE_REMOTE: u32 = 4;
    let s = p.as_os_str().to_string_lossy();
    if s.starts_with(r"\\?\UNC\") || (s.starts_with(r"\\") && !s.starts_with(r"\\?\") && !s.starts_with(r"\\.\")) {
        return true;
    }
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 1024];
    unsafe {
        if GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0 {
            return false;
        }
        GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE
    }
}

/// パスのあるボリュームのルート（`C:\` など。フォルダにマウントしたボリュームならそのフォルダ）。
/// マウントマネージャに登録されていないボリューム（LMDisk の RAM ディスクなど）では
/// GetVolumePathNameW が失敗したり途中のフォルダを返したりするので、
/// 本当のマウントポイントと確かめられないときはドライブ文字のルートにする
pub fn volume_root(p: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeNameForVolumeMountPointW, GetVolumePathNameW};
    let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut root = [0u16; 1024];
    let mut guid = [0u16; 64];
    let found = unsafe { GetVolumePathNameW(w.as_ptr(), root.as_mut_ptr(), root.len() as u32) } != 0;
    let found = found.then(|| {
        let n = root.iter().position(|&c| c == 0).unwrap_or(root.len());
        String::from_utf16_lossy(&root[..n])
    });
    if found.is_some() && unsafe { GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), guid.len() as u32) } != 0 {
        return found;
    }
    let s = p.as_os_str().to_string_lossy();
    let b = s.strip_prefix(r"\\?\").unwrap_or(&s).as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()));
    }
    found
}

/// このルートのボリュームにごみ箱があるか。
/// マウントマネージャに登録されていないボリューム（LMDisk の RAM ディスクなど）や
/// ネットワーク上ではごみ箱が使えず、問い合わせが失敗する
pub fn root_has_recycle_bin(root: &str) -> bool {
    use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
    let w: Vec<u16> = root.encode_utf16().chain([0]).collect();
    let mut info: SHQUERYRBINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
    unsafe { SHQueryRecycleBinW(w.as_ptr(), &mut info) >= 0 }
}

/// ボリュームごとに「ごみ箱があるか」を覚えておく（問い合わせはごみ箱の中身を数えるので、項目ごとにはしない）
#[derive(Default)]
pub struct RecycleBins(std::collections::HashMap<String, bool>);

impl RecycleBins {
    /// ごみ箱へ移せる場所か。ネットワーク上やごみ箱の無いボリュームなら false。
    /// ボリュームが分からないときは true（移すときに断られ、完全には消さない）
    pub fn has(&mut self, p: &Path) -> bool {
        if is_remote(p) {
            return false;
        }
        let Some(root) = volume_root(p) else { return true };
        *self.0.entry(root).or_insert_with_key(|r| root_has_recycle_bin(r))
    }

    /// ごみ箱の無い（ネットワーク上ではない）ボリュームのルート。重複なし
    pub fn missing<'a>(&mut self, ps: impl IntoIterator<Item = &'a PathBuf>) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in ps {
            if is_remote(p) || self.has(p) {
                continue;
            }
            if let Some(r) = volume_root(p).filter(|r| !out.contains(r)) {
                out.push(r);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard() {
        assert!(mask_match("*.txt", "a.TXT"));
        assert!(mask_match("*.rs;*.toml", "Cargo.toml"));
        assert!(!mask_match("*.rs", "a.rsx"));
        assert!(mask_match("a?c*", "abcdef"));
        assert!(mask_match("", "x"));
    }

    #[test]
    fn norm() {
        assert_eq!(normalize(Path::new(r"c:\a\b\..\c\.")), PathBuf::from(r"C:\a\c"));
        assert_eq!(normalize(Path::new(r"C:\")), PathBuf::from(r"C:\"));
        assert_eq!(normalize(Path::new(r"\\srv\share\x\..")), PathBuf::from(r"\\srv\share\"));
        assert_eq!(resolve(Path::new(r"C:\a"), "d:"), PathBuf::from(r"D:\"));
        assert_eq!(resolve(Path::new(r"C:\a\b"), ".."), PathBuf::from(r"C:\a"));
        assert_eq!(resolve(Path::new(r"C:\a\b"), r"\x"), PathBuf::from(r"C:\x"));
    }

    #[test]
    fn longpath() {
        let w = long_path_w(Path::new(r"C:\a"));
        assert_eq!(String::from_utf16_lossy(&w[..w.len() - 1]), r"\\?\C:\a");
        let w = long_path_w(Path::new(r"\\srv\s\a"));
        assert_eq!(String::from_utf16_lossy(&w[..w.len() - 1]), r"\\?\UNC\srv\s\a");
    }

    #[test]
    fn number() {
        assert_eq!(commas(1234567), "1,234,567");
        assert_eq!(commas(12), "12");
        assert_eq!(human(1536), "1.5K");
    }
}
