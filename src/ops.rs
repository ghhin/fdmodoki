//! コピー・移動・削除のバックグラウンド処理
//!
//! UI スレッドとは `Arc<Mutex<Progress>>` で進捗を共有し、
//! 上書き確認などの問い合わせはチャネルで応答を待つ。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use windows_sys::Win32::Storage::FileSystem::{CopyFileExW, MoveFileExW, SetFileAttributesW};

use crate::fsutil::{disp_path, long_path_w, ATTR_READONLY};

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
    pub total_files: u64,
    pub done_files: u64,
    pub total_bytes: u64,
    pub done_bytes: u64,
    pub current: String,
    pub cur_size: u64,
    pub cur_done: u64,
    pub errors: Vec<String>,
    pub skipped: u64,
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
        let mut w = Worker {
            kind,
            progress: progress.clone(),
            cancel: cancel.clone(),
            answers: rx,
            policy: None,
        };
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

struct Worker {
    kind: JobKind,
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    answers: Receiver<Answer>,
    /// 「以降すべて」で決まった方針
    policy: Option<Resolution>,
}

enum Flow {
    Continue,
    Abort,
}

fn err_text(e: &std::io::Error) -> String {
    let s = e.to_string();
    // "... (os error 5)" の部分は残す
    s
}

fn info_of(p: &Path) -> FileInfo {
    let md = std::fs::symlink_metadata(p).ok();
    FileInfo { size: md.as_ref().map(|m| m.len()).unwrap_or(0), modified: md.and_then(|m| m.modified().ok()) }
}

fn is_real_dir(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(m) => m.is_dir(),
        Err(_) => false,
    }
}

fn is_link(p: &Path) -> bool {
    std::fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(false)
}

fn clear_readonly(p: &Path) {
    if let Ok(m) = std::fs::symlink_metadata(p) {
        use std::os::windows::fs::MetadataExt;
        let a = m.file_attributes();
        if a & ATTR_READONLY != 0 {
            let w = long_path_w(p);
            unsafe { SetFileAttributesW(w.as_ptr(), a & !ATTR_READONLY) };
        }
    }
}

/// `child` が `parent` の配下（または同一）か
fn is_within(child: &Path, parent: &Path) -> bool {
    let c = disp_path(child).to_lowercase();
    let p = disp_path(parent).to_lowercase();
    let p = p.trim_end_matches('\\');
    c == p || c.starts_with(&format!("{}\\", p))
}

struct CopyCtx {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
    base_done: u64,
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
        p.done_bytes = ctx.base_done + transferred as u64;
    }
    if ctx.cancel.load(Ordering::Relaxed) {
        1 // PROGRESS_CANCEL
    } else {
        0 // PROGRESS_CONTINUE
    }
}

impl Worker {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn p(&self) -> std::sync::MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn error(&self, msg: String) {
        self.p().errors.push(msg);
    }

    fn run(&mut self, sources: Vec<PathBuf>, dest: Option<PathBuf>) {
        // 集計
        let (mut files, mut bytes) = (0u64, 0u64);
        for s in &sources {
            if self.cancelled() {
                return;
            }
            self.count(s, &mut files, &mut bytes);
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
                    let name = match s.file_name() {
                        Some(n) => n.to_os_string(),
                        None => {
                            self.error(format!("{}: ルートは対象にできません", disp_path(s)));
                            continue;
                        }
                    };
                    let target = dest.join(&name);
                    if is_real_dir(s) && is_within(dest, s) {
                        self.error(format!("{}: 自分自身の中へは{}できません", disp_path(s), self.kind.label()));
                        continue;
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

    fn count(&self, p: &Path, files: &mut u64, bytes: &mut u64) {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {
                if let Ok(rd) = std::fs::read_dir(p) {
                    for e in rd.flatten() {
                        if self.cancelled() {
                            return;
                        }
                        self.count(&e.path(), files, bytes);
                    }
                }
                {
                    let mut pr = self.p();
                    pr.current = disp_path(p);
                }
                if self.kind == JobKind::Delete {
                    *files += 1; // ディレクトリ自体も削除対象
                }
            }
            Ok(m) => {
                *files += 1;
                *bytes += m.len();
            }
            Err(_) => *files += 1,
        }
    }

    // ------------------------------------------------------------------ copy

    fn copy_item(&mut self, src: &Path, dst: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        let md = match std::fs::symlink_metadata(src) {
            Ok(m) => m,
            Err(e) => {
                self.error(format!("{}: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        if md.is_dir() || (md.file_type().is_symlink() && std::fs::metadata(src).map(|m| m.is_dir()).unwrap_or(false)) {
            if md.file_type().is_symlink() {
                // ジャンクション/シンボリックリンクのディレクトリはループ防止のため辿らない
                self.error(format!("{}: リンクのディレクトリはスキップしました", disp_path(src)));
                self.p().skipped += 1;
                return Flow::Continue;
            }
            self.copy_dir(src, dst)
        } else {
            self.copy_file(src, dst, md.len())
        }
    }

    fn copy_dir(&mut self, src: &Path, dst: &Path) -> Flow {
        if dst.exists() && !is_real_dir(dst) {
            self.error(format!("{}: 同名のファイルがあるためディレクトリを作成できません", disp_path(dst)));
            return Flow::Continue;
        }
        if !dst.exists() {
            if let Err(e) = std::fs::create_dir(dst) {
                self.error(format!("{}: {}", disp_path(dst), err_text(&e)));
                return Flow::Continue;
            }
        }
        let rd = match std::fs::read_dir(src) {
            Ok(r) => r,
            Err(e) => {
                self.error(format!("{}: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        let mut children: Vec<_> = rd.flatten().map(|e| e.file_name()).collect();
        children.sort();
        for name in children {
            if let Flow::Abort = self.copy_item(&src.join(&name), &dst.join(&name)) {
                return Flow::Abort;
            }
        }
        Flow::Continue
    }

    /// 上書き確認。戻り値: Some(実際のコピー先) / None(スキップ) / Err(中止)
    fn resolve_conflict(&mut self, src: &Path, dst: &Path) -> Result<Option<PathBuf>, ()> {
        let mut dst = dst.to_path_buf();
        loop {
            if std::fs::symlink_metadata(&dst).is_err() {
                return Ok(Some(dst));
            }
            if is_real_dir(&dst) {
                self.error(format!("{}: 同名のディレクトリがあります", disp_path(&dst)));
                return Ok(None);
            }
            let same = disp_path(src).to_lowercase() == disp_path(&dst).to_lowercase();
            let src_info = info_of(src);
            let dst_info = info_of(&dst);
            let decide = |res: Resolution| -> bool {
                match res {
                    Resolution::Overwrite => true,
                    Resolution::Skip => false,
                    Resolution::IfNewer => match (src_info.modified, dst_info.modified) {
                        (Some(a), Some(b)) => a > b,
                        _ => true,
                    },
                }
            };
            if !same {
                if let Some(pol) = self.policy {
                    return Ok(if decide(pol) { Some(dst) } else { None });
                }
            }
            // UI に問い合わせ
            self.p().question = Some(Question { src: src.to_path_buf(), dst: dst.clone(), src_info: src_info.clone(), dst_info: dst_info.clone() });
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
                Answer::Abort => return Err(()),
                Answer::Rename(n) => {
                    let n = n.trim().to_string();
                    if n.is_empty() || n.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                        self.error(format!("{}: 名前が不正です", n));
                        continue;
                    }
                    dst = dst.with_file_name(n);
                    continue;
                }
                Answer::Resolve { res, all } => {
                    if same {
                        self.error(format!("{}: 同じファイルにはコピーできません", disp_path(src)));
                        return Ok(None);
                    }
                    if all {
                        self.policy = Some(res);
                    }
                    return Ok(if decide(res) { Some(dst) } else { None });
                }
            }
        }
    }

    fn copy_file(&mut self, src: &Path, dst: &Path, size: u64) -> Flow {
        let target = match self.resolve_conflict(src, dst) {
            Err(()) => return Flow::Abort,
            Ok(None) => {
                let mut p = self.p();
                p.skipped += 1;
                p.done_files += 1;
                p.done_bytes += size;
                return Flow::Continue;
            }
            Ok(Some(t)) => t,
        };
        let base_done = {
            let mut p = self.p();
            p.current = disp_path(src);
            p.cur_size = size;
            p.cur_done = 0;
            p.done_bytes
        };
        if target.exists() {
            clear_readonly(&target);
        }
        let ctx = CopyCtx { progress: self.progress.clone(), cancel: self.cancel.clone(), base_done };
        let ws = long_path_w(src);
        let wd = long_path_w(&target);
        let ok = unsafe {
            CopyFileExW(ws.as_ptr(), wd.as_ptr(), Some(copy_progress), &ctx as *const CopyCtx as *const _, std::ptr::null_mut(), 0)
        };
        let mut p = self.p();
        p.done_files += 1;
        p.done_bytes = base_done + size;
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            if self.cancel.load(Ordering::Relaxed) {
                // 中断時は不完全なファイルが残らないよう CopyFileEx が削除する
                return Flow::Abort;
            }
            p.errors.push(format!("{}: {}", disp_path(src), err_text(&e)));
            drop(p);
            return Flow::Continue;
        }
        Flow::Continue
    }

    // ------------------------------------------------------------------ move

    fn move_item(&mut self, src: &Path, dst: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        let src_is_dir = is_real_dir(src) && !is_link(src);
        // 同じボリュームなら名前変更だけで済む
        if std::fs::symlink_metadata(dst).is_err() {
            let ws = long_path_w(src);
            let wd = long_path_w(dst);
            let ok = unsafe { MoveFileExW(ws.as_ptr(), wd.as_ptr(), 0) };
            if ok != 0 {
                let mut files = 0;
                let mut bytes = 0;
                // 移動済み分を進捗に加算
                self.count(dst, &mut files, &mut bytes);
                let mut p = self.p();
                p.done_files += files;
                p.done_bytes += bytes;
                return Flow::Continue;
            }
        }
        if src_is_dir {
            // ボリュームをまたぐ／移動先に同名ディレクトリがある：コピーしてから削除
            let errs_before = self.p().errors.len();
            if is_real_dir(dst) || std::fs::symlink_metadata(dst).is_err() {
                if let Flow::Abort = self.move_dir_contents(src, dst) {
                    return Flow::Abort;
                }
                if self.p().errors.len() == errs_before {
                    let _ = std::fs::remove_dir(src);
                }
            } else {
                self.error(format!("{}: 同名のファイルがあります", disp_path(dst)));
            }
            Flow::Continue
        } else {
            let size = info_of(src).size;
            let target = match self.resolve_conflict(src, dst) {
                Err(()) => return Flow::Abort,
                Ok(None) => {
                    let mut p = self.p();
                    p.skipped += 1;
                    p.done_files += 1;
                    p.done_bytes += size;
                    return Flow::Continue;
                }
                Ok(Some(t)) => t,
            };
            if target.exists() {
                clear_readonly(&target);
            }
            {
                let mut p = self.p();
                p.current = disp_path(src);
                p.cur_size = size;
                p.cur_done = 0;
            }
            let base_done = self.p().done_bytes;
            let ws = long_path_w(src);
            let wd = long_path_w(&target);
            // 同一ボリュームなら即時、異なればコピー＋削除（MoveFileEx が処理）
            let ok = unsafe { MoveFileExW(ws.as_ptr(), wd.as_ptr(), 0x1 /*REPLACE_EXISTING*/) };
            if ok == 0 {
                let ctx = CopyCtx { progress: self.progress.clone(), cancel: self.cancel.clone(), base_done };
                let ok2 = unsafe {
                    CopyFileExW(ws.as_ptr(), wd.as_ptr(), Some(copy_progress), &ctx as *const CopyCtx as *const _, std::ptr::null_mut(), 0)
                };
                if ok2 == 0 {
                    let e = std::io::Error::last_os_error();
                    if self.cancelled() {
                        return Flow::Abort;
                    }
                    self.error(format!("{}: {}", disp_path(src), err_text(&e)));
                    let mut p = self.p();
                    p.done_files += 1;
                    p.done_bytes = base_done + size;
                    return Flow::Continue;
                }
                // コピー成功を確認してから元を削除
                clear_readonly(src);
                if let Err(e) = std::fs::remove_file(src) {
                    self.error(format!("{}: コピーしましたが元ファイルを削除できません: {}", disp_path(src), err_text(&e)));
                }
            }
            let mut p = self.p();
            p.done_files += 1;
            p.done_bytes = base_done + size;
            Flow::Continue
        }
    }

    fn move_dir_contents(&mut self, src: &Path, dst: &Path) -> Flow {
        if !dst.exists() {
            if let Err(e) = std::fs::create_dir(dst) {
                self.error(format!("{}: {}", disp_path(dst), err_text(&e)));
                return Flow::Continue;
            }
        }
        let rd = match std::fs::read_dir(src) {
            Ok(r) => r,
            Err(e) => {
                self.error(format!("{}: {}", disp_path(src), err_text(&e)));
                return Flow::Continue;
            }
        };
        let children: Vec<_> = rd.flatten().map(|e| e.file_name()).collect();
        for name in children {
            if let Flow::Abort = self.move_item(&src.join(&name), &dst.join(&name)) {
                return Flow::Abort;
            }
        }
        Flow::Continue
    }

    // ---------------------------------------------------------------- delete

    fn delete(&mut self, p: &Path) -> Flow {
        if self.cancelled() {
            return Flow::Abort;
        }
        let md = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) => {
                self.error(format!("{}: {}", disp_path(p), err_text(&e)));
                return Flow::Continue;
            }
        };
        self.p().current = disp_path(p);
        let is_link = md.file_type().is_symlink();
        let res = if md.is_dir() && !is_link {
            let rd = match std::fs::read_dir(p) {
                Ok(r) => r,
                Err(e) => {
                    self.error(format!("{}: {}", disp_path(p), err_text(&e)));
                    return Flow::Continue;
                }
            };
            let children: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            for c in children {
                if let Flow::Abort = self.delete(&c) {
                    return Flow::Abort;
                }
            }
            clear_readonly(p);
            std::fs::remove_dir(p)
        } else {
            clear_readonly(p);
            // ディレクトリへのリンク（ジャンクション等）はリンク自体だけを削除する
            if is_link && std::fs::metadata(p).map(|m| m.is_dir()).unwrap_or(md.is_dir()) {
                std::fs::remove_dir(p).or_else(|_| std::fs::remove_file(p))
            } else {
                std::fs::remove_file(p)
            }
        };
        let mut pr = self.p();
        pr.done_files += 1;
        if !md.is_dir() {
            pr.done_bytes += md.len();
        }
        if let Err(e) = res {
            pr.errors.push(format!("{}: {}", disp_path(p), err_text(&e)));
        }
        Flow::Continue
    }
}
