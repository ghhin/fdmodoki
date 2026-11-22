//! テキストビューア（文字コード自動判定 / 16 進ダンプ）

use crate::grid::{attr, char_width, display_chars, Grid};
use std::path::{Path, PathBuf};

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
    /// 文字コードを変換した本文（16 進表示では空）。行は表示するときに作る
    text: String,
    /// 各行の先頭位置（text の中のバイト位置）
    starts: Vec<usize>,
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
    /// 先頭 `limit` バイトまで読んで表示する
    pub fn open(path: &Path, limit: u64) -> std::io::Result<Viewer> {
        use std::io::Read;
        let f = std::fs::File::open(path)?;
        let total = f.metadata()?.len();
        let mut data = Vec::with_capacity(total.min(limit) as usize);
        f.take(limit).read_to_end(&mut data)?;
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
            text: String::new(),
            starts: Vec::new(),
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
                self.text = String::new();
                self.starts = Vec::new();
                self.top = self.top.min(self.line_count().saturating_sub(1));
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
        // 行の先頭位置だけを数えておく（行ごとの文字列はその行を表示するときに作る）
        let mut starts = Vec::with_capacity(text.len() / 40 + 1);
        starts.push(0);
        starts.extend(text.bytes().enumerate().filter(|(_, b)| *b == b'\n').map(|(i, _)| i + 1));
        // 最後が改行で終わるなら、その後ろの空行は数えない
        if starts.len() > 1 && *starts.last().unwrap() == text.len() {
            starts.pop();
        }
        self.text = text;
        self.starts = starts;
        self.top = self.top.min(self.line_count().saturating_sub(1));
    }

    /// 読み込んだ大きさ（バイト）
    #[cfg(test)]
    pub fn loaded_len(&self) -> usize {
        self.data.len()
    }

    fn line_count(&self) -> usize {
        match self.enc {
            Enc::Hex => self.data.len().div_ceil(16).max(1),
            _ => self.starts.len(),
        }
    }

    /// 表示する 1 行（タブは展開済み）
    fn line(&self, i: usize) -> String {
        if self.enc == Enc::Hex {
            let off = i * 16;
            let end = (off + 16).min(self.data.len());
            return hex_line(off, &self.data[off.min(end)..end]);
        }
        let Some(&s) = self.starts.get(i) else { return String::new() };
        let e = self.starts.get(i + 1).map(|&n| n - 1).unwrap_or(self.text.len());
        let l = &self.text[s..e.max(s)];
        let l = l.strip_suffix('\n').unwrap_or(l);
        expand_tabs(l.strip_suffix('\r').unwrap_or(l))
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
        self.top = i.min(self.line_count().saturating_sub(1));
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
        self.line_count().saturating_sub(self.height.max(1))
    }

    fn find_next(&mut self, back: bool) {
        if self.search.is_empty() {
            return;
        }
        let needle = self.search.to_lowercase();
        let n = self.line_count();
        let hit = |i: usize| self.line(i).to_lowercase().contains(&needle);
        let found = if back { (0..self.top).rev().find(|&i| hit(i)) } else { (self.top + 1..n).find(|&i| hit(i)) };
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
        let total_lines = self.line_count().max(1);
        let pct = ((self.top + self.height).min(total_lines) * 100) / total_lines;
        let right = format!(
            " {}  {}/{}行 {:>3}% ",
            self.enc.label(),
            (self.top + 1).min(total_lines),
            total_lines,
            pct
        );
        let rw = crate::grid::str_width(&right);
        let part = if self.truncated {
            format!(" (先頭 {} / {} のみ)", size_text(self.data.len() as u64), size_text(self.total))
        } else {
            String::new()
        };
        let title = format!(" {}{}", crate::fsutil::disp_path(&self.path), part);
        let tw = cols.saturating_sub(rw);
        g.put(0, 0, &crate::grid::truncate_left(&title, tw), attr::HEADER, tw);
        g.put(cols.saturating_sub(rw), 0, &right, attr::HEADER, rw);
        // 本文
        for row in 0..self.height {
            let li = self.top + row;
            if li >= self.line_count() {
                break;
            }
            draw_line_scrolled(g, 1 + row, &self.line(li), self.left, cols);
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

/// 16 進表示の 1 行（`off` はファイル内の位置、`c` は最大 16 バイト）
fn hex_line(off: usize, c: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(80);
    s.push_str(&format!("{:08X}  ", off));
    for j in 0..16 {
        if let Some(&b) = c.get(j) {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 15) as usize] as char);
            s.push(' ');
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
}

/// 見出し用の大きさ（例: 64MB）
fn size_text(n: u64) -> String {
    format!("{}B", crate::fsutil::human(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &Viewer) -> Vec<String> {
        (0..v.line_count()).map(|i| v.line(i)).collect()
    }

    #[test]
    fn text_lines_are_split_on_demand() {
        let v = Viewer::from_bytes("a.txt".into(), b"one\r\ntwo\tx\n\nlast\n".to_vec(), 17);
        assert_eq!(lines(&v), vec!["one", "two     x", "", "last"]);
        let v = Viewer::from_bytes("a.txt".into(), b"no newline".to_vec(), 10);
        assert_eq!(lines(&v), vec!["no newline"]);
        let v = Viewer::from_bytes("a.txt".into(), Vec::new(), 0);
        assert_eq!(lines(&v), vec![""]);
        let v = Viewer::from_bytes("a.txt".into(), b"\n".to_vec(), 1);
        assert_eq!(lines(&v), vec![""]);
        // Shift_JIS
        let v = Viewer::from_bytes("a.txt".into(), b"\x82\xa0\x82\xa2\r\n\x82\xa4".to_vec(), 8);
        assert_eq!(lines(&v), vec!["あい", "う"]);
    }

    #[test]
    fn hex_lines_are_made_on_demand() {
        let data: Vec<u8> = (0u8..20).collect();
        let mut v = Viewer::from_bytes("a.bin".into(), data, 20);
        assert!(v.enc == Enc::Hex);
        assert_eq!(v.line_count(), 2);
        assert_eq!(
            v.line(0),
            "00000000  00 01 02 03 04 05 06 07  08 09 0A 0B 0C 0D 0E 0F  ................"
        );
        assert_eq!(v.line(1), format!("00000010  10 11 12 13{}  ....", " ".repeat(37)));
        // 検索は行を作りながら探す
        v.search = "00000010".into();
        v.find_next(false);
        assert_eq!(v.top, 1);
    }

    /// 64MB でもすぐ開ける（以前は 16 進で数秒かかっていた）
    #[test]
    fn large_data_opens_quickly() {
        let mut data = Vec::with_capacity(64 << 20);
        while data.len() < 64 << 20 {
            data.extend_from_slice(b"the quick brown fox jumps over the lazy dog\tline\r\n");
        }
        let t = std::time::Instant::now();
        let n = data.len() as u64;
        let v = Viewer::from_bytes("big.txt".into(), data, n);
        assert!(v.line_count() > 1_000_000);
        let bin: Vec<u8> = (0..64u32 << 20).map(|i| (i * 7) as u8).collect();
        let v2 = Viewer::from_bytes("big.bin".into(), bin, 64 << 20);
        assert!(v2.enc == Enc::Hex);
        assert_eq!(v2.line_count(), 4 << 20);
        // 時間は環境で変わるので余裕を持たせる（以前の作りでは 16 進だけで 7 秒以上）
        assert!(t.elapsed() < std::time::Duration::from_secs(5), "{:?}", t.elapsed());
    }
}
