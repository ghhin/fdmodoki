//! 圧縮・解凍
//!
//! - ZIP は自前で読み書きする（ファイル名の文字コードと上書き保護を自分で制御するため）。
//!   - 圧縮：ファイル名は UTF-8（非 ASCII なら UTF-8 フラグ付き）、Deflate。
//!   - 解凍：UTF-8 として正しい名前は UTF-8、そうでなければ Shift_JIS（CP932）として読む。
//! - それ以外の形式（7z / rar / lzh / tar.* / cab / iso）は Windows 標準の tar.exe（bsdtar）で
//!   解凍先の中の作業フォルダへ展開してから、通常の移動と同じ手順（上書き確認・保護）で配置する。
//!
//! どちらも既存ファイルの扱いはコピーと同じ：一時ファイルへ書き出し、確認してから置き換える。
//! 書庫の中の危険な名前（絶対パス・「..」・ドライブ指定・予約名など）は展開せずに報告する。

use super::*;
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use zip::extra_fields::ExtraField;
use zip::read::ZipFile;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::fsutil::{filetime_to_system, from_local_time, local_time, LocalTime};

const CHUNK: usize = 1 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArchiveFormat {
    /// 自前で読み書き
    Zip,
    /// tar.exe で展開
    Tar,
}

/// 名前から書庫の形式を判定する（解凍できるものだけ）
pub fn archive_format(name: &str) -> Option<ArchiveFormat> {
    let n = name.to_lowercase();
    if n.ends_with(".zip") {
        return Some(ArchiveFormat::Zip);
    }
    const TAR: &[&str] = &[
        ".7z", ".rar", ".lzh", ".lha", ".tar", ".tgz", ".tar.gz", ".tbz", ".tbz2", ".tar.bz2", ".txz", ".tar.xz", ".tzst",
        ".tar.zst", ".tar.lzma", ".cab", ".iso", ".cpio", ".xar",
    ];
    TAR.iter().any(|e| n.ends_with(e)).then_some(ArchiveFormat::Tar)
}

/// 書庫内の名前をパスの要素へ分ける。展開してはいけない名前は理由を返す。
pub(super) fn safe_parts(name: &str) -> Result<Vec<String>, &'static str> {
    if name.starts_with(['/', '\\']) {
        return Err("絶対パスの項目は展開しません");
    }
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let mut v = Vec::new();
    for c in name.split(['/', '\\']) {
        if c.is_empty() || c == "." {
            continue;
        }
        if c == ".." {
            return Err("「..」を含む項目は展開しません");
        }
        if c.contains(':') {
            return Err("ドライブ指定や「:」を含む項目は展開しません");
        }
        if c.chars().any(|ch| (ch as u32) < 0x20 || "<>\"|?*".contains(ch)) {
            return Err("Windows で使えない文字を含む項目は展開しません");
        }
        if c.ends_with(['.', ' ']) {
            return Err("末尾が「.」か空白の名前は展開しません");
        }
        let stem = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            return Err("デバイス名（CON・NUL など）の項目は展開しません");
        }
        v.push(c.to_string());
    }
    Ok(v)
}

/// ZIP の項目名：UTF-8 として正しければ UTF-8、そうでなければ Shift_JIS（CP932）
pub(super) fn decode_name(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::SHIFT_JIS.decode_without_bom_handling(raw).0.into_owned(),
    }
}

/// tar.exe のメッセージ（UTF-8 でなければ CP932）
fn decode_console(raw: &[u8]) -> String {
    decode_name(raw)
}

fn entry_mtime(e: &ZipFile<'_, BufReader<File>>) -> Option<SystemTime> {
    for f in e.extra_data_fields() {
        match f {
            ExtraField::Ntfs(n) if n.mtime() != 0 => return Some(filetime_to_system(n.mtime())),
            ExtraField::ExtendedTimestamp(t) => {
                if let Some(s) = t.mod_time() {
                    return Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s as u64));
                }
            }
            _ => {}
        }
    }
    let d = e.last_modified()?;
    from_local_time(&LocalTime {
        year: d.year(),
        month: d.month() as u16,
        day: d.day() as u16,
        hour: d.hour() as u16,
        min: d.minute() as u16,
        sec: d.second() as u16,
    })
}

fn zip_options(modified: Option<SystemTime>) -> SimpleFileOptions {
    let mut o = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    if let Some(dt) = modified.and_then(local_time).and_then(|t| {
        DateTime::from_date_and_time(t.year, t.month as u8, t.day as u8, t.hour as u8, t.min as u8, t.sec as u8).ok()
    }) {
        o = o.last_modified_time(dt);
    }
    o
}

fn zip_err(e: zip::result::ZipError) -> io::Error {
    match e {
        zip::result::ZipError::Io(e) => e,
        e => io::Error::other(e.to_string()),
    }
}

/// `dir` に一時ファイルを新規作成する
fn create_temp(dir: &Path) -> io::Result<(PathBuf, File)> {
    for _ in 0..16 {
        let t = temp_path(dir);
        match OpenOptions::new().write(true).create_new(true).open(&t) {
            Ok(f) => return Ok((t, f)),
            Err(e) if is_exists_err(&e) || e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from_raw_os_error(ERROR_FILE_EXISTS))
}

fn tar_exe() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("tar.exe")
}

/// 圧縮しないもの（作成中の書庫）
struct Exclude {
    paths: Vec<PathBuf>,
    ids: Vec<FileId>,
}

enum PumpErr {
    Cancelled,
    Read(io::Error),
    Write(io::Error),
}

/// 圧縮を打ち切る理由
enum Stop {
    Cancelled,
    /// 書庫自体へ書き込めない
    Fatal(String),
}

impl Worker {
    /// 読み込み側から書き込み側へ写す（中断・進捗つき）
    fn pump<R: Read + ?Sized, W: Write + ?Sized>(&self, r: &mut R, w: &mut W, base: u64) -> Result<u64, PumpErr> {
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            if self.cancelled() {
                return Err(PumpErr::Cancelled);
            }
            let n = match r.read(&mut buf) {
                Ok(0) => return Ok(done),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(PumpErr::Read(e)),
            };
            w.write_all(&buf[..n]).map_err(PumpErr::Write)?;
            done += n as u64;
            let mut p = self.p();
            p.cur_done = done;
            p.proc_bytes = base + done;
        }
    }

    fn begin_item(&self, shown: &Path, size: u64) -> u64 {
        let mut p = self.p();
        p.current = disp_path(shown);
        p.cur_size = size;
        p.cur_done = 0;
        p.proc_bytes
    }

    fn end_item(&self, base: u64, size: u64) {
        let mut p = self.p();
        p.proc_bytes = base + size;
        p.cur_done = size;
    }

    // ================================================================ 圧縮

    pub(super) fn pack(&mut self, sources: &[PathBuf], dest: &Path) {
        let (mut files, mut bytes) = (0u64, 0u64);
        for s in sources {
            if self.cancelled() {
                return;
            }
            self.count_tree(s, &mut files, &mut bytes);
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = "圧縮中".into();
        }
        let Some(first) = sources.first() else { return };
        let info = FileInfo { size: bytes, modified: Some(SystemTime::now()) };
        // 既存の書庫への上書きは先に確認する（作ってから断られると無駄になる）
        let (mut target, mut replace) = match self.decide(first, dest, None, Some(&info)) {
            Decision::Write { target, replace } => (target, replace),
            Decision::Skip => return self.item_skip(dest),
            Decision::Fail(m) => return self.note_error(m),
            Decision::Abort => return self.cancel.store(true, Ordering::Relaxed),
        };
        let (Some(dir), Some(fname)) = (target.parent(), target.file_name()) else {
            return self.note_error(format!("{}: 作成先が不正です", disp_path(&target)));
        };
        // 作成先のフォルダは確定まで保持し、実体のパスへ書く（途中でリンクへ差し替えられない）
        let (_dir_held, dir) = match hold_dest(dir) {
            Ok(x) => x,
            Err(m) => return self.note_error(m),
        };
        target = dir.join(fname);
        let (tmp, file) = match create_temp(&dir) {
            Ok(x) => x,
            Err(e) => return self.note_error(format!("{}: 書庫を作成できません: {}", disp_path(&target), err_text(&e))),
        };
        // 作成中の一時ファイルと書庫自身は入れない（親フォルダごと圧縮する場合）。名前とファイル ID の両方で判定
        let exclude = Exclude {
            paths: vec![tmp.clone(), target.clone()],
            ids: [file_id(&tmp).ok(), file_id(&target).ok()].into_iter().flatten().collect(),
        };
        // 書庫へ入れた数。書庫の保存が確定してから成功として数える
        let mut packed = (0u64, 0u64);
        let mut zw = ZipWriter::new(BufWriter::with_capacity(CHUNK, file)).set_auto_large_file();
        let mut stop = None;
        for s in sources {
            let name = match s.file_name().map(|n| n.to_str()) {
                Some(Some(n)) => n.to_string(),
                Some(None) => {
                    self.item_fail(format!("{}: 名前を UTF-8 に変換できないため圧縮できません", disp_path(s)));
                    continue;
                }
                None => {
                    self.item_fail(format!("{}: ルートは圧縮できません", disp_path(s)));
                    continue;
                }
            };
            if let Err(e) = self.pack_item(&mut zw, s, &name, &exclude, &target, &mut packed) {
                stop = Some(e);
                break;
            }
        }
        let finished = match stop {
            // 一時ファイルを消す前に閉じる（開いたままだと削除できない）
            Some(Stop::Cancelled) => {
                drop(zw);
                Err(None)
            }
            Some(Stop::Fatal(m)) => {
                drop(zw);
                Err(Some(m))
            }
            None => zw
                .finish()
                .map_err(zip_err)
                .and_then(|w| w.into_inner().map_err(|e| e.into_error()))
                .and_then(|f| f.sync_all())
                .map_err(|e| Some(format!("{}: 書庫へ書き込めません: {}", disp_path(&target), err_text(&e)))),
        };
        if let Err(m) = finished {
            // 書きかけの書庫は捨てる（既存の書庫はそのまま）
            self.discard_temp(&tmp);
            match m {
                Some(m) => {
                    self.note_error(m);
                    self.pack_lost(packed.0);
                }
                None => self.cancel.store(true, Ordering::Relaxed),
            }
            return;
        }
        loop {
            match self.commit(&tmp, &target, replace.as_ref()) {
                Commit::Done => {
                    let mut p = self.p();
                    p.ok_files += packed.0;
                    p.ok_bytes += packed.1;
                    return;
                }
                Commit::Conflict => match self.decide(first, &target, None, Some(&info)) {
                    Decision::Write { target: t, replace: r } => {
                        target = t;
                        replace = r;
                    }
                    Decision::Skip => {
                        self.discard_temp(&tmp);
                        return self.item_skip(&target);
                    }
                    Decision::Fail(m) => {
                        self.discard_temp(&tmp);
                        self.note_error(m);
                        return self.pack_lost(packed.0);
                    }
                    Decision::Abort => {
                        self.discard_temp(&tmp);
                        return self.cancel.store(true, Ordering::Relaxed);
                    }
                },
                Commit::Failed(e) => {
                    self.discard_temp(&tmp);
                    self.note_error(format!("{}: 書庫を保存できません: {}", disp_path(&target), err_text(&e)));
                    return self.pack_lost(packed.0);
                }
            }
        }
    }

    /// 書庫を保存できなかったとき、書庫へ入れたつもりのファイルを失敗として数える
    fn pack_lost(&self, files: u64) {
        if files > 0 {
            let mut p = self.p();
            p.failed += files;
            p.errors.push(format!("書庫を保存できなかったため、{} 個のファイルは圧縮されていません", files));
        }
    }

    fn pack_item<W: Write + io::Seek>(
        &mut self,
        zw: &mut ZipWriter<W>,
        path: &Path,
        zname: &str,
        exclude: &Exclude,
        archive: &Path,
        packed: &mut (u64, u64),
    ) -> Result<(), Stop> {
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        if exclude.paths.iter().any(|x| path_eq(x, path)) {
            return Ok(());
        }
        let fatal = |e: io::Error| Stop::Fatal(format!("{}: 書庫へ書き込めません: {}", disp_path(archive), err_text(&e)));
        let md = match probe(path) {
            Ok(Some(m)) => m,
            Ok(None) => {
                self.item_fail(format!("{}: 見つかりません", disp_path(path)));
                return Ok(());
            }
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                return Ok(());
            }
        };
        match kind_of(&md) {
            Kind::FileLink | Kind::DirLink => {
                self.item_fail(format!("{}: リンク／ジャンクションは圧縮しません", disp_path(path)));
                Ok(())
            }
            Kind::Dir => {
                zw.add_directory(format!("{}/", zname), zip_options(md.modified().ok())).map_err(|e| fatal(zip_err(e)))?;
                let Some((names, _)) = self.list_dir(path) else { return Ok(()) };
                for n in names {
                    let child = path.join(&n);
                    match n.to_str() {
                        Some(s) => self.pack_item(zw, &child, &format!("{}/{}", zname, s), exclude, archive, packed)?,
                        None => self.item_fail(format!("{}: 名前を UTF-8 に変換できないため圧縮できません", disp_path(&child))),
                    }
                }
                Ok(())
            }
            Kind::File => {
                if let Ok(id) = file_id(path) {
                    if exclude.ids.iter().any(|x| id_eq(x, &id)) {
                        return Ok(());
                    }
                }
                let size = md.len();
                let base = self.begin_item(path, size);
                let mut f = match File::open(path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.end_item(base, size);
                        self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                        return Ok(());
                    }
                };
                let opts = zip_options(md.modified().ok()).large_file(size >= 0xFFFF_FFFF);
                zw.start_file(zname, opts).map_err(|e| fatal(zip_err(e)))?;
                let r = self.pump(&mut f, zw, base);
                self.end_item(base, size);
                match r {
                    Ok(n) => {
                        // 成功として数えるのは書庫の保存が確定してから（pack）
                        self.p().proc_files += 1;
                        packed.0 += 1;
                        packed.1 += n;
                        Ok(())
                    }
                    Err(PumpErr::Cancelled) => Err(Stop::Cancelled),
                    Err(PumpErr::Write(e)) => Err(fatal(e)),
                    Err(PumpErr::Read(e)) => {
                        // 読めなかったファイルは書庫から外して続ける
                        zw.abort_file().map_err(|e| fatal(zip_err(e)))?;
                        self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                        Ok(())
                    }
                }
            }
        }
    }

    // ================================================================ 解凍

    pub(super) fn unpack(&mut self, archive: &Path, dest: &Path) {
        match probe(dest) {
            Ok(None) => {
                if let Err(e) = std::fs::create_dir(dest) {
                    return self.note_error(format!("{}: ディレクトリを作成できません: {}", disp_path(dest), err_text(&e)));
                }
            }
            Ok(Some(_)) => {}
            Err(e) => return self.note_error(format!("{}: 確認できません: {}", disp_path(dest), err_text(&e))),
        }
        // 解凍先は最後まで保持し、実体のパスへ書く
        let (_dest_held, dest) = match hold_dest(dest) {
            Ok(x) => x,
            Err(m) => return self.note_error(m),
        };
        let name = archive.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match archive_format(&name) {
            Some(ArchiveFormat::Zip) => self.unpack_zip(archive, &dest),
            Some(ArchiveFormat::Tar) => self.unpack_tar(archive, &dest),
            None => self.note_error(format!("{}: 対応していない形式です", disp_path(archive))),
        }
    }

    /// `dest` の下に `parts` のディレクトリを用意する（リンクの中へは書かない）。
    /// 用意したディレクトリは `held` で解凍が終わるまで保持する（確認済みのフォルダを
    /// 問い合わせの待ち時間などにリンクへ差し替えられ、解凍先の外へ書かされることを防ぐ）。
    fn ensure_dirs(&self, dest: &Path, parts: &[String], held: &mut HashMap<PathBuf, File>) -> Result<(), String> {
        let mut p = dest.to_path_buf();
        for c in parts {
            p.push(c);
            if !held.contains_key(&p) {
                let h = self.prepare_dir(&p)?;
                held.insert(p.clone(), h);
            }
        }
        Ok(())
    }

    fn unpack_zip(&mut self, archive: &Path, dest: &Path) {
        let f = match File::open(archive) {
            Ok(f) => f,
            Err(e) => return self.note_error(format!("{}: {}", disp_path(archive), err_text(&e))),
        };
        let mut za = match ZipArchive::new(BufReader::new(f)) {
            Ok(z) => z,
            Err(e) => return self.note_error(format!("{}: ZIP として読めません: {}", disp_path(archive), e)),
        };
        let (mut files, mut bytes) = (0u64, 0u64);
        for i in 0..za.len() {
            if let Ok(e) = za.by_index_raw(i) {
                if !e.name_raw().ends_with(b"/") {
                    files += 1;
                    bytes += e.size();
                }
            }
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = "解凍中".into();
        }
        let mut held = HashMap::new();
        for i in 0..za.len() {
            if self.cancelled() {
                break;
            }
            let (name, is_link, encrypted, size, mtime) = match za.by_index_raw(i) {
                Ok(e) => (decode_name(e.name_raw()), e.is_symlink(), e.encrypted(), e.size(), entry_mtime(&e)),
                Err(e) => {
                    self.item_fail(format!("{}: {} 番目の項目を読めません: {}", disp_path(archive), i + 1, e));
                    continue;
                }
            };
            // ディレクトリかどうかは復号後の名前で判断する（Shift_JIS の 2 バイト目が「\」のことがある）
            let is_dir = name.ends_with(['/', '\\']);
            let parts = match safe_parts(&name) {
                Ok(p) if p.is_empty() => continue,
                Ok(p) => p,
                Err(m) => {
                    self.item_fail(format!("{}: {}: {}", disp_path(archive), name, m));
                    continue;
                }
            };
            if is_dir {
                if let Err(m) = self.ensure_dirs(dest, &parts, &mut held) {
                    self.note_error(m);
                }
                continue;
            }
            let dst = parts.iter().fold(dest.to_path_buf(), |p, c| p.join(c));
            if is_link {
                self.item_fail(format!("{}: シンボリックリンクは展開しません", disp_path(&dst)));
                continue;
            }
            if encrypted {
                self.item_fail(format!("{}: パスワード付きの項目には対応していません", disp_path(&dst)));
                continue;
            }
            if let Err(m) = self.ensure_dirs(dest, &parts[..parts.len() - 1], &mut held) {
                self.item_fail(m);
                continue;
            }
            if let Flow::Abort = self.unpack_entry(&mut za, i, archive, &dst, FileInfo { size, modified: mtime }) {
                self.cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
    }

    fn unpack_entry<R: Read + io::Seek>(&mut self, za: &mut ZipArchive<R>, i: usize, archive: &Path, dst: &Path, info: FileInfo) -> Flow {
        let base = self.begin_item(dst, info.size);
        let mut dst = dst.to_path_buf();
        let mut tmp: Option<PathBuf> = None;
        let outcome = loop {
            if self.cancelled() {
                break Outcome::Aborted;
            }
            let (target, replace) = match self.decide(archive, &dst, None, Some(&info)) {
                Decision::Skip => break Outcome::Skipped,
                Decision::Abort => break Outcome::Aborted,
                Decision::Fail(m) => break Outcome::Failed(m),
                Decision::Write { target, replace } => (target, replace),
            };
            if tmp.as_ref().map(|t| t.parent() != target.parent()).unwrap_or(true) {
                if let Some(t) = tmp.take() {
                    self.discard_temp(&t);
                }
                match self.extract_to_temp(za, i, &target, info.modified, base) {
                    Ok(t) => tmp = Some(t),
                    Err(CopyErr::Cancelled) => break Outcome::Aborted,
                    Err(CopyErr::Io(e)) => break Outcome::Failed(format!("{}: {}", disp_path(&target), err_text(&e))),
                }
            }
            match self.commit(tmp.as_ref().unwrap(), &target, replace.as_ref()) {
                Commit::Done => {
                    tmp = None;
                    break Outcome::Ok;
                }
                Commit::Conflict => {
                    dst = target;
                    continue;
                }
                Commit::Failed(e) => break Outcome::Failed(format!("{}: {}", disp_path(&target), err_text(&e))),
            }
        };
        if let Some(t) = tmp {
            self.discard_temp(&t);
        }
        self.end_item(base, info.size);
        match outcome {
            Outcome::Ok => self.item_ok(1, info.size),
            Outcome::Skipped => self.item_skip(&dst),
            Outcome::Failed(m) => self.item_fail(m),
            Outcome::Aborted => return Flow::Abort,
        }
        Flow::Continue
    }

    /// 項目 i を `target` と同じフォルダの一時ファイルへ展開する（壊れていれば CRC エラーで失敗）
    fn extract_to_temp<R: Read + io::Seek>(
        &self,
        za: &mut ZipArchive<R>,
        i: usize,
        target: &Path,
        mtime: Option<SystemTime>,
        base: u64,
    ) -> Result<PathBuf, CopyErr> {
        let dir = target.parent().unwrap_or(Path::new("."));
        let (tmp, mut out) = create_temp(dir).map_err(CopyErr::Io)?;
        let r = match za.by_index(i) {
            Ok(mut e) => match self.pump(&mut e, &mut out, base) {
                Ok(_) => match mtime {
                    Some(t) => out.set_modified(t).map_err(CopyErr::Io),
                    None => Ok(()),
                },
                Err(PumpErr::Cancelled) => Err(CopyErr::Cancelled),
                Err(PumpErr::Read(e)) | Err(PumpErr::Write(e)) => Err(CopyErr::Io(e)),
            },
            Err(e) => Err(CopyErr::Io(zip_err(e))),
        };
        drop(out);
        match r {
            Ok(()) => Ok(tmp),
            Err(e) => {
                self.discard_temp(&tmp);
                Err(e)
            }
        }
    }

    /// tar.exe で作業フォルダへ展開し、中身を移動で配置する
    fn unpack_tar(&mut self, archive: &Path, dest: &Path) {
        let exe = tar_exe();
        if !exe.exists() {
            return self.note_error(format!("{} が見つからないため、この形式は解凍できません", disp_path(&exe)));
        }
        let input = match File::open(archive) {
            Ok(f) => f,
            Err(e) => return self.note_error(format!("{}: {}", disp_path(archive), err_text(&e))),
        };
        let size = input.metadata().map(|m| m.len()).unwrap_or(0);
        {
            let mut p = self.p();
            p.phase = "展開中".into();
            p.current = disp_path(archive);
            p.cur_size = size;
        }
        // 解凍先の中に作業フォルダを作る（同じボリュームなので配置は名前変更で済む）
        let mut work = None;
        for _ in 0..16 {
            let w = dest.join(temp_name("dir"));
            match std::fs::create_dir(&w) {
                Ok(()) => {
                    work = Some(w);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return self.note_error(format!("{}: 作業フォルダを作成できません: {}", disp_path(dest), err_text(&e))),
            }
        }
        let Some(work) = work else {
            return self.note_error(format!("{}: 作業フォルダを作成できません", disp_path(dest)));
        };
        // 書庫は標準入力（ファイルのハンドルなのでシーク可）、展開先はカレントディレクトリで渡す。
        // コマンドライン引数にパスを書かないので、ANSI に無い文字を含むパスでも化けない。
        // 作業フォルダも保持する（展開・配置の間に差し替えられないように）。削除の前に手放す
        let work_held = match self.prepare_dir(&work) {
            Ok(h) => h,
            Err(m) => {
                self.note_error(m);
                if let Err(e) = remove_tree_own(&work) {
                    self.note_error(format!("{}: 作業フォルダを削除できません: {}", disp_path(&work), err_text(&e)));
                }
                return;
            }
        };
        let ok = self.run_tar(&exe, input, &work, archive);
        if ok && !self.cancelled() {
            let (mut files, mut bytes) = (0u64, 0u64);
            self.count_tree(&work, &mut files, &mut bytes);
            {
                let mut p = self.p();
                p.total_files = files;
                p.total_bytes = bytes;
                p.phase = "解凍中".into();
            }
            if let Some((names, _)) = self.list_dir(&work) {
                for n in names {
                    if let Flow::Abort = self.move_item(&work.join(&n), &dest.join(&n)) {
                        self.cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
        // 結果の表示から作業フォルダの名前を消す（スキップした項目などは解凍先のパスで示す）
        {
            let w = disp_path(&work);
            let d = disp_path(dest);
            let mut g = self.p();
            let Progress { errors, skipped_items, .. } = &mut *g;
            errors.retain(|m| !(m.starts_with(&w) && m.contains("移動元ディレクトリ")));
            for m in errors.iter_mut().chain(skipped_items.iter_mut()) {
                if m.contains(&w) {
                    *m = m.replace(&w, &d);
                }
            }
        }
        drop(work_held);
        if let Err(e) = remove_tree_own(&work) {
            self.note_error(format!("{}: 作業フォルダを削除できません: {}", disp_path(&work), err_text(&e)));
        }
    }

    /// tar.exe を実行する。成功したら true。中断されたら tar を止める。
    fn run_tar(&self, exe: &Path, input: File, work: &Path, archive: &Path) -> bool {
        let mut child = match Command::new(exe)
            .arg("-xf")
            .arg("-")
            .current_dir(PathBuf::from(disp_path(work)))
            .stdin(Stdio::from(input))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                self.note_error(format!("{}: tar.exe を起動できません: {}", disp_path(archive), err_text(&e)));
                return false;
            }
        };
        let mut stderr = child.stderr.take();
        let reader = std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(s) = stderr.as_mut() {
                let _ = s.read_to_end(&mut v);
            }
            v
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if self.cancelled() {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    self.note_error(format!("{}: {}", disp_path(archive), err_text(&e)));
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let msg = decode_console(&reader.join().unwrap_or_default());
        match status {
            Some(st) if st.success() => true,
            Some(_) => {
                // 途中で失敗した場合、展開済みのファイルも壊れている可能性があるので配置しない
                let lines: Vec<&str> = msg.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                self.note_error(format!("{}: 解凍できませんでした（何も配置していません）", disp_path(archive)));
                for l in lines.iter().take(20) {
                    self.note_error(format!("  {}", l.strip_prefix("tar.exe: ").unwrap_or(l)));
                }
                if lines.len() > 20 {
                    self.note_error(format!("  ほか {} 件", lines.len() - 20));
                }
                false
            }
            None => false,
        }
    }
}

/// 自分で作った作業フォルダを中身ごと削除する（リンクは辿らない。読み取り専用でも削除）
fn remove_tree_own(p: &Path) -> io::Result<()> {
    let md = match probe(p)? {
        Some(m) => m,
        None => return Ok(()),
    };
    match kind_of(&md) {
        Kind::Dir => {
            for e in std::fs::read_dir(p)? {
                remove_tree_own(&e?.path())?;
            }
            let _ = clear_readonly(p);
            std::fs::remove_dir(p)
        }
        Kind::DirLink => std::fs::remove_dir(p),
        Kind::File | Kind::FileLink => remove_own(p),
    }
}
