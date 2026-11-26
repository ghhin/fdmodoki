//! 設定ファイル (%APPDATA%\fdmodoki\fdmodoki.ini)
//! `key=value` 形式の単純なテキスト。UTF-8 で読み書きする。
//!
//! 保存するときは今のファイルを読み、値の意味が変わった行だけを書き換える
//! （ユーザーが書いたコメント・行の順番・知らない行はそのまま残す）。
//! ファイルに無い設定は、説明のコメントと一緒に末尾へ足す。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Config {
    pub font: String,
    pub font_size: i32,
    pub editor: String,
    pub columns: usize,
    pub sort: String,
    pub sort_reverse: bool,
    /// 属性のまとまり（S → H → R → なし）ごとに並べる
    pub sort_attr: bool,
    pub show_hidden: bool,
    pub show_system: bool,
    pub last_dir: String,
    pub confirm_quit: bool,
    pub win_w: i32,
    pub win_h: i32,
    /// 終了時のウィンドウの位置（画面の座標、ピクセル）。無ければ Windows が決める位置に出す
    pub win_x: Option<i32>,
    pub win_y: Option<i32>,
    /// 画像ビューアの全体表示で、ウィンドウより小さい画像を拡大するか
    pub image_enlarge: bool,
    /// テキストビューアで読む上限（MB）。これより大きいファイルは先頭だけ読む
    pub view_limit_mb: u64,
    /// テキストビューアで長い行を折り返す（W で切り替え）
    pub view_wrap: bool,
    /// 上限より大きいファイルを Enter / V で開いたとき：head（先頭だけ表示）/ ask（選ぶ）/ editor / assoc（関連付け）
    pub view_large: String,
    /// Q キーの動作：quit（終了）/ quick（クイックアクセス）。終了は Ctrl+Q でもできる
    pub q_key: String,
    /// 削除（D / F4・Shift+D）でごみ箱へ移す。false なら完全に消す
    pub delete_recycle: bool,
    /// クイックアクセス：キー（英数字 1 文字、大文字）→ ディレクトリ
    pub quick: std::collections::BTreeMap<char, String>,
    /// キーなしのクイックアクセス（一覧でカーソルを合わせて Enter で開く）
    pub quick_dirs: Vec<String>,
    /// 右上の時計の書式（空なら表示しない）
    pub clock: String,
    /// ディレクトリの移動履歴を覚えておく数（0 なら残さない）
    pub dir_history: usize,
    /// 一覧の文字色 (0xRRGGBB)：ディレクトリ / ファイル / 属性 S / H / R
    pub color_dir: u32,
    pub color_file: u32,
    pub color_exec: u32,
    pub color_system: u32,
    pub color_hidden: u32,
    pub color_readonly: u32,
    /// テキストビューアの文字色
    pub color_view: u32,
    /// ホームディレクトリ（Ctrl+Home で移動。空ならルートへ）
    pub home_dir: String,
    /// 起動時にホームディレクトリから始める（false なら前回終了時の場所）
    pub start_in_home: bool,
    /// Enter で音声・動画を fdmodoki で再生する（false なら関連付けで開く）
    pub media_play: bool,
    /// 背景画像のパス（空なら背景画像なし）
    pub bg_image: String,
    /// 背景画像の輝度（0〜100%。小さいほど暗くなり、文字が読みやすい）
    pub bg_brightness: u32,
    /// 背景画像の表示方法：center（中央）/ fit（ウィンドウいっぱい、縦横比を保持）/ tile（タイル）
    pub bg_mode: String,
    /// 背景画像を表示するか（B で切り替え）
    pub bg_show: bool,
    /// 読み込みで見つかった書き間違い（「12 行目: 不明な設定 xxx」など。保存はしない）
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            font: "BIZ UDゴシック".into(),
            font_size: 16,
            editor: "notepad.exe".into(),
            columns: 2,
            sort: "name".into(),
            sort_reverse: false,
            sort_attr: true,
            show_hidden: true,
            show_system: true,
            last_dir: String::new(),
            confirm_quit: true,
            win_w: 0,
            win_h: 0,
            win_x: None,
            win_y: None,
            image_enlarge: false,
            view_limit_mb: 64,
            view_wrap: true,
            view_large: "head".into(),
            q_key: "quit".into(),
            delete_recycle: true,
            quick: Default::default(),
            quick_dirs: Vec::new(),
            clock: "hh:mm".into(),
            dir_history: 50,
            color_dir: 0x40E0FF,
            color_file: 0xC0C0C0,
            color_exec: 0x70FF70,
            color_system: 0xFF00FF,
            color_hidden: 0x0000FF,
            color_readonly: 0x00FF00,
            color_view: 0xC0C0C0,
            home_dir: String::new(),
            start_in_home: false,
            media_play: true,
            bg_image: String::new(),
            bg_brightness: 30,
            bg_mode: "tile".into(),
            bg_show: true,
            warnings: Vec::new(),
        }
    }
}

/// 保存する設定と、その前に書く説明（新しく書くとき・足すときに使う）
const ITEMS: &[(&str, &str)] = &[
    ("font", ""),
    ("font_size", ""),
    ("editor", ""),
    ("columns", ""),
    ("sort", "; name / ext / size / date / none"),
    ("sort_reverse", ""),
    ("sort_attr", "; 属性で分けて並べる (true / false)。S → H → R → 属性なしの順にまとめ、その中でディレクトリ → ファイルの順にソート"),
    ("show_hidden", ""),
    ("show_system", ""),
    ("confirm_quit", ""),
    ("last_dir", ""),
    ("win_w", ""),
    ("win_h", ""),
    ("win_x", "; 終了時のウィンドウの位置 (画面の座標)。その位置に画面が無ければ Windows が決める位置に出す"),
    ("win_y", ""),
    ("image_enlarge", "; 画像ビューアの全体表示で、ウィンドウより小さい画像を拡大する (true / false)"),
    ("view_limit_mb", "; テキストビューアで読む上限 (MB、1〜2048)"),
    ("view_wrap", "; テキストビューアで長い行を画面の幅で折り返す (true / false。ビューアの W で切り替え)"),
    (
        "view_large",
        "; 上限より大きいファイルを Enter / V で開いたとき\r\n;   head = 先頭だけ表示 / ask = その都度選ぶ / editor = エディタで開く / assoc = 関連付けで開く",
    ),
    ("q_key", "; Q キーの動作：quit = 終了 / quick = クイックアクセス（終了は Ctrl+Q）"),
    ("delete_recycle", "; 削除でごみ箱へ移す (true / false。false なら完全に消して元に戻せない)"),
    ("home_dir", "; ホームディレクトリ（Ctrl+Home で移動。空ならルートへ）"),
    ("start_in_home", "; 起動時にホームディレクトリから始める (true / false。false なら前回終了時の場所)"),
    ("media_play", "; Enter で音声・動画を fdmodoki で再生する (true / false。false なら関連付けで開く)"),
    ("bg_image", "; 背景画像（空なら無し）。PNG / JPEG / GIF / BMP / WebP / TIFF / MAG など"),
    ("bg_brightness", "; 背景画像の輝度 (0〜100 %。小さいほど暗く、文字が読みやすい)"),
    (
        "bg_mode",
        "; 背景画像の表示方法（Shift+B で切り替え）\r\n;   center = 中央に表示 / fit = ウィンドウいっぱいに表示（縦横比を保持） / tile = タイル状に表示",
    ),
    ("bg_show", "; 背景画像を表示する (true / false。B で切り替え)"),
    (
        "clock",
        "; 右上の時計の書式（空なら表示しない）\r\n;   yyyy = 年 / yy = 年の下 2 桁 / MM = 月 / dd = 日 / hh = 時 / mm = 分 / ss = 秒　例 hh:mm:ss、MM/dd hh:mm",
    ),
    ("dir_history", "; ディレクトリの移動履歴を覚えておく数 (0〜1000。0 なら残さない)。L の ↑↓、Ctrl+BS で使う"),
    (
        "color_dir",
        "; 一覧の文字色 (R,G,B。例 255,0,255。#FF00FF の形でもよい)\r\n;   color_dir = ディレクトリ / color_file = ファイル / color_exec = 実行ファイル (exe bat など) / color_system・color_hidden・color_readonly = 属性 S・H・R の付いたもの\r\n;   属性がいくつも付いていれば S → H → R の順に優先",
    ),
    ("color_file", ""),
    ("color_exec", ""),
    ("color_system", ""),
    ("color_hidden", ""),
    ("color_readonly", ""),
    ("color_view", "; テキストビューアの文字色 (R,G,B か #RRGGBB)"),
];

const QUICK_NOTE: &str = "; クイックアクセス：quick_キー=ディレクトリ（キーは英数字 1 文字）";
const QUICK_DIRS_NOTE: &str = "; キーなしのクイックアクセス：quick=ディレクトリ（何行でも）";

pub fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("fdmodoki").join("fdmodoki.ini")
}

/// ディレクトリの移動履歴（1 行に 1 つ、古い順）。設定ファイルとは別にしておく
/// （移動のたびに変わるので、手で編集する設定ファイルを散らかさない）
pub fn history_path(cfg_path: &Path) -> PathBuf {
    cfg_path.with_file_name("history.txt")
}

/// 無ければ空。読めないとき（他のアプリが押さえているなど）は Err
/// （空として扱って保存すると、それまでの履歴を消してしまう）
pub fn load_history(p: &Path) -> std::io::Result<Vec<String>> {
    let b = match std::fs::read(p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(String::from_utf8_lossy(&b).lines().map(|l| l.trim_start_matches('\u{feff}').trim().to_string()).filter(|l| !l.is_empty()).collect())
}

/// 書けたら true
pub fn save_history(p: &Path, list: &[String]) -> bool {
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let mut s = String::new();
    for l in list {
        s.push_str(l);
        s.push_str("\r\n");
    }
    let tmp = p.with_extension("txt.tmp");
    if std::fs::write(&tmp, s.as_bytes()).is_ok() {
        if std::fs::rename(&tmp, p).is_ok() {
            return true;
        }
        let _ = std::fs::remove_file(&tmp);
    }
    false
}

/// 設定ファイルの更新日時と大きさ（外で書き換えられたかの判定用）。無ければ None
pub fn stamp(path: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// quick_a などの設定名からキー（大文字）を取り出す
pub fn quick_key(name: &str) -> Option<char> {
    let rest = name.strip_prefix("quick_")?;
    let mut cs = rest.chars();
    let c = cs.next()?;
    if cs.next().is_none() && c.is_ascii_alphanumeric() { Some(c.to_ascii_uppercase()) } else { None }
}

fn parse_bool(v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err("true か false を書いてください".into()),
    }
}

fn parse_num<T: std::str::FromStr>(v: &str) -> Result<T, String> {
    v.trim().parse().map_err(|_| "数値ではありません".to_string())
}

/// 範囲内の数値。範囲外なら（丸めずに）おかしな値として扱う
fn parse_range<T: std::str::FromStr + PartialOrd + std::fmt::Display>(v: &str, min: T, max: T) -> Result<T, String> {
    let n: T = parse_num(v)?;
    if n < min || n > max { Err(format!("{}〜{} の範囲で書いてください", min, max)) } else { Ok(n) }
}

/// 色：R,G,B（各 0〜255）か #RRGGBB。0xRRGGBB にして返す
fn parse_rgb(v: &str) -> Result<u32, String> {
    let bad = || "R,G,B（例 255,0,255）か #RRGGBB の形で書いてください".to_string();
    let v = v.trim();
    if let Some(h) = v.strip_prefix('#') {
        if h.len() == 6 {
            return u32::from_str_radix(h, 16).map_err(|_| bad());
        }
        return Err(bad());
    }
    let parts: Vec<&str> = v.split(',').map(str::trim).collect();
    if parts.len() != 3 {
        return Err(bad());
    }
    let mut c = 0u32;
    for p in parts {
        let n: u8 = p.parse().map_err(|_| bad())?;
        c = c << 8 | n as u32;
    }
    Ok(c)
}

fn rgb_text(c: u32) -> String {
    format!("{},{},{}", c >> 16 & 0xFF, c >> 8 & 0xFF, c & 0xFF)
}

fn one_of(v: &str, allowed: &[&str]) -> Result<String, String> {
    let v = v.trim().to_ascii_lowercase();
    if allowed.contains(&v.as_str()) { Ok(v) } else { Err(format!("{} のどれかを書いてください", allowed.join(" / "))) }
}

/// コメント・空行・セクション見出しか
fn is_comment(t: &str) -> bool {
    t.is_empty() || t.starts_with(';') || t.starts_with('#') || t.starts_with('[')
}

impl Config {
    pub fn load() -> Config {
        Config::load_from(&config_path())
    }

    /// 読めなければ既定の設定（起動時用）
    pub fn load_from(path: &Path) -> Config {
        Config::try_load_from(path).unwrap_or_default()
    }

    /// 読めなかったらエラー（無いときは既定の設定）
    pub fn try_load_from(path: &Path) -> std::io::Result<Config> {
        let mut c = Config::default();
        let text = match std::fs::read(path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(c),
            Err(e) => return Err(e),
        };
        let mut first_line: std::collections::HashMap<String, usize> = Default::default();
        for (i, line) in text.lines().enumerate() {
            let t = line.trim_start_matches('\u{feff}').trim();
            if is_comment(t) {
                continue;
            }
            let Some((k, v)) = t.split_once('=') else {
                c.warnings.push(format!("{} 行目: 「キー=値」の形ではありません（{}）", i + 1, t));
                continue;
            };
            let k = k.trim().to_ascii_lowercase();
            match c.apply(&k, v.trim()) {
                Err(m) => c.warnings.push(format!("{} 行目: {}: {}", i + 1, k, m)),
                // キーなしのクイックアクセスは何行あってもよい
                Ok(()) if k == "quick" => {}
                Ok(()) => {
                    // 同じ設定が 2 回あると後ろが使われる（保存するとどちらもその値になる）
                    if let Some(n) = first_line.get(&k) {
                        c.warnings.push(format!("{} 行目: {}: {} 行目にもあります（後ろの行が使われます）", i + 1, k, n));
                    } else {
                        first_line.insert(k, i + 1);
                    }
                }
            }
        }
        Ok(c)
    }

    /// 書き間違いの知らせ（最初の 1 件と件数）
    pub fn warning_text(&self) -> Option<String> {
        let first = self.warnings.first()?;
        let more = if self.warnings.len() > 1 { format!("（ほか {} 件）", self.warnings.len() - 1) } else { String::new() };
        Some(format!("設定ファイル {}{}　Alt+F5 で開いて直せます", first, more))
    }

    /// 設定 1 つを反映する。おかしな値なら今の値のままにして説明を返す
    fn apply(&mut self, k: &str, v: &str) -> Result<(), String> {
        match k {
            "font" => self.font = v.to_string(),
            "font_size" => self.font_size = parse_range(v, 8, 72)?,
            "editor" => self.editor = v.to_string(),
            "columns" => self.columns = parse_range(v, 1, 9)?,
            "sort" => self.sort = one_of(v, &["name", "ext", "size", "date", "none"])?,
            "sort_reverse" => self.sort_reverse = parse_bool(v)?,
            "sort_attr" => self.sort_attr = parse_bool(v)?,
            "show_hidden" => self.show_hidden = parse_bool(v)?,
            "show_system" => self.show_system = parse_bool(v)?,
            "last_dir" => self.last_dir = v.to_string(),
            "confirm_quit" => self.confirm_quit = parse_bool(v)?,
            "win_w" => self.win_w = if v.is_empty() { 0 } else { parse_num(v)? },
            "win_h" => self.win_h = if v.is_empty() { 0 } else { parse_num(v)? },
            "win_x" => self.win_x = if v.is_empty() { None } else { Some(parse_num(v)?) },
            "win_y" => self.win_y = if v.is_empty() { None } else { Some(parse_num(v)?) },
            "image_enlarge" => self.image_enlarge = parse_bool(v)?,
            "view_limit_mb" => self.view_limit_mb = parse_range(v, 1, 2048)?,
            "view_wrap" => self.view_wrap = parse_bool(v)?,
            "view_large" => self.view_large = one_of(v, &["head", "ask", "editor", "assoc"])?,
            "q_key" => self.q_key = one_of(v, &["quit", "quick"])?,
            "delete_recycle" => self.delete_recycle = parse_bool(v)?,
            "home_dir" => self.home_dir = v.to_string(),
            "start_in_home" => self.start_in_home = parse_bool(v)?,
            "media_play" => self.media_play = parse_bool(v)?,
            // エクスプローラの「パスのコピー」で付く前後の " は外す
            "bg_image" => self.bg_image = v.trim_matches('"').to_string(),
            "bg_brightness" => self.bg_brightness = parse_range(v, 0, 100)?,
            "bg_mode" => self.bg_mode = one_of(v, &["center", "fit", "tile"])?,
            "bg_show" => self.bg_show = parse_bool(v)?,
            "clock" => self.clock = v.to_string(),
            "dir_history" => self.dir_history = parse_range(v, 0, 1000)?,
            "color_dir" => self.color_dir = parse_rgb(v)?,
            "color_file" => self.color_file = parse_rgb(v)?,
            "color_exec" => self.color_exec = parse_rgb(v)?,
            "color_system" => self.color_system = parse_rgb(v)?,
            "color_hidden" => self.color_hidden = parse_rgb(v)?,
            "color_readonly" => self.color_readonly = parse_rgb(v)?,
            "color_view" => self.color_view = parse_rgb(v)?,
            "quick" => {
                if !v.is_empty() && !self.quick_dirs.iter().any(|d| d.eq_ignore_ascii_case(v)) {
                    self.quick_dirs.push(v.to_string());
                }
            }
            k => {
                // quick_a=C:\work のように、キー 1 文字ごとに 1 行。値が空なら登録なし
                let Some(key) = quick_key(k) else {
                    return Err(if k.starts_with("quick_") {
                        "quick_ の後ろは英数字 1 文字にしてください".into()
                    } else {
                        "不明な設定です".into()
                    });
                };
                if v.is_empty() {
                    self.quick.remove(&key);
                } else {
                    self.quick.insert(key, v.to_string());
                }
            }
        }
        Ok(())
    }

    /// 保存する形の値。知らない設定や、登録の無い quick_x は None
    fn value_of(&self, k: &str) -> Option<String> {
        let b = |x: bool| x.to_string();
        Some(match k {
            "font" => self.font.clone(),
            "font_size" => self.font_size.to_string(),
            "editor" => self.editor.clone(),
            "columns" => self.columns.to_string(),
            "sort" => self.sort.clone(),
            "sort_reverse" => b(self.sort_reverse),
            "sort_attr" => b(self.sort_attr),
            "show_hidden" => b(self.show_hidden),
            "show_system" => b(self.show_system),
            "last_dir" => self.last_dir.clone(),
            "confirm_quit" => b(self.confirm_quit),
            "win_w" => self.win_w.to_string(),
            "win_h" => self.win_h.to_string(),
            "win_x" => self.win_x.map(|v| v.to_string()).unwrap_or_default(),
            "win_y" => self.win_y.map(|v| v.to_string()).unwrap_or_default(),
            "image_enlarge" => b(self.image_enlarge),
            "view_limit_mb" => self.view_limit_mb.to_string(),
            "view_wrap" => b(self.view_wrap),
            "view_large" => self.view_large.clone(),
            "q_key" => self.q_key.clone(),
            "delete_recycle" => b(self.delete_recycle),
            "home_dir" => self.home_dir.clone(),
            "start_in_home" => b(self.start_in_home),
            "media_play" => b(self.media_play),
            "bg_image" => self.bg_image.clone(),
            "bg_brightness" => self.bg_brightness.to_string(),
            "bg_mode" => self.bg_mode.clone(),
            "bg_show" => b(self.bg_show),
            "clock" => self.clock.clone(),
            "dir_history" => self.dir_history.to_string(),
            "color_dir" => rgb_text(self.color_dir),
            "color_file" => rgb_text(self.color_file),
            "color_exec" => rgb_text(self.color_exec),
            "color_system" => rgb_text(self.color_system),
            "color_hidden" => rgb_text(self.color_hidden),
            "color_readonly" => rgb_text(self.color_readonly),
            "color_view" => rgb_text(self.color_view),
            k => return self.quick.get(&quick_key(k)?).cloned(),
        })
    }

    /// ファイルが無いときに書く内容
    fn template(&self) -> String {
        let mut s = String::from("; fdmodoki 設定ファイル\r\n[fdmodoki]\r\n");
        for (k, note) in ITEMS {
            push_item(&mut s, note, k, &self.value_of(k).unwrap_or_default());
        }
        s.push_str(QUICK_NOTE);
        s.push_str("\r\n");
        for (k, v) in &self.quick {
            s.push_str(&format!("quick_{}={}\r\n", k.to_ascii_lowercase(), v));
        }
        s.push_str(QUICK_DIRS_NOTE);
        s.push_str("\r\n");
        for d in &self.quick_dirs {
            s.push_str(&format!("quick={}\r\n", d));
        }
        s
    }

    /// 今のファイルに今の設定を書き込んだ内容。コメント・順番・知らない行は残し、
    /// 値の意味が変わった行だけ書き換える（`1` と `true` のような書き方の違いはそのまま）
    fn merged(&self, old: &str) -> String {
        let mut out = String::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut dirs_kept: Vec<String> = Vec::new();
        for line in old.lines() {
            let t = line.trim_start_matches('\u{feff}').trim();
            let eq = line.find('=');
            let (false, Some(eq)) = (is_comment(t), eq) else {
                out.push_str(line);
                out.push_str("\r\n");
                continue;
            };
            let k = line[..eq].trim_start_matches('\u{feff}').trim().to_ascii_lowercase();
            let raw = &line[eq + 1..];
            if k == "quick" {
                // キーなしのクイックアクセスは、登録が残っている行だけ残す（同じものが 2 行あれば 1 行に）
                let v = raw.trim();
                if self.quick_dirs.iter().any(|d| d.eq_ignore_ascii_case(v)) && !dirs_kept.iter().any(|d: &String| d.eq_ignore_ascii_case(v)) {
                    dirs_kept.push(v.to_string());
                    out.push_str(line);
                    out.push_str("\r\n");
                }
                continue;
            }
            let is_quick = quick_key(&k).is_some();
            if is_quick {
                seen.insert(format!("quick_{}", quick_key(&k).unwrap_or(' ').to_ascii_lowercase()));
            } else {
                seen.insert(k.clone());
            }
            match self.value_of(&k) {
                // 登録をやめたクイックアクセスは行ごと消す
                None if is_quick => continue,
                // 知らない設定（書き間違いなど）は直せるようにそのまま残す
                None => out.push_str(line),
                Some(new) => {
                    let mut probe = Config::default();
                    let same = probe.apply(&k, raw.trim()).is_ok() && probe.value_of(&k).as_deref() == Some(new.as_str());
                    if same {
                        out.push_str(line);
                    } else {
                        // 「=」の後ろの空白は書いたまま残す
                        let lead = &raw[..raw.len() - raw.trim_start().len()];
                        out.push_str(&line[..=eq]);
                        out.push_str(lead);
                        out.push_str(&new);
                    }
                }
            }
            out.push_str("\r\n");
        }
        // ファイルに無い設定を足す
        for (k, note) in ITEMS {
            if !seen.contains(*k) {
                push_item(&mut out, note, k, &self.value_of(k).unwrap_or_default());
            }
        }
        let new_quick: Vec<_> = self.quick.iter().filter(|(k, _)| !seen.contains(&format!("quick_{}", k.to_ascii_lowercase()))).collect();
        if !new_quick.is_empty() && !old.contains(QUICK_NOTE) {
            out.push_str(QUICK_NOTE);
            out.push_str("\r\n");
        }
        for (k, v) in new_quick {
            out.push_str(&format!("quick_{}={}\r\n", k.to_ascii_lowercase(), v));
        }
        let new_dirs: Vec<_> = self.quick_dirs.iter().filter(|d| !dirs_kept.iter().any(|k| k.eq_ignore_ascii_case(d))).collect();
        if !new_dirs.is_empty() && !old.contains(QUICK_DIRS_NOTE) {
            out.push_str(QUICK_DIRS_NOTE);
            out.push_str("\r\n");
        }
        for d in new_dirs {
            out.push_str(&format!("quick={}\r\n", d));
        }
        out
    }

    /// 保存する。今のファイルを読めなかったら（消えた・押さえられているなど）書かない
    pub fn save_to(&self, p: &Path) {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let s = match std::fs::read(p) {
            Ok(b) if !b.is_empty() => self.merged(&String::from_utf8_lossy(&b)),
            Ok(_) => self.template(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.template(),
            Err(_) => return,
        };
        // 一時ファイルに書いてから置き換え（書き込み途中で壊れないように）
        let tmp = p.with_extension("ini.tmp");
        if std::fs::write(&tmp, s.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }
}

fn push_item(s: &mut String, note: &str, k: &str, v: &str) {
    if !note.is_empty() {
        s.push_str(note);
        s.push_str("\r\n");
    }
    s.push_str(&format!("{}={}\r\n", k, v));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("fdmodoki_cfg_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join("fdmodoki.ini")
    }

    #[test]
    fn new_file_round_trips() {
        let p = tmp("new");
        let mut c = Config::default();
        c.home_dir = r"C:\work".into();
        c.quick.insert('W', r"C:\work".into());
        c.media_play = false;
        c.save_to(&p);
        let r = Config::load_from(&p);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        assert_eq!(r.home_dir, r"C:\work");
        assert_eq!(r.quick.get(&'W').map(String::as_str), Some(r"C:\work"));
        assert!(!r.media_play);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("; Q キーの動作") && text.contains("quick_w=C:\\work"));
    }

    #[test]
    fn save_keeps_user_comments_order_and_spelling() {
        let p = tmp("keep");
        let user = "\u{feff}; わたしのメモ\r\n\
                    [fdmodoki]\r\n\
                    # 文字は大きめ\r\n\
                    font_size = 20\r\n\
                    show_hidden=0\r\n\
                    editor=C:\\Tools\\ed.exe\r\n\
                    fnot=xyz\r\n\
                    quick_a=C:\\a\r\n\
                    quick_b=C:\\b\r\n";
        std::fs::write(&p, user).unwrap();
        let mut c = Config::load_from(&p);
        assert_eq!(c.font_size, 20);
        assert!(!c.show_hidden);
        // 変更：文字サイズ・最後の場所、クイックアクセスの b を消して c を足す
        c.font_size = 18;
        c.last_dir = r"D:\x".into();
        c.quick.remove(&'B');
        c.quick.insert('C', r"C:\c".into());
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        // 先頭からユーザーの書いたとおり（コメント・順番・「0」の書き方・不明な行）
        assert_eq!(
            &lines[..8],
            [
                "\u{feff}; わたしのメモ",
                "[fdmodoki]",
                "# 文字は大きめ",
                "font_size = 18",
                "show_hidden=0",
                "editor=C:\\Tools\\ed.exe",
                "fnot=xyz",
                "quick_a=C:\\a",
            ]
        );
        assert!(!text.contains("quick_b"), "消したクイックアクセスは行ごと消える");
        // 無かった設定は説明つきで末尾に足される
        assert!(text.contains("last_dir=D:\\x") && text.contains("; Q キーの動作") && text.contains("quick_c=C:\\c"));
        assert_eq!(text.matches("font_size").count(), 1);
        // もう一度保存しても内容は変わらない
        let again = Config::load_from(&p);
        again.save_to(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        assert_eq!(again.font_size, 18);
        assert_eq!(again.quick.len(), 2);
    }

    #[test]
    fn mistakes_are_reported_and_ignored() {
        let p = tmp("warn");
        let user = "font_size=abc\r\n\
                    fnot=xyz\r\n\
                    sort=sise\r\n\
                    show_hidden=maybe\r\n\
                    これはおかしい行\r\n\
                    quick_ab=C:\\x\r\n\
                    columns=4\r\n";
        std::fs::write(&p, user).unwrap();
        let c = Config::load_from(&p);
        // おかしな値は既定のまま、正しい行は反映
        assert_eq!(c.font_size, 16);
        assert_eq!(c.sort, "name");
        assert!(c.show_hidden);
        assert_eq!(c.columns, 4);
        assert_eq!(c.warnings.len(), 6, "{:?}", c.warnings);
        assert!(c.warnings[0].starts_with("1 行目: font_size: 数値ではありません"));
        assert!(c.warnings[1].contains("2 行目: fnot: 不明な設定"));
        assert!(c.warnings[2].contains("name / ext / size / date / none"));
        assert!(c.warnings[4].contains("5 行目") && c.warnings[4].contains("これはおかしい行"));
        let w = c.warning_text().unwrap();
        assert!(w.contains("1 行目") && w.contains("ほか 5 件"), "{}", w);
        // 保存しても、おかしな行は直せるように残る（値の行だけは今の値で書き直す）
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("fnot=xyz") && text.contains("これはおかしい行") && text.contains("quick_ab=C:\\x"));
        assert!(text.contains("font_size=16") && text.contains("sort=name"));
        // 書き間違いの無いファイルなら知らせない
        assert!(Config::default().warning_text().is_none());
        // 範囲外の数値も知らせて既定値を使う（丸めない）
        std::fs::write(&p, "font_size=999\r\ncolumns=0\r\nview_limit_mb=99999\r\nview_limit_mb=2048\r\nfont_size=8\r\n").unwrap();
        let c = Config::load_from(&p);
        assert_eq!(c.columns, 2);
        assert_eq!((c.view_limit_mb, c.font_size), (2048, 8), "範囲の端は使える");
        assert_eq!(c.warnings.len(), 3, "{:?}", c.warnings);
        assert!(c.warnings[0].starts_with("1 行目: font_size: 8〜72 の範囲"), "{:?}", c.warnings);
        assert!(c.warnings[1].starts_with("2 行目: columns: 1〜9 の範囲"), "{:?}", c.warnings);
        assert!(c.warnings[2].starts_with("3 行目: view_limit_mb: 1〜2048 の範囲"), "{:?}", c.warnings);
        // 同じ設定が 2 回あれば知らせる（後ろの値が使われる）
        std::fs::write(&p, "home_dir=C:\\a\r\nhome_dir=C:\\b\r\nQUICK_X=C:\\x\r\nquick_x=C:\\y\r\n").unwrap();
        let c = Config::load_from(&p);
        assert_eq!(c.home_dir, "C:\\b");
        assert_eq!(c.quick.get(&'X').map(String::as_str), Some("C:\\y"));
        assert_eq!(c.warnings.len(), 2, "{:?}", c.warnings);
        assert!(c.warnings[0].starts_with("2 行目: home_dir: 1 行目にもあります"), "{:?}", c.warnings);
        assert!(c.warnings[1].starts_with("4 行目: quick_x: 3 行目にもあります"), "{:?}", c.warnings);
    }

    #[test]
    fn background_settings() {
        let p = tmp("bg");
        std::fs::write(&p, "bg_image=\"C:\\壁紙\\bg 1.png\"\r\nbg_brightness=101\r\n").unwrap();
        let c = Config::load_from(&p);
        assert_eq!(c.bg_image, "C:\\壁紙\\bg 1.png", "前後の \" は外す");
        assert_eq!(c.bg_brightness, 30, "範囲外は既定値");
        assert_eq!(c.warnings.len(), 1);
        // 保存しても " 付きの書き方は残る（意味は同じなので）
        let mut c = c;
        c.bg_brightness = 50;
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("bg_image=\"C:\\壁紙\\bg 1.png\"") && text.contains("bg_brightness=50"), "{}", text);
    }

    #[test]
    fn list_colors() {
        let c = Config::default();
        assert_eq!((c.color_system, c.color_hidden, c.color_readonly), (0xFF00FF, 0x0000FF, 0x00FF00));
        let p = tmp("colors");
        std::fs::write(&p, "color_dir=255, 128 ,0\r\ncolor_file=#a0B0c0\r\ncolor_system=300,0,0\r\ncolor_hidden=1,2\r\n").unwrap();
        let c = Config::load_from(&p);
        assert_eq!(c.color_dir, 0xFF8000);
        assert_eq!(c.color_file, 0xA0B0C0);
        // おかしな値は既定のまま、知らせる
        assert_eq!(c.color_system, 0xFF00FF);
        assert_eq!(c.color_hidden, 0x0000FF);
        assert_eq!(c.warnings.len(), 2, "{:?}", c.warnings);
        // 書いた形はそのまま残り、無い設定は R,G,B の形で足す
        let mut c = c;
        c.color_readonly = 0x102030;
        c.color_exec = 0x405060;
        c.color_view = 0xFFFFFF;
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("color_file=#a0B0c0") && text.contains("color_readonly=16,32,48") && text.contains("color_exec=64,80,96") && text.contains("color_view=255,255,255"), "{text}");
        assert_eq!(Config::load_from(&p).color_readonly, 0x102030);
    }

    #[test]
    fn unreadable_file_is_not_overwritten() {
        // 読めない（ここではディレクトリになっている）ときは書かない
        let p = tmp("dir");
        std::fs::create_dir_all(&p).unwrap();
        Config::default().save_to(&p);
        assert!(p.is_dir());
    }
}
