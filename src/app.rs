//! アプリケーション本体（状態・キー処理・画面構築）

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_MINIMIZE};

use crate::config::Config;
use crate::extcmd;
use crate::fsutil::{self, disp_path, Entry, SortKey};
use crate::grid::{attr, fit_name, str_width, truncate, truncate_left, Grid};
use crate::lineedit::{EditResult, LineEdit};
use crate::ops::{archive_format, Answer, ArcItem, ArchiveFormat, Job, JobKind, Question, Resolution, UnpackSel};
use crate::picture::{is_image, Picture};
use crate::viewer::Viewer;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Hist {
    Dest,
    Dir,
    Mask,
    Command,
    Exec,
    Name,
    ExtArg,
    /// 外部コマンドの登録（履歴に入れない）
    ExtCommand,
}

enum InputPurpose {
    CopyDest,
    MoveDest,
    /// 作成する書庫の名前
    PackName,
    /// 解凍先（書庫）
    UnpackDest(PathBuf),
    /// 書庫の中で選んだ項目の解凍先
    ArcExtract(PathBuf, UnpackSel),
    Rename(OsString),
    Mkdir,
    ChangeDir,
    Mask,
    Command,
    Exec,
    NewFile,
    FindMark,
    /// クイックアクセスに登録するキー（登録するディレクトリ）
    QuickAdd(PathBuf),
    /// 外部コマンドの登録：名前（今のコマンド）→ コマンド
    ExtName { key: ExtKey, cmd: String },
    ExtCommand { key: ExtKey, name: String },
    /// 外部コマンドに追加するオプション（$R が無いとき）
    ExtArg { name: String, cmd: String },
    /// 属性変更の更新日時（入力後は属性変更の画面へ戻る）
    AttrDate { targets: Vec<PathBuf>, state: [Option<bool>; 4], multi: bool, prev: Option<std::time::SystemTime> },
}

enum ConfirmPurpose {
    /// 削除する項目と、そのうち完全な削除に同意を得たもの（確認画面で決めた削除のしかたを、実行時に変えない）
    Delete { targets: Vec<PathBuf>, permanent: Vec<PathBuf> },
    Quit,
    CreateDest { kind: JobKind, sources: Vec<PathBuf>, dest: PathBuf, sel: Option<UnpackSel> },
    CancelJob,
    /// 外部コマンドの登録を消す
    ExtDelete(ExtKey),
    /// 外部コマンドを何回も起動する
    ExtRun { name: String, plan: extcmd::Plan },
}

/// 外部コマンドの面（1、Shift を押したときは 2）と英字（大文字）
type ExtKey = (u8, char);
/// 一度にこれより多く起動するときは確かめる
const EXT_MANY: usize = 10;

enum MenuPurpose {
    Sort,
    Drive,
    Clip,
    /// 上限より大きいファイルの開き方
    Large(PathBuf),
    Quick,
}

struct MenuItem {
    key: char,
    label: String,
}

/// キーの無いメニュー項目（クイックアクセスのキーなし登録。カーソルを合わせて Enter で選ぶ）
const NO_KEY: char = '\0';
/// クイックアクセスの「今のディレクトリを登録」（Ins で選ぶ。文字入力では選ばれない私用領域の文字）
const ADD_KEY: char = '\u{E000}';

enum Modal {
    Input { title: String, hint: String, edit: LineEdit, purpose: InputPurpose, hist: Hist },
    /// はい / いいえ の確認。yes は今選んでいるボタン（Enter で決定、←→ / Tab で切り替え）
    Confirm { title: String, lines: Vec<String>, purpose: ConfirmPurpose, yes: bool },
    Menu { title: String, items: Vec<MenuItem>, sel: usize, purpose: MenuPurpose },
    /// 外部コマンドのメニュー（Alt）。sel は選んでいる英字（0 = A）。Shift を押している間は 2 面目
    Ext { sel: usize },
    Message { title: String, lines: Vec<String>, top: usize, error: bool },
    /// 上書き確認。sel は選んでいる決め方（CONFLICT_OPTS の位置）、btn は選んでいるボタン（0:OK 1:以降全てOK 2:キャンセル）
    Conflict { q: Question, sel: usize, btn: usize },
    /// 名前を変えてコピーの名前の入力。all は「以降全てOK」から来たか、sel は戻るときの上書き確認の選択
    RenameCopy { q: Question, all: bool, sel: usize, edit: LineEdit, case: usize },
    /// 属性変更。各属性は Some(ON/OFF) か None（そのまま）
    /// date は新しい更新日時（None は変えない）
    Attr { targets: Vec<PathBuf>, state: [Option<bool>; 4], multi: bool, date: Option<std::time::SystemTime> },
}

pub enum Outcome {
    None,
    Quit,
}

/// 画像ビューアで見る画像の場所
enum ImgSrc {
    File(PathBuf),
    /// 書庫の中（書庫, 書庫の中の順番）
    Arc(PathBuf, usize),
}

/// 画像ビューア（今の一覧にある画像を順に見る）
struct ImageView {
    /// 見出しに出す名前と場所
    list: Vec<(String, ImgSrc)>,
    pos: usize,
    pic: Option<std::rc::Rc<Picture>>,
    err: Option<String>,
    bytes: u64,
    /// 等倍表示（false は全体表示）
    actual: bool,
    pan: (f32, f32),
}

/// 読み込む画像ファイルの上限
const MAX_IMAGE_FILE: u64 = 512 * 1024 * 1024;

/// 書庫（zip / lzh）の中を一覧しているときの状態（読むだけ）
struct ArcView {
    /// 書庫のパス（cwd の中のファイル）
    path: PathBuf,
    items: Vec<ArcItem>,
    /// 書庫の中の今のフォルダ
    dir: Vec<String>,
    /// 表示中のファイル名 → items の位置
    files: HashMap<OsString, usize>,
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
    show_system: bool,
    /// 日付表示: 0=更新日 1=作成日 2=アクセス日（WinFD の .）
    date_kind: u8,
    columns: usize,
    modal: Option<Modal>,
    viewer: Option<Viewer>,
    job: Option<Job>,
    status: Option<(String, bool)>,
    history: HashMap<Hist, Vec<String>>,
    drive_dirs: HashMap<char, PathBuf>,
    disk: Option<(u64, u64)>,
    /// 直前の WM_KEYDOWN を処理済みなら、続く WM_CHAR を捨てる
    eat_char: bool,
    /// ディレクトリ移動の履歴（Ctrl+BS / Alt+← / Alt+→）
    back: Vec<PathBuf>,
    fwd: Vec<PathBuf>,
    nav_hist: bool,
    /// 行ったことのあるディレクトリ（古い順・重複なし）。L の ↑↓ で使い、終了時に保存する
    visited: Vec<String>,
    /// ビューアで検索した文字列（古い順。search_history.txt に保存）
    search_hist: Vec<String>,
    /// まだファイルに保存できていない検索語（古い順）
    new_searches: Vec<String>,
    /// H・X で実行したものと、外部コマンドで実行したコマンドライン（古い順。execution_history.txt に保存）
    exec_hist: Vec<String>,
    /// まだファイルに保存できていない実行の履歴（古い順）
    new_execs: Vec<String>,
    /// この起動中に行った場所（古い順）。履歴の保存時にファイルの中身と合わせる
    new_visits: Vec<String>,
    /// 最後に描いた時計（変わったときだけ描き直す）
    clock_shown: String,
    /// マークしたファイルの連続名前変更の残り
    rename_queue: Vec<OsString>,
    /// 上書き確認で最後に選んだ決め方（次の確認の初期値）
    conflict_sel: usize,
    /// 書庫の中を一覧中
    arc: Option<ArcView>,
    /// 画像ビューア
    image: Option<ImageView>,
    /// 設定ファイルの場所と、最後に読み書きしたときの更新日時・大きさ
    cfg_path: PathBuf,
    cfg_stamp: Option<(std::time::SystemTime, u64)>,
    // レイアウト（マウス用に保持）
    list_y: usize,
    list_h: usize,
    /// Shift を押しているか（ファンクションキー欄を Shift+F1〜F12 の表示にする）
    pub shift_down: bool,
    col_w: usize,
    /// 外部コマンドのメニューで最後に選んだ英字
    ext_sel: usize,
    /// 外部コマンドのアイコン（コマンド → HICON。無ければ 0）
    ext_icons: HashMap<String, isize>,
    /// 試験では起動せずにここへ記録する
    #[cfg(test)]
    ext_log: Vec<(String, String, bool)>,
}

const LIST_Y: usize = 2;

impl App {
    pub fn new(cfg: Config) -> App {
        let start = std::env::args_os()
            .nth(1)
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| {
                // 設定で「ホームから始める」なら、前回の場所よりホームを優先
                let h = PathBuf::from(&cfg.home_dir);
                if cfg.start_in_home && !cfg.home_dir.is_empty() && h.is_dir() { Some(h) } else { None }
            })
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
            show_system: cfg.show_system,
            date_kind: 0,
            columns: cfg.columns.clamp(1, 9),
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
            eat_char: false,
            back: Vec::new(),
            fwd: Vec::new(),
            nav_hist: false,
            visited: Vec::new(),
            search_hist: Vec::new(),
            new_searches: Vec::new(),
            exec_hist: Vec::new(),
            new_execs: Vec::new(),
            new_visits: Vec::new(),
            clock_shown: String::new(),
            rename_queue: Vec::new(),
            conflict_sel: CONFLICT_SKIP,
            arc: None,
            image: None,
            cfg_stamp: crate::config::stamp(&crate::config::config_path()),
            cfg_path: crate::config::config_path(),
            list_y: LIST_Y,
            list_h: 1,
            shift_down: false,
            col_w: 1,
            ext_sel: 0,
            ext_icons: HashMap::new(),
            #[cfg(test)]
            ext_log: Vec::new(),
        };
        // 前回までの移動履歴（Ctrl+BS で前回の場所へも戻れる）
        app.visited = crate::config::load_history(&crate::config::history_path(&app.cfg_path)).unwrap_or_default();
        app.search_hist = crate::config::load_search_history(&crate::config::search_history_path(&app.cfg_path)).unwrap_or_default();
        app.exec_hist = crate::config::load_history(&crate::config::exec_history_path(&app.cfg_path)).unwrap_or_default();
        app.back = app.visited.iter().map(PathBuf::from).filter(|p| *p != cwd).collect();
        app.remember_dir(&cwd);
        if let Err(e) = app.chdir(&cwd, None) {
            app.set_error(format!("{}: {}", disp_path(&cwd), e));
        } else if let Some(w) = app.cfg.warning_text() {
            app.set_error(w);
        }
        app
    }

    pub fn title(&self) -> String {
        if let Some(iv) = &self.image {
            return format!("{} - fdmodoki", iv.list[iv.pos].0);
        }
        format!("{} - fdmodoki", self.place())
    }

    /// 見出しに出す場所（書庫の中なら 書庫\中のフォルダ）
    fn place(&self) -> String {
        match &self.arc {
            Some(a) => {
                let mut s = disp_path(&a.path);
                for c in &a.dir {
                    s.push('\\');
                    s.push_str(c);
                }
                s
            }
            None => disp_path(&self.cwd),
        }
    }

    /// IME を有効にすべき状態か（入力欄が開いているとき）
    pub fn wants_ime(&self) -> bool {
        matches!(self.modal, Some(Modal::Input { .. })) || self.viewer.as_ref().map(|v| v.searching.is_some()).unwrap_or(false)
    }

    pub fn job_active(&self) -> bool {
        self.job.is_some()
    }

    /// 設定ファイルが外で（Alt+F5 で開いたエディタなどで）書き換えられていれば読み直して反映する。
    /// 戻り値はフォントが変わったか（描画側でフォントを作り直す）。
    pub fn reload_config_if_changed(&mut self) -> bool {
        match self.try_reload_config() {
            Ok(font_changed) => font_changed,
            Err(e) => {
                self.set_error(format!("設定ファイルを読めません（あとで読み直します）: {}", e));
                false
            }
        }
    }

    /// 変わっていれば読み直す。読めなかったときは今の設定も「読んだ印」もそのままにして、次の機会に読み直す
    /// （読めないのを既定の設定として扱うと、終了時にその既定で編集を上書きしてしまう）
    fn try_reload_config(&mut self) -> std::io::Result<bool> {
        let now = crate::config::stamp(&self.cfg_path);
        if now.is_none() || now == self.cfg_stamp {
            return Ok(false);
        }
        let mut new = Config::try_load_from(&self.cfg_path)?;
        self.cfg_stamp = now;
        // ウィンドウの大きさは今の状態を優先（終了時に設定してから保存するため）
        new.win_w = self.cfg.win_w;
        new.win_h = self.cfg.win_h;
        new.win_x = self.cfg.win_x;
        new.win_y = self.cfg.win_y;
        let font_changed = new.font != self.cfg.font || new.font_size != self.cfg.font_size;
        self.sort = SortKey::from_str(&new.sort);
        self.reverse = new.sort_reverse;
        self.show_hidden = new.show_hidden;
        self.show_system = new.show_system;
        self.columns = new.columns.clamp(1, 9);
        self.cfg = new;
        self.reload();
        match self.cfg.warning_text() {
            Some(w) => self.set_error(w),
            None => self.set_info("設定ファイルの変更を反映しました".into()),
        }
        Ok(font_changed)
    }

    pub fn save_config(&mut self) {
        // 移動履歴は設定ファイルが読めなくても保存する
        self.save_history();
        // 外での書き換えを先に取り込む（取り込まずに書くと、その変更を消してしまう）。
        // 他のアプリが一時的に押さえていて読めなければ少し待って読み直し、それでも読めなければ保存しない
        let mut tries = 0;
        while self.try_reload_config().is_err() {
            tries += 1;
            if tries >= 10 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        self.cfg.columns = self.columns;
        self.cfg.sort = self.sort.as_str().into();
        self.cfg.sort_reverse = self.reverse;
        self.cfg.show_hidden = self.show_hidden;
        self.cfg.show_system = self.show_system;
        self.cfg.last_dir = disp_path(&self.cwd);
        self.cfg.save_to(&self.cfg_path);
        self.cfg_stamp = crate::config::stamp(&self.cfg_path);
    }

    /// 移動履歴を保存する。ファイルの今の中身（同時に開いている別の fdmodoki が
    /// 書いたものを含む）に、前回の保存から後に行った場所を新しい方として足し、
    /// 設定 dir_history の数だけ残す。ファイルが読めない・書けないときは保存せず、
    /// 行った場所は次の保存まで覚えておく
    fn save_history(&mut self) {
        let h = crate::config::history_path(&self.cfg_path);
        let Ok(mut list) = crate::config::load_history(&h) else { return };
        list.retain(|v| !self.new_visits.iter().any(|n| n.eq_ignore_ascii_case(v)));
        list.extend(self.new_visits.iter().cloned());
        let keep = list.len().saturating_sub(self.cfg.dir_history);
        if crate::config::save_history(&h, &list[keep..]) {
            self.new_visits.clear();
        }
    }

    /// ビューアで検索した文字列を履歴に入れて保存する。ファイルの今の中身（別の fdmodoki が
    /// 書いたもの）に、まだ保存できていない検索語を新しい方として足す。
    /// 読めない・書けないときはファイルを書き換えず、検索語は次に保存できるまで覚えておく
    fn remember_search(&mut self, s: String) {
        let p = crate::config::search_history_path(&self.cfg_path);
        remember_line(&p, s, &mut self.search_hist, &mut self.new_searches, crate::viewer::SEARCH_HIST_MAX, crate::config::load_search_history);
    }

    /// X で実行したもの・外部コマンドで実行したものを履歴に入れて、すぐ保存する（検索の履歴と同じやり方）
    fn remember_exec(&mut self, s: &str) {
        let p = crate::config::exec_history_path(&self.cfg_path);
        remember_line(&p, s.trim().to_string(), &mut self.exec_hist, &mut self.new_execs, EXEC_HIST_MAX, crate::config::load_history);
    }
    /// 移動履歴に入れる（同じ場所は古い方を消して一番新しく）
    fn remember_dir(&mut self, dir: &Path) {
        let d = disp_path(dir);
        for list in [&mut self.visited, &mut self.new_visits] {
            list.retain(|v| !v.eq_ignore_ascii_case(&d));
            list.push(d.clone());
            if list.len() > 1000 {
                list.remove(0);
            }
        }
    }

    // ------------------------------------------------------------ directory

    fn chdir(&mut self, dir: &Path, select: Option<&OsString>) -> std::io::Result<()> {
        let dir = fsutil::normalize(dir);
        let mut list = fsutil::read_dir(&dir, self.show_hidden, self.show_system)?;
        // 書庫の中から出る
        if self.arc.take().is_some() {
            self.marks.clear();
            self.top = 0;
            self.entries.clear();
        }
        let changed = dir != self.cwd;
        if changed {
            self.remember_dir(&dir);
            self.marks.clear();
            self.top = 0;
            if !std::mem::take(&mut self.nav_hist) {
                self.back.push(self.cwd.clone());
                if self.back.len() > 100 {
                    self.back.remove(0);
                }
                self.fwd.clear();
            }
        }
        self.nav_hist = false;
        if !self.mask.is_empty() {
            let m = self.mask.clone();
            list.retain(|e| e.is_dir || fsutil::mask_match(&m, &e.disp));
        }
        list.push(Entry::current());
        if fsutil::parent_of(&dir).is_some() {
            list.push(Entry::parent());
        }
        fsutil::sort_entries(&mut list, self.sort, self.reverse, self.cfg.sort_attr);
        if self.sort == SortKey::None {
            parents_first(&mut list);
        }
        let prev_name = self.entries.get(self.cursor).map(|e| e.name.clone());
        self.entries = list;
        self.cwd = dir.clone();
        // マークは存在するものだけ残す
        let names: HashSet<&OsString> = self.entries.iter().map(|e| &e.name).collect();
        self.marks.retain(|m| names.contains(m));
        let want = select.cloned().or(if changed { None } else { prev_name });
        // 別のディレクトリに入ったら（選ぶ名前の指定が無ければ）カーソルは ..（ルートなら先頭）
        let first = || self.entries.iter().position(|e| e.is_parent && !e.is_current()).unwrap_or(0);
        self.cursor = want
            .and_then(|n| self.entries.iter().position(|e| e.name == n))
            .unwrap_or_else(|| if changed { first() } else { self.cursor.min(self.entries.len().saturating_sub(1)) });
        if let Some(d) = drive_letter(&dir) {
            self.drive_dirs.insert(d, dir.clone());
        }
        self.disk = fsutil::disk_space(&dir);
        Ok(())
    }

    fn reload(&mut self) {
        if self.arc.is_some() && self.arc_reload() {
            return;
        }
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
        if let Some(a) = self.arc.as_mut() {
            if let Some(name) = a.dir.pop() {
                self.marks.clear();
                self.top = 0;
                self.arc_show(Some(OsString::from(name)), false);
            } else {
                self.arc_leave();
            }
            return;
        }
        if let Some(p) = fsutil::parent_of(&self.cwd) {
            let name = self.cwd.file_name().map(|n| n.to_os_string());
            self.go(p, name);
        }
    }

    /// 書庫の一覧から出て、書庫にカーソルを合わせる（BS で一番上から / Esc でどこからでも）
    fn arc_leave(&mut self) {
        let Some(a) = self.arc.as_ref() else { return };
        let name = a.path.file_name().map(|n| n.to_os_string());
        let cwd = self.cwd.clone();
        self.go(cwd, name);
    }

    pub fn set_error(&mut self, s: String) {
        self.status = Some((s, true));
    }

    fn set_info(&mut self, s: String) {
        self.status = Some((s, false));
    }

    // ------------------------------------------------------------ archive view

    /// Enter で書庫（zip / lzh）の中の一覧へ入る
    fn enter_archive(&mut self, name: &OsString) {
        let path = self.cwd.join(name);
        let listing = match crate::ops::list_archive(&path) {
            Ok(l) => l,
            Err(e) => return self.set_error(e),
        };
        self.arc = Some(ArcView { path, items: listing.items, dir: Vec::new(), files: HashMap::new() });
        self.marks.clear();
        self.top = 0;
        self.cursor = 0;
        self.arc_show(None, false);
        self.arc_note(listing.skipped, listing.error);
    }

    fn arc_note(&mut self, skipped: usize, error: Option<String>) {
        if let Some(e) = error {
            self.set_error(e);
        } else if skipped > 0 {
            self.set_error(format!("展開できない名前やリンクの項目 {} 個は表示していません", skipped));
        } else {
            self.set_info("書庫の中です（V / Enter で表示、C / U で選んだものを解凍、BS / Esc で戻る）".into());
        }
    }

    /// 書庫の中の今のフォルダの一覧を作る
    fn arc_show(&mut self, select: Option<OsString>, keep: bool) {
        let Some(a) = self.arc.as_mut() else { return };
        let depth = a.dir.len();
        let mut dirs: HashMap<String, Option<std::time::SystemTime>> = HashMap::new();
        let mut files: HashMap<OsString, usize> = HashMap::new();
        for (i, it) in a.items.iter().enumerate() {
            if it.parts.len() <= depth || it.parts[..depth] != a.dir[..] {
                continue;
            }
            let child = &it.parts[depth];
            if it.parts.len() == depth + 1 && !it.is_dir {
                // 同じ名前が何度もあれば後のもの（展開したときに残るもの）
                files.insert(OsString::from(child), i);
            } else {
                let t = dirs.entry(child.clone()).or_insert(None);
                if it.is_dir && it.parts.len() == depth + 1 {
                    *t = it.modified;
                }
            }
        }
        let mk = |name: &str, is_dir: bool, size: u64, modified: Option<std::time::SystemTime>| {
            let os = OsString::from(name);
            Entry {
                wide: fsutil::wstr(&os),
                name: os,
                disp: name.to_string(),
                is_dir,
                is_link: false,
                is_parent: false,
                size,
                modified,
                created: None,
                accessed: None,
                attrs: if is_dir { fsutil::ATTR_DIRECTORY } else { fsutil::ATTR_ARCHIVE },
            }
        };
        let mut list: Vec<Entry> = dirs.iter().map(|(n, t)| mk(n, true, 0, *t)).collect();
        for (n, &i) in &files {
            let it = &a.items[i];
            list.push(mk(&n.to_string_lossy(), false, it.size, it.modified));
        }
        a.files = files;
        if !self.mask.is_empty() {
            let m = self.mask.clone();
            list.retain(|e| e.is_dir || fsutil::mask_match(&m, &e.disp));
        }
        list.push(Entry::parent());
        fsutil::sort_entries(&mut list, self.sort, self.reverse, self.cfg.sort_attr);
        if self.sort == SortKey::None {
            parents_first(&mut list);
        }
        let prev = if keep { self.entries.get(self.cursor).map(|e| e.name.clone()) } else { None };
        self.entries = list;
        let names: HashSet<&OsString> = self.entries.iter().map(|e| &e.name).collect();
        self.marks.retain(|m| names.contains(m));
        let want = select.or(prev);
        self.cursor = want.and_then(|n| self.entries.iter().position(|e| e.name == n)).unwrap_or(0);
    }

    /// 書庫を読み直す（中のフォルダが無くなっていれば上へ）。書庫が読めなければ false
    fn arc_reload(&mut self) -> bool {
        let Some(path) = self.arc.as_ref().map(|a| a.path.clone()) else { return false };
        match crate::ops::list_archive(&path) {
            Ok(l) => {
                let a = self.arc.as_mut().unwrap();
                a.items = l.items;
                while !a.dir.is_empty() && !a.items.iter().any(|it| it.parts.len() > a.dir.len() && it.parts[..a.dir.len()] == a.dir[..]) {
                    a.dir.pop();
                }
                self.arc_show(None, true);
                if l.error.is_some() {
                    self.arc_note(l.skipped, l.error);
                }
                true
            }
            Err(e) => {
                // 書庫から出る（呼び出し元が cwd を読み直す）
                self.arc = None;
                self.marks.clear();
                self.entries.clear();
                self.set_error(e);
                false
            }
        }
    }

    /// 書庫の中のファイルをビューアで表示する
    fn arc_view(&mut self, e: &Entry) {
        let Some(a) = self.arc.as_ref() else { return };
        let Some(&i) = a.files.get(&e.name) else { return };
        let it = &a.items[i];
        let shown = it.parts.iter().fold(a.path.clone(), |p, c| p.join(c));
        match crate::ops::read_archive_entry(&a.path, it.index, self.view_limit()) {
            Ok((data, total)) => self.viewer = Some(Viewer::from_bytes(shown, data, total).wrapped(self.cfg.view_wrap).with_search_history(self.search_hist.clone())),
            Err(err) => self.set_error(format!("{}: {}", e.disp, err)),
        }
    }

    // ------------------------------------------------------------ image view

    /// Enter: カーソル位置の画像を表示する。今の一覧の画像を ←→ などで順に見られる
    fn open_image(&mut self) {
        let mut list = Vec::new();
        let mut pos = 0;
        for (i, e) in self.entries.iter().enumerate() {
            if e.is_dir || !is_image(&e.disp) {
                continue;
            }
            let item = match &self.arc {
                Some(a) => match a.files.get(&e.name) {
                    Some(&k) => {
                        let it = &a.items[k];
                        let shown = it.parts.iter().fold(a.path.clone(), |p, c| p.join(c));
                        (disp_path(&shown), ImgSrc::Arc(a.path.clone(), it.index))
                    }
                    None => continue,
                },
                None => {
                    let p = self.cwd.join(&e.name);
                    (disp_path(&p), ImgSrc::File(p))
                }
            };
            if i == self.cursor {
                pos = list.len();
            }
            list.push(item);
        }
        if list.is_empty() {
            return;
        }
        self.image = Some(ImageView { list, pos, pic: None, err: None, bytes: 0, actual: false, pan: (0.5, 0.5) });
        self.image_load();
    }

    fn image_load(&mut self) {
        let Some(iv) = self.image.as_mut() else { return };
        let (name, src) = &iv.list[iv.pos];
        let data: Result<Vec<u8>, String> = match src {
            ImgSrc::File(p) => (|| {
                use std::io::Read;
                let f = std::fs::File::open(p).map_err(|e| e.to_string())?;
                let len = f.metadata().map_err(|e| e.to_string())?.len();
                if len > MAX_IMAGE_FILE {
                    return Err(format!("大きすぎるため表示しません（{} バイト）", fsutil::commas(len)));
                }
                let mut v = Vec::with_capacity(len as usize);
                f.take(MAX_IMAGE_FILE).read_to_end(&mut v).map_err(|e| e.to_string())?;
                Ok(v)
            })(),
            ImgSrc::Arc(archive, index) => match crate::ops::read_archive_entry(archive, *index, MAX_IMAGE_FILE + 1) {
                Ok((_, total)) if total > MAX_IMAGE_FILE => Err(format!("大きすぎるため表示しません（{} バイト）", fsutil::commas(total))),
                Ok((d, _)) => Ok(d),
                Err(e) => Err(e),
            },
        };
        iv.bytes = data.as_ref().map(|d| d.len() as u64).unwrap_or(0);
        iv.pan = (0.5, 0.5);
        match data.and_then(|d| Picture::decode(name, &d)) {
            Ok(p) => {
                iv.pic = Some(std::rc::Rc::new(p));
                iv.err = None;
            }
            Err(e) => {
                iv.pic = None;
                iv.err = Some(e);
            }
        }
    }

    /// 前後の画像へ（端では止まる）
    fn image_step(&mut self, d: isize) {
        let Some(iv) = self.image.as_mut() else { return };
        let n = iv.list.len() as isize;
        let p = (iv.pos as isize + d).clamp(0, n - 1) as usize;
        if p != iv.pos {
            iv.pos = p;
            self.image_load();
        }
    }

    fn image_close(&mut self) {
        let Some(iv) = self.image.take() else { return };
        // 最後に見た画像にカーソルを合わせる
        let name = match &iv.list[iv.pos].1 {
            ImgSrc::File(p) => p.file_name().map(|n| n.to_os_string()),
            ImgSrc::Arc(..) => Path::new(&iv.list[iv.pos].0).file_name().map(|n| n.to_os_string()),
        };
        if let Some(i) = name.and_then(|n| self.entries.iter().position(|e| e.name == n)) {
            self.cursor = i;
        }
    }

    /// 画像ビューアのキー。処理したら true
    fn image_vk(&mut self, vk: u16, shift: bool) -> bool {
        let Some(iv) = self.image.as_mut() else { return false };
        let step = if shift { 0.5 } else { 0.1 };
        let pan = |v: &mut f32, d: f32| *v = (*v + d).clamp(0.0, 1.0);
        match vk {
            VK_ESCAPE | VK_RETURN => self.image_close(),
            _ if vk == 'Q' as u16 => self.image_close(),
            VK_NEXT | VK_SPACE => self.image_step(1),
            VK_PRIOR | VK_BACK => self.image_step(-1),
            VK_HOME => self.image_step(isize::MIN / 2),
            VK_END => self.image_step(isize::MAX / 2),
            // 等倍表示では矢印で表示位置を動かし、全体表示では前後の画像へ
            VK_LEFT if iv.actual => pan(&mut iv.pan.0, -step),
            VK_RIGHT if iv.actual => pan(&mut iv.pan.0, step),
            VK_UP if iv.actual => pan(&mut iv.pan.1, -step),
            VK_DOWN if iv.actual => pan(&mut iv.pan.1, step),
            VK_LEFT | VK_UP => self.image_step(-1),
            VK_RIGHT | VK_DOWN => self.image_step(1),
            _ if vk == '1' as u16 || vk == 'Z' as u16 || vk == VK_NUMPAD1 => {
                iv.actual = !iv.actual;
                iv.pan = (0.5, 0.5);
            }
            _ => return false,
        }
        true
    }

    fn draw_image(&mut self, g: &mut Grid) {
        let Some(iv) = self.image.as_ref() else { return };
        let (cols, rows) = (g.cols, g.rows);
        g.clear(attr::NORMAL);
        g.fill(0, 0, cols, ' ', attr::HEADER);
        let count = format!(" {}/{} ", iv.pos + 1, iv.list.len());
        let cw = str_width(&count);
        let title = format!(" {}", iv.list[iv.pos].0);
        g.put(0, 0, &truncate_left(&title, cols.saturating_sub(cw)), attr::HEADER, cols.saturating_sub(cw));
        g.put(cols.saturating_sub(cw), 0, &count, attr::HEADER, cw);
        let info = match &iv.pic {
            Some(p) => format!(
                " {} × {}{}  {}  {} バイト  [{}]",
                p.w,
                p.h,
                if p.aspect > 1 { "（縦 2 倍）" } else { "" },
                p.format,
                fsutil::commas(iv.bytes),
                if iv.actual { "等倍" } else { "全体" }
            ),
            None => String::new(),
        };
        let keys = " ←→ Space BS:前後  1 / Z:等倍⇔全体  Esc:戻る ";
        let y = rows.saturating_sub(1);
        g.fill(0, y, cols, ' ', attr::INFO);
        let kw = str_width(keys);
        g.put(0, y, &info, attr::INFO, cols.saturating_sub(kw));
        if kw < cols {
            g.put(cols - kw, y, keys, attr::DIM, kw);
        }
        if let Some(e) = &iv.err {
            let msg = format!("表示できません: {}", e);
            let w = str_width(&msg).min(cols);
            g.put((cols - w) / 2, rows / 2, &msg, attr::ERROR, cols);
        }
        if let Some(p) = &iv.pic {
            if rows > 2 {
                g.picture = Some(crate::grid::PicArea { pic: p.clone(), x: 0, y: 1, w: cols, h: rows - 2, actual: iv.actual, enlarge: self.cfg.image_enlarge, pan: iv.pan });
            }
        }
    }

    /// 書庫の中では使えない操作なら true（メッセージを出す）
    fn arc_blocked(&mut self) -> bool {
        if self.arc.is_some() {
            self.set_error("書庫の中では使えません（表示と解凍だけです。C / U で選んだものを解凍できます）".into());
            true
        } else {
            false
        }
    }

    /// 表示する日付（. で更新日・作成日・アクセス日を切替）
    fn etime(&self, e: &Entry) -> Option<std::time::SystemTime> {
        match self.date_kind {
            1 => e.created,
            2 => e.accessed,
            _ => e.modified,
        }
    }

    fn cur(&self) -> Option<&Entry> {
        self.entries.get(self.cursor)
    }

    /// マークされたもの、なければカーソル位置（書庫の中では実在のパスが無いので空）
    fn targets(&self) -> Vec<PathBuf> {
        if self.arc.is_some() {
            return vec![];
        }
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
        // L（ドライブ変更）の ↑↓ は行ったことのあるディレクトリ
        if h == Hist::Dir {
            let here = disp_path(&self.cwd);
            return self.visited.iter().filter(|v| !v.eq_ignore_ascii_case(&here)).cloned().collect();
        }
        // コピー・移動・解凍先の ↑↓ も、移動履歴（入力した行き先と K で作ったディレクトリも入れてある）
        if h == Hist::Dest {
            let here = disp_path(&self.cwd);
            let same = |a: &String, b: &String| a.trim_end_matches('\\').eq_ignore_ascii_case(b.trim_end_matches('\\'));
            return self.visited.iter().filter(|v| !same(v, &here)).cloned().collect();
        }
        // H と X は同じ実行の履歴（WinFD と同じ）
        if matches!(h, Hist::Exec | Hist::Command) {
            return self.exec_hist.clone();
        }
        self.history.get(&h).cloned().unwrap_or_default()
    }

    fn push_hist(&mut self, h: Hist, s: &str) {
        // ディレクトリは移動したときに覚える（打った文字は .. のような相対のこともある）
        if s.trim().is_empty() || h == Hist::Dir || h == Hist::ExtCommand {
            return;
        }
        if h == Hist::Dest {
            return self.remember_dir(&fsutil::normalize(Path::new(s)));
        }
        if matches!(h, Hist::Exec | Hist::Command) {
            return self.remember_exec(s);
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
            // 圧縮・解凍は作成先も示す
            let made = match (job.kind, &job.dest) {
                (JobKind::Pack, Some(d)) if !cancelled && p.errors.is_empty() && p.skipped == 0 => {
                    format!(" → {}", d.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())
                }
                (JobKind::Unpack, Some(d)) if !cancelled => format!(" → {}", disp_path(d)),
                _ => String::new(),
            };
            let msg = format!(
                "{}{}: 成功 {} 個 ({} バイト){}{}{}",
                label,
                if cancelled { "を中断しました" } else { "完了" },
                p.ok_files,
                fsutil::commas(p.ok_bytes),
                if p.failed > 0 { format!(" / 失敗 {} 個", p.failed) } else { String::new() },
                if p.skipped > 0 { format!(" / スキップ {} 個", p.skipped) } else { String::new() },
                made,
            );
            drop(p);
            // 対話中のモーダル（上書き確認・中断確認）は閉じる
            if matches!(
                self.modal,
                Some(Modal::Conflict { .. })
                    | Some(Modal::RenameCopy { .. })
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
                // 初めは「同名はコピーしない」（Enter で何も壊さない）。以降は前に選んだもの
                let sel = if conflict_ok(&q, self.conflict_sel) { self.conflict_sel } else { CONFLICT_SKIP };
                self.modal = Some(Modal::Conflict { q, sel, btn: 0 });
            }
        }
        true
    }

    // ------------------------------------------------------------ input

    pub fn on_char(&mut self, c: char) -> Outcome {
        // 直前の WM_KEYDOWN で処理済みのキー（Shift/Ctrl+文字など）の文字は捨てる
        if std::mem::take(&mut self.eat_char) {
            return Outcome::None;
        }
        if self.image.is_some() {
            // 操作はすべて WM_KEYDOWN で受け取る
            return Outcome::None;
        }
        if let Some(v) = self.viewer.as_mut() {
            let alive = v.key_char(c);
            if let Some(s) = v.take_new_search() {
                self.remember_search(s);
            }
            let Some(v) = self.viewer.as_mut() else { return Outcome::None };
            // W で切り替えた折り返しは次に開くときも使う
            self.cfg.view_wrap = v.wrap;
            if !alive {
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
                    lines: vec!["処理を中断しますか？".into()],
                    purpose: ConfirmPurpose::CancelJob,
                    yes: false,
                });
            }
            return Outcome::None;
        }
        self.status = None;
        self.normal_char(c)
    }

    pub fn on_vk(&mut self, vk: u16, ctrl: bool, shift: bool, alt: bool) -> Outcome {
        self.eat_char = false;
        if self.image.is_some() {
            if self.image_vk(vk, shift) {
                self.eat_char = makes_char(vk);
            }
            return Outcome::None;
        }
        if let Some(v) = self.viewer.as_mut() {
            if v.key_vk(vk, ctrl, shift) {
                self.eat_char = makes_char(vk);
            }
            return Outcome::None;
        }
        if let Some(Modal::Ext { sel }) = self.modal {
            if !alt {
                self.eat_char = makes_char(vk);
                if !ctrl {
                    self.ext_vk(sel, vk, shift);
                }
                return Outcome::None;
            }
            // Alt+← や Alt+Enter などは、メニューを閉じて今までどおりの操作をする
            self.modal = None;
        }
        // クイックアクセスの一覧で Ins: 今のディレクトリを登録（WinFD と同じ）
        if vk == VK_INSERT && matches!(self.modal, Some(Modal::Menu { purpose: MenuPurpose::Quick, .. })) {
            self.modal = None;
            self.menu_done(MenuPurpose::Quick, &MenuItem { key: ADD_KEY, label: String::new() });
            return Outcome::None;
        }
        // クイックアクセスの一覧で Del: カーソル位置の登録を消す
        if vk == VK_DELETE {
            if let Some(Modal::Menu { items, sel, purpose: MenuPurpose::Quick, .. }) = &self.modal {
                let key = items[*sel].key;
                let label = items[*sel].label.clone();
                if key != ADD_KEY {
                    let sel = *sel;
                    self.update_cfg(|c| {
                        if key == NO_KEY {
                            c.quick_dirs.retain(|d| *d != label);
                        } else {
                            c.quick.remove(&key);
                        }
                    });
                    self.cmd_quick();
                    if let Some(Modal::Menu { items, sel: s, .. }) = self.modal.as_mut() {
                        *s = sel.min(items.len() - 1);
                    }
                    self.set_info(if key == NO_KEY {
                        format!("クイックアクセスから削除しました: {}", label)
                    } else {
                        format!("クイックアクセスの {} を削除しました", key)
                    });
                }
                return Outcome::None;
            }
        }
        // 入力欄で Shift+Tab: 補完の候補を逆順に（続く WM_CHAR の Tab は捨てる）
        if vk == VK_TAB && shift {
            if let Some(Modal::Input { mut edit, purpose, title, hint, hist }) = self.modal.take() {
                self.complete_input(&mut edit, &purpose, true);
                self.modal = Some(Modal::Input { title, hint, edit, purpose, hist });
                self.eat_char = true;
                return Outcome::None;
            }
        }
        if let Some(m) = self.modal.as_mut() {
            match m {
                Modal::Input { edit, .. } => edit.key_vk(vk),
                Modal::Menu { items, sel, .. } => match vk {
                    VK_UP => *sel = (*sel + items.len() - 1) % items.len(),
                    VK_DOWN => *sel = (*sel + 1) % items.len(),
                    _ => {}
                },
                Modal::Confirm { yes, .. } => {
                    if matches!(vk, VK_LEFT | VK_RIGHT) {
                        *yes = !*yes;
                    }
                }
                Modal::Conflict { q, sel, btn } => {
                    let n = CONFLICT_OPTS.len();
                    match vk {
                        // 選べない決め方（同じファイルへの上書き）は飛ばす
                        VK_UP | VK_DOWN => {
                            let step = if vk == VK_UP { n - 1 } else { 1 };
                            let mut i = (*sel + step) % n;
                            while !conflict_ok(q, i) {
                                i = (i + step) % n;
                            }
                            *sel = i;
                        }
                        VK_LEFT => *btn = (*btn + 2) % 3,
                        VK_RIGHT => *btn = (*btn + 1) % 3,
                        _ => {}
                    }
                }
                Modal::RenameCopy { edit, case, .. } => match vk {
                    VK_UP => *case = (*case + CASE_OPTS.len() - 1) % CASE_OPTS.len(),
                    VK_DOWN => *case = (*case + 1) % CASE_OPTS.len(),
                    _ => edit.key_vk(vk),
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
        let (handled, out) = self.normal_vk(vk, ctrl, shift, alt);
        // 処理したキーが文字も生むなら、続く WM_CHAR を捨てる（機能キーなどは文字を生まない）
        self.eat_char = handled && makes_char(vk);
        out
    }

    // ------------------------------------------------------------ cursor helpers

    fn set_cursor(&mut self, i: isize) {
        let n = self.entries.len();
        if n > 0 {
            self.cursor = i.clamp(0, n as isize - 1) as usize;
        }
    }

    /// ↑ / Ctrl+E：先頭では最後へ回る
    fn cursor_up(&mut self) {
        if self.cursor == 0 {
            self.set_cursor(isize::MAX);
        } else {
            self.set_cursor(self.cursor as isize - 1);
        }
    }

    /// ↓ / Ctrl+X：最後では先頭へ回る
    fn cursor_down(&mut self) {
        if self.cursor + 1 >= self.entries.len() {
            self.set_cursor(0);
        } else {
            self.set_cursor(self.cursor as isize + 1);
        }
    }

    fn page(&self) -> isize {
        (self.list_h * self.columns).max(1) as isize
    }

    /// 修飾キー付き・機能キーなど、仮想キーで判断する操作（WinFD の割り当て）。
    /// 戻り値の bool は「処理した」（続く WM_CHAR を捨てる）。
    fn normal_vk(&mut self, vk: u16, ctrl: bool, shift: bool, alt: bool) -> (bool, Outcome) {
        let c = self.cursor as isize;
        let page = self.page();
        let letter = |ch: char| vk == ch as u16;
        if alt {
            match vk {
                VK_LEFT => self.hist_back(),
                VK_RIGHT => self.hist_fwd(),
                VK_RETURN => self.cmd_properties(),
                VK_F1 => {
                    // 新しい fdmodoki を開く
                    match std::env::current_exe() {
                        Ok(exe) => {
                            let p = format!("\"{}\"", disp_path(&self.cwd));
                            if let Err(e) = crate::shell_execute(self.hwnd, None, &disp_path(&exe), Some(&p), &self.cwd) {
                                self.set_error(e);
                            }
                        }
                        Err(e) => self.set_error(e.to_string()),
                    }
                }
                VK_F2 => self.cmd_explorer(),
                VK_F3 => self.launch("control.exe", None),
                VK_F5 => {
                    // 設定ファイルをエディタで開く（現在の状態を保存してから）
                    self.save_config();
                    let p = format!("\"{}\"", disp_path(&crate::config::config_path()));
                    let editor = self.cfg.editor.clone();
                    self.launch(&editor, Some(&p));
                }
                VK_F6 => self.launch("regedit.exe", None),
                _ => return (false, Outcome::None),
            }
            return (true, Outcome::None);
        }
        if ctrl && shift {
            if letter('C') {
                self.cmd_clip_menu();
            } else if letter('H') {
                self.show_hidden = !self.show_hidden;
                self.reload();
                self.set_info(if self.show_hidden { "隠しファイルを表示します" } else { "隠しファイルを表示しません" }.into());
            } else if letter('S') {
                self.show_system = !self.show_system;
                self.reload();
                self.set_info(if self.show_system { "システムファイルを表示します" } else { "システムファイルを表示しません" }.into());
            } else if letter('M') {
                self.cmd_editor();
            } else if letter('I') {
                self.cmd_mark_next();
            } else if letter('Z') {
                self.cmd_mark_all();
            } else if letter('W') {
                self.cmd_mark_reverse();
            } else if letter('V') {
                self.not_yet("ボリュームラベルの表示切替");
            } else {
                return (false, Outcome::None);
            }
            return (true, Outcome::None);
        }
        if ctrl {
            match vk {
                VK_HOME => self.cmd_home(),
                VK_BACK => self.hist_back(),
                _ if letter('Q') => return (true, self.cmd_quit()),
                0x31..=0x39 => self.cmd_drive((b'A' + (vk - 0x31) as u8) as char),
                _ if letter('A') || letter('W') => self.cmd_mark_all(),
                _ if letter('Z') => self.cmd_mark_reverse(),
                _ if letter('E') => self.cursor_up(),
                _ if letter('X') => self.cursor_down(),
                // 右・左の列へ（行けなければ最後・先頭へ）
                _ if letter('D') => self.set_cursor(c + self.list_h.max(1) as isize),
                _ if letter('S') => self.set_cursor(c - self.list_h.max(1) as isize),
                _ if letter('R') => self.set_cursor(c - page),
                _ if letter('C') => self.set_cursor(c + page),
                _ if letter('T') => self.set_cursor(0),
                _ if letter('B') => self.set_cursor(isize::MAX),
                _ if letter('G') || letter('V') => self.not_yet("再配置"),
                _ if letter('L') => self.cmd_drive_menu(),
                _ if letter('F') => self.cmd_windows_search(),
                _ if letter('K') => self.not_yet("アイコン表示"),
                _ if letter('P') => self.not_yet("MIEL モード"),
                _ => return (false, Outcome::None),
            }
            return (true, Outcome::None);
        }
        if shift {
            let out = match vk {
                VK_F1 => self.normal_char('a'),
                VK_F2 => self.normal_char('i'),
                VK_F3 => self.normal_char('m'),
                VK_F4 => {
                    self.cmd_rmdir();
                    Outcome::None
                }
                VK_F5 => self.normal_char('k'),
                VK_F6 => self.normal_char('h'),
                VK_F7 => {
                    self.cmd_refresh();
                    Outcome::None
                }
                VK_F8 => self.normal_char('e'),
                VK_F9 => self.normal_char('v'),
                VK_F10 => self.normal_char('p'),
                VK_F11 => self.cmd_quit(),
                VK_UP => {
                    self.set_cursor(c - page);
                    Outcome::None
                }
                VK_DOWN => {
                    self.set_cursor(c + page);
                    Outcome::None
                }
                VK_PRIOR => {
                    self.set_cursor(0);
                    Outcome::None
                }
                VK_NEXT => {
                    self.set_cursor(isize::MAX);
                    Outcome::None
                }
                VK_HOME => {
                    self.cmd_mark_reverse();
                    Outcome::None
                }
                VK_RETURN => {
                    // Shift+Enter: エディタ（画像・音声・圧縮ファイルは Enter と同じ）
                    match self.cur().cloned() {
                        Some(e) if self.arc.is_none() && !e.is_dir && open_kind(&e.disp) == OpenKind::Text => self.cmd_editor(),
                        _ => return (true, self.normal_char('\r')),
                    }
                    Outcome::None
                }
                VK_ESCAPE => {
                    unsafe { ShowWindow(self.hwnd as _, SW_MINIMIZE) };
                    Outcome::None
                }
                _ if letter('C') => self.normal_char('c'), // TreeCopy: ツリーは未実装のため入力で指定
                _ if letter('M') => self.normal_char('m'), // TreeMove: 同上
                _ if letter('D') => {
                    self.cmd_rmdir();
                    Outcome::None
                }
                _ if letter('L') => {
                    self.cmd_drive_menu();
                    Outcome::None
                }
                _ if letter('R') => {
                    self.cmd_refresh();
                    Outcome::None
                }
                _ if letter('X') => {
                    self.cmd_assoc();
                    Outcome::None
                }
                _ if letter('B') => {
                    self.cmd_bg_mode();
                    Outcome::None
                }
                _ => return (false, Outcome::None),
            };
            return (true, out);
        }
        let out = match vk {
            VK_UP => {
                self.cursor_up();
                Outcome::None
            }
            VK_DOWN => {
                self.cursor_down();
                Outcome::None
            }
            VK_LEFT => {
                if self.columns > 1 {
                    self.set_cursor(c - self.list_h as isize);
                } else {
                    self.go_parent();
                }
                Outcome::None
            }
            VK_RIGHT => {
                if self.columns > 1 {
                    self.set_cursor(c + self.list_h as isize);
                    Outcome::None
                } else if self.cur().map(|e| e.is_dir).unwrap_or(false) {
                    self.normal_char('\r')
                } else {
                    Outcome::None
                }
            }
            VK_PRIOR => {
                self.set_cursor(c - page);
                Outcome::None
            }
            VK_NEXT => {
                self.set_cursor(c + page);
                Outcome::None
            }
            VK_HOME => {
                self.cmd_home_mark();
                Outcome::None
            }
            VK_END => {
                self.cmd_end_mark();
                Outcome::None
            }
            VK_INSERT | VK_DELETE => {
                self.not_yet("再配置");
                Outcome::None
            }
            VK_F1 => self.normal_char('?'),
            VK_F2 => self.normal_char('x'),
            VK_F3 => self.normal_char('c'),
            VK_F4 => self.normal_char('d'),
            VK_F5 => self.normal_char('r'),
            VK_F6 => self.normal_char('s'),
            VK_F7 => self.normal_char('f'),
            VK_F8 => self.normal_char('t'),
            VK_F9 => self.normal_char('l'),
            VK_F10 => self.normal_char('u'),
            VK_F11 => {
                self.set_cursor(0);
                Outcome::None
            }
            VK_F12 => {
                self.set_cursor(isize::MAX);
                Outcome::None
            }
            _ => return (false, Outcome::None),
        };
        (true, out)
    }

    /// 文字キー（WinFD の割り当て。英字は大文字小文字を区別しない）
    fn normal_char(&mut self, c: char) -> Outcome {
        // 書庫の中では、移動・マーク・表示・ソート・絞り込み・ドライブ変更・終了だけ
        if self.arc.is_some() && c.is_ascii_alphabetic() && !"cfjlqsuv".contains(c.to_ascii_lowercase()) {
            self.arc_blocked();
            return Outcome::None;
        }
        match c {
            ' ' => self.cmd_mark_next(),
            '\t' => self.cmd_mark_here(),
            '*' => self.open_input("指定ファイルにマーク", "マークするファイル名（ワイルドカード可, 例 *.txt;*.md）:", "", InputPurpose::FindMark, Hist::Mask),
            '+' => self.cmd_mark_all(),
            '-' => self.cmd_mark_reverse(),
            '\r' => self.cmd_enter(),
            '\x08' => self.go_parent(),
            '\\' | '¥' => self.cmd_root(),
            // 音声の再生中は、まず再生を止める（終了・書庫を出るのは次の Esc）
            '\x1b' if crate::media::audio_path().is_some() => self.stop_audio(),
            '\x1b' if self.arc.is_some() => self.arc_leave(),
            '\x1b' => return self.cmd_quit(),
            '1'..='9' => self.columns = (c as u8 - b'0') as usize,
            '.' => {
                self.date_kind = (self.date_kind + 1) % 3;
                self.set_info(format!("日付表示: {}", DATE_LABEL[self.date_kind as usize]));
            }
            '?' => self.show_help(),
            '<' => self.set_cursor(0),
            '>' => self.set_cursor(isize::MAX),
            _ => match c.to_ascii_lowercase() {
                'a' => self.cmd_attr(),
                'b' => self.cmd_background(),
                'c' if self.arc.is_some() => self.start_arc_extract(),
                'c' => self.start_dest_input(JobKind::Copy),
                'd' => self.cmd_delete(),
                'e' => self.cmd_editor(),
                'f' => {
                    let m = self.mask.clone();
                    let edit = LineEdit::new(&m, self.hist(Hist::Mask)).selected();
                    self.modal = Some(Modal::Input {
                        title: "検索表示".into(),
                        hint: "表示するファイル名（ワイルドカード可, 例 *.txt;*.md / 空で全表示）:".into(),
                        edit,
                        purpose: InputPurpose::Mask,
                        hist: Hist::Mask,
                    });
                }
                'g' => self.not_yet("大文字小文字切替"),
                'h' => self.open_input("コマンドライン実行", "コマンドライン（空でコマンドプロンプトを開く）:", "", InputPurpose::Command, Hist::Command),
                'i' => self.show_info(),
                'j' => self.cmd_drive_menu(),
                'k' => self.open_input("ディレクトリ作成", "作成するディレクトリ名:", "", InputPurpose::Mkdir, Hist::Name),
                'l' => {
                    let drives: String = fsutil::drives().iter().map(|d| format!("{}: ", d)).collect();
                    let init = disp_path(&self.cwd);
                    let edit = LineEdit::new(&init, self.hist(Hist::Dir)).selected();
                    self.modal = Some(Modal::Input {
                        title: "ドライブ変更".into(),
                        hint: format!("ドライブまたはパス (ドライブ: {})", drives.trim()),
                        edit,
                        purpose: InputPurpose::ChangeDir,
                        hist: Hist::Dir,
                    });
                }
                'm' => self.start_dest_input(JobKind::Move),
                'n' => self.open_input("新しいファイル", "作成するファイル名（中身は空）:", "", InputPurpose::NewFile, Hist::Name),
                'o' => self.cmd_explorer(),
                'p' => self.start_pack(),
                'q' if self.cfg.q_key == "quick" => self.cmd_quick(),
                'q' => return self.cmd_quit(),
                'r' => self.cmd_rename(),
                's' => {
                    let keys = [SortKey::Name, SortKey::Ext, SortKey::Size, SortKey::Date, SortKey::None];
                    let mut items: Vec<MenuItem> = keys
                        .iter()
                        .zip(['N', 'E', 'S', 'T', 'U'])
                        .map(|(k, ch)| MenuItem { key: ch, label: format!("{}順", k.label()) })
                        .collect();
                    items.push(MenuItem { key: 'R', label: format!("逆順 [{}]", if self.reverse { "ON" } else { "OFF" }) });
                    let sel = keys.iter().position(|k| *k == self.sort).unwrap_or(0);
                    self.modal = Some(Modal::Menu { title: "ソート".into(), items, sel, purpose: MenuPurpose::Sort });
                }
                't' => self.not_yet("ツリー表示"),
                'u' if self.arc.is_some() => self.start_arc_extract(),
                'u' => self.start_unpack(),
                'v' => self.cmd_view(),
                'w' => self.not_yet("再配置書込"),
                'x' => {
                    let init = match self.cur() {
                        Some(e) if !e.is_parent => {
                            if e.disp.contains(' ') { format!("\"{}\" ", e.disp) } else { format!("{} ", e.disp) }
                        }
                        _ => String::new(),
                    };
                    self.open_input("引数付きコマンドライン実行", "実行するファイルと引数:", &init, InputPurpose::Exec, Hist::Exec);
                }
                'z' => self.cmd_assoc(),
                _ => {}
            },
        }
        Outcome::None
    }

    // ------------------------------------------------------------ commands

    /// B: 背景画像の表示・非表示（設定 bg_image が空なら設定のしかたを知らせる）
    fn cmd_background(&mut self) {
        if self.cfg.bg_image.trim().is_empty() {
            self.set_info("背景画像は設定 bg_image で指定します（Alt+F5 で設定ファイルを開けます）".into());
            return;
        }
        self.cfg.bg_show = !self.cfg.bg_show;
        self.set_info(if self.cfg.bg_show {
            format!("背景画像を表示します（{}。Shift+B で表示方法を切り替え）", crate::background::Mode::from_str(&self.cfg.bg_mode).label())
        } else {
            "背景画像を消しました（B でまた表示）".into()
        });
    }

    /// Shift+B: 背景画像の表示方法を切り替える（タイル → 中央 → いっぱい）。消していれば表示する
    fn cmd_bg_mode(&mut self) {
        if self.cfg.bg_image.trim().is_empty() {
            return self.cmd_background();
        }
        let m = crate::background::Mode::from_str(&self.cfg.bg_mode).next();
        self.cfg.bg_mode = m.as_str().into();
        self.cfg.bg_show = true;
        self.set_info(format!("背景画像：{}（Shift+B で切り替え）", m.label()));
    }

    fn not_yet(&mut self, what: &str) {
        self.set_error(format!("{} は未実装です", what));
    }

    fn launch(&mut self, file: &str, params: Option<&str>) {
        if let Err(e) = crate::shell_execute(self.hwnd, None, file, params, &self.cwd) {
            self.set_error(format!("{}: {}", file, e));
        }
    }

    fn cmd_quit(&mut self) -> Outcome {
        if self.cfg.confirm_quit {
            self.modal = Some(Modal::Confirm {
                title: "終了".into(),
                lines: vec!["fdmodoki を終了しますか？".into()],
                purpose: ConfirmPurpose::Quit,
                yes: true,
            });
            Outcome::None
        } else {
            Outcome::Quit
        }
    }

    /// Ctrl+Home: ホームディレクトリへ（設定が無ければルートへ）
    fn cmd_home(&mut self) {
        if self.cfg.home_dir.trim().is_empty() {
            return self.cmd_root();
        }
        let p = fsutil::resolve(&self.cwd, self.cfg.home_dir.trim());
        self.go(p, None);
    }

    /// Q（設定 q_key=quick）: クイックアクセス。登録したディレクトリをキー 1 つで開く
    fn cmd_quick(&mut self) {
        let mut items: Vec<MenuItem> =
            self.cfg.quick.iter().map(|(k, v)| MenuItem { key: *k, label: v.clone() }).collect();
        // キーなしの登録は後ろに（カーソルを合わせて Enter）
        items.extend(self.cfg.quick_dirs.iter().map(|d| MenuItem { key: NO_KEY, label: d.clone() }));
        items.push(MenuItem { key: ADD_KEY, label: "今のディレクトリを登録（Ins）".into() });
        // 今いるディレクトリの項目にカーソル
        let here = disp_path(&self.cwd);
        let sel = items.iter().position(|i| i.label.eq_ignore_ascii_case(&here)).unwrap_or(0);
        self.modal = Some(Modal::Menu {
            title: "クイックアクセス（Ins:登録 Del:削除）".into(),
            items,
            sel,
            purpose: MenuPurpose::Quick,
        });
    }

    // ---- 外部コマンド（Alt のメニュー）

    /// Alt を押した。メニューを開く（開いていれば閉じる）。使えないとき（ビューアや入力中など）は false
    pub fn on_alt(&mut self) -> bool {
        if self.close_ext_menu() {
            return true;
        }
        if !self.ext_ready() {
            return false;
        }
        self.status = None;
        self.open_ext_menu(self.ext_sel);
        true
    }

    /// Alt を押したまま英字を押した
    pub fn on_alt_letter(&mut self, c: char, shift: bool) {
        if self.ext_ready() {
            self.status = None;
            self.ext_run((1 + shift as u8, c));
        }
    }

    /// 開いていれば閉じて true
    pub fn close_ext_menu(&mut self) -> bool {
        let open = matches!(self.modal, Some(Modal::Ext { .. }));
        if open {
            self.modal = None;
        }
        open
    }

    fn ext_ready(&self) -> bool {
        self.viewer.is_none() && self.image.is_none() && self.job.is_none() && matches!(self.modal, None | Some(Modal::Ext { .. }))
    }

    fn open_ext_menu(&mut self, sel: usize) {
        for (_, cmd) in self.cfg.ext.values() {
            if !self.ext_icons.contains_key(cmd) {
                let icon = extcmd::icon_file(cmd, &self.cwd).map_or(0, |p| crate::file_icon(&p));
                self.ext_icons.insert(cmd.clone(), icon);
            }
        }
        self.ext_sel = sel;
        self.modal = Some(Modal::Ext { sel });
    }

    /// メニューを開いているときのキー（Alt は離している）
    fn ext_vk(&mut self, sel: usize, vk: u16, shift: bool) {
        let key = (1 + shift as u8, (b'A' + sel as u8) as char);
        let has = self.cfg.ext.contains_key(&key);
        match vk {
            VK_UP => self.open_ext_menu((sel + 25) % 26),
            VK_DOWN => self.open_ext_menu((sel + 1) % 26),
            VK_LEFT | VK_RIGHT => self.open_ext_menu((sel + 13) % 26),
            VK_ESCAPE => self.modal = None,
            VK_RETURN if has => self.ext_run(key),
            VK_RETURN | VK_INSERT => {
                let (name, cmd) = self.cfg.ext.get(&key).cloned().unwrap_or_default();
                self.ext_input_name(key, &name, cmd);
            }
            VK_DELETE if has => {
                self.modal = Some(Modal::Confirm {
                    title: "確認".into(),
                    lines: vec![format!("外部コマンド {}「{}」の登録を消しますか？", ext_label(key), self.cfg.ext[&key].0)],
                    purpose: ConfirmPurpose::ExtDelete(key),
                    yes: false,
                });
            }
            0x41..=0x5A => self.ext_run((key.0, vk as u8 as char)),
            _ => {}
        }
    }

    fn ext_input_name(&mut self, key: ExtKey, init: &str, cmd: String) {
        self.modal = Some(Modal::Input {
            title: format!("外部コマンド {} の登録", ext_label(key)),
            hint: "メニューに表示する名前:".into(),
            edit: LineEdit::new(init, vec![]),
            purpose: InputPurpose::ExtName { key, cmd },
            hist: Hist::Name,
        });
    }

    fn ext_input_command(&mut self, key: ExtKey, name: String, init: &str) {
        self.modal = Some(Modal::Input {
            title: format!("外部コマンド {}「{}」の登録", ext_label(key), name),
            hint: "コマンド（例 C:\\tool\\x.exe $T $R。$ の意味は ? のヘルプに）:".into(),
            edit: LineEdit::new(init, vec![]),
            purpose: InputPurpose::ExtCommand { key, name },
            hist: Hist::ExtCommand,
        });
    }

    /// 登録したコマンドを実行する。登録が無ければメニューでその英字を選ぶ
    fn ext_run(&mut self, key: ExtKey) {
        let sel = (key.1 as u8 - b'A') as usize;
        let Some((name, cmd)) = self.cfg.ext.get(&key).cloned() else {
            self.set_info(format!("外部コマンド {} は登録されていません（Ins で登録）", ext_label(key)));
            return self.open_ext_menu(sel);
        };
        self.ext_sel = sel;
        self.modal = None;
        if extcmd::uses_files(&cmd) && self.arc_blocked() {
            return;
        }
        if extcmd::asks(&cmd) {
            let hint = format!("追加するオプション（空のまま Enter で、そのまま実行）: {}", cmd);
            self.open_input(&name, &hint, "", InputPurpose::ExtArg { name: name.clone(), cmd }, Hist::ExtArg);
        } else {
            self.ext_exec(name, &cmd);
        }
    }

    fn ext_exec(&mut self, name: String, cmd: &str) {
        if extcmd::uses_files(cmd) && self.arc_blocked() {
            return;
        }
        let item = |e: &Entry| extcmd::Item { name: e.name.to_string_lossy().into_owned(), is_dir: e.is_dir };
        let mut targets: Vec<_> = self.entries.iter().filter(|e| self.marks.contains(&e.name)).map(item).collect();
        if targets.is_empty() {
            targets.extend(self.cur().filter(|e| !e.is_parent).map(item));
        }
        let ctx = extcmd::Ctx { cwd: self.cwd.clone(), cur: self.cur().map(item), targets };
        match extcmd::plan(cmd, &ctx) {
            Err(e) => self.set_error(format!("{}: {}", name, e)),
            Ok(plan) if plan.runs.len() > EXT_MANY => {
                self.modal = Some(Modal::Confirm {
                    title: "確認".into(),
                    lines: vec![format!("「{}」を {} 回起動します。よろしいですか？", name, plan.runs.len())],
                    purpose: ConfirmPurpose::ExtRun { name, plan },
                    yes: false,
                })
            }
            Ok(plan) => self.ext_launch(name, plan),
        }
    }

    fn ext_launch(&mut self, name: String, plan: extcmd::Plan) {
        let n = plan.runs.len();
        for (i, r) in plan.runs.iter().enumerate() {
            #[cfg(test)]
            let res: Result<(), String> = {
                self.ext_log.push((r.prog.clone(), r.args.clone(), plan.keep));
                Ok(())
            };
            #[cfg(not(test))]
            let res = crate::run_external(self.hwnd, &r.prog, &r.args, &self.cwd, plan.keep);
            if let Err(e) = res {
                let at = if n > 1 { format!("（{} 回のうち {} 回目）", n, i + 1) } else { String::new() };
                return self.set_error(format!("{}{}: {}: {}", name, at, r.prog, e));
            }
            // X の ↑ で呼び出して、もう一度実行できる形で
            let prog = if r.prog.contains([' ', '\t']) { format!("\"{}\"", r.prog) } else { r.prog.clone() };
            self.remember_exec(&format!("{} {}", prog, r.args));
        }
        let times = if n > 1 { format!("（{} 回）", n) } else { String::new() };
        let dropped = if plan.dropped > 0 {
            format!("　$T は 10 個までなので、残りの {} 個は渡していません（$TA なら全部）", plan.dropped)
        } else {
            String::new()
        };
        self.set_info(format!("{} を実行しました{}{}", name, times, dropped));
    }

    /// 設定を変えてすぐ保存する（外で書き換えられていれば、先に読み直してから変える）
    fn update_cfg(&mut self, f: impl FnOnce(&mut Config)) {
        self.reload_config_if_changed();
        f(&mut self.cfg);
        self.save_config();
    }

    fn cmd_root(&mut self) {
        let root: PathBuf = fsutil::normalize(&self.cwd).ancestors().last().map(|p| p.to_path_buf()).unwrap_or_default();
        let sel = self.cwd.iter().nth(2).map(|s| s.to_os_string());
        self.go(root, sel);
    }

    fn cmd_refresh(&mut self) {
        self.reload();
        self.set_info("最新の情報に更新しました".into());
    }

    fn toggle_mark(&mut self, idx: usize) {
        if let Some(e) = self.entries.get(idx) {
            if !e.is_parent {
                let name = e.name.clone();
                if !self.marks.remove(&name) {
                    self.marks.insert(name);
                }
            }
        }
    }

    /// Space: マークして次へ
    fn cmd_mark_next(&mut self) {
        self.toggle_mark(self.cursor);
        self.set_cursor(self.cursor as isize + 1);
    }

    /// Tab: カーソルを動かさずにマーク
    fn cmd_mark_here(&mut self) {
        self.toggle_mark(self.cursor);
    }

    /// Home: ファイル全部にマーク（ディレクトリはマークしない）
    fn cmd_mark_all(&mut self) {
        let names: Vec<OsString> = self.entries.iter().filter(|e| !e.is_dir).map(|e| e.name.clone()).collect();
        self.marks.extend(names);
    }

    /// Home: マークが無ければファイル全部にマーク、あれば（ディレクトリも含め）すべて解除
    fn cmd_home_mark(&mut self) {
        if self.marks.is_empty() {
            self.cmd_mark_all();
        } else {
            self.marks.clear();
        }
    }

    /// End: マークが無ければディレクトリも含めて全部にマーク、あればディレクトリも含めて反転
    fn cmd_end_mark(&mut self) {
        let names: Vec<OsString> = self.entries.iter().filter(|e| !e.is_parent).map(|e| e.name.clone()).collect();
        if self.marks.is_empty() {
            self.marks.extend(names);
        } else {
            for n in names {
                if !self.marks.remove(&n) {
                    self.marks.insert(n);
                }
            }
        }
    }

    /// Shift+Home / Ctrl+Z / -: マークの有無を反転（ファイルのみ）
    fn cmd_mark_reverse(&mut self) {
        let names: Vec<OsString> = self.entries.iter().filter(|e| !e.is_dir).map(|e| e.name.clone()).collect();
        for n in names {
            if !self.marks.remove(&n) {
                self.marks.insert(n);
            }
        }
    }

    /// Enter: ディレクトリなら入る。zip / lzh は中の一覧へ、画像は画像ビューアへ。音声・動画は再生。ファイルは閲覧（その他の書庫などは関連付けで開く）
    fn cmd_enter(&mut self) {
        let Some(e) = self.cur().cloned() else { return };
        if e.is_current() {
            self.cmd_refresh();
        } else if e.is_parent {
            self.go_parent();
        } else if let Some(a) = self.arc.as_mut() {
            if e.is_dir {
                a.dir.push(e.disp.clone());
                self.marks.clear();
                self.top = 0;
                self.arc_show(None, false);
            } else if is_image(&e.disp) {
                self.open_image();
            } else {
                self.arc_view(&e);
            }
        } else if e.is_dir {
            self.go(self.cwd.join(&e.name), None);
        } else if is_image(&e.disp) {
            self.open_image();
        } else if matches!(archive_format(&e.disp), Some(ArchiveFormat::Zip | ArchiveFormat::Lha | ArchiveFormat::Tar | ArchiveFormat::TarGz)) {
            self.enter_archive(&e.name);
        } else if let Some(k) = crate::media::kind(&e.disp).filter(|_| self.cfg.media_play) {
            self.play_media(k, &e);
        } else if open_kind(&e.disp) == OpenKind::Text {
            self.cmd_view();
        } else {
            self.cmd_assoc();
        }
    }

    /// 音声は裏で再生（同じファイルでもう一度 Enter なら停止）、動画は別ウィンドウで再生。
    /// 再生できなければ関連付けで開く
    fn play_media(&mut self, k: crate::media::Kind, e: &Entry) {
        use crate::media;
        let p = self.cwd.join(&e.name);
        let r = match k {
            media::Kind::Audio => {
                if media::audio_path().as_deref() == Some(p.as_path()) {
                    return self.stop_audio();
                }
                media::play_audio(&p, self.hwnd)
            }
            media::Kind::Video => media::open_video(&p, self.hwnd),
        };
        match r {
            Ok(()) if k == media::Kind::Audio => self.set_info(format!("♪ {} を再生しています（Esc かもう一度 Enter で停止）", e.disp)),
            Ok(()) => self.set_info(format!("{}{}（Space 一時停止  ←→ 10秒  Esc 閉じる）", e.disp, VIDEO_PLAYING)),
            Err(m) => self.media_fallback(&p, &m),
        }
    }

    fn stop_audio(&mut self) {
        if let Some(p) = crate::media::audio_path() {
            crate::media::stop_audio();
            let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            self.set_info(format!("{} の再生を止めました", name));
        }
    }

    /// MediaPlayer で再生できなかったので関連付けで開く
    fn media_fallback(&mut self, p: &Path, why: &str) {
        let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        self.shell_open(p, None);
        if !matches!(self.status, Some((_, true))) {
            self.set_info(format!("{}: 再生できないため関連付けで開きました（{}）", name, why));
        }
    }

    /// MediaPlayer からの知らせ（WM_MEDIA）。再描画が必要なら true
    pub fn on_media(&mut self) -> bool {
        match crate::media::poll() {
            Some(crate::media::Done::Changed) => {
                if matches!(&self.status, Some((s, false)) if s.starts_with('♪')) {
                    self.status = None;
                }
                true
            }
            Some(crate::media::Done::VideoClosed) => {
                if matches!(&self.status, Some((s, false)) if s.contains(VIDEO_PLAYING)) {
                    self.status = None;
                }
                true
            }
            Some(crate::media::Done::Failed(p, m)) => {
                self.media_fallback(&p, &m);
                true
            }
            None => false,
        }
    }

    fn cmd_view(&mut self) {
        let Some(e) = self.cur().cloned() else { return };
        if e.is_dir {
            return;
        }
        if self.arc.is_some() {
            return self.arc_view(&e);
        }
        let p = self.cwd.join(&e.name);
        let limit = self.view_limit();
        if e.size > limit {
            match self.cfg.view_large.as_str() {
                "ask" => {
                    let items = vec![
                        MenuItem { key: 'H', label: format!("先頭 {}MB だけ表示", self.cfg.view_limit_mb) },
                        MenuItem { key: 'E', label: "エディタで開く".into() },
                        MenuItem { key: 'Z', label: "関連付けで開く".into() },
                    ];
                    let title = format!("大きいファイル（{}）", crate::fsutil::human(e.size));
                    self.modal = Some(Modal::Menu { title, items, sel: 0, purpose: MenuPurpose::Large(p) });
                    return;
                }
                "editor" => return self.open_in_editor(&p),
                "assoc" => return self.shell_open(&p, None),
                _ => {}
            }
        }
        self.view_file(&p, &e.disp);
    }

    /// テキストビューアで読む上限（バイト）
    fn view_limit(&self) -> u64 {
        self.cfg.view_limit_mb.clamp(1, 2048) << 20
    }

    fn view_file(&mut self, p: &Path, disp: &str) {
        match Viewer::open(p, self.view_limit()) {
            Ok(v) => self.viewer = Some(v.wrapped(self.cfg.view_wrap).with_search_history(self.search_hist.clone())),
            Err(err) => self.set_error(format!("{}: {}", disp, err)),
        }
    }

    fn open_in_editor(&mut self, p: &Path) {
        let editor = self.cfg.editor.clone();
        let param = format!("\"{}\"", disp_path(p));
        if let Err(err) = crate::shell_execute(self.hwnd, None, &editor, Some(&param), &self.cwd) {
            self.set_error(format!("エディタ {} を起動できません: {}", editor, err));
        }
    }

    fn cmd_editor(&mut self) {
        if self.arc_blocked() {
            return;
        }
        let Some(e) = self.cur().cloned() else { return };
        if e.is_dir {
            return;
        }
        let p = self.cwd.join(&e.name);
        self.open_in_editor(&p);
    }

    /// Z / Shift+X: 関連付けで開く
    fn cmd_assoc(&mut self) {
        if self.arc_blocked() {
            return;
        }
        let Some(e) = self.cur().cloned() else { return };
        if e.is_current() {
            // "." は今のディレクトリを、".." は一つ上のディレクトリをエクスプローラで開く
            return self.cmd_explorer();
        }
        if e.is_parent {
            if let Some(p) = fsutil::parent_of(&self.cwd) {
                let d = format!("\"{}\"", disp_path(&p));
                self.launch("explorer.exe", Some(&d));
            }
            return;
        }
        let p = self.cwd.join(&e.name);
        self.shell_open(&p, None);
    }

    fn cmd_properties(&mut self) {
        if self.arc_blocked() {
            return;
        }
        let p = match self.cur() {
            Some(e) if !e.is_parent => self.cwd.join(&e.name),
            _ => self.cwd.clone(),
        };
        if let Err(e) = crate::shell_properties(self.hwnd, &disp_path(&p)) {
            self.set_error(e);
        }
    }

    fn cmd_explorer(&mut self) {
        let d = format!("\"{}\"", disp_path(&self.cwd));
        self.launch("explorer.exe", Some(&d));
    }

    /// Ctrl+F: Windows 標準のファイル検索（現在のディレクトリを対象）
    fn cmd_windows_search(&mut self) {
        if self.arc_blocked() {
            return;
        }
        let mut enc = String::new();
        for b in disp_path(&self.cwd).bytes() {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                enc.push(b as char);
            } else {
                enc.push_str(&format!("%{:02X}", b));
            }
        }
        let uri = format!("search-ms:crumb=location:{}", enc);
        if let Err(e) = crate::shell_execute(self.hwnd, Some("open"), &uri, None, &self.cwd) {
            self.set_error(format!("ファイル検索を開けません: {}", e));
        }
    }

    fn cmd_drive_menu(&mut self) {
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
            self.modal = Some(Modal::Menu { title: "ドライブ変更".into(), items, sel, purpose: MenuPurpose::Drive });
        }
    }

    /// 入力が "D:"（`letter_only` なら "d" / "D" も）だけのとき、そのドライブで今いる（最後にいた）ディレクトリ。
    /// まだ行っていないドライブはルート。ドライブが無ければ None（普通のパスとして扱う）
    fn drive_dir_of(&self, t: &str, letter_only: bool) -> Option<PathBuf> {
        let mut cs = t.chars();
        let d = cs.next()?.to_ascii_uppercase();
        let rest: String = cs.collect();
        if !d.is_ascii_alphabetic() || !(rest == ":" || (letter_only && rest.is_empty())) {
            return None;
        }
        if !fsutil::drives().contains(&d) {
            return None;
        }
        Some(self.drive_dirs.get(&d).cloned().unwrap_or_else(|| PathBuf::from(format!("{}:\\", d))))
    }

    /// Ctrl+1〜9: ドライブ A〜I へ直接移動
    fn cmd_drive(&mut self, d: char) {
        if !fsutil::drives().contains(&d) {
            self.set_error(format!("{}: ドライブがありません", d));
            return;
        }
        let p = self.drive_dirs.get(&d).cloned().unwrap_or_else(|| PathBuf::from(format!("{}:\\", d)));
        if self.chdir(&p, None).is_err() {
            self.go(PathBuf::from(format!("{}:\\", d)), None);
        }
    }

    fn hist_back(&mut self) {
        while let Some(p) = self.back.pop() {
            let from = self.cwd.clone();
            self.nav_hist = true;
            if self.chdir(&p, None).is_ok() {
                self.fwd.push(from);
                return;
            }
            self.nav_hist = false;
        }
        self.set_error("前のディレクトリがありません".into());
    }

    fn hist_fwd(&mut self) {
        while let Some(p) = self.fwd.pop() {
            let from = self.cwd.clone();
            self.nav_hist = true;
            if self.chdir(&p, None).is_ok() {
                self.back.push(from);
                return;
            }
            self.nav_hist = false;
        }
        self.set_error("次のディレクトリがありません".into());
    }

    /// D / F4: ファイル削除。ディレクトリはマークしたときだけ（カーソル位置のディレクトリは Shift+D）
    fn cmd_delete(&mut self) {
        if self.arc_blocked() {
            return;
        }
        if self.marks.is_empty() {
            match self.cur() {
                Some(e) if e.is_parent => return,
                Some(e) if e.is_dir => {
                    self.set_error("ディレクトリの削除は Shift+D（または Shift+F4）です".into());
                    return;
                }
                _ => {}
            }
        }
        self.confirm_delete(self.targets(), "削除");
    }

    /// Shift+D / Shift+F4: ディレクトリ削除
    fn cmd_rmdir(&mut self) {
        if self.arc_blocked() {
            return;
        }
        let t =if self.marks.is_empty() {
            match self.cur() {
                Some(e) if e.is_dir && !e.is_parent => vec![self.cwd.join(&e.name)],
                Some(e) if !e.is_parent => {
                    self.set_error(format!("{} はディレクトリではありません", e.disp));
                    return;
                }
                _ => return,
            }
        } else {
            self.targets()
        };
        self.confirm_delete(t, "ディレクトリ削除");
    }

    fn confirm_delete(&mut self, t: Vec<PathBuf>, title: &str) {
        if t.is_empty() {
            return;
        }
        // ネットワーク上のものや、ごみ箱の無いドライブ（LMDisk の RAM ディスクなど）のものは
        // ごみ箱が使えないので完全に削除する
        let remote = self.cfg.delete_recycle && t.iter().any(|p| fsutil::is_remote(p));
        let mut bins = fsutil::RecycleBins::default();
        let no_bin = if self.cfg.delete_recycle { bins.missing(&t) } else { Vec::new() };
        // 完全に削除するもの。ごみ箱へ移すものは、あとでごみ箱が使えないと分かっても完全には消さない
        let permanent: Vec<PathBuf> =
            if self.cfg.delete_recycle { t.iter().filter(|p| !bins.has(p)).cloned().collect() } else { t.clone() };
        let recycle = permanent.is_empty();
        let head = if recycle {
            format!("次の {} 項目をごみ箱へ移します", t.len())
        } else {
            format!("次の {} 項目を完全に削除します（ごみ箱には入らず、元に戻せません）", t.len())
        };
        let mut lines = Vec::new();
        if remote {
            lines.push("ネットワークドライブのためごみ箱に移動できません".into());
        }
        if !no_bin.is_empty() {
            let roots: Vec<&str> = no_bin.iter().map(|r| r.strip_prefix(r"\\?\").unwrap_or(r)).collect();
            lines.push(format!("{} にはごみ箱が無いためごみ箱に移動できません", roots.join(" ")));
        }
        lines.push(head);
        lines.push(String::new());
        for p in t.iter().take(8) {
            let dir = if p.is_dir() { "\\ （中身もすべて）" } else { "" };
            lines.push(format!("  {}{}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), dir));
        }
        if t.len() > 8 {
            lines.push(format!("  … ほか {} 項目", t.len() - 8));
        }
        lines.push(String::new());
        lines.push("よろしいですか？".into());
        // 完全に消すときは元に戻せないので、既定は「いいえ」。ごみ箱へ移すときは「はい」
        self.modal = Some(Modal::Confirm { title: title.into(), lines, purpose: ConfirmPurpose::Delete { targets: t, permanent }, yes: recycle });
    }

    /// R / F5: 名前変更。マークしてあれば順に連続して変更する
    fn cmd_rename(&mut self) {
        let marked: Vec<OsString> =
            self.entries.iter().filter(|e| !e.is_parent && self.marks.contains(&e.name)).map(|e| e.name.clone()).collect();
        if marked.is_empty() {
            match self.cur() {
                Some(e) if !e.is_parent => {
                    let n = e.name.clone();
                    self.open_rename(n);
                }
                _ => {}
            }
        } else {
            self.rename_queue = marked;
            self.rename_queue.reverse();
            self.next_rename();
        }
    }

    fn next_rename(&mut self) {
        if let Some(n) = self.rename_queue.pop() {
            self.open_rename(n);
        }
    }

    fn open_rename(&mut self, name: OsString) {
        let disp = self.entries.iter().find(|e| e.name == name).map(|e| e.disp.clone()).unwrap_or_else(|| name.to_string_lossy().to_string());
        let is_dir = self.entries.iter().find(|e| e.name == name).map(|e| e.is_dir).unwrap_or(false);
        if let Some(i) = self.entries.iter().position(|e| e.name == name) {
            self.cursor = i;
        }
        let pos = if is_dir {
            disp.chars().count()
        } else {
            disp.rfind('.').filter(|i| *i > 0).map(|i| disp[..i].chars().count()).unwrap_or(disp.chars().count())
        };
        let edit = LineEdit::new(&disp, self.hist(Hist::Name)).with_pos(pos);
        let rest = if self.rename_queue.is_empty() { String::new() } else { format!("（残り {}）", self.rename_queue.len()) };
        self.modal = Some(Modal::Input {
            title: format!("名前の変更{}", rest),
            hint: format!("{} →", disp),
            edit,
            purpose: InputPurpose::Rename(name),
            hist: Hist::Name,
        });
    }

    /// A / Shift+F1: 属性変更
    fn cmd_attr(&mut self) {
        let t = self.targets();
        if t.is_empty() {
            return;
        }
        let attrs: Vec<u32> = t
            .iter()
            .filter_map(|p| std::fs::symlink_metadata(p).ok().map(|m| std::os::windows::fs::MetadataExt::file_attributes(&m)))
            .collect();
        let multi = t.len() > 1;
        let mut state = [None; 4];
        for (i, bit) in ATTR_BITS.iter().enumerate() {
            let on = attrs.iter().filter(|a| *a & bit.0 != 0).count();
            state[i] = if on == attrs.len() && !attrs.is_empty() {
                Some(true)
            } else if on == 0 {
                Some(false)
            } else {
                None
            };
        }
        self.modal = Some(Modal::Attr { targets: t, state, multi, date: None });
    }

    fn apply_attr(&mut self, targets: Vec<PathBuf>, state: [Option<bool>; 4], date: Option<std::time::SystemTime>) {
        use windows_sys::Win32::Storage::FileSystem::SetFileAttributesW;
        // 変更できる属性だけを扱う（ディレクトリ属性などは変更しない）
        const SETTABLE: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x1000 | 0x2000;
        let mut errors = Vec::new();
        let mut changed = 0;
        for p in &targets {
            let a = match std::fs::symlink_metadata(p) {
                Ok(m) => std::os::windows::fs::MetadataExt::file_attributes(&m),
                Err(e) => {
                    errors.push(format!("{}: {}", disp_path(p), e));
                    continue;
                }
            };
            let mut done = false;
            // 更新日時（リンクはリンク自体の日時）。読込専用でも日時は変えられる
            if let Some(d) = date {
                use std::os::windows::fs::OpenOptionsExt;
                let r = std::fs::OpenOptions::new()
                    .access_mode(0x100) // FILE_WRITE_ATTRIBUTES
                    .share_mode(0x7)
                    .custom_flags(0x0200_0000 | 0x0020_0000) // BACKUP_SEMANTICS（ディレクトリ用）| OPEN_REPARSE_POINT
                    .open(p)
                    .and_then(|f| f.set_modified(d));
                match r {
                    Ok(()) => done = true,
                    Err(e) => errors.push(format!("{}: 日時を変更できません: {}", disp_path(p), e)),
                }
            }
            let mut n = a & SETTABLE;
            for (i, bit) in ATTR_BITS.iter().enumerate() {
                match state[i] {
                    Some(true) => n |= bit.0,
                    Some(false) => n &= !bit.0,
                    None => {}
                }
            }
            if n != a & SETTABLE {
                let w = fsutil::long_path_w(p);
                let v = if n == 0 { 0x80 } else { n };
                if unsafe { SetFileAttributesW(w.as_ptr(), v) } == 0 {
                    errors.push(format!("{}: {}", disp_path(p), std::io::Error::last_os_error()));
                } else {
                    done = true;
                }
            }
            if done {
                changed += 1;
            }
        }
        self.reload();
        if errors.is_empty() {
            self.set_info(format!("{} 項目の属性を変更しました", changed));
        } else {
            let mut lines = vec![format!("{} 項目を変更、{} 項目は失敗しました", changed, errors.len()), String::new()];
            lines.extend(errors);
            self.modal = Some(Modal::Message { title: "属性変更".into(), lines, top: 0, error: true });
        }
    }

    /// Shift+Ctrl+C: ファイル名に関する文字列をクリップボードへ
    fn cmd_clip_menu(&mut self) {
        if self.arc_blocked() {
            return;
        }
        // 各項目に、実際にコピーされる内容（複数なら 1 つ目と個数）を添える
        let n = self.targets().len();
        let mut items = Vec::new();
        let mut add = |key: char, label: &str, text: Option<String>| {
            let Some(text) = text else { return };
            let first = text.lines().next().unwrap_or("").to_string();
            let more = if n > 1 && !matches!(key, 'D' | 'V') { format!(" ほか {} 個", n - 1) } else { String::new() };
            let pad = " ".repeat(18usize.saturating_sub(str_width(label)));
            items.push(MenuItem { key, label: format!("{}{}{}{}", label, pad, truncate_left(&first, 60), more) });
        };
        add('N', "ファイル名", self.clip_text('N'));
        add('F', "フルパス", self.clip_text('F'));
        add('B', "拡張子なし", self.clip_text('B'));
        add('D', "ディレクトリ", self.clip_text('D'));
        // ネットワークドライブ上なら UNC（\\server\share\...）でも
        if !disp_path(&self.cwd).starts_with(r"\\") {
            add('U', "UNC パス", self.clip_text('U'));
            add('V', "UNC ディレクトリ", self.clip_text('V'));
        }
        self.modal = Some(Modal::Menu { title: "クリップボードへコピー".into(), items, sel: 0, purpose: MenuPurpose::Clip });
    }

    /// Shift+Ctrl+C でコピーする文字列。作れなければ None（UNC にできないなど）
    fn clip_text(&self, key: char) -> Option<String> {
        let targets = self.targets();
        let text = match key {
            'D' => disp_path(&self.cwd),
            'V' => fsutil::to_unc(&self.cwd)?,
            _ => {
                let mut out = Vec::new();
                for p in &targets {
                    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    out.push(match key {
                        'F' => disp_path(p),
                        'U' => fsutil::to_unc(p)?,
                        'B' => match name.rfind('.') {
                            Some(i) if i > 0 && !p.is_dir() => name[..i].to_string(),
                            _ => name,
                        },
                        _ => name,
                    });
                }
                out.join("\r\n")
            }
        };
        if text.is_empty() { None } else { Some(text) }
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
        // 初めは今のディレクトリ（前に使った行き先は ↑ で出す）
        let edit = LineEdit::new(&disp_path(&self.cwd), self.hist(Hist::Dest)).selected();
        let purpose = if kind == JobKind::Copy { InputPurpose::CopyDest } else { InputPurpose::MoveDest };
        self.modal = Some(Modal::Input {
            title: kind.label().into(),
            hint: format!("{} の{}先:", what, kind.label()),
            edit,
            purpose,
            hist: Hist::Dest,
        });
    }

    /// P: マークしたもの（なければカーソル位置）を ZIP / LHA に圧縮する（既定は前回作った形式）
    fn start_pack(&mut self) {
        let t = self.targets();
        if t.is_empty() {
            return;
        }
        let base = if t.len() == 1 {
            let name = t[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            match name.rfind('.') {
                Some(i) if i > 0 && !t[0].is_dir() => name[..i].to_string(),
                _ => name,
            }
        } else {
            self.cwd.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "archive".into())
        };
        let what = if t.len() == 1 { t[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default() } else { format!("{} 項目", t.len()) };
        let ext = self
            .hist(Hist::Name)
            .iter()
            .rev()
            .find_map(|h| crate::ops::pack_ext(h).map(str::to_string))
            .unwrap_or_else(|| "zip".into());
        let name = format!("{}.{}", base, ext);
        let pos = base.chars().count();
        let edit = LineEdit::new(&name, self.hist(Hist::Name)).with_pos(pos);
        self.modal = Some(Modal::Input {
            title: "圧縮".into(),
            hint: format!("{} を圧縮する書庫の名前（.zip / .lzh / .tar / .tar.gz。パスも可）:", what),
            edit,
            purpose: InputPurpose::PackName,
            hist: Hist::Name,
        });
    }

    /// 書庫の中で C / U: マークした項目（なければカーソル位置）を解凍する。
    /// 解凍先には今いる書庫の中のフォルダより下の部分だけを作る。
    fn start_arc_extract(&mut self) {
        let Some(a) = self.arc.as_ref() else { return };
        let mut names: Vec<&Entry> = self.entries.iter().filter(|e| !e.is_parent && self.marks.contains(&e.name)).collect();
        if names.is_empty() {
            match self.cur() {
                Some(e) if !e.is_parent => names.push(e),
                _ => return self.set_error("解凍する項目にカーソルを合わせるか、マークしてください".into()),
            }
        }
        let what = if names.len() == 1 { names[0].disp.clone() } else { format!("{} 項目", names.len()) };
        let picks: Vec<Vec<String>> = names
            .iter()
            .map(|e| {
                let mut p = a.dir.clone();
                p.push(e.disp.clone());
                p
            })
            .collect();
        let sel = UnpackSel { base: a.dir.clone(), picks };
        let archive = a.path.clone();
        // 初めは今のディレクトリ（前に使った行き先は ↑ で出す）
        let edit = LineEdit::new(&disp_path(&self.cwd), self.hist(Hist::Dest)).selected();
        self.modal = Some(Modal::Input {
            title: "解凍".into(),
            hint: format!("{} の解凍先:", what),
            edit,
            purpose: InputPurpose::ArcExtract(archive, sel),
            hist: Hist::Dest,
        });
    }

    /// U: カーソル位置の書庫を解凍する
    fn start_unpack(&mut self) {
        let Some(e) = self.cur() else { return };
        if e.is_dir || e.is_parent || archive_format(&e.name.to_string_lossy()).is_none() {
            self.set_error("解凍できる書庫（zip 7z rar lzh tar tgz cab iso など）にカーソルを合わせてください".to_string());
            return;
        }
        let archive = self.cwd.join(&e.name);
        let what = e.disp.clone();
        let edit = LineEdit::new(&disp_path(&self.cwd), self.hist(Hist::Dest)).selected();
        self.modal = Some(Modal::Input {
            title: "解凍".into(),
            hint: format!("{} の解凍先:", what),
            edit,
            purpose: InputPurpose::UnpackDest(archive),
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
        self.modal = Some(Modal::Message { title: format!("キー操作一覧（fdmodoki {}）", env!("CARGO_PKG_VERSION")), lines, top: 0, error: false });
    }

    // ------------------------------------------------------------ modal

    fn modal_char(&mut self, c: char) -> Outcome {
        let modal = self.modal.take().unwrap();
        match modal {
            Modal::Attr { targets, mut state, multi, date } => match c.to_ascii_lowercase() {
                'r' | 'h' | 's' | 'a' => {
                    let i = ATTR_BITS.iter().position(|b| b.1 == c.to_ascii_uppercase()).unwrap();
                    // 単独: ON⇔OFF / 複数: ON→OFF→そのまま→ON
                    state[i] = match (state[i], multi) {
                        (Some(true), _) => Some(false),
                        (Some(false), true) => None,
                        (Some(false), false) => Some(true),
                        (None, _) => Some(true),
                    };
                    self.modal = Some(Modal::Attr { targets, state, multi, date });
                }
                'd' | 't' => {
                    // 更新日時の入力へ（初期値は指定済みの日時、なければ 1 つ目の対象の今の更新日時）
                    let cur = date.or_else(|| std::fs::symlink_metadata(&targets[0]).ok().and_then(|m| m.modified().ok()));
                    let init = fsutil::fmt_time_long(cur).trim().to_string();
                    let edit = LineEdit::new(&init, vec![]);
                    self.modal = Some(Modal::Input {
                        title: "更新日時の変更".into(),
                        hint: "新しい更新日時（例 2024-01-02 03:04:05、空でそのまま）:".into(),
                        edit,
                        purpose: InputPurpose::AttrDate { targets, state, multi, prev: date },
                        hist: Hist::Name,
                    });
                }
                '\r' => self.apply_attr(targets, state, date),
                '\x1b' => {}
                _ => self.modal = Some(Modal::Attr { targets, state, multi, date }),
            },
            Modal::Input { title, hint, mut edit, purpose, hist } if c == '\t' => {
                self.complete_input(&mut edit, &purpose, false);
                self.modal = Some(Modal::Input { title, hint, edit, purpose, hist });
            }
            Modal::Input { title, hint, mut edit, purpose, hist } => match edit.key_char(c) {
                EditResult::None => self.modal = Some(Modal::Input { title, hint, edit, purpose, hist }),
                EditResult::Cancel => match purpose {
                    InputPurpose::Rename(_) => self.rename_queue.clear(),
                    // 日時の入力をやめたら属性変更の画面へ戻る
                    InputPurpose::AttrDate { targets, state, multi, prev } => {
                        self.modal = Some(Modal::Attr { targets, state, multi, date: prev })
                    }
                    InputPurpose::ExtName { .. } | InputPurpose::ExtCommand { .. } => self.open_ext_menu(self.ext_sel),
                    _ => {}
                },
                EditResult::Enter => {
                    let text = edit.text();
                    // コピー先は入力のままでは相対パスが解決されていないので、start_job で解決済みの行き先を入れる
                    if hist != Hist::Dest && !matches!(purpose, InputPurpose::AttrDate { .. } | InputPurpose::QuickAdd(_) | InputPurpose::ExtName { .. } | InputPurpose::ExtCommand { .. }) {
                        self.push_hist(hist, &text);
                    }
                    self.input_done(purpose, text);
                }
            },
            Modal::Confirm { title, lines, purpose, yes } => match c {
                'y' | 'Y' => return self.confirm_done(purpose),
                'n' | 'N' | '\x1b' => {}
                '\r' if yes => return self.confirm_done(purpose),
                '\r' => {}
                '\t' => self.modal = Some(Modal::Confirm { title, lines, purpose, yes: !yes }),
                _ => self.modal = Some(Modal::Confirm { title, lines, purpose, yes }),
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
            // キーはすべて on_vk で受け取る
            Modal::Ext { sel } => self.modal = Some(Modal::Ext { sel }),
            Modal::Message { title, lines, top, error } => {
                if !matches!(c, '\r' | '\x1b' | ' ' | 'q' | 'Q') {
                    self.modal = Some(Modal::Message { title, lines, top, error });
                }
            }
            Modal::Conflict { q, sel, btn } => {
                // Enter は選んでいるボタン。Y:OK A:以降全てOK C/Esc:キャンセル、決め方の文字で選ぶ
                let c = match c {
                    '\r' => ['Y', 'A', 'C'][btn.min(2)],
                    '\t' => {
                        self.modal = Some(Modal::Conflict { q, sel, btn: (btn + 1) % 3 });
                        return Outcome::None;
                    }
                    '\x1b' => 'C',
                    c => c.to_ascii_uppercase(),
                };
                match c {
                    'Y' | 'A' => self.conflict_done(q, sel, c == 'A'),
                    'C' => {
                        if let Some(j) = &self.job {
                            let _ = j.answer_tx.send(Answer::Abort);
                        }
                    }
                    c => {
                        let sel = match CONFLICT_OPTS.iter().position(|o| o.0 == c) {
                            Some(i) if conflict_ok(&q, i) => i,
                            _ => sel,
                        };
                        self.modal = Some(Modal::Conflict { q, sel, btn });
                    }
                }
            }
            Modal::RenameCopy { q, all, sel, mut edit, case } => match edit.key_char(c) {
                EditResult::None => self.modal = Some(Modal::RenameCopy { q, all, sel, edit, case }),
                // 上書き確認へ戻る
                EditResult::Cancel => self.modal = Some(Modal::Conflict { q, sel, btn: if all { 1 } else { 0 } }),
                EditResult::Enter => {
                    let orig = file_name_of(&q.dst);
                    match rename_rule(&edit.text(), &orig, case) {
                        Ok((rule, _)) => {
                            if let Some(j) = &self.job {
                                let _ = j.answer_tx.send(Answer::Rename { rule, all });
                            }
                        }
                        // 誤りは入力欄の下に出ているので、そのまま直してもらう
                        Err(_) => self.modal = Some(Modal::RenameCopy { q, all, sel, edit, case }),
                    }
                }
            },
        }        Outcome::None
    }

    /// 入力欄の Tab 補完。パスを入れる欄ではディレクトリ、コマンドラインではファイルも候補にする
    fn complete_input(&mut self, edit: &mut LineEdit, purpose: &InputPurpose, back: bool) {
        let Some((dirs_only, quote)) = completion_of(purpose) else { return };
        if !edit.complete(back, quote, |w| self.path_candidates(w, dirs_only)) {
            self.set_info("補完できる名前がありません".into());
        }
    }

    /// `word`（入力中のパス）に続けられる名前。ディレクトリには \ を付ける
    fn path_candidates(&self, word: &str, dirs_only: bool) -> Vec<String> {
        let (dir_part, prefix) = match word.rfind(['\\', '/']) {
            Some(i) => word.split_at(i + 1),
            None if word.len() >= 2 && word.as_bytes()[1] == b':' && word.is_char_boundary(2) => word.split_at(2),
            None => ("", word),
        };
        let base = if dir_part.is_empty() { self.cwd.clone() } else { fsutil::resolve(&self.cwd, dir_part) };
        let Ok(list) = fsutil::read_dir(&base, self.show_hidden, self.show_system) else { return Vec::new() };
        let pre = prefix.to_lowercase();
        let mut found: Vec<(bool, String)> = list
            .into_iter()
            .filter(|e| (e.is_dir || !dirs_only) && e.disp.to_lowercase().starts_with(&pre))
            .map(|e| (e.is_dir, e.disp))
            .collect();
        found.sort_by_key(|(_, n)| n.to_lowercase());
        // "D:" だけなら "D:\" に続ける
        let dir_part = if dir_part.len() == 2 && dir_part.ends_with(':') { format!("{}\\", dir_part) } else { dir_part.to_string() };
        found.into_iter().map(|(d, n)| format!("{}{}{}", dir_part, n, if d { "\\" } else { "" })).collect()
    }

    fn input_done(&mut self, purpose: InputPurpose, text: String) {
        match purpose {
            InputPurpose::PackName => {
                let mut name = text.trim().to_string();
                if name.is_empty() {
                    return;
                }
                match archive_format(&name) {
                    Some(ArchiveFormat::Zip | ArchiveFormat::Lha | ArchiveFormat::Tar | ArchiveFormat::TarGz) => {}
                    Some(ArchiveFormat::Other) => {
                        return self.set_error("作成できるのは ZIP・LHA（.lzh）・tar・tar.gz（.tgz）だけです".to_string())
                    }
                    None => name.push_str(".zip"),
                }
                let dest = fsutil::resolve(&self.cwd, &name);
                let sources = self.targets();
                match dest.parent().map(std::fs::metadata) {
                    Some(Ok(m)) if m.is_dir() => {}
                    _ => return self.set_error(format!("{}: 作成先のディレクトリがありません", disp_path(&dest))),
                }
                if dest.is_dir() {
                    return self.set_error(format!("{} はディレクトリです", disp_path(&dest)));
                }
                self.job = Some(Job::start(JobKind::Pack, sources, Some(dest)));
                crate::start_timer(self.hwnd);
            }
            InputPurpose::UnpackDest(archive) => {
                if text.trim().is_empty() {
                    return;
                }
                let dest = self.drive_dir_of(text.trim(), false).unwrap_or_else(|| fsutil::resolve(&self.cwd, &text));
                self.start_dest_job(JobKind::Unpack, vec![archive], dest, None);
            }
            InputPurpose::ArcExtract(archive, sel) => {
                if text.trim().is_empty() {
                    return;
                }
                let dest = self.drive_dir_of(text.trim(), false).unwrap_or_else(|| fsutil::resolve(&self.cwd, &text));
                self.start_dest_job(JobKind::Unpack, vec![archive], dest, Some(sel));
            }
            InputPurpose::CopyDest | InputPurpose::MoveDest => {
                let kind = if matches!(purpose, InputPurpose::CopyDest) { JobKind::Copy } else { JobKind::Move };
                if text.trim().is_empty() {
                    return;
                }
                // "D:" だけならそのドライブで今いる（最後にいた）ディレクトリへ
                let dest = self.drive_dir_of(text.trim(), false).unwrap_or_else(|| fsutil::resolve(&self.cwd, &text));
                let sources = self.targets();
                self.start_dest_job(kind, sources, dest, None);
            }
            InputPurpose::Rename(old) => {
                self.do_rename(old, text);
                self.next_rename();
            }
            InputPurpose::NewFile => {
                let name = text.trim();
                if name.is_empty() {
                    return;
                }
                let p = fsutil::resolve(&self.cwd, name);
                // 既存ファイルは上書きしない
                match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                    Ok(_) => {
                        let sel = if fsutil::parent_of(&p).as_deref() == Some(self.cwd.as_path()) {
                            p.file_name().map(|n| n.to_os_string())
                        } else {
                            None
                        };
                        let cwd = self.cwd.clone();
                        self.go(cwd, sel);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => self.set_error(format!("{} は既に存在します", name)),
                    Err(e) => self.set_error(format!("{}: {}", name, e)),
                }
            }
            InputPurpose::FindMark => {
                let m = text.trim().to_string();
                if m.is_empty() {
                    return;
                }
                let names: Vec<OsString> =
                    self.entries.iter().filter(|e| !e.is_dir && fsutil::mask_match(&m, &e.disp)).map(|e| e.name.clone()).collect();
                let n = names.len();
                self.marks.extend(names);
                self.set_info(format!("{} 個のファイルにマークしました ({})", n, m));
            }
            InputPurpose::Mkdir => {
                let name = text.trim();
                if name.is_empty() {
                    return;
                }
                let p = fsutil::resolve(&self.cwd, name);
                match std::fs::create_dir_all(&p) {
                    Ok(()) => {
                        // 作ったディレクトリへコピー・移動することが多いので、行き先の ↑ に出す
                        self.remember_dir(&fsutil::normalize(&p));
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
                // "D:" だけ（またはドライブ名の 1 文字 "d" / "D"）ならそのドライブで今いる場所へ
                let p = self.drive_dir_of(t, true).unwrap_or_else(|| fsutil::resolve(&self.cwd, t));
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
            InputPurpose::AttrDate { targets, state, multi, prev } => {
                let t = text.trim();
                let date = if t.is_empty() {
                    None
                } else {
                    match fsutil::parse_local_time(t) {
                        Some(d) => Some(d),
                        None => {
                            // 打ち直せるように入力へ戻す
                            self.set_error(format!("日時が正しくありません: {}（例 2024-01-02 03:04:05）", t));
                            let edit = LineEdit::new(t, vec![]);
                            self.modal = Some(Modal::Input {
                                title: "更新日時の変更".into(),
                                hint: "新しい更新日時（例 2024-01-02 03:04:05、空でそのまま）:".into(),
                                edit,
                                purpose: InputPurpose::AttrDate { targets, state, multi, prev },
                                hist: Hist::Name,
                            });
                            return;
                        }
                    }
                };
                self.modal = Some(Modal::Attr { targets, state, multi, date });
            }
            InputPurpose::QuickAdd(dir) => {
                let t = text.trim();
                let mut cs = t.chars();
                let d = disp_path(&dir);
                match (cs.next(), cs.next()) {
                    (None, _) => {
                        if self.cfg.quick.values().chain(&self.cfg.quick_dirs).any(|v| v.eq_ignore_ascii_case(&d)) {
                            self.set_info(format!("クイックアクセスに登録済みです: {}", d));
                        } else {
                            self.update_cfg(|c| c.quick_dirs.push(d.clone()));
                            self.set_info(format!("クイックアクセスに（キーなしで）登録しました: {}", d));
                        }
                    }
                    (Some(k), None) if k.is_ascii_alphanumeric() => {
                        let k = k.to_ascii_uppercase();
                        self.update_cfg(|c| {
                            // キーなしで登録してあったら、キー付きに移す
                            c.quick_dirs.retain(|v| !v.eq_ignore_ascii_case(&d));
                            c.quick.insert(k, d.clone());
                        });
                        self.set_info(format!("クイックアクセスの {} に登録しました: {}", k, d));
                    }
                    _ => self.set_error("キーは英数字 1 文字で指定してください".into()),
                }
            }
            InputPurpose::ExtName { key, cmd } => {
                let name = text.trim();
                if name.is_empty() || name.contains(',') {
                    self.set_error("名前を入れて下さい（, は使えません）".into());
                    return self.ext_input_name(key, name, cmd);
                }
                self.ext_input_command(key, name.to_string(), &cmd);
            }
            InputPurpose::ExtCommand { key, name } => {
                let cmd = text.trim().to_string();
                if cmd.is_empty() {
                    self.set_error("コマンドを入れて下さい（登録をやめるなら Esc）".into());
                    return self.ext_input_command(key, name, "");
                }
                self.update_cfg(|c| {
                    c.ext.insert(key, (name.clone(), cmd));
                });
                self.set_info(format!("外部コマンド {} に登録しました: {}", ext_label(key), name));
                self.open_ext_menu((key.1 as u8 - b'A') as usize);
            }
            InputPurpose::ExtArg { name, cmd } => self.ext_exec(name, &format!("{} {}", cmd, text.trim())),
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

        }
    }

    /// 上書き確認で OK / 以降全てOK を押した
    fn conflict_done(&mut self, q: Question, sel: usize, all: bool) {
        self.conflict_sel = sel;
        let res = match CONFLICT_OPTS[sel].0 {
            'U' => Resolution::IfNewer,
            'B' => Resolution::IfLarger,
            'S' => Resolution::IfSmaller,
            'O' => Resolution::Overwrite,
            'N' => Resolution::Skip,
            _ => {
                // 名前を変えてコピー：名前を入れてもらう（拡張子の前にカーソル）
                let name = file_name_of(&q.dst);
                let pos = name
                    .rfind('.')
                    .filter(|i| *i > 0 && !q.dir)
                    .map(|i| name[..i].chars().count())
                    .unwrap_or(name.chars().count());
                let edit = LineEdit::new(&name, vec![]).with_pos(pos);
                self.modal = Some(Modal::RenameCopy { q, all, sel, edit, case: 0 });
                return;
            }
        };
        if let Some(j) = &self.job {
            let _ = j.answer_tx.send(Answer::Resolve { res, all });
        }
    }

    fn do_rename(&mut self, old: OsString, text: String) {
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
                let was_marked = self.marks.remove(&old);
                let cwd = self.cwd.clone();
                self.go(cwd, Some(sel.clone()));
                // 連続変更中は変更後の名前でマークを残す
                if was_marked && !self.rename_queue.is_empty() {
                    self.marks.insert(sel);
                }
            }
            Err(e) => self.set_error(format!("{}: 名前を変更できません: {}", old.to_string_lossy(), e)),
        }
    }

    fn confirm_done(&mut self, purpose: ConfirmPurpose) -> Outcome {
        match purpose {
            ConfirmPurpose::Quit => return Outcome::Quit,
            ConfirmPurpose::Delete { targets, permanent } => {
                // 確認画面で決めたとおりにする。全部完全な削除なら初めから「削除」（完了の表示も「削除」）
                if permanent.len() == targets.len() {
                    self.start_job(JobKind::Delete, targets, None, None)
                } else {
                    crate::ops::RECYCLE_OWNER.store(self.hwnd, std::sync::atomic::Ordering::Relaxed);
                    self.job = Some(Job::start_recycle(targets, permanent));
                    crate::start_timer(self.hwnd);
                }
            }
            ConfirmPurpose::CreateDest { kind, sources, dest, sel } => match std::fs::create_dir_all(&dest) {
                Ok(()) => self.start_job(kind, sources, Some(dest), sel),
                Err(e) => self.set_error(format!("{}: {}", disp_path(&dest), e)),
            },
            ConfirmPurpose::ExtDelete(key) => {
                self.update_cfg(|c| {
                    c.ext.remove(&key);
                });
                self.set_info(format!("外部コマンド {} の登録を消しました", ext_label(key)));
                self.open_ext_menu(self.ext_sel);
            }
            ConfirmPurpose::ExtRun { name, plan } => self.ext_launch(name, plan),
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
                    'T' => self.sort = SortKey::Date,
                    'U' => self.sort = SortKey::None,
                    'R' => self.reverse = !self.reverse,
                    _ => {}
                }
                self.reload();
            }
            MenuPurpose::Clip => {
                let Some(text) = self.clip_text(item.key) else { return };
                match crate::set_clipboard_text(&text) {
                    Ok(()) => {
                        let n = text.lines().count();
                        let more = if n > 1 { format!(" ほか {} 個", n - 1) } else { String::new() };
                        self.set_info(format!("クリップボードへコピーしました: {}{}", text.lines().next().unwrap_or(""), more))
                    }
                    Err(e) => self.set_error(e),
                }
            }
            MenuPurpose::Quick => {
                if item.key == ADD_KEY {
                    // キーは空のままでも登録できる（一覧でカーソルを合わせて Enter で開く）
                    let free: String = ('A'..='Z').chain('0'..='9').filter(|k| !self.cfg.quick.contains_key(k)).take(3).collect();
                    let edit = LineEdit::new("", vec![]);
                    self.modal = Some(Modal::Input {
                        title: "クイックアクセスに登録".into(),
                        hint: format!(
                            "{} を登録するキー（英数字 1 文字。空いているのは {} など。空のまま Enter でキーなし）:",
                            disp_path(&self.cwd),
                            free
                        ),
                        edit,
                        purpose: InputPurpose::QuickAdd(self.cwd.clone()),
                        hist: Hist::Name,
                    });
                } else if item.key == NO_KEY {
                    let p = fsutil::resolve(&self.cwd, &item.label);
                    self.go(p, None);
                } else if let Some(dir) = self.cfg.quick.get(&item.key).cloned() {
                    let p = fsutil::resolve(&self.cwd, &dir);
                    self.go(p, None);
                }
            }
            MenuPurpose::Large(p) => {
                let disp = disp_path(&p);
                match item.key {
                    'H' => self.view_file(&p, &disp),
                    'E' => self.open_in_editor(&p),
                    'Z' => self.shell_open(&p, None),
                    _ => {}
                }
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

    /// コピー・移動・解凍：コピー先ディレクトリを確かめて開始（無ければ作成を確認）
    fn start_dest_job(&mut self, kind: JobKind, sources: Vec<PathBuf>, dest: PathBuf, sel: Option<UnpackSel>) {
        match std::fs::metadata(&dest) {
            Ok(m) if m.is_dir() => self.start_job(kind, sources, Some(dest), sel),
            Ok(_) => self.set_error(format!("{} はディレクトリではありません", disp_path(&dest))),
            // 「存在しない」と確定できたときだけ作成を提案する
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => self.set_error(format!("{}: 確認できません: {}", disp_path(&dest), e)),
            Err(_) => {
                self.modal = Some(Modal::Confirm {
                    title: "確認".into(),
                    lines: vec![
                        format!("{} はありません。", disp_path(&dest)),
                        "作成して続行しますか？".into(),
                    ],
                    purpose: ConfirmPurpose::CreateDest { kind, sources, dest, sel },
                    yes: true,
                });
            }
        }
    }

    fn start_job(&mut self, kind: JobKind, sources: Vec<PathBuf>, dest: Option<PathBuf>, sel: Option<UnpackSel>) {
        if sources.is_empty() {
            return;
        }
        if let Some(d) = &dest {
            self.push_hist(Hist::Dest, &disp_path(d));
        }
        crate::ops::RECYCLE_OWNER.store(self.hwnd, std::sync::atomic::Ordering::Relaxed);
        self.job = Some(Job::start_opts(kind, sources, dest, sel, self.cfg.ask_same_dir));
        crate::start_timer(self.hwnd);
    }

    // ------------------------------------------------------------ mouse

    pub fn on_click(&mut self, col: usize, row: usize, double: bool, right: bool) {
        // テキストビューア：左ボタンで文字列の選択を始める（Ctrl+C でコピー）
        if let Some(v) = self.viewer.as_mut() {
            if !right {
                v.mouse_down(col, row);
            }
            return;
        }
        if self.viewer.is_some() || self.image.is_some() || self.modal.is_some() || self.job.is_some() {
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

    /// 左ボタンを押したまま動かした（テキストビューアの選択）
    /// 描き直しが要れば true
    pub fn on_drag(&mut self, col: usize, row: usize) -> bool {
        match self.viewer.as_mut() {
            Some(v) => {
                v.mouse_drag(col, row);
                true
            }
            None => false,
        }
    }

    pub fn on_button_up(&mut self) {
        if let Some(v) = self.viewer.as_mut() {
            v.mouse_up();
        }
    }

    pub fn on_wheel(&mut self, lines: isize) {
        if self.image.is_some() {
            self.image_step(if lines > 0 { 1 } else { -1 });
            return;
        }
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
        // 一覧の色は設定から（Alt+F5 で書き換えたらすぐ変わる）
        for (a, c) in [
            (attr::DIR, self.cfg.color_dir),
            (attr::FILE, self.cfg.color_file),
            (attr::EXEC, self.cfg.color_exec),
            (attr::VIEW, self.cfg.color_view),
            (attr::ATTR_S, self.cfg.color_system),
            (attr::ATTR_H, self.cfg.color_hidden),
            (attr::ATTR_R, self.cfg.color_readonly),
        ] {
            crate::grid::set_fg(a, c);
        }
        if self.image.is_some() {
            self.draw_image(g);
            return;
        }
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

    /// 右上の時計（設定 clock の書式。空なら表示しない）
    fn clock_text(&self) -> String {
        match fsutil::local_time(std::time::SystemTime::now()) {
            Some(t) if !self.cfg.clock.trim().is_empty() => format_clock(self.cfg.clock.trim(), &t),
            _ => String::new(),
        }
    }

    /// タイマーから毎秒呼ばれる。時計の表示が変わったら true（描き直す）
    pub fn clock_tick(&mut self) -> bool {
        let now = self.clock_text();
        if now == self.clock_shown {
            return false;
        }
        self.clock_shown = now;
        // 一覧・ファイル一覧以外（ビューアなど）では時計を出していない
        self.viewer.is_none() && self.image.is_none()
    }

    fn draw_header(&self, g: &mut Grid) {
        let cols = g.cols;
        g.fill(0, 0, cols, ' ', attr::HEADER);
        let mut right = String::new();
        if self.arc.is_some() {
            right.push_str("[書庫・読むだけ] ");
        }
        if let Some(p) = crate::media::audio_path() {
            let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            right.push_str(&format!("♪{} ", truncate(&name, 24)));
        }
        if !self.mask.is_empty() {
            right.push_str(&format!("[{}] ", self.mask));
        }
        if self.date_kind != 0 {
            right.push_str(&format!("{} ", DATE_LABEL[self.date_kind as usize]));
        }
        right.push_str(&format!("{}{} ", self.sort.label(), if self.reverse { "↓" } else { "↑" }));
        let clock = self.clock_text();
        if !clock.is_empty() {
            right.push_str(&format!("{} ", clock));
        }
        let rw = str_width(&right).min(cols / 2);
        let path = format!(" {}", self.place());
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
        // スクロールはページ単位。右下から ↓ で次のページの左上へ、左上から ↑ で前のページの右下へ
        // （列ごとにずらすと、次の 1 件が右の列の上に出て、表示順に進んだように見えない）
        if self.cursor < self.top {
            let back = (self.top - self.cursor).div_ceil(page) * page;
            self.top = self.top.saturating_sub(back);
        }
        if self.cursor >= self.top + page {
            self.top += (self.cursor - self.top) / page * page;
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
        // 属性の色は S、H、R の順に優先
        let own = if e.attrs & fsutil::ATTR_SYSTEM != 0 {
            attr::ATTR_S
        } else if e.attrs & fsutil::ATTR_HIDDEN != 0 {
            attr::ATTR_H
        } else if e.attrs & fsutil::ATTR_READONLY != 0 {
            attr::ATTR_R
        } else if e.is_link {
            attr::LINK
        } else if e.is_dir {
            attr::DIR
        } else if e.is_exec() {
            attr::EXEC
        } else {
            attr::FILE
        };
        // マークしたものは WinFD のように色を変えず、先頭の * で示す。
        // ただし普通のファイルの色（灰）のままでは分かりにくいので、普通のファイルだけマークの色にする
        let mark_color = marked && own == attr::FILE;
        let base = if mark_color { attr::MARKED } else { own };
        // カーソルはその行の色（ファイル・ディレクトリ・属性などの設定色）の反転。マークの色にしたファイルはマークのカーソル色
        let a = if is_cur { if mark_color { attr::CURSOR_MARKED } else { base | attr::REVERSE } } else { base };
        let inner = w.saturating_sub(if x + w < g.cols { 1 } else { 0 });
        g.fill(x, y, inner, ' ', a);
        let mark = if marked { "*" } else { " " };
        g.put(x, y, mark, a, 1);
        let avail = inner.saturating_sub(1);
        // フィールド構成は列幅で決める。右端の列は割り切れない余りの分だけ広いことがあるが、
        // 表示の形は全部の列でそろえる（余りは名前の欄に回す）
        let tier = if self.columns > 1 { avail.min(self.col_w.saturating_sub(2)) } else { avail };
        let size_str = |sw: usize| -> String {
            if e.is_current() {
                "<CUR>".into()
            } else if e.is_parent {
                "<UP>".into()
            } else if e.is_link && e.is_dir {
                "<LINK>".into()
            } else if e.is_dir {
                "<DIR>".into()
            } else {
                fsutil::size_fit(e.size, sw)
            }
        };
        let (name_w, tail): (usize, String) = if tier >= 60 {
            let s = format!(" {:>14} {} {}", size_str(14), fsutil::fmt_time_mid(self.etime(e)), fsutil::fmt_attrs(e.attrs));
            (avail - str_width(&s), s)
        } else if tier >= 42 {
            let s = format!(" {:>11} {}", size_str(11), fsutil::fmt_time_short(self.etime(e)));
            (avail - str_width(&s), s)
        } else if tier >= 22 {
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
        self.draw_fkeys(g, g.rows - 2);
        // 最下行はステータス（メッセージが無ければカーソル位置の情報）
        let y = g.rows - 1;
        g.fill(0, y, cols, ' ', attr::INFO);
        if let Some((s, err)) = &self.status {
            g.put(0, y, &format!(" {}", s), if *err { attr::ERROR } else { attr::INFO }, cols);
        } else if let Some(e) = self.cur() {
            if !e.is_parent {
                let info = if e.is_dir {
                    format!("  <DIR>  {}{}  {}", DATE_TAG[self.date_kind as usize], fsutil::fmt_time_long(self.etime(e)), fsutil::fmt_attrs(e.attrs))
                } else {
                    format!("  {} バイト  {}{}  {}", fsutil::commas(e.size), DATE_TAG[self.date_kind as usize], fsutil::fmt_time_long(self.etime(e)), fsutil::fmt_attrs(e.attrs))
                };
                let iw = str_width(&info);
                let nw = cols.saturating_sub(iw + 1);
                g.put(1, y, &truncate(&e.disp, nw), attr::INFO, nw);
                g.put(cols.saturating_sub(iw), y, &info, attr::INFO, iw);
            }
        }
    }

    /// ファンクションキー欄（WinFD と同じく F1〜F12 を 4 つずつ 3 組。Shift を押している間は Shift+F1〜F12）
    fn draw_fkeys(&self, g: &mut Grid, y: usize) {
        let cols = g.cols;
        g.fill(0, y, cols, ' ', attr::NORMAL);
        let keys = if self.shift_down { &SHIFT_FKEYS } else { &FKEYS };
        let x0 = cols.saturating_sub(FKEY_BAR_WIDTH) / 2;
        for (i, (label, key)) in keys.iter().enumerate() {
            let x = x0 + fkey_x(i);
            if x >= cols {
                break;
            }
            let w = FKEY_W.min(cols - x);
            g.fill(x, y, w, ' ', attr::FKEY);
            g.put(x, y, label, attr::FKEY, w);
            // Q は設定 q_key=quick ならクイックアクセスなので、Shift+F11（終了）の Q は強調しない
            let key = if self.shift_down && i == 10 && self.cfg.q_key == "quick" { None } else { *key };
            if let Some(k) = key.filter(|&k| k < w) {
                g.put(x + k, y, &label[k..k + 1], attr::FKEY_KEY, 1);
            }
        }
    }

    fn draw_progress(&self, g: &mut Grid) {
        let Some(job) = &self.job else { return };
        let p = job.progress.lock().unwrap_or_else(|e| e.into_inner());
        let w = (g.cols - 4).clamp(30, 76);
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
        let job_label = self.job.as_ref().map(|j| j.kind.label()).unwrap_or("コピー");
        let Some(m) = self.modal.as_mut() else { return };
        match m {
            Modal::Input { title, hint, edit, purpose, .. } => {
                let w = (cols - 4).min(90).max(30.min(cols));
                let x = (cols - w) / 2;
                let y = rows / 2 - 3;
                g.frame(x, y, w, 5, attr::DIALOG, title);
                g.put(x + 2, y + 1, &truncate_left(hint, w - 4), attr::DIALOG, w - 4);
                edit.draw(g, x + 2, y + 2, w - 4);
                let help = if completion_of(purpose).is_some() { "Enter:決定 Esc:取消 Tab:補完 ↑↓:履歴 Ctrl+V:貼付" } else { "Enter:決定 Esc:取消 ↑↓:履歴 Ctrl+V:貼付" };
                g.put(x + 2, y + 3, help, attr::DIM, w - 4);
            }
            Modal::Confirm { title, lines, yes, .. } => {
                const HELP: &str = "←→:選択  Enter:決定  Esc:いいえ";
                let w = lines.iter().map(|l| str_width(l)).max().unwrap_or(10).max(str_width(title) + 4).max(str_width(HELP)) + 6;
                let w = w.min(cols - 2);
                // 本文・空行・ボタン・操作の説明
                let h = (lines.len() + 5).min(rows);
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, title);
                for (i, l) in lines.iter().enumerate().take(h.saturating_sub(5)) {
                    g.put(x + 3, y + 1 + i, l, attr::DIALOG, w - 5);
                }
                let buttons = [(" [Y] はい ", *yes), (" [N] いいえ ", !*yes)];
                draw_buttons(g, x, w, y + h - 3, &buttons);
                g.put(x + 3, y + h - 2, HELP, attr::DIM, w - 5);
            }
            Modal::Menu { title, items, sel, .. } => {
                let w = items.iter().map(|i| str_width(&i.label)).max().unwrap_or(10).max(str_width(title) + 2) + 10;
                let w = w.min(cols - 2);
                let h = (items.len() + 2).min(rows);
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, title);
                // 入りきらなければ、選んでいる項目が見えるようにずらす
                let off = (*sel + 1).saturating_sub(h - 2);
                for (r, (i, it)) in items.iter().enumerate().skip(off).take(h - 2).enumerate() {
                    let a = if i == *sel { attr::CURSOR } else { attr::DIALOG };
                    g.fill(x + 1, y + 1 + r, w - 2, ' ', a);
                    let key = if it.key == NO_KEY || it.key == ADD_KEY { ' ' } else { it.key };
                    g.put(x + 2, y + 1 + r, &format!("[{}] {}", key, it.label), a, w - 4);
                }
            }
            Modal::Ext { sel } => {
                let page = 1 + self.shift_down as u8;
                let w = (cols - 2).min(84);
                // 13 行 × 2 列、選んでいるコマンド、操作の説明。低いときは下の 2 行を省く
                let h = if rows >= 17 { 17 } else { rows.min(15) };
                let body = (h - 2).min(13);
                let x = (cols - w) / 2;
                let y = (rows - h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, if page == 1 { "外部コマンド" } else { "外部コマンド（Shift）" });
                let off = (*sel % 13 + 1).saturating_sub(body);
                let cw = (w - 3) / 2;
                for i in (0..26).filter(|i| (off..off + body).contains(&(i % 13))) {
                    let (cx, cy) = (x + 1 + (i / 13) * (cw + 1), y + 1 + i % 13 - off);
                    let a = if i == *sel { attr::CURSOR } else { attr::DIALOG };
                    g.fill(cx, cy, cw, ' ', a);
                    let c = (b'A' + i as u8) as char;
                    let shown = if page == 1 { c } else { c.to_ascii_lowercase() };
                    g.put(cx + 1, cy, &format!("{}:", shown), if i == *sel { a } else { attr::DIALOG_HI }, 2);
                    if let Some((name, cmd)) = self.cfg.ext.get(&(page, c)) {
                        if let Some(&icon) = self.ext_icons.get(cmd).filter(|i| **i != 0) {
                            g.icons.push((cx + 3, cy, icon));
                        }
                        g.put(cx + 5, cy, &truncate(name, cw.saturating_sub(6)), a, cw.saturating_sub(5));
                    }
                }
                if h == 17 {
                    let cmd = self.cfg.ext.get(&(page, (b'A' + *sel as u8) as char)).map_or("（登録なし）", |v| v.1.as_str());
                    g.put(x + 2, y + 14, &truncate(cmd, w - 4), attr::DIALOG, w - 4);
                    g.put(x + 2, y + 15, "英字 Enter:実行  Shift:もう 1 面  Ins:登録・変更  Del:削除  Esc:閉じる", attr::DIM, w - 4);
                }
            }
            Modal::Message { title, lines, top, .. } => {
                let w = lines.iter().map(|l| str_width(l)).max().unwrap_or(10).max(str_width(title) + 4).max(30) + 6;
                let w = w.min(cols - 2);
                // 長い行（パス + エラー理由）は折り返して全文を表示する
                let lines: Vec<String> = lines.iter().flat_map(|l| crate::grid::wrap(l, w - 5)).collect();
                let h = (lines.len() + 3).min(rows - 2);
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                let a = attr::DIALOG;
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
            Modal::Attr { targets, state, multi, date } => {
                let w = (cols - 4).min(60);
                let h = 11;
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, "属性変更");
                let iw = w - 4;
                let what = if targets.len() == 1 {
                    targets[0].file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
                } else {
                    format!("{} 項目", targets.len())
                };
                g.put(x + 2, y + 1, &truncate_left(&what, iw), attr::DIALOG_HI, iw);
                for (i, b) in ATTR_BITS.iter().enumerate() {
                    let v = match state[i] {
                        Some(true) => "■ ON",
                        Some(false) => "□ OFF",
                        None => "－ そのまま",
                    };
                    let pad = " ".repeat(12usize.saturating_sub(str_width(b.2)));
                    g.put(x + 4, y + 3 + i, &format!("[{}] {}{} {}", b.1, b.2, pad, v), attr::DIALOG, iw - 2);
                }
                let d = match date {
                    Some(d) => format!("→ {}", fsutil::fmt_time_long(Some(*d))),
                    None => "－ そのまま".into(),
                };
                let pad = " ".repeat(12usize.saturating_sub(str_width("更新日時")));
                let a = if date.is_some() { attr::DIALOG_HI } else { attr::DIALOG };
                g.put(x + 4, y + 8, &format!("[D] 更新日時{} {}", pad, d), a, iw - 2);
                let help = if *multi { "R/H/S/A: ON→OFF→そのまま  D:日時  Enter:実行  Esc:取消" } else { "R/H/S/A: 切替  D:日時  Enter:実行  Esc:取消" };
                g.put(x + 2, y + h - 2, help, attr::DIM, iw);
            }
            Modal::Conflict { q, sel, btn } => {
                // 画面が低いときは大事でない行から省く（ボタンと選んでいる仕方は必ず出す）
                #[derive(Clone, Copy)]
                enum L {
                    Msg,
                    Header,
                    Src,
                    Arrow,
                    Dst,
                    Blank,
                    Opt(usize),
                    /// ディレクトリのとき、選んでいる仕方の説明（2 行）
                    Explain(usize),
                    Prompt,
                    Buttons,
                    Help,
                }
                let mut items = vec![(50, L::Msg), (40, L::Header), (70, L::Src), (10, L::Arrow), (70, L::Dst), (0, L::Blank)];
                for i in 0..CONFLICT_OPTS.len() {
                    // ディレクトリでは選べない仕方（日付・サイズ）は出さない
                    if q.dir && !conflict_ok(q, i) {
                        continue;
                    }
                    items.push((if i == *sel { 90 } else { 60 - i.abs_diff(*sel) as u16 }, L::Opt(i)));
                }
                if q.dir {
                    items.extend([(0, L::Blank), (45, L::Explain(0)), (35, L::Explain(1))]);
                }
                items.extend([(20, L::Prompt), (100, L::Buttons), (30, L::Help)]);
                let lines = fit_lines(items, rows.saturating_sub(2));
                let w = (cols - 4).min(64);
                let h = lines.len() + 2;
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                let what = if q.dir { "ディレクトリ" } else { "ファイル" };
                g.frame(x, y, w, h, attr::DIALOG, &format!("同名の{}（{}）", what, job_label));
                let iw = w - 4;
                let name = file_name_of(&q.dst);
                // 日時・サイズ。新しい方・大きい方を強調する
                let row = |g: &mut Grid, yy: usize, label: &str, i: &crate::ops::FileInfo, o: &crate::ops::FileInfo| {
                    g.put(x + 2, yy, label, attr::DIALOG, 10);
                    let a = |hi: bool| if hi { attr::DIALOG_HI } else { attr::DIALOG };
                    g.put(x + 12, yy, fsutil::fmt_time_long(i.modified).trim(), a(i.modified > o.modified), 21);
                    if !q.dir {
                        g.put(x + 35, yy, &format!("{:>15} バイト", fsutil::commas(i.size)), a(i.size > o.size), iw.saturating_sub(33));
                    }
                };
                for (n, l) in lines.into_iter().enumerate() {
                    let yy = y + 1 + n;
                    match l {
                        L::Msg if q.same => {
                            g.put(x + 2, yy, &format!("コピー元と同じ{}です（上書きできません）: {}", what, name), attr::DIALOG_HI, iw);
                        }
                        L::Msg => {
                            g.put(x + 2, yy, &format!("コピー先に '{}' {}があります", name, what), attr::DIALOG, iw);
                        }
                        L::Header => {
                            g.put(x + 12, yy, "更新日時", attr::DIALOG, iw);
                            if !q.dir {
                                g.put(x + 45, yy, "サイズ", attr::DIALOG, iw.saturating_sub(43));
                            }
                        }
                        L::Src => row(g, yy, "コピー元", &q.src_info, &q.dst_info),
                        L::Arrow => {
                            g.put(x + 18, yy, "↓", attr::DIALOG_HI, 2);
                        }
                        L::Dst => row(g, yy, "コピー先", &q.dst_info, &q.src_info),
                        L::Blank => {}
                        L::Opt(i) => {
                            let (k, label) = CONFLICT_OPTS[i];
                            let dir_label = dir_conflict_label(i, job_label);
                            let label = if q.dir { dir_label.as_str() } else { label };
                            let a = if !conflict_ok(q, i) { attr::DIM } else if i == *sel { attr::DIALOG_HI } else { attr::DIALOG };
                            let dot = if i == *sel { "●" } else { "○" };
                            g.put(x + 6, yy, &format!("{} {}({})", dot, label, k), a, iw - 4);
                        }
                        L::Explain(n) => {
                            let text = dir_conflict_explain(*sel, job_label);
                            g.put(x + 4, yy, text.get(n).map(String::as_str).unwrap_or(""), attr::DIALOG, iw - 2);
                        }
                        L::Prompt => {
                            g.put(x + 2, yy, &format!("{}の仕方を選んで下さい", job_label), attr::DIALOG, iw);
                        }
                        L::Buttons => {
                            let labels = [" OK(Y) ", " 以降全てOK(A) ", " キャンセル(C) "];
                            let buttons: Vec<(&str, bool)> = labels.iter().enumerate().map(|(i, s)| (*s, i == *btn)).collect();
                            draw_buttons(g, x, w, yy, &buttons);
                        }
                        L::Help => {
                            g.put(x + 2, yy, "↑↓:仕方  ←→:ボタン  Enter:決定  Esc:中止", attr::DIM, iw);
                        }
                    }
                }
            }
            Modal::RenameCopy { q, all, edit, case, .. } => {
                #[derive(Clone, Copy)]
                enum L {
                    Orig,
                    Hint,
                    Edit,
                    Blank,
                    Case(usize),
                    Preview,
                    Note,
                    Help,
                }
                let mut items = vec![(50, L::Orig), (40, L::Hint), (100, L::Edit), (0, L::Blank)];
                for i in 0..CASE_OPTS.len() {
                    items.push((if i == *case { 80 } else { 60 - i.abs_diff(*case) as u16 }, L::Case(i)));
                }
                items.extend([(90, L::Preview), (20, L::Note), (0, L::Blank), (30, L::Help)]);
                let lines = fit_lines(items, rows.saturating_sub(2));
                let w = (cols - 4).min(70);
                let h = lines.len() + 2;
                let x = (cols - w) / 2;
                let y = rows.saturating_sub(h) / 2;
                g.frame(x, y, w, h, attr::DIALOG, &format!("名前を変えて{}", job_label));
                let iw = w - 4;
                let orig = file_name_of(&q.dst);
                // 作られる名前（誤りがあればその理由）
                let res = rename_rule(&edit.text(), &orig, *case);
                for (n, l) in lines.into_iter().enumerate() {
                    let yy = y + 1 + n;
                    match l {
                        L::Orig => {
                            g.put(x + 2, yy, &orig, attr::DIALOG_HI, iw);
                        }
                        L::Hint => {
                            g.put(x + 2, yy, "新しい名前を入力して下さい（/正規表現/置換後/ でも指定できます）", attr::DIALOG, iw);
                        }
                        L::Edit => edit.draw(g, x + 2, yy, iw),
                        L::Blank => {}
                        L::Case(i) => {
                            let (dot, a) = if i == *case { ("●", attr::DIALOG_HI) } else { ("○", attr::DIALOG) };
                            g.put(x + 4, yy, &format!("{} {}", dot, CASE_OPTS[i]), a, iw - 2);
                        }
                        L::Preview => match &res {
                            Ok((_, n)) => {
                                g.put(x + 2, yy, &format!("→ {}", n), attr::DIALOG_HI, iw);
                            }
                            Err(e) => {
                                g.put(x + 2, yy, e, attr::ERROR, iw);
                            }
                        },
                        L::Note => {
                            let note = match &res {
                                Err(_) => "",
                                Ok(_) if !*all => "例: /\\.txt$/_old.txt/   /^/copy_/   /a/b/g（全部）  /a/b/i（大小無視）",
                                Ok((rule, _)) if rule.reusable() => "以降の同名のファイルにも同じ決め方で名前を付けます",
                                Ok(_) => "※ この名前はこのファイルだけ。以降にも使うには /正規表現/置換後/ で",
                            };
                            g.put(x + 2, yy, note, attr::DIM, iw);
                        }
                        L::Help => {
                            g.put(x + 2, yy, "Enter:OK  Esc:戻る  ↑↓:大文字・小文字", attr::DIM, iw);
                        }
                    }
                }
            }
        }
    }
}

/// 優先度付きの行から、max 行に収まるよう優先度の低いものを省く（並びはそのまま）
fn fit_lines<T: Copy>(mut items: Vec<(u16, T)>, max: usize) -> Vec<T> {
    while items.len() > max.max(1) {
        // 同じ優先度なら後ろのものから省く
        let i = items.iter().enumerate().rev().min_by_key(|(_, (p, _))| *p).map(|(i, _)| i).unwrap();
        items.remove(i);
    }
    items.into_iter().map(|(_, t)| t).collect()
}
/// 上書き確認の決め方（キー, 名前）
const CONFLICT_OPTS: [(char, &str); 6] = [
    ('U', "新しい日付をコピー"),
    ('B', "サイズが大きい場合にコピー"),
    ('S', "サイズが小さい場合にコピー"),
    ('R', "名前を変えてコピー"),
    ('O', "上書きコピー"),
    ('N', "同名はコピーしない"),
];
/// 同名のディレクトリのときの仕方の名前（キーはファイルと同じ R O N）
fn dir_conflict_label(i: usize, job: &str) -> String {
    match i {
        CONFLICT_RENAME => format!("別の名前で丸ごと{}", job),
        CONFLICT_OVERWRITE => format!("今あるディレクトリへ重ねて{}", job),
        CONFLICT_SKIP => format!("このディレクトリは{}しない", job),
        _ => CONFLICT_OPTS[i].1.to_string(),
    }
}

/// 同名のディレクトリのとき、選んでいる仕方で何が起きるか（2 行）
fn dir_conflict_explain(i: usize, job: &str) -> [String; 2] {
    match i {
        CONFLICT_RENAME => [format!("新しい名前のディレクトリを作り、中身を全部{}します", job), "（名前は次の画面で入力します）".into()],
        CONFLICT_OVERWRITE => [
            format!("今あるディレクトリへ{}します。同名のファイルは", job),
            format!("1 つずつ尋ね、{}先にしか無いファイルは残します", job),
        ],
        CONFLICT_SKIP => [format!("このディレクトリは何も{}しません", job), String::new()],
        _ => [String::new(), String::new()],
    }
}
const CONFLICT_RENAME: usize = 3;
const CONFLICT_OVERWRITE: usize = 4;
const CONFLICT_SKIP: usize = 5;

/// Tab 補完ができる入力欄なら (ディレクトリだけか, 空白区切りで "…" を使うか)
fn completion_of(purpose: &InputPurpose) -> Option<(bool, bool)> {
    match purpose {
        InputPurpose::ChangeDir
        | InputPurpose::CopyDest
        | InputPurpose::MoveDest
        | InputPurpose::UnpackDest(_)
        | InputPurpose::PackName
        | InputPurpose::ArcExtract(..) => Some((true, false)),
        InputPurpose::Command | InputPurpose::Exec | InputPurpose::ExtCommand { .. } | InputPurpose::ExtArg { .. } => Some((false, true)),
        _ => None,
    }
}

/// 外部コマンドのキーの表示（1 面目は Alt+A、2 面目は Alt+Shift+A）
fn ext_label(key: ExtKey) -> String {
    format!("{}{}", if key.0 == 1 { "Alt+" } else { "Alt+Shift+" }, key.1)
}

/// 選べる決め方か。コピー元と同じものには上書きできないので名前変更とスキップだけ
fn conflict_ok(q: &Question, i: usize) -> bool {
    if q.same {
        return i == CONFLICT_RENAME || i == CONFLICT_SKIP;
    }
    // 同名のディレクトリは、名前を変える・中へ・しないだけ
    !q.dir || matches!(i, CONFLICT_RENAME | CONFLICT_OVERWRITE | CONFLICT_SKIP)
}

/// 名前を変えてコピーの大文字・小文字
const CASE_OPTS: [&str; 4] = ["名前を変更", "半角英字を大文字に", "半角英字を小文字に", "半角英字の頭文字のみ大文字に"];

/// 入力から名前の決め方を作り、元の名前に当てた結果も返す
fn rename_rule(text: &str, orig: &str, case: usize) -> Result<(crate::ops::RenameRule, String), String> {
    use crate::ops::Case;
    let case = [Case::Keep, Case::Upper, Case::Lower, Case::Capital][case.min(3)];
    let rule = crate::ops::RenameRule::new(text, orig, case)?;
    let n = rule.apply(orig)?;
    if n == orig {
        return Err("名前が変わっていません".into());
    }
    Ok((rule, n))
}

fn file_name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}
/// ダイアログのボタンを 1 行に中央寄せで並べる。選んでいるボタンはカーソル色で塗る
fn draw_buttons(g: &mut Grid, x: usize, w: usize, y: usize, buttons: &[(&str, bool)]) {
    let total: usize = buttons.iter().map(|(s, _)| str_width(s)).sum::<usize>() + 2 * buttons.len().saturating_sub(1);
    let mut bx = x + w.saturating_sub(total) / 2;
    for (s, on) in buttons {
        let a = if *on { attr::CURSOR } else { attr::DIALOG };
        bx += g.put(bx, y, s, a, (x + w).saturating_sub(bx + 1)) + 2;
    }
}

/// WM_KEYDOWN の後に WM_CHAR が続くキーか（英数字・Space・Tab・Enter・Esc・BS・記号キー）
/// 時計の書式：yyyy 年 / yy 年の下 2 桁 / MM 月 / dd 日 / hh（HH）時 / mm 分 / ss 秒。ほかの文字はそのまま
fn format_clock(fmt: &str, t: &fsutil::LocalTime) -> String {
    let mut out = String::new();
    let mut rest = fmt;
    while !rest.is_empty() {
        let tok: Option<(usize, String)> = [
            ("yyyy", format!("{:04}", t.year)),
            ("yy", format!("{:02}", t.year % 100)),
            ("MM", format!("{:02}", t.month)),
            ("dd", format!("{:02}", t.day)),
            ("hh", format!("{:02}", t.hour)),
            ("HH", format!("{:02}", t.hour)),
            ("mm", format!("{:02}", t.min)),
            ("ss", format!("{:02}", t.sec)),
        ]
        .into_iter()
        .find(|(k, _)| rest.starts_with(k))
        .map(|(k, v)| (k.len(), v));
        match tok {
            Some((n, v)) => {
                out.push_str(&v);
                rest = &rest[n..];
            }
            None => {
                let c = rest.chars().next().unwrap();
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

fn makes_char(vk: u16) -> bool {
    matches!(vk, 0x30..=0x39 | 0x41..=0x5A | 0x08 | 0x09 | 0x0D | 0x1B | 0x20 | 0x6A..=0x6F | 0xBA..=0xC0 | 0xDB..=0xDF | 0xE2)
}

/// "." ".." をこの順で先頭へ（並べ替えなしのとき）
fn parents_first(list: &mut Vec<Entry>) {
    let mut top: Vec<Entry> = Vec::new();
    list.retain(|e| {
        if e.is_parent {
            top.push(e.clone());
            false
        } else {
            true
        }
    });
    top.sort_by_key(|e| e.name.len());
    list.splice(0..0, top);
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

/// 実行の履歴の数
const EXEC_HIST_MAX: usize = 100;

/// 履歴に入れて保存する。ファイルの今の中身（同時に開いている別の fdmodoki が書いたもの）に、
/// まだ保存できていないものを新しい方として足す。読めない・書けないときはファイルを書き換えず、
/// 次に保存できるまで覚えておく
fn remember_line(p: &Path, s: String, mem: &mut Vec<String>, pending: &mut Vec<String>, max: usize, load: fn(&Path) -> std::io::Result<Vec<String>>) {
    let keep_last = |list: &mut Vec<String>| {
        let over = list.len().saturating_sub(max);
        list.drain(..over);
    };
    for list in [&mut *mem, &mut *pending] {
        list.retain(|h| *h != s);
        list.push(s.clone());
        keep_last(list);
    }
    let Ok(mut list) = load(p) else { return };
    list.retain(|h| !pending.contains(h));
    list.extend(pending.iter().cloned());
    keep_last(&mut list);
    if crate::config::save_history(p, &list) {
        pending.clear();
        *mem = list;
    }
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

/// 属性変更ダイアログの属性 (ビット, キー, 名前)
const ATTR_BITS: [(u32, char, &str); 4] = [(0x1, 'R', "読込専用"), (0x2, 'H', "隠し"), (0x4, 'S', "システム"), (0x20, 'A', "アーカイブ")];

const DATE_LABEL: [&str; 3] = ["更新日", "作成日", "アクセス日"];
const DATE_TAG: [&str; 3] = ["", "作成 ", "アクセス "];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OpenKind {
    /// テキストビューアで閲覧
    Text,
    /// 関連付けで開く（画像・動画・音声・圧縮ファイル）
    Assoc,
}

/// Enter での開き方（WinFD: 画像・動画・音声・圧縮ファイルは専用の表示、それ以外はテキスト表示）
fn open_kind(name: &str) -> OpenKind {
    const ASSOC: &[&str] = &[
        // 画像
        "bmp", "dib", "jpg", "jpeg", "jpe", "jfif", "png", "gif", "tif", "tiff", "ico", "webp", "heic", "heif", "avif", "wmf", "emf", "psd",
        // 動画
        "avi", "mp4", "m4v", "mkv", "mov", "wmv", "mpg", "mpeg", "webm", "flv", "ts", "m2ts", "3gp",
        // 音声
        "wav", "mid", "midi", "mp3", "wma", "flac", "m4a", "aac", "ogg", "opus", "aif", "aiff",
        // 圧縮ファイル
        "zip", "lzh", "lha", "7z", "rar", "cab", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso",
    ];
    match name.rsplit_once('.') {
        Some((b, ext)) if !b.is_empty() && ASSOC.contains(&ext.to_ascii_lowercase().as_str()) => OpenKind::Assoc,
        _ => OpenKind::Text,
    }
}

/// ファンクションキー欄の F1〜F12（ラベル, 同じ働きの英字キーの位置）。WinFD と同じ並び
const FKEYS: [(&str, Option<usize>); 12] = [
    ("help", None),
    ("eXec", Some(1)),
    ("Copy", Some(0)),
    ("Delet", Some(0)),
    ("Renam", Some(0)),
    ("Sort", Some(0)),
    ("Find", Some(0)),
    ("Tree", Some(0)),
    ("Logds", Some(0)),
    ("Unpac", Some(0)),
    ("top", None),
    ("botto", None),
];

/// Shift+F1〜F12
const SHIFT_FKEYS: [(&str, Option<usize>); 12] = [
    ("Attr", Some(0)),
    ("Info", Some(0)),
    ("Move", Some(0)),
    ("rmDir", Some(2)),
    ("mKdir", Some(1)),
    ("sHell", Some(1)),
    ("Refrs", Some(0)),
    ("Edito", Some(0)),
    ("View", Some(0)),
    ("Pack", Some(0)),
    ("Quit", Some(0)),
    ("", None),
];

/// 動画の再生中のメッセージ（ウィンドウを閉じたら消す）
const VIDEO_PLAYING: &str = " を別ウィンドウで再生しています";

/// ラベル 1 つの幅
const FKEY_W: usize = 5;

/// i 番目（0 = F1）のラベルの左端。ラベルの間は 1 文字、4 つごとの組の間は 3 文字あける
fn fkey_x(i: usize) -> usize {
    i * (FKEY_W + 1) + (i / 4) * 2
}

/// ファンクションキー欄の幅（ウィンドウはこれより狭くしない）
/// ウィンドウの最小の行数（いちばん高い「同名のファイル」のダイアログ 17 行が収まる）。
/// 画面が小さく文字が大きいときはこれより低くなることがあり、そのときはダイアログが行を省いて収める
pub const MIN_ROWS: usize = 20;
pub const FKEY_BAR_WIDTH: usize = 11 * (FKEY_W + 1) + 2 * 2 + FKEY_W;

const HELP: &str = "\
WinFD 互換のキー割り当てです（英字は大文字小文字を区別しません）。

■ ファイル操作
A  Shift+F1   属性変更（読込専用・隠し・システム・アーカイブ、D で更新日時）
C  F3         コピー（マークがあればマークしたものを。コピー先 D: はそのドライブで今いる場所）
M  Shift+F3   移動                                      Shift+M: 同じ
D  F4         ファイル削除（マークしたディレクトリも）
Shift+D  Shift+F4   ディレクトリ削除
R  F5         名前変更（マークしてあれば連続して変更）
K  Shift+F5   ディレクトリ作成       N  新しい空のファイル
P  Shift+F10  圧縮（zip lzh tar tgz） U  F10  解凍（zip lzh tar tgz 7z rar cab iso など）
E  Shift+F8   エディタで編集         Shift+Enter  同じ
V  Shift+F9   テキスト表示           Enter  閲覧
Enter（音声の上で）  裏で再生（Esc かもう一度 Enter で停止。設定 media_play=false なら関連付け）
Enter（動画の上で）  別ウィンドウで再生（Space / クリック 一時停止  ←→ 10秒  Home 先頭  Esc 閉じる）
Enter（画像の上で）  画像ビューア（←→ Space BS:前後  1 / Z:等倍⇔全体  Esc:戻る。MAG にも対応）
Enter（zip lzh tar tgz の上で）  書庫の中を一覧（V / Enter で表示、C / U でマークしたものを解凍、BS / Esc で戻る）
Z  Shift+X    関連付けで開く（. ..  ではエクスプローラ）   Alt+Enter  プロパティ
X  F2         引数付きコマンドライン実行
H  Shift+F6   コマンドライン実行（空 Enter でコマンドプロンプト）
Shift+Ctrl+C  ファイル名・パス（ネットワークドライブなら UNC も）をクリップボードへ

■ 移動・表示
↑↓←→ / Ctrl+E Ctrl+X   カーソル移動（↑↓ は端で反対側へ）   Ctrl+S Ctrl+D  左右の列へ
PgUp PgDn / Shift+↑↓ / Ctrl+R Ctrl+C   ページ移動
Shift+PgUp Shift+PgDn / F11 F12 / Ctrl+T Ctrl+B / < >   先頭 / 最後
Enter  ディレクトリに入る       BackSpace  親ディレクトリへ
\\  ルートへ   Ctrl+Home  ホームへ（設定 home_dir）   Ctrl+BS  Alt+←  直前のディレクトリへ   Alt+→  次へ
L  F9   ドライブ変更（パス入力可、d だけで D:。Tab で補完、↑↓ で移動履歴）   Shift+L Ctrl+L J  ドライブ一覧
Ctrl+1〜9   ドライブ A〜I へ
F  F7   検索表示（ワイルドカードに合うものだけ表示, 空で解除）
Ctrl+F   Windows のファイル検索
S  F6   ソート（N 名前 E 拡張子 S サイズ T 日付 U なし R 逆順）   Shift+R  Shift+F7  最新情報に更新
1〜9    表示列数              .  日付表示（更新日→作成日→アクセス日）
Shift+Ctrl+H  隠しファイル表示切替     Shift+Ctrl+S  システムファイル表示切替
I  Shift+F2   情報表示

■ マーク
Space  マークして次へ     Tab  カーソルを動かさずにマーク
Home  全ファイルにマーク（マークがあれば全解除）   End  ディレクトリも含めて全マーク（あれば反転）
Ctrl+A  全ファイルにマーク   Shift+Home  Ctrl+Z  マーク反転
*  ワイルドカードに合うファイルにマーク     +  全マーク   -  反転

■ その他
Q  Shift+F11  Ctrl+Q  Esc   終了（設定 q_key=quick なら Q はクイックアクセス）   Shift+Esc  最小化
Alt+F1 新しいウィンドウ  Alt+F2 エクスプローラ  Alt+F3 コントロールパネル
Alt+F5 設定ファイルを開く  Alt+F6 レジストリエディタ
O  エクスプローラで開く（fdmodoki 独自）
B  背景画像の表示・非表示   Shift+B  表示方法（タイル→中央→いっぱい）   画像は設定 bg_image、明るさは bg_brightness
Ctrl+ホイール / Ctrl+±  文字サイズ        ? F1  このヘルプ

■ 外部コマンド
Alt  メニューを開く・閉じる（Shift を押している間はもう 1 面）   Alt+英字  Alt+Shift+英字  直接実行
メニューで  英字 Enter 実行   Ins 登録・変更   Del 削除   Esc 閉じる
$F フルパス  $C 名前  $X 拡張子なしの名前  $P ディレクトリ  $D ドライブ（カーソル位置のもの）
$T マークしたもの（10 個まで）  $TA 10 個ずつ何回か  $M 1 つずつ  $XT $XTA $XM 拡張子なし（マークが無ければカーソル位置）
$R 実行前に追加のオプションを尋ねない  $K 起動後に fdmodoki を前に出す  $$ 文字の $  英小文字（$f など）は 8.3 形式の名前

■ テキストビューア
F ^  次を検索   B \\  前を検索（前回の語を全選択で表示。↑↓ 履歴、Ctrl+V 貼り付け）   n N  再検索   L  文字コード切替   Tab  16進表示
Space 次頁  Shift+Space 前頁
Ctrl+T 先頭  Ctrl+B 最後  Ctrl+R/C 前頁/次頁  Ctrl+N 行指定  Ctrl+M 行マーク  Ctrl+J マーク行へ
マウスでドラッグして選択 → Ctrl+C  コピー（選んでいないときの Ctrl+C は次頁）   Esc  戻る

■ 未実装
T ツリー  W DEL INS Ctrl+G Ctrl+V 再配置  G 大文字小文字  Ctrl+K アイコン  Ctrl+P MIEL

マウス: クリック=選択 ダブルクリック=開く 右クリック=マーク
設定ファイル: %APPDATA%\\fdmodoki\\fdmodoki.ini";

// ---------------------------------------------------------------------------
// キー割り当てのテスト（ウィンドウなしで App を動かす）

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            for e in walk(&self.0) {
                if let Ok(m) = std::fs::metadata(&e) {
                    let mut p = m.permissions();
                    #[allow(clippy::permissions_set_readonly_false)]
                    p.set_readonly(false);
                    let _ = std::fs::set_permissions(&e, p);
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn walk(p: &Path) -> Vec<PathBuf> {
        let mut v = Vec::new();
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    v.extend(walk(&e.path()));
                }
                v.push(e.path());
            }
        }
        v
    }

    fn setup(tag: &str) -> (Tmp, App) {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("fdmodoki-keytest-{}-{}-{}", tag, std::process::id(), n));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a.txt"), "hello\nworld\n").unwrap();
        std::fs::write(d.join("b.txt"), "B").unwrap();
        std::fs::write(d.join("c.md"), "C").unwrap();
        std::fs::write(d.join("pic.png"), "PNG").unwrap();
        let cfg = Config { last_dir: disp_path(&d), confirm_quit: true, ..Config::default() };
        let mut app = App::new(cfg);
        // 試験では本物の設定ファイルに触らない
        app.cfg_path = d.join("fdmodoki.ini");
        app.cfg_stamp = None;
        // 本物の移動履歴も使わない
        app.visited = vec![disp_path(&app.cwd)];
        app.new_visits.clear();
        app.back.clear();
        app.search_hist.clear();
        app.new_searches.clear();
        app.exec_hist.clear();
        app.new_execs.clear();
        let mut g = Grid::new(100, 30);
        app.draw(&mut g);
        (Tmp(d), app)
    }

    /// Windows と同じ順序で WM_KEYDOWN → WM_CHAR を送る
    fn press(app: &mut App, vk: u16, ctrl: bool, shift: bool, ch: Option<char>) -> Outcome {
        let o = app.on_vk(vk, ctrl, shift, false);
        if let Some(c) = ch {
            if let Outcome::Quit = app.on_char(c) {
                return Outcome::Quit;
            }
        }
        o
    }
    /// 1 文字を実際のキー入力と同じ順序（WM_KEYDOWN → WM_CHAR）で送る
    fn key(app: &mut App, c: char) {
        let (vk, ctrl, shift) = match c {
            'a'..='z' | '0'..='9' => (c.to_ascii_uppercase() as u16, false, false),
            'A'..='Z' => (c as u16, false, true),
            ' ' => (VK_SPACE, false, false),
            '\r' => (VK_RETURN, false, false),
            '\x1b' => (VK_ESCAPE, false, false),
            '\x08' => (VK_BACK, false, false),
            '\t' => (VK_TAB, false, false),
            '\x01'..='\x1a' => ((c as u8 - 1 + b'A') as u16, true, false),
            // 記号は OEM キー（'.' as u16 は VK_DELETE になるので使わない）
            '*' | '+' | '?' | ':' | '"' | '<' | '>' | '|' | '~' | '^' => (VK_OEM_1, false, true),
            _ => (VK_OEM_PERIOD, false, false),
        };
        press(app, vk, ctrl, shift, Some(c));
    }
    fn typed(app: &mut App, s: &str) {
        for c in s.chars() {
            key(app, c);
        }
    }
    fn goto(app: &mut App, name: &str) {
        app.cursor = app.entries.iter().position(|e| e.disp == name).unwrap();
    }
    fn marked(app: &App) -> Vec<String> {
        let mut v: Vec<String> = app.marks.iter().map(|m| m.to_string_lossy().to_string()).collect();
        v.sort();
        v
    }
    fn screen(app: &mut App) -> String {
        let mut g = Grid::new(100, 30);
        app.draw(&mut g);
        let mut s = String::new();
        for y in 0..g.rows {
            for x in 0..g.cols {
                let c = g.cells[y * g.cols + x];
                if !c.cont {
                    s.push(c.ch);
                }
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn external_command_menu() {
        let (_t, mut app) = setup("ext");
        let dir = disp_path(&app.cwd);
        // Alt で開いて、もう一度 Alt か Esc で閉じる
        assert!(app.on_alt());
        assert!(screen(&mut app).contains("外部コマンド") && screen(&mut app).contains("Z:"));
        assert!(app.on_alt() && app.modal.is_none());
        app.on_alt();
        key(&mut app, '\x1b');
        assert!(app.modal.is_none(), "Esc で終了の確認は出ない");
        // 登録していない英字はメニューでその場所を選ぶだけ。Ins で名前 → コマンド
        app.on_alt_letter('G', false);
        assert!(matches!(app.modal, Some(Modal::Ext { sel: 6 })));
        press(&mut app, VK_INSERT, false, false, None);
        typed(&mut app, "GV\r");
        typed(&mut app, "x:\\gv.exe $T $R\r");
        assert!(matches!(app.modal, Some(Modal::Ext { sel: 6 })), "登録したらメニューへ戻る");
        assert!(screen(&mut app).contains("x:\\gv.exe $T $R"));
        assert!(std::fs::read_to_string(&app.cfg_path).unwrap().contains("command1g=GV,x:\\gv.exe $T $R"));
        // メニューの英字・Alt+英字のどちらでも実行する
        app.modal = None;
        goto(&mut app, "a.txt");
        app.on_alt();
        key(&mut app, 'g');
        assert!(app.modal.is_none() && app.cursor == app.entries.iter().position(|e| e.disp == "a.txt").unwrap());
        goto(&mut app, "b.txt");
        app.on_alt_letter('G', false);
        app.marks = ["a.txt", "c.md"].iter().map(OsString::from).collect();
        app.on_alt_letter('G', false);
        let log: Vec<_> = app.ext_log.drain(..).map(|l| l.1).collect();
        assert_eq!(log, ["a.txt", "b.txt", "a.txt c.md"]);
        app.marks.clear();
        // Shift の面は別。$R が無ければ追加のオプションを尋ねる
        app.cfg.ext.insert((2, 'G'), ("two".into(), "x:\\two.exe $F $K".into()));
        app.shift_down = true;
        app.on_alt();
        let s = screen(&mut app);
        assert!(s.contains("g:") && s.contains("two") && !s.contains("GV"), "{}", s);
        key(&mut app, 'G');
        app.shift_down = false;
        assert!(app.ext_log.is_empty());
        typed(&mut app, "-a $X\r");
        assert_eq!(std::mem::take(&mut app.ext_log), [("X:\\two.exe".into(), format!("{}\\b.txt -a b", dir), true)]);
        // 実行したものは実行の履歴に入れてすぐ保存し、X の ↑ で出る（登録したコマンドの形は入れない）
        let p = crate::config::exec_history_path(&app.cfg_path);
        let want = format!("X:\\two.exe {}\\b.txt -a b", dir);
        assert_eq!(crate::config::load_history(&p).unwrap(), ["X:\\gv.exe a.txt", "X:\\gv.exe b.txt", "X:\\gv.exe a.txt c.md", want.as_str()]);
        app.push_hist(Hist::Exec, "notepad \"a b.txt\"");
        assert_eq!(crate::config::load_history(&p).unwrap().last().map(String::as_str), Some("notepad \"a b.txt\""));
        app.push_hist(Hist::Command, "dir /w");
        key(&mut app, 'h');
        press(&mut app, VK_UP, false, false, None);
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), "dir /w", "H と X は同じ履歴");
        key(&mut app, '\x1b');
        assert_eq!(crate::config::load_history(&p).unwrap().last().map(String::as_str), Some("dir /w"));
        key(&mut app, 'x');
        for w in ["dir /w", "notepad \"a b.txt\"", want.as_str()] {
            press(&mut app, VK_UP, false, false, None);
            let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
            assert_eq!(edit.text(), w);
        }
        key(&mut app, '\x1b');
        app.on_alt_letter('G', true);
        key(&mut app, '\x1b');
        assert!(app.ext_log.is_empty() && app.modal.is_none(), "Esc でやめる");
        // "." では $T に渡すものが無い
        goto(&mut app, ".");
        app.on_alt_letter('G', false);
        assert!(app.ext_log.is_empty() && app.status.as_ref().unwrap().1);
        // Alt+← などはメニューを閉じて今までどおり
        app.on_alt();
        app.on_vk(VK_RETURN, false, false, false);
        app.modal = None;
        app.ext_log.clear();
        app.on_alt();
        app.on_vk(VK_LEFT, false, false, true);
        assert!(app.modal.is_none());
        // 入力中・ビューアでは開かない
        typed(&mut app, "k");
        assert!(!app.on_alt());
        app.on_alt_letter('G', false);
        assert!(app.ext_log.is_empty() && matches!(app.modal, Some(Modal::Input { .. })));
        key(&mut app, '\x1b');
        // Del は確かめてから
        app.on_alt_letter('A', false);
        app.on_alt();
        app.ext_sel = 6;
        app.on_alt();
        press(&mut app, VK_DELETE, false, false, None);
        key(&mut app, 'y');
        assert!(!app.cfg.ext.contains_key(&(1, 'G')) && app.cfg.ext.contains_key(&(2, 'G')));
        assert!(!std::fs::read_to_string(&app.cfg_path).unwrap().contains("command1g"));
    }

    #[test]
    fn external_command_many_runs_are_confirmed() {
        let (t, mut app) = setup("extmany");
        for i in 0..12 {
            std::fs::write(t.0.join(format!("m{:02}.dat", i)), "").unwrap();
        }
        app.reload();
        app.marks = app.entries.iter().filter(|e| e.disp.ends_with(".dat")).map(|e| e.name.clone()).collect();
        app.cfg.ext.insert((1, 'M'), ("each".into(), "x:\\e.exe $M $R".into()));
        app.cfg.ext.insert((1, 'T'), ("ten".into(), "x:\\e.exe $T $R".into()));
        app.on_alt_letter('M', false);
        assert!(screen(&mut app).contains("12 回起動します") && app.ext_log.is_empty());
        key(&mut app, '\r');
        assert!(app.ext_log.is_empty(), "初めは いいえ");
        app.on_alt_letter('M', false);
        key(&mut app, 'y');
        assert_eq!(app.ext_log.drain(..).count(), 12);
        app.on_alt_letter('T', false);
        assert_eq!(app.ext_log.len(), 1);
        assert!(app.status.as_ref().unwrap().0.contains("残りの 2 個"));
    }

    #[test]
    fn home_end_marks() {
        let (_t, mut app) = setup("mark");
        // Home：マークが無ければファイルだけ全部、あれば全解除
        press(&mut app, VK_HOME, false, false, None);
        assert_eq!(marked(&app), ["a.txt", "b.txt", "c.md", "pic.png"]);
        press(&mut app, VK_HOME, false, false, None);
        assert!(marked(&app).is_empty());
        // End：マークが無ければディレクトリも含めて全部、あればディレクトリも含めて反転
        press(&mut app, VK_END, false, false, None);
        assert_eq!(marked(&app), ["a.txt", "b.txt", "c.md", "pic.png", "sub"]);
        press(&mut app, VK_END, false, false, None);
        assert!(marked(&app).is_empty());
        goto(&mut app, "a.txt");
        press(&mut app, VK_TAB, false, false, Some('\t'));
        press(&mut app, VK_END, false, false, None);
        assert_eq!(marked(&app), ["b.txt", "c.md", "pic.png", "sub"]);
        // ディレクトリだけマークしていても Home で全解除
        app.marks.clear();
        app.marks.insert("sub".into());
        press(&mut app, VK_HOME, false, false, None);
        assert!(marked(&app).is_empty());
        // Ctrl+A は全マーク。続く WM_CHAR(0x01) は捨てられる
        press(&mut app, 'A' as u16, true, false, Some('\x01'));
        assert_eq!(marked(&app).len(), 4);
        // Shift+Home は反転
        press(&mut app, VK_HOME, false, true, None);
        assert!(marked(&app).is_empty());
    }

    #[test]
    fn space_tab_and_find_mark() {
        let (_t, mut app) = setup("space");
        goto(&mut app, "a.txt");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        assert_eq!(marked(&app), ["a.txt"]);
        assert_eq!(app.cur().unwrap().disp, "b.txt"); // 次へ移動
        press(&mut app, VK_TAB, false, false, Some('\t'));
        assert_eq!(marked(&app), ["a.txt", "b.txt"]);
        assert_eq!(app.cur().unwrap().disp, "b.txt"); // 動かない
        press(&mut app, VK_END, false, false, None);
        assert_eq!(marked(&app), ["c.md", "pic.png", "sub"]);
        press(&mut app, VK_HOME, false, false, None);
        key(&mut app, '*');
        typed(&mut app, "*.txt\r");
        assert_eq!(marked(&app), ["a.txt", "b.txt"]);
    }

    #[test]
    fn shift_letters_are_distinct_and_char_is_eaten() {
        let (t, mut app) = setup("shift");
        goto(&mut app, "a.txt");
        // Shift+R は最新情報に更新（名前変更ではない）
        key(&mut app, 'R');
        assert!(app.modal.is_none());
        // r / F5 は名前変更
        key(&mut app, 'r');
        assert!(matches!(app.modal, Some(Modal::Input { purpose: InputPurpose::Rename(_), .. })));
        typed(&mut app, "\x1b");
        press(&mut app, VK_F5, false, false, None);
        assert!(matches!(app.modal, Some(Modal::Input { purpose: InputPurpose::Rename(_), .. })));
        typed(&mut app, "\x1b");
        // D はディレクトリ上では削除しない（Shift+D を案内）
        goto(&mut app, "sub");
        key(&mut app, 'd');
        assert!(app.modal.is_none());
        assert!(app.status.as_ref().unwrap().0.contains("Shift+D"));
        key(&mut app, 'D');
        assert!(matches!(app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Delete { .. }, .. })));
        typed(&mut app, "n");
        assert!(t.0.join("sub").exists());
    }

    /// 上限より大きいファイル：設定 view_large で開き方を変えられる
    #[test]
    fn large_file_handling_follows_config() {
        let (t, mut app) = setup("large");
        std::fs::write(t.0.join("big.log"), vec![b'x'; 3 << 19]).unwrap(); // 1.5MB
        app.cfg.view_limit_mb = 1;
        app.reload();
        // head（既定）：先頭だけ表示
        goto(&mut app, "big.log");
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        let v = app.viewer.as_ref().expect("先頭だけ表示");
        assert_eq!(v.loaded_len(), 1 << 20);
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        // ask：選ぶメニューを出し、H で先頭だけ表示
        app.cfg.view_large = "ask".into();
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        assert!(app.viewer.is_none());
        assert!(matches!(app.modal, Some(Modal::Menu { purpose: MenuPurpose::Large(_), .. })));
        typed(&mut app, "h");
        assert!(app.modal.is_none());
        assert!(app.viewer.is_some());
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        // V でも同じ。Esc で何もせずに戻る
        key(&mut app, 'v');
        assert!(matches!(app.modal, Some(Modal::Menu { purpose: MenuPurpose::Large(_), .. })));
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(app.modal.is_none() && app.viewer.is_none());
        // 上限以下のファイルはそのまま表示
        goto(&mut app, "a.txt");
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        assert!(app.modal.is_none() && app.viewer.is_some());
    }

    #[test]
    fn enter_views_text_and_ctrl_bs_goes_back() {
        let (t, mut app) = setup("enter");
        goto(&mut app, "a.txt");
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        assert!(app.viewer.is_some(), "テキストは内部ビューアで閲覧");
        // ビューア: Ctrl+B で最後、Ctrl+T で先頭、Esc で戻る
        press(&mut app, 'B' as u16, true, false, Some('\x02'));
        press(&mut app, 'T' as u16, true, false, Some('\x14'));
        assert!(app.viewer.is_some());
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(app.viewer.is_none());
        // 画像は関連付けで開く（ビューアにはしない）
        assert_eq!(open_kind("pic.png"), OpenKind::Assoc);
        assert_eq!(open_kind("a.txt"), OpenKind::Text);
        assert_eq!(open_kind(".png"), OpenKind::Text);
        // ディレクトリに入って Ctrl+BS で戻る
        goto(&mut app, "sub");
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        assert_eq!(app.cwd, fsutil::normalize(&t.0.join("sub")));
        press(&mut app, VK_BACK, true, false, Some('\x7f'));
        assert_eq!(app.cwd, fsutil::normalize(&t.0));
        // Alt+→ で再び進む
        app.on_vk(VK_RIGHT, false, false, true);
        assert_eq!(app.cwd, fsutil::normalize(&t.0.join("sub")));
    }

    #[test]
    fn attribute_dialog_sets_and_clears() {
        let (t, mut app) = setup("attr");
        goto(&mut app, "b.txt");
        press(&mut app, VK_F1, false, true, None); // Shift+F1
        assert!(matches!(app.modal, Some(Modal::Attr { .. })));
        assert!(screen(&mut app).contains("読込専用"));
        typed(&mut app, "rh\r");
        let a = std::os::windows::fs::MetadataExt::file_attributes(&std::fs::metadata(t.0.join("b.txt")).unwrap());
        assert_eq!(a & 0x3, 0x3, "読込専用と隠しが付く");
        // 複数: R を「OFF」、H は「そのまま」
        press(&mut app, VK_HOME, false, false, None);
        key(&mut app, 'a');
        if let Some(Modal::Attr { state, multi, .. }) = &app.modal {
            assert!(*multi);
            assert_eq!(state[0], None); // b.txt だけ ON なので混在
        } else {
            panic!("属性ダイアログが開かない");
        }
        typed(&mut app, "r"); // None → ON
        typed(&mut app, "r"); // ON → OFF
        typed(&mut app, "\r");
        for n in ["a.txt", "b.txt", "c.md"] {
            let a = std::os::windows::fs::MetadataExt::file_attributes(&std::fs::metadata(t.0.join(n)).unwrap());
            assert_eq!(a & 1, 0, "{} は読込専用が外れる", n);
        }
        let a = std::os::windows::fs::MetadataExt::file_attributes(&std::fs::metadata(t.0.join("b.txt")).unwrap());
        assert_eq!(a & 2, 2, "隠しはそのまま");
    }

    #[test]
    fn attribute_dialog_changes_date() {
        let (t, mut app) = setup("attrdate");
        let want = fsutil::parse_local_time("2001-02-03 04:05:06").unwrap();
        // 読込専用のファイルでも日時を変えられる
        goto(&mut app, "b.txt");
        key(&mut app, 'a');
        typed(&mut app, "r\r");
        key(&mut app, 'a');
        typed(&mut app, "d");
        // 初期値は今の更新日時
        let Some(Modal::Input { edit, purpose: InputPurpose::AttrDate { .. }, .. }) = &app.modal else { panic!("日時の入力が出ない") };
        assert_eq!(edit.text(), fsutil::fmt_time_long(std::fs::metadata(t.0.join("b.txt")).unwrap().modified().ok()));
        // 正しくない日時は打ち直し
        typed(&mut app, "\x152001-02-30\r");
        assert!(matches!(app.modal, Some(Modal::Input { purpose: InputPurpose::AttrDate { .. }, .. })));
        assert!(app.status.as_ref().unwrap().0.contains("正しくありません"));
        typed(&mut app, "\x152001/2/3 4:05:06\r");
        assert!(matches!(app.modal, Some(Modal::Attr { date: Some(_), .. })));
        assert!(screen(&mut app).contains("2001-02-03 04:05:06"));
        // Esc で入力をやめても指定した日時は残る
        typed(&mut app, "d\x1b");
        assert!(matches!(app.modal, Some(Modal::Attr { date: Some(_), .. })));
        typed(&mut app, "\r");
        assert!(app.modal.is_none());
        let m = std::fs::metadata(t.0.join("b.txt")).unwrap();
        assert_eq!(m.modified().unwrap(), want);
        assert!(m.permissions().readonly(), "属性はそのまま");
        // ディレクトリ・複数も
        press(&mut app, VK_END, false, false, None);
        key(&mut app, 'a');
        typed(&mut app, "d\x152010-10-10\r\r");
        let want = fsutil::parse_local_time("2010-10-10 00:00:00").unwrap();
        for n in ["sub", "a.txt", "b.txt", "c.md"] {
            assert_eq!(std::fs::metadata(t.0.join(n)).unwrap().modified().unwrap(), want, "{}", n);
        }
        // 片付け（読込専用を外す）
        let mut p = std::fs::metadata(t.0.join("b.txt")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        p.set_readonly(false);
        std::fs::set_permissions(t.0.join("b.txt"), p).unwrap();
    }

    #[test]
    fn parse_local_time_formats() {
        let a = fsutil::parse_local_time("2024-01-02 03:04:05").unwrap();
        assert_eq!(fsutil::fmt_time_long(Some(a)), "2024-01-02 03:04:05");
        assert_eq!(fsutil::parse_local_time("2024/1/2 3:04:05"), Some(a));
        assert_eq!(fsutil::fmt_time_long(fsutil::parse_local_time("2024.1.2 3:04")), "2024-01-02 03:04:00");
        assert_eq!(fsutil::fmt_time_long(fsutil::parse_local_time("2024-02-29")), "2024-02-29 00:00:00");
        for bad in ["", "2023-02-29", "2024-13-01", "2024-01-01 24:00", "2024-01-01 10", "abc", "2024-1", "1600-01-01"] {
            assert_eq!(fsutil::parse_local_time(bad), None, "{}", bad);
        }
    }

    #[test]
    fn rename_marked_files_in_sequence() {
        let (t, mut app) = setup("ren");
        goto(&mut app, "a.txt");
        key(&mut app, ' ');
        key(&mut app, ' ');
        key(&mut app, 'r');
        typed(&mut app, "\x15a2.txt\r"); // Ctrl+U で消して入力
        assert!(matches!(app.modal, Some(Modal::Input { purpose: InputPurpose::Rename(_), .. })), "2 つ目の名前変更が続く");
        typed(&mut app, "\x15b2.txt\r");
        assert!(app.modal.is_none());
        assert!(t.0.join("a2.txt").exists() && t.0.join("b2.txt").exists());
        assert!(!t.0.join("a.txt").exists());
    }

    /// ビューアの Space は次ページ、Shift+Space は前ページ（続く WM_CHAR の空白で次ページへ戻らない）
    #[test]
    fn viewer_shift_space_goes_to_previous_page() {
        let (t, mut app) = setup("vspace");
        let text: String = (1..=300).map(|i| format!("line{:03}\n", i)).collect();
        std::fs::write(t.0.join("long.txt"), text).unwrap();
        app.reload();
        goto(&mut app, "long.txt");
        key(&mut app, 'v');
        let first = screen(&mut app);
        assert!(first.contains("line001"));
        press(&mut app, VK_SPACE, false, false, Some(' '));
        let second = screen(&mut app);
        assert!(!second.contains("line001"));
        press(&mut app, VK_SPACE, false, false, Some(' '));
        assert!(screen(&mut app) != second);
        press(&mut app, VK_SPACE, false, true, Some(' '));
        assert_eq!(screen(&mut app), second);
        press(&mut app, VK_SPACE, false, true, Some(' '));
        assert_eq!(screen(&mut app), first);
        // 検索欄では Shift+Space も空白の入力
        typed(&mut app, "fa");
        press(&mut app, VK_SPACE, false, true, Some(' '));
        typed(&mut app, "b");
        assert!(screen(&mut app).contains("a b"));
    }

    /// ビューアで検索した文字列は保存され、次に開いたビューアでも ↑ で呼び出せる
    #[test]
    fn viewer_search_history_is_saved() {
        let (t, mut app) = setup("vsearch");
        goto(&mut app, "a.txt");
        key(&mut app, 'v');
        assert!(app.viewer.is_some());
        typed(&mut app, "fworld\r");
        let p = crate::config::search_history_path(&app.cfg_path);
        assert_eq!(crate::config::load_history(&p).unwrap(), ["world"]);
        typed(&mut app, "fhello\r\x1b");
        assert!(app.viewer.is_none());
        assert_eq!(crate::config::load_history(&p).unwrap(), ["world", "hello"]);
        // 別の fdmodoki が書いた分も残す
        crate::config::save_history(&p, &["other".into(), "world".into(), "hello".into()]);
        key(&mut app, 'v');
        typed(&mut app, "fworld\r");
        assert_eq!(crate::config::load_history(&p).unwrap(), ["other", "hello", "world"]);
        typed(&mut app, "f");
        press(&mut app, VK_UP, false, false, None);
        press(&mut app, VK_UP, false, false, None);
        assert_eq!(app.viewer.as_ref().unwrap().searching.as_ref().unwrap().text(), "hello");
        assert!(t.0.join("search_history.txt").exists());
        assert!(!t.0.join("execution_history.txt").exists(), "検索では実行の履歴を作らない");
        key(&mut app, '\x1b'); // 検索欄を閉じる
        assert!(app.viewer.as_ref().unwrap().searching.is_none());
        // 前後の空白も検索語のうち
        typed(&mut app, "f  hello  \r");
        assert_eq!(crate::config::load_search_history(&p).unwrap().last().map(String::as_str), Some("  hello  "));
        // 読めないとき（ここではディレクトリになっている）は書き換えず、保存できたときにまとめて足す
        let saved = std::fs::read(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        std::fs::create_dir(&p).unwrap();
        typed(&mut app, "fa1\rfa2\r");
        assert!(p.is_dir());
        assert_eq!(app.search_hist.last().map(String::as_str), Some("a2"), "この fdmodoki の中では使える");
        std::fs::remove_dir(&p).unwrap();
        std::fs::write(&p, &saved).unwrap();
        typed(&mut app, "fa3\r");
        let list = crate::config::load_search_history(&p).unwrap();
        assert_eq!(list, ["other", "hello", "world", "  hello  ", "a1", "a2", "a3"]);
    }

    #[test]
    fn new_file_date_and_columns() {
        let (t, mut app) = setup("misc");
        key(&mut app, 'n');
        typed(&mut app, "new.txt\r");
        assert!(t.0.join("new.txt").exists());
        assert_eq!(app.cur().unwrap().disp, "new.txt");
        // 既存は上書きしない
        std::fs::write(t.0.join("keep.txt"), "KEEP").unwrap();
        key(&mut app, 'n');
        typed(&mut app, "keep.txt\r");
        assert_eq!(std::fs::read_to_string(t.0.join("keep.txt")).unwrap(), "KEEP");
        // DEL / INS（再配置）は未実装：一覧もディスクも変えない
        app.reload();
        goto(&mut app, "a.txt");
        let n = app.entries.len();
        press(&mut app, VK_DELETE, false, false, None);
        press(&mut app, VK_INSERT, false, false, None);
        assert_eq!(app.entries.len(), n);
        assert_eq!(app.cur().unwrap().disp, "a.txt");
        assert!(t.0.join("a.txt").exists());
        // . で日付表示切替、数字で列数
        key(&mut app, '.');
        assert!(screen(&mut app).contains("作成日"));
        key(&mut app, '3');
        assert_eq!(app.columns, 3);
    }

    #[test]
    fn typing_replaces_preselected_path() {
        let (t, mut app) = setup("sel");
        // L: 現在のパスが選択状態。最初の文字で全体が置き換わる
        key(&mut app, 'l');
        let dest = disp_path(&t.0.join("sub"));
        typed(&mut app, &dest);
        if let Some(Modal::Input { edit, .. }) = &app.modal {
            assert_eq!(edit.text(), dest);
        } else {
            panic!("入力欄が開かない");
        }
        key(&mut app, '\r');
        assert_eq!(app.cwd, fsutil::normalize(&t.0.join("sub")));
        // ←で選択を解除すると、既存の値に続けて入力できる
        key(&mut app, 'l');
        press(&mut app, VK_END, false, false, None);
        typed(&mut app, "x");
        if let Some(Modal::Input { edit, .. }) = &app.modal {
            assert_eq!(edit.text(), format!("{}x", disp_path(&app.cwd)));
        }
        key(&mut app, '\x1b');
        // コピー先の入力も同様に置き換わる
        key(&mut app, '\x08');
        goto(&mut app, "a.txt");
        key(&mut app, 'c');
        typed(&mut app, "sub");
        if let Some(Modal::Input { edit, .. }) = &app.modal {
            assert_eq!(edit.text(), "sub");
        } else {
            panic!("コピー先の入力欄が開かない");
        }
        key(&mut app, '\x1b');
        // Delete で選択中の値を消す
        key(&mut app, 'l');
        press(&mut app, VK_DELETE, false, false, None);
        if let Some(Modal::Input { edit, .. }) = &app.modal {
            assert_eq!(edit.text(), "");
        }
    }

    #[test]
    fn columns_up_to_nine_survive_restart() {
        let (t, mut app) = setup("col");
        key(&mut app, '8');
        assert_eq!(app.columns, 8);
        // save_config と同じ値の受け渡し（実際の設定ファイルには書かない）
        let mut cfg = app.cfg.clone();
        cfg.columns = app.columns;
        cfg.last_dir = disp_path(&t.0);
        let app2 = App::new(cfg);
        assert_eq!(app2.columns, 8);
    }

    #[test]
    fn page_keys_and_quit() {
        let (_t, mut app) = setup("page");
        press(&mut app, VK_F12, false, false, None);
        assert_eq!(app.cursor, app.entries.len() - 1);
        press(&mut app, 'T' as u16, true, false, Some('\x14'));
        assert_eq!(app.cursor, 0);
        press(&mut app, 'X' as u16, true, false, Some('\x18'));
        assert_eq!(app.cursor, 1);
        press(&mut app, 'E' as u16, true, false, Some('\x05'));
        assert_eq!(app.cursor, 0);
        // Esc で終了確認、Y で終了
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(matches!(app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Quit, .. })));
        assert!(matches!(app.on_char('y'), Outcome::Quit));
        // ヘルプが描画できる
        key(&mut app, '?');
        assert!(screen(&mut app).contains("WinFD"));
        // 見出しでどの版か分かる
        assert!(screen(&mut app).contains(&format!("fdmodoki {}", env!("CARGO_PKG_VERSION"))));
        // 未実装の機能はその旨を表示
        typed(&mut app, "\x1b");
        key(&mut app, 't');
        assert!(app.status.as_ref().unwrap().0.contains("未実装"));
    }

    /// 画面のうち text が書かれているところの最初の文字の色（見つからなければ None）
    fn attr_of(app: &mut App, text: &str) -> Option<crate::grid::Attr> {
        attr_in(app, 100, 30, text)
    }

    fn attr_in(app: &mut App, cols: usize, rows: usize, text: &str) -> Option<crate::grid::Attr> {
        let mut g = Grid::new(cols, rows);
        app.draw(&mut g);
        for y in 0..g.rows {
            let cells: Vec<_> = g.cells[y * g.cols..(y + 1) * g.cols].iter().filter(|c| !c.cont).collect();
            let row: Vec<char> = cells.iter().map(|c| c.ch).collect();
            let want: Vec<char> = text.chars().collect();
            if let Some(i) = row.windows(want.len()).position(|w| w == want.as_slice()) {
                return Some(cells[i].attr);
            }
        }
        None
    }

    /// 確認ダイアログは選んでいるボタンが分かり、←→ / Tab で切り替えて Enter で決める
    #[test]
    fn confirm_buttons_show_selection() {
        let (t, mut app) = setup("buttons");
        // 終了確認：既定は「はい」
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert_eq!(attr_of(&mut app, "[Y] はい"), Some(attr::CURSOR));
        assert_eq!(attr_of(&mut app, "[N] いいえ"), Some(attr::DIALOG));
        // ← で「いいえ」に。Enter では終わらずに閉じる
        press(&mut app, VK_LEFT, false, false, None);
        assert_eq!(attr_of(&mut app, "[N] いいえ"), Some(attr::CURSOR));
        assert_eq!(attr_of(&mut app, "[Y] はい"), Some(attr::DIALOG));
        assert!(matches!(app.on_char('\r'), Outcome::None));
        assert!(app.modal.is_none());
        // Tab でも切り替わる
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        app.on_char('\t');
        assert_eq!(attr_of(&mut app, "[N] いいえ"), Some(attr::CURSOR));
        app.on_char('\t');
        assert!(matches!(app.on_char('\r'), Outcome::Quit));

        // ごみ箱へ移すとき（既定）は「はい」を選んでいる
        let f = t.0.join("b.txt");
        app.modal = None;
        assert!(app.cfg.delete_recycle);
        app.confirm_delete(vec![f.clone()], "削除");
        assert!(attr_of(&mut app, "ごみ箱へ移します").is_some());
        assert_eq!(attr_of(&mut app, "[Y] はい"), Some(attr::CURSOR));
        // 確認画面で決めた削除のしかた（完全に削除するものは無し）を持っておき、実行時に判定し直さない
        assert!(matches!(&app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Delete { permanent, .. }, .. }) if permanent.is_empty()));
        app.on_char('n');
        // 完全に消すとき：元に戻せないので既定は「いいえ」。Enter では消さない
        app.cfg.delete_recycle = false;
        app.confirm_delete(vec![f.clone()], "削除");
        assert!(matches!(&app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Delete { permanent, .. }, .. }) if permanent == &vec![f.clone()]));
        assert!(attr_of(&mut app, "完全に削除します").is_some());
        assert_eq!(attr_of(&mut app, "[N] いいえ"), Some(attr::CURSOR));
        app.on_char('\r');
        assert!(app.modal.is_none() && f.exists());
        // → で「はい」にして Enter で削除
        app.confirm_delete(vec![f.clone()], "削除");
        press(&mut app, VK_RIGHT, false, false, None);
        assert_eq!(attr_of(&mut app, "[Y] はい"), Some(attr::CURSOR));
        app.on_char('\r');
        wait_job(&mut app);
        assert!(!f.exists());

        // 上書き確認：初めは「同名はコピーしない」、OK ボタンを選んでいる
        let info = || crate::ops::FileInfo { size: 1, modified: None };
        let q = crate::ops::Question { src: t.0.join("a.txt"), dst: t.0.join("c.md"), src_info: info(), dst_info: info(), same: false, dir: false };
        app.modal = Some(Modal::Conflict { q: q.clone(), sel: CONFLICT_SKIP, btn: 0 });
        assert_eq!(attr_of(&mut app, "● 同名はコピーしない(N)"), Some(attr::DIALOG_HI));
        assert_eq!(attr_of(&mut app, "OK(Y)"), Some(attr::CURSOR));
        // ↑ で上の決め方、文字キーでも選べる。→ でボタンを移す
        press(&mut app, VK_UP, false, false, None);
        assert_eq!(attr_of(&mut app, "● 上書きコピー(O)"), Some(attr::DIALOG_HI));
        app.on_char('b');
        assert_eq!(attr_of(&mut app, "● サイズが大きい場合にコピー(B)"), Some(attr::DIALOG_HI));
        press(&mut app, VK_RIGHT, false, false, None);
        assert_eq!(attr_of(&mut app, "以降全てOK(A)"), Some(attr::CURSOR));
        // 名前を変えてコピーを選んで Enter：名前の入力へ。Esc で戻る
        app.on_char('r');
        press(&mut app, VK_LEFT, false, false, None);
        app.on_char('\r');
        assert!(matches!(app.modal, Some(Modal::RenameCopy { all: false, .. })));
        assert_eq!(app.conflict_sel, CONFLICT_RENAME);
        app.on_char('\x15'); // Ctrl+U で消して正規表現を打つ
        for c in "/\\.md$/_old.md/".chars() {
            app.on_char(c);
        }
        assert!(attr_of(&mut app, "→ c_old.md").is_some());
        press(&mut app, VK_DOWN, false, false, None);
        assert!(attr_of(&mut app, "→ C_OLD.MD").is_some());
        // 誤った正規表現では閉じない
        app.on_char('\x15');
        for c in "/[/x/".chars() {
            app.on_char(c);
        }
        assert!(attr_of(&mut app, "正規表現の誤り").is_some());
        app.on_char('\r');
        assert!(matches!(app.modal, Some(Modal::RenameCopy { .. })));
        app.on_char('\x1b');
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_RENAME, .. })));
        // 同じファイルのときは上書きの仕方を選べない
        app.modal = Some(Modal::Conflict { q: crate::ops::Question { same: true, ..q.clone() }, sel: CONFLICT_SKIP, btn: 0 });
        assert_eq!(attr_of(&mut app, "○ 上書きコピー(O)"), Some(attr::DIM));
        app.on_char('o');
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_SKIP, .. })));
        press(&mut app, VK_UP, false, false, None);
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_RENAME, .. })));
        // 同名のディレクトリ：名前を変える・中へ・しないだけ
        let qd = crate::ops::Question { src: t.0.join("sub"), dst: t.0.join("sub.v1"), dir: true, ..q.clone() };
        app.modal = Some(Modal::Conflict { q: qd.clone(), sel: CONFLICT_SKIP, btn: 0 });
        assert!(attr_of(&mut app, "同名のディレクトリ").is_some());
        assert!(attr_of(&mut app, "'sub.v1' ディレクトリがあります").is_some());
        assert!(!screen(&mut app).contains("新しい日付をコピー"), "選べない仕方は出さない");
        assert!(attr_of(&mut app, "○ 別の名前で丸ごとコピー(R)").is_some());
        assert!(attr_of(&mut app, "○ 今あるディレクトリへ重ねてコピー(O)").is_some());
        assert_eq!(attr_of(&mut app, "● このディレクトリはコピーしない(N)"), Some(attr::DIALOG_HI));
        assert!(attr_of(&mut app, "このディレクトリは何もコピーしません").is_some());
        assert!(!screen(&mut app).contains("              1 バイト"));
        press(&mut app, VK_UP, false, false, None);
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_OVERWRITE, .. })));
        assert!(attr_of(&mut app, "1 つずつ尋ね、コピー先にしか無いファイルは残します").is_some());
        press(&mut app, VK_UP, false, false, None);
        assert!(attr_of(&mut app, "（名前は次の画面で入力します）").is_some());
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_RENAME, .. })));
        press(&mut app, VK_UP, false, false, None);
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_SKIP, .. })));
        app.on_char('r');
        app.on_char('\r');
        let Some(Modal::RenameCopy { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), "sub.v1");
        // 同じディレクトリなら、中へも選べない
        app.modal = Some(Modal::Conflict { q: crate::ops::Question { same: true, ..qd }, sel: CONFLICT_SKIP, btn: 0 });
        assert!(attr_of(&mut app, "コピー元と同じディレクトリです").is_some());
        press(&mut app, VK_UP, false, false, None);
        assert!(matches!(app.modal, Some(Modal::Conflict { sel: CONFLICT_RENAME, .. })));
        // 画面が低くても、ボタンと選んでいる仕方は見える
        app.modal = Some(Modal::Conflict { q: q.clone(), sel: CONFLICT_SKIP, btn: 1 });
        for rows in [6, 8, 12, 16, 19] {
            assert_eq!(attr_in(&mut app, 80, rows, "以降全てOK(A)"), Some(attr::CURSOR), "rows {}", rows);
            assert_eq!(attr_in(&mut app, 80, rows, "● 同名はコピーしない(N)"), Some(attr::DIALOG_HI), "rows {}", rows);
        }
        assert!(attr_in(&mut app, 80, 12, "コピー元").is_some());
        assert!(attr_in(&mut app, 80, 20, "↑↓:仕方").is_some());
        app.on_char('r');
        app.on_char('\r');
        app.on_char('\x15');
        for c in "/c/d/".chars() {
            app.on_char(c);
        }
        for rows in [6, 8, 10] {
            assert!(attr_in(&mut app, 80, rows, "→ d.md").is_some(), "rows {}", rows);
            assert!(attr_in(&mut app, 80, rows, "/c/d/").is_some(), "rows {}", rows);
        }
    }
    fn wait_job(app: &mut App) {
        let t0 = std::time::Instant::now();
        while app.job.is_some() {
            app.tick();
            assert!(t0.elapsed() < std::time::Duration::from_secs(60), "ジョブが終わらない");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn pack_and_unpack_keys() {
        let (t, mut app) = setup("pack");
        // P: 既定の名前は「<名前>.zip」、拡張子の前にカーソル。拡張子を省いても .zip になる
        goto(&mut app, "sub");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        goto(&mut app, "a.txt");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        key(&mut app, 'p');
        let sc = screen(&mut app);
        assert!(sc.contains("2 項目 を圧縮"), "{}", sc);
        typed(&mut app, "\x15arc\r");
        wait_job(&mut app);
        assert!(app.status.as_ref().map(|s| s.0.contains("圧縮完了")).unwrap_or(false), "{:?}", app.status.as_ref().map(|s| &s.0));
        assert!(t.0.join("arc.zip").is_file());
        // ZIP 以外の形式は作れない
        goto(&mut app, "b.txt");
        key(&mut app, 'p');
        assert!(screen(&mut app).contains("b.zip"));
        typed(&mut app, "\x15x.7z\r");
        assert!(app.status.as_ref().unwrap().0.contains("ZIP"));
        assert!(!t.0.join("x.7z").exists());
        // 名前にパスを書いて別の場所に作れる。ディレクトリ名は Tab で補完（名前の前で補完すると後ろの名前は残る）
        std::fs::create_dir_all(t.0.join("outbox")).unwrap();
        goto(&mut app, "b.txt");
        key(&mut app, 'p');
        press(&mut app, VK_HOME, false, false, None);
        let root = disp_path(&fsutil::normalize(&t.0));
        typed(&mut app, &format!("{}\\outb\t", root));
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), format!("{}\\outbox\\b.zip", root));
        typed(&mut app, "\r");
        wait_job(&mut app);
        assert!(t.0.join("outbox").join("b.zip").is_file(), "{:?}", app.status.as_ref().map(|s| &s.0));
        // 作成先のディレクトリが無ければ作らない
        key(&mut app, 'p');
        typed(&mut app, "\x15nowhere\\c.zip\r");
        assert!(app.status.as_ref().unwrap().0.contains("作成先のディレクトリがありません"));
        assert!(!t.0.join("nowhere").exists());
        // U: 書庫でなければ案内だけ
        goto(&mut app, "b.txt");
        key(&mut app, 'u');
        assert!(app.modal.is_none());
        // F10 で解凍。解凍先が無ければ作成を確認
        goto(&mut app, "arc.zip");
        press(&mut app, VK_F10, false, false, None);
        typed(&mut app, "\x15out\r");
        assert!(screen(&mut app).contains("作成して続行しますか"));
        key(&mut app, 'y');
        wait_job(&mut app);
        assert_eq!(std::fs::read_to_string(t.0.join("out").join("a.txt")).unwrap(), "hello\nworld\n");
        assert!(t.0.join("out").join("sub").is_dir());
    }

    fn names(app: &App) -> Vec<String> {
        app.entries.iter().map(|e| e.disp.clone()).collect()
    }

    #[test]
    fn browse_zip_and_view_entries() {
        use std::io::Write;
        let (t, mut app) = setup("arczip");
        {
            let f = std::fs::File::create(t.0.join("arc.zip")).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let o = zip::write::SimpleFileOptions::default();
            z.add_directory("docs/", o).unwrap();
            z.start_file("docs/日本語.txt", o).unwrap();
            z.write_all("中の文書です\n2 行目\n".as_bytes()).unwrap();
            // フォルダの項目が無くても途中のフォルダを作る
            z.start_file("docs/deep/x.txt", o).unwrap();
            z.write_all(b"X").unwrap();
            z.start_file("a.txt", o).unwrap();
            z.write_all(b"inner a").unwrap();
            z.start_file("../evil.txt", o).unwrap();
            z.write_all(b"E").unwrap();
            z.finish().unwrap();
        }
        app.reload();
        goto(&mut app, "arc.zip");
        key(&mut app, '\r');
        assert!(app.arc.is_some());
        let mut n = names(&app);
        n.sort();
        assert_eq!(n, ["..", "a.txt", "docs"]);
        // 危険な名前の項目は表示しない旨
        assert!(app.status.as_ref().unwrap().0.contains("1 個"), "{:?}", app.status);
        let sc = screen(&mut app);
        assert!(sc.contains("[書庫・読むだけ]") && sc.contains("arc.zip"), "{}", sc);
        assert!(app.title().contains("arc.zip"));

        // 書庫の中では変更する操作は使えない（同じ名前の実在のファイルに触れない）
        goto(&mut app, "a.txt");
        key(&mut app, 'd');
        assert!(app.modal.is_none());
        assert!(app.status.as_ref().unwrap().0.contains("書庫の中では使えません"));
        press(&mut app, VK_F4, false, false, None);
        press(&mut app, VK_F4, false, true, None);
        key(&mut app, 'r');
        key(&mut app, 'm');
        key(&mut app, 'k');
        assert!(app.modal.is_none() && app.job.is_none());
        assert_eq!(std::fs::read_to_string(t.0.join("a.txt")).unwrap(), "hello\nworld\n");

        // V で書庫の中のファイルを表示
        key(&mut app, 'v');
        assert!(app.viewer.is_some());
        assert!(screen(&mut app).contains("inner a"));
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(app.viewer.is_none());

        // フォルダへ入り、Enter で表示
        goto(&mut app, "docs");
        key(&mut app, '\r');
        let mut n = names(&app);
        n.sort();
        assert_eq!(n, ["..", "deep", "日本語.txt"]);
        assert!(app.title().contains(r"arc.zip\docs"));
        goto(&mut app, "日本語.txt");
        key(&mut app, '\r');
        let sc = screen(&mut app);
        assert!(sc.contains("中の文書です") && sc.contains(r"arc.zip\docs\日本語.txt"), "{}", sc);
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        goto(&mut app, "deep");
        key(&mut app, '\r');
        assert_eq!(names(&app), ["..", "x.txt"]);
        // BS で上へ（出てきたフォルダにカーソル）、書庫の一番上からは書庫を出る
        key(&mut app, '\x08');
        assert_eq!(app.cur().unwrap().disp, "deep");
        key(&mut app, '\x08');
        assert_eq!(app.cur().unwrap().disp, "docs");
        goto(&mut app, "..");
        key(&mut app, '\r');
        assert!(app.arc.is_none());
        assert_eq!(app.cur().unwrap().disp, "arc.zip");
        assert!(names(&app).contains(&"pic.png".to_string()));
        // Esc は書庫の中のどこからでも書庫を出る（fdmodoki は終了しない）
        key(&mut app, '\r');
        goto(&mut app, "docs");
        key(&mut app, '\r');
        assert!(app.arc.is_some());
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(app.arc.is_none() && app.modal.is_none());
        assert_eq!(app.cur().unwrap().disp, "arc.zip");
        // 書庫でないファイルは Enter で書庫に入らない
        goto(&mut app, "a.txt");
        key(&mut app, '\r');
        assert!(app.arc.is_none() && app.viewer.is_some());
    }

    #[test]
    fn quick_access_and_home_dir() {
        let (t, mut app) = setup("quick");
        let root = fsutil::normalize(&t.0);
        let sub = fsutil::normalize(&t.0.join("sub"));
        // 既定では Q は終了（確認）、Ctrl+Q も終了
        key(&mut app, 'q');
        assert!(matches!(app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Quit, .. })));
        typed(&mut app, "n");
        press(&mut app, 'Q' as u16, true, false, Some('\x11'));
        assert!(matches!(app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Quit, .. })));
        typed(&mut app, "n");
        // q_key=quick なら Q でクイックアクセス
        app.cfg.q_key = "quick".into();
        app.go(sub.clone(), None);
        key(&mut app, 'q');
        assert!(matches!(app.modal, Some(Modal::Menu { purpose: MenuPurpose::Quick, .. })));
        // + では登録しない。Ins で今のディレクトリを登録（キー W で）
        typed(&mut app, "+");
        assert!(matches!(app.modal, Some(Modal::Menu { purpose: MenuPurpose::Quick, .. })));
        press(&mut app, VK_INSERT, false, false, None);
        assert!(matches!(app.modal, Some(Modal::Input { purpose: InputPurpose::QuickAdd(_), .. })));
        typed(&mut app, "w\r");
        assert_eq!(app.cfg.quick.get(&'W').map(String::as_str), Some(disp_path(&sub).as_str()));
        // 保存されている
        let saved = Config::load_from(&app.cfg_path);
        assert_eq!(saved.quick.get(&'W'), app.cfg.quick.get(&'W'));
        assert!(std::fs::read_to_string(&app.cfg_path).unwrap().contains("quick_w="));
        // 別の場所から Q → W で移動
        app.go(root.clone(), None);
        key(&mut app, 'q');
        typed(&mut app, "w");
        assert_eq!(app.cwd, sub);
        // Del で削除
        key(&mut app, 'q');
        press(&mut app, VK_DELETE, false, false, None);
        assert!(app.cfg.quick.is_empty());
        assert!(matches!(app.modal, Some(Modal::Menu { purpose: MenuPurpose::Quick, .. })), "削除後も一覧のまま");
        typed(&mut app, "\x1b");
        assert!(Config::load_from(&app.cfg_path).quick.is_empty());
        // 設定ファイルに書いたものも使える
        let mut c = Config::default();
        c.quick.insert('1', disp_path(&root));
        c.save_to(&app.cfg_path);
        assert_eq!(Config::load_from(&app.cfg_path).quick.get(&'1').map(String::as_str), Some(disp_path(&root).as_str()));
        // Ctrl+Home: ホームが無ければルート、あればホームへ
        app.cfg.home_dir = String::new();
        press(&mut app, VK_HOME, true, false, None);
        assert_eq!(app.cwd.parent(), None);
        app.cfg.home_dir = disp_path(&sub);
        press(&mut app, VK_HOME, true, false, None);
        assert_eq!(app.cwd, sub);
    }

    #[test]
    fn quick_access_without_key() {
        let (t, mut app) = setup("quicknokey");
        let root = fsutil::normalize(&t.0);
        let sub = fsutil::normalize(&t.0.join("sub"));
        app.cfg.q_key = "quick".into();
        app.go(sub.clone(), None);
        // キーを打たずに Enter でキーなしの登録
        key(&mut app, 'q');
        press(&mut app, VK_INSERT, false, false, None);
        typed(&mut app, "\r");
        assert_eq!(app.cfg.quick_dirs, vec![disp_path(&sub)]);
        assert!(app.cfg.quick.is_empty());
        let text = std::fs::read_to_string(&app.cfg_path).unwrap();
        assert!(text.contains(&format!("quick={}", disp_path(&sub))), "{text}");
        assert_eq!(Config::load_from(&app.cfg_path).quick_dirs, vec![disp_path(&sub)]);
        // 同じ場所をもう一度登録しても増えない
        key(&mut app, 'q');
        press(&mut app, VK_INSERT, false, false, None);
        typed(&mut app, "\r");
        assert_eq!(app.cfg.quick_dirs.len(), 1);
        // 一覧では [ ] で表示し、カーソルを合わせて Enter で開く
        app.go(root.clone(), None);
        key(&mut app, 'q');
        // （一時フォルダのパスが長いと表示では省略されるので、名前は項目で確かめる）
        assert!(screen(&mut app).contains("[ ] "));
        let Some(Modal::Menu { items, .. }) = &app.modal else { panic!() };
        assert!(items.iter().any(|it| it.key == NO_KEY && it.label == disp_path(&sub)));
        let i = items.iter().position(|it| it.key == NO_KEY).unwrap();
        for _ in 0..i {
            press(&mut app, VK_DOWN, false, false, None);
        }
        // スペースなどの文字ではキーなしの項目は選ばれない
        key(&mut app, ' ');
        assert!(app.modal.is_some());
        key(&mut app, '\r');
        assert_eq!(app.cwd, sub);
        // キーを付けて登録し直すと、キーなしの登録はキー付きに移る
        key(&mut app, 'q');
        press(&mut app, VK_INSERT, false, false, None);
        typed(&mut app, "k\r");
        assert!(app.cfg.quick_dirs.is_empty());
        assert_eq!(app.cfg.quick.get(&'K').map(String::as_str), Some(disp_path(&sub).as_str()));
        // キーなしの登録を Del で削除
        app.update_cfg(|c| c.quick_dirs.push(disp_path(&root)));
        key(&mut app, 'q');
        let Some(Modal::Menu { items, .. }) = &app.modal else { panic!() };
        let i = items.iter().position(|it| it.key == NO_KEY).unwrap();
        for _ in 0..i {
            press(&mut app, VK_DOWN, false, false, None);
        }
        press(&mut app, VK_DELETE, false, false, None);
        assert!(app.cfg.quick_dirs.is_empty());
        assert!(!std::fs::read_to_string(&app.cfg_path).unwrap().contains("\nquick="));
    }

    #[test]
    fn entering_directory_puts_cursor_on_parent() {
        let (_t, mut app) = setup("enterdir");
        goto(&mut app, "sub");
        key(&mut app, '\r');
        assert_eq!(app.cur().unwrap().disp, "..");
        // 親に戻ると、出てきたディレクトリにカーソル
        key(&mut app, '\x08');
        assert_eq!(app.cur().unwrap().disp, "sub");
    }

    #[test]
    fn sort_menu_date_is_t() {
        let (_t, mut app) = setup("sortt");
        key(&mut app, 's');
        assert!(screen(&mut app).contains("[T] 日付順"));
        key(&mut app, 't');
        assert!(app.sort == SortKey::Date);
    }

    #[test]
    fn tab_completes_paths() {
        let (t, mut app) = setup("complete");
        std::fs::create_dir_all(t.0.join("subway")).unwrap();
        std::fs::create_dir_all(t.0.join("my dir")).unwrap();
        let input = |app: &App| match &app.modal {
            Some(Modal::Input { edit, .. }) => edit.text(),
            _ => panic!("入力欄がありません"),
        };
        // L: ディレクトリだけ。続けて Tab で次の候補、Shift+Tab で前へ
        typed(&mut app, "lsu\t");
        assert_eq!(input(&app), "sub\\");
        key(&mut app, '\t');
        assert_eq!(input(&app), "subway\\");
        press(&mut app, VK_TAB, false, true, Some('\t'));
        assert_eq!(input(&app), "sub\\");
        // 補完のあとに続けて打てる
        typed(&mut app, "\r");
        assert_eq!(app.cwd, fsutil::normalize(&t.0.join("sub")));
        // 絶対パスの途中から
        let root = disp_path(&fsutil::normalize(&t.0));
        key(&mut app, 'l');
        typed(&mut app, &format!("{}\\b", root));
        key(&mut app, '\t');
        assert_eq!(input(&app), format!("{}\\b", root), "ディレクトリだけが候補（b.txt は出ない）");
        typed(&mut app, "\x1b");
        // コマンドラインではファイルも候補。空白を含む名前は "…" で囲む
        app.go(fsutil::normalize(&t.0), None);
        typed(&mut app, "hnotepad a\t");
        assert_eq!(input(&app), "notepad a.txt");
        key(&mut app, '\x15');
        typed(&mut app, "dir my\t");
        assert_eq!(input(&app), "dir \"my dir\\\"");
        typed(&mut app, "\x1b");
    }

    #[test]
    fn directory_history_is_saved() {
        let (t, mut app) = setup("dirhist");
        let root = fsutil::normalize(&t.0);
        let sub = fsutil::normalize(&t.0.join("sub"));
        app.go(sub.clone(), None);
        app.go(root.clone(), None);
        // L の ↑ で行ったことのある場所（今いる場所は除く）
        key(&mut app, 'l');
        press(&mut app, VK_UP, false, false, None);
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), disp_path(&sub));
        typed(&mut app, "\x1b");
        // 保存
        app.save_config();
        let h = crate::config::history_path(&app.cfg_path);
        assert_eq!(crate::config::load_history(&h).unwrap(), vec![disp_path(&sub), disp_path(&root)]);
        // 別の fdmodoki が書いた分は消さずに合わせる（こちらで後から行った場所が新しい方）
        let other = r"X:\other".to_string();
        crate::config::save_history(&h, &[disp_path(&sub), other.clone(), disp_path(&root)]);
        app.go(sub.clone(), None);
        app.save_config();
        assert_eq!(crate::config::load_history(&h).unwrap(), vec![other.clone(), disp_path(&root), disp_path(&sub)]);
        // 設定 dir_history の数だけ、古い方を捨てる
        app.cfg.dir_history = 2;
        app.save_config();
        assert_eq!(crate::config::load_history(&h).unwrap(), vec![disp_path(&root), disp_path(&sub)]);
        // 履歴ファイルが読めないときは保存せず（空として上書きしない）、行った場所は次の保存に回す
        std::fs::remove_file(&h).unwrap();
        std::fs::create_dir(&h).unwrap();
        app.go(root.clone(), None);
        app.save_config();
        assert!(h.is_dir());
        std::fs::remove_dir(&h).unwrap();
        crate::config::save_history(&h, std::slice::from_ref(&other));
        app.save_config();
        assert_eq!(crate::config::load_history(&h).unwrap(), vec![other.clone(), disp_path(&root)]);
    }

    #[test]
    fn dest_input_offers_visited_directories() {
        let (t, mut app) = setup("desthist");
        let root = fsutil::normalize(&t.0);
        let sub = fsutil::normalize(&t.0.join("sub"));
        app.go(sub.clone(), None);
        app.go(root.clone(), None);
        goto(&mut app, "a.txt");
        // 初めは今いる場所。↑ で行ったことのあるディレクトリ（今いる場所は除く）
        key(&mut app, 'c');
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), disp_path(&root));
        press(&mut app, VK_UP, false, false, None);
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), disp_path(&sub));
        typed(&mut app, "\x1b");
        // 入力した行き先の方が新しい（先に出る）。同じ場所は 2 度出さない
        app.push_hist(Hist::Dest, r"X:\dest");
        app.push_hist(Hist::Dest, &disp_path(&sub));
        let h = app.hist(Hist::Dest);
        assert_eq!(h.iter().filter(|d| d.eq_ignore_ascii_case(&disp_path(&sub))).count(), 1);
        assert_eq!(h.last().map(String::as_str), Some(disp_path(&sub).as_str()));
        assert_eq!(h[h.len() - 2], r"X:\dest");
        // 初期値は、前に入力した行き先があっても今いる場所（前の行き先は ↑ で出す）
        key(&mut app, 'm');
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), disp_path(&root));
        press(&mut app, VK_UP, false, false, None);
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), disp_path(&sub));
        typed(&mut app, "\x1b");
        // 入力した行き先は移動履歴に入り、L の ↑ でも出る
        key(&mut app, 'l');
        press(&mut app, VK_UP, false, false, None);
        press(&mut app, VK_UP, false, false, None);
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), r"X:\dest");
        typed(&mut app, "\x1b");
        // 行き先を入力した後に移ったディレクトリは、その行き先より新しい（クイックアクセスで飛んだ後の M ↑ で前の場所）
        app.push_hist(Hist::Dest, r"X:\dest");
        app.go(sub.clone(), None);
        app.go(root.clone(), None);
        goto(&mut app, "a.txt");
        key(&mut app, 'm');
        for want in [disp_path(&sub), r"X:\dest".to_string()] {
            press(&mut app, VK_UP, false, false, None);
            let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
            assert_eq!(edit.text(), want);
        }
        typed(&mut app, "\x1b");
        // K で作ったディレクトリも、使ったものとして先に出る
        key(&mut app, 'k');
        typed(&mut app, "made\r");
        goto(&mut app, "a.txt");
        key(&mut app, 'm');
        for want in [disp_path(&root.join("made")), disp_path(&sub)] {
            press(&mut app, VK_UP, false, false, None);
            let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
            assert_eq!(edit.text(), want);
        }
        typed(&mut app, "\x1b");
        // 終了時に保存し、次に起動したときも L とコピー先の ↑ で一番新しい
        app.save_history();
        let saved = crate::config::load_history(&crate::config::history_path(&app.cfg_path)).unwrap();
        assert_eq!(saved.last().map(String::as_str), Some(disp_path(&root.join("made")).as_str()));
        assert!(saved.iter().any(|d| d == r"X:\dest"));
        key(&mut app, 'l');
        press(&mut app, VK_UP, false, false, None);
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), disp_path(&root.join("made")));
        typed(&mut app, "\x1b");
        // 相対パスで入力した行き先は、今いる場所から解決した場所だけが入る（"\sub" は入らない）
        goto(&mut app, "a.txt");
        key(&mut app, 'c');
        typed(&mut app, "sub\r");
        wait_job(&mut app);
        let h = app.hist(Hist::Dest);
        assert!(!h.iter().any(|d| d.eq_ignore_ascii_case(r"\sub")), "{h:?}");
        let saved = { app.save_history(); crate::config::load_history(&crate::config::history_path(&app.cfg_path)).unwrap() };
        assert_eq!(saved.last().map(String::as_str), Some(disp_path(&sub).as_str()));
        assert!(!saved.iter().any(|d| d.eq_ignore_ascii_case(r"\sub")));
    }

    #[test]
    fn attribute_colors() {
        let (_t, mut app) = setup("attrcolor");
        let i = app.entries.iter().position(|e| e.disp == "a.txt").unwrap();
        let d = app.entries.iter().position(|e| e.disp == "sub").unwrap();
        app.cursor = app.entries.iter().position(|e| e.is_parent).unwrap();
        let color = |app: &mut App, idx: usize, attrs: u32| {
            let dir = app.entries[idx].is_dir;
            app.entries[idx].attrs = attrs | if dir { fsutil::ATTR_DIRECTORY } else { 0 };
            let mut g = Grid::new(60, 1);
            app.draw_entry(&mut g, idx, 0, 0, 60);
            g.cells[2].attr
        };
        use fsutil::{ATTR_ARCHIVE as A, ATTR_HIDDEN as H, ATTR_READONLY as R, ATTR_SYSTEM as S};
        assert_eq!(color(&mut app, i, S | H | R), attr::ATTR_S);
        assert_eq!(color(&mut app, i, H | R | A), attr::ATTR_H);
        assert_eq!(color(&mut app, i, R), attr::ATTR_R);
        assert_eq!(color(&mut app, i, A), attr::FILE);
        assert_eq!(color(&mut app, d, S), attr::ATTR_S);
        assert_eq!(color(&mut app, d, H), attr::ATTR_H);
        assert_eq!(color(&mut app, d, R), attr::ATTR_R);
        assert_eq!(color(&mut app, d, 0), attr::DIR);
        assert_eq!(crate::grid::PALETTE[attr::ATTR_S as usize].0, 0xFF00FF);
        assert_eq!(crate::grid::PALETTE[attr::ATTR_H as usize].0, 0x0000FF);
        assert_eq!(crate::grid::PALETTE[attr::ATTR_R as usize].0, 0x00FF00);
    }

    #[test]
    fn cursor_is_reverse_of_entry_color() {
        let (_t, mut app) = setup("cursorcolor");
        app.cfg.color_dir = 0x112233;
        app.cfg.color_file = 0x445566;
        app.cfg.color_hidden = 0x778899;
        let mut g = Grid::new(80, 20);
        app.draw(&mut g);
        let cur = |app: &mut App, name: &str| {
            app.cursor = app.entries.iter().position(|e| e.disp == name).unwrap();
            let mut g = Grid::new(60, 1);
            app.draw_entry(&mut g, app.cursor, 0, 0, 60);
            let a = g.cells[2].attr;
            (a, crate::grid::color(a))
        };
        // ディレクトリはディレクトリの色、ファイルはファイルの色の反転（文字は背景の黒）
        assert_eq!(cur(&mut app, "sub"), (attr::DIR | attr::REVERSE, (0x000000, 0x112233)));
        assert_eq!(cur(&mut app, "a.txt"), (attr::FILE | attr::REVERSE, (0x000000, 0x445566)));
        // 属性の色が付いたものはその色の反転
        let i = app.entries.iter().position(|e| e.disp == "a.txt").unwrap();
        app.entries[i].attrs = fsutil::ATTR_HIDDEN;
        assert_eq!(cur(&mut app, "a.txt").1, (0x000000, 0x778899));
        // 属性の色が付いたファイルはマークしても色を変えず、カーソルはその色の反転
        app.marks.insert(app.entries[i].name.clone());
        assert_eq!(cur(&mut app, "a.txt"), (attr::ATTR_H | attr::REVERSE, (0x000000, 0x778899)));
        for a in [fsutil::ATTR_SYSTEM, fsutil::ATTR_READONLY] {
            app.entries[i].attrs = a;
            assert_ne!(cur(&mut app, "a.txt").0, attr::CURSOR_MARKED);
        }
        // 実行ファイルも色を変えない
        app.entries[i].attrs = fsutil::ATTR_ARCHIVE;
        let x = app.entries.iter().position(|e| e.disp == "b.txt").unwrap();
        app.entries[x].disp = "b.exe".into();
        app.marks.insert(app.entries[x].name.clone());
        assert!(app.entries[x].is_exec());
        let mut g = Grid::new(60, 1);
        app.draw_entry(&mut g, x, 0, 0, 60);
        assert_eq!(g.cells[2].attr, attr::EXEC);
        // 属性の付いていない普通のファイルはマークの色、カーソルもマークのカーソル色
        app.entries[i].attrs = fsutil::ATTR_ARCHIVE;
        assert_eq!(cur(&mut app, "a.txt").0, attr::CURSOR_MARKED);
        app.cursor = 0;
        let mut g = Grid::new(60, 1);
        app.draw_entry(&mut g, i, 0, 0, 60);
        assert_eq!((g.cells[0].ch, g.cells[2].attr), ('*', attr::MARKED));
        // マークしたディレクトリは色を変えず * だけ付ける（カーソルもディレクトリの色の反転）
        let d = app.entries.iter().position(|e| e.disp == "sub").unwrap();
        app.marks.insert(app.entries[d].name.clone());
        let mut g = Grid::new(60, 1);
        app.draw_entry(&mut g, d, 0, 0, 60);
        assert_eq!((g.cells[0].ch, g.cells[2].attr), ('*', attr::DIR));
        app.entries[d].attrs |= fsutil::ATTR_HIDDEN;
        let mut g = Grid::new(60, 1);
        app.draw_entry(&mut g, d, 0, 0, 60);
        assert_eq!(g.cells[2].attr, attr::ATTR_H, "属性の色も残す");
        app.entries[d].attrs &= !fsutil::ATTR_HIDDEN;
        assert_eq!(cur(&mut app, "sub").0, attr::DIR | attr::REVERSE);
    }

    #[test]
    fn viewer_text_color() {
        let (_t, mut app) = setup("viewcolor");
        app.cfg.color_view = 0x123456;
        goto(&mut app, "a.txt");
        key(&mut app, 'v');
        assert!(app.viewer.is_some());
        let mut g = Grid::new(80, 10);
        app.draw(&mut g);
        // 本文（2 行目の "hello"）はビューアの色
        assert_eq!(g.cells[g.cols].ch, 'h');
        assert_eq!(g.cells[g.cols].attr, attr::VIEW);
        assert_eq!(crate::grid::color(attr::VIEW).0, 0x123456);
    }

    #[test]
    fn sort_groups_by_attribute() {
        let (_t, app) = setup("sortattr");
        let order = |sub: u32, by_attr: bool, key: SortKey, rev: bool| -> Vec<String> {
            let mut v = app.entries.clone();
            for e in v.iter_mut() {
                let a = match e.disp.as_str() {
                    "sub" => sub,
                    "b.txt" => fsutil::ATTR_SYSTEM | fsutil::ATTR_READONLY,
                    "pic.png" => fsutil::ATTR_HIDDEN,
                    "a.txt" => fsutil::ATTR_READONLY | fsutil::ATTR_ARCHIVE,
                    _ => fsutil::ATTR_ARCHIVE,
                };
                e.attrs = a | if e.is_dir { fsutil::ATTR_DIRECTORY } else { 0 };
            }
            fsutil::sort_entries(&mut v, key, rev, by_attr);
            v.iter().map(|e| e.disp.clone()).collect()
        };
        // S → H → R → 属性なし。属性なしのまとまりでもディレクトリが先
        assert_eq!(order(0, true, SortKey::Name, false), [".", "..", "b.txt", "pic.png", "a.txt", "sub", "c.md"]);
        // まとまりの中ではディレクトリ → ファイル
        assert_eq!(order(fsutil::ATTR_SYSTEM, true, SortKey::Name, false), [".", "..", "sub", "b.txt", "pic.png", "a.txt", "c.md"]);
        // 逆順でもまとまりの順は変えない
        let mut both = order(fsutil::ATTR_READONLY, true, SortKey::Name, true);
        assert_eq!(both, [".", "..", "b.txt", "pic.png", "sub", "a.txt", "c.md"]);
        // sort_attr=false なら今までどおり（ディレクトリ → ファイル）
        both = order(fsutil::ATTR_SYSTEM, false, SortKey::Name, false);
        assert_eq!(both, [".", "..", "sub", "a.txt", "b.txt", "c.md", "pic.png"]);
    }

    #[test]
    fn clock_format() {
        let t = fsutil::LocalTime { year: 2026, month: 3, day: 4, hour: 5, min: 6, sec: 7 };
        assert_eq!(format_clock("hh:mm", &t), "05:06");
        assert_eq!(format_clock("hh:mm:ss", &t), "05:06:07");
        assert_eq!(format_clock("yyyy/MM/dd HH:mm", &t), "2026/03/04 05:06");
        assert_eq!(format_clock("yy年MM月dd日", &t), "26年03月04日");
        let (_t, mut app) = setup("clock");
        app.cfg.clock = "hh:mm:ss".into();
        let now = app.clock_text();
        assert_eq!(now.len(), 8);
        assert!(screen(&mut app).lines().next().unwrap().contains(&now[..5]));
        app.cfg.clock = String::new();
        assert_eq!(app.clock_text(), "");
    }

    /// ネットワークドライブのものは、ごみ箱に移動できないので完全に削除すると確認に出す（FDMODOKI_TEST_NETDRIVE='Z:' のときだけ）
    #[test]
    fn delete_on_network_drive_says_not_recycled() {
        let Ok(drv) = std::env::var("FDMODOKI_TEST_NETDRIVE") else {
            test_note!("省略: FDMODOKI_TEST_NETDRIVE が未設定");
            return;
        };
        let (_t, mut app) = setup("netdel");
        assert!(app.cfg.delete_recycle);
        app.confirm_delete(vec![PathBuf::from(format!("{}\\nothing-here.txt", drv.trim_end_matches('\\')))], "削除");
        assert!(attr_of(&mut app, "ネットワークドライブのためごみ箱に移動できません").is_some());
        assert!(attr_of(&mut app, "完全に削除します").is_some());
        assert_eq!(attr_of(&mut app, "[N] いいえ"), Some(attr::CURSOR));
    }

    /// ごみ箱の無いドライブ（LMDisk の RAM ディスクなど）のものは、完全に削除すると確認に出す
    /// （FDMODOKI_TEST_NOBIN_DRIVE='L:' のときだけ）
    #[test]
    fn delete_on_drive_without_recycle_bin_says_not_recycled() {
        let Ok(drv) = std::env::var("FDMODOKI_TEST_NOBIN_DRIVE") else {
            test_note!("省略: FDMODOKI_TEST_NOBIN_DRIVE が未設定");
            return;
        };
        let drv = drv.trim_end_matches('\\').to_uppercase();
        let (_t, mut app) = setup("nobindel");
        assert!(app.cfg.delete_recycle);
        let p = PathBuf::from(format!("{}\\nothing-here.txt", drv));
        app.confirm_delete(vec![p.clone(), app.cwd.join("a.txt")], "削除");
        // 完全に削除するのは L: のものだけ。ほかはごみ箱へ移す（入らなければ消さない）
        assert!(matches!(&app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Delete { permanent, .. }, .. }) if permanent == &vec![p.clone()]));
        let sc = screen(&mut app);
        assert!(sc.contains(&format!("{}\\ にはごみ箱が無いためごみ箱に移動できません", drv)), "{}", sc);
        assert!(attr_of(&mut app, "完全に削除します").is_some());
        assert_eq!(attr_of(&mut app, "[N] いいえ"), Some(attr::CURSOR));
    }

    /// ネットワークドライブ上では Shift+Ctrl+C で UNC パスも選べる（FDMODOKI_TEST_NETDRIVE='Z:' のときだけ）
    #[test]
    fn clip_menu_offers_unc_on_network_drive() {
        let Ok(drv) = std::env::var("FDMODOKI_TEST_NETDRIVE") else {
            test_note!("省略: FDMODOKI_TEST_NETDRIVE が未設定");
            return;
        };
        let (_t, mut app) = setup("unc");
        app.go(PathBuf::from(format!("{}\\", drv.trim_end_matches('\\'))), None);
        let v = app.clip_text('V').expect("UNC にできない");
        assert!(v.starts_with(r"\\"), "{}", v);
        app.cursor = app.entries.iter().position(|e| !e.is_parent).unwrap_or(0);
        if !app.cur().unwrap().is_parent {
            let u = app.clip_text('U').unwrap();
            assert!(u.starts_with(&v.trim_end_matches('\\').to_string()), "{} / {}", u, v);
        }
        press(&mut app, 'C' as u16, true, true, Some('\x03'));
        let Some(Modal::Menu { items, .. }) = &app.modal else { panic!() };
        assert!(items.iter().any(|i| i.key == 'V' && i.label.contains(r"\\")));
        test_note!("UNC: {}", v);
    }

    #[test]
    fn drive_letter_input_and_clip_menu() {
        let (t, mut app) = setup("drv");
        let sub = fsutil::normalize(&t.0.join("sub"));
        // ドライブ変更で "c" / "C" / "c:" は C: ドライブで今いる場所
        for input in ["c", "C", "c:"] {
            app.drive_dirs.insert('C', sub.clone());
            key(&mut app, 'l');
            // Ctrl+A で全選択してから打つと置き換わる
            typed(&mut app, "\x01");
            typed(&mut app, &format!("{}\r", input));
            assert_eq!(app.cwd, sub, "{}", input);
            app.go_parent();
        }
        // コピー先の "c:" も同じ。"c" だけはパス（今のディレクトリの c）として扱う
        app.drive_dirs.insert('C', sub.clone());
        assert_eq!(app.drive_dir_of("c:", false), Some(sub.clone()));
        assert_eq!(app.drive_dir_of("c", false), None);
        assert_eq!(app.drive_dir_of("cc", true), None);
        // Shift+Ctrl+C：コピーされる内容をメニューに表示。ローカルのドライブでは UNC の項目は出さない
        goto(&mut app, "a.txt");
        press(&mut app, 'C' as u16, true, true, Some('\x03'));
        let Some(Modal::Menu { items, .. }) = &app.modal else { panic!("メニューが出ない") };
        assert!(items.iter().any(|i| i.key == 'N' && i.label.contains("a.txt")));
        assert!(items.iter().any(|i| i.key == 'F' && i.label.contains(r"\a.txt")));
        assert!(items.iter().any(|i| i.key == 'B' && i.label.ends_with(" a")));
        assert!(!items.iter().any(|i| i.key == 'U'));
        typed(&mut app, "\x1b");
        assert_eq!(app.clip_text('N').as_deref(), Some("a.txt"));
        assert_eq!(app.clip_text('U'), None);
        // 複数マークなら個数も
        goto(&mut app, "b.txt");
        key(&mut app, ' ');
        goto(&mut app, "c.md");
        key(&mut app, ' ');
        press(&mut app, 'C' as u16, true, true, Some('\x03'));
        let Some(Modal::Menu { items, .. }) = &app.modal else { panic!() };
        assert!(items.iter().any(|i| i.key == 'N' && i.label.contains("ほか 1 個")), "{:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>());
    }

    #[test]
    fn function_key_bar_and_status_line() {
        let (_t, mut app) = setup("fkeys");
        let row = |g: &Grid, y: usize| -> (String, Vec<crate::grid::Attr>) {
            let cells = &g.cells[y * g.cols..(y + 1) * g.cols];
            (cells.iter().filter(|c| !c.cont).map(|c| c.ch).collect(), cells.iter().map(|c| c.attr).collect())
        };
        let mut g = Grid::new(FKEY_BAR_WIDTH, 25);
        app.draw(&mut g);
        // 下から 2 行目がファンクションキー欄（最小幅ちょうどで全部入る）
        let (text, attrs) = row(&g, 23);
        assert_eq!(text, "help  eXec  Copy  Delet   Renam Sort  Find  Tree    Logds Unpac top   botto");
        // ラベルは水色、対応する英字キーだけ黄色
        let x = text.find("eXec").unwrap();
        assert_eq!(&attrs[x..x + 5], [attr::FKEY, attr::FKEY_KEY, attr::FKEY, attr::FKEY, attr::FKEY]);
        assert_eq!(attrs[text.find("help").unwrap()], attr::FKEY, "help は英字キーなし");
        assert_eq!(attrs[x + 5], attr::NORMAL, "ラベルの間はあける");
        // Shift を押している間は Shift+F1〜F12
        app.shift_down = true;
        app.draw(&mut g);
        let (text, attrs) = row(&g, 23);
        assert_eq!(text, "Attr  Info  Move  rmDir   mKdir sHell Refrs Edito   View  Pack  Quit       ");
        let x = text.find("rmDir").unwrap();
        assert_eq!(attrs[x + 2], attr::FKEY_KEY);
        assert_eq!(attrs[70], attr::FKEY, "Shift+F12 は空の枠");
        let q = text.find("Quit").unwrap();
        assert_eq!(attrs[q], attr::FKEY_KEY);
        // q_key=quick なら Q はクイックアクセスなので、終了の Q は強調しない
        app.cfg.q_key = "quick".into();
        app.draw(&mut g);
        assert_eq!(row(&g, 23).1[q], attr::FKEY);
        app.shift_down = false;
        // 最下行はステータス（メッセージ、無ければカーソル位置の情報）
        app.set_info("テストのメッセージ".into());
        app.draw(&mut g);
        assert!(row(&g, 24).0.contains("テストのメッセージ"));
        app.status = None;
        goto(&mut app, "a.txt");
        app.draw(&mut g);
        assert!(row(&g, 24).0.contains("a.txt") && row(&g, 24).0.contains("バイト"));
        // 広いウィンドウでは中央に置く
        let mut g = Grid::new(FKEY_BAR_WIDTH + 20, 25);
        app.draw(&mut g);
        assert!(row(&g, 23).0.starts_with(&format!("{}help", " ".repeat(10))));
    }

    /// 動画ウィンドウを閉じたら「別ウィンドウで再生しています」を消す（ほかのメッセージは消さない）
    #[test]
    fn closing_video_clears_playing_message() {
        let (_t, mut app) = setup("video_msg");
        let wav = app.cwd.join("v.wav");
        crate::media::tests::write_silent_wav(&wav, 2000);
        let close = || unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::DestroyWindow(crate::media::tests::video_hwnd().unwrap() as _);
        };
        crate::media::open_video(&wav, 0).unwrap();
        app.set_info(format!("v.mp4{}（Space 一時停止）", VIDEO_PLAYING));
        close();
        assert!(app.on_media());
        assert!(app.status.is_none(), "{:?}", app.status);
        // 閉じる前にほかのメッセージに変わっていれば、それは残す
        crate::media::open_video(&wav, 0).unwrap();
        app.set_info("コピーしました".into());
        close();
        app.on_media();
        assert_eq!(app.status.as_ref().map(|s| s.0.as_str()), Some("コピーしました"));
    }

    /// 右端の列が割り切れない余りで広くても、日時などの表示の形は左の列とそろえる
    #[test]
    fn last_column_uses_same_layout() {
        let (_t, mut app) = setup("colw");
        app.columns = 2;
        let year = fsutil::fmt_time_mid(Some(std::time::SystemTime::now()))[..4].to_string();
        // 121 桁：列幅 60。左の列は 2 桁の年、右の列は 1 桁広いが同じ形にする
        let mut g = Grid::new(121, 8);
        app.draw(&mut g);
        assert!(app.entries.len() > app.list_h, "右の列にも項目が要る");
        for y in LIST_Y..LIST_Y + app.list_h {
            let line: String = g.cells[y * g.cols..(y + 1) * g.cols].iter().filter(|c| !c.cont).map(|c| c.ch).collect();
            assert!(!line.contains(&format!("{}-", year)), "4 桁の年になっている: {}", line);
        }
    }

    /// 何列かで表示しているとき、↑↓ は表示の順に進み、はみ出したらページごとにめくる
    #[test]
    fn multi_column_list_turns_whole_pages() {
        let (t, mut app) = setup("pages");
        for i in 0..30 {
            std::fs::write(t.0.join(format!("p{:02}.txt", i)), "").unwrap();
        }
        app.cmd_refresh();
        app.columns = 2;
        let mut g = Grid::new(80, 8); // 1 列 4 行、1 ページ 8 件
        app.draw(&mut g);
        assert_eq!((app.list_h, app.columns), (4, 2));
        let n = app.entries.len();
        assert!(n > 20, "{}", n);
        let mut go = |app: &mut App, vk: u16| {
            press(app, vk, false, false, None);
            app.draw(&mut g);
            (app.cursor, app.top)
        };
        app.cursor = 6;
        assert_eq!(go(&mut app, VK_DOWN), (7, 0), "右下");
        assert_eq!(go(&mut app, VK_DOWN), (8, 8), "次のページの左上へ");
        assert_eq!(go(&mut app, VK_UP), (7, 0), "前のページの右下へ");
        // PgDn PgUp はページの中の同じ位置のまま
        app.cursor = 5;
        assert_eq!(go(&mut app, VK_NEXT), (13, 8));
        assert_eq!(go(&mut app, VK_NEXT), (21, 16));
        assert_eq!(go(&mut app, VK_PRIOR), (13, 8));
        // → で右の列からはみ出しても次のページへ
        app.cursor = 14;
        assert_eq!(go(&mut app, VK_RIGHT), (18, 16));
        assert_eq!(go(&mut app, VK_LEFT), (14, 8));
        // 先頭から ↑ で最後へ回ると、最後の項目のあるページ
        app.cursor = 0;
        go(&mut app, VK_UP);
        assert_eq!(app.cursor, n - 1);
        assert_eq!(app.top, (n - 1) / 8 * 8);
        assert_eq!(go(&mut app, VK_DOWN), (0, 0), "最後から ↓ で先頭のページへ");
    }

    #[test]
    fn background_keys() {
        let (_t, mut app) = setup("bgkeys");
        // 画像の指定が無ければ設定のしかたを知らせるだけ
        key(&mut app, 'b');
        assert!(app.cfg.bg_show);
        assert!(app.status.as_ref().unwrap().0.contains("bg_image"));
        app.cfg.bg_image = r"C:\bg.png".into();
        // B は表示・非表示
        key(&mut app, 'b');
        assert!(!app.cfg.bg_show);
        key(&mut app, 'b');
        assert!(app.cfg.bg_show);
        // Shift+B は表示方法を タイル → 中央 → いっぱい → タイル
        assert_eq!(app.cfg.bg_mode, "tile");
        press(&mut app, 'B' as u16, false, true, Some('B'));
        assert_eq!(app.cfg.bg_mode, "center");
        assert!(app.status.as_ref().unwrap().0.contains("中央に表示"));
        press(&mut app, 'B' as u16, false, true, Some('B'));
        assert_eq!(app.cfg.bg_mode, "fit");
        // 消していても Shift+B で表示に戻る
        key(&mut app, 'b');
        assert!(!app.cfg.bg_show);
        press(&mut app, 'B' as u16, false, true, Some('B'));
        assert_eq!(app.cfg.bg_mode, "tile");
        assert!(app.cfg.bg_show);
    }

    #[test]
    fn esc_stops_audio_before_quit() {
        let (_t, mut app) = setup("media_esc");
        crate::media::tests::write_silent_wav(&app.cwd.join("無音.wav"), 20_000);
        app.cmd_refresh();
        goto(&mut app, "無音.wav");
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        assert!(crate::media::audio_path().is_some(), "{:?}", app.status);
        assert!(screen(&mut app).contains("♪無音.wav"));
        // 再生中の Esc は停止だけ（終了の確認は出さない）
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(crate::media::audio_path().is_none());
        assert!(app.modal.is_none());
        let sc = screen(&mut app);
        assert!(sc.contains("無音.wav の再生を止めました") && !sc.contains("♪無音.wav"), "{}", sc);
        // 止まっていれば Esc は従来どおり終了の確認
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(matches!(app.modal, Some(Modal::Confirm { purpose: ConfirmPurpose::Quit, .. })));
    }

    #[test]
    fn cursor_wraps_and_dot_entry() {
        let (t, mut app) = setup("cursor");
        // "." ".." の順で先頭
        assert_eq!(&names(&app)[..3], [".", "..", "sub"]);
        let last = app.entries.len() - 1;
        app.cursor = 0;
        press(&mut app, VK_UP, false, false, None);
        assert_eq!(app.cursor, last, "先頭で ↑ は最後へ");
        press(&mut app, VK_DOWN, false, false, None);
        assert_eq!(app.cursor, 0, "最後で ↓ は先頭へ");
        press(&mut app, 'E' as u16, true, false, Some('\x05'));
        assert_eq!(app.cursor, last);
        press(&mut app, 'X' as u16, true, false, Some('\x18'));
        assert_eq!(app.cursor, 0);
        key(&mut app, '>');
        assert_eq!(app.cursor, last);
        key(&mut app, '<');
        assert_eq!(app.cursor, 0);
        // Ctrl+D / Ctrl+S は右・左の列へ。行けなければ最後・先頭
        app.list_h = 3;
        press(&mut app, 'D' as u16, true, false, Some('\x04'));
        assert_eq!(app.cursor, 3);
        press(&mut app, 'D' as u16, true, false, Some('\x04'));
        assert_eq!(app.cursor, 6.min(last));
        press(&mut app, 'D' as u16, true, false, Some('\x04'));
        assert_eq!(app.cursor, last);
        press(&mut app, 'S' as u16, true, false, Some('\x13'));
        assert_eq!(app.cursor, last - 3);
        app.cursor = 1;
        press(&mut app, 'S' as u16, true, false, Some('\x13'));
        assert_eq!(app.cursor, 0);
        // "." は Enter で読み直すだけ・マークできない
        key(&mut app, '\r');
        assert_eq!(app.cwd, fsutil::normalize(&t.0));
        key(&mut app, ' ');
        assert!(app.marks.is_empty());
        // 並べ替えなし・逆順でも "." ".." が先頭
        app.sort = SortKey::None;
        app.reload();
        assert_eq!(&names(&app)[..2], [".", ".."]);
        app.sort = SortKey::Name;
        app.reverse = true;
        app.reload();
        assert_eq!(&names(&app)[..2], [".", ".."]);
    }

    fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img).write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    /// Alt+F5 のエディタで書き換えた設定が、終了時の保存で消えない
    #[test]
    fn external_config_edit_survives_save() {
        let (_t, mut app) = setup("cfg");
        app.save_config();
        let p = app.cfg_path.clone();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("image_enlarge=false"));
        assert!(text.contains("columns=2") || text.contains(&format!("columns={}", app.columns)));
        // 外で書き換える（更新日時が同じでも大きさで分かるよう行を足す）
        let mut edited = String::new();
        for line in text.lines() {
            let l = if line.starts_with("image_enlarge=") {
                "image_enlarge=true".to_string()
            } else if line.starts_with("columns=") {
                "columns=5".to_string()
            } else if line.starts_with("show_hidden=") {
                "show_hidden=false".to_string()
            } else {
                line.to_string()
            };
            edited.push_str(&l);
            edited.push_str("\r\n");
        }
        edited.push_str("; 手で足した行\r\n");
        std::fs::write(&p, &edited).unwrap();
        // 終了時と同じ：ウィンドウの大きさを入れてから保存
        app.cfg.win_w = 1234;
        app.cfg.win_h = 567;
        app.cfg.win_x = Some(-1200);
        app.cfg.win_y = Some(30);
        app.save_config();
        assert!(app.cfg.image_enlarge);
        assert_eq!(app.columns, 5);
        assert!(!app.show_hidden);
        let after = std::fs::read_to_string(&p).unwrap();
        assert!(after.contains("image_enlarge=true"), "{}", after);
        assert!(after.contains("columns=5"), "{}", after);
        assert!(after.contains("show_hidden=false"), "{}", after);
        assert!(after.contains("win_w=1234"), "{}", after);
        assert!(after.contains("win_x=-1200") && after.contains("win_y=30"), "{}", after);
        // 手で足したコメントは保存しても残る
        assert!(after.contains("; 手で足した行"), "{}", after);
        // 変更が無ければ読み直さない
        assert!(!app.reload_config_if_changed());
        assert_eq!(app.columns, 5);
        // 書き間違いがあれば、読み直したときにステータス行で知らせる
        std::fs::write(&p, after.clone() + "colums=3\r\n").unwrap();
        app.reload_config_if_changed();
        assert!(matches!(&app.status, Some((s, true)) if s.contains("colums") && s.contains("不明な設定")), "{:?}", app.status);
        assert_eq!(app.columns, 5);
    }

    /// 書き換えた設定ファイルを他のアプリが押さえていて読めなくても、既定値で上書きしない
    #[test]
    fn locked_config_is_retried_not_reset() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_t, mut app) = setup("cfglock");
        app.save_config();
        let p = app.cfg_path.clone();
        let text = std::fs::read_to_string(&p).unwrap();
        let edited = text.replace("columns=2", "columns=6") + "; 足した行\r\n";
        std::fs::write(&p, &edited).unwrap();
        {
            // 共有なしで開いて押さえる（読み取りが共有違反になる）
            let _lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&p).unwrap();
            assert!(!app.reload_config_if_changed());
            assert_eq!(app.columns, 2, "読めないときは今の設定のまま");
            assert!(app.status.as_ref().unwrap().0.contains("読めません"));
            // 押さえられたまま終了しても、ファイルは書き換えない
            app.save_config();
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap(), edited);
        // 押さえが外れたら読み直して反映し、保存しても消えない
        app.save_config();
        assert_eq!(app.columns, 6);
        assert!(std::fs::read_to_string(&p).unwrap().contains("columns=6"));
    }

    #[test]
    fn image_viewer_keys() {
        let (t, mut app) = setup("img");
        // setup の pic.png は中身が画像ではない
        std::fs::write(t.0.join("p1.png"), png_bytes(30, 20)).unwrap();
        let idx: Vec<u8> = (0..16 * 8).map(|i| (i % 16) as u8).collect();
        let pal: Vec<[u8; 3]> = (0..16).map(|i| [i as u8 * 16, 0, 0]).collect();
        std::fs::write(t.0.join("p2.mag"), crate::picture::tests::encode_mag(16, 8, &idx, &pal, false, true)).unwrap();
        app.reload();
        goto(&mut app, "p1.png");
        key(&mut app, '\r');
        assert!(app.image.is_some());
        let iv = app.image.as_ref().unwrap();
        assert_eq!(iv.list.len(), 3, "{:?}", iv.list.iter().map(|x| &x.0).collect::<Vec<_>>());
        let mut g = Grid::new(100, 30);
        app.draw(&mut g);
        let pa = g.picture.as_ref().expect("画像を描く領域");
        assert_eq!((pa.pic.w, pa.pic.h, pa.y, pa.h, pa.actual, pa.enlarge), (30, 20, 1, 28, false, false));
        app.cfg.image_enlarge = true;
        let mut g = Grid::new(100, 30);
        app.draw(&mut g);
        assert!(g.picture.as_ref().unwrap().enlarge);
        app.cfg.image_enlarge = false;
        assert!(app.title().contains("p1.png"));
        let sc = screen(&mut app);
        assert!(sc.contains("30 × 20") && sc.contains("PNG") && sc.contains("1/3"), "{}", sc);
        // → で次（MAG）。1 で等倍、等倍では → で表示位置が動く
        press(&mut app, VK_RIGHT, false, false, None);
        let sc = screen(&mut app);
        assert!(sc.contains("MAG 16色") && sc.contains("縦 2 倍") && sc.contains("2/3"), "{}", sc);
        press(&mut app, '1' as u16, false, false, Some('1'));
        assert!(app.image.as_ref().unwrap().actual);
        press(&mut app, VK_RIGHT, false, false, None);
        let iv = app.image.as_ref().unwrap();
        assert_eq!(iv.pos, 1);
        assert!(iv.pan.0 > 0.5);
        // Space で次（読めない画像はメッセージ）、さらに次は無い（端で止まる）
        press(&mut app, VK_SPACE, false, false, Some(' '));
        press(&mut app, VK_SPACE, false, false, Some(' '));
        let iv = app.image.as_ref().unwrap();
        assert_eq!((iv.pos, iv.pic.is_none()), (2, true));
        assert!(screen(&mut app).contains("表示できません"));
        // BS で戻る。Esc で一覧へ戻り、最後に見た画像にカーソル
        press(&mut app, VK_BACK, false, false, Some('\x08'));
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        assert!(app.image.is_none() && app.modal.is_none());
        assert_eq!(app.cur().unwrap().disp, "p2.mag");
        // 画像でないファイルは従来どおり
        goto(&mut app, "a.txt");
        key(&mut app, '\r');
        assert!(app.image.is_none() && app.viewer.is_some());
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));

        // 書庫の中の画像
        {
            use std::io::Write;
            let f = std::fs::File::create(t.0.join("img.zip")).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let o = zip::write::SimpleFileOptions::default();
            z.start_file("in/写真.png", o).unwrap();
            z.write_all(&png_bytes(7, 9)).unwrap();
            z.start_file("in/memo.txt", o).unwrap();
            z.write_all(b"memo").unwrap();
            z.finish().unwrap();
        }
        app.reload();
        goto(&mut app, "img.zip");
        key(&mut app, '\r');
        goto(&mut app, "in");
        key(&mut app, '\r');
        goto(&mut app, "写真.png");
        key(&mut app, '\r');
        let iv = app.image.as_ref().expect("書庫の中の画像");
        assert_eq!(iv.list.len(), 1);
        assert_eq!(iv.pic.as_ref().map(|p| (p.w, p.h)), Some((7, 9)));
        assert!(app.title().contains(r"img.zip\in\写真.png"));
        press(&mut app, VK_RETURN, false, false, Some('\r'));
        assert!(app.image.is_none() && app.arc.is_some());
        assert_eq!(app.cur().unwrap().disp, "写真.png");
    }

    #[test]
    fn browse_lzh_made_by_pack() {
        let (t, mut app) = setup("arclzh");
        std::fs::write(t.0.join("sub").join("中身.txt"), "サブの中身").unwrap();
        goto(&mut app, "sub");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        goto(&mut app, "a.txt");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        key(&mut app, 'p');
        typed(&mut app, "\x15arc.lzh\r");
        wait_job(&mut app);
        goto(&mut app, "arc.lzh");
        key(&mut app, '\r');
        assert!(app.arc.is_some(), "{:?}", app.status);
        let mut n = names(&app);
        n.sort();
        assert_eq!(n, ["..", "a.txt", "sub"]);
        assert_eq!(app.entries.iter().find(|e| e.disp == "a.txt").unwrap().size, 12);
        goto(&mut app, "sub");
        key(&mut app, '\r');
        goto(&mut app, "中身.txt");
        key(&mut app, 'v');
        assert!(screen(&mut app).contains("サブの中身"));
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        // 書庫の中で C: 今いるフォルダを基準に、カーソル位置の項目だけを解凍（解凍後も書庫の中のまま）
        key(&mut app, 'c');
        let sc = screen(&mut app);
        assert!(sc.contains("中身.txt の解凍先"), "{}", sc);
        typed(&mut app, "\x15part\r");
        key(&mut app, 'y');
        wait_job(&mut app);
        assert_eq!(std::fs::read_to_string(t.0.join("part").join("中身.txt")).unwrap(), "サブの中身");
        assert_eq!(std::fs::read_dir(t.0.join("part")).unwrap().count(), 1);
        assert!(app.arc.is_some());
        assert!(app.status.as_ref().unwrap().0.contains("解凍"), "{:?}", app.status);
        // 一番上へ戻り、マークした 2 つを U で解凍（フォルダは中身ごと）
        key(&mut app, '\x08');
        goto(&mut app, "sub");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        goto(&mut app, "a.txt");
        press(&mut app, VK_SPACE, false, false, Some(' '));
        key(&mut app, 'u');
        assert!(screen(&mut app).contains("2 項目 の解凍先"));
        typed(&mut app, "\x15part2\r");
        key(&mut app, 'y');
        wait_job(&mut app);
        assert_eq!(std::fs::read_to_string(t.0.join("part2").join("a.txt")).unwrap(), "hello\nworld\n");
        assert_eq!(std::fs::read_to_string(t.0.join("part2").join("sub").join("中身.txt")).unwrap(), "サブの中身");
        assert!(app.marks.is_empty());
        goto(&mut app, "sub");
        key(&mut app, '\r');
        goto(&mut app, "中身.txt");
        // F7 / Shift+R で読み直しても書庫の中のまま
        key(&mut app, 'R');
        assert!(app.arc.is_some());
        assert_eq!(app.cur().unwrap().disp, "中身.txt");
        // ルートへ移るなど、別の場所へ移れば書庫から出る
        key(&mut app, '\\');
        assert!(app.arc.is_none());
        assert!(!names(&app).contains(&"中身.txt".to_string()));
    }

    #[test]
    fn browse_tar_gz_made_by_pack() {
        let (t, mut app) = setup("arctgz");
        std::fs::write(t.0.join("sub").join("中身.txt"), "サブの中身").unwrap();
        goto(&mut app, "sub");
        key(&mut app, 'p');
        typed(&mut app, "\x15arc.tar.gz\r");
        wait_job(&mut app);
        // 次に圧縮するときの既定の名前は、前回の形式（2 段の拡張子のまま）
        goto(&mut app, "a.txt");
        key(&mut app, 'p');
        let Some(Modal::Input { edit, .. }) = &app.modal else { panic!() };
        assert_eq!(edit.text(), "a.tar.gz");
        typed(&mut app, "\x1b");
        goto(&mut app, "arc.tar.gz");
        key(&mut app, '\r');
        assert!(app.arc.is_some(), "{:?}", app.status);
        assert_eq!(names(&app), ["..", "sub"]);
        goto(&mut app, "sub");
        key(&mut app, '\r');
        goto(&mut app, "中身.txt");
        key(&mut app, 'v');
        assert!(screen(&mut app).contains("サブの中身"));
        press(&mut app, VK_ESCAPE, false, false, Some('\x1b'));
        key(&mut app, 'c');
        typed(&mut app, "\x15part\r");
        key(&mut app, 'y');
        wait_job(&mut app);
        assert_eq!(std::fs::read_to_string(t.0.join("part").join("中身.txt")).unwrap(), "サブの中身");
        assert_eq!(std::fs::read_dir(t.0.join("part")).unwrap().count(), 1);
    }
}
