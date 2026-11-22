//! コピー・移動・削除のバックグラウンド処理
//!
//! 方針（既存データの保護を最優先）:
//! - コピー（および別ボリュームへの移動）は、コピー先と同じディレクトリの一時ファイルへ
//!   書き込み、成功してから名前変更で置き換える。中断・失敗しても既存ファイルは元のまま。
//! - 存在確認は `NotFound` のときだけ「無い」と判断し、それ以外のエラーは失敗として報告する。
//! - 新規作成は「既存があれば失敗」で行い、確認後に作られたファイルを上書きしない。
//!   上書き承認後も、置き換え直前に対象が承認時と同じか（ID・サイズ・更新日時）を確かめる。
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use windows_sys::Win32::Storage::FileSystem::{
    CopyFileExW, FileIdInfo, GetFileInformationByHandle, GetFileInformationByHandleEx, MoveFileExW, SetFileAttributesW,
    BY_HANDLE_FILE_INFORMATION, COPY_FILE_COPY_SYMLINK, COPY_FILE_FAIL_IF_EXISTS, FILE_ID_INFO,
};

use crate::fsutil::{disp_path, long_path_w, ATTR_DIRECTORY, ATTR_READONLY};

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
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
}

impl JobKind {
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Copy => "コピー",
            JobKind::Move => "移動",
            JobKind::Delete => "削除",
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
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Overwrite,
    IfNewer,
    Skip,
}

pub enum Answer {
    Resolve { res: Resolution, all: bool },
    Rename(String),
    Abort,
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

impl Job {
    pub fn start(kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>) -> Job {
        let progress = Arc::new(Mutex::new(Progress { phase: "集計中".into(), ..Default::default() }));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = channel();
        let mut w = Worker { kind, progress: progress.clone(), cancel: cancel.clone(), answers: rx, policy: None };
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
    let f = open_meta(p)?;
    let id = id_of(&f)?;
    let md = f.metadata()?;
    Ok(Snapshot { id, size: md.len(), modified: md.modified().ok() })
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
fn check_not_into_self(src: &Path, dest: &Path, target: &Path) -> Result<(), String> {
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

fn temp_path(dir: &Path) -> PathBuf {
    let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("~fdmodoki.{}.{}.tmp", std::process::id(), n))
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
        // 集計（見積もりなので列挙エラーはここでは報告しない。処理時に報告する）
        let (mut files, mut bytes) = (0u64, 0u64);
        for s in &sources {
            if self.cancelled() {
                return;
            }
            self.count_tree(s, &mut files, &mut bytes);
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = format!("{}中", self.kind.label());
        }
        for s in &sources {
            if self.cancelled() {
                break;
            }
            let flow = match self.kind {
                JobKind::Delete => self.delete(s),
                JobKind::Copy | JobKind::Move => {
                    let dest = dest.as_ref().expect("dest");
                    let Some(name) = s.file_name() else {
                        self.item_fail(format!("{}: ルートは対象にできません", disp_path(s)));
                        continue;
                    };
                    let target = dest.join(name);
                    match probe(s) {
                        Ok(Some(m)) if kind_of(&m) == Kind::Dir => {
                            if let Err(msg) = check_not_into_self(s, dest, &target) {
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
                    if self.kind == JobKind::Delete {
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

    /// コピー先ディレクトリを用意する（実ディレクトリでなければ書き込まない）
    fn prepare_dir(&self, dst: &Path) -> Result<(), String> {
        let check = |m: &Metadata| match kind_of(m) {
            Kind::Dir => Ok(()),
            Kind::DirLink => Err(format!("{}: リンク／ジャンクションのため中へは書き込みません", disp_path(dst))),
            _ => Err(format!("{}: 同名のファイルがあるためディレクトリを作成できません", disp_path(dst))),
        };
        match probe(dst) {
            Err(e) => Err(format!("{}: 確認できません: {}", disp_path(dst), err_text(&e))),
            Ok(Some(m)) => check(&m),
            Ok(None) => match std::fs::create_dir(dst) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match probe(dst) {
                    Ok(Some(m)) => check(&m),
                    _ => Err(format!("{}: {}", disp_path(dst), err_text(&e))),
                },
                Err(e) => Err(format!("{}: ディレクトリを作成できません: {}", disp_path(dst), err_text(&e))),
            },
        }
    }

    // ------------------------------------------------------------ 上書き判断

    fn decide(&mut self, src: &Path, dst: &Path, src_snap: Option<&Snapshot>) -> Decision {
        let mut dst = dst.to_path_buf();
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
            let src_info = FileInfo {
                size: src_snap.map(|s| s.size).unwrap_or(0),
                modified: src_snap.and_then(|s| s.modified),
            };
            let apply = |res: Resolution, dst: PathBuf, dsnap: Snapshot| -> Decision {
                let write = match res {
                    Resolution::Overwrite => true,
                    Resolution::Skip => false,
                    Resolution::IfNewer => match (src_info.modified, dsnap.modified) {
                        (Some(a), Some(b)) => a > b,
                        _ => false, // 判断できないときは上書きしない
                    },
                };
                if write { Decision::Write { target: dst, replace: Some(dsnap) } } else { Decision::Skip }
            };
            if !same {
                if let Some(pol) = self.policy {
                    return apply(pol, dst, dsnap);
                }
            }
            // UI に問い合わせ
            self.p().question = Some(Question {
                src: src.to_path_buf(),
                dst: dst.clone(),
                src_info: src_info.clone(),
                dst_info: FileInfo { size: dsnap.size, modified: dsnap.modified },
                same,
            });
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
            match ans {
                Answer::Abort => return Decision::Abort,
                Answer::Rename(n) => {
                    let n = n.trim().to_string();
                    if n.is_empty() || n.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                        self.note_error(format!("{}: 名前が不正です", n));
                        continue;
                    }
                    dst = dst.with_file_name(n);
                }
                Answer::Resolve { res, all } => {
                    if same {
                        if res == Resolution::Skip {
                            return Decision::Skip;
                        }
                        return Decision::Fail(format!("{}: コピー元と同じファイルには上書きできません", disp_path(&dst)));
                    }
                    if all {
                        self.policy = Some(res);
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
        // 承認後に対象が変わっていないか
        match snapshot(target) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return self.commit(from, target, None),
            Err(e) => return Commit::Failed(e),
            Ok(now) if now != *snap => return Commit::Conflict,
            Ok(_) => {}
        }
        let saved = match clear_readonly(target) {
            Ok(s) => s,
            Err(e) => return Commit::Failed(e),
        };
        match move_file_ex(from, target, MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) {
            Ok(()) => Commit::Done,
            Err(e) => {
                if let Some(m) = restore_attrs(target, saved) {
                    self.note_error(m);
                }
                Commit::Failed(e)
            }
        }
    }

    /// コピー先と同じディレクトリの一時ファイルへコピーする
    fn copy_to_temp(&self, src: &Path, target: &Path, is_link: bool, base: u64) -> Result<PathBuf, CopyErr> {
        let dir = target.parent().unwrap_or(Path::new("."));
        let flags = COPY_FILE_FAIL_IF_EXISTS | if is_link { COPY_FILE_COPY_SYMLINK } else { 0 };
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
            let _ = std::fs::remove_file(&tmp);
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
        let outcome = loop {
            if self.cancelled() {
                break Outcome::Aborted;
            }
            let (target, replace) = match self.decide(src, &dst, src_snap.as_ref()) {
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
            // 一時ファイルへコピー（名前変更で別ディレクトリにはならないので再利用できる）
            if tmp.as_ref().map(|t| t.parent() != target.parent()).unwrap_or(true) {
                if let Some(t) = tmp.take() {
                    let _ = std::fs::remove_file(t);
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
                    // 別ボリュームへの移動：コピー確定後に元を削除
                    let saved = match clear_readonly(src) {
                        Ok(s) => s,
                        Err(e) => {
                            break Outcome::Failed(format!(
                                "{}: コピー先は作成しましたが移動元の読み取り専用を解除できません: {}",
                                disp_path(src),
                                err_text(&e)
                            ))
                        }
                    };
                    match std::fs::remove_file(src) {
                        Ok(()) => break Outcome::Ok,
                        Err(e) => {
                            if let Some(m) = restore_attrs(src, saved) {
                                self.note_error(m);
                            }
                            break Outcome::Failed(format!(
                                "{}: コピー先は作成しましたが移動元を削除できません: {}",
                                disp_path(src),
                                err_text(&e)
                            ));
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
        if let Some(t) = tmp {
            if let Err(e) = std::fs::remove_file(&t) {
                if e.kind() != io::ErrorKind::NotFound {
                    self.note_error(format!("{}: 一時ファイルを削除できません: {}", disp_path(&t), err_text(&e)));
                }
            }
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
                if let Err(m) = self.prepare_dir(dst) {
                    self.item_fail(m);
                    return Flow::Continue;
                }
                let Some((names, _)) = self.list_dir(src) else { return Flow::Continue };
                for name in names {
                    if let Flow::Abort = self.copy_item(&src.join(&name), &dst.join(&name)) {
                        return Flow::Abort;
                    }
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

    fn move_dir_merge(&mut self, src: &Path, dst: &Path) -> Flow {
        if let Err(m) = self.prepare_dir(dst) {
            self.item_fail(m);
            return Flow::Continue;
        }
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
