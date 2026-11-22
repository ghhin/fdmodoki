//! アプリケーション本体（状態・キー処理・画面構築）

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;

use crate::config::Config;
use crate::fsutil::{self, disp_path, Entry, SortKey};
use crate::grid::{attr, fit_name, str_width, truncate, truncate_left, Grid};
use crate::lineedit::{EditResult, LineEdit};
use crate::ops::{Answer, Job, JobKind, Question, Resolution};
use crate::viewer::Viewer;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Hist {
    Dest,
    Dir,
    Mask,
    Command,
    Exec,
    Name,
}

enum InputPurpose {
    CopyDest,
    MoveDest,
    Rename(OsString),
    Mkdir,
    ChangeDir,
    Mask,
    Command,
    Exec,
    ConflictRename,
}

enum ConfirmPurpose {
    Delete(Vec<PathBuf>),
    Quit,
    CreateDest { kind: JobKind, sources: Vec<PathBuf>, dest: PathBuf },
    CancelJob,
}

enum MenuPurpose {
    Sort,
    Drive,
}

struct MenuItem {
    key: char,
    label: String,
}

enum Modal {
    Input { title: String, hint: String, edit: LineEdit, purpose: InputPurpose, hist: Hist },
    Confirm { title: String, lines: Vec<String>, purpose: ConfirmPurpose },
    Menu { title: String, items: Vec<MenuItem>, sel: usize, purpose: MenuPurpose },
    Message { title: String, lines: Vec<String>, top: usize, error: bool },
    Conflict { q: Question, all: bool },
}

pub enum Outcome {
    None,
    Quit,
}

pub struct App {
    pub cfg: Config,
    pub hwnd: isize,
    cwd: PathBuf,
    entries: Vec<Entry>,
    cursor: usize,
    top: usize,
    marks: HashSet<OsString>,
    mask: String,
    sort: SortKey,
    reverse: bool,
    show_hidden: bool,
    columns: usize,
    modal: Option<Modal>,
    viewer: Option<Viewer>,
    job: Option<Job>,
    status: Option<(String, bool)>,
    history: HashMap<Hist, Vec<String>>,
    drive_dirs: HashMap<char, PathBuf>,
    disk: Option<(u64, u64)>,
    // レイアウト（マウス用に保持）
    list_y: usize,
    list_h: usize,
    col_w: usize,
}

const LIST_Y: usize = 2;

impl App {
    pub fn new(cfg: Config) -> App {
        let start = std::env::args_os()
            .nth(1)
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| {
                let p = PathBuf::from(&cfg.last_dir);
                if !cfg.last_dir.is_empty() && p.is_dir() { Some(p) } else { None }
            })
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from(r"C:\"));
        let cwd = fsutil::normalize(&std::path::absolute(&start).unwrap_or(start));
        let mut app = App {
            sort: SortKey::from_str(&cfg.sort),
            reverse: cfg.sort_reverse,
            show_hidden: cfg.show_hidden,
            columns: cfg.columns.clamp(1, 6),
            cfg,
            hwnd: 0,
            cwd: cwd.clone(),
            entries: Vec::new(),
            cursor: 0,
            top: 0,
            marks: HashSet::new(),
            mask: String::new(),
            modal: None,
            viewer: None,
            job: None,
            status: None,
            history: HashMap::new(),
            drive_dirs: HashMap::new(),
            disk: None,
            list_y: LIST_Y,
            list_h: 1,
            col_w: 1,
        };
        if let Err(e) = app.chdir(&cwd, None) {
            app.set_error(format!("{}: {}", disp_path(&cwd), e));
        }
        app
    }

    pub fn title(&self) -> String {
        format!("{} - fdmodoki", disp_path(&self.cwd))
    }

    /// IME を有効にすべき状態か（入力欄が開いているとき）
    pub fn wants_ime(&self) -> bool {
        matches!(self.modal, Some(Modal::Input { .. })) || self.viewer.as_ref().map(|v| v.searching.is_some()).unwrap_or(false)
    }

    pub fn job_active(&self) -> bool {
        self.job.is_some()
    }

    pub fn save_config(&mut self) {
        self.cfg.columns = self.columns;
        self.cfg.sort = self.sort.as_str().into();
        self.cfg.sort_reverse = self.reverse;
        self.cfg.show_hidden = self.show_hidden;
        self.cfg.last_dir = disp_path(&self.cwd);
        self.cfg.save();
    }

    // ------------------------------------------------------------ directory

    fn chdir(&mut self, dir: &Path, select: Option<&OsString>) -> std::io::Result<()> {
        let dir = fsutil::normalize(dir);
        let mut list = fsutil::read_dir(&dir, self.show_hidden)?;
        let changed = dir != self.cwd;
        if changed {
            self.marks.clear();
            self.top = 0;
        }
        if !self.mask.is_empty() {
            let m = self.mask.clone();
            list.retain(|e| e.is_dir || fsutil::mask_match(&m, &e.disp));
        }
        if fsutil::parent_of(&dir).is_some() {
            list.push(Entry::parent());
        }
        fsutil::sort_entries(&mut list, self.sort, self.reverse);
        if self.sort == SortKey::None {
            // ".." は常に先頭
            if let Some(i) = list.iter().position(|e| e.is_parent) {
                let p = list.remove(i);
                list.insert(0, p);
            }
        }
        let prev_name = self.entries.get(self.cursor).map(|e| e.name.clone());
        self.entries = list;
        self.cwd = dir.clone();
        // マークは存在するものだけ残す
        let names: HashSet<&OsString> = self.entries.iter().map(|e| &e.name).collect();
        self.marks.retain(|m| names.contains(m));
        let want = select.cloned().or(if changed { None } else { prev_name });
        self.cursor = want
            .and_then(|n| self.entries.iter().position(|e| e.name == n))
            .unwrap_or(if changed { 0 } else { self.cursor.min(self.entries.len().saturating_sub(1)) });
        if let Some(d) = drive_letter(&dir) {
            self.drive_dirs.insert(d, dir.clone());
        }
        self.disk = fsutil::disk_space(&dir);
        Ok(())
    }

    fn reload(&mut self) {
        let cwd = self.cwd.clone();
        if let Err(e) = self.chdir(&cwd, None) {
            // カレントが消えた場合は存在する親へ
            let mut p = cwd.clone();
            while let Some(parent) = fsutil::parent_of(&p) {
                if self.chdir(&parent, None).is_ok() {
                    self.set_error(format!("{}: {}", disp_path(&cwd), e));
                    return;
                }
                p = parent;
            }
            self.set_error(format!("{}: {}", disp_path(&cwd), e));
        }
    }

    fn go(&mut self, dir: PathBuf, select: Option<OsString>) {
        if let Err(e) = self.chdir(&dir, select.as_ref()) {
            self.set_error(format!("{}: {}", disp_path(&dir), e));
        }
    }

    fn go_parent(&mut self) {
        if let Some(p) = fsutil::parent_of(&self.cwd) {
            let name = self.cwd.file_name().map(|n| n.to_os_string());
            self.go(p, name);
        }
    }

    fn set_error(&mut self, s: String) {
        self.status = Some((s, true));
    }

    fn set_info(&mut self, s: String) {
        self.status = Some((s, false));
    }

    fn cur(&self) -> Option<&Entry> {
        self.entries.get(self.cursor)
    }

    /// マークされたもの、なければカーソル位置
    fn targets(&self) -> Vec<PathBuf> {
        let marked: Vec<PathBuf> =
            self.entries.iter().filter(|e| self.marks.contains(&e.name)).map(|e| self.cwd.join(&e.name)).collect();
        if !marked.is_empty() {
            return marked;
        }
        match self.cur() {
            Some(e) if !e.is_parent => vec![self.cwd.join(&e.name)],
            _ => vec![],
        }
    }

    fn hist(&self, h: Hist) -> Vec<String> {
        self.history.get(&h).cloned().unwrap_or_default()
    }

    fn push_hist(&mut self, h: Hist, s: &str) {
        if s.trim().is_empty() {
            return;
        }
        let v = self.history.entry(h).or_default();
        v.retain(|x| x != s);
        v.push(s.to_string());
        if v.len() > 50 {
            v.remove(0);
        }
    }

    fn open_input(&mut self, title: &str, hint: &str, init: &str, purpose: InputPurpose, hist: Hist) {
        let edit = LineEdit::new(init, self.hist(hist));
        self.modal = Some(Modal::Input { title: title.into(), hint: hint.into(), edit, purpose, hist });
    }

    // ------------------------------------------------------------ periodic

    /// タイマーから呼ばれる。再描画が必要なら true
    pub fn tick(&mut self) -> bool {
        let Some(job) = &self.job else { return false };
        let (finished, question) = {
            let p = job.progress.lock().unwrap_or_else(|e| e.into_inner());
            (p.finished, p.question.clone())
        };
        if finished {
            let job = self.job.take().unwrap();
            let p = job.progress.lock().unwrap_or_else(|e| e.into_inner());
            let label = job.kind.label();
            let errors = p.errors.clone();
            let skipped_items = p.skipped_items.clone();
            let cancelled = p.cancelled;
            let failed = p.failed;
            let msg = format!(
                "{}{}: 成功 {} 個 ({} バイト){}{}",
                label,
                if cancelled { "を中断しました" } else { "完了" },
                p.ok_files,
                fsutil::commas(p.ok_bytes),
                if p.failed > 0 { format!(" / 失敗 {} 個", p.failed) } else { String::new() },
                if p.skipped > 0 { format!(" / スキップ {} 個", p.skipped) } else { String::new() },
            );
            drop(p);
            // 対話中のモーダル（上書き確認・中断確認）は閉じる
            if matches!(
                self.modal,
                Some(Modal::Conflict { .. })
                    | Some(Modal::Input { purpose: InputPurpose::ConflictRename, .. })
                    | Some(Modal::Confirm { purpose: ConfirmPurpose::CancelJob, .. })
            ) {
                self.modal = None;
            }
            let clean = errors.is_empty() && failed == 0 && !cancelled;
            if clean {
                self.marks.clear();
            }
            self.reload();
            if errors.is_empty() && !cancelled {
                if failed == 0 {
                    self.set_info(msg);
                } else {
                    self.set_error(msg);
                }
            } else {
                let mut lines = vec![msg];
                if !errors.is_empty() {
                    lines.push(String::new());
                    lines.push(format!("エラー {} 件:", errors.len()));
                    lines.extend(errors.into_iter().take(500));
                }
                if !skipped_items.is_empty() {
                    lines.push(String::new());
                    lines.push(format!("スキップ {} 件:", skipped_items.len()));
                    lines.extend(skipped_items.into_iter().take(500));
                }
                self.modal = Some(Modal::Message { title: format!("{}の結果", label), lines, top: 0, error: true });
            }
            return true;
        }
        if let Some(q) = question {
            if self.modal.is_none() {
                self.modal = Some(Modal::Conflict { q, all: false });
            }
        }
        true
    }

    // ------------------------------------------------------------ input

    pub fn on_char(&mut self, c: char) -> Outcome {
        if let Some(v) = self.viewer.as_mut() {
            if !v.key_char(c) {
                self.viewer = None;
            }
            return Outcome::None;
        }
        if self.modal.is_some() {
            return self.modal_char(c);
        }
        if self.job.is_some() {
            if c == '\x1b' {
                self.modal = Some(Modal::Confirm {
                    title: "確認".into(),
                    lines: vec!["処理を中断しますか？".into(), String::new(), "[Y] はい   [N] いいえ".into()],
                    purpose: ConfirmPurpose::CancelJob,
                });
            }
            return Outcome::None;
        }
        self.status = None;
        self.normal_char(c)
    }

    pub fn on_vk(&mut self, vk: u16, ctrl: bool, shift: bool) -> Outcome {
        if let Some(v) = self.viewer.as_mut() {
            v.key_vk(vk);
            return Outcome::None;
        }
        if let Some(m) = self.modal.as_mut() {
            match m {
                Modal::Input { edit, .. } => edit.key_vk(vk),
                Modal::Menu { items, sel, .. } => match vk {
                    VK_UP => *sel = (*sel + items.len() - 1) % items.len(),
                    VK_DOWN => *sel = (*sel + 1) % items.len(),
                    _ => {}
                },
                Modal::Message { top, lines, .. } => match vk {
                    VK_UP => *top = top.saturating_sub(1),
                    VK_DOWN => *top = (*top + 1).min(lines.len().saturating_sub(1)),
                    VK_PRIOR => *top = top.saturating_sub(10),
                    VK_NEXT => *top = (*top + 10).min(lines.len().saturating_sub(1)),
                    _ => {}
                },
                _ => {}
            }
            return Outcome::None;
        }
        if self.job.is_some() {
            return Outcome::None;
        }
        self.status = None;
        let n = self.entries.len();
        if n == 0 {
            if vk == VK_F5 {
                self.reload();
            }
            return Outcome::None;
        }
        let page = self.list_h * self.columns;
        let c = self.cursor;
        match vk {
            VK_UP => self.cursor = c.saturating_sub(1),
            VK_DOWN => self.cursor = (c + 1).min(n - 1),
            VK_LEFT => {
                if self.columns > 1 {
                    self.cursor = c.saturating_sub(self.list_h);
                } else {
                    self.go_parent();
                }
            }
            VK_RIGHT => {
                if self.columns > 1 {
                    self.cursor = (c + self.list_h).min(n - 1);
                } else if self.cur().map(|e| e.is_dir).unwrap_or(false) {
                    return self.normal_char('\r');
                }
            }
            VK_PRIOR => self.cursor = c.saturating_sub(page),
            VK_NEXT => self.cursor = (c + page).min(n - 1),
            VK_HOME => self.cursor = 0,
            VK_END => self.cursor = n - 1,
            VK_INSERT => return self.normal_char(' '),
            VK_DELETE => return self.normal_char('d'),
            VK_F1 => return self.normal_char('?'),
            VK_F5 => {
                self.reload();
                self.set_info("再読み込みしました".into());
            }
            VK_BACK if ctrl => self.go_parent(),
            _ => {}
        }
        let _ = shift;
        Outcome::None
    }

    fn normal_char(&mut self, c: char) -> Outcome {
        match c {
            ' ' => {
                if let Some(e) = self.cur() {
                    if !e.is_parent {
                        let name = e.name.clone();
                        if !self.marks.remove(&name) {
                            self.marks.insert(name);
                        }
                    }
                }
                self.cursor = (self.cursor + 1).min(self.entries.len().saturating_sub(1));
            }
            '*' => {
                // ファイルのマークを反転
                let names: Vec<OsString> =
                    self.entries.iter().filter(|e| !e.is_dir).map(|e| e.name.clone()).collect();
                for n in names {
                    if !self.marks.remove(&n) {
                        self.marks.insert(n);
                    }
                }
            }
            '+' => {
                let names: Vec<OsString> = self.entries.iter().filter(|e| !e.is_parent).map(|e| e.name.clone()).collect();
                self.marks.extend(names);
            }
            '-' => self.marks.clear(),
            '\r' => {
                let Some(e) = self.cur().cloned() else { return Outcome::None };
                if e.is_parent {
                    self.go_parent();
                } else if e.is_dir {
                    self.go(self.cwd.join(&e.name), None);
                } else {
                    let p = self.cwd.join(&e.name);
                    self.shell_open(&p, None);
                }
            }
            '\x08' => self.go_parent(),
            '\\' => {
                let root: PathBuf = fsutil::normalize(&self.cwd).ancestors().last().map(|p| p.to_path_buf()).unwrap_or_default();
                let sel = self.cwd.iter().nth(2).map(|s| s.to_os_string());
                self.go(root, sel);
            }
            '\x12' => {
                // Ctrl+R
                self.reload();
                self.set_info("再読み込みしました".into());
            }
            '1'..='6' => {
                self.columns = (c as u8 - b'0') as usize;
            }
            '.' => {
                self.show_hidden = !self.show_hidden;
                self.reload();
                self.set_info(if self.show_hidden { "隠しファイルを表示します" } else { "隠しファイルを隠します" }.into());
            }
            'c' | 'C' => self.start_dest_input(JobKind::Copy),
            'm' | 'M' => self.start_dest_input(JobKind::Move),
            'd' | 'D' => {
                let t = self.targets();
                if t.is_empty() {
                    return Outcome::None;
                }
                let mut lines = vec![format!("次の {} 項目を削除します（ごみ箱には入りません）", t.len()), String::new()];
                for p in t.iter().take(8) {
                    let dir = if p.is_dir() { "\\" } else { "" };
                    lines.push(format!("  {}{}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), dir));
                }
                if t.len() > 8 {
                    lines.push(format!("  … ほか {} 項目", t.len() - 8));
                }
                lines.push(String::new());
                lines.push("よろしいですか？  [Y] はい   [N] いいえ".into());
                self.modal = Some(Modal::Confirm { title: "削除".into(), lines, purpose: ConfirmPurpose::Delete(t) });
            }
            'r' | 'R' => {
                let Some(e) = self.cur().cloned() else { return Outcome::None };
                if e.is_parent {
                    return Outcome::None;
                }
                let pos = if e.is_dir { e.disp.chars().count() } else { e.disp.rfind('.').filter(|i| *i > 0).map(|i| e.disp[..i].chars().count()).unwrap_or(e.disp.chars().count()) };
                let edit = LineEdit::new(&e.disp, self.hist(Hist::Name)).with_pos(pos);
                self.modal = Some(Modal::Input {
                    title: "名前の変更".into(),
                    hint: format!("{} →", e.disp),
                    edit,
                    purpose: InputPurpose::Rename(e.name.clone()),
                    hist: Hist::Name,
                });
            }
            'k' | 'K' => self.open_input("ディレクトリ作成", "作成するディレクトリ名:", "", InputPurpose::Mkdir, Hist::Name),
            'l' | 'L' => {
                let drives: String = fsutil::drives().iter().map(|d| format!("{}: ", d)).collect();
                let init = disp_path(&self.cwd);
                let edit = LineEdit::new(&init, self.hist(Hist::Dir)).selected();
                self.modal = Some(Modal::Input {
                    title: "ディレクトリ移動".into(),
                    hint: format!("移動先 (ドライブ: {})", drives.trim()),
                    edit,
                    purpose: InputPurpose::ChangeDir,
                    hist: Hist::Dir,
                });
            }
            'j' | 'J' => {
                let items: Vec<MenuItem> = fsutil::drives()
                    .into_iter()
                    .map(|d| {
                        let last = self.drive_dirs.get(&d).map(|p| disp_path(p)).unwrap_or_else(|| format!("{}:\\", d));
                        MenuItem { key: d, label: last }
                    })
                    .collect();
                let cur = drive_letter(&self.cwd);
                let sel = items.iter().position(|i| Some(i.key) == cur).unwrap_or(0);
                if !items.is_empty() {
                    self.modal = Some(Modal::Menu { title: "ドライブ".into(), items, sel, purpose: MenuPurpose::Drive });
                }
            }
            's' | 'S' => {
                let keys = [SortKey::Name, SortKey::Ext, SortKey::Size, SortKey::Date, SortKey::None];
                let mut items: Vec<MenuItem> = keys
                    .iter()
                    .zip(['N', 'E', 'S', 'D', 'U'])
                    .map(|(k, ch)| MenuItem { key: ch, label: format!("{}順", k.label()) })
                    .collect();
                items.push(MenuItem { key: 'R', label: format!("逆順 [{}]", if self.reverse { "ON" } else { "OFF" }) });
                let sel = keys.iter().position(|k| *k == self.sort).unwrap_or(0);
                self.modal = Some(Modal::Menu { title: "ソート".into(), items, sel, purpose: MenuPurpose::Sort });
            }
            'f' | 'F' => {
                let m = self.mask.clone();
                let edit = LineEdit::new(&m, self.hist(Hist::Mask)).selected();
                self.modal = Some(Modal::Input {
                    title: "表示マスク".into(),
                    hint: "例: *.txt;*.md  （空で全表示）".into(),
                    edit,
                    purpose: InputPurpose::Mask,
                    hist: Hist::Mask,
                });
            }
            'v' | 'V' => {
                let Some(e) = self.cur().cloned() else { return Outcome::None };
                if e.is_dir {
                    return Outcome::None;
                }
                match Viewer::open(&self.cwd.join(&e.name)) {
                    Ok(v) => self.viewer = Some(v),
                    Err(err) => self.set_error(format!("{}: {}", e.disp, err)),
                }
            }
            'e' | 'E' => {
                let Some(e) = self.cur().cloned() else { return Outcome::None };
                if e.is_dir {
                    return Outcome::None;
                }
                let p = self.cwd.join(&e.name);
                let editor = self.cfg.editor.clone();
                let param = format!("\"{}\"", disp_path(&p));
                if let Err(err) = crate::shell_execute(self.hwnd, None, &editor, Some(&param), &self.cwd) {
                    self.set_error(format!("エディタ {} を起動できません: {}", editor, err));
                }
            }
            'x' | 'X' => {
                let init = match self.cur() {
                    Some(e) if !e.is_parent => {
                        if e.disp.contains(' ') { format!("\"{}\" ", e.disp) } else { format!("{} ", e.disp) }
                    }
                    _ => String::new(),
                };
                self.open_input("実行", "実行するファイルと引数:", &init, InputPurpose::Exec, Hist::Exec);
            }
            'h' | 'H' => self.open_input("コマンド実行", "コマンドライン（空でコマンドプロンプトを開く）:", "", InputPurpose::Command, Hist::Command),
            'o' | 'O' => {
                let d = disp_path(&self.cwd);
                if let Err(err) = crate::shell_execute(self.hwnd, None, "explorer.exe", Some(&format!("\"{}\"", d)), &self.cwd) {
                    self.set_error(err);
                }
            }
            'i' | 'I' => self.show_info(),
            '?' => self.show_help(),
            'q' | 'Q' => {
                if self.cfg.confirm_quit {
                    self.modal = Some(Modal::Confirm {
                        title: "終了".into(),
                        lines: vec!["fdmodoki を終了しますか？".into(), String::new(), "[Y] はい   [N] いいえ".into()],
                        purpose: ConfirmPurpose::Quit,
                    });
                } else {
                    return Outcome::Quit;
                }
            }
            _ => {}
        }
        Outcome::None
    }

    fn start_dest_input(&mut self, kind: JobKind) {
        let t = self.targets();
        if t.is_empty() {
            return;
        }
        let what = if t.len() == 1 {
            t[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
        } else {
            format!("{} 項目", t.len())
        };
        let init = self.hist(Hist::Dest).last().cloned().unwrap_or_else(|| disp_path(&self.cwd));
        let edit = LineEdit::new(&init, self.hist(Hist::Dest)).selected();
        let purpose = if kind == JobKind::Copy { InputPurpose::CopyDest } else { InputPurpose::MoveDest };
        self.modal = Some(Modal::Input {
            title: kind.label().into(),
            hint: format!("{} の{}先:", what, kind.label()),
            edit,
            purpose,
            hist: Hist::Dest,
        });
    }

    fn shell_open(&mut self, p: &Path, params: Option<&str>) {
        if let Err(e) = crate::shell_execute(self.hwnd, Some("open"), &disp_path(p), params, &self.cwd) {
            self.set_error(format!("{}: {}", disp_path(p), e));
        }
    }

    fn show_info(&mut self) {
        let mut lines = vec![format!("場所: {}", disp_path(&self.cwd))];
        if let Some((avail, total)) = self.disk {
            lines.push(format!("ディスク容量: {} バイト ({})", fsutil::commas(total), fsutil::human(total)));
            lines.push(format!("空き容量    : {} バイト ({})", fsutil::commas(avail), fsutil::human(avail)));
        }
        let files: Vec<&Entry> = self.entries.iter().filter(|e| !e.is_dir).collect();
        let dirs = self.entries.iter().filter(|e| e.is_dir && !e.is_parent).count();
        lines.push(format!("ディレクトリ: {}  ファイル: {}  合計 {} バイト", dirs, files.len(), fsutil::commas(files.iter().map(|e| e.size).sum())));
        if let Some(e) = self.cur() {
            if !e.is_parent {
                lines.push(String::new());
                lines.push(format!("名前    : {}", e.disp));
                if !e.is_dir {
                    lines.push(format!("サイズ  : {} バイト", fsutil::commas(e.size)));
                }
                lines.push(format!("更新日時: {}", fsutil::fmt_time_long(e.modified)));
                lines.push(format!("属性    : {}{}", fsutil::fmt_attrs(e.attrs), if e.is_link { " (リンク)" } else { "" }));
            }
        }
        self.modal = Some(Modal::Message { title: "情報".into(), lines, top: 0, error: false });
    }

    fn show_help(&mut self) {
        let lines: Vec<String> = HELP.lines().map(|s| s.to_string()).collect();
        self.modal = Some(Modal::Message { title: "キー操作一覧".into(), lines, top: 0, error: false });
    }

    // ------------------------------------------------------------ modal

    fn modal_char(&mut self, c: char) -> Outcome {
        let modal = self.modal.take().unwrap();
        match modal {
            Modal::Input { title, hint, mut edit, purpose, hist } => match edit.key_char(c) {
                EditResult::None => self.modal = Some(Modal::Input { title, hint, edit, purpose, hist }),
                EditResult::Cancel => {}
                EditResult::Enter => {
                    let text = edit.text();
                    if !matches!(purpose, InputPurpose::ConflictRename) {
                        self.push_hist(hist, &text);
                    }
                    self.input_done(purpose, text);
                }
            },
            Modal::Confirm { title, lines, purpose } => match c {
                'y' | 'Y' => return self.confirm_done(purpose),
                'n' | 'N' | '\x1b' => {}
                '\r' if matches!(purpose, ConfirmPurpose::Quit) => return Outcome::Quit,
                _ => self.modal = Some(Modal::Confirm { title, lines, purpose }),
            },
            Modal::Menu { title, items, sel, purpose } => {
                let chosen = match c {
                    '\r' => Some(sel),
                    '\x1b' => None,
                    _ => {
                        let up = c.to_ascii_uppercase();
                        match items.iter().position(|i| i.key == up) {
                            Some(i) => Some(i),
                            None => {
                                self.modal = Some(Modal::Menu { title, items, sel, purpose });
                                return Outcome::None;
                            }
                        }
                    }
                };
                if let Some(i) = chosen {
                    self.menu_done(purpose, &items[i]);
                }
            }
            Modal::Message { title, lines, top, error } => {
                if !matches!(c, '\r' | '\x1b' | ' ' | 'q' | 'Q') {
                    self.modal = Some(Modal::Message { title, lines, top, error });
                }
            }
            Modal::Conflict { q, all } => {
                let send = |app: &mut App, a: Answer| {
                    if let Some(j) = &app.job {
                        let _ = j.answer_tx.send(a);
                    }
                };
                match c.to_ascii_lowercase() {
                    'o' => send(self, Answer::Resolve { res: Resolution::Overwrite, all }),
                    'u' => send(self, Answer::Resolve { res: Resolution::IfNewer, all }),
                    's' => send(self, Answer::Resolve { res: Resolution::Skip, all }),
                    'a' => self.modal = Some(Modal::Conflict { q, all: !all }),
                    'r' => {
                        let name = q.dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                        let pos = name.rfind('.').filter(|i| *i > 0).map(|i| name[..i].chars().count()).unwrap_or(name.chars().count());
                        let edit = LineEdit::new(&name, vec![]).with_pos(pos);
                        self.modal = Some(Modal::Input {
                            title: "名前を変えてコピー".into(),
                            hint: "新しい名前:".into(),
                            edit,
                            purpose: InputPurpose::ConflictRename,
                            hist: Hist::Name,
                        });
                    }
                    '\x1b' => {
                        send(self, Answer::Abort);
                    }
                    _ => self.modal = Some(Modal::Conflict { q, all }),
                }
            }
        }
        Outcome::None
    }

    fn input_done(&mut self, purpose: InputPurpose, text: String) {
        match purpose {
            InputPurpose::CopyDest | InputPurpose::MoveDest => {
                let kind = if matches!(purpose, InputPurpose::CopyDest) { JobKind::Copy } else { JobKind::Move };
                if text.trim().is_empty() {
                    return;
                }
                let dest = fsutil::resolve(&self.cwd, &text);
                let sources = self.targets();
                match std::fs::metadata(&dest) {
                    Ok(m) if m.is_dir() => self.start_job(kind, sources, Some(dest)),
                    Ok(_) => self.set_error(format!("{} はディレクトリではありません", disp_path(&dest))),
                    // 「存在しない」と確定できたときだけ作成を提案する
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        self.set_error(format!("{}: 確認できません: {}", disp_path(&dest), e))
                    }
                    Err(_) => {
                        self.modal = Some(Modal::Confirm {
                            title: "確認".into(),
                            lines: vec![
                                format!("{} はありません。", disp_path(&dest)),
                                "作成して続行しますか？".into(),
                                String::new(),
                                "[Y] はい   [N] いいえ".into(),
                            ],
                            purpose: ConfirmPurpose::CreateDest { kind, sources, dest },
                        });
                    }
                }
            }
            InputPurpose::Rename(old) => {
                let new = text.trim().to_string();
                if new.is_empty() || OsString::from(&new) == old {
                    return;
                }
                if new.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                    self.set_error(format!("名前に使えない文字が含まれています: {}", new));
                    return;
                }
                let from = self.cwd.join(&old);
                let to = self.cwd.join(&new);
                let case_only = old.to_string_lossy().to_lowercase() == new.to_lowercase();
                if !case_only && std::fs::symlink_metadata(&to).is_ok() {
                    self.set_error(format!("{} は既に存在します", new));
                    return;
                }
                match rename_no_replace(&from, &to) {
                    Ok(()) => {
                        let sel = OsString::from(&new);
                        self.marks.remove(&old);
                        let cwd = self.cwd.clone();
                        self.go(cwd, Some(sel));
                    }
                    Err(e) => self.set_error(format!("名前を変更できません: {}", e)),
                }
            }
            InputPurpose::Mkdir => {
                let name = text.trim();
                if name.is_empty() {
                    return;
                }
                let p = fsutil::resolve(&self.cwd, name);
                match std::fs::create_dir_all(&p) {
                    Ok(()) => {
                        // 作成したものがカレント直下ならカーソルを合わせる
                        let sel = if fsutil::parent_of(&p).as_deref() == Some(self.cwd.as_path()) {
                            p.file_name().map(|n| n.to_os_string())
                        } else {
                            None
                        };
                        let cwd = self.cwd.clone();
                        self.go(cwd, sel);
                    }
                    Err(e) => self.set_error(format!("{}: {}", name, e)),
                }
            }
            InputPurpose::ChangeDir => {
                if text.trim().is_empty() {
                    return;
                }
                let t = text.trim();
                // "D:" だけならそのドライブで最後にいた場所へ
                let p = if t.len() == 2 && t.ends_with(':') {
                    let d = t.chars().next().unwrap().to_ascii_uppercase();
                    self.drive_dirs.get(&d).cloned().unwrap_or_else(|| fsutil::resolve(&self.cwd, t))
                } else {
                    fsutil::resolve(&self.cwd, t)
                };
                match std::fs::metadata(&p) {
                    Ok(m) if m.is_file() => {
                        // ファイル指定ならその親へ移動してカーソルを合わせる
                        let name = p.file_name().map(|n| n.to_os_string());
                        if let Some(parent) = fsutil::parent_of(&p) {
                            self.go(parent, name);
                        }
                    }
                    _ => self.go(p, None),
                }
            }
            InputPurpose::Mask => {
                self.mask = text.trim().to_string();
                self.reload();
            }
            InputPurpose::Command => {
                let dir = disp_path(&self.cwd);
                let args = if text.trim().is_empty() {
                    format!("/k pushd \"{}\"", dir)
                } else {
                    format!("/k pushd \"{}\" && {}", dir, text)
                };
                if let Err(e) = crate::shell_execute(self.hwnd, None, "cmd.exe", Some(&args), &self.cwd) {
                    self.set_error(e);
                }
            }
            InputPurpose::Exec => {
                let t = text.trim();
                if t.is_empty() {
                    return;
                }
                let (file, args) = split_command(t);
                let fp = fsutil::resolve(&self.cwd, &file);
                let target = if fp.exists() { disp_path(&fp) } else { file.clone() };
                let args = if args.is_empty() { None } else { Some(args.as_str()) };
                if let Err(e) = crate::shell_execute(self.hwnd, Some("open"), &target, args, &self.cwd) {
                    self.set_error(format!("{}: {}", target, e));
                }
            }
            InputPurpose::ConflictRename => {
                if let Some(j) = &self.job {
                    let _ = j.answer_tx.send(Answer::Rename(text));
                }
            }
        }
    }

    fn confirm_done(&mut self, purpose: ConfirmPurpose) -> Outcome {
        match purpose {
            ConfirmPurpose::Quit => return Outcome::Quit,
            ConfirmPurpose::Delete(t) => self.start_job(JobKind::Delete, t, None),
            ConfirmPurpose::CreateDest { kind, sources, dest } => match std::fs::create_dir_all(&dest) {
                Ok(()) => self.start_job(kind, sources, Some(dest)),
                Err(e) => self.set_error(format!("{}: {}", disp_path(&dest), e)),
            },
            ConfirmPurpose::CancelJob => {
                if let Some(j) = &self.job {
                    j.cancel.store(true, Ordering::Relaxed);
                }
            }
        }
        Outcome::None
    }

    fn menu_done(&mut self, purpose: MenuPurpose, item: &MenuItem) {
        match purpose {
            MenuPurpose::Sort => {
                match item.key {
                    'N' => self.sort = SortKey::Name,
                    'E' => self.sort = SortKey::Ext,
                    'S' => self.sort = SortKey::Size,
                    'D' => self.sort = SortKey::Date,
                    'U' => self.sort = SortKey::None,
                    'R' => self.reverse = !self.reverse,
                    _ => {}
                }
                self.reload();
            }
            MenuPurpose::Drive => {
                let p = self.drive_dirs.get(&item.key).cloned().unwrap_or_else(|| PathBuf::from(format!("{}:\\", item.key)));
                if self.chdir(&p, None).is_err() {
                    let root = PathBuf::from(format!("{}:\\", item.key));
                    self.go(root, None);
                }
            }
        }
    }

    fn start_job(&mut self, kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>) {
        if sources.is_empty() {
            return;
        }
        if let Some(d) = &dest {
            self.push_hist(Hist::Dest, &disp_path(d));
        }
        self.job = Some(Job::start(kind, sources, dest));
        crate::start_timer(self.hwnd);
    }

    // ------------------------------------------------------------ mouse

    pub fn on_click(&mut self, col: usize, row: usize, double: bool, right: bool) {
        if self.viewer.is_some() || self.modal.is_some() || self.job.is_some() {
            return;
        }
        if row < self.list_y || row >= self.list_y + self.list_h || self.col_w == 0 {
            return;
        }
        let ci = col / self.col_w;
        if ci >= self.columns {
            return;
        }
        let idx = self.top + ci * self.list_h + (row - self.list_y);
        if idx >= self.entries.len() {
            return;
        }
        self.status = None;
        self.cursor = idx;
        if right {
            self.normal_char(' ');
            self.cursor = idx;
        } else if double {
            self.normal_char('\r');
        }
    }

    pub fn on_wheel(&mut self, lines: isize) {
        if let Some(v) = self.viewer.as_mut() {
            v.scroll(lines);
            return;
        }
        if self.modal.is_some() || self.job.is_some() || self.entries.is_empty() {
            return;
        }
        let c = self.cursor as isize + lines;
        self.cursor = c.clamp(0, self.entries.len() as isize - 1) as usize;
    }

    // ------------------------------------------------------------ drawing

    pub fn draw(&mut self, g: &mut Grid) {
        if let Some(v) = self.viewer.as_mut() {
            v.draw(g);
            return;
        }
        g.clear(attr::NORMAL);
        let cols = g.cols;
        let rows = g.rows;
        if rows < 6 || cols < 20 {
            g.put(0, 0, "ウィンドウが小さすぎます", attr::ERROR, cols);
            return;
        }
        self.draw_header(g);
        self.draw_list(g);
        self.draw_footer(g);
        if self.job.is_some() {
            self.draw_progress(g);
        }
        self.draw_modal(g);
    }

    fn draw_header(&self, g: &mut Grid) {
        let cols = g.cols;
        g.fill(0, 0, cols, ' ', attr::HEADER);
        let mut right = String::new();
        if !self.mask.is_empty() {
            right.push_str(&format!("[{}] ", self.mask));
        }
        right.push_str(&format!("{}{} ", self.sort.label(), if self.reverse { "↓" } else { "↑" }));
        let rw = str_width(&right).min(cols / 2);
        let path = format!(" {}", disp_path(&self.cwd));
        let pw = cols.saturating_sub(rw + 1);
        g.put(0, 0, &truncate_left(&path, pw), attr::HEADER, pw);
        g.put(cols - rw, 0, &right, attr::HEADER, rw);

        // 2 行目: 集計とディスク
        g.fill(0, 1, cols, ' ', attr::INFO);
        let dirs = self.entries.iter().filter(|e| e.is_dir && !e.is_parent).count();
        let files: Vec<&Entry> = self.entries.iter().filter(|e| !e.is_dir).collect();
        let total: u64 = files.iter().map(|e| e.size).sum();
        let mut s = format!(" DIR {}  FILE {}  {} バイト", dirs, files.len(), fsutil::commas(total));
        if !self.marks.is_empty() {
            let ms: u64 = self.entries.iter().filter(|e| self.marks.contains(&e.name)).map(|e| e.size).sum();
            s.push_str(&format!("   マーク {} 個 {} バイト", self.marks.len(), fsutil::commas(ms)));
        }
        let disk = match self.disk {
            Some((a, t)) => format!("空き {} / {} ", fsutil::human(a), fsutil::human(t)),
            None => String::new(),
        };
        let dw = str_width(&disk);
        g.put(0, 1, &s, attr::INFO, cols.saturating_sub(dw + 1));
        if dw < cols {
            g.put(cols - dw, 1, &disk, attr::INFO, dw);
        }
    }

    fn draw_list(&mut self, g: &mut Grid) {
        let cols = g.cols;
        let list_h = g.rows - 4;
        self.list_y = LIST_Y;
        self.list_h = list_h.max(1);
        let ncol = self.columns.min((cols / 12).max(1));
        self.columns = ncol;
        self.col_w = cols / ncol;
        let page = self.list_h * ncol;
        let n = self.entries.len();
        if self.cursor >= n {
            self.cursor = n.saturating_sub(1);
        }
        // スクロール（列単位）
        if self.cursor < self.top {
            self.top = (self.cursor / self.list_h) * self.list_h;
        }
        if self.cursor >= self.top + page {
            self.top = (self.cursor / self.list_h + 1) * self.list_h - page;
        }
        if n <= page {
            self.top = 0;
        }
        if n == 0 {
            g.put(2, LIST_Y, "（ファイルがありません）", attr::HIDDEN, cols - 2);
        }
        for ci in 0..ncol {
            let x = ci * self.col_w;
            let w = if ci == ncol - 1 { cols - x } else { self.col_w };
            for r in 0..self.list_h {
                let idx = self.top + ci * self.list_h + r;
                if idx >= n {
                    break;
                }
                self.draw_entry(g, idx, x, LIST_Y + r, w);
            }
            if ci > 0 {
                for r in 0..self.list_h {
                    g.fill(x - 1, LIST_Y + r, 1, '│', attr::FRAME);
                }
            }
        }
    }

    fn draw_entry(&self, g: &mut Grid, idx: usize, x: usize, y: usize, w: usize) {
        let e = &self.entries[idx];
        let marked = self.marks.contains(&e.name);
        let is_cur = idx == self.cursor;
        let base = if marked {
            attr::MARKED
        } else if e.attrs & (fsutil::ATTR_HIDDEN | fsutil::ATTR_SYSTEM) != 0 {
            attr::HIDDEN
        } else if e.is_link {
            attr::LINK
        } else if e.is_dir {
            attr::DIR
        } else if e.is_exec() {
            attr::EXEC
        } else {
            attr::NORMAL
        };
        let a = if is_cur { if marked { attr::CURSOR_MARKED } else { attr::CURSOR } } else { base };
        let inner = w.saturating_sub(if x + w < g.cols { 1 } else { 0 });
        g.fill(x, y, inner, ' ', a);
        let mark = if marked { "*" } else { " " };
        g.put(x, y, mark, a, 1);
        let avail = inner.saturating_sub(1);
        // フィールド構成は列幅で決める
        let size_str = |sw: usize| -> String {
            if e.is_parent {
                "<UP>".into()
            } else if e.is_link && e.is_dir {
                "<LINK>".into()
            } else if e.is_dir {
                "<DIR>".into()
            } else {
                fsutil::size_fit(e.size, sw)
            }
        };
        let (name_w, tail): (usize, String) = if avail >= 60 {
            let s = format!(" {:>14} {} {}", size_str(14), fsutil::fmt_time_mid(e.modified), fsutil::fmt_attrs(e.attrs));
            (avail - str_width(&s), s)
        } else if avail >= 42 {
            let s = format!(" {:>11} {}", size_str(11), fsutil::fmt_time_short(e.modified));
            (avail - str_width(&s), s)
        } else if avail >= 22 {
            let s = format!(" {:>6}", size_str(6));
            (avail - str_width(&s), s)
        } else {
            (avail, String::new())
        };
        let mut name = e.disp.clone();
        if e.is_dir && !e.is_parent && tail.is_empty() {
            name.push('\\');
        }
        g.put(x + 1, y, &fit_name(&name, name_w), a, name_w);
        if !tail.is_empty() {
            g.put(x + 1 + name_w, y, &tail, a, avail - name_w);
        }
    }

    fn draw_footer(&self, g: &mut Grid) {
        let cols = g.cols;
        let y = g.rows - 2;
        g.fill(0, y, cols, ' ', attr::INFO);
        if let Some((s, err)) = &self.status {
            g.put(0, y, &format!(" {}", s), if *err { attr::ERROR } else { attr::INFO }, cols);
        } else if let Some(e) = self.cur() {
            if !e.is_parent {
                let info = if e.is_dir {
                    format!("  <DIR>  {}  {}", fsutil::fmt_time_long(e.modified), fsutil::fmt_attrs(e.attrs))
                } else {
                    format!("  {} バイト  {}  {}", fsutil::commas(e.size), fsutil::fmt_time_long(e.modified), fsutil::fmt_attrs(e.attrs))
                };
                let iw = str_width(&info);
                let nw = cols.saturating_sub(iw + 1);
                g.put(1, y, &truncate(&e.disp, nw), attr::INFO, nw);
                g.put(cols.saturating_sub(iw), y, &info, attr::INFO, iw);
            }
        }
        let y = g.rows - 1;
        g.fill(0, y, cols, ' ', attr::HELP);
        g.put(0, y, HELP_LINE, attr::HELP, cols);
    }

    fn draw_progress(&self, g: &mut Grid) {
        let Some(job) = &self.job else { return };
        let p = job.progress.lock().unwrap_or_else(|e| e.into_inner());
        let w = (g.cols - 4).min(76).max(30);
        let h = 9;
        let x = (g.cols - w) / 2;
        let y = (g.rows.saturating_sub(h)) / 2;
        g.frame(x, y, w, h, attr::DIALOG, job.kind.label());
        let iw = w - 4;
        let dest = job.dest.as_ref().map(|d| format!(" → {}", disp_path(d))).unwrap_or_default();
        g.put(x + 2, y + 1, &truncate_left(&format!("{}{}", p.phase, dest), iw), attr::DIALOG_HI, iw);
        g.put(x + 2, y + 2, &truncate_left(&p.current, iw), attr::DIALOG, iw);
        let bar = |g: &mut Grid, yy: usize, done: u64, total: u64| {
            let bw = iw - 6;
            let frac = if total == 0 { 1.0 } else { done as f64 / total as f64 };
            let filled = ((bw as f64) * frac.min(1.0)) as usize;
            g.fill(x + 2, yy, filled, ' ', attr::BAR);
            g.fill(x + 2 + filled, yy, bw - filled, ' ', attr::DIM);
            g.put(x + 2 + bw + 1, yy, &format!("{:>3}%", (frac * 100.0).min(100.0) as u32), attr::DIALOG, 5);
        };
        bar(g, y + 3, p.cur_done, p.cur_size);
        bar(g, y + 5, p.proc_bytes, p.total_bytes);
        let s = format!(
            "{} / {} 個   {} / {}",
            p.proc_files,
            p.total_files,
            fsutil::human(p.proc_bytes),
            fsutil::human(p.total_bytes)
        );
        g.put(x + 2, y + 6, &s, attr::DIALOG, iw);
        let err = if p.errors.is_empty() { String::new() } else { format!("エラー {} 件  ", p.errors.len()) };
        g.put(x + 2, y + 7, &format!("{}Esc:中断", err), attr::DIALOG, iw);
    }

    fn draw_modal(&mut self, g: &mut Grid) {
        let cols = g.cols;
        let rows = g.rows;
        let Some(m) = self.modal.as_mut() else { return };
        match m {
            Modal::Input { title, hint, edit, .. } => {
                let w = (cols - 4).min(90).max(30.min(cols));
                let x = (cols - w) / 2;
                let y = rows / 2 - 3;
                g.frame(x, y, w, 5, attr::DIALOG, title);
                g.put(x + 2, y + 1, &truncate_left(hint, w - 4), attr::DIALOG, w - 4);
                edit.draw(g, x + 2, y + 2, w - 4);
                g.put(x + 2, y + 3, "Enter:決定 Esc:取消 ↑↓:履歴 Ctrl+V:貼付", attr::DIM, w - 4);
            }
            Modal::Confirm { title, lines, .. } => {
                let w = lines.iter().map(|l| str_width(l)).max().unwrap_or(10).max(str_width(title) + 4) + 6;
                let w = w.min(cols - 2);
                let h = (lines.len() + 2).min(rows);
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, title);
                for (i, l) in lines.iter().enumerate().take(h - 2) {
                    g.put(x + 3, y + 1 + i, l, attr::DIALOG, w - 5);
                }
            }
            Modal::Menu { title, items, sel, .. } => {
                let w = items.iter().map(|i| str_width(&i.label)).max().unwrap_or(10).max(str_width(title) + 2) + 10;
                let w = w.min(cols - 2);
                let h = (items.len() + 2).min(rows);
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, title);
                for (i, it) in items.iter().enumerate().take(h - 2) {
                    let a = if i == *sel { attr::CURSOR } else { attr::DIALOG };
                    g.fill(x + 1, y + 1 + i, w - 2, ' ', a);
                    g.put(x + 2, y + 1 + i, &format!("[{}] {}", it.key, it.label), a, w - 4);
                }
            }
            Modal::Message { title, lines, top, error } => {
                let w = lines.iter().map(|l| str_width(l)).max().unwrap_or(10).max(str_width(title) + 4).max(30) + 6;
                let w = w.min(cols - 2);
                // 長い行（パス + エラー理由）は折り返して全文を表示する
                let lines: Vec<String> = lines.iter().flat_map(|l| crate::grid::wrap(l, w - 5)).collect();
                let h = (lines.len() + 3).min(rows - 2);
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                let a = if *error { attr::DIALOG } else { attr::DIALOG };
                g.frame(x, y, w, h, a, title);
                let body = h - 3;
                if *top + body > lines.len() {
                    *top = lines.len().saturating_sub(body);
                }
                for i in 0..body {
                    if let Some(l) = lines.get(*top + i) {
                        g.put(x + 3, y + 1 + i, l, a, w - 5);
                    }
                }
                let more = if lines.len() > body { "↑↓:スクロール  " } else { "" };
                g.put(x + 3, y + h - 2, &format!("{}Enter/Esc:閉じる", more), attr::DIM, w - 5);
            }
            Modal::Conflict { q, all } => {
                let w = (cols - 4).min(80);
                let h = 10;
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, "上書き確認");
                let iw = w - 4;
                g.put(x + 2, y + 1, if q.same { "コピー元と同じファイルです（上書きできません）:" } else { "同じ名前のファイルがあります:" }, if q.same { attr::DIALOG_HI } else { attr::DIALOG }, iw);
                g.put(x + 2, y + 2, &truncate_left(&disp_path(&q.dst), iw), attr::DIALOG_HI, iw);
                let newer = q.src_info.modified > q.dst_info.modified;
                let line = |label: &str, i: &crate::ops::FileInfo, hi: bool| {
                    (format!("{} {:>16} バイト  {}", label, fsutil::commas(i.size), fsutil::fmt_time_long(i.modified)), hi)
                };
                let (l1, h1) = line("元  :", &q.src_info, newer);
                let (l2, h2) = line("既存:", &q.dst_info, !newer);
                g.put(x + 2, y + 3, &l1, if h1 { attr::DIALOG_HI } else { attr::DIALOG }, iw);
                g.put(x + 2, y + 4, &l2, if h2 { attr::DIALOG_HI } else { attr::DIALOG }, iw);
                let opts = if q.same { "[S]スキップ [R]名前変更" } else { "[O]上書き [U]新しければ上書き [S]スキップ [R]名前変更" };
                g.put(x + 2, y + 6, opts, attr::DIALOG, iw);
                g.put(x + 2, y + 7, &format!("[A]以降すべてに適用: {}    [Esc]中止", if *all { "■ ON" } else { "□ OFF" }), attr::DIALOG, iw);
            }
        }
    }
}

fn drive_letter(p: &Path) -> Option<char> {
    let s = disp_path(p);
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' {
        Some((b[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

/// 上書きしない名前変更（大文字小文字のみの変更も可）
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let f = fsutil::long_path_w(from);
    let t = fsutil::long_path_w(to);
    let ok = unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), 0) };
    if ok == 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
}

/// `"a b.exe" arg1 arg2` → ("a b.exe", "arg1 arg2")
fn split_command(s: &str) -> (String, String) {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('"') {
        if let Some(i) = rest.find('"') {
            return (rest[..i].to_string(), rest[i + 1..].trim().to_string());
        }
        return (rest.to_string(), String::new());
    }
    match s.find(' ') {
        Some(i) => (s[..i].to_string(), s[i + 1..].trim().to_string()),
        None => (s.to_string(), String::new()),
    }
}

const HELP_LINE: &str = " C:複写 M:移動 D:削除 R:改名 K:作成 L:移動先 J:ドライブ S:ソート F:マスク V:表示 E:編集 X:実行 H:コマンド Q:終了 ?:ヘルプ";

const HELP: &str = "\
↑↓←→        カーソル移動（1列表示時 ←:親へ →:入る）
PgUp/PgDn     ページ移動    Home/End: 先頭/末尾
Enter         ディレクトリに入る / ファイルを関連付けで開く
BackSpace     親ディレクトリへ        \\  ルートへ
Space/Insert  マーク切替して次へ
*  ファイルのマーク反転    +  全マーク    -  マーク解除
C  コピー        M  移動        D/Delete  削除
R  名前変更      K  ディレクトリ作成
L  ディレクトリ移動（パス入力, 例 D: や %USERPROFILE%）
J  ドライブ選択
S  ソート        F  表示マスク（例 *.txt;*.md）
V  テキストビューア（UTF-8/Shift_JIS/EUC-JP/UTF-16 自動判定）
E  エディタで編集（設定: editor）
X  ファイルを実行（引数入力）
H  コマンドラインを実行 / コマンドプロンプトを開く
O  エクスプローラで開く     I  情報表示
1〜6  表示列数              .  隠しファイル表示切替
F5/Ctrl+R  再読み込み        Ctrl+ホイール/Ctrl+±  文字サイズ
Q  終了

マウス: クリック=選択 ダブルクリック=開く 右クリック=マーク
設定ファイル: %APPDATA%\\fdmodoki\\fdmodoki.ini";
