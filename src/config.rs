//! 設定ファイル (%APPDATA%\fdmodoki\fdmodoki.ini)
//! `key=value` 形式の単純なテキスト。UTF-8 で読み書きする。

use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Config {
    pub font: String,
    pub font_size: i32,
    pub editor: String,
    pub columns: usize,
    pub sort: String,
    pub sort_reverse: bool,
    pub show_hidden: bool,
    pub show_system: bool,
    pub last_dir: String,
    pub confirm_quit: bool,
    pub win_w: i32,
    pub win_h: i32,
    /// 画像ビューアの全体表示で、ウィンドウより小さい画像を拡大するか
    pub image_enlarge: bool,
    /// テキストビューアで読む上限（MB）。これより大きいファイルは先頭だけ読む
    pub view_limit_mb: u64,
    /// 上限より大きいファイルを Enter / V で開いたとき：head（先頭だけ表示）/ ask（選ぶ）/ editor / assoc（関連付け）
    pub view_large: String,
    /// Q キーの動作：quit（終了）/ quick（クイックアクセス）。終了は Ctrl+Q でもできる
    pub q_key: String,
    /// クイックアクセス：キー（英数字 1 文字、大文字）→ ディレクトリ
    pub quick: std::collections::BTreeMap<char, String>,
    /// ホームディレクトリ（Ctrl+Home で移動。空ならルートへ）
    pub home_dir: String,
    /// 起動時にホームディレクトリから始める（false なら前回終了時の場所）
    pub start_in_home: bool,
    /// Enter で音声・動画を fdmodoki で再生する（false なら関連付けで開く）
    pub media_play: bool,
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
            show_hidden: true,
            show_system: true,
            last_dir: String::new(),
            confirm_quit: true,
            win_w: 0,
            win_h: 0,
            image_enlarge: false,
            view_limit_mb: 64,
            view_large: "head".into(),
            q_key: "quit".into(),
            quick: Default::default(),
            home_dir: String::new(),
            start_in_home: false,
            media_play: true,
        }
    }
}

pub fn config_path() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("fdmodoki").join("fdmodoki.ini")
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

fn parse_bool(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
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
        for line in text.lines() {
            let line = line.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') || line.starts_with('[') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_string());
            match k.as_str() {
                "font" => c.font = v,
                "font_size" => c.font_size = v.parse().unwrap_or(c.font_size).clamp(8, 72),
                "editor" => c.editor = v,
                "columns" => c.columns = v.parse().unwrap_or(c.columns).clamp(1, 9),
                "sort" => c.sort = v,
                "sort_reverse" => c.sort_reverse = parse_bool(&v),
                "show_hidden" => c.show_hidden = parse_bool(&v),
                "show_system" => c.show_system = parse_bool(&v),
                "last_dir" => c.last_dir = v,
                "confirm_quit" => c.confirm_quit = parse_bool(&v),
                "win_w" => c.win_w = v.parse().unwrap_or(0),
                "win_h" => c.win_h = v.parse().unwrap_or(0),
                "image_enlarge" => c.image_enlarge = parse_bool(&v),
                "view_limit_mb" => c.view_limit_mb = v.parse().unwrap_or(c.view_limit_mb).clamp(1, 2048),
                "view_large" => c.view_large = v.to_ascii_lowercase(),
                "q_key" => c.q_key = v.to_ascii_lowercase(),
                "home_dir" => c.home_dir = v,
                "start_in_home" => c.start_in_home = parse_bool(&v),
                "media_play" => c.media_play = parse_bool(&v),
                k => {
                    // quick_a=C:\work のように、キー 1 文字ごとに 1 行
                    if let Some(key) = quick_key(k) {
                        if v.is_empty() {
                            c.quick.remove(&key);
                        } else {
                            c.quick.insert(key, v);
                        }
                    }
                }
            }
        }
        Ok(c)
    }

    pub fn save_to(&self, p: &Path) {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let s = format!(
            "; fdmodoki 設定ファイル\r\n\
             [fdmodoki]\r\n\
             font={}\r\n\
             font_size={}\r\n\
             editor={}\r\n\
             columns={}\r\n\
             ; name / ext / size / date / none\r\n\
             sort={}\r\n\
             sort_reverse={}\r\n\
             show_hidden={}\r\n\
             show_system={}\r\n\
             confirm_quit={}\r\n\
             last_dir={}\r\n\
             win_w={}\r\n\
             win_h={}\r\n\
             ; 画像ビューアの全体表示で、ウィンドウより小さい画像を拡大する (true / false)\r\n\
             image_enlarge={}\r\n\
             ; テキストビューアで読む上限 (MB、1〜2048)\r\n\
             view_limit_mb={}\r\n\
             ; 上限より大きいファイルを Enter / V で開いたとき\r\n\
             ;   head = 先頭だけ表示 / ask = その都度選ぶ / editor = エディタで開く / assoc = 関連付けで開く\r\n\
             view_large={}\r\n\
             ; Q キーの動作：quit = 終了 / quick = クイックアクセス（終了は Ctrl+Q）\r\n\
             q_key={}\r\n\
             ; ホームディレクトリ（Ctrl+Home で移動。空ならルートへ）\r\n\
             home_dir={}\r\n\
             ; 起動時にホームディレクトリから始める (true / false。false なら前回終了時の場所)\r\n\
             start_in_home={}\r\n\
             ; Enter で音声・動画を fdmodoki で再生する (true / false。false なら関連付けで開く)\r\n\
             media_play={}\r\n\
             ; クイックアクセス：quick_キー=ディレクトリ（キーは英数字 1 文字）\r\n",
            self.font,
            self.font_size,
            self.editor,
            self.columns,
            self.sort,
            self.sort_reverse,
            self.show_hidden,
            self.show_system,
            self.confirm_quit,
            self.last_dir,
            self.win_w,
            self.win_h,
            self.image_enlarge,
            self.view_limit_mb,
            self.view_large,
            self.q_key,
            self.home_dir,
            self.start_in_home,
            self.media_play
        );
        let mut s = s;
        for (k, v) in &self.quick {
            s.push_str(&format!("quick_{}={}\r\n", k.to_ascii_lowercase(), v));
        }
        // 一時ファイルに書いてから置き換え（書き込み途中で壊れないように）
        let tmp = p.with_extension("ini.tmp");
        if std::fs::write(&tmp, s.as_bytes()).is_ok() {
            let _ = std::fs::rename(&tmp, p);
        }
    }
}
