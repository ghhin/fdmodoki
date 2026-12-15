//! 設定ファイル (%APPDATA%\fdmodoki\fdmodoki.ini)
//! `key=value` 形式の単純なテキスト。UTF-8 で読み書きする。
//!
//! 保存するときは、内容ごとのまとまり（表示・色・背景画像…）の順に見出しと説明を付けて書き直す。
//! 値の意味が変わっていない行は書いたまま残し、ユーザーのコメントは近くの設定と一緒に移す。
//! 知らない設定・おかしな行は、直せるように末尾にまとめて残す。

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
    /// マークしたディレクトリのコピー・移動先に同名のディレクトリがあれば尋ねる（false なら WinFD のように尋ねず中へ）
    pub ask_same_dir: bool,
    /// クイックアクセス：キー（英数字 1 文字、大文字）→ ディレクトリ
    pub quick: std::collections::BTreeMap<char, String>,
    /// キーなしのクイックアクセス（一覧でカーソルを合わせて Enter で開く）
    pub quick_dirs: Vec<String>,
    /// 外部コマンド（Alt のメニュー）：(面 1 か 2, 英字 1 文字・大文字) → (名前, コマンド)
    pub ext: std::collections::BTreeMap<(u8, char), (String, String)>,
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
            ask_same_dir: true,
            quick: Default::default(),
            quick_dirs: Vec::new(),
            ext: Default::default(),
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

/// 保存する設定を内容ごとにまとめたもの（見出し, [(設定, その前に書く説明)]）。
/// 保存のたびにこの順番・見出し・説明で書き直す
const GROUPS: &[(&str, &[(&str, &str)])] = &[
    (
        "表示",
        &[
            ("font", "; フォント名"),
            ("font_size", "; 文字の大きさ (8〜72)"),
            ("columns", "; 一覧の列数 (1〜9。数字キーで切り替え)"),
            (
                "clock",
                "; 右上の時計の書式（空なら表示しない）\r\n;   yyyy = 年 / yy = 年の下 2 桁 / MM = 月 / dd = 日 / hh = 時 / mm = 分 / ss = 秒　例 hh:mm:ss、MM/dd hh:mm",
            ),
        ],
    ),
    (
        "一覧の並び順と表示するもの",
        &[
            ("sort", "; 並び順：name / ext / size / date / none"),
            ("sort_reverse", "; 逆順に並べる (true / false)"),
            ("sort_attr", "; 属性で分けて並べる (true / false)。S → H → R → 属性なしの順にまとめ、その中でディレクトリ → ファイルの順にソート"),
            ("show_hidden", "; 隠しファイル（属性 H）を表示する (true / false)"),
            ("show_system", "; システムファイル（属性 S）を表示する (true / false)"),
        ],
    ),
    (
        "一覧の文字色",
        &[
            (
                "color_dir",
                "; R,G,B（例 255,0,255）か #FF00FF の形\r\n;   color_dir = ディレクトリ / color_file = ファイル / color_exec = 実行ファイル (exe bat など) / color_system・color_hidden・color_readonly = 属性 S・H・R の付いたもの\r\n;   属性がいくつも付いていれば S → H → R の順に優先",
            ),
            ("color_file", ""),
            ("color_exec", ""),
            ("color_system", ""),
            ("color_hidden", ""),
            ("color_readonly", ""),
        ],
    ),
    (
        "背景画像",
        &[
            ("bg_image", "; 背景画像（空なら無し）。PNG / JPEG / GIF / BMP / WebP / TIFF / MAG など"),
            ("bg_brightness", "; 背景画像の輝度 (0〜100 %。小さいほど暗く、文字が読みやすい)"),
            (
                "bg_mode",
                "; 背景画像の表示方法（Shift+B で切り替え）\r\n;   center = 中央に表示 / fit = ウィンドウいっぱいに表示（縦横比を保持） / tile = タイル状に表示",
            ),
            ("bg_show", "; 背景画像を表示する (true / false。B で切り替え)"),
        ],
    ),
    (
        "ビューア・再生",
        &[
            ("view_limit_mb", "; テキストビューアで読む上限 (MB、1〜2048)"),
            (
                "view_large",
                "; 上限より大きいファイルを Enter / V で開いたとき\r\n;   head = 先頭だけ表示 / ask = その都度選ぶ / editor = エディタで開く / assoc = 関連付けで開く",
            ),
            ("view_wrap", "; テキストビューアで長い行を画面の幅で折り返す (true / false。ビューアの W で切り替え)"),
            ("color_view", "; テキストビューアの文字色 (R,G,B か #RRGGBB)"),
            ("image_enlarge", "; 画像ビューアの全体表示で、ウィンドウより小さい画像を拡大する (true / false)"),
            ("media_play", "; Enter で音声・動画を fdmodoki で再生する (true / false。false なら関連付けで開く)"),
        ],
    ),
    (
        "操作",
        &[
            ("editor", "; エディタ（実行ファイルのパス）"),
            ("q_key", "; Q キーの動作：quit = 終了 / quick = クイックアクセス（終了は Ctrl+Q）"),
            ("confirm_quit", "; 終了するときに確認する (true / false)"),
            ("delete_recycle", "; 削除でごみ箱へ移す (true / false。false なら完全に消して元に戻せない)"),
            (
                "ask_same_dir",
                "; コピー・移動先に同名のディレクトリがあれば、中へ・しない・名前を変えるかを尋ねる (true / false)\r\n;   false なら WinFD のように尋ねずに中へコピー・移動し、同名のファイルで尋ねる（同じ場所へのコピーでは尋ねる）",
            ),
        ],
    ),
    (
        "起動とディレクトリの移動",
        &[
            ("home_dir", "; ホームディレクトリ（Ctrl+Home で移動。空ならルートへ）"),
            ("start_in_home", "; 起動時にホームディレクトリから始める (true / false。false なら前回終了時の場所)"),
            ("dir_history", "; ディレクトリの移動履歴を覚えておく数 (0〜1000。0 なら残さない)。L の ↑↓、Ctrl+BS で使う"),
        ],
    ),
    // クイックアクセスはこの後ろ（QUICK_HEADING）
    (
        "終了時に自動で保存する値",
        &[
            ("last_dir", "; 前回終了時のディレクトリ"),
            ("win_w", "; ウィンドウの大きさ（幅・高さ）"),
            ("win_h", ""),
            ("win_x", "; 終了時のウィンドウの位置 (画面の座標)。その位置に画面が無ければ Windows が決める位置に出す"),
            ("win_y", ""),
        ],
    ),
];

/// クイックアクセスの見出しを置く位置（GROUPS のこの番号のまとまりの前）
const QUICK_AT: usize = 7;
const QUICK_HEADING: &str = "クイックアクセス";
const EXT_HEADING: &str = "外部コマンド（Alt のメニュー）";
const EXT_NOTES: &[&str] = &[
    "; command1英字=名前,コマンド（command2英字 は Shift を押したときの面。WinFD.CFG の行もそのまま使える）",
    ";   $F = フルパス / $C = 名前 / $X = 拡張子なしの名前 / $P = ディレクトリ / $D = ドライブ",
    ";   $T = マークしたもの（10 個まで）/ $TA = 10 個ずつ最後まで / $M = 1 つずつ（$XT $XTA $XM は拡張子なし）",
    ";   $R = 実行前に追加のオプションを尋ねない / $K = 起動後に fdmodoki を前に出す / 英小文字なら 8.3 形式の名前",
];
const UNKNOWN_HEADING: &str = "fdmodoki が使っていない設定（書き間違いなど。直すか消してください）";
const FILE_HEAD: &str = "; fdmodoki 設定ファイル";

/// 以前の版が書いていた説明。保存のときに今の説明へ置き換える（ユーザーのコメントとは扱わない）
const OLD_NOTES: &[&str] = &[
    "; name / ext / size / date / none",
    "; 一覧の文字色 (R,G,B。例 255,0,255。#FF00FF の形でもよい)",
    ";   color_dir = ディレクトリ / color_file = ファイル / color_system・color_hidden・color_readonly = 属性 S・H・R の付いたもの",
    "; 背景画像（空なら無し。画面より小さい画像はタイル状に並べる。B キーで表示・非表示）",
    ";   PNG / JPEG / GIF / BMP / WebP / TIFF / MAG など",
    "; テキストビューアの文字色",
];

fn heading(name: &str) -> String {
    format!("; ---- {} ----", name)
}

fn known_keys() -> impl Iterator<Item = &'static str> {
    GROUPS.iter().flat_map(|(_, items)| items.iter().map(|(k, _)| *k))
}

/// fdmodoki が書いた見出し・説明か（今の版・以前の版）
fn is_our_note(t: &str) -> bool {
    t == FILE_HEAD
        || t == QUICK_NOTE
        || t == QUICK_DIRS_NOTE
        || EXT_NOTES.contains(&t)
        || OLD_NOTES.contains(&t)
        // 見出しは fdmodoki が書く名前のものだけ（ユーザーが同じ形で書いた見出しは残す）
        || GROUPS.iter().map(|(name, _)| *name).chain([QUICK_HEADING, EXT_HEADING, UNKNOWN_HEADING]).any(|name| t == heading(name))
        || GROUPS.iter().flat_map(|(_, items)| items.iter()).any(|(_, note)| note.split("\r\n").any(|l| l == t))
}

/// 設定の行の置き場所の名前（quick_x はキーごと、quick= はディレクトリごと）
fn slot_of(k: &str, v: &str) -> Option<String> {
    if k == "quick" {
        return Some(format!("quick={}", v.trim().to_lowercase()));
    }
    if let Some(c) = quick_key(k) {
        return Some(format!("quick_{}", c.to_ascii_lowercase()));
    }
    if ext_key(k).is_some() {
        return Some(k.to_string());
    }
    known_keys().any(|x| x == k).then(|| k.to_string())
}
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

/// ビューアの検索の履歴（1 行に 1 つ、古い順）
pub fn search_history_path(cfg_path: &Path) -> PathBuf {
    cfg_path.with_file_name("search_history.txt")
}

/// X の実行と外部コマンドの履歴（1 行に 1 つ、古い順）
pub fn exec_history_path(cfg_path: &Path) -> PathBuf {
    cfg_path.with_file_name("execution_history.txt")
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

/// 検索の履歴を読む。load_history と同じだが、前後の空白は検索語の一部なので残す
pub fn load_search_history(p: &Path) -> std::io::Result<Vec<String>> {
    let b = match std::fs::read(p) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(String::from_utf8_lossy(&b).lines().map(|l| l.trim_start_matches('\u{feff}').to_string()).filter(|l| !l.is_empty()).collect())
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

/// command1a などの設定名から (面, 英字（大文字）) を取り出す
fn ext_key(name: &str) -> Option<(u8, char)> {
    match name.strip_prefix("command")?.as_bytes() {
        [p @ (b'1' | b'2'), c] if c.is_ascii_alphabetic() => Some((p - b'0', c.to_ascii_uppercase() as char)),
        _ => None,
    }
}

fn ext_name(k: &(u8, char)) -> String {
    format!("command{}{}", k.0, k.1.to_ascii_lowercase())
}

/// 「名前,コマンド」。WinFD.CFG の行は " が \" と書かれているので直す
/// （プログラムが \" で始まるのは WinFD の行だけ。ほかの行では C:\dir\" のような \ を変えない）
fn parse_ext(v: &str) -> Result<(String, String), String> {
    let (n, c) = v.split_once(',').map(|(n, c)| (n.trim(), c.trim())).unwrap_or_default();
    if n.is_empty() || c.is_empty() {
        return Err("名前,コマンド の形で書いてください".into());
    }
    Ok((n.to_string(), if c.starts_with("\\\"") { c.replace("\\\"", "\"") } else { c.to_string() }))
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
            "ask_same_dir" => self.ask_same_dir = parse_bool(v)?,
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
            k if k.starts_with("command") => {
                let key = ext_key(k).ok_or("command の後ろは 1 か 2 と英字 1 文字にしてください（command1a など）")?;
                if v.is_empty() {
                    self.ext.remove(&key);
                } else {
                    self.ext.insert(key, parse_ext(v)?);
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
            "ask_same_dir" => b(self.ask_same_dir),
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
        self.merged("")
    }

    /// 今のファイルに今の設定を書き込んだ内容。内容ごとのまとまり（GROUPS）の順に、見出しと説明を付けて書き直す。
    /// - 値の意味が変わっていない行は書いたまま残す（`1` と `true`、`"` 付きのパスなど）
    /// - ユーザーのコメントは、すぐ後ろの設定と一緒に移す。`; bg_image=...` のように設定をコメントにした行は、その設定のすぐ後ろへ
    /// - 知らない設定・おかしな行は、直せるように末尾にまとめて残す
    fn merged(&self, old: &str) -> String {
        use std::collections::HashMap;
        let bom = old.starts_with('\u{feff}');
        let mut head: Vec<String> = Vec::new(); // [fdmodoki] より前のコメント
        let mut before: HashMap<String, Vec<String>> = HashMap::new();
        let mut after: HashMap<String, Vec<String>> = HashMap::new();
        let mut written: HashMap<String, String> = HashMap::new(); // 置き場所 → 書かれていた行
        let mut unknown: Vec<String> = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        let mut order: Vec<String> = Vec::new(); // コメントの付いた置き場所（出てきた順）
        let mut in_section = false;
        for line in old.lines() {
            let line = line.trim_start_matches('\u{feff}').trim_end();
            let t = line.trim();
            if t.is_empty() || is_our_note(t) {
                continue;
            }
            if t.starts_with('[') {
                if !in_section {
                    head.append(&mut pending);
                }
                in_section = true;
                continue;
            }
            if t.starts_with(';') || t.starts_with('#') {
                // 設定をコメントにした行は、その設定の後ろへ
                let body = t.trim_start_matches([';', '#']).trim();
                if let Some(eq) = body.find('=') {
                    if let Some(slot) = slot_of(&body[..eq].trim().to_ascii_lowercase(), &body[eq + 1..]) {
                        if !order.contains(&slot) {
                            order.push(slot.clone());
                        }
                        after.entry(slot).or_default().push(line.to_string());
                        continue;
                    }
                }
                pending.push(line.to_string());
                continue;
            }
            let slot = line.find('=').and_then(|eq| slot_of(&line[..eq].trim().to_ascii_lowercase(), &line[eq + 1..]));
            match slot {
                Some(slot) => {
                    if !pending.is_empty() && !order.contains(&slot) {
                        order.push(slot.clone());
                    }
                    before.entry(slot.clone()).or_default().append(&mut pending);
                    written.insert(slot, line.to_string());
                }
                None => {
                    unknown.append(&mut pending);
                    unknown.push(line.to_string());
                }
            }
        }
        let mut trailing = pending;
        // 書き出さない置き場所（登録をやめた・コメントにしただけのクイックアクセス）に付いたコメントも消さない：
        // 設定をコメントにした行はクイックアクセスの欄の最後へ、ほかのコメントはファイルの末尾へ
        let used: HashSet<String> = known_keys()
            .map(str::to_string)
            .chain(self.quick.keys().map(|c| format!("quick_{}", c.to_ascii_lowercase())))
            .chain(self.quick_dirs.iter().map(|d| format!("quick={}", d.trim().to_lowercase())))
            .chain(self.ext.keys().map(ext_name))
            .collect();
        let mut orphan_after: Vec<String> = Vec::new();
        let mut orphan_before: Vec<String> = Vec::new();
        for slot in order.iter().filter(|s| !used.contains(*s)) {
            orphan_before.extend(before.remove(slot).unwrap_or_default());
            orphan_after.extend(after.remove(slot).unwrap_or_default());
        }
        let (orphan_ext, orphan_after): (Vec<String>, Vec<String>) =
            orphan_after.into_iter().partition(|l| l.trim_start_matches([';', '#', ' ', '\t']).to_ascii_lowercase().starts_with("command"));
        orphan_before.append(&mut trailing);
        let trailing = orphan_before;

        let mut out = String::new();
        if bom {
            out.push('\u{feff}');
        }
        let mut put = |s: &str| {
            out.push_str(s);
            out.push_str("\r\n");
        };
        put(FILE_HEAD);
        for l in &head {
            put(l);
        }
        put("[fdmodoki]");
        // 1 つの設定を書く（前のコメント・説明・値の行・後ろのコメント）
        let item = |put: &mut dyn FnMut(&str), slot: &str, note: &str, k: &str, v: &str| {
            for l in before.get(slot).into_iter().flatten() {
                put(l);
            }
            if !note.is_empty() {
                for l in note.split("\r\n") {
                    put(l);
                }
            }
            put(&self.line_for(k, v, written.get(slot).map(String::as_str)));
            for l in after.get(slot).into_iter().flatten() {
                put(l);
            }
        };
        for (gi, (name, items)) in GROUPS.iter().enumerate() {
            if gi == QUICK_AT {
                put("");
                put(&heading(QUICK_HEADING));
                put(QUICK_NOTE);
                for (c, v) in &self.quick {
                    let k = format!("quick_{}", c.to_ascii_lowercase());
                    item(&mut put, &k, "", &k, v);
                }
                put(QUICK_DIRS_NOTE);
                for d in &self.quick_dirs {
                    item(&mut put, &format!("quick={}", d.trim().to_lowercase()), "", "quick", d);
                }
                for l in &orphan_after {
                    put(l);
                }
                put("");
                put(&heading(EXT_HEADING));
                for l in EXT_NOTES {
                    put(l);
                }
                for (key, (n, c)) in &self.ext {
                    let k = ext_name(key);
                    item(&mut put, &k, "", &k, &format!("{},{}", n, c));
                }
                for l in &orphan_ext {
                    put(l);
                }
            }
            put("");
            put(&heading(name));
            for (k, note) in items.iter() {
                item(&mut put, k, note, k, &self.value_of(k).unwrap_or_default());
            }
        }
        if !unknown.is_empty() {
            put("");
            put(&heading(UNKNOWN_HEADING));
            for l in &unknown {
                put(l);
            }
        }
        if !trailing.is_empty() {
            put("");
            for l in &trailing {
                put(l);
            }
        }
        out
    }

    /// 設定 1 行。書かれていた行と値の意味が同じならその行のまま、違えば値だけ書き換える
    fn line_for(&self, k: &str, v: &str, old: Option<&str>) -> String {
        let Some(old) = old else { return format!("{}={}", k, v) };
        let Some(eq) = old.find('=') else { return format!("{}={}", k, v) };
        let raw = &old[eq + 1..];
        if k == "quick" || k.starts_with("quick_") || ext_key(k).is_some() {
            if raw.trim() == v {
                return old.to_string();
            }
        } else {
            let mut probe = Config::default();
            if probe.apply(k, raw.trim()).is_ok() && probe.value_of(k).as_deref() == Some(v) {
                return old.to_string();
            }
        }
        // 「=」の前後の書き方は残す
        let lead = &raw[..raw.len() - raw.trim_start().len()];
        format!("{}{}{}", &old[..=eq], lead, v)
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
        let mut c = Config { home_dir: r"C:\work".into(), media_play: false, ..Config::default() };
        c.quick.insert('W', r"C:\work".into());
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
        let at = |s: &str| lines.iter().position(|l| *l == s).unwrap_or_else(|| panic!("{s} が無い:\n{text}"));
        // [fdmodoki] より前のコメントは先頭に残る
        assert_eq!(&lines[..3], ["\u{feff}; fdmodoki 設定ファイル", "; わたしのメモ", "[fdmodoki]"]);
        // 内容ごとのまとまりの順に並ぶ。書き方（「 = 」「0」）は残り、コメントはすぐ後ろの設定と一緒に移る
        assert!(at("; ---- 表示 ----") < at("# 文字は大きめ"));
        assert_eq!(at("# 文字は大きめ") + 2, at("font_size = 18"), "コメント・説明・設定の順");
        assert!(at("font_size = 18") < at("show_hidden=0"));
        assert!(at("show_hidden=0") < at("editor=C:\\Tools\\ed.exe"));
        assert!(at("quick_a=C:\\a") < at("quick_c=C:\\c"));
        assert!(at("quick_c=C:\\c") < at("last_dir=D:\\x"));
        // 知らない設定は末尾にまとめて残す
        assert!(at("; ---- fdmodoki が使っていない設定（書き間違いなど。直すか消してください） ----") < at("fnot=xyz"));
        assert_eq!(lines.last(), Some(&"fnot=xyz"));
        assert!(!text.contains("quick_b"), "消したクイックアクセスは行ごと消える");
        assert!(text.contains("; Q キーの動作"));        assert_eq!(text.matches("font_size").count(), 1);
        // もう一度保存しても内容は変わらない
        let again = Config::load_from(&p);
        again.save_to(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        assert_eq!(again.font_size, 18);
        assert_eq!(again.quick.len(), 2);
    }

    /// 以前の版の並びのファイル：説明は今のものに置き換え、設定をコメントにした行はその設定の後ろへ
    #[test]
    fn old_layout_is_regrouped() {
        let p = tmp("regroup");
        let old = "; fdmodoki 設定ファイル\r\n[fdmodoki]\r\nfont_size=16\r\n; name / ext / size / date / none\r\nsort=date\r\n\
                   ; 背景画像（空なら無し。画面より小さい画像はタイル状に並べる。B キーで表示・非表示）\r\n;   PNG / JPEG / GIF / BMP / WebP / TIFF / MAG など\r\n\
                   bg_image=C:\\a.jpg\r\n; bg_image=C:\\b.mag\r\n; テキストビューアの文字色\r\ncolor_view=255,255,255\r\nquick_z=C:\\z\r\n\
                   ; 私のメモ：ここから下は試し\r\ncolor_dir=1,2,3\r\nwin_x=10\r\nwin_y=20\r\n";
        std::fs::write(&p, old).unwrap();
        let c = Config::load_from(&p);
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let at = |s: &str| lines.iter().position(|l| *l == s).unwrap_or_else(|| panic!("{s} が無い:\n{text}"));
        // 以前の説明は残らない（今の説明だけ）
        for gone in ["; name / ext / size / date / none", ";   PNG / JPEG / GIF / BMP / WebP / TIFF / MAG など", "; テキストビューアの文字色"] {
            assert!(!lines.contains(&gone), "{gone}\n{text}");
        }
        assert_eq!(text.matches("; fdmodoki 設定ファイル").count(), 1);
        assert_eq!(at("bg_image=C:\\a.jpg") + 1, at("; bg_image=C:\\b.mag"));
        assert_eq!(at("; 私のメモ：ここから下は試し") + 4, at("color_dir=1,2,3"), "コメント・3 行の説明・設定の順");
        assert!(at("color_dir=1,2,3") < at("bg_image=C:\\a.jpg"));
        assert!(at("bg_image=C:\\a.jpg") < at("color_view=255,255,255"));
        assert!(at("quick_z=C:\\z") < at("win_x=10"));
        // ファイルに無かった設定も、それぞれのまとまりに入る
        assert!(at("; ---- 操作 ----") < at("q_key=quit") && at("q_key=quit") < at("; ---- 起動とディレクトリの移動 ----"));
        // もう一度保存しても変わらない
        Config::load_from(&p).save_to(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }

    /// ユーザーの見出し風のコメントと、行き場の無いコメント（コメントにしただけのクイックアクセスなど）も消さない
    #[test]
    fn user_comments_without_a_home_are_kept() {
        let p = tmp("orphan");
        let old = "[fdmodoki]\r\n; ---- 私の作業用メモ ----\r\nfont_size=16\r\n\
                   ; quick_z=C:\\work\\project\r\n# quick=C:\\old\r\n\
                   ; y はもう使わない\r\nquick_y=C:\\y\r\nquick_x=C:\\x\r\n";
        std::fs::write(&p, old).unwrap();
        let mut c = Config::load_from(&p);
        c.quick.remove(&'Y');
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let at = |s: &str| lines.iter().position(|l| *l == s).unwrap_or_else(|| panic!("{s} が無い:\n{text}"));
        assert!(at("; ---- 私の作業用メモ ----") < at("font_size=16"));
        // コメントにしただけのクイックアクセスは、クイックアクセスの欄に残る
        assert!(at("quick_x=C:\\x") < at("; quick_z=C:\\work\\project"));
        assert!(at("; quick_z=C:\\work\\project") < at("; ---- 終了時に自動で保存する値 ----"));
        assert!(at("# quick=C:\\old") < at("; ---- 終了時に自動で保存する値 ----"));
        // 登録をやめた設定の前にあったコメントは末尾に残る
        assert_eq!(lines.last(), Some(&"; y はもう使わない"));
        assert!(!text.contains("quick_y="));
        // もう一度保存しても変わらない
        Config::load_from(&p).save_to(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
    }

    #[test]
    fn external_commands() {
        let p = tmp("ext");
        // WinFD.CFG の行（大文字のキー、\" 、空の登録）と、fdmodoki の書き方
        let user = "command1A=\r\n\
                    command1B=Bz,\\\"C:\\Program Files\\Bz\\Bz.exe\\\" \\\"$F\\\" $R\r\n\
                    command1m=MPC, C:\\MPC-HC\\mpc.exe $F,x $R\r\n\
                    ; メモ\r\ncommand2b=list,\"C:\\a b\\x.exe\" \"C:\\dir\\\" $T\r\n\
                    ; command2z=old,old.exe\r\n\
                    command3a=x,y\r\ncommand1c=notepad.exe\r\n";
        std::fs::write(&p, user).unwrap();
        let mut c = Config::load_from(&p);
        let get = |c: &Config, k| c.ext.get(&k).map(|(n, c)| (n.clone(), c.clone()));
        assert_eq!(get(&c, (1, 'B')), Some(("Bz".into(), r#""C:\Program Files\Bz\Bz.exe" "$F" $R"#.into())));
        assert_eq!(get(&c, (1, 'M')), Some(("MPC".into(), r"C:\MPC-HC\mpc.exe $F,x $R".into())));
        assert_eq!(get(&c, (2, 'B')), Some(("list".into(), r#""C:\a b\x.exe" "C:\dir\" $T"#.into())), "\\ の後ろの \" はそのまま");
        assert_eq!((c.ext.len(), c.warnings.len()), (3, 2), "{:?}", c.warnings);
        c.ext.insert((1, 'Z'), ("z".into(), "z.exe".into()));
        c.save_to(&p);
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let at = |s: &str| lines.iter().position(|l| *l == s).unwrap_or_else(|| panic!("{s} が無い:\n{text}"));
        assert!(at("; ---- クイックアクセス ----") < at("; ---- 外部コマンド（Alt のメニュー） ----"));
        assert!(at("command1z=z,z.exe") < at("; メモ") && at("; メモ") + 1 == at("command2b=list,\"C:\\a b\\x.exe\" \"C:\\dir\\\" $T"));
        assert!(at("; command2z=old,old.exe") < at("; ---- 終了時に自動で保存する値 ----"));
        // 読み直しても同じ、もう一度保存しても変わらない
        let again = Config::load_from(&p);
        assert_eq!(again.ext, c.ext);
        again.save_to(&p);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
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
