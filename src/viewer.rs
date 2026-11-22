//! テキストビューア（文字コード自動判定 / 16 進ダンプ）

use crate::grid::{attr, char_width, display_chars, Grid};
use std::path::{Path, PathBuf};

pub const MAX_READ: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Enc {
    Utf8,
    Sjis,
    EucJp,
    Utf16Le,
    Utf16Be,
    Hex,
}

impl Enc {
    fn label(self) -> &'static str {
        match self {
            Enc::Utf8 => "UTF-8",
            Enc::Sjis => "Shift_JIS",
            Enc::EucJp => "EUC-JP",
            Enc::Utf16Le => "UTF-16LE",
            Enc::Utf16Be => "UTF-16BE",
            Enc::Hex => "HEX",
        }
    }
    fn next(self) -> Enc {
        match self {
            Enc::Utf8 => Enc::Sjis,
            Enc::Sjis => Enc::EucJp,
            Enc::EucJp => Enc::Utf16Le,
            Enc::Utf16Le => Enc::Utf16Be,
            Enc::Utf16Be => Enc::Utf8,
            Enc::Hex => Enc::Utf8,
        }
    }
}

pub struct Viewer {
    pub path: PathBuf,
    data: Vec<u8>,
    truncated: bool,
    total: u64,
    enc: Enc,
    bom: bool,
    lines: Vec<String>,
    top: usize,
    left: usize,
    height: usize,
    search: String,
    pub message: String,
    /// 入力中の文字列（検索語・行番号）
    pub searching: Option<String>,
    prompt: Prompt,
    /// Ctrl+M で付けた行マーク
    mark_line: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    SearchFwd,
    SearchBack,
    Line,
}

fn detect(data: &[u8]) -> (Enc, bool) {
    if data.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return (Enc::Utf8, true);
    }
    if data.starts_with(&[0xFF, 0xFE]) {
        return (Enc::Utf16Le, true);
    }
    if data.starts_with(&[0xFE, 0xFF]) {
        return (Enc::Utf16Be, true);
    }
    let sample = &data[..data.len().min(1 << 20)];
    // UTF-16 (BOM なし) の推定：偶数/奇数位置の NUL の偏り
    let (mut z_even, mut z_odd) = (0usize, 0usize);
    for (i, b) in sample.iter().enumerate() {
        if *b == 0 {
            if i % 2 == 0 { z_even += 1 } else { z_odd += 1 }
        }
    }
    let n = sample.len().max(1);
    if z_odd * 4 > n && z_even * 20 < n {
        return (Enc::Utf16Le, false);
    }
    if z_even * 4 > n && z_odd * 20 < n {
        return (Enc::Utf16Be, false);
    }
    if z_even + z_odd > 0 {
        return (Enc::Hex, false);
    }
    // UTF-8 として妥当か（末尾で切れた多バイト文字は許容）
    match std::str::from_utf8(sample) {
        Ok(_) => return (Enc::Utf8, false),
        Err(e) if e.error_len().is_none() => return (Enc::Utf8, false),
        Err(_) => {}
    }
    // Shift_JIS と EUC-JP のどちらがエラーが少ないか
    let (_, sj_err) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(sample);
    let (_, euc_err) = encoding_rs::EUC_JP.decode_without_bom_handling(sample);
    if euc_err == false && sj_err {
        (Enc::EucJp, false)
    } else if !sj_err {
        (Enc::Sjis, false)
    } else {
        // 制御文字が多ければバイナリ
        let ctrl = sample.iter().filter(|b| **b < 0x09 || (**b > 0x0d && **b < 0x20)).count();
        if ctrl * 10 > n { (Enc::Hex, false) } else { (Enc::Sjis, false) }
    }
}

impl Viewer {
    pub fn open(path: &Path) -> std::io::Result<Viewer> {
        use std::io::Read;
        let f = std::fs::File::open(path)?;
        let total = f.metadata()?.len();
        let mut data = Vec::new();
        f.take(MAX_READ).read_to_end(&mut data)?;
        Ok(Viewer::from_bytes(path.to_path_buf(), data, total))
    }

    /// 読み込み済みの中身を表示する（書庫の中のファイルなど）。`path` は見出しに出す名前。
    pub fn from_bytes(path: PathBuf, data: Vec<u8>, total: u64) -> Viewer {
        let (enc, bom) = detect(&data);
        let mut v = Viewer {
            path,
            truncated: total > data.len() as u64,
            total,
            data,
            enc,
            bom,
            lines: Vec::new(),
            top: 0,
            left: 0,
            height: 20,
            search: String::new(),
            message: String::new(),
            searching: None,
            prompt: Prompt::SearchFwd,
            mark_line: None,
        };
        v.decode();
        v
    }

    fn decode(&mut self) {
        let text: String = match self.enc {
            Enc::Hex => {
                self.lines = hex_lines(&self.data);
                return;
            }
            Enc::Utf8 => {
                let d = if self.bom && self.data.starts_with(&[0xEF, 0xBB, 0xBF]) { &self.data[3..] } else { &self.data[..] };
                String::from_utf8_lossy(d).into_owned()
            }
            Enc::Sjis => encoding_rs::SHIFT_JIS.decode_without_bom_handling(&self.data).0.into_owned(),
            Enc::EucJp => encoding_rs::EUC_JP.decode_without_bom_handling(&self.data).0.into_owned(),
            Enc::Utf16Le => encoding_rs::UTF_16LE.decode(&self.data).0.into_owned(),
            Enc::Utf16Be => encoding_rs::UTF_16BE.decode(&self.data).0.into_owned(),
        };
        self.lines = text
            .split('\n')
            .map(|l| expand_tabs(l.strip_suffix('\r').unwrap_or(l)))
            .collect();
        if self.lines.len() > 1 && self.lines.last().map(|s| s.is_empty()).unwrap_or(false) {
            self.lines.pop();
        }
        self.top = self.top.min(self.lines.len().saturating_sub(1));
    }

    /// 戻り値 false でビューア終了
    pub fn key_char(&mut self, c: char) -> bool {
        if let Some(s) = self.searching.as_mut() {
            match c {
                '\r' => {
                    let s = std::mem::take(s);
                    self.searching = None;
                    match self.prompt {
                        Prompt::Line => match s.trim().parse::<usize>() {
                            Ok(n) if n >= 1 => self.goto_line(n - 1),
                            _ => self.message = "行番号を入力してください".into(),
                        },
                        p => {
                            if !s.is_empty() {
                                self.search = s;
                            }
                            self.find_next(p == Prompt::SearchBack);
                        }
                    }
                }
                '\x1b' => self.searching = None,
                '\x08' => {
                    s.pop();
                }
                c if c >= ' ' => s.push(c),
                _ => {}
            }
            return true;
        }
        self.message.clear();
        match c {
            '\x1b' | 'q' | 'Q' | 'v' | 'V' | '\r' => return false,
            ' ' => self.scroll(self.height as isize - 1),
            'j' => self.scroll(1),
            'k' => self.scroll(-1),
            'g' | '<' => self.top = 0,
            'G' | '>' => self.top = self.max_top(),
            // WinFD: F/^ = 次検索, B/￥ = 前検索, L = 言語モード（文字コード）, TAB = 16進表示
            'f' | 'F' | '^' | '/' => self.start_prompt(Prompt::SearchFwd),
            'b' | 'B' | '\\' | '¥' => self.start_prompt(Prompt::SearchBack),
            'l' | 'L' | 'c' | 'C' => {
                self.enc = self.enc.next();
                self.bom = false;
                self.decode();
            }
            '\t' | 'h' | 'H' | 'x' | 'X' => self.toggle_hex(),
            'n' => self.find_next(false),
            'N' => self.find_next(true),
            _ => {}
        }
        true
    }

    fn start_prompt(&mut self, p: Prompt) {
        self.prompt = p;
        self.searching = Some(String::new());
    }

    fn toggle_hex(&mut self) {
        if self.enc == Enc::Hex {
            let e = detect(&self.data).0;
            self.enc = if e == Enc::Hex { Enc::Utf8 } else { e };
        } else {
            self.enc = Enc::Hex;
        }
        self.top = 0;
        self.decode();
    }

    fn goto_line(&mut self, i: usize) {
        self.top = i.min(self.lines.len().saturating_sub(1));
    }

    /// 仮想キー。処理したら true（対応する WM_CHAR は捨てる）
    pub fn key_vk(&mut self, vk: u16, ctrl: bool, shift: bool) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
        if self.searching.is_some() {
            return false;
        }
        let page = self.height as isize - 1;
        if ctrl {
            self.message.clear();
            match vk {
                // WinFD テキストビューワ: Ctrl+T 先頭 / Ctrl+B 最後 / Ctrl+R 前頁 / Ctrl+C 次頁
                0x54 /* T */ => self.top = 0,
                0x42 /* B */ => self.top = self.max_top(),
                0x52 /* R */ => self.scroll(-page),
                0x43 /* C */ => self.scroll(page),
                0x45 /* E */ => self.scroll(-1),
                0x58 /* X */ => self.scroll(1),
                0x4E /* N */ => self.start_prompt(Prompt::Line),
                0x4D /* M */ => {
                    self.mark_line = Some(self.top);
                    self.message = format!("{} 行目をマークしました（Ctrl+J で戻る）", self.top + 1);
                }
                0x4A /* J */ => match self.mark_line {
                    Some(l) => self.goto_line(l),
                    None => self.message = "マークした行がありません（Ctrl+M でマーク）".into(),
                },
                VK_HOME => self.top = 0,
                VK_END => self.top = self.max_top(),
                _ => return false,
            }
            return true;
        }
        match vk {
            VK_UP if shift => self.scroll(-page),
            VK_DOWN if shift => self.scroll(page),
            VK_UP => self.scroll(-1),
            VK_DOWN => self.scroll(1),
            VK_PRIOR => self.scroll(-page),
            VK_NEXT => self.scroll(page),
            VK_HOME => self.top = 0,
            VK_END => self.top = self.max_top(),
            VK_LEFT => self.left = self.left.saturating_sub(8),
            VK_RIGHT => self.left += 8,
            _ => {}
        }
        false
    }

    pub fn scroll(&mut self, d: isize) {
        let t = self.top as isize + d;
        self.top = t.clamp(0, self.max_top() as isize) as usize;
    }

    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.height.max(1))
    }

    fn find_next(&mut self, back: bool) {
        if self.search.is_empty() {
            return;
        }
        let needle = self.search.to_lowercase();
        let n = self.lines.len();
        let found = if back {
            (0..self.top).rev().find(|&i| self.lines[i].to_lowercase().contains(&needle))
        } else {
            (self.top + 1..n).find(|&i| self.lines[i].to_lowercase().contains(&needle))
        };
        match found {
            Some(i) => self.top = i.min(self.max_top().max(i)),
            None => self.message = format!("「{}」は見つかりません", self.search),
        }
    }

    pub fn draw(&mut self, g: &mut Grid) {
        let rows = g.rows;
        let cols = g.cols;
        self.height = rows.saturating_sub(2).max(1);
        g.clear(attr::NORMAL);
        // ヘッダ
        g.fill(0, 0, cols, ' ', attr::HEADER);
        let total_lines = self.lines.len().max(1);
        let pct = ((self.top + self.height).min(total_lines) * 100) / total_lines;
        let right = format!(
            " {}  {}/{}行 {:>3}% ",
            self.enc.label(),
            (self.top + 1).min(total_lines),
            total_lines,
            pct
        );
        let rw = crate::grid::str_width(&right);
        let title = format!(" {}{}", crate::fsutil::disp_path(&self.path), if self.truncated { " (先頭64MBのみ)" } else { "" });
        let tw = cols.saturating_sub(rw);
        g.put(0, 0, &crate::grid::truncate_left(&title, tw), attr::HEADER, tw);
        g.put(cols.saturating_sub(rw), 0, &right, attr::HEADER, rw);
        // 本文
        for row in 0..self.height {
            let li = self.top + row;
            if li >= self.lines.len() {
                break;
            }
            draw_line_scrolled(g, 1 + row, &self.lines[li], self.left, cols);
        }
        // フッタ
        let y = rows - 1;
        g.fill(0, y, cols, ' ', attr::HELP);
        if let Some(s) = &self.searching {
            let label = match self.prompt {
                Prompt::SearchFwd => "次を検索",
                Prompt::SearchBack => "前を検索",
                Prompt::Line => "行番号",
            };
            let prompt = format!("{}: {}", label, s);
            let w = g.put(0, y, &prompt, attr::INPUT, cols);
            g.caret = Some((w, y));
        } else if !self.message.is_empty() {
            g.put(0, y, &self.message, attr::ERROR, cols);
        } else {
            let _ = self.total;
            g.put(0, y, " F/^:次検索 B/\\:前検索 n/N:再検索  L:文字コード  Tab:16進  ^T/^B:先頭/最後  ^N:行指定  ^M/^J:行マーク/戻る  Esc:戻る", attr::HELP, cols);
        }
    }
}

fn draw_line_scrolled(g: &mut Grid, y: usize, line: &str, left: usize, cols: usize) {
    let mut x = 0usize; // 論理位置
    let mut out = String::new();
    for ch in display_chars(line) {
        let w = char_width(ch);
        if x + w <= left {
            x += w;
            continue;
        }
        if x < left {
            // 全角の途中で切れる
            out.push(' ');
            x += w;
            continue;
        }
        if x - left + w > cols {
            break;
        }
        out.push(ch);
        x += w;
    }
    g.put(0, y, &out, attr::NORMAL, cols);
}

fn expand_tabs(s: &str) -> String {
    if !s.contains('\t') {
        return s.to_string();
    }
    let mut out = String::new();
    let mut col = 0;
    for ch in s.chars() {
        if ch == '\t' {
            let n = 8 - col % 8;
            for _ in 0..n {
                out.push(' ');
            }
            col += n;
        } else {
            out.push(ch);
            col += char_width(ch);
        }
    }
    out
}

fn hex_lines(data: &[u8]) -> Vec<String> {
    data.chunks(16)
        .enumerate()
        .map(|(i, c)| {
            let mut s = format!("{:08X}  ", i * 16);
            for j in 0..16 {
                if j < c.len() {
                    s.push_str(&format!("{:02X} ", c[j]));
                } else {
                    s.push_str("   ");
                }
                if j == 7 {
                    s.push(' ');
                }
            }
            s.push(' ');
            for b in c {
                s.push(if (0x20..0x7f).contains(b) { *b as char } else { '.' });
            }
            s
        })
        .collect()
}
