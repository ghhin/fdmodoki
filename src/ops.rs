//! コピー・移動・削除のバックグラウンド処理
//!
//! 方針（既存データの保護を最優先）:
//! - コピー（および別ボリュームへの移動）は、コピー先と同じディレクトリの一時ファイルへ
//!   書き込み、成功してから名前変更で置き換える。中断・失敗しても既存ファイルは元のまま。
//! - 存在確認は `NotFound` のときだけ「無い」と判断し、それ以外のエラーは失敗として報告する。
//! - 新規作成は「既存があれば失敗」で行い、確認後に作られたファイルを上書きしない。
//!   上書きは対象をハンドルで保持（他者の書き込み・名前変更・削除を禁止）してから承認時と同じか
//!   （ID・サイズ・更新日時）を確かめ、同じハンドルで退避名へ移し、新しいファイルを置いてから削除する。
//! - 別ボリュームへの移動は、コピー前に移動元をハンドルで保持し、コピー確定後に同じハンドルで
//!   変わっていないことを確かめてから削除する。
//! - 同一ファイル・自己配下の判定はファイル ID（ボリューム + ファイル番号）で行う。
//! - シンボリックリンク／ジャンクションは辿らない。ファイルへのリンクはリンク自体を複製し、
//!   ディレクトリへのリンクのコピーは未対応として明示的に失敗させる。
//!
//! UI スレッドとは `Arc<Mutex<Progress>>` で進捗を共有し、
//! 上書き確認などの問い合わせはチャネルで応答を待つ。

use std::ffi::OsString;
use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use windows_sys::Win32::Storage::FileSystem::{
    CopyFileExW, GetFinalPathNameByHandleW, FileBasicInfo, FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, FileRenameInfo,
    GetFileInformationByHandle, GetFileInformationByHandleEx, MoveFileExW, SetFileAttributesW, SetFileInformationByHandle,
    BY_HANDLE_FILE_INFORMATION, COPY_FILE_FAIL_IF_EXISTS, FILE_ID_INFO, FILE_RENAME_INFO,
};

use crate::fsutil::{disp_path, long_path_w, ATTR_DIRECTORY, ATTR_READONLY};

const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
const FILE_LIST_DIRECTORY: u32 = 0x1;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
const DELETE: u32 = 0x1_0000;
const FILE_SHARE_READ: u32 = 0x1;
const FILE_SHARE_WRITE: u32 = 0x2;
const ATTR_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

const ERROR_NOT_SAME_DEVICE: i32 = 17;
const ERROR_FILE_EXISTS: i32 = 80;
const ERROR_ALREADY_EXISTS: i32 = 183;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Copy,
    Move,
    Delete,
    /// ごみ箱へ移す（設定 delete_recycle）
    Recycle,
    /// 圧縮：sources を dest（.zip の完全パス）へ
    Pack,
    /// 解凍：sources[0]（書庫）を dest（ディレクトリ）へ
    Unpack,
}

impl JobKind {
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Copy => "コピー",
            JobKind::Move => "移動",
            JobKind::Delete => "削除",
            JobKind::Recycle => "ごみ箱へ移動",
            JobKind::Pack => "圧縮",
            JobKind::Unpack => "解凍",
        }
    }
}

#[derive(Clone)]
pub struct FileInfo {
    pub size: u64,
    pub modified: Option<SystemTime>,
}

/// 上書き確認の問い合わせ
#[derive(Clone)]
pub struct Question {
    #[allow(dead_code)]
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_info: FileInfo,
    pub dst_info: FileInfo,
    /// コピー元と同じファイル（上書き不可、名前変更かスキップのみ）
    pub same: bool,
    /// 同名のディレクトリ（選んだディレクトリのコピー・移動先）。決め方は名前変更・中へ・スキップだけ
    pub dir: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Overwrite,
    IfNewer,
    /// コピー元のほうが大きいときだけ上書き
    IfLarger,
    /// コピー元のほうが小さいときだけ上書き
    IfSmaller,
    Skip,
}

pub enum Answer {
    Resolve { res: Resolution, all: bool },
    /// 名前を変えてコピー。all なら以降の同名にも同じ決め方を使う（正規表現か大文字小文字だけのとき）
    Rename { rule: RenameRule, all: bool },
    Abort,
}

/// 名前を変えるときの大文字・小文字（半角英字だけ）
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Case {
    #[default]
    Keep,
    Upper,
    Lower,
    /// 頭文字だけ大文字、ほかは小文字
    Capital,
}

#[derive(Clone, Debug)]
enum NameSpec {
    /// 入力した名前そのもの
    Literal(String),
    /// 元の名前のまま（大文字・小文字だけ変える）
    Same,
    /// `/正規表現/置換後/[gi]`
    Regex { re: regex::Regex, rep: String, global: bool },
}

/// 置換後の `$1_old` を `${1}_old` にする（そのままだと「1_old」という名前のグループとみなされ空になる）
fn number_groups(rep: &str) -> String {
    let mut out = String::new();
    let mut it = rep.chars().peekable();
    while let Some(c) = it.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match it.peek() {
            Some('$') => {
                out.push_str("$$");
                it.next();
            }
            Some(d) if d.is_ascii_digit() => {
                let mut n = String::new();
                while let Some(d) = it.peek().filter(|d| d.is_ascii_digit()) {
                    n.push(*d);
                    it.next();
                }
                out.push_str(&format!("${{{}}}", n));
            }
            _ => out.push('$'),
        }
    }
    out
}

/// 名前を変えてコピーの新しい名前の決め方
#[derive(Clone, Debug)]
pub struct RenameRule {
    spec: NameSpec,
    case: Case,
}

impl RenameRule {
    /// `text` は入力した名前。`/正規表現/置換後/` の形（後ろに g：全部置換、i：大文字小文字を区別しない）なら
    /// 元の名前を置き換える。Windows の名前には / を使えないので普通の名前と区別できる
    pub fn new(text: &str, orig: &str, case: Case) -> Result<RenameRule, String> {
        let t = text.trim();
        let spec = if let Some(rest) = t.strip_prefix('/') {
            let parts: Vec<&str> = rest.splitn(3, '/').collect();
            if parts.len() < 2 {
                return Err("/正規表現/置換後/ の形で入力してください".into());
            }
            let flags = parts.get(2).copied().unwrap_or("");
            if let Some(f) = flags.chars().find(|c| !matches!(c, 'g' | 'i')) {
                return Err(format!("使えないフラグです: {}（g と i が使えます）", f));
            }
            if parts[0].is_empty() {
                return Err("正規表現が空です".into());
            }
            let re = regex::RegexBuilder::new(parts[0])
                .case_insensitive(flags.contains('i'))
                .build()
                .map_err(|e| format!("正規表現の誤り: {}", e.to_string().lines().last().unwrap_or("").trim()))?;
            NameSpec::Regex { re, rep: number_groups(parts[1]), global: flags.contains('g') }
        } else if t == orig {
            NameSpec::Same
        } else {
            NameSpec::Literal(t.to_string())
        };
        Ok(RenameRule { spec, case })
    }

    /// 以降の別の名前にも使える決め方か（入力した名前そのものは使えない）
    pub fn reusable(&self) -> bool {
        !matches!(self.spec, NameSpec::Literal(_))
    }

    /// 元の名前 `name` から新しい名前を作る
    pub fn apply(&self, name: &str) -> Result<String, String> {
        let n = match &self.spec {
            NameSpec::Literal(s) => s.clone(),
            NameSpec::Same => name.to_string(),
            NameSpec::Regex { re, rep, global } => {
                if !re.is_match(name) {
                    return Err("正規表現が名前に一致しません".into());
                }
                if *global { re.replace_all(name, rep.as_str()) } else { re.replace(name, rep.as_str()) }.into_owned()
            }
        };
        let n = match self.case {
            Case::Keep => n,
            Case::Upper => n.to_ascii_uppercase(),
            Case::Lower => n.to_ascii_lowercase(),
            Case::Capital => {
                let mut s = n.to_ascii_lowercase();
                if let Some(i) = s.find(|c: char| c.is_ascii_alphabetic()) {
                    s[i..i + 1].make_ascii_uppercase();
                }
                s
            }
        };
        if n.trim().is_empty() {
            return Err("名前が空です".into());
        }
        if let Some(c) = n.chars().find(|c| matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (*c as u32) < 0x20) {
            return Err(format!("名前に使えない文字があります: {}", c));
        }
        if n == "." || n == ".." || n.ends_with(['.', ' ']) || n.starts_with(' ') {
            return Err("名前の前後に空白や最後の . は使えません".into());
        }
        Ok(n)
    }
}

#[derive(Default)]
pub struct Progress {
    pub phase: String,
    // 見積もり
    pub total_files: u64,
    pub total_bytes: u64,
    // 進捗（成功・失敗・スキップを問わず処理した量）
    pub proc_files: u64,
    pub proc_bytes: u64,
    // 結果
    pub ok_files: u64,
    pub ok_bytes: u64,
    pub failed: u64,
    pub skipped: u64,
    pub errors: Vec<String>,
    pub skipped_items: Vec<String>,
    // 現在のファイル
    pub current: String,
    pub cur_size: u64,
    pub cur_done: u64,
    pub finished: bool,
    pub cancelled: bool,
    pub question: Option<Question>,
}

pub struct Job {
    pub kind: JobKind,
    pub progress: Arc<Mutex<Progress>>,
    pub cancel: Arc<AtomicBool>,
    pub answer_tx: Sender<Answer>,
    pub dest: Option<PathBuf>,
}

/// 書庫の一部だけを解凍するときの指定
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnpackSel {
    /// 書庫の中の基準のフォルダ。解凍先にはこれより下の部分だけを作る
    pub base: Vec<String>,
    /// 選んだ項目（書庫の中のパス）。フォルダなら中身すべて
    pub picks: Vec<Vec<String>>,
}

impl UnpackSel {
    /// 項目が選ばれていれば、解凍先での相対パスを返す
    fn place(&self, parts: &[String]) -> Option<Vec<String>> {
        let hit = self.picks.iter().any(|p| parts.len() >= p.len() && parts[..p.len()] == p[..]);
        (hit && parts.len() > self.base.len() && parts[..self.base.len()] == self.base[..]).then(|| parts[self.base.len()..].to_vec())
    }
}

impl Job {
    pub fn start(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Job {
        Job::start_with(kind, sources, dest, None)
    }

    /// `sel` があれば書庫（zip / lzh）の選んだ項目だけを解凍する
    pub fn start_with(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>, sel: Option<UnpackSel>) -> Job {
        Job::spawn(kind, sources, dest, sel, Vec::new(), true)
    }

    /// `ask_same_dir` が false なら、選んだディレクトリと同名のディレクトリがコピー・移動先にあっても尋ねずに中へ（設定 ask_same_dir）
    pub fn start_opts(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>, sel: Option<UnpackSel>, ask_same_dir: bool) -> Job {
        Job::spawn(kind, sources, dest, sel, Vec::new(), ask_same_dir)
    }

    /// ごみ箱へ移す。`permanent` は確認画面で完全な削除に同意を得た項目（ネットワーク上・ごみ箱の無いドライブのもの）。
    /// ほかの項目は、ごみ箱へ入らなければ消さずに失敗にする（確認のあとで判定が変わっても完全には消さない）
    pub fn start_recycle(sources: Vec<PathBuf>, permanent: Vec<PathBuf>) -> Job {
        Job::spawn(JobKind::Recycle, sources, None, None, permanent, true)
    }

    fn spawn(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>, sel: Option<UnpackSel>, permanent: Vec<PathBuf>, ask_same_dir: bool) -> Job {
        let progress = Arc::new(Mutex::new(Progress { phase: "集計中".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let mut w = Worker { kind, progress: progress.clone(), cancel: cancel.clone(), answers: rx, policy: None, rename_rule: None, dir_policy: None, dir_rename_rule: None, ask_same_dir, sel, permanent };
        let d = dest.clone();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| w.run(sources, d)));
            let mut p = w.progress.lock().unwrap_or_else(|e| e.into_inner());
            if r.is_err() {
                p.errors.push("内部エラーが発生しました (panic)".into());
            }
            p.cancelled = w.cancel.load(Ordering::Relaxed);
            p.finished = true;
            p.question = None;
        });
        Job { kind, progress, cancel, answer_tx: tx, dest }
    }
}

// ---------------------------------------------------------------------------
// ファイル種別・存在確認・識別情報

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    File,
    /// ファイルへのシンボリックリンク
    FileLink,
    /// ディレクトリへのシンボリックリンク / ジャンクション
    DirLink,
    Dir,
}

fn kind_of(md: &Metadata) -> Kind {
    let dir = md.file_attributes() & ATTR_DIRECTORY != 0;
    match (md.file_type().is_symlink(), dir) {
        (true, true) => Kind::DirLink,
        (true, false) => Kind::FileLink,
        (false, true) => Kind::Dir,
        (false, false) => Kind::File,
    }
}

/// リンクを辿らずに存在確認。`NotFound` のときだけ Ok(None)。
fn probe(p: &Path) -> io::Result<Option<Metadata>> {
    match std::fs::symlink_metadata(p) {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FileId {
    vol: u64,
    id: [u8; 16],
}

impl FileId {
    fn known(&self) -> bool {
        self.id != [0u8; 16]
    }
}

fn id_eq(a: &FileId, b: &FileId) -> bool {
    a.known() && b.known() && a == b
}

/// 属性だけを読む権限で、リンクを辿らずに開く（ディレクトリも可）
fn open_meta(p: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(7) // READ | WRITE | DELETE
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)
}

fn id_of(f: &File) -> io::Result<FileId> {
    let h = f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    unsafe {
        let mut info: FILE_ID_INFO = std::mem::zeroed();
        if GetFileInformationByHandleEx(h, FileIdInfo, &mut info as *mut _ as *mut _, std::mem::size_of::<FILE_ID_INFO>() as u32) != 0 {
            return Ok(FileId { vol: info.VolumeSerialNumber, id: info.FileId.Identifier });
        }
        let mut bh: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(h, &mut bh) != 0 {
            let mut id = [0u8; 16];
            id[..4].copy_from_slice(&bh.nFileIndexLow.to_le_bytes());
            id[4..8].copy_from_slice(&bh.nFileIndexHigh.to_le_bytes());
            return Ok(FileId { vol: bh.dwVolumeSerialNumber as u64, id });
        }
        Err(io::Error::last_os_error())
    }
}

fn file_id(p: &Path) -> io::Result<FileId> {
    id_of(&open_meta(p)?)
}

/// 上書き承認時点の状態
#[derive(Clone, PartialEq, Debug)]
struct Snapshot {
    id: FileId,
    size: u64,
    modified: Option<SystemTime>,
}

fn snapshot(p: &Path) -> io::Result<Snapshot> {
    snapshot_of(&open_meta(p)?)
}

fn snapshot_of(f: &File) -> io::Result<Snapshot> {
    let id = id_of(f)?;
    let md = f.metadata()?;
    Ok(Snapshot { id, size: md.len(), modified: md.modified().ok() })
}

// ---------------------------------------------------------------------------
// ハンドルで保持した対象への操作
//
// 確認から名前変更・削除までを同じハンドルで行い、その間に対象がパスごと
// 差し替えられても、確認したファイル以外には手を出さないようにする。

/// 削除・名前変更・属性変更の権限で、リンクを辿らずに開く。
/// 共有は読み取りのみ許可するので、保持している間は他のプロセスが
/// 書き込み・名前変更・削除できない（既に書き込み中なら開けない）。
fn open_held(p: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(p)
}

/// 書き込み先のディレクトリを開いて保持する。
/// 削除の共有を許さないので、保持している間はこのディレクトリも上位のディレクトリも
/// 名前変更・削除できない（確認済みのフォルダをリンクへ差し替えて外へ書かせることを防ぐ）。
/// `follow` が false ならリンクを辿らず、リンク／ジャンクションや非ディレクトリは拒否する。
fn hold_dir(p: &Path, follow: bool) -> io::Result<File> {
    let flags = FILE_FLAG_BACKUP_SEMANTICS | if follow { 0 } else { FILE_FLAG_OPEN_REPARSE_POINT };
    // 属性の読み取りだけのハンドルは共有の判定に参加しない（他者の名前変更を止められない）ので、
    // 一覧の読み取り権限（FILE_LIST_DIRECTORY）も付けて開く
    let f = OpenOptions::new()
        .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(flags)
        .open(p)?;
    let a = f.metadata()?.file_attributes();
    if a & ATTR_DIRECTORY == 0 || (!follow && a & ATTR_REPARSE_POINT != 0) {
        return Err(io::Error::other("ディレクトリではないか、リンク／ジャンクションです"));
    }
    Ok(f)
}

/// ジョブの書き込み先（ユーザーが指定したディレクトリ）を保持し、実体の完全パスを返す。
/// 指定先がリンク／ジャンクションでもよい（辿った先を保持する）。以降は返したパスへ書く。
fn hold_dest(p: &Path) -> Result<(File, PathBuf), String> {
    let f = hold_dir(p, true).map_err(|e| format!("{}: 書き込み先を確保できません: {}", disp_path(p), err_text(&e)))?;
    let real = final_path(&f).map_err(|e| format!("{}: 書き込み先を確認できません: {}", disp_path(p), err_text(&e)))?;
    Ok((f, real))
}

fn raw(f: &File) -> windows_sys::Win32::Foundation::HANDLE {
    f.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE
}

fn set_info<T>(f: &File, class: i32, v: &T) -> io::Result<()> {
    if unsafe { SetFileInformationByHandle(raw(f), class, v as *const T as *const _, std::mem::size_of::<T>() as u32) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[repr(C)]
struct BasicInfo {
    creation: i64,
    access: i64,
    write: i64,
    change: i64,
    attrs: u32,
}

/// ハンドルで属性を変える（時刻は 0 = 変更しない）
fn set_attrs_handle(f: &File, attrs: u32) -> io::Result<()> {
    // 属性 0 は「変更しない」の意味になるので NORMAL(0x80) を使う
    let attrs = if attrs == 0 { 0x80 } else { attrs };
    set_info(f, FileBasicInfo, &BasicInfo { creation: 0, access: 0, write: 0, change: 0, attrs })
}

/// ハンドルが指している実体の完全パス（`\\?\C:\...` / `\\?\UNC\...` 形式。リンク・短い名前は解決済み）
fn final_path(f: &File) -> io::Result<PathBuf> {
    const VOLUME_NAME_DOS: u32 = 0;
    const VOLUME_NAME_NT: u32 = 2;
    match final_path_as(f, VOLUME_NAME_DOS) {
        Ok(p) => Ok(PathBuf::from(p)),
        // マウントマネージャに登録されていないボリューム（RAM ディスクのドライバなど）は、
        // ドライブ文字の形で返せずに失敗する。NT のデバイス名（\Device\…）で受け取り、
        // それを指しているドライブ文字を探して置き換える
        Err(e) => {
            let Ok(nt) = final_path_as(f, VOLUME_NAME_NT) else { return Err(e) };
            dos_path_of_nt(&nt.to_string_lossy()).ok_or(e)
        }
    }
}

fn final_path_as(f: &File, flags: u32) -> io::Result<OsString> {
    use std::os::windows::ffi::OsStringExt;
    let mut buf = vec![0u16; 512];
    loop {
        // FILE_NAME_NORMALIZED（0）| flags
        let n = unsafe { GetFinalPathNameByHandleW(raw(f), buf.as_mut_ptr(), buf.len() as u32, flags) } as usize;
        if n == 0 {
            return Err(io::Error::last_os_error());
        }
        if n < buf.len() {
            return Ok(OsString::from_wide(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

/// `\Device\…\dir` を、そのデバイスを指しているドライブ文字の `\\?\X:\dir` にする（見つからなければ None）
fn dos_path_of_nt(nt: &str) -> Option<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    for d in crate::fsutil::drives() {
        let name: Vec<u16> = format!("{}:", d).encode_utf16().chain(Some(0)).collect();
        let mut buf = vec![0u16; 1024];
        let n = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            continue;
        }
        // 複数の名前が \0 区切りで返る。最初のものが今の割り当て
        let dev = String::from_utf16_lossy(buf[..n].split(|&c| c == 0).next().unwrap_or(&[]));
        if dev.is_empty() || dev.len() > nt.len() || !nt.is_char_boundary(dev.len()) {
            continue;
        }
        let (head, rest) = nt.split_at(dev.len());
        if head.eq_ignore_ascii_case(&dev) && (rest.is_empty() || rest.starts_with('\\')) {
            return Some(PathBuf::from(format!(r"\\?\{}:{}", d, if rest.is_empty() { "\\" } else { rest })));
        }
    }
    None
}

/// ハンドルの対象を `new_path`（完全パス）へ名前変更する。既存があれば失敗する。
/// ファイル名だけを渡すとカレントディレクトリ基準になるため、必ず完全パスを渡すこと。
fn rename_handle(f: &File, new_path: &Path) -> io::Result<()> {
    if !new_path.is_absolute() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "rename_handle: 完全パスが必要です"));
    }
    let w: Vec<u16> = long_path_w(new_path).into_iter().take_while(|&c| c != 0).collect();
    let off_name = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let off_len = std::mem::offset_of!(FILE_RENAME_INFO, FileNameLength);
    let size = (off_name + (w.len() + 1) * 2).max(std::mem::size_of::<FILE_RENAME_INFO>());
    let mut buf = vec![0u64; size.div_ceil(8)]; // 0 埋め = ReplaceIfExists:FALSE, RootDirectory:NULL
    unsafe {
        let base = buf.as_mut_ptr() as *mut u8;
        *(base.add(off_len) as *mut u32) = (w.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(w.as_ptr(), base.add(off_name) as *mut u16, w.len());
        if SetFileInformationByHandle(raw(f), FileRenameInfo, base as *const _, size as u32) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// 開いているハンドルの対象を削除する（読み取り専用でも削除。ハンドルを閉じた時点で消える）
fn delete_handle(f: &File) -> io::Result<()> {
    // FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE
    if set_info(f, FileDispositionInfoEx, &0x11u32).is_ok() {
        return Ok(());
    }
    // 未対応のファイルシステム（ネットワーク共有など）：属性を外してから削除し、失敗したら戻す
    let attrs = f.metadata()?.file_attributes();
    let ro = attrs & ATTR_READONLY != 0;
    if ro {
        set_attrs_handle(f, attrs & !ATTR_READONLY)?;
    }
    match set_info(f, FileDispositionInfo, &1u8) {
        Ok(()) => Ok(()),
        Err(e) => {
            if ro {
                let _ = set_attrs_handle(f, attrs);
            }
            Err(e)
        }
    }
}

/// 一時ファイルなど自分で作ったものを削除する（読み取り専用・リンクでも可）。無ければ成功。
fn remove_own(p: &Path) -> io::Result<()> {
    match open_held(p) {
        Ok(f) => delete_handle(&f),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn path_eq(a: &Path, b: &Path) -> bool {
    disp_path(a).to_lowercase() == disp_path(b).to_lowercase()
}

/// `child` が `parent` の配下（または同一）か（文字列での判定。ID 判定の補助）
fn is_within_str(child: &Path, parent: &Path) -> bool {
    let c = disp_path(child).to_lowercase();
    let p = disp_path(parent).to_lowercase();
    let p = p.trim_end_matches('\\');
    c == p || c.starts_with(&format!("{}\\", p))
}

/// ディレクトリ `src` を `dest` へコピー／移動してよいか（自分自身の配下・同じ場所を拒否）
fn check_not_into_self(src: &Path, dest: &Path, target: Option<&Path>) -> Result<(), String> {
    let sid = file_id(src).map_err(|e| format!("コピー元を確認できません: {}", err_text(&e)))?;
    let canon = std::fs::canonicalize(dest).map_err(|e| format!("コピー先を確認できません: {}", err_text(&e)))?;
    // リンクを解決したコピー先の祖先にコピー元が含まれていないか
    for a in canon.ancestors() {
        match file_id(a) {
            Ok(id) if id_eq(&id, &sid) => return Err("自分自身の中へはコピー／移動できません".into()),
            _ => {}
        }
    }
    if let Ok(csrc) = std::fs::canonicalize(src) {
        if is_within_str(&canon, &csrc) {
            return Err("自分自身の中へはコピー／移動できません".into());
        }
    }
    let Some(target) = target else { return Ok(()) };
    match probe(target) {
        Ok(Some(_)) => {
            if let Ok(tid) = file_id(target) {
                if id_eq(&tid, &sid) {
                    return Err("コピー元とコピー先が同じです".into());
                }
            }
        }
        Ok(None) => {}
        Err(e) => return Err(format!("コピー先を確認できません: {}", err_text(&e))),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Win32 ラッパー

fn err_text(e: &io::Error) -> String {
    let jp = match e.raw_os_error() {
        Some(2) | Some(3) => "見つかりません",
        Some(5) => "アクセスが拒否されました",
        Some(32) | Some(33) => "他のプロセスが使用中です",
        Some(39) | Some(112) => "ディスクの空き容量が不足しています",
        Some(80) | Some(183) => "既に存在します",
        Some(145) => "ディレクトリが空ではありません",
        Some(1235) => "中断されました",
        Some(1314) => "権限がありません（シンボリックリンクの作成には開発者モードか管理者権限が必要です）",
        Some(53) | Some(64) | Some(67) | Some(1231) => "ネットワークに接続できません",
        _ => return e.to_string(),
    };
    format!("{} (os error {})", jp, e.raw_os_error().unwrap_or(0))
}

fn move_file_ex(from: &Path, to: &Path, flags: u32) -> io::Result<()> {
    let f = long_path_w(from);
    let t = long_path_w(to);
    if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), flags) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn is_exists_err(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(ERROR_FILE_EXISTS) | Some(ERROR_ALREADY_EXISTS))
}

/// 読み取り専用属性を解除。解除した場合は元の属性を返す（リンクには触れない）
fn clear_readonly(p: &Path) -> io::Result<Option<u32>> {
    let md = std::fs::symlink_metadata(p)?;
    if md.file_type().is_symlink() {
        return Ok(None);
    }
    let a = md.file_attributes();
    if a & ATTR_READONLY == 0 {
        return Ok(None);
    }
    let w = long_path_w(p);
    if unsafe { SetFileAttributesW(w.as_ptr(), a & !ATTR_READONLY) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Some(a))
}

/// `clear_readonly` で変えた属性を戻す
fn restore_attrs(p: &Path, saved: Option<u32>) -> Option<String> {
    let a = saved?;
    let w = long_path_w(p);
    if unsafe { SetFileAttributesW(w.as_ptr(), a) } == 0 {
        Some(format!("{}: 読み取り専用属性を元に戻せません: {}", disp_path(p), err_text(&io::Error::last_os_error())))
    } else {
        None
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_name(ext: &str) -> String {
    let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("~fdmodoki.{}.{}.{}", std::process::id(), n, ext)
}

fn temp_path(dir: &Path) -> PathBuf {
    dir.join(temp_name("tmp"))
}

struct CopyCtx {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    base: u64,
}

unsafe extern "system" fn copy_progress(
    _total: i64,
    transferred: i64,
    _stream_size: i64,
    _stream_transferred: i64,
    _stream_no: u32,
    _reason: u32,
    _hsrc: windows_sys::Win32::Foundation::HANDLE,
    _hdst: windows_sys::Win32::Foundation::HANDLE,
    data: *const core::ffi::c_void,
) -> u32 {
    let ctx = &*(data as *const CopyCtx);
    if let Ok(mut p) = ctx.progress.try_lock() {
        p.cur_done = transferred as u64;
        p.proc_bytes = ctx.base + transferred as u64;
    }
    if ctx.cancel.load(Ordering::Relaxed) {
        1 // PROGRESS_CANCEL
    } else {
        0 // PROGRESS_CONTINUE
    }
}

// ---------------------------------------------------------------------------

struct Worker {
    kind: JobKind,
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    answers: Receiver<Answer>,
    /// 「以降すべてに適用」で決まった方針
    policy: Option<Resolution>,
    /// 「以降全て」で選んだ名前を変えてコピーの決め方
    rename_rule: Option<RenameRule>,
    /// 同名のディレクトリの「以降全て」（中へ＝Overwrite か Skip）と名前の決め方。ファイルとは別に持つ
    dir_policy: Option<Resolution>,
    dir_rename_rule: Option<RenameRule>,
    /// 選んだディレクトリと同名のディレクトリがあれば尋ねる（false なら尋ねずに中へ。同じ場所へのコピーでは尋ねる）
    ask_same_dir: bool,
    /// 解凍する項目の指定（なければすべて）
    sel: Option<UnpackSel>,
    /// ごみ箱へ移すとき、完全な削除に同意を得た項目
    permanent: Vec<PathBuf>,
}

enum Flow {
    Continue,
    Abort,
}

enum Decision {
    Write { target: PathBuf, replace: Option<Snapshot> },
    Skip,
    Fail(String),
    Abort,
}

enum Commit {
    Done,
    /// 置き換え先が現れた／変わった：確認からやり直す
    Conflict,
    Failed(io::Error),
}

enum CopyErr {
    Cancelled,
    Io(io::Error),
}

enum Outcome {
    Ok,
    Skipped,
    Failed(String),
    Aborted,
}

impl Worker {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn p(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note_error(&self, msg: String) {
        self.p().errors.push(msg);
    }

    fn item_ok(&self, files: u64, bytes: u64) {
        let mut p = self.p();
        p.proc_files += files;
        p.ok_files += files;
        p.ok_bytes += bytes;
    }

    fn item_fail(&self, msg: String) {
        let mut p = self.p();
        p.proc_files += 1;
        p.failed += 1;
        p.errors.push(msg);
    }

    fn item_skip(&self, path: &Path) {
        let mut p = self.p();
        p.proc_files += 1;
        p.skipped += 1;
        p.skipped_items.push(disp_path(path));
    }

    fn run(&mut self, sources: Vec<PathBuf>, dest: Option<PathBuf>) {
        match self.kind {
            JobKind::Pack => return self.pack(&sources, dest.as_ref().expect("dest")),
            JobKind::Unpack => return self.unpack(&sources[0], dest.as_ref().expect("dest")),
            _ => {}
        }
        // 集計（見積もりなので列挙エラーはここでは報告しない。処理時に報告する）
        let (mut files, mut bytes) = (0u64, 0u64);
        for s in &sources {
            if self.cancelled() {
                return;
            }
            // ごみ箱へは選んだ項目ごとに移す（ネットワーク上やごみ箱の無いドライブのものは完全に削除するので中身も数える）
            if self.kind == JobKind::Recycle && !self.permanent.contains(s) {
                files += 1;
                continue;
            }
            self.count_tree(s, &mut files, &mut bytes);
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = format!("{}中", self.kind.label());
        }
        // コピー・移動先は最後まで保持し、確保した実体のパスへ書く
        let mut _dest_held = None;
        let dest = match dest {
            Some(d) if !matches!(self.kind, JobKind::Delete | JobKind::Recycle) => match hold_dest(&d) {
                Ok((h, real)) => {
                    _dest_held = Some(h);
                    Some(real)
                }
                Err(m) => return self.note_error(m),
            },
            d => d,
        };
        for s in &sources {
            if self.cancelled() {
                break;
            }
            let flow = match self.kind {
                JobKind::Delete => self.delete(s),
                JobKind::Recycle => self.recycle(s),
                JobKind::Pack | JobKind::Unpack => unreachable!(),
                JobKind::Copy | JobKind::Move => {
                    let dest = dest.as_ref().expect("dest");
                    let Some(name) = s.file_name() else {
                        self.item_fail(format!("{}: ルートは対象にできません", disp_path(s)));
                        continue;
                    };
                    let mut target = dest.join(name);
                    match probe(s) {
                        Ok(Some(m)) if kind_of(&m) == Kind::Dir => {
                            if let Err(msg) = check_not_into_self(s, dest, None) {
                                self.item_fail(format!("{}: {}", disp_path(s), msg));
                                continue;
                            }
                            // 同名のディレクトリがあれば、名前を変えるか中へかスキップかを尋ねる
                            target = match self.decide_dir(s, &target) {
                                Ok(Some(t)) => t,
                                Ok(None) => continue,
                                Err(()) => {
                                    self.cancel.store(true, Ordering::Relaxed);
                                    break;
                                }
                            };
                            if let Err(msg) = check_not_into_self(s, dest, Some(&target)) {
                                self.item_fail(format!("{}: {}", disp_path(s), msg));
                                continue;
                            }
                        }
                        _ => {}
                    }
                    if self.kind == JobKind::Copy {
                        self.copy_item(s, &target)
                    } else {
                        self.move_item(s, &target)
                    }
                }
            };
            if let Flow::Abort = flow {
                self.cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
    }

    fn count_tree(&self, p: &Path, files: &mut u64, bytes: &mut u64) {
        match probe(p) {
            Ok(Some(m)) => match kind_of(&m) {
                Kind::Dir => {
                    self.p().current = disp_path(p);
                    if let Ok(rd) = std::fs::read_dir(p) {
                        for e in rd.flatten() {
                            if self.cancelled() {
                                return;
                            }
                            self.count_tree(&e.path(), files, bytes);
                        }
                    }
                    if matches!(self.kind, JobKind::Delete | JobKind::Recycle) {
                        *files += 1; // ディレクトリ自体も削除対象
                    }
                }
                Kind::File => {
                    *files += 1;
                    *bytes += m.len();
                }
                _ => *files += 1,
            },
            _ => *files += 1,
        }
    }

    /// ディレクトリを列挙。列挙中のエラーも報告する。
    /// 戻り値: (名前一覧, 欠落なく列挙できたか)。開けなければ None。
    fn list_dir(&self, dir: &Path) -> Option<(Vec<OsString>, bool)> {
        let rd = match std::fs::read_dir(dir) {
            Ok(r) => r,
            Err(e) => {
                self.item_fail(format!("{}: 一覧を取得できません: {}", disp_path(dir), err_text(&e)));
                return None;
            }
        };
        let mut names = Vec::new();
        let mut complete = true;
        for e in rd {
            match e {
                Ok(e) => names.push(e.file_name()),
                Err(e) => {
                    complete = false;
                    self.item_fail(format!("{}: 一覧の取得中にエラー: {}", disp_path(dir), err_text(&e)));
                }
            }
        }
        names.sort();
        Some((names, complete))
    }

    /// コピー先ディレクトリを用意し、保持したハンドルを返す（実ディレクトリでなければ書き込まない）。
    /// ハンドルを持っている間はこのディレクトリをリンクへ差し替えられない。中へ書き終わるまで手放さないこと。
    /// 戻り値の bool は、ここで新しく作ったか（既にあったディレクトリなら false）
    fn prepare_dir(&self, dst: &Path) -> Result<(File, bool), String> {
        let created = self.prepare_dir_path(dst)?;
        // 確認から保持までの間に差し替えられていないか、保持したハンドルで確かめる
        let f = hold_dir(dst, false).map_err(|e| format!("{}: ディレクトリを確保できません: {}", disp_path(dst), err_text(&e)))?;
        Ok((f, created))
    }

    fn prepare_dir_path(&self, dst: &Path) -> Result<bool, String> {
        let check = |m: &Metadata| match kind_of(m) {
            Kind::Dir => Ok(false),
            Kind::DirLink => Err(format!("{}: リンク／ジャンクションのため中へは書き込みません", disp_path(dst))),
            _ => Err(format!("{}: 同名のファイルがあるためディレクトリを作成できません", disp_path(dst))),
        };
        match probe(dst) {
            Err(e) => Err(format!("{}: 確認できません: {}", disp_path(dst), err_text(&e))),
            Ok(Some(m)) => check(&m),
            Ok(None) => match std::fs::create_dir(dst) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match probe(dst) {
                    Ok(Some(m)) => check(&m),
                    _ => Err(format!("{}: {}", disp_path(dst), err_text(&e))),
                },
                Err(e) => Err(format!("{}: ディレクトリを作成できません: {}", disp_path(dst), err_text(&e))),
            },
        }
    }

    // ------------------------------------------------------------ 上書き判断

    /// UI に問い合わせて答えを待つ（中断されたら Abort）
    fn ask(&mut self, q: Question) -> Answer {
        self.p().question = Some(q);
        let ans = loop {
            match self.answers.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(a) => break a,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if self.cancelled() {
                        break Answer::Abort;
                    }
                }
                Err(_) => break Answer::Abort,
            }
        };
        self.p().question = None;
        ans
    }

    /// 選んだディレクトリのコピー・移動先に同名のディレクトリがある（同じ場所へのコピーも）とき、
    /// 名前を変える・中へコピー（移動）する・スキップするかを尋ねる。
    /// 戻り値は書き込む先（None ならスキップ・失敗を報告済み、Err は中止）
    fn decide_dir(&mut self, src: &Path, target: &Path) -> Result<Option<PathBuf>, ()> {
        let mut dst = target.to_path_buf();
        let orig = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let sid = file_id(src).ok();
        let mut rule_tried = false;
        loop {
            let md = match probe(&dst) {
                Ok(None) => return Ok(Some(dst)),
                Ok(Some(m)) => m,
                Err(e) => {
                    self.item_fail(format!("{}: コピー先を確認できません: {}", disp_path(&dst), err_text(&e)));
                    return Ok(None);
                }
            };
            // 同名のファイル・リンクは、書き込むときに報告する
            if kind_of(&md) != Kind::Dir {
                return Ok(Some(dst));
            }
            let same = match (&sid, file_id(&dst)) {
                (Some(a), Ok(b)) => id_eq(a, &b),
                _ => path_eq(src, &dst),
            };
            // WinFD と同じく尋ねずに中へ（中の同名のファイルで尋ねる）。自分自身へは重ねられないので尋ねる
            if !self.ask_same_dir && !same {
                return Ok(Some(dst));
            }
            if !rule_tried {
                rule_tried = true;
                if let Some(rule) = &self.dir_rename_rule {
                    if let Ok(n) = rule.apply(&orig) {
                        if n != orig {
                            dst = dst.with_file_name(n);
                            continue;
                        }
                    }
                }
            }
            // 「以降全て」：しないは同じ場所でも効く。中へは同じディレクトリには使わない
            match self.dir_policy {
                Some(Resolution::Skip) => {
                    self.item_skip(src);
                    return Ok(None);
                }
                Some(_) if !same => return Ok(Some(dst)),
                _ => {}
            }
            let info = |m: Option<Metadata>| FileInfo { size: 0, modified: m.and_then(|m| m.modified().ok()) };
            let ans = self.ask(Question {
                src: src.to_path_buf(),
                dst: dst.clone(),
                src_info: info(std::fs::metadata(src).ok()),
                dst_info: info(Some(md)),
                same,
                dir: true,
            });
            match ans {
                Answer::Abort => return Err(()),
                Answer::Rename { rule, all } => {
                    let cur = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    match rule.apply(&cur) {
                        Ok(n) => {
                            if all && rule.reusable() {
                                self.dir_rename_rule = Some(rule);
                                self.dir_policy = None;
                            }
                            dst = dst.with_file_name(n);
                        }
                        Err(e) => self.note_error(format!("{}: {}", cur, e)),
                    }
                }
                Answer::Resolve { res, all } => {
                    let res = if res == Resolution::Skip || same { Resolution::Skip } else { Resolution::Overwrite };
                    if all {
                        self.dir_policy = Some(res);
                        self.dir_rename_rule = None;
                    }
                    if res == Resolution::Skip {
                        self.item_skip(src);
                        return Ok(None);
                    }
                    return Ok(Some(dst));
                }
            }
        }
    }

    /// info はコピー元が実ファイルでないとき（書庫の中身など）の大きさ・日時
    fn decide(&mut self, src: &Path, dst: &Path, src_snap: Option<&Snapshot>, info: Option<&FileInfo>) -> Decision {
        let mut dst = dst.to_path_buf();
        let orig = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        // 「以降全て」の名前の決め方は 1 つのファイルに 1 回だけ使う（作った名前もあればそこで尋ねる）
        let mut rule_tried = false;
        loop {
            let md = match probe(&dst) {
                Ok(None) => return Decision::Write { target: dst, replace: None },
                Ok(Some(m)) => m,
                Err(e) => return Decision::Fail(format!("{}: コピー先を確認できません: {}", disp_path(&dst), err_text(&e))),
            };
            if matches!(kind_of(&md), Kind::Dir | Kind::DirLink) {
                return Decision::Fail(format!("{}: 同名のディレクトリがあります", disp_path(&dst)));
            }
            let dsnap = match snapshot(&dst) {
                Ok(s) => s,
                Err(e) => return Decision::Fail(format!("{}: コピー先を確認できません: {}", disp_path(&dst), err_text(&e))),
            };
            let same = src_snap.map(|s| id_eq(&s.id, &dsnap.id)).unwrap_or(false) || path_eq(src, &dst);
            let src_info = match info {
                Some(i) => i.clone(),
                None => FileInfo { size: src_snap.map(|s| s.size).unwrap_or(0), modified: src_snap.and_then(|s| s.modified) },
            };
            let apply = |res: Resolution, dst: PathBuf, dsnap: Snapshot| -> Decision {
                let write = match res {
                    Resolution::Overwrite => true,
                    Resolution::Skip => false,
                    Resolution::IfLarger => src_info.size > dsnap.size,
                    Resolution::IfSmaller => src_info.size < dsnap.size,
                    Resolution::IfNewer => match (src_info.modified, dsnap.modified) {
                        (Some(a), Some(b)) => a > b,
                        _ => false, // 判断できないときは上書きしない
                    },
                };
                if write { Decision::Write { target: dst, replace: Some(dsnap) } } else { Decision::Skip }
            };
            if !rule_tried {
                rule_tried = true;
                if let Some(rule) = &self.rename_rule {
                    if let Ok(n) = rule.apply(&orig) {
                        if n != orig {
                            dst = dst.with_file_name(n);
                            continue;
                        }
                    }
                }
            }
            // 「以降全て」：しないは同じファイルにも効く。上書きの仕方は同じファイルには使わない
            match self.policy {
                Some(Resolution::Skip) if same => return Decision::Skip,
                Some(pol) if !same => return apply(pol, dst, dsnap),
                _ => {}
            }
            // UI に問い合わせ
            let ans = self.ask(Question {
                src: src.to_path_buf(),
                dst: dst.clone(),
                src_info: src_info.clone(),
                dst_info: FileInfo { size: dsnap.size, modified: dsnap.modified },
                same,
                dir: false,
            });
            match ans {
                Answer::Abort => return Decision::Abort,
                Answer::Rename { rule, all } => {
                    let cur = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    match rule.apply(&cur) {
                        Ok(n) => {
                            if all && rule.reusable() {
                                self.rename_rule = Some(rule);
                                self.policy = None;
                            }
                            dst = dst.with_file_name(n);
                        }
                        Err(e) => {
                            self.note_error(format!("{}: {}", cur, e));
                            continue;
                        }
                    }
                }
                Answer::Resolve { res, all } => {
                    if same {
                        if res == Resolution::Skip {
                            if all {
                                self.policy = Some(res);
                                self.rename_rule = None;
                            }
                            return Decision::Skip;
                        }
                        return Decision::Fail(format!("{}: コピー元と同じファイルには上書きできません", disp_path(&dst)));
                    }
                    if all {
                        self.policy = Some(res);
                        self.rename_rule = None;
                    }
                    return apply(res, dst, dsnap);
                }
            }
        }
    }

    /// `from` を `target` へ名前変更で確定する
    fn commit(&self, from: &Path, target: &Path, replace: Option<&Snapshot>) -> Commit {
        let Some(snap) = replace else {
            // 新規：既存があれば失敗させる（確認後に作られたファイルを上書きしない）
            return match move_file_ex(from, target, MOVEFILE_WRITE_THROUGH) {
                Ok(()) => Commit::Done,
                Err(e) if is_exists_err(&e) => Commit::Conflict,
                Err(e) => Commit::Failed(e),
            };
        };
        // 上書き：対象をハンドルで保持してから承認時と同じか確かめ、
        // 同じハンドルで退避名へ移す → 新しいファイルを「既存があれば失敗」で置く → 退避した旧ファイルを削除。
        // 確認から削除まで同じハンドルなので、途中で差し替えられた別のファイルを上書き・削除することはない。
        let held = match open_held(target) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.commit(from, target, None),
            Err(e) => return Commit::Failed(e),
        };
        match snapshot_of(&held) {
            Err(e) => return Commit::Failed(e),
            Ok(now) if now != *snap => return Commit::Conflict,
            Ok(_) => {}
        }
        let Some(orig_name) = target.file_name() else {
            return Commit::Failed(io::Error::from_raw_os_error(123));
        };
        // 退避・復元先は、保持している実体が今ある場所から決める（完全パス）
        let dir = match final_path(&held) {
            Ok(p) => match p.parent() {
                Some(d) => d.to_path_buf(),
                None => return Commit::Failed(io::Error::from_raw_os_error(123)),
            },
            Err(e) => return Commit::Failed(e),
        };
        let orig_path = dir.join(orig_name);
        let mut bak = None;
        for _ in 0..16 {
            let n = temp_name("bak");
            match rename_handle(&held, &dir.join(&n)) {
                Ok(()) => {
                    bak = Some(n);
                    break;
                }
                Err(e) if is_exists_err(&e) => continue,
                Err(e) => return Commit::Failed(e),
            }
        }
        let Some(bak) = bak else {
            return Commit::Failed(io::Error::from_raw_os_error(ERROR_FILE_EXISTS));
        };
        let bak_path = dir.join(&bak);
        match move_file_ex(from, target, MOVEFILE_WRITE_THROUGH) {
            Ok(()) => {
                if let Err(e) = delete_handle(&held) {
                    self.note_error(format!(
                        "{}: 上書きは完了しましたが、元のファイルを削除できず {} として残しました: {}",
                        disp_path(target),
                        bak,
                        err_text(&e)
                    ));
                }
                Commit::Done
            }
            Err(e) => {
                // 元に戻す（戻せなければ退避名のまま残す。データは失われない）
                if let Err(e2) = rename_handle(&held, &orig_path) {
                    self.note_error(format!(
                        "{}: 元のファイルを {} へ退避したまま戻せませんでした: {}",
                        disp_path(target),
                        disp_path(&bak_path),
                        err_text(&e2)
                    ));
                }
                if is_exists_err(&e) { Commit::Conflict } else { Commit::Failed(e) }
            }
        }
    }

    /// 自分で作った一時ファイルを片付ける。消せなければ報告する。
    fn discard_temp(&self, t: &Path) {
        if let Err(e) = remove_own(t) {
            self.note_error(format!("{}: 一時ファイルを削除できません: {}", disp_path(t), err_text(&e)));
        }
    }

    /// 移動元をハンドルで保持したまま、コピー前の状態から変わっていないことを確かめて削除する
    fn delete_source_verified(&self, src: &Path, held: Option<File>, snap: &Snapshot) -> Result<(), String> {
        let held = match held {
            Some(f) => f,
            None => open_held(src).map_err(|e| err_text(&e))?,
        };
        match snapshot_of(&held) {
            Ok(now) if now == *snap => {}
            Ok(_) => return Err("コピー中に移動元が変更されたため、移動元は削除していません".into()),
            Err(e) => return Err(err_text(&e)),
        }
        delete_handle(&held).map_err(|e| err_text(&e))
    }

    /// コピー先と同じディレクトリの一時ファイルへコピーする
    fn copy_to_temp(&self, src: &Path, target: &Path, is_link: bool, base: u64) -> Result<PathBuf, CopyErr> {
        let dir = target.parent().unwrap_or(Path::new("."));
        if is_link {
            // リンク自体の複製。CopyFileExW(COPY_FILE_COPY_SYMLINK) は開発者モードでも管理者権限を
            // 要求する（os error 1314）ため、リンク先を読み取り、非特権作成を許可するフラグ付きで作り直す。
            let link_target = std::fs::read_link(src).map_err(CopyErr::Io)?;
            for _ in 0..16 {
                let tmp = temp_path(dir);
                match std::os::windows::fs::symlink_file(&link_target, &tmp) {
                    Ok(()) => return Ok(tmp),
                    Err(e) if is_exists_err(&e) => continue,
                    Err(e) => return Err(CopyErr::Io(e)),
                }
            }
            return Err(CopyErr::Io(io::Error::from_raw_os_error(ERROR_FILE_EXISTS)));
        }
        let flags = COPY_FILE_FAIL_IF_EXISTS;
        let ws = long_path_w(src);
        for _ in 0..16 {
            let tmp = temp_path(dir);
            let wt = long_path_w(&tmp);
            let ctx = CopyCtx { progress: self.progress.clone(), cancel: self.cancel.clone(), base };
            let ok = unsafe {
                CopyFileExW(ws.as_ptr(), wt.as_ptr(), Some(copy_progress), &ctx as *const CopyCtx as *const _, std::ptr::null_mut(), flags)
            };
            if ok != 0 {
                return Ok(tmp);
            }
            let e = io::Error::last_os_error();
            if is_exists_err(&e) {
                continue; // 一時ファイル名の衝突（自分のものではないので消さない）
            }
            self.discard_temp(&tmp);
            if self.cancelled() {
                return Err(CopyErr::Cancelled);
            }
            return Err(CopyErr::Io(e));
        }
        Err(CopyErr::Io(io::Error::from_raw_os_error(ERROR_FILE_EXISTS)))
    }

    /// ファイル（またはファイルへのリンク）を 1 つコピー／移動する
    fn transfer_file(&mut self, src: &Path, dst: &Path, kind: Kind, size: u64, is_move: bool) -> Flow {
        let base = {
            let mut p = self.p();
            p.current = disp_path(src);
            p.cur_size = size;
            p.cur_done = 0;
            p.proc_bytes
        };
        let src_snap = match snapshot(src) {
            Ok(s) => Some(s),
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        let is_link = kind == Kind::FileLink;
        let mut use_copy = !is_move;
        let mut dst = dst.to_path_buf();
        let mut tmp: Option<PathBuf> = None;
        // 別ボリュームへの移動中、移動元を保持するハンドル（書き込み・削除・名前変更をさせない）
        let mut src_held: Option<File> = None;
        let outcome = loop {
            if self.cancelled() {
                break Outcome::Aborted;
            }
            let (target, replace) = match self.decide(src, &dst, src_snap.as_ref(), None) {
                Decision::Skip => break Outcome::Skipped,
                Decision::Abort => break Outcome::Aborted,
                Decision::Fail(m) => break Outcome::Failed(m),
                Decision::Write { target, replace } => (target, replace),
            };
            // 移動：同じボリュームなら名前変更だけで済む
            if !use_copy {
                match self.commit(src, &target, replace.as_ref()) {
                    Commit::Done => break Outcome::Ok,
                    Commit::Conflict => {
                        dst = target;
                        continue;
                    }
                    Commit::Failed(e) if e.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE) => use_copy = true,
                    Commit::Failed(e) => break Outcome::Failed(format!("{}: {}", disp_path(src), err_text(&e))),
                }
            }
            if is_move && src_held.is_none() {
                // コピー前に移動元を確保し、問い合わせ時点から変わっていないことを確かめる
                match open_held(src) {
                    Ok(f) => match snapshot_of(&f) {
                        Ok(now) if Some(&now) == src_snap.as_ref() => src_held = Some(f),
                        Ok(_) => break Outcome::Failed(format!("{}: 移動元が変更されたため移動を中止しました", disp_path(src))),
                        Err(e) => break Outcome::Failed(format!("{}: {}", disp_path(src), err_text(&e))),
                    },
                    Err(e) => break Outcome::Failed(format!("{}: 移動元を確保できません: {}", disp_path(src), err_text(&e))),
                }
            }
            // 一時ファイルへコピー（名前変更で別ディレクトリにはならないので再利用できる）
            if tmp.as_ref().map(|t| t.parent() != target.parent()).unwrap_or(true) {
                if let Some(t) = tmp.take() {
                    self.discard_temp(&t);
                }
                match self.copy_to_temp(src, &target, is_link, base) {
                    Ok(t) => tmp = Some(t),
                    Err(CopyErr::Cancelled) => break Outcome::Aborted,
                    Err(CopyErr::Io(e)) => break Outcome::Failed(format!("{}: {}", disp_path(src), err_text(&e))),
                }
            }
            match self.commit(tmp.as_ref().unwrap(), &target, replace.as_ref()) {
                Commit::Done => {
                    tmp = None;
                    if !is_move {
                        break Outcome::Ok;
                    }
                    // 別ボリュームへの移動：コピー確定後、保持していた移動元を確認してから削除
                    let snap = src_snap.as_ref().expect("src_snap");
                    match self.delete_source_verified(src, src_held.take(), snap) {
                        Ok(()) => break Outcome::Ok,
                        Err(m) => {
                            break Outcome::Failed(format!(
                                "{}: コピー先は作成しましたが移動元を削除できません: {}",
                                disp_path(src),
                                m
                            ))
                        }
                    }
                }
                Commit::Conflict => {
                    dst = target;
                    continue;
                }
                Commit::Failed(e) => break Outcome::Failed(format!("{}: {}", disp_path(&target), err_text(&e))),
            }
        };
        drop(src_held);
        if let Some(t) = tmp {
            self.discard_temp(&t);
        }
        {
            let mut p = self.p();
            p.proc_bytes = base + size;
            p.cur_done = size;
        }
        match outcome {
            Outcome::Ok => self.item_ok(1, size),
            Outcome::Skipped => self.item_skip(src),
            Outcome::Failed(m) => self.item_fail(m),
            Outcome::Aborted => return Flow::Abort,
        }
        Flow::Continue
    }

    // ------------------------------------------------------------ copy

    fn copy_item(&mut self, src: &Path, dst: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        let md = match probe(src) {
            Ok(Some(m)) => m,
            Ok(None) => {
                self.item_fail(format!("{}: 見つかりません", disp_path(src)));
                return Flow::Continue;
            }
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        match kind_of(&md) {
            Kind::DirLink => {
                self.item_fail(format!("{}: ディレクトリへのリンク／ジャンクションのコピーには対応していません", disp_path(src)));
                Flow::Continue
            }
            k @ (Kind::File | Kind::FileLink) => {
                let size = if k == Kind::File { md.len() } else { 0 };
                self.transfer_file(src, dst, k, size, false)
            }
            Kind::Dir => {
                let (_held, created) = match self.prepare_dir(dst) {
                    Ok(h) => h,
                    Err(m) => {
                        self.item_fail(m);
                        return Flow::Continue;
                    }
                };
                let Some((names, _)) = self.list_dir(src) else { return Flow::Continue };
                for name in names {
                    if let Flow::Abort = self.copy_item(&src.join(&name), &dst.join(&name)) {
                        return Flow::Abort;
                    }
                }
                // 新しく作ったディレクトリは、中身を書き終えてからコピー元の日時に合わせる
                // （中へ書くと更新日時が変わるため最後に。既にあったディレクトリの日時は変えない）
                if created {
                    self.copy_dir_times(&md, dst);
                }
                Flow::Continue
            }
        }
    }

    // ------------------------------------------------------------ move

    fn move_item(&mut self, src: &Path, dst: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        let md = match probe(src) {
            Ok(Some(m)) => m,
            Ok(None) => {
                self.item_fail(format!("{}: 見つかりません", disp_path(src)));
                return Flow::Continue;
            }
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        match kind_of(&md) {
            k @ (Kind::File | Kind::FileLink) => {
                let size = if k == Kind::File { md.len() } else { 0 };
                self.transfer_file(src, dst, k, size, true)
            }
            Kind::DirLink => {
                // リンク自体の名前変更のみ（別ボリュームへは未対応）
                let r = match probe(dst) {
                    Ok(None) => move_file_ex(src, dst, 0).map_err(|e| match e.raw_os_error() {
                        Some(ERROR_NOT_SAME_DEVICE) => "リンク／ジャンクションは別のボリュームへ移動できません".to_string(),
                        _ if is_exists_err(&e) => "移動先に同名の項目があります".to_string(),
                        _ => err_text(&e),
                    }),
                    Ok(Some(_)) => Err("移動先に同名の項目があります".to_string()),
                    Err(e) => Err(format!("移動先を確認できません: {}", err_text(&e))),
                };
                match r {
                    Ok(()) => self.item_ok(1, 0),
                    Err(m) => self.item_fail(format!("{}: {}", disp_path(src), m)),
                }
                Flow::Continue
            }
            Kind::Dir => {
                match probe(dst) {
                    Err(e) => {
                        self.item_fail(format!("{}: 移動先を確認できません: {}", disp_path(dst), err_text(&e)));
                        return Flow::Continue;
                    }
                    Ok(None) => {
                        let (mut files, mut bytes) = (0, 0);
                        self.count_tree(src, &mut files, &mut bytes);
                        match move_file_ex(src, dst, 0) {
                            Ok(()) => {
                                self.item_ok(files, bytes);
                                self.p().proc_bytes += bytes;
                                return Flow::Continue;
                            }
                            // 別ボリューム、または直前に同名ができた：中身を 1 つずつ移動
                            Err(e) if e.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE) || is_exists_err(&e) => {}
                            Err(e) => {
                                self.item_fail(format!("{}: {}", disp_path(src), err_text(&e)));
                                return Flow::Continue;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                }
                self.move_dir_merge(src, dst)
            }
        }
    }

    /// ディレクトリの日時（更新・作成・アクセス）をコピー元に合わせる。失敗はコピーの失敗にはせず報告だけ
    fn copy_dir_times(&self, src_md: &Metadata, dst: &Path) {
        use std::fs::FileTimes;
        use std::os::windows::fs::FileTimesExt;
        let mut t = FileTimes::new();
        if let Ok(m) = src_md.modified() {
            t = t.set_modified(m);
        }
        if let Ok(a) = src_md.accessed() {
            t = t.set_accessed(a);
        }
        if let Ok(c) = src_md.created() {
            t = t.set_created(c);
        }
        let r = OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dst)
            .and_then(|f| f.set_times(t));
        if let Err(e) = r {
            self.note_error(format!("{}: ディレクトリの日時を合わせられません: {}", disp_path(dst), err_text(&e)));
        }
    }

    fn move_dir_merge(&mut self, src: &Path, dst: &Path) -> Flow {
        let src_md = std::fs::symlink_metadata(src).ok();
        let (_held, created) = match self.prepare_dir(dst) {
            Ok(h) => h,
            Err(m) => {
                self.item_fail(m);
                return Flow::Continue;
            }
        };
        let (f0, s0) = {
            let p = self.p();
            (p.failed, p.skipped)
        };
        let Some((names, complete)) = self.list_dir(src) else { return Flow::Continue };
        for name in names {
            if let Flow::Abort = self.move_item(&src.join(&name), &dst.join(&name)) {
                self.note_error(format!("{}: 中断したため移動元ディレクトリが残っています", disp_path(src)));
                return Flow::Abort;
            }
        }
        let (f1, s1) = {
            let p = self.p();
            (p.failed, p.skipped)
        };
        // 別ボリュームへの移動で新しく作ったディレクトリも、移動元の日時に合わせる
        if let (true, Some(m)) = (created, src_md.as_ref()) {
            self.copy_dir_times(m, dst);
        }
        if !complete || f1 > f0 || s1 > s0 {
            self.note_error(format!("{}: 移動していない項目があるため移動元ディレクトリを残しました", disp_path(src)));
            return Flow::Continue;
        }
        let saved = match clear_readonly(src) {
            Ok(s) => s,
            Err(e) => {
                self.note_error(format!("{}: 移動元ディレクトリを削除できません: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        if let Err(e) = std::fs::remove_dir(src) {
            if let Some(m) = restore_attrs(src, saved) {
                self.note_error(m);
            }
            self.note_error(format!("{}: 移動元ディレクトリを削除できません: {}", disp_path(src), err_text(&e)));
        }
        Flow::Continue
    }

    // ---------------------------------------------------------------- recycle

    /// ごみ箱へ移す。確認画面で完全な削除に同意を得たもの（ネットワーク上・ごみ箱の無いドライブのもの）は完全に削除する。
    /// ほかにごみ箱に入らないもの（大きすぎる・あとからごみ箱が使えなくなったなど）は、
    /// 黙って完全に消さないよう消さずに失敗にする
    fn recycle(&mut self, p: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        if self.permanent.iter().any(|q| q == p) {
            return self.delete(p);
        }
        match probe(p) {
            Ok(Some(_)) => {}
            Ok(None) => {
                self.item_fail(format!("{}: 見つかりません", disp_path(p)));
                return Flow::Continue;
            }
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(p), err_text(&e)));
                return Flow::Continue;
            }
        }
        self.p().current = disp_path(p);
        let (mut files, mut bytes) = (0, 0);
        self.count_tree(p, &mut files, &mut bytes);
        // 集計中に中断されたら移さない
        if self.cancelled() {
            return Flow::Abort;
        }
        let res = recycle::recycle(p, RECYCLE_OWNER.load(Ordering::Relaxed), &self.cancel);
        let gone = matches!(probe(p), Ok(None));
        match res {
            recycle::Recycled::Done if gone => self.item_ok(1, bytes),
            recycle::Recycled::Done => self.item_fail(format!("{}: ごみ箱へ移せません", disp_path(p))),
            recycle::Recycled::NotRecyclable => self.item_fail(format!(
                "{}: ごみ箱に入らないので削除しませんでした（大きすぎるなど。完全に消すには設定 delete_recycle=false）",
                disp_path(p)
            )),
            recycle::Recycled::Failed(m) => self.item_fail(format!("{}: ごみ箱へ移せません: {}", disp_path(p), m)),
            recycle::Recycled::Cancelled if gone => self.item_ok(1, bytes),
            recycle::Recycled::Cancelled => return Flow::Abort,
        }
        Flow::Continue
    }

    // ---------------------------------------------------------------- delete

    fn delete(&mut self, p: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        let md = match probe(p) {
            Ok(Some(m)) => m,
            Ok(None) => {
                self.item_fail(format!("{}: 見つかりません", disp_path(p)));
                return Flow::Continue;
            }
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(p), err_text(&e)));
                return Flow::Continue;
            }
        };
        self.p().current = disp_path(p);
        let kind = kind_of(&md);
        let size = if kind == Kind::File { md.len() } else { 0 };
        if kind == Kind::Dir {
            let Some((names, _)) = self.list_dir(p) else { return Flow::Continue };
            for name in names {
                if let Flow::Abort = self.delete(&p.join(&name)) {
                    return Flow::Abort;
                }
            }
        }
        let saved = match clear_readonly(p) {
            Ok(s) => s,
            Err(e) => {
                self.item_fail(format!("{}: 読み取り専用属性を解除できません: {}", disp_path(p), err_text(&e)));
                return Flow::Continue;
            }
        };
        let res = match kind {
            // ディレクトリへのリンクはリンク自体だけを削除（リンク先の中身は消さない）
            Kind::Dir | Kind::DirLink => std::fs::remove_dir(p),
            Kind::File | Kind::FileLink => std::fs::remove_file(p),
        };
        self.p().proc_bytes += size;
        match res {
            Ok(()) => self.item_ok(1, size),
            Err(e) => {
                if let Some(m) = restore_attrs(p, saved) {
                    self.note_error(m);
                }
                self.item_fail(format!("{}: {}", disp_path(p), err_text(&e)));
            }
        }
        Flow::Continue
    }
}

mod archive;
mod lha;
mod recycle;
pub use archive::{archive_format, list_archive, pack_ext, read_archive_entry, ArcItem, ArchiveFormat};
/// ごみ箱へ移すときに Windows が何か出すときの持ち主ウィンドウ（メインウィンドウ）
pub static RECYCLE_OWNER: AtomicIsize = AtomicIsize::new(0);

// ---------------------------------------------------------------------------
// テスト（実ファイルで確認する。%TEMP% 配下に作業フォルダを作って片付ける）

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> TempDir {
            Self::new_in(&std::env::temp_dir(), tag)
        }
        fn new_in(base: &Path, tag: &str) -> TempDir {
            let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = base.join(format!("fdmodoki-test-{}-{}-{}", tag, std::process::id(), n));
            std::fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
        fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        /// 一時ファイル・退避ファイルが残っていないか
        fn leftovers(&self) -> Vec<String> {
            let mut v = Vec::new();
            for e in walk(&self.0) {
                let n = e.file_name().unwrap().to_string_lossy().to_string();
                if n.starts_with("~fdmodoki.") {
                    v.push(n);
                }
            }
            v
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            for e in walk(&self.0) {
                let _ = set_readonly(&e, false);
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn walk(p: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                let ep = e.path();
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    out.extend(walk(&ep));
                }
                out.push(ep);
            }
        }
        out
    }

    fn write(p: &Path, s: &str) {
        std::fs::write(p, s).unwrap();
    }

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    fn set_readonly(p: &Path, ro: bool) -> io::Result<()> {
        let mut perm = std::fs::metadata(p)?.permissions();
        perm.set_readonly(ro);
        std::fs::set_permissions(p, perm)
    }

    fn worker() -> (Worker, Sender<Answer>) {
        let (tx, rx) = channel();
        let w = Worker {
            kind: JobKind::Copy,
            progress: Arc::new(Mutex::new(Progress::default())),
            cancel: Arc::new(AtomicBool::new(false)),
            answers: rx,
            policy: None,
            rename_rule: None,
            dir_policy: None,
            dir_rename_rule: None,
            ask_same_dir: true,
            sel: None,
            permanent: Vec::new(),
        };
        (w, tx)
    }

    /// 他プロセスが共有なしで開いている状態を模す
    fn lock_exclusive(p: &Path) -> File {
        OpenOptions::new().read(true).share_mode(0).open(p).unwrap()
    }

    /// ジョブを最後まで動かす。問い合わせには `answer` で答える。
    fn run_job(kind: JobKind, src: Vec<PathBuf>, dest: Option<PathBuf>, answer: impl Fn(&Question) -> Answer) -> Progress {
        run_job_sel(kind, src, dest, None, answer)
    }

    fn run_job_sel(kind: JobKind, src: Vec<PathBuf>, dest: Option<PathBuf>, sel: Option<UnpackSel>, answer: impl Fn(&Question) -> Answer) -> Progress {
        finish_job(Job::start_with(kind, src, dest, sel), answer)
    }

    fn finish_job(job: Job, answer: impl Fn(&Question) -> Answer) -> Progress {
        let t0 = Instant::now();
        loop {
            let q = {
                let p = job.progress.lock().unwrap();
                if p.finished {
                    break;
                }
                p.question.clone()
            };
            if let Some(q) = q {
                job.progress.lock().unwrap().question = None;
                job.answer_tx.send(answer(&q)).unwrap();
            }
            assert!(t0.elapsed() < Duration::from_secs(120), "ジョブが終わらない");
            std::thread::sleep(Duration::from_millis(5));
        }
        let p = std::mem::take(&mut *job.progress.lock().unwrap());
        p
    }

    fn overwrite(_: &Question) -> Answer {
        Answer::Resolve { res: Resolution::Overwrite, all: false }
    }

    /// ドライブ文字の形で実体のパスを返せないボリューム（マウントマネージャに登録されていない RAM ディスクなど）の
    /// ための NT デバイス名 → ドライブ文字の変換が、普通のドライブでも同じ結果になる
    #[test]
    fn nt_device_path_maps_back_to_drive_letter() {
        let d = TempDir::new("ntpath");
        std::fs::create_dir_all(d.path("sub")).unwrap();
        let f = hold_dir(&d.path("sub"), true).unwrap();
        let dos = PathBuf::from(final_path_as(&f, 0).unwrap());
        let nt = final_path_as(&f, 2).unwrap().to_string_lossy().to_string();
        assert!(nt.starts_with(r"\Device\"), "{}", nt);
        assert_eq!(dos_path_of_nt(&nt).as_deref(), Some(dos.as_path()));
        assert_eq!(final_path(&f).unwrap(), dos);
        assert_eq!(dos_path_of_nt(r"\Device\NoSuchDevice-fdmodoki\x"), None);
    }

    /// ごみ箱へ移す。本当のごみ箱に入るので FDMODOKI_TEST_RECYCLE があるときだけ
    #[test]
    fn recycle_moves_to_recycle_bin() {
        if std::env::var_os("FDMODOKI_TEST_RECYCLE").is_none() {
            return;
        }
        let d = TempDir::new("rcy");
        let f = d.path("fdmodoki-recycle-test.txt");
        write(&f, "x");
        std::fs::create_dir_all(d.path("sub")).unwrap();
        write(&d.path("sub").join("y.txt"), "y");
        let p = run_job(JobKind::Recycle, vec![f.clone(), d.path("sub"), d.path("none")], None, overwrite);
        assert_eq!((p.ok_files, p.failed), (2, 1), "{:?}", p.errors);
        assert!(!f.exists() && !d.path("sub").exists());
    }

    /// ごみ箱の無いネットワークドライブでは完全に削除する（確認ダイアログでその旨を出す）。FDMODOKI_TEST_NETDRIVE='Z:' のときだけ
    #[test]
    fn recycle_deletes_on_network_drive() {
        let Ok(drv) = std::env::var("FDMODOKI_TEST_NETDRIVE") else {
            test_note!("省略: FDMODOKI_TEST_NETDRIVE が未設定");
            return;
        };
        let d = TempDir::new_in(&PathBuf::from(format!("{}\\", drv.trim_end_matches('\\'))), "rcynet");
        assert!(crate::fsutil::is_remote(&d.0));
        let f = d.path("del.txt");
        write(&f, "x");
        std::fs::create_dir_all(d.path("sub")).unwrap();
        write(&d.path("sub").join("y.txt"), "y");
        let both = vec![f.clone(), d.path("sub")];
        let p = finish_job(Job::start_recycle(both.clone(), both), overwrite);
        // ファイル 1 + ディレクトリの中身 1 + ディレクトリ 1
        assert_eq!((p.ok_files, p.failed, p.total_files), (3, 0, 3), "{:?}", p.errors);
        assert!(!f.exists() && !d.path("sub").exists());
    }

    /// 普通のドライブにはごみ箱がある。ごみ箱の無いドライブ（LMDisk の RAM ディスクなど）では完全に削除する。
    /// 後者は FDMODOKI_TEST_NOBIN_DRIVE='L:' のときだけ
    #[test]
    fn recycle_deletes_on_drive_without_recycle_bin() {
        let d = TempDir::new("rcybin");
        assert!(crate::fsutil::RecycleBins::default().has(&d.0));
        let Ok(drv) = std::env::var("FDMODOKI_TEST_NOBIN_DRIVE") else {
            test_note!("省略: FDMODOKI_TEST_NOBIN_DRIVE が未設定");
            return;
        };
        let d = TempDir::new_in(&PathBuf::from(format!("{}\\", drv.trim_end_matches('\\'))), "rcynobin");
        let mut bins = crate::fsutil::RecycleBins::default();
        assert!(!bins.has(&d.0));
        assert_eq!(bins.missing(std::slice::from_ref(&d.0)).len(), 1);
        let f = d.path("del.txt");
        write(&f, "x");
        std::fs::create_dir_all(d.path("sub")).unwrap();
        write(&d.path("sub").join("y.txt"), "y");
        let both = vec![f.clone(), d.path("sub")];
        // 完全な削除に同意を得ていなければ、ごみ箱へ入らないので消さない
        let p = finish_job(Job::start_recycle(both.clone(), Vec::new()), overwrite);
        assert_eq!((p.ok_files, p.failed), (0, 2), "{:?}", p.errors);
        assert!(p.errors.iter().all(|e| e.contains("削除しませんでした")), "{:?}", p.errors);
        assert!(f.exists() && d.path("sub").join("y.txt").exists());
        // 同意を得たものだけ完全に削除する
        let p = finish_job(Job::start_recycle(both, vec![f.clone()]), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 1), "{:?}", p.errors);
        assert!(!f.exists() && d.path("sub").join("y.txt").exists());
    }

    /// 集計中・Windows の処理の前に中断されていれば、ごみ箱へ移さない（ごみ箱は使わないので常に動く）
    #[test]
    fn recycle_stops_when_cancelled() {
        let d = TempDir::new("rcycan");
        std::fs::create_dir_all(d.path("dir")).unwrap();
        write(&d.path("dir").join("a.txt"), "a");
        let (mut w, _tx) = worker();
        w.cancel.store(true, Ordering::Relaxed);
        assert!(matches!(w.recycle(&d.path("dir")), Flow::Abort));
        assert!(d.path("dir").join("a.txt").exists());
        // Windows の処理に入ってからの中断（PreDeleteItem で断る）
        let r = recycle::recycle(&d.path("dir"), 0, &Arc::new(AtomicBool::new(true)));
        assert!(matches!(r, recycle::Recycled::Cancelled));
        assert!(d.path("dir").join("a.txt").exists());
    }

    /// 選んだファイルだけを移す（review.htm と一緒に review_files を移さない）。本当のごみ箱に入るので FDMODOKI_TEST_RECYCLE があるときだけ
    #[test]
    fn recycle_leaves_connected_files() {
        if std::env::var_os("FDMODOKI_TEST_RECYCLE").is_none() {
            return;
        }
        let d = TempDir::new("rcycon");
        write(&d.path("review.htm"), "<html></html>");
        std::fs::create_dir_all(d.path("review_files")).unwrap();
        write(&d.path("review_files").join("a.css"), "x");
        let p = run_job(JobKind::Recycle, vec![d.path("review.htm")], None, overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert!(!d.path("review.htm").exists());
        assert!(d.path("review_files").join("a.css").exists());
    }

    #[test]
    fn rename_rules() {
        let r = |text: &str, case: Case, name: &str| RenameRule::new(text, "a.txt", case).and_then(|r| r.apply(name));
        assert_eq!(r(r"/(.*)\.TXT$/$1.bak/i", Case::Keep, "Note.txt").unwrap(), "Note.bak");
        assert_eq!(r("/a/b/", Case::Keep, "banana").unwrap(), "bbnana");
        assert_eq!(r("/a/b/g", Case::Keep, "banana").unwrap(), "bbnbnb");
        assert_eq!(r("/^/copy_/", Case::Keep, "x.txt").unwrap(), "copy_x.txt");
        assert_eq!(r(r"/^(.*)(\..*)$/$1_old$2/", Case::Keep, "build.rs").unwrap(), "build_old.rs");
        assert_eq!(r(r"/(?<b>.*)\.rs/${b}-2.rs/", Case::Keep, "build.rs").unwrap(), "build-2.rs");
        assert_eq!(r(r"/\.rs/$$.rs/", Case::Keep, "build.rs").unwrap(), "build$.rs");
        assert_eq!(r("a.txt", Case::Upper, "a.txt").unwrap(), "A.TXT");
        assert_eq!(r("hello WORLD.TXT", Case::Capital, "a.txt").unwrap(), "Hello world.txt");
        assert_eq!(r("b.txt", Case::Lower, "a.txt").unwrap(), "b.txt");
        assert!(r("/z/y/", Case::Keep, "a.txt").is_err()); // 一致しない
        assert!(r("/[/x/", Case::Keep, "a.txt").is_err());
        assert!(r("/a/b/z", Case::Keep, "a.txt").is_err());
        assert!(r("/a/", Case::Keep, "a.txt").is_ok()); // 置換後が空でもよい（/a// と同じ）
        assert!(r("a:b", Case::Keep, "a.txt").is_err());
        assert!(r("/.*/x./", Case::Keep, "a.txt").is_err());
        assert!(RenameRule::new("/a/b/", "a.txt", Case::Keep).unwrap().reusable());
        assert!(RenameRule::new("a.txt", "a.txt", Case::Upper).unwrap().reusable());
        assert!(!RenameRule::new("b.txt", "a.txt", Case::Keep).unwrap().reusable());
    }

    #[test]
    fn conflict_by_size_and_rename_for_all() {
        let d = TempDir::new("cfr");
        let (s, t) = (d.path("s"), d.path("t"));
        std::fs::create_dir_all(&s).unwrap();
        std::fs::create_dir_all(&t).unwrap();
        write(&s.join("a.txt"), "LONGER");
        write(&t.join("a.txt"), "x");
        write(&s.join("b.txt"), "x");
        write(&t.join("b.txt"), "LONG");
        let srcs = vec![s.join("a.txt"), s.join("b.txt")];
        let asked = std::cell::Cell::new(0);
        // 大きい場合にコピー（以降全て）：a は上書き、b はそのまま。尋ねるのは 1 回
        let p = run_job(JobKind::Copy, srcs.clone(), Some(t.clone()), |_| {
            asked.set(asked.get() + 1);
            Answer::Resolve { res: Resolution::IfLarger, all: true }
        });
        assert_eq!((asked.get(), p.skipped), (1, 1));
        assert_eq!((read(&t.join("a.txt")), read(&t.join("b.txt"))), ("LONGER".into(), "LONG".into()));
        // 小さい場合にコピー：a は同じ大きさなのでそのまま、b は上書き
        run_job(JobKind::Copy, srcs.clone(), Some(t.clone()), |_| Answer::Resolve { res: Resolution::IfSmaller, all: true });
        assert_eq!(read(&t.join("b.txt")), "x");
        // 正規表現で名前を変えてコピー（以降全て）：尋ねるのは 1 回
        let rule = RenameRule::new(r"/\.txt$/_old.txt/", "a.txt", Case::Keep).unwrap();
        asked.set(0);
        run_job(JobKind::Copy, srcs.clone(), Some(t.clone()), |_| {
            asked.set(asked.get() + 1);
            Answer::Rename { rule: rule.clone(), all: true }
        });
        assert_eq!(asked.get(), 1);
        assert_eq!((read(&t.join("a_old.txt")), read(&t.join("b_old.txt"))), ("LONGER".into(), "x".into()));
        // 作った名前もあるときは、そのファイルについてまた尋ねる
        asked.set(0);
        let p = run_job(JobKind::Copy, srcs, Some(t.clone()), |q| {
            asked.set(asked.get() + 1);
            if asked.get() == 1 {
                Answer::Rename { rule: rule.clone(), all: true }
            } else {
                assert!(q.dst.ends_with("a_old.txt") || q.dst.ends_with("b_old.txt"), "{:?}", q.dst);
                Answer::Resolve { res: Resolution::Skip, all: false }
            }
        });
        assert_eq!((asked.get(), p.skipped), (3, 2));
    }
    // ------------------------------------------------------------ 上書きの確定

    #[test]
    fn replace_ok_readonly_target() {
        let d = TempDir::new("rep");
        let (tmp, tgt) = (d.path("~fdmodoki.x.tmp"), d.path("a.txt"));
        write(&tmp, "NEW");
        write(&tgt, "OLD");
        set_readonly(&tgt, true).unwrap();
        let snap = snapshot(&tgt).unwrap();
        let (w, _tx) = worker();
        assert!(matches!(w.commit(&tmp, &tgt, Some(&snap)), Commit::Done));
        assert_eq!(read(&tgt), "NEW");
        assert!(!tmp.exists());
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        assert!(w.p().errors.is_empty(), "{:?}", w.p().errors);
    }

    #[test]
    fn replace_refused_when_target_modified() {
        let d = TempDir::new("mod");
        let (tmp, tgt) = (d.path("~fdmodoki.x.tmp"), d.path("a.txt"));
        write(&tmp, "NEW");
        write(&tgt, "OLD");
        let snap = snapshot(&tgt).unwrap();
        write(&tgt, "CHANGED BY OTHER APP");
        let (w, _tx) = worker();
        assert!(matches!(w.commit(&tmp, &tgt, Some(&snap)), Commit::Conflict));
        assert_eq!(read(&tgt), "CHANGED BY OTHER APP");
        assert!(tmp.exists());
    }

    #[test]
    fn replace_refused_when_target_swapped() {
        // 承認後に同じ名前・同じ内容・同じ更新日時の別ファイルへ差し替えられた
        let d = TempDir::new("swap");
        let (tmp, tgt) = (d.path("~fdmodoki.x.tmp"), d.path("a.txt"));
        write(&tmp, "NEW");
        write(&tgt, "OLD");
        let snap = snapshot(&tgt).unwrap();
        let mtime = std::fs::metadata(&tgt).unwrap().modified().unwrap();
        std::fs::remove_file(&tgt).unwrap();
        write(&tgt, "OLD");
        File::options().write(true).open(&tgt).unwrap().set_modified(mtime).unwrap();
        let (w, _tx) = worker();
        assert!(matches!(w.commit(&tmp, &tgt, Some(&snap)), Commit::Conflict));
        assert_eq!(read(&tgt), "OLD");
    }

    #[test]
    fn replace_fails_safely_when_target_in_use() {
        let d = TempDir::new("lock");
        let (tmp, tgt) = (d.path("~fdmodoki.x.tmp"), d.path("a.txt"));
        write(&tmp, "NEW");
        write(&tgt, "OLD");
        let snap = snapshot(&tgt).unwrap();
        let lock = lock_exclusive(&tgt);
        let (w, _tx) = worker();
        assert!(matches!(w.commit(&tmp, &tgt, Some(&snap)), Commit::Failed(_)));
        drop(lock);
        assert_eq!(read(&tgt), "OLD");
        assert_eq!(d.leftovers(), vec!["~fdmodoki.x.tmp".to_string()]); // 退避ファイルは無い
    }

    #[test]
    fn held_target_cannot_be_written_by_others() {
        let d = TempDir::new("held");
        let tgt = d.path("a.txt");
        write(&tgt, "OLD");
        let held = open_held(&tgt).unwrap();
        assert!(OpenOptions::new().write(true).open(&tgt).is_err());
        assert!(std::fs::rename(&tgt, d.path("b.txt")).is_err());
        drop(held);
        // 書き込み中のファイルは確保できない
        let mut wr = OpenOptions::new().write(true).open(&tgt).unwrap();
        wr.write_all(b"x").unwrap();
        assert!(open_held(&tgt).is_err());
    }

    #[test]
    fn new_file_does_not_overwrite_appeared_file() {
        let d = TempDir::new("new");
        let (tmp, tgt) = (d.path("~fdmodoki.x.tmp"), d.path("a.txt"));
        write(&tmp, "NEW");
        write(&tgt, "APPEARED");
        let (w, _tx) = worker();
        assert!(matches!(w.commit(&tmp, &tgt, None), Commit::Conflict));
        assert_eq!(read(&tgt), "APPEARED");
    }

    // ------------------------------------------------------------ 移動元の削除

    #[test]
    fn move_source_not_deleted_if_changed() {
        let d = TempDir::new("msrc");
        let src = d.path("s.txt");
        write(&src, "V1");
        let snap = snapshot(&src).unwrap();
        write(&src, "V2 - updated after copy");
        let (w, _tx) = worker();
        assert!(w.delete_source_verified(&src, None, &snap).is_err());
        assert_eq!(read(&src), "V2 - updated after copy");
    }

    #[test]
    fn move_source_deleted_if_unchanged_even_readonly() {
        let d = TempDir::new("msrc2");
        let src = d.path("s.txt");
        write(&src, "V1");
        set_readonly(&src, true).unwrap();
        let snap = snapshot(&src).unwrap();
        let (w, _tx) = worker();
        let held = open_held(&src).unwrap();
        w.delete_source_verified(&src, Some(held), &snap).unwrap();
        assert!(!src.exists());
    }

    // ------------------------------------------------------------ 一時ファイルの後始末

    #[test]
    fn readonly_temp_is_removed() {
        let d = TempDir::new("rotmp");
        let t = d.path("~fdmodoki.y.tmp");
        write(&t, "x");
        set_readonly(&t, true).unwrap();
        let (w, _tx) = worker();
        w.discard_temp(&t);
        assert!(!t.exists());
        assert!(w.p().errors.is_empty());
        w.discard_temp(&t); // 既に無くてもエラーにしない
        assert!(w.p().errors.is_empty());
    }

    #[test]
    fn readonly_source_copy_conflict_skip_leaves_no_temp() {
        // 読み取り専用のファイルをコピーした一時ファイルが、スキップ後に残らないこと
        let d = TempDir::new("roskip");
        std::fs::create_dir(d.path("dst")).unwrap();
        let src = d.path("a.txt");
        write(&src, "NEW");
        set_readonly(&src, true).unwrap();
        let (w, _tx) = worker();
        // 上書き承認 → 一時ファイルへコピー → 確定前に対象が変わって競合 → スキップ、の流れを再現
        let tgt = d.path("dst").join("a.txt");
        write(&tgt, "OLD");
        let snap = snapshot(&tgt).unwrap();
        let tmp = match w.copy_to_temp(&src, &tgt, false, 0) {
            Ok(t) => t,
            Err(_) => panic!("copy_to_temp"),
        };
        assert!(std::fs::metadata(&tmp).unwrap().permissions().readonly());
        write(&tgt, "CHANGED");
        assert!(matches!(w.commit(&tmp, &tgt, Some(&snap)), Commit::Conflict));
        w.discard_temp(&tmp);
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        assert_eq!(read(&tgt), "CHANGED");
    }

    // ------------------------------------------------------------ ジョブ全体

    #[test]
    fn job_copy_overwrite_and_new() {
        let d = TempDir::new("job");
        std::fs::create_dir(d.path("dst")).unwrap();
        write(&d.path("a.txt"), "NEW-A");
        write(&d.path("b.txt"), "NEW-B");
        write(&d.path("dst").join("a.txt"), "OLD-A");
        let p = run_job(JobKind::Copy, vec![d.path("a.txt"), d.path("b.txt")], Some(d.path("dst")), overwrite);
        assert_eq!((p.ok_files, p.failed, p.skipped), (2, 0, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("dst").join("a.txt")), "NEW-A");
        assert_eq!(read(&d.path("dst").join("b.txt")), "NEW-B");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn job_copy_cancel_keeps_original() {
        let d = TempDir::new("cancel");
        std::fs::create_dir(d.path("dst")).unwrap();
        let big = d.path("big.bin");
        {
            let f = File::create(&big).unwrap();
            let chunk = vec![0x5Au8; 1 << 20];
            let mut f = std::io::BufWriter::new(f);
            for _ in 0..512 {
                f.write_all(&chunk).unwrap();
            }
        }
        write(&d.path("dst").join("big.bin"), "ORIGINAL");
        let job = Job::start(JobKind::Copy, vec![big.clone()], Some(d.path("dst")));
        let t0 = Instant::now();
        loop {
            let (fin, q, done) = {
                let p = job.progress.lock().unwrap();
                (p.finished, p.question.is_some(), p.cur_done)
            };
            if fin {
                break;
            }
            if q {
                job.progress.lock().unwrap().question = None;
                job.answer_tx.send(Answer::Resolve { res: Resolution::Overwrite, all: false }).unwrap();
            }
            if done > 0 {
                job.cancel.store(true, Ordering::Relaxed);
            }
            assert!(t0.elapsed() < Duration::from_secs(120));
            std::thread::sleep(Duration::from_millis(1));
        }
        let p = job.progress.lock().unwrap();
        assert!(p.cancelled);
        assert_eq!(p.ok_files, 0, "中断前にコピーが終わってしまった");
        assert_eq!(read(&d.path("dst").join("big.bin")), "ORIGINAL");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn job_copy_into_self_via_junction_refused() {
        let d = TempDir::new("self");
        std::fs::create_dir(d.path("src")).unwrap();
        write(&d.path("src").join("f.txt"), "x");
        let st = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(d.path("J"))
            .arg(d.path("src"))
            .output()
            .unwrap();
        if !st.status.success() {
            test_note!("ジャンクションを作成できないため省略: {}", String::from_utf8_lossy(&st.stderr));
            return;
        }
        let p = run_job(JobKind::Copy, vec![d.path("src")], Some(d.path("J")), overwrite);
        assert_eq!(p.failed, 1, "{:?}", p.errors);
        assert!(!d.path("src").join("src").exists());
    }

    #[test]
    fn job_move_locked_source_cross_volume() {
        // 別ボリュームの代わりに \\localhost\C$ 経由のパスを使う（使えない環境では省略）
        let d = TempDir::new("mv");
        let local = d.0.display().to_string();
        let Some(rest) = local.strip_prefix("C:\\").or_else(|| local.strip_prefix("c:\\")) else { return };
        let unc = PathBuf::from(format!("\\\\localhost\\C$\\{}", rest));
        if std::fs::metadata(&unc).is_err() {
            test_note!("\\\\localhost\\C$ が使えないため省略");
            return;
        }
        std::fs::create_dir(d.path("dst")).unwrap();
        let dst_unc = unc.join("dst");
        // (1) 通常の移動：コピー後に移動元が消える。読み取り専用でも可
        write(&d.path("a.txt"), "A");
        set_readonly(&d.path("a.txt"), true).unwrap();
        let p = run_job(JobKind::Move, vec![d.path("a.txt")], Some(dst_unc.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert!(!d.path("a.txt").exists());
        assert_eq!(read(&d.path("dst").join("a.txt")), "A");
        // (2) 他のプロセスが書き込み中の移動元は確保できず、何もしない
        write(&d.path("b.txt"), "B");
        let wr = OpenOptions::new().write(true).open(d.path("b.txt")).unwrap();
        let p = run_job(JobKind::Move, vec![d.path("b.txt")], Some(dst_unc.clone()), overwrite);
        drop(wr);
        assert_eq!((p.ok_files, p.failed), (0, 1), "{:?}", p.errors);
        assert_eq!(read(&d.path("b.txt")), "B");
        assert!(!d.path("dst").join("b.txt").exists());
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    // ------------------------------------------------------------ 名前変更の基準ディレクトリ

    #[test]
    fn rename_handle_uses_full_path() {
        let d = TempDir::new("ren");
        let a = d.path("a.txt");
        write(&a, "A");
        let f = open_held(&a).unwrap();
        // 相対名は受け付けない（カレントディレクトリ基準になるため）
        assert!(rename_handle(&f, Path::new("b.txt")).is_err());
        let dir = final_path(&f).unwrap().parent().unwrap().to_path_buf();
        rename_handle(&f, &dir.join("b.txt")).unwrap();
        drop(f);
        assert_eq!(read(&d.path("b.txt")), "A");
        assert!(!Path::new("b.txt").exists());
    }

    /// 上書きの確定がカレントディレクトリに依存しないこと。
    /// このテスト自身を、書き込めない別のディレクトリ（%WINDIR%）をカレントにして実行する。
    #[test]
    fn replace_independent_of_current_dir() {
        if std::env::var_os("FDMODOKI_CHILD").is_some() {
            return;
        }
        let windir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        for t in ["ops::tests::replace_ok_readonly_target", "ops::tests::replace_fails_safely_when_target_in_use"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([t, "--exact", "--test-threads=1"])
                .current_dir(&windir)
                .env("FDMODOKI_CHILD", "1")
                .output()
                .unwrap();
            let so = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && so.contains("1 passed"), "{}\n{}", so, String::from_utf8_lossy(&out.stderr));
        }
    }

    // ------------------------------------------------------------ 試験用ボリューム
    // FDMODOKI_TEST_SMALL=T:（小さい NTFS）, FDMODOKI_TEST_FAT=U:（FAT32）を指定したときだけ実行

    fn test_volume(var: &str) -> Option<PathBuf> {
        let v = std::env::var(var).ok()?;
        let root = PathBuf::from(format!("{}\\", v.trim_end_matches('\\')));
        if std::fs::metadata(&root).is_err() {
            test_note!("{} ({}) が見つからないため省略", var, v);
            return None;
        }
        Some(root)
    }

    fn make_file(p: &Path, mb: usize) {
        let mut f = std::io::BufWriter::new(File::create(p).unwrap());
        let chunk = vec![0xA5u8; 1 << 20];
        for _ in 0..mb {
            f.write_all(&chunk).unwrap();
        }
    }

    #[test]
    fn disk_full_keeps_original_and_leaves_nothing() {
        let Some(vol) = test_volume("FDMODOKI_TEST_SMALL") else { return };
        let total = {
            let mut free = 0u64;
            let mut tot = 0u64;
            let w = long_path_w(&vol);
            unsafe {
                windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut tot, std::ptr::null_mut());
            }
            tot
        };
        assert!(total > 0 && total < 1 << 30, "試験用ボリュームが大きすぎます");
        let src = TempDir::new("full-src");
        let dst = TempDir::new_in(&vol, "full");
        let big = src.path("big.bin");
        make_file(&big, (total >> 20) as usize + 8); // 容量より大きい
        // (1) 上書き：既存ファイルは元のまま
        write(&dst.path("big.bin"), "ORIGINAL");
        let p = run_job(JobKind::Copy, vec![big.clone()], Some(dst.0.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (0, 1), "{:?}", p.errors);
        assert!(p.errors[0].contains("容量"), "{:?}", p.errors);
        assert_eq!(read(&dst.path("big.bin")), "ORIGINAL");
        assert!(dst.leftovers().is_empty(), "{:?}", dst.leftovers());
        // (2) 新規：途中までのファイルを残さない
        std::fs::remove_file(dst.path("big.bin")).unwrap();
        let p = run_job(JobKind::Copy, vec![big.clone()], Some(dst.0.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (0, 1), "{:?}", p.errors);
        assert!(!dst.path("big.bin").exists());
        assert!(dst.leftovers().is_empty(), "{:?}", dst.leftovers());
        // (3) 移動：容量不足なら移動元は消さない
        let p = run_job(JobKind::Move, vec![big.clone()], Some(dst.0.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (0, 1), "{:?}", p.errors);
        assert!(big.exists());
        assert!(dst.leftovers().is_empty(), "{:?}", dst.leftovers());
    }

    #[test]
    fn fat32_readonly_replace_move_and_cleanup() {
        let Some(vol) = test_volume("FDMODOKI_TEST_FAT") else { return };
        let d = TempDir::new_in(&vol, "fat");
        let local = TempDir::new("fat-local");
        let (w, _tx) = worker();
        // 読み取り専用の上書き先を置き換える
        let (tmp, tgt) = (d.path("~fdmodoki.x.tmp"), d.path("a.txt"));
        write(&tmp, "NEW");
        write(&tgt, "OLD");
        set_readonly(&tgt, true).unwrap();
        let snap = snapshot(&tgt).unwrap();
        assert!(matches!(w.commit(&tmp, &tgt, Some(&snap)), Commit::Done));
        assert_eq!(read(&tgt), "NEW");
        // 読み取り専用の一時ファイルを削除
        let t = d.path("~fdmodoki.y.tmp");
        write(&t, "x");
        set_readonly(&t, true).unwrap();
        w.discard_temp(&t);
        assert!(!t.exists());
        assert!(w.p().errors.is_empty(), "{:?}", w.p().errors);
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 別ボリューム移動：FAT32 上の読み取り専用ファイルを C: へ（移動元の削除が FAT32 上で行われる）
        let s = d.path("ro.txt");
        write(&s, "RO");
        set_readonly(&s, true).unwrap();
        let p = run_job(JobKind::Move, vec![s.clone()], Some(local.0.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert!(!s.exists());
        assert_eq!(read(&local.path("ro.txt")), "RO");
        // C: から FAT32 へ、既存の読み取り専用ファイルを上書きして移動
        write(&d.path("ro.txt"), "OLD");
        set_readonly(&d.path("ro.txt"), true).unwrap();
        let p = run_job(JobKind::Move, vec![local.path("ro.txt")], Some(d.0.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("ro.txt")), "RO");
        assert!(!local.path("ro.txt").exists());
        assert!(d.leftovers().is_empty() && local.leftovers().is_empty());
    }

    // ------------------------------------------------------------ シンボリックリンク
    // 作成権限（開発者モード等）が無ければ省略

    fn can_symlink(d: &TempDir) -> bool {
        let t = d.path("__probe");
        write(&t, "");
        let ok = std::os::windows::fs::symlink_file(&t, d.path("__probe.lnk")).is_ok();
        let _ = std::fs::remove_file(d.path("__probe.lnk"));
        let _ = std::fs::remove_file(&t);
        if !ok {
            test_note!("シンボリックリンクを作成できないため省略");
        }
        ok
    }

    #[test]
    fn symlinks_are_not_followed() {
        let d = TempDir::new("sym");
        if !can_symlink(&d) {
            return;
        }
        let real = d.path("real.txt");
        write(&real, "REAL");
        std::fs::create_dir(d.path("dst")).unwrap();
        std::fs::create_dir(d.path("outside")).unwrap();
        // (1) ファイルへのリンクをコピーすると、リンク自体が複製される
        std::os::windows::fs::symlink_file(&real, d.path("link.txt")).unwrap();
        let p = run_job(JobKind::Copy, vec![d.path("link.txt")], Some(d.path("dst")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert!(std::fs::symlink_metadata(d.path("dst").join("link.txt")).unwrap().file_type().is_symlink());
        assert_eq!(read(&d.path("dst").join("link.txt")), "REAL"); // 同じリンク先を指す
        // 相対リンクは相対のまま複製される
        std::os::windows::fs::symlink_file("real.txt", d.path("rel.txt")).unwrap();
        std::fs::create_dir(d.path("dst2")).unwrap();
        write(&d.path("dst2").join("real.txt"), "OTHER");
        let p = run_job(JobKind::Copy, vec![d.path("rel.txt")], Some(d.path("dst2")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(std::fs::read_link(d.path("dst2").join("rel.txt")).unwrap(), PathBuf::from("real.txt"));
        // リンクの移動（同じボリューム）もリンク自体を移す
        let p = run_job(JobKind::Move, vec![d.path("dst2").join("rel.txt")], Some(d.path("dst")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert!(std::fs::symlink_metadata(d.path("dst").join("rel.txt")).unwrap().file_type().is_symlink());
        assert_eq!(read(&d.path("dst2").join("real.txt")), "OTHER");
        // 別ボリューム（NTFS の試験用ボリューム）への移動：リンクを作り直して元のリンクを削除。リンク先は消えない
        if let Some(vol) = test_volume("FDMODOKI_TEST_SMALL") {
            let far = TempDir::new_in(&vol, "symmv");
            let p = run_job(JobKind::Move, vec![d.path("link.txt")], Some(far.0.clone()), overwrite);
            assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
            assert!(std::fs::symlink_metadata(far.path("link.txt")).unwrap().file_type().is_symlink());
            assert!(std::fs::symlink_metadata(d.path("link.txt")).is_err());
            assert_eq!(read(&real), "REAL");
            assert_eq!(read(&far.path("link.txt")), "REAL");
            assert!(far.leftovers().is_empty(), "{:?}", far.leftovers());
        }
        // (2) 上書き先がリンクでも、リンク先のファイルには書き込まない
        write(&d.path("victim.txt"), "VICTIM");
        std::os::windows::fs::symlink_file(d.path("victim.txt"), d.path("dst").join("a.txt")).unwrap();
        write(&d.path("a.txt"), "NEW");
        let p = run_job(JobKind::Copy, vec![d.path("a.txt")], Some(d.path("dst")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("victim.txt")), "VICTIM");
        assert!(!std::fs::symlink_metadata(d.path("dst").join("a.txt")).unwrap().file_type().is_symlink());
        assert_eq!(read(&d.path("dst").join("a.txt")), "NEW");
        // (3) コピー先の同名フォルダがディレクトリへのリンクなら、中へ書き込まない
        std::fs::create_dir(d.path("tree")).unwrap();
        write(&d.path("tree").join("f.txt"), "F");
        std::os::windows::fs::symlink_dir(d.path("outside"), d.path("dst").join("tree")).unwrap();
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(d.path("dst")), overwrite);
        assert_eq!(p.failed, 1, "{:?}", p.errors);
        assert!(std::fs::read_dir(d.path("outside")).unwrap().next().is_none());
        // (4) ディレクトリへのリンクのコピーは未対応として失敗
        let p = run_job(JobKind::Copy, vec![d.path("dst").join("tree")], Some(d.0.join("outside")), overwrite);
        assert_eq!(p.failed, 1, "{:?}", p.errors);
        // (5) ディレクトリへのリンクを削除してもリンク先の中身は残る
        write(&d.path("outside").join("keep.txt"), "KEEP");
        let p = run_job(JobKind::Delete, vec![d.path("dst").join("tree")], None, overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("outside").join("keep.txt")), "KEEP");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    // ------------------------------------------------------------ 圧縮・解凍

    fn skip(_: &Question) -> Answer {
        Answer::Resolve { res: Resolution::Skip, all: false }
    }

    /// 名前（生のバイト列）と内容から ZIP を作る（無圧縮）
    fn make_zip(p: &Path, entries: &[(&[u8], &[u8])]) {
        use zip::write::SimpleFileOptions;
        let mut zw = zip::ZipWriter::new(File::create(p).unwrap());
        for (name, data) in entries {
            let o = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored).name(name);
            zw.start_file_with_options(o).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
    }

    #[test]
    fn unpack_selected_entries_only() {
        let d = TempDir::new("unpsel");
        let sel = || UnpackSel {
            base: vec!["docs".into()],
            picks: vec![vec!["docs".into(), "deep".into()], vec!["docs".into(), "empty".into()], vec!["docs".into(), "a.txt".into()]],
        };
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<String>>();
        // 一致の判定：選んだフォルダの中身すべて、名前の途中までの一致（deeper）は含めない
        assert_eq!(sel().place(&s(&["docs", "deep", "x", "y.txt"])), Some(s(&["deep", "x", "y.txt"])));
        assert_eq!(sel().place(&s(&["docs", "deeper.txt"])), None);
        assert_eq!(sel().place(&s(&["top.txt"])), None);

        // ZIP
        let zp = d.path("s.zip");
        make_zip(
            &zp,
            &[
                (b"docs/a.txt", b"A"),
                (b"docs/b.txt", b"B"),
                (b"docs/deep/x.txt", b"X"),
                (b"docs/deeper.txt", b"D"),
                (b"docs/empty/", b""),
                (b"top.txt", b"T"),
                (b"../evil.txt", b"E"),
            ],
        );
        let out = d.path("zout");
        let p = run_job_sel(JobKind::Unpack, vec![zp.clone()], Some(out.clone()), Some(sel()), overwrite);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!((p.ok_files, p.failed, p.total_files), (2, 0, 2));
        assert_eq!(read(&out.join("a.txt")), "A");
        assert_eq!(read(&out.join("deep").join("x.txt")), "X");
        assert!(out.join("empty").is_dir());
        let mut got: Vec<String> = walk(&out).iter().map(|x| x.strip_prefix(&out).unwrap().to_string_lossy().to_string()).collect();
        got.sort();
        assert_eq!(got, ["a.txt", "deep", r"deep\x.txt", "empty"]);
        assert!(walk(&d.0).iter().all(|x| !x.to_string_lossy().contains("evil")));

        // LHA
        let lp = d.path("s.lzh");
        let mut a = lha::LhaArchive::new(File::create(&lp).unwrap());
        write(&d.path("data"), "DATA");
        for parts in [&["docs", "a.txt"][..], &["docs", "b.txt"], &["docs", "deep", "x.txt"], &["top.txt"], &["..", "evil.txt"]] {
            let parts: Vec<Vec<u8>> = parts.iter().map(|x| x.as_bytes().to_vec()).collect();
            assert!(a.add_file(&parts, lha::dos_time(None), &mut File::open(d.path("data")).unwrap(), &mut |_| true).is_ok());
        }
        a.add_dir(&[b"docs".to_vec(), b"empty".to_vec()], lha::dos_time(None)).unwrap();
        a.finish().unwrap();
        let out = d.path("lout");
        let p = run_job_sel(JobKind::Unpack, vec![lp.clone()], Some(out.clone()), Some(sel()), overwrite);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!((p.ok_files, p.failed, p.total_files), (2, 0, 2));
        let mut got: Vec<String> = walk(&out).iter().map(|x| x.strip_prefix(&out).unwrap().to_string_lossy().to_string()).collect();
        got.sort();
        assert_eq!(got, ["a.txt", "deep", r"deep\x.txt", "empty"]);

        // tar.gz（Linux 側で作ったような、名前が「./」で始まるもの）
        let tp = d.path("s.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(File::create(&tp).unwrap(), flate2::Compression::default());
            let mut b = tar::Builder::new(gz);
            for (name, data) in [("./docs/a.txt", "A"), ("./docs/b.txt", "B"), ("./docs/deep/x.txt", "X"), ("./top.txt", "T")] {
                let mut h = tar::Header::new_gnu();
                h.set_size(data.len() as u64);
                h.set_mode(0o644);
                b.append_data(&mut h, name, data.as_bytes()).unwrap();
            }
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_mode(0o755);
            h.set_size(0);
            b.append_data(&mut h, "./docs/empty/", io::empty()).unwrap();
            b.into_inner().unwrap().finish().unwrap();
        }
        let out = d.path("tout");
        let p = run_job_sel(JobKind::Unpack, vec![tp.clone()], Some(out.clone()), Some(sel()), overwrite);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!((p.ok_files, p.failed, p.total_files), (2, 0, 2));
        let mut got: Vec<String> = walk(&out).iter().map(|x| x.strip_prefix(&out).unwrap().to_string_lossy().to_string()).collect();
        got.sort();
        assert_eq!(got, ["a.txt", "deep", r"deep\x.txt", "empty"]);

        // 書庫の一番上から選ぶ（base が空）と、フォルダごと作る
        let top = UnpackSel { base: vec![], picks: vec![vec!["docs".into()]] };
        let p = run_job_sel(JobKind::Unpack, vec![zp.clone()], Some(d.path("zout2")), Some(top), overwrite);
        assert_eq!(p.ok_files, 4);
        assert_eq!(read(&d.path("zout2").join("docs").join("deep").join("x.txt")), "X");
        assert!(!d.path("zout2").join("top.txt").exists());

        // tar.exe で扱う形式は一部だけの解凍に対応しない
        write(&d.path("x.7z"), "not");
        let p = run_job_sel(JobKind::Unpack, vec![d.path("x.7z")], Some(d.path("o7")), Some(sel()), overwrite);
        assert!(p.errors.iter().any(|e| e.contains("zip・lzh・tar・tar.gz だけ")), "{:?}", p.errors);
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    fn zip_names(p: &Path) -> Vec<String> {
        let mut za = zip::ZipArchive::new(File::open(p).unwrap()).unwrap();
        (0..za.len()).map(|i| String::from_utf8(za.by_index_raw(i).unwrap().name_raw().to_vec()).unwrap()).collect()
    }

    fn tar_exe() -> PathBuf {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("tar.exe")
    }

    fn tar(dir: &Path, args: &[&str]) {
        let st = std::process::Command::new(tar_exe()).args(args).current_dir(dir).status().unwrap();
        assert!(st.success(), "tar {:?}", args);
    }

    #[test]
    fn archive_names_are_checked() {
        use archive::{decode_name, safe_parts};
        assert_eq!(safe_parts("a/./b\\c.txt").unwrap(), ["a", "b", "c.txt"]);
        for bad in ["../x", "a/../../x", "/x", "\\x", "C:/x", "x:y", "CON", "nul.txt", "a /b", "a./b", "q?.txt", "t\u{1}.txt"] {
            assert!(safe_parts(bad).is_err(), "{}", bad);
        }
        // Shift_JIS の 2 バイト目が「\」（0x5C）になる文字
        let (raw, _, _) = encoding_rs::SHIFT_JIS.encode("表示ソフト");
        assert_eq!(decode_name(&raw), "表示ソフト");
        assert_eq!(decode_name("日本語😀".as_bytes()), "日本語😀");
        assert_eq!(archive_format("A.ZIP"), Some(ArchiveFormat::Zip));
        assert_eq!(archive_format("a.tar.gz"), Some(ArchiveFormat::TarGz));
        assert_eq!(archive_format("A.TGZ"), Some(ArchiveFormat::TarGz));
        assert_eq!(archive_format("a.tar"), Some(ArchiveFormat::Tar));
        assert_eq!(archive_format("a.tar.bz2"), Some(ArchiveFormat::Other));
        assert_eq!(archive_format("a.7z"), Some(ArchiveFormat::Other));
        assert_eq!(pack_ext("x.TAR.GZ"), Some("tar.gz"));
        assert_eq!(pack_ext("x.tgz"), Some("tgz"));
        assert_eq!(pack_ext("x.tar"), Some("tar"));
        assert_eq!(pack_ext("x.lzh"), Some("lzh"));
        assert_eq!(pack_ext("x.7z"), None);
        assert_eq!(archive_format("a.gz"), None);
        assert_eq!(archive_format("a.txt"), None);
    }

    #[test]
    fn pack_unpack_roundtrip_unicode() {
        let d = TempDir::new("zip");
        let src = d.path("データ");
        std::fs::create_dir_all(src.join("サブ").join("空")).unwrap();
        write(&src.join("日本語①.txt"), "あいう");
        write(&src.join("サブ").join("emoji😀.txt"), "E");
        let big = d.path("big.bin");
        make_file(&big, 3);
        let old = SystemTime::now() - Duration::from_secs(86400 * 400);
        OpenOptions::new().write(true).open(&big).unwrap().set_modified(old).unwrap();
        let zp = d.path("出力.zip");
        let p = run_job(JobKind::Pack, vec![src.clone(), big.clone()], Some(zp.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (3, 0), "{:?}", p.errors);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let names = zip_names(&zp);
        for n in ["データ/", "データ/日本語①.txt", "データ/サブ/空/", "データ/サブ/emoji😀.txt", "big.bin"] {
            assert!(names.iter().any(|x| x == n), "{} not in {:?}", n, names);
        }
        // 非 ASCII の名前には UTF-8 フラグ（汎用フラグ bit 11）が付いている（中央ディレクトリを直接読む）
        let bytes = std::fs::read(&zp).unwrap();
        let mut seen = 0;
        for i in 0..bytes.len().saturating_sub(46) {
            if &bytes[i..i + 4] == b"PK\x01\x02" {
                let flags = u16::from_le_bytes([bytes[i + 8], bytes[i + 9]]);
                let len = u16::from_le_bytes([bytes[i + 28], bytes[i + 29]]) as usize;
                let name = &bytes[i + 46..i + 46 + len];
                if !name.is_ascii() {
                    assert!(flags & 0x0800 != 0, "{}", String::from_utf8_lossy(name));
                    seen += 1;
                }
            }
        }
        assert_eq!(seen, 5); // データ/ と その下の 4 項目
        // 解凍（解凍先が無ければ作る）
        let out = d.path("out");
        let p = run_job(JobKind::Unpack, vec![zp.clone()], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (3, 0), "{:?}", p.errors);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(read(&out.join("データ").join("日本語①.txt")), "あいう");
        assert_eq!(read(&out.join("データ").join("サブ").join("emoji😀.txt")), "E");
        assert!(out.join("データ").join("サブ").join("空").is_dir());
        assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), std::fs::read(&big).unwrap());
        let m = std::fs::metadata(out.join("big.bin")).unwrap().modified().unwrap();
        let diff = m.duration_since(old).unwrap_or_else(|e| e.duration());
        assert!(diff <= Duration::from_secs(2), "{:?}", diff);
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn unpack_sjis_names() {
        let d = TempDir::new("sjis");
        let (raw, _, _) = encoding_rs::SHIFT_JIS.encode("表示/ソフト.txt");
        make_zip(&d.path("s.zip"), &[(&raw, b"SJIS")]);
        let p = run_job(JobKind::Unpack, vec![d.path("s.zip")], Some(d.path("out")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("out").join("表示").join("ソフト.txt")), "SJIS");
    }

    #[test]
    fn unpack_refuses_unsafe_names() {
        let d = TempDir::new("slip");
        let out = d.path("a").join("out");
        std::fs::create_dir_all(&out).unwrap();
        let bad: &[&[u8]] = &[b"../evil1.txt", b"x/../../evil2.txt", b"/evil3.txt", b"C:/evil4.txt", b"..\\evil5.txt", b"CON.txt", b"bad?.txt"];
        let mut entries: Vec<(&[u8], &[u8])> = bad.iter().map(|n| (*n, &b"EVIL"[..])).collect();
        entries.push((b"ok/./fine.txt", b"OK"));
        make_zip(&d.path("slip.zip"), &entries);
        let p = run_job(JobKind::Unpack, vec![d.path("slip.zip")], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, bad.len() as u64), "{:?}", p.errors);
        assert_eq!(read(&out.join("ok").join("fine.txt")), "OK");
        let all: Vec<PathBuf> = walk(&d.0);
        assert!(all.iter().all(|x| !x.to_string_lossy().contains("evil")), "{:?}", all);
        assert!(!Path::new(r"C:\evil4.txt").exists());
    }

    #[test]
    fn unpack_conflict_skip_overwrite_and_broken_data() {
        let d = TempDir::new("unc");
        let out = d.path("out");
        std::fs::create_dir_all(out.join("sub")).unwrap();
        write(&out.join("a.txt"), "OLD");
        write(&out.join("sub").join("b.txt"), "OLDB");
        make_zip(&d.path("n.zip"), &[(b"a.txt", b"NEWDATA!"), (b"sub/b.txt", b"NEWB")]);
        // スキップ：どちらも元のまま
        let p = run_job(JobKind::Unpack, vec![d.path("n.zip")], Some(out.clone()), skip);
        assert_eq!((p.ok_files, p.skipped, p.failed), (0, 2, 0), "{:?}", p.errors);
        assert_eq!(read(&out.join("a.txt")), "OLD");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 上書き（読み取り専用でも）
        set_readonly(&out.join("a.txt"), true).unwrap();
        let p = run_job(JobKind::Unpack, vec![d.path("n.zip")], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert_eq!(read(&out.join("a.txt")), "NEWDATA!");
        assert_eq!(read(&out.join("sub").join("b.txt")), "NEWB");
        // 中身が壊れた書庫（CRC 不一致）では既存ファイルを置き換えない
        write(&out.join("a.txt"), "OLD");
        let mut bytes = std::fs::read(d.path("n.zip")).unwrap();
        let at = bytes.windows(8).position(|w| w == b"NEWDATA!").unwrap();
        bytes[at] = b'X';
        std::fs::write(d.path("broken.zip"), bytes).unwrap();
        let p = run_job(JobKind::Unpack, vec![d.path("broken.zip")], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 1), "{:?}", p.errors);
        assert_eq!(read(&out.join("a.txt")), "OLD");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn pack_excludes_own_archive_and_asks_before_overwrite() {
        let d = TempDir::new("pk");
        let src = d.path("src");
        std::fs::create_dir(&src).unwrap();
        write(&src.join("a.txt"), "A");
        let zp = src.join("src.zip");
        write(&zp, "OLDZIP");
        // スキップすれば既存の書庫はそのまま
        let p = run_job(JobKind::Pack, vec![src.clone()], Some(zp.clone()), skip);
        assert_eq!(p.skipped, 1);
        assert_eq!(read(&zp), "OLDZIP");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 上書き：作成中の一時ファイルと書庫自身は入らない
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let p = run_job(JobKind::Pack, vec![src.clone()], Some(zp.clone()), |_| {
            asked.fetch_add(1, Ordering::Relaxed);
            overwrite(&Question {
                src: PathBuf::new(),
                dst: PathBuf::new(),
                src_info: FileInfo { size: 0, modified: None },
                dst_info: FileInfo { size: 0, modified: None },
                same: false,
                dir: false,
            })
        });
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        assert_eq!(zip_names(&zp), ["src/", "src/a.txt"]);
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn pack_cancel_keeps_existing_archive() {
        let d = TempDir::new("pkc");
        let big = d.path("big.bin");
        make_file(&big, 300);
        let zp = d.path("big.zip");
        write(&zp, "OLDZIP");
        let job = Job::start(JobKind::Pack, vec![big.clone()], Some(zp.clone()));
        let t0 = Instant::now();
        loop {
            let (fin, q, done) = {
                let p = job.progress.lock().unwrap();
                (p.finished, p.question.clone(), p.cur_done)
            };
            if fin {
                break;
            }
            if q.is_some() {
                job.progress.lock().unwrap().question = None;
                job.answer_tx.send(Answer::Resolve { res: Resolution::Overwrite, all: false }).unwrap();
            }
            if done > 0 {
                job.cancel.store(true, Ordering::Relaxed);
            }
            assert!(t0.elapsed() < Duration::from_secs(120));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(job.progress.lock().unwrap().cancelled);
        assert_eq!(read(&zp), "OLDZIP");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn unpack_tar_formats_with_conflict() {
        if !tar_exe().exists() {
            test_note!("省略: tar.exe がありません");
            return;
        }
        let d = TempDir::new("tar");
        let src = d.path("src");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        write(&src.join("日本語.txt"), "J");
        write(&src.join("sub").join("b.txt"), "B");
        tar(&src, &["-cf", "..\\t.tar", "."]);
        tar(&src, &["--format", "7zip", "-cf", "..\\t.7z", "."]);
        for (i, name) in ["t.tar", "t.7z"].iter().enumerate() {
            // 解凍先のパスに ANSI で表せない文字を含めても化けない
            let out = d.path(&format!("出力😀{}", i));
            std::fs::create_dir(&out).unwrap();
            write(&out.join("日本語.txt"), "OLD");
            let p = run_job(JobKind::Unpack, vec![d.path(name)], Some(out.clone()), skip);
            assert_eq!((p.ok_files, p.skipped, p.failed), (1, 1, 0), "{}: {:?}", name, p.errors);
            assert!(p.errors.is_empty(), "{}: {:?}", name, p.errors);
            assert_eq!(read(&out.join("日本語.txt")), "OLD");
            assert_eq!(read(&out.join("sub").join("b.txt")), "B");
            // スキップした項目は解凍先のパスで示す（作業フォルダ名を出さない）
            assert!(p.skipped_items[0].contains("出力😀") && !p.skipped_items[0].contains("~fdmodoki"), "{:?}", p.skipped_items);
            let p = run_job(JobKind::Unpack, vec![d.path(name)], Some(out.clone()), overwrite);
            assert_eq!((p.ok_files, p.failed), (2, 0), "{}: {:?}", name, p.errors);
            assert!(p.errors.is_empty(), "{}: {:?}", name, p.errors);
            assert_eq!(read(&out.join("日本語.txt")), "J");
            assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        }
        // 壊れた書庫：何も配置せず、作業フォルダも残さない
        write(&d.path("bad.7z"), "this is not an archive");
        let out = d.path("bad");
        let p = run_job(JobKind::Unpack, vec![d.path("bad.7z")], Some(out.clone()), overwrite);
        assert!(!p.errors.is_empty());
        assert!(std::fs::read_dir(&out).unwrap().next().is_none());
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// tar.exe（bsdtar）で一覧を出す（-tv）。行ごと
    fn tar_list(archive: &Path) -> Vec<String> {
        let out = std::process::Command::new(tar_exe()).arg("-tvf").arg("-").stdin(File::open(archive).unwrap()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect()
    }

    #[test]
    fn tar_and_tar_gz_roundtrip() {
        let d = TempDir::new("tarnative");
        let src = d.path("データ");
        std::fs::create_dir_all(src.join("サブ").join("空")).unwrap();
        write(&src.join("日本語①.txt"), "あいう");
        write(&src.join("サブ").join("emoji😀.txt"), "E");
        write(&src.join("run.sh"), "#!/bin/sh\necho hi\n");
        // 100 バイトを超える名前（GNU の長い名前）
        let long = format!("{}.txt", "長".repeat(40));
        write(&src.join(&long), "L");
        let big = d.path("big.bin");
        make_file(&big, 3);
        let old = SystemTime::now() - Duration::from_secs(86400 * 400);
        OpenOptions::new().write(true).open(&big).unwrap().set_modified(old).unwrap();
        for name in ["出力.tar", "出力.tar.gz", "出力.tgz"] {
            let ap = d.path(name);
            let p = run_job(JobKind::Pack, vec![src.clone(), big.clone()], Some(ap.clone()), overwrite);
            assert!(p.errors.is_empty(), "{}: {:?}", name, p.errors);
            assert_eq!((p.ok_files, p.failed), (5, 0), "{}", name);
            if name != "出力.tar" {
                assert_eq!(&std::fs::read(&ap).unwrap()[..2], b"\x1f\x8b", "{}: gzip になっていない", name);
            }
            // 一覧（自前）
            let l = list_archive(&ap).unwrap();
            assert!(l.error.is_none() && l.skipped == 0, "{:?}", l);
            let names: Vec<String> = l.items.iter().map(|i| i.parts.join("/")).collect();
            for n in ["データ", "データ/日本語①.txt", "データ/サブ/空", "データ/サブ/emoji😀.txt", "データ/run.sh", &format!("データ/{}", long), "big.bin"] {
                assert!(names.iter().any(|x| x == n), "{} not in {:?}", n, names);
            }
            let i = l.items.iter().find(|i| i.parts.join("/") == "データ/日本語①.txt").unwrap();
            assert_eq!(read_archive_entry(&ap, i.index, 1 << 20).unwrap(), ("あいう".as_bytes().to_vec(), 9));
            // Windows の tar.exe（bsdtar）でも読める。スクリプトは実行可能、ほかは 644・ディレクトリは 755
            if tar_exe().exists() {
                let lines = tar_list(&ap);
                let mode = |n: &str| lines.iter().find(|l| l.ends_with(n)).map(|l| l[..10].to_string()).unwrap_or_else(|| panic!("{} not in {:?}", n, lines));
                assert_eq!(mode("run.sh"), "-rwxr-xr-x");
                assert_eq!(mode("big.bin"), "-rw-r--r--");
                assert_eq!(mode("空/"), "drwxr-xr-x");
            }
            // 解凍（自前）
            let out = d.path(&format!("out-{}", name));
            let p = run_job(JobKind::Unpack, vec![ap.clone()], Some(out.clone()), overwrite);
            assert!(p.errors.is_empty(), "{}: {:?}", name, p.errors);
            assert_eq!((p.ok_files, p.failed, p.total_files), (5, 0, 5), "{}", name);
            assert_eq!(read(&out.join("データ").join("日本語①.txt")), "あいう");
            assert_eq!(read(&out.join("データ").join("サブ").join("emoji😀.txt")), "E");
            assert_eq!(read(&out.join("データ").join(&long)), "L");
            assert!(out.join("データ").join("サブ").join("空").is_dir());
            assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), std::fs::read(&big).unwrap());
            let m = std::fs::metadata(out.join("big.bin")).unwrap().modified().unwrap();
            let diff = m.duration_since(old).unwrap_or_else(|e| e.duration());
            assert!(diff <= Duration::from_secs(2), "{:?}", diff);
            assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        }
        // tar.exe（bsdtar）で作った tar.gz（名前は「./」で始まる）も自前で読める。
        // tar.exe は絵文字などの名前で異常終了するので、ここでは簡単な名前で作る
        if tar_exe().exists() {
            let s = d.path("bsdsrc");
            std::fs::create_dir_all(s.join("sub")).unwrap();
            write(&s.join("日本語.txt"), "J");
            write(&s.join("sub").join("b.txt"), "B");
            tar(&s, &["-czf", "..\\bsd.tgz", "."]);
            let out = d.path("from-bsdtar");
            let p = run_job(JobKind::Unpack, vec![d.path("bsd.tgz")], Some(out.clone()), overwrite);
            assert!(p.errors.is_empty(), "{:?}", p.errors);
            assert_eq!(p.ok_files, 2);
            assert_eq!(read(&out.join("日本語.txt")), "J");
            assert_eq!(read(&out.join("sub").join("b.txt")), "B");
        }
    }

    #[test]
    fn tar_links_bad_names_and_broken() {
        let d = TempDir::new("tarodd");
        let tp = d.path("odd.tar");
        {
            let mut b = tar::Builder::new(File::create(&tp).unwrap());
            let mut h = tar::Header::new_gnu();
            h.set_size(2);
            h.set_mode(0o644);
            b.append_data(&mut h, "ok.txt", &b"OK"[..]).unwrap();
            // Linux では使えるが Windows では使えない名前（tar クレートは Windows では書かせないので見出しへ直接書く）
            for raw in ["what?.txt", "a:b.txt"] {
                let mut h = tar::Header::new_gnu();
                h.set_size(2);
                h.set_mode(0o644);
                h.as_gnu_mut().unwrap().name[..raw.len()].copy_from_slice(raw.as_bytes());
                h.set_cksum();
                b.append(&h, &b"XX"[..]).unwrap();
            }
            let mut l = tar::Header::new_gnu();
            l.set_entry_type(tar::EntryType::Symlink);
            l.set_size(0);
            b.append_link(&mut l, "link", "ok.txt").unwrap();
            let mut f = tar::Header::new_gnu();
            f.set_entry_type(tar::EntryType::Fifo);
            f.set_size(0);
            b.append_data(&mut f, "fifo", io::empty()).unwrap();
            b.finish().unwrap();
        }
        let l = list_archive(&tp).unwrap();
        assert_eq!(l.items.iter().map(|i| i.parts.join("/")).collect::<Vec<_>>(), ["ok.txt"]);
        assert_eq!(l.skipped, 4);
        let out = d.path("out");
        let p = run_job(JobKind::Unpack, vec![tp.clone()], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 4), "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("リンクは展開しません")), "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("特殊ファイル")), "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("Windows で使えない文字")), "{:?}", p.errors);
        assert_eq!(read(&out.join("ok.txt")), "OK");

        // 途中で切れた tar.gz：切れた項目は置かず、一時ファイルも残さない
        let src = d.path("src");
        std::fs::create_dir(&src).unwrap();
        make_file(&src.join("a.bin"), 2);
        make_file(&src.join("b.bin"), 2);
        let gp = d.path("cut.tar.gz");
        let p = run_job(JobKind::Pack, vec![src.join("a.bin"), src.join("b.bin")], Some(gp.clone()), overwrite);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let bytes = std::fs::read(&gp).unwrap();
        std::fs::write(&gp, &bytes[..bytes.len() * 3 / 4]).unwrap();
        let out = d.path("cut");
        let p = run_job(JobKind::Unpack, vec![gp.clone()], Some(out.clone()), overwrite);
        assert!(p.failed >= 1 || !p.errors.is_empty(), "{:?}", p.errors);
        assert!(!out.join("b.bin").exists());
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// gzip 末尾（CRC・長さ）の検査と、連結・詰め物のある tar.gz
    #[test]
    fn tar_gz_trailer_is_checked() {
        let d = TempDir::new("targzcrc");
        let src = d.path("src");
        std::fs::create_dir(&src).unwrap();
        write(&src.join("a.txt"), "AAA");
        let gp = d.path("ok.tar.gz");
        let p = run_job(JobKind::Pack, vec![src.join("a.txt")], Some(gp.clone()), overwrite);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        let good = std::fs::read(&gp).unwrap();

        // CRC を壊す：何も置かずに失敗する
        let mut bad = good.clone();
        let n = bad.len();
        bad[n - 8] ^= 0xFF;
        let bp = d.path("crc.tar.gz");
        std::fs::write(&bp, &bad).unwrap();
        let out = d.path("crc");
        let p = run_job(JobKind::Unpack, vec![bp.clone()], Some(out.clone()), overwrite);
        assert_eq!(p.ok_files, 0, "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("壊れている")), "{:?}", p.errors);
        assert!(!out.join("a.txt").exists());
        // 長さを壊しても同じ
        let mut bad = good.clone();
        bad[n - 1] ^= 0x01;
        std::fs::write(&bp, &bad).unwrap();
        let p = run_job(JobKind::Unpack, vec![bp.clone()], Some(d.path("len")), overwrite);
        assert_eq!(p.ok_files, 0, "{:?}", p.errors);

        // 後ろが 0 の詰め物なら正常（gzip と同じ）
        let mut padded = good.clone();
        padded.extend(std::iter::repeat_n(0u8, 3000));
        let pp = d.path("pad.tar.gz");
        std::fs::write(&pp, &padded).unwrap();
        let p = run_job(JobKind::Unpack, vec![pp], Some(d.path("pad")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("pad").join("a.txt")), "AAA");
        // 後ろに 0 以外のごみがあれば壊れているとみなす
        let mut junk = padded.clone();
        junk.extend_from_slice(b"junk");
        std::fs::write(&bp, &junk).unwrap();
        let p = run_job(JobKind::Unpack, vec![bp.clone()], Some(d.path("junk")), overwrite);
        assert_eq!(p.ok_files, 0, "{:?}", p.errors);

        // 複数メンバーの gzip（tar 全体を 2 つに分けて圧縮）も読める
        let raw = {
            let mut v = Vec::new();
            io::Read::read_to_end(&mut flate2::read::GzDecoder::new(&good[..]), &mut v).unwrap();
            v
        };
        let mut multi = Vec::new();
        for part in [&raw[..700], &raw[700..]] {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            io::Write::write_all(&mut e, part).unwrap();
            multi.extend(e.finish().unwrap());
        }
        let mp = d.path("multi.tgz");
        std::fs::write(&mp, &multi).unwrap();
        let p = run_job(JobKind::Unpack, vec![mp], Some(d.path("multi")), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("multi").join("a.txt")), "AAA");

        // 最初のメンバーの CRC が壊れている：集計中に分かるので、既存のファイルを置き換えずにやめる
        let mut first = Vec::new();
        {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            io::Write::write_all(&mut e, &raw[..1024]).unwrap();
            first.extend(e.finish().unwrap());
        }
        let k = first.len();
        first[k - 8] ^= 0xFF;
        let mut rest = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        io::Write::write_all(&mut rest, &raw[1024..]).unwrap();
        first.extend(rest.finish().unwrap());
        let ep = d.path("early.tgz");
        std::fs::write(&ep, &first).unwrap();
        let out = d.path("early");
        std::fs::create_dir(&out).unwrap();
        write(&out.join("a.txt"), "OLD");
        let p = run_job(JobKind::Unpack, vec![ep], Some(out.clone()), overwrite);
        assert_eq!(p.ok_files, 0, "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("壊れている")), "{:?}", p.errors);
        assert_eq!(read(&out.join("a.txt")), "OLD");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// 更新日時が範囲外の tar でも落ちない（日時は付けずに扱う）
    #[test]
    fn tar_huge_mtime_does_not_panic() {
        let d = TempDir::new("tarmtime");
        let tp = d.path("t.tar");
        {
            let mut b = tar::Builder::new(File::create(&tp).unwrap());
            for (name, t) in [("max.txt", u64::MAX), ("big.txt", 1u64 << 40)] {
                let mut h = tar::Header::new_gnu();
                h.set_size(2);
                h.set_mode(0o644);
                h.set_mtime(t);
                b.append_data(&mut h, name, &b"OK"[..]).unwrap();
            }
            b.finish().unwrap();
        }
        let l = list_archive(&tp).unwrap();
        assert_eq!(l.items.len(), 2);
        assert!(l.items.iter().all(|i| i.modified.is_none()));
        let p = run_job(JobKind::Unpack, vec![tp], Some(d.path("out")), overwrite);
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("out").join("max.txt")), "OK");
    }

    // ------------------------------------------------------------ 書き込み先フォルダの差し替え

    /// 問い合わせの待ち時間に、書き込み先フォルダ（とその上位）を差し替えようとする。
    /// 名前変更できてしまったら、元の名前で外部へのリンクを作る（指摘された攻撃の再現）。
    fn try_swap(dirs: &[PathBuf], outside: &Path) -> Vec<String> {
        let mut swapped = Vec::new();
        for (i, p) in dirs.iter().enumerate() {
            let moved = p.with_file_name(format!("moved{}", i));
            if std::fs::rename(p, &moved).is_ok() {
                swapped.push(disp_path(p));
                let _ = std::os::windows::fs::symlink_dir(outside, p);
            }
        }
        swapped
    }

    #[test]
    fn unpack_dest_dirs_cannot_be_swapped_while_asking() {
        let d = TempDir::new("swapz");
        let outside = d.path("outside");
        std::fs::create_dir(&outside).unwrap();
        let out = d.path("a").join("out");
        std::fs::create_dir_all(out.join("sub")).unwrap();
        write(&out.join("sub").join("a.txt"), "OLD");
        make_zip(&d.path("z.zip"), &[(b"sub/a.txt", b"NEW"), (b"sub/b.txt", b"B")]);
        let dirs = [out.join("sub"), out.clone(), d.path("a")];
        let swapped = Mutex::new(Vec::new());
        let p = run_job(JobKind::Unpack, vec![d.path("z.zip")], Some(out.clone()), |q| {
            swapped.lock().unwrap().extend(try_swap(&dirs, &outside));
            overwrite(q)
        });
        assert!(swapped.lock().unwrap().is_empty(), "差し替えできた: {:?}", swapped.lock().unwrap());
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert_eq!(read(&out.join("sub").join("b.txt")), "B");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        // 解凍が終われば手放している
        std::fs::rename(out.join("sub"), out.join("sub2")).unwrap();
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// ディレクトリのコピーでは、新しく作ったディレクトリの日時をコピー元に合わせる（既にあったものは変えない）
    #[test]
    fn copied_dirs_keep_source_times() {
        use std::fs::FileTimes;
        use std::os::windows::fs::FileTimesExt;
        let d = TempDir::new("dirtime");
        let src = d.path("tree");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        write(&src.join("sub").join("a.txt"), "A");
        write(&src.join("b.txt"), "B");
        let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000); // 2001 年
        let created = std::time::UNIX_EPOCH + Duration::from_secs(900_000_000);
        for p in [src.join("sub"), src.clone()] {
            let f = OpenOptions::new()
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(&p)
                .unwrap();
            f.set_times(FileTimes::new().set_modified(old).set_created(created)).unwrap();
        }
        let dst = d.path("dst");
        std::fs::create_dir(&dst).unwrap();
        let p = run_job(JobKind::Copy, vec![src.clone()], Some(dst.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        for p in [dst.join("tree"), dst.join("tree").join("sub")] {
            let m = std::fs::metadata(&p).unwrap();
            assert_eq!(m.modified().unwrap(), old, "{}", p.display());
            assert_eq!(m.created().unwrap(), created, "{}", p.display());
        }
        // コピー先として指定したディレクトリ（既にあったもの）の日時は変えない
        assert_ne!(std::fs::metadata(&dst).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn copy_dest_dirs_cannot_be_swapped_while_asking() {
        let d = TempDir::new("swapc");
        let outside = d.path("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir_all(d.path("tree")).unwrap();
        write(&d.path("tree").join("a.txt"), "NEW");
        write(&d.path("tree").join("b.txt"), "B");
        let dst = d.path("dst");
        std::fs::create_dir_all(dst.join("tree")).unwrap();
        write(&dst.join("tree").join("a.txt"), "OLD");
        let dirs = [dst.join("tree"), dst.clone()];
        let swapped = Mutex::new(Vec::new());
        // 同名のディレクトリを尋ねている間（まだ中へ書いていない）はここでは見ない。下の別の試験で確かめる
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(dst.clone()), |q| {
            if !q.dir {
                swapped.lock().unwrap().extend(try_swap(&dirs, &outside));
            }
            overwrite(q)
        });
        assert!(swapped.lock().unwrap().is_empty(), "差し替えできた: {:?}", swapped.lock().unwrap());
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert_eq!(read(&dst.join("tree").join("b.txt")), "B");
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    /// 同名のディレクトリを尋ねている間にリンクへ差し替えられても、その先へは書き込まない
    #[test]
    fn dir_conflict_swapped_to_link_writes_nothing_outside() {
        let d = TempDir::new("swapdq");
        let outside = d.path("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir_all(d.path("tree")).unwrap();
        write(&d.path("tree").join("a.txt"), "NEW");
        let dst = d.path("dst");
        std::fs::create_dir_all(dst.join("tree")).unwrap();
        let dirs = [dst.join("tree")];
        let linked = Mutex::new(false);
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(dst.clone()), |q| {
            if q.dir && !try_swap(&dirs, &outside).is_empty() {
                // 名前を変えられても、リンクを作れたとは限らない（作成権限が無ければ元の場所に何も無いだけ）
                *linked.lock().unwrap() = std::fs::symlink_metadata(&dirs[0]).is_ok_and(|m| m.file_type().is_symlink());
            }
            overwrite(q)
        });
        if !*linked.lock().unwrap() {
            test_note!("省略: リンクを作れない（作成権限が無い）");
            return;
        }
        assert_eq!((p.ok_files, p.failed), (0, 1), "{:?}", p.errors);
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    /// 選んだディレクトリのコピー・移動先に同名のディレクトリがあれば尋ねる。
    /// 同じ場所へのコピーは名前を変えるかしないかだけ。中へを選べば今までどおり中へコピーする
    #[test]
    fn dir_conflict_asks_rename_into_or_skip() {
        let d = TempDir::new("dirq");
        std::fs::create_dir_all(d.path("tree").join("sub")).unwrap();
        write(&d.path("tree").join("a.txt"), "A");
        write(&d.path("tree").join("sub").join("b.txt"), "B");
        let rename = |name: &str| Answer::Rename { rule: RenameRule::new(name, "tree", Case::Keep).unwrap(), all: false };
        // 同じ場所へ：名前を変えてコピー
        let asked = Mutex::new(Vec::new());
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(d.0.clone()), |q| {
            asked.lock().unwrap().push((q.dir, q.same));
            rename("tree2")
        });
        assert_eq!(*asked.lock().unwrap(), vec![(true, true)]);
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("tree2").join("sub").join("b.txt")), "B");
        // 同じ場所へ：上書き（中へ）は選べず、しないことになる
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(d.0.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed, p.skipped), (0, 0, 1), "{:?}", p.errors);
        // 別の場所の同名：しない
        let dst = d.path("dst");
        std::fs::create_dir_all(dst.join("tree")).unwrap();
        write(&dst.join("tree").join("a.txt"), "OLD");
        let skip = |_: &Question| Answer::Resolve { res: Resolution::Skip, all: false };
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(dst.clone()), skip);
        assert_eq!((p.ok_files, p.skipped), (0, 1), "{:?}", p.errors);
        assert_eq!(read(&dst.join("tree").join("a.txt")), "OLD");
        // 別の場所の同名：中へ（中の同名のファイルは個別に尋ねる）
        let asked = Mutex::new(Vec::new());
        let p = run_job(JobKind::Copy, vec![d.path("tree")], Some(dst.clone()), |q| {
            asked.lock().unwrap().push(q.dir);
            overwrite(q)
        });
        assert_eq!(*asked.lock().unwrap(), vec![true, false]);
        assert_eq!((p.ok_files, p.failed), (2, 0), "{:?}", p.errors);
        assert_eq!(read(&dst.join("tree").join("a.txt")), "A");
        // 移動でも名前を変えられる（同じボリュームなら名前の変更だけ）
        let p = run_job(JobKind::Move, vec![d.path("tree2")], Some(d.0.clone()), |_| rename("tree3"));
        assert_eq!(p.failed, 0, "{:?}", p.errors);
        assert!(!d.path("tree2").exists() && d.path("tree3").join("sub").join("b.txt").exists());
        // 以降全て：2 つ目からは尋ねない
        std::fs::create_dir_all(d.path("x")).unwrap();
        std::fs::create_dir_all(dst.join("x")).unwrap();
        let n = Mutex::new(0);
        let p = run_job(JobKind::Copy, vec![d.path("tree"), d.path("x")], Some(dst.clone()), |q| {
            *n.lock().unwrap() += 1;
            if q.dir { Answer::Resolve { res: Resolution::Skip, all: true } } else { overwrite(q) }
        });
        assert_eq!((*n.lock().unwrap(), p.skipped), (1, 2), "{:?}", p.errors);
        // 同じ場所へ 2 つ：しないの以降全ては 2 つ目にも効く（コピーも移動も）
        for kind in [JobKind::Copy, JobKind::Move] {
            let n = Mutex::new(0);
            let p = run_job(kind, vec![d.path("tree"), d.path("x")], Some(d.0.clone()), |_| {
                *n.lock().unwrap() += 1;
                Answer::Resolve { res: Resolution::Skip, all: true }
            });
            assert_eq!((*n.lock().unwrap(), p.skipped, p.failed), (1, 2, 0), "{:?}", p.errors);
        }
        // 中への以降全ては、同じディレクトリには使わない（尋ねる）
        let asked = Mutex::new(Vec::new());
        let p = run_job(JobKind::Copy, vec![d.path("x"), dst.join("tree")], Some(dst.clone()), |q| {
            asked.lock().unwrap().push(q.same);
            if q.same { Answer::Resolve { res: Resolution::Skip, all: false } } else { Answer::Resolve { res: Resolution::Overwrite, all: true } }
        });
        assert_eq!(*asked.lock().unwrap(), vec![false, true], "{:?}", p.errors);
        assert_eq!((p.skipped, p.failed), (1, 0), "{:?}", p.errors);
    }

    /// 設定 ask_same_dir=false：WinFD のように同名のディレクトリでは尋ねず、中の同名のファイルで尋ねる
    #[test]
    fn same_dir_not_asked_when_setting_off() {
        let d = TempDir::new("dirnoask");
        std::fs::create_dir_all(d.path("tree").join("sub")).unwrap();
        write(&d.path("tree").join("a.txt"), "A");
        write(&d.path("tree").join("new.txt"), "N");
        write(&d.path("tree").join("sub").join("b.txt"), "B");
        let dst = d.path("dst");
        std::fs::create_dir_all(dst.join("tree").join("sub")).unwrap();
        write(&dst.join("tree").join("a.txt"), "OLD");
        write(&dst.join("tree").join("only.txt"), "KEEP");
        let run = |kind, src: PathBuf, to: &Path, answer: &dyn Fn(&Question) -> Answer| {
            finish_job(Job::start_opts(kind, vec![src], Some(to.to_path_buf()), None, false), answer)
        };
        // コピー：尋ねるのは同名のファイル a.txt だけ
        let asked = Mutex::new(Vec::new());
        let p = run(JobKind::Copy, d.path("tree"), &dst, &|q| {
            asked.lock().unwrap().push((q.dir, q.dst.file_name().unwrap().to_string_lossy().to_string()));
            overwrite(q)
        });
        assert_eq!(*asked.lock().unwrap(), vec![(false, "a.txt".to_string())]);
        assert_eq!((p.ok_files, p.failed), (3, 0), "{:?}", p.errors);
        assert_eq!(read(&dst.join("tree").join("a.txt")), "A");
        assert_eq!(read(&dst.join("tree").join("new.txt")), "N");
        assert_eq!(read(&dst.join("tree").join("only.txt")), "KEEP", "コピー先にだけあるものは残す");
        // 同名のファイルが無ければ何も尋ねない
        std::fs::create_dir_all(d.path("other").join("tree")).unwrap();
        write(&d.path("other").join("tree").join("c.txt"), "C");
        let asked = Mutex::new(0);
        let p = run(JobKind::Copy, d.path("other").join("tree"), &dst, &|q| {
            *asked.lock().unwrap() += 1;
            overwrite(q)
        });
        assert_eq!(*asked.lock().unwrap(), 0);
        assert_eq!((p.ok_files, p.failed), (1, 0), "{:?}", p.errors);
        assert_eq!(read(&dst.join("tree").join("c.txt")), "C");
        // 同じ場所へのコピーは重ねられないので尋ねる
        let asked = Mutex::new(Vec::new());
        let p = run(JobKind::Copy, d.path("tree"), &d.0, &|q| {
            asked.lock().unwrap().push((q.dir, q.same));
            Answer::Resolve { res: Resolution::Skip, all: false }
        });
        assert_eq!(*asked.lock().unwrap(), vec![(true, true)]);
        assert_eq!(p.skipped, 1, "{:?}", p.errors);
        // 移動も尋ねずに中へ
        let asked = Mutex::new(Vec::new());
        let p = run(JobKind::Move, d.path("tree"), &dst, &|q| {
            asked.lock().unwrap().push(q.dir);
            overwrite(q)
        });
        assert!(!asked.lock().unwrap().contains(&true), "{:?}", asked.lock().unwrap());
        assert_eq!(p.failed, 0, "{:?}", p.errors);
        assert!(!d.path("tree").exists());
        assert_eq!(read(&dst.join("tree").join("only.txt")), "KEEP");
    }

    /// 同じファイルへのコピーでも、しないの以降全ては 2 つ目に効く
    #[test]
    fn same_file_skip_all_asks_once() {
        let d = TempDir::new("sameskip");
        write(&d.path("a.txt"), "A");
        write(&d.path("b.txt"), "B");
        let n = Mutex::new(0);
        let p = run_job(JobKind::Copy, vec![d.path("a.txt"), d.path("b.txt")], Some(d.0.clone()), |q| {
            assert!(q.same);
            *n.lock().unwrap() += 1;
            Answer::Resolve { res: Resolution::Skip, all: true }
        });
        assert_eq!((*n.lock().unwrap(), p.skipped, p.failed), (1, 2, 0), "{:?}", p.errors);
        assert_eq!(read(&d.path("a.txt")), "A");
    }

    #[test]
    fn pack_counts_success_only_after_saved() {
        let d = TempDir::new("pkl");
        write(&d.path("a.txt"), "A");
        let zp = d.path("a.zip");
        write(&zp, "OLDZIP");
        // 既存の書庫を他のプロセスが使用中 → 置き換えに失敗する
        let lock = lock_exclusive(&zp);
        let p = run_job(JobKind::Pack, vec![d.path("a.txt")], Some(zp.clone()), overwrite);
        drop(lock);
        assert_eq!((p.ok_files, p.ok_bytes, p.failed), (0, 0, 1), "{:?}", p.errors);
        assert!(!p.errors.is_empty());
        assert_eq!(read(&zp), "OLDZIP");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 保存できれば成功として数える
        let p = run_job(JobKind::Pack, vec![d.path("a.txt")], Some(zp.clone()), overwrite);
        assert_eq!((p.ok_files, p.ok_bytes, p.failed), (1, 1, 0), "{:?}", p.errors);
    }

    // ------------------------------------------------------------ LHA

    /// 疑似乱数（再現できるように固定の種）
    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    /// (生の名前, 方式, ヘッダーレベル, OS, 中身)
    type LhaEntry = (Vec<u8>, String, u8, u8, Vec<u8>);

    /// 書庫の全項目を delharc で読む
    fn lha_entries(p: &Path) -> Vec<LhaEntry> {
        use std::io::Read as _;
        let mut rd = delharc::parse_file(p).unwrap();
        let mut v = Vec::new();
        loop {
            let h = rd.header().clone();
            let mut data = Vec::new();
            if rd.is_decoder_supported() {
                rd.read_to_end(&mut data).unwrap();
                assert!(rd.crc_is_ok(), "CRC {:?}", String::from_utf8_lossy(&h.filename));
            }
            v.push((h.filename.to_vec(), String::from_utf8_lossy(&h.compression).to_string(), h.level, h.os_type, data));
            if !rd.next_file().unwrap() {
                break;
            }
        }
        v
    }

    #[test]
    fn lh5_encoder_roundtrip() {
        let d = TempDir::new("lh5");
        let text: Vec<u8> = (0..60000).flat_map(|i| format!("行 {} の内容。The quick brown fox {}\r\n", i, i % 97).into_bytes()).collect();
        let mut periodic = Vec::new();
        for period in [8191usize, 8192, 8193, 300] {
            let unit = noise(period, period as u32);
            for _ in 0..4 {
                periodic.extend_from_slice(&unit);
            }
        }
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty", vec![]),
            ("one", b"A".to_vec()),
            ("abc", b"abcabcabc".to_vec()),
            ("zeros", vec![0u8; 1 << 20]),
            ("noise", noise(300_000, 7)),
            ("text", text),
            ("periodic", periodic),
            ("b8191", noise(8191, 3).repeat(2)),
            ("b16700", vec![b'x'; 16700]),
            ("mixed", [noise(5000, 9), vec![7u8; 70000], noise(20000, 11), b"abc".repeat(30000)].concat()),
        ];
        let zp = d.path("t.lzh");
        let mut a = lha::LhaArchive::new(File::create(&zp).unwrap());
        for (name, data) in &cases {
            write_bytes(&d.path(name), data);
            let mut f = File::open(d.path(name)).unwrap();
            let n = match a.add_file(&[name.as_bytes().to_vec()], lha::dos_time(None), &mut f, &mut |_| true) {
                Ok(n) => n,
                Err(_) => panic!("add_file {}", name),
            };
            assert_eq!(n, data.len() as u64);
        }
        a.finish().unwrap();
        let entries = lha_entries(&zp);
        assert_eq!(entries.len(), cases.len());
        for ((name, data), (raw, method, level, os, got)) in cases.iter().zip(entries) {
            assert_eq!(raw, name.as_bytes());
            assert_eq!(level, 1);
            assert_eq!(os, b'M');
            assert!(&got == data, "{}: 中身が一致しない ({} / {})", name, got.len(), data.len());
            let compressible = matches!(*name, "zeros" | "text" | "periodic" | "b8191" | "b16700" | "mixed");
            assert_eq!(method, if compressible { "-lh5-" } else { "-lh0-" }, "{}", name);
        }
        // 圧縮率の目安（テキストは 1/4 以下）
        let (v, _) = lha::compress_to_vec(&cases[5].1);
        assert!(v.len() * 4 < cases[5].1.len(), "{} / {}", v.len(), cases[5].1.len());
    }

    fn write_bytes(p: &Path, b: &[u8]) {
        std::fs::write(p, b).unwrap();
    }

    #[test]
    fn lha_pack_unpack_sjis_and_other_tools() {
        let d = TempDir::new("lzh");
        let src = d.path("src");
        std::fs::create_dir_all(src.join("ソフト").join("空")).unwrap();
        write(&src.join("表示.txt"), "表示の中身");
        write(&src.join("ソフト").join("readme.txt"), &"README ".repeat(1000));
        write_bytes(&src.join("ソフト").join("zero.bin"), b"");
        write(&src.join("emoji😀.txt"), "E");
        let old = SystemTime::now() - Duration::from_secs(86400 * 400);
        OpenOptions::new().write(true).open(src.join("表示.txt")).unwrap().set_modified(old).unwrap();
        let zp = d.path("古い.lzh");
        let p = run_job(JobKind::Pack, vec![src.join("表示.txt"), src.join("ソフト"), src.join("emoji😀.txt")], Some(zp.clone()), overwrite);
        // 絵文字は Shift_JIS で表せないので入れない（失敗として報告）
        assert_eq!((p.ok_files, p.failed), (3, 1), "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("Shift_JIS")), "{:?}", p.errors);
        // 名前は Shift_JIS・区切りは「\」、空のディレクトリだけ -lhd-
        let entries = lha_entries(&zp);
        let sj = |s: &str| encoding_rs::SHIFT_JIS.encode(s).0.into_owned();
        let names: Vec<&Vec<u8>> = entries.iter().map(|e| &e.0).collect();
        for n in ["表示.txt", "ソフト\\readme.txt", "ソフト\\zero.bin", "ソフト\\空\\"] {
            assert!(names.contains(&&sj(n)), "{} がない", n);
        }
        assert_eq!(entries.len(), 4);
        assert!(entries.iter().any(|e| e.1 == "-lhd-" && e.0 == sj("ソフト\\空\\")));
        // 自分で解凍
        let out = d.path("out");
        let p = run_job(JobKind::Unpack, vec![zp.clone()], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (3, 0), "{:?}", p.errors);
        assert!(p.errors.is_empty(), "{:?}", p.errors);
        assert_eq!(read(&out.join("表示.txt")), "表示の中身");
        assert_eq!(read(&out.join("ソフト").join("readme.txt")), "README ".repeat(1000));
        assert_eq!(std::fs::read(out.join("ソフト").join("zero.bin")).unwrap().len(), 0);
        assert!(out.join("ソフト").join("空").is_dir());
        let m = std::fs::metadata(out.join("表示.txt")).unwrap().modified().unwrap();
        let diff = m.duration_since(old).unwrap_or_else(|e| e.duration());
        assert!(diff <= Duration::from_secs(2), "{:?}", diff);
        // Windows 標準の tar.exe でも読める
        let chk = d.path("tar");
        std::fs::create_dir(&chk).unwrap();
        let st = std::process::Command::new(tar_exe())
            .args(["-xf", "-"])
            .current_dir(&chk)
            .stdin(File::open(&zp).unwrap())
            .status()
            .unwrap();
        assert!(st.success());
        assert_eq!(read(&chk.join("ソフト").join("readme.txt")), "README ".repeat(1000));
        assert_eq!(read(&chk.join("表示.txt")), "表示の中身");
        // 7-Zip があれば 7-Zip でも
        if let Ok(st) = std::process::Command::new("7z")
            .arg("x")
            .arg("-y")
            .arg(format!("-o{}", disp_path(&d.path("7z"))))
            .arg(&zp)
            .stdout(std::process::Stdio::null())
            .status()
        {
            assert!(st.success());
            assert_eq!(read(&d.path("7z").join("ソフト").join("readme.txt")), "README ".repeat(1000));
            assert_eq!(read(&d.path("7z").join("表示.txt")), "表示の中身");
        } else {
            test_note!("省略: 7z がありません");
        }
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    #[test]
    fn lha_unpack_refuses_unsafe_names_and_broken_data() {
        let d = TempDir::new("lzhbad");
        write(&d.path("data.txt"), "NEWDATA!");
        let zp = d.path("bad.lzh");
        let mut a = lha::LhaArchive::new(File::create(&zp).unwrap());
        for parts in [vec![b"..".to_vec(), b"evil1.txt".to_vec()], vec![b"C:".to_vec(), b"evil2.txt".to_vec()], vec![b"ok.txt".to_vec()]] {
            let mut f = File::open(d.path("data.txt")).unwrap();
            assert!(a.add_file(&parts, lha::dos_time(None), &mut f, &mut |_| true).is_ok());
        }
        a.finish().unwrap();
        let out = d.path("a").join("out");
        std::fs::create_dir_all(&out).unwrap();
        let p = run_job(JobKind::Unpack, vec![zp.clone()], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (1, 2), "{:?}", p.errors);
        assert_eq!(read(&out.join("ok.txt")), "NEWDATA!");
        assert!(walk(&d.0).iter().all(|x| !x.to_string_lossy().contains("evil")));
        // 中身が壊れていれば（CRC 不一致）既存のファイルは置き換えない
        write(&out.join("ok.txt"), "OLD");
        let mut bytes = std::fs::read(&zp).unwrap();
        let at = bytes.windows(8).rposition(|w| w == b"NEWDATA!").unwrap();
        bytes[at] = b'X';
        std::fs::write(d.path("broken.lzh"), bytes).unwrap();
        let p = run_job(JobKind::Unpack, vec![d.path("broken.lzh")], Some(out.clone()), overwrite);
        assert_eq!((p.ok_files, p.failed), (0, 3), "{:?}", p.errors);
        assert!(p.errors.iter().any(|e| e.contains("CRC")), "{:?}", p.errors);
        assert_eq!(read(&out.join("ok.txt")), "OLD");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());

        // 一覧（閲覧用）: 危険な名前は含めない。読み出しは最後まで読めば CRC を確かめる
        let l = list_archive(&zp).unwrap();
        assert_eq!(l.skipped, 2);
        assert_eq!(l.items.len(), 1);
        assert_eq!((l.items[0].parts.clone(), l.items[0].size, l.items[0].index), (vec!["ok.txt".to_string()], 8, 2));
        assert_eq!(read_archive_entry(&zp, 2, 1 << 20).unwrap(), (b"NEWDATA!".to_vec(), 8));
        assert_eq!(read_archive_entry(&zp, 2, 3).unwrap(), (b"NEW".to_vec(), 8));
        let e = read_archive_entry(&d.path("broken.lzh"), 2, 1 << 20).unwrap_err();
        assert!(e.contains("CRC"), "{}", e);
        assert!(read_archive_entry(&zp, 5, 100).is_err());
        assert!(list_archive(&d.path("data.txt")).is_err());
    }

    #[test]
    fn lh5_encoder_fuzz() {
        let d = TempDir::new("lh5f");
        let zp = d.path("f.lzh");
        let mut a = lha::LhaArchive::new(File::create(&zp).unwrap());
        let mut cases = Vec::new();
        for i in 0..60u32 {
            // 乱数・繰り返し・連続を混ぜた、大きさもまちまちのデータ
            let r = noise(64, i + 100);
            let mut v = Vec::new();
            let target = (r[0] as usize * 977 + r[1] as usize * 13) % 150_000;
            let mut k = 2;
            while v.len() < target {
                let kind = r[k % 64] % 4;
                let n = 1 + (r[(k + 1) % 64] as usize * 37 + k * 11) % 3000;
                match kind {
                    0 => v.extend(noise(n, i * 1000 + k as u32)),
                    1 => v.extend(std::iter::repeat_n(r[(k + 2) % 64], n)),
                    2 if v.len() > 10 => {
                        let from = (r[(k + 3) % 64] as usize * 131) % v.len();
                        let len = n.min(v.len() - from);
                        let copy = v[from..from + len].to_vec();
                        v.extend(copy);
                    }
                    _ => v.extend(b"0123456789abcdef".iter().cycle().take(n)),
                }
                k += 1;
            }
            v.truncate(target);
            let name = format!("c{}", i);
            write_bytes(&d.path(&name), &v);
            let mut f = File::open(d.path(&name)).unwrap();
            assert!(a.add_file(&[name.clone().into_bytes()], 0x0021_0000, &mut f, &mut |_| true).is_ok());
            cases.push(v);
        }
        a.finish().unwrap();
        let entries = lha_entries(&zp);
        assert_eq!(entries.len(), cases.len());
        for (i, (e, v)) in entries.iter().zip(&cases).enumerate() {
            assert!(&e.4 == v, "c{}: 一致しない（{} バイト, {}）", i, v.len(), e.1);
        }
        // 別の実装（7-Zip）でも CRC まで確かめる
        match std::process::Command::new("7z").arg("t").arg(&zp).stdout(std::process::Stdio::null()).status() {
            Ok(st) => assert!(st.success(), "7z t で失敗"),
            Err(_) => test_note!("省略: 7z がありません"),
        }
    }

    /// 実物の書庫で解凍を試す（FDMODOKI_SAMPLE_ARCHIVES に書庫のあるフォルダを指定したときだけ）
    #[test]
    fn sample_archives_unpack() {
        let Some(dir) = std::env::var_os("FDMODOKI_SAMPLE_ARCHIVES") else {
            test_note!("省略: FDMODOKI_SAMPLE_ARCHIVES が未設定");
            return;
        };
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if archive_format(&p.file_name().unwrap().to_string_lossy()).is_none() {
                continue;
            }
            let d = TempDir::new("sample");
            let r = run_job(JobKind::Unpack, vec![p.clone()], Some(d.path("out")), overwrite);
            test_note!("{}: 成功 {} / 失敗 {} {:?}", disp_path(&p), r.ok_files, r.failed, r.errors);
            for f in walk(&d.path("out")) {
                test_note!("  {} ({} バイト)", disp_path(&f), std::fs::metadata(&f).map(|m| m.len()).unwrap_or(0));
            }
            if let Some(keep) = std::env::var_os("FDMODOKI_SAMPLE_KEEP") {
                for f in walk(&d.path("out")) {
                    if f.is_file() {
                        let _ = std::fs::copy(&f, Path::new(&keep).join(f.file_name().unwrap()));
                    }
                }
            }
            assert!(r.errors.is_empty() && r.failed == 0 && r.ok_files > 0, "{}", disp_path(&p));
            assert!(d.leftovers().is_empty());
        }
    }

    #[test]
    fn lha_unpack_tolerates_ctrl_z_padding() {
        let d = TempDir::new("lzhpad");
        write(&d.path("a.txt"), &"ABC ".repeat(500));
        // 最後の項目は無圧縮（lh0）で、中身自体が 0x1A で終わる（詰め物と取り違えてはいけない）
        let tail = [noise(3000, 5), vec![0x1A; 7]].concat();
        write_bytes(&d.path("tail.bin"), &tail);
        let zp = d.path("base.lzh");
        let mut a = lha::LhaArchive::new(File::create(&zp).unwrap());
        for n in ["a.txt", "tail.bin"] {
            let mut f = File::open(d.path(n)).unwrap();
            assert!(a.add_file(&[n.as_bytes().to_vec()], lha::dos_time(None), &mut f, &mut |_| true).is_ok());
        }
        a.finish().unwrap();
        assert_eq!(lha_entries(&zp)[1].1, "-lh0-");
        let base = std::fs::read(&zp).unwrap();
        let body = &base[..base.len() - 1]; // 終端の 0 を除いたもの
        let variants: Vec<(&str, Vec<u8>)> = vec![
            ("終端+詰め物", [base.clone(), vec![0x1A; 31]].concat()),
            ("終端なし+詰め物", [body.to_vec(), vec![0x1A; 128]].concat()),
            ("終端なし", body.to_vec()),
            ("詰め物 5000", [base.clone(), vec![0x1A; 5000]].concat()),
        ];
        for (name, bytes) in variants {
            let p = d.path(&format!("{}.lzh", name));
            std::fs::write(&p, bytes).unwrap();
            let out = d.path(&format!("out-{}", name));
            let r = run_job(JobKind::Unpack, vec![p], Some(out.clone()), overwrite);
            assert_eq!((r.ok_files, r.failed), (2, 0), "{}: {:?}", name, r.errors);
            assert!(r.errors.is_empty(), "{}: {:?}", name, r.errors);
            assert_eq!(read(&out.join("a.txt")), "ABC ".repeat(500));
            assert_eq!(std::fs::read(out.join("tail.bin")).unwrap(), tail, "{}", name);
        }
    }

    #[test]
    fn lha_names_are_shift_jis_even_if_valid_utf8() {
        // 「ﾂｩ」の Shift_JIS（C2 A9）は UTF-8 の「©」としても読めてしまう
        let d = TempDir::new("lzhsj");
        let src = d.path("ﾂｩ.txt");
        write(&src, "kana");
        let zp = d.path("k.lzh");
        let p = run_job(JobKind::Pack, vec![src.clone()], Some(zp.clone()), overwrite);
        assert_eq!(p.ok_files, 1, "{:?}", p.errors);
        assert_eq!(lha_entries(&zp)[0].0, vec![0xC2, 0xA9, b'.', b't', b'x', b't']);
        let l = list_archive(&zp).unwrap();
        assert_eq!(l.items[0].parts, ["ﾂｩ.txt"]);
        let out = d.path("out");
        let p = run_job(JobKind::Unpack, vec![zp], Some(out.clone()), overwrite);
        assert_eq!(p.ok_files, 1, "{:?}", p.errors);
        assert_eq!(read(&out.join("ﾂｩ.txt")), "kana");
    }
}
