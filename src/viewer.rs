//! テキストビューア（文字コード自動判定 / 16 進ダンプ）

use crate::grid::{attr, char_width, display_chars, width_generation, Grid};
use crate::lineedit::{EditResult, LineEdit};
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

/// 折り返しの控えが使える条件（行, 幅, 文字幅の番号）
type RowsKey = (usize, usize, u64);

/// 覚えておく検索の履歴の数
pub const SEARCH_HIST_MAX: usize = 50;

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
    /// 折り返し表示で、先頭行のどの段から表示するか（行の中のバイト位置。段の先頭）
    top_off: usize,
    left: usize,
    height: usize,
    /// 本文の幅（描画のときに決まる）
    width: usize,
    /// 長い行を画面の幅で折り返す
    pub wrap: bool,
    /// 最後に折り返した行の各段の先頭（(行, 幅, 文字幅の番号), 段の先頭）。長い行で何度も数え直さない
    rows_cache: std::cell::RefCell<Option<(RowsKey, Vec<usize>)>>,
    /// 表示位置を決めたときの文字幅の番号（フォントが変わったら合わせ直す）
    width_gen: u64,
    /// 最後に検索で見つけた位置（行, 行の中のバイト位置）。続けて探すときはここから先（前）を探す
    found: Option<(usize, usize)>,
    /// 反転して見せる、最後に検索で見つけた範囲（行, 始め, 終わり のバイト位置）。見つからなかったら消す
    hilite: Option<(usize, usize, usize)>,
    search: String,
    pub message: String,
    /// 入力中の文字列（検索語・行番号）
    pub searching: Option<LineEdit>,
    /// 検索した文字列（古い順。入力欄の ↑↓ で呼び出す）
    search_hist: Vec<String>,
    /// 最後に検索を確定した文字列（App が受け取って保存する）
    new_search: Option<String>,
    prompt: Prompt,
    /// Ctrl+M で付けた行マーク
    mark_line: Option<usize>,
    /// マウスで選んだ範囲の始点と終点（それぞれ 行, 文字の前, 文字の後ろ のバイト位置）
    sel: Option<(Hit, Hit)>,
    /// ドラッグ中
    dragging: bool,
    /// 押した文字から動かしたか（動かさなければ選んでいない）
    sel_moved: bool,
    /// Ctrl+A で全部を選んだ（最後の改行もコピーする）
    sel_all: bool,
    /// ドラッグ中の最後のマウス位置（スクロールした後の描画で選択を伸ばし直す）
    drag_at: Option<(usize, usize)>,
    /// 最後に描いた本文の各段（行, 段の先頭, 段の終わり のバイト位置）
    shown: Vec<(usize, usize, usize)>,
}

/// マウスの位置にある文字（行, 文字の前, 文字の後ろ のバイト位置）
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Hit {
    line: usize,
    before: usize,
    after: usize,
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
    if !euc_err && sj_err {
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
            top_off: 0,
            left: 0,
            height: 20,
            width: 80,
            wrap: true,
            rows_cache: Default::default(),
            width_gen: width_generation(),
            found: None,
            hilite: None,
            search: String::new(),
            message: String::new(),
            searching: None,
            search_hist: Vec::new(),
            new_search: None,
            prompt: Prompt::SearchFwd,
            mark_line: None,
            sel: None,
            dragging: false,
            sel_moved: false,
            sel_all: false,
            drag_at: None,
            shown: Vec::new(),
        };
        v.decode();
        v
    }

    /// 検索の履歴（古い順）を渡す。less と同じく、開いてすぐ n N で最後に検索した文字列を探せる
    pub fn with_search_history(mut self, hist: Vec<String>) -> Self {
        self.search = hist.last().cloned().unwrap_or_default();
        self.search_hist = hist;
        self
    }

    /// 検索を確定した文字列があれば受け取る（履歴の保存用）
    pub fn take_new_search(&mut self) -> Option<String> {
        self.new_search.take()
    }

    /// 折り返すかどうかを決める（設定 view_wrap）
    pub fn wrapped(mut self, wrap: bool) -> Self {
        self.wrap = wrap;
        self
    }

    fn decode(&mut self) {
        self.rows_cache.borrow_mut().take();
        self.sel = None;
        self.found = None;
        self.hilite = None;
        let text: String = match self.enc {
            Enc::Hex => {
                self.text = String::new();
                self.starts = Vec::new();
                self.set_top(self.top);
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
        self.set_top(self.top);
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

    /// 1 行（改行は除く。タブはそのまま：展開は表示するときに見える範囲だけ行う）。
    /// テキストは本文をそのまま指すので、改行の無い長い行でも写さない
    fn line(&self, i: usize) -> std::borrow::Cow<'_, str> {
        if self.enc == Enc::Hex {
            let off = i * 16;
            let end = (off + 16).min(self.data.len());
            return hex_line(off, &self.data[off.min(end)..end]).into();
        }
        let Some(&s) = self.starts.get(i) else { return "".into() };
        let e = self.starts.get(i + 1).map(|&n| n - 1).unwrap_or(self.text.len());
        let l = &self.text[s..e.max(s)];
        let l = l.strip_suffix('\n').unwrap_or(l);
        l.strip_suffix('\r').unwrap_or(l).into()
    }

    /// 戻り値 false でビューア終了
    pub fn key_char(&mut self, c: char) -> bool {
        if let Some(edit) = self.searching.as_mut() {
            // 入力欄（Ctrl+V で貼り付け、↑↓ で前に検索した文字列）
            match edit.key_char(c) {
                EditResult::Enter => {
                    let s = edit.text();
                    self.searching = None;
                    match self.prompt {
                        Prompt::Line => match s.trim().parse::<usize>() {
                            Ok(n) if n >= 1 => self.goto_line(n - 1),
                            _ => self.message = "行番号を入力してください".into(),
                        },
                        p => {
                            if !s.is_empty() {
                                self.search_hist.retain(|h| *h != s);
                                self.search_hist.push(s.clone());
                                let over = self.search_hist.len().saturating_sub(SEARCH_HIST_MAX);
                                self.search_hist.drain(..over);
                                self.new_search = Some(s.clone());
                                self.search = s;
                            }
                            self.find_next(p == Prompt::SearchBack);
                        }
                    }
                }
                EditResult::Cancel => self.searching = None,
                EditResult::None => {}
            }
            return true;
        }
        self.message.clear();
        match c {
            '\x1b' | 'q' | 'Q' | 'v' | 'V' | '\r' => return false,
            ' ' => self.scroll(self.height as isize - 1),
            'j' => self.scroll(1),
            'k' => self.scroll(-1),
            'g' | '<' => self.set_top(0),
            'G' | '>' => self.go_end(),
            // WinFD: F/^ = 次検索, B/￥ = 前検索, L = 言語モード（文字コード）, TAB = 16進表示
            'f' | 'F' | '^' | '/' => self.start_prompt(Prompt::SearchFwd),
            'b' | 'B' | '\\' | '¥' => self.start_prompt(Prompt::SearchBack),
            'l' | 'L' | 'c' | 'C' => {
                self.enc = self.enc.next();
                self.bom = false;
                self.decode();
            }
            '\t' | 'h' | 'H' | 'x' | 'X' => self.toggle_hex(),
            'w' | 'W' => {
                self.wrap = !self.wrap;
                self.top_off = 0;
                self.left = 0;
                self.message = if self.wrap { "折り返して表示します" } else { "折り返さずに表示します（←→ で横に移動）" }.into();
            }
            'n' => self.find_next(false),
            'N' => self.find_next(true),
            _ => {}
        }
        true
    }

    fn start_prompt(&mut self, p: Prompt) {
        self.prompt = p;
        // 検索は前回の文字列を全選択して始める（そのまま Enter で同じ語、打てば置き換え）
        self.searching = Some(if p == Prompt::Line {
            LineEdit::new("", Vec::new())
        } else {
            LineEdit::new("", self.search_hist.clone()).recall_last()
        });
    }

    fn toggle_hex(&mut self) {
        if self.enc == Enc::Hex {
            let e = detect(&self.data).0;
            self.enc = if e == Enc::Hex { Enc::Utf8 } else { e };
        } else {
            self.enc = Enc::Hex;
        }
        self.set_top(0);
        self.decode();
    }

    fn goto_line(&mut self, i: usize) {
        self.set_top(i);
    }

    /// 先頭に表示する行を決める（その行の最初の段から）
    fn set_top(&mut self, i: usize) {
        self.top = i.min(self.line_count().saturating_sub(1));
        self.top_off = 0;
    }

    /// 最後のページへ
    fn go_end(&mut self) {
        (self.top, self.top_off) = self.end_pos();
    }

    /// 仮想キー。処理したら true（対応する WM_CHAR は捨てる）
    pub fn key_vk(&mut self, vk: u16, ctrl: bool, shift: bool) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
        if let Some(edit) = self.searching.as_mut() {
            // ←→ Home End Del ↑↓（履歴）は入力欄で。文字は WM_CHAR で受け取る
            edit.key_vk(vk);
            return false;
        }
        let page = self.height as isize - 1;
        if ctrl {
            self.message.clear();
            match vk {
                // WinFD テキストビューワ: Ctrl+T 先頭 / Ctrl+B 最後 / Ctrl+R 前頁 / Ctrl+C 次頁
                0x54 /* T */ => self.set_top(0),
                0x42 /* B */ => self.go_end(),
                0x52 /* R */ => self.scroll(-page),
                // 文字列を選んでいればコピー、選んでいなければ次頁
                0x43 /* C */ => match self.selected_text() {
                    Some(text) => match crate::set_clipboard_text(&text) {
                        Ok(()) => self.message = format!("クリップボードへコピーしました（{} 文字）", text.chars().count()),
                        Err(e) => self.message = e,
                    },
                    None => self.scroll(page),
                },
                0x41 /* A */ => self.select_all(),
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
                VK_HOME => self.set_top(0),
                VK_END => self.go_end(),
                _ => return false,
            }
            return true;
        }
        match vk {
            // Space は次ページ（key_char）、Shift+Space は前ページ。続く文字の Space は捨ててもらう
            VK_SPACE if shift => {
                self.message.clear();
                self.scroll(-page);
                return true;
            }
            VK_UP if shift => self.scroll(-page),
            VK_DOWN if shift => self.scroll(page),
            VK_UP => self.scroll(-1),
            VK_DOWN => self.scroll(1),
            VK_PRIOR => self.scroll(-page),
            VK_NEXT => self.scroll(page),
            VK_HOME => self.set_top(0),
            VK_END => self.go_end(),
            // 折り返しているときは横に動かさない
            VK_LEFT if !self.wrap => self.left = self.left.saturating_sub(8),
            VK_RIGHT if !self.wrap => self.left += 8,
            _ => {}
        }
        false
    }

    /// d 段（折り返さないときは d 行）動かす
    pub fn scroll(&mut self, d: isize) {
        if !self.wrap {
            let t = self.top as isize + d;
            self.top = t.clamp(0, self.max_top() as isize) as usize;
            self.top_off = 0;
            return;
        }
        let mut pos = (self.top, self.top_off);
        if d < 0 {
            pos = self.back_rows(pos, d.unsigned_abs());
        } else if d > 0 {
            for _ in 0..d {
                match self.next_row(pos) {
                    Some(p) => pos = p,
                    None => break,
                }
            }
            // 最後のページより先へは行かない（後ろに 1 ページ分の段が無ければ最後のページへ）
            let mut p = pos;
            for _ in 1..self.height.max(1) {
                match self.next_row(p) {
                    Some(q) => p = q,
                    None => {
                        pos = self.end_pos();
                        break;
                    }
                }
            }
        }
        (self.top, self.top_off) = pos;
    }

    /// 行 l を今の幅で折り返したときの各段の先頭（最後に使った行は覚えておく）
    fn with_rows<R>(&self, l: usize, f: impl FnOnce(&[usize]) -> R) -> R {
        let key = (l, self.width, width_generation());
        let mut c = self.rows_cache.borrow_mut();
        if !matches!(&*c, Some((k, _)) if *k == key) {
            *c = Some((key, row_starts(&self.line(l), self.width, usize::MAX)));
        }
        f(&c.as_ref().unwrap().1)
    }

    /// フォントが変わって文字幅が変わったら、先頭に表示していた文字を含む段から表示し直す。
    /// 段が減って最後のページより先になったら最後のページへ
    fn follow_width_change(&mut self) {
        let gen = width_generation();
        if std::mem::replace(&mut self.width_gen, gen) == gen || !self.wrap || (self.top, self.top_off) == (0, 0) {
            return;
        }
        let pos = (self.top, self.row_of(self.top, self.top_off));
        (self.top, self.top_off) = pos.min(self.end_pos());
    }

    /// 行 l の中のバイト位置 b を含む段の先頭（折り返さないときは 0）
    fn row_of(&self, l: usize, b: usize) -> usize {
        if !self.wrap {
            return 0;
        }
        self.with_rows(l, |s| s[s.partition_point(|&x| x <= b).saturating_sub(1)])
    }

    fn max_top(&self) -> usize {
        self.line_count().saturating_sub(self.height.max(1))
    }

    /// 最後のページの先頭（行, 段の先頭位置）
    fn end_pos(&self) -> (usize, usize) {
        if !self.wrap {
            return (self.max_top(), 0);
        }
        self.back_rows((self.line_count().saturating_sub(1), usize::MAX), self.height.max(1))
    }

    /// 次の段の先頭。最後の段なら None
    fn next_row(&self, (l, off): (usize, usize)) -> Option<(usize, usize)> {
        let line = self.line(l);
        let e = row_end(&line, off, self.width);
        if e < line.len() {
            Some((l, e))
        } else if l + 1 < self.line_count() {
            Some((l + 1, 0))
        } else {
            None
        }
    }

    /// `pos` から n 段戻った段の先頭（off = usize::MAX はその行の最後の段の後ろ）
    fn back_rows(&self, (mut l, mut off): (usize, usize), mut n: usize) -> (usize, usize) {
        if n == 0 {
            return (l, off);
        }
        loop {
            let found = self.with_rows(l, |s| {
                let k = s.partition_point(|&x| x < off);
                if k >= n { Ok(s[k - n]) } else { Err(k) }
            });
            match found {
                Ok(o) => return (l, o),
                Err(k) => n -= k,
            }
            if l == 0 {
                return (0, 0);
            }
            l -= 1;
            off = usize::MAX;
        }
    }

    fn find_next(&mut self, back: bool) {
        if self.search.is_empty() {
            return;
        }
        let needle = self.search.to_lowercase();
        let n = self.line_count();
        let hit = |i: usize| self.line(i).to_lowercase().contains(&needle);
        // 今の行の中から探し始める位置。前に見つけた位置がまだ先頭の段に見えていればその位置から、
        // そうでなければ先頭の段の始め（前へ探すときは先頭の段より前）から
        let here = find_all(&self.line(self.top), &needle);
        let last = self.found.filter(|&(l, b)| l == self.top && self.row_of(l, b) == self.top_off).map(|(_, b)| b);
        let found = if back {
            here.iter()
                .rev()
                .find(|&&(b, _)| match last {
                    Some(x) => b < x,
                    None => self.row_of(self.top, b) < self.top_off,
                })
                .map(|&(b, e)| (self.top, b, e))
                .or_else(|| (0..self.top).rev().find(|&i| hit(i)).and_then(|i| find_all(&self.line(i), &needle).last().map(|&(b, e)| (i, b, e))))
        } else {
            here.iter()
                .find(|&&(b, _)| match last {
                    Some(x) => b > x,
                    None => self.row_of(self.top, b) >= self.top_off,
                })
                .map(|&(b, e)| (self.top, b, e))
                .or_else(|| (self.top + 1..n).find(|&i| hit(i)).and_then(|i| find_all(&self.line(i), &needle).first().map(|&(b, e)| (i, b, e))))
        };
        // 見つからなければ、前に見つけた所の反転は消す（続けて探す位置 found はそのまま）
        self.hilite = found;
        match found {
            Some((i, b, _)) => {
                self.set_top(i);
                self.top_off = self.row_of(i, b);
                self.found = Some((i, b));
                if !self.wrap {
                    // 折り返さないときは一致した位置が見えるように横へ動かす
                    let x = col_of(&self.line(i), b);
                    let w = self.width.max(16);
                    self.left = if x + crate::grid::str_width(&self.search) <= w { 0 } else { (x - w / 2) / 8 * 8 };
                }
            }
            None => self.message = format!("「{}」は見つかりません", self.search),
        }
    }

    // ------------------------------------------------------------ マウスでの選択

    /// 画面の (col, row) にある文字。本文の外なら一番近い段の端
    fn hit(&self, col: usize, row: usize) -> Hit {
        let Some(&last) = self.shown.last() else { return Hit { line: self.top, before: 0, after: 0 } };
        let (i, col) = if row == 0 {
            (0, 0)
        } else if row > self.shown.len() {
            (self.shown.len() - 1, usize::MAX)
        } else {
            (row - 1, col)
        };
        let (l, off, e) = if i < self.shown.len() { self.shown[i] } else { last };
        let line = self.line(l);
        let (off, e, target) = if self.wrap { (off, e.min(line.len()), col) } else { (0, line.len(), col.saturating_add(self.left)) };
        if target == usize::MAX {
            return Hit { line: l, before: e, after: e };
        }
        let seg = &line[off.min(e)..e];
        let mut x = 0usize;
        let mut it = seg.char_indices().peekable();
        while let Some((i, ch)) = it.next() {
            let w = if ch == '\t' { 8 - x % 8 } else { char_width(ch) };
            if w == 0 {
                continue;
            }
            if target < x + w {
                // 後ろに続く結合文字（濁点など）も含める
                let mut after = i + ch.len_utf8();
                while let Some(&(j, c)) = it.peek() {
                    if c == '\t' || char_width(c) != 0 {
                        break;
                    }
                    after = j + c.len_utf8();
                    it.next();
                }
                return Hit { line: l, before: off + i, after: off + after };
            }
            x += w;
        }
        Hit { line: l, before: e, after: e }
    }

    /// 左ボタンを押した
    pub fn mouse_down(&mut self, col: usize, row: usize) {
        let h = self.hit(col, row);
        self.sel = Some((h, h));
        self.sel_moved = false;
        self.sel_all = false;
        self.dragging = true;
        self.drag_at = Some((col, row));
    }

    /// 左ボタンを押したまま動かした。本文の上・下の外へ出たらスクロールする
    pub fn mouse_drag(&mut self, col: usize, row: usize) {
        if !self.dragging {
            return;
        }
        if row == 0 {
            self.scroll(-1);
        } else if row > self.height {
            self.scroll(1);
        }
        self.drag_at = Some((col, row));
        self.extend_to(col, row);
    }

    fn extend_to(&mut self, col: usize, row: usize) {
        let h = self.hit(col, row);
        if let Some((a, c)) = self.sel.as_mut() {
            if h != *a {
                self.sel_moved = true;
            }
            *c = h;
        }
    }

    /// Ctrl+A：全部を選ぶ（Ctrl+C でコピー）。大きなファイルは読み込んだところまで
    fn select_all(&mut self) {
        // 改行だけのファイルは表示では空でも選ぶ（コピーするのは改行）
        let empty = if self.enc == Enc::Hex { self.data.is_empty() } else { self.text.is_empty() };
        self.dragging = false;
        self.drag_at = None;
        if empty {
            self.sel = None;
            self.sel_all = false;
            self.message = "選ぶ文字がありません".into();
            return;
        }
        let last = self.line_count().saturating_sub(1);
        let len = self.line(last).len();
        self.sel = Some((Hit { line: 0, before: 0, after: 0 }, Hit { line: last, before: len, after: len }));
        self.sel_moved = true;
        self.sel_all = true;
        self.message = if self.truncated { "読み込んだところまでを全部選びました（Ctrl+C でコピー）" } else { "全部を選びました（Ctrl+C でコピー）" }.into();
    }

    pub fn mouse_up(&mut self) {
        self.dragging = false;
        self.drag_at = None;
    }

    /// 選んだ範囲（行, バイト位置）の始めと終わり。押した文字と離した文字の両方を含む
    fn sel_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let (a, c) = self.sel?;
        if !self.sel_moved {
            return None;
        }
        let r = if (c.line, c.before) >= (a.line, a.before) { ((a.line, a.before), (c.line, c.after)) } else { ((c.line, c.before), (a.line, a.after)) };
        // Ctrl+A の全選択は、表示では空の範囲（改行だけのファイル）でも選んでいる
        (r.0 < r.1 || self.sel_all).then_some(r)
    }

    /// 選んだ文字列（行の区切りは CRLF）
    pub fn selected_text(&self) -> Option<String> {
        let ((l1, b1), (l2, b2)) = self.sel_range()?;
        let mut s = String::new();
        for l in l1..=l2 {
            let line = self.line(l);
            let from = if l == l1 { b1.min(line.len()) } else { 0 };
            let to = if l == l2 { b2.min(line.len()) } else { line.len() };
            if l > l1 {
                s.push_str("\r\n");
            }
            s.push_str(&line[from..to.max(from)]);
        }
        // 表示では数えない、ファイルの最後の改行
        if self.sel_all && self.enc != Enc::Hex && self.text.ends_with('\n') {
            s.push_str("\r\n");
        }
        Some(s)
    }

    /// 選んだ範囲を反転して描く（本文を描いた後で）
    fn draw_selection(&self, g: &mut Grid) {
        let Some(((l1, b1), (l2, b2))) = self.sel_range() else { return };
        for (row, &(l, off, e)) in self.shown.iter().enumerate() {
            if l < l1 || l > l2 {
                continue;
            }
            let line = self.line(l);
            let e = e.min(line.len());
            let a = if l == l1 { b1.max(off) } else { off };
            let b = if l == l2 { b2.min(e) } else { e };
            // 選択が次の行へ続くなら、行の終わりの改行の分も 1 桁塗る
            self.reverse_part(g, row, &line, (off, e), (a, b), l < l2);
        }
    }

    /// 最後に検索で見つけた 1 か所を反転して描く（本文を描いた後で）
    fn draw_found(&self, g: &mut Grid) {
        // 範囲は検索したときに決めたもの（小文字にすると 2 文字になる文字の一部に一致したときも、その文字ごと）
        let Some((fl, fb, fe)) = self.hilite else { return };
        let line = self.line(fl);
        for (row, &(l, off, e)) in self.shown.iter().enumerate() {
            let e = e.min(line.len());
            if l != fl || fe <= off || fb >= e {
                continue;
            }
            self.reverse_part(g, row, &line, (off, e), (fb.max(off), fe.min(e)), false);
        }
    }

    /// 表示した段 row（行 line の off..e）のうち、バイト位置 a..b を反転する。newline なら行の終わりの改行の分も 1 桁
    fn reverse_part(&self, g: &mut Grid, row: usize, line: &str, (off, e): (usize, usize), (a, b): (usize, usize), newline: bool) {
        let cols = g.cols;
        let y = 1 + row;
        if y >= g.rows {
            return;
        }
        let base = if self.wrap { off } else { 0 };
        let shift = if self.wrap { 0 } else { self.left };
        // 見える範囲（右端 + 改行の 1 桁）より先は数えない（改行の無い長い行でも行全体を走査しない）
        let cap = shift + cols + 1;
        let x0 = col_capped(&line[base..], a.min(e).max(base) - base, cap);
        let mut x1 = col_capped(&line[base..], b.max(a).min(e).max(base) - base, cap);
        if newline && e == line.len() && a <= e && x1 < cap {
            x1 += 1;
        }
        let (x0, x1) = (x0.saturating_sub(shift).min(cols), x1.saturating_sub(shift).min(cols));
        for x in x0..x1 {
            g.cells[y * cols + x].attr = attr::VIEW | attr::REVERSE;
        }
    }

    pub fn draw(&mut self, g: &mut Grid) {
        let rows = g.rows;
        let cols = g.cols;
        self.height = rows.saturating_sub(2).max(1);
        self.width = cols.max(1);
        self.follow_width_change();
        g.clear(attr::NORMAL);
        // 本文（見出しの % のため、表示した最後の行と、最後まで見えたかを先に求める）
        let mut body: Vec<String> = Vec::with_capacity(self.height);
        let mut shown = Vec::with_capacity(self.height);
        let mut last = self.top;
        let mut at_end = false;
        if self.wrap {
            let mut pos = Some((self.top, self.top_off));
            while body.len() < self.height {
                let Some((l, off)) = pos else {
                    at_end = true;
                    break;
                };
                let line = self.line(l);
                let off = off.min(line.len());
                let e = row_end(&line, off, self.width);
                body.push(visible_text(&line[off..e], 0, cols));
                shown.push((l, off, e));
                last = l;
                pos = if e < line.len() {
                    Some((l, e))
                } else if l + 1 < self.line_count() {
                    Some((l + 1, 0))
                } else {
                    None
                };
            }
            at_end |= pos.is_none();
        } else {
            for row in 0..self.height {
                let li = self.top + row;
                if li >= self.line_count() {
                    break;
                }
                body.push(visible_text(&self.line(li), self.left, cols));
                shown.push((li, 0, usize::MAX));
                last = li;
            }
            at_end = last + 1 >= self.line_count();
        }
        // ヘッダ
        g.fill(0, 0, cols, ' ', attr::HEADER);
        let total_lines = self.line_count().max(1);
        let pct = if at_end { 100 } else { ((last + 1) * 100) / total_lines };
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
        for (row, s) in body.iter().enumerate() {
            g.put(0, 1 + row, s, attr::VIEW, cols);
        }
        self.shown = shown;
        // ドラッグ中にスクロールしたら、今の表示でマウスの位置まで選択を伸ばし直す
        if let Some((c, r)) = self.drag_at {
            self.extend_to(c, r);
        }
        self.draw_found(g);
        self.draw_selection(g);
        // フッタ
        let y = rows - 1;
        g.fill(0, y, cols, ' ', attr::HELP);
        if let Some(edit) = self.searching.as_mut() {
            let label = match self.prompt {
                Prompt::SearchFwd => "次を検索（↑↓:履歴 Ctrl+V:貼り付け）: ",
                Prompt::SearchBack => "前を検索（↑↓:履歴 Ctrl+V:貼り付け）: ",
                Prompt::Line => "行番号: ",
            };
            let w = g.put(0, y, label, attr::INPUT, cols);
            edit.draw(g, w, y, cols.saturating_sub(w));
        } else if !self.message.is_empty() {
            g.put(0, y, &self.message, attr::ERROR, cols);
        } else {
            g.put(0, y, " F/^:次検索 B/\\:前検索 n/N:再検索 L:文字コード Tab:16進 W:折返し ^T/^B:先頭/最後 ^N:行指定 ^M/^J:マーク/戻る Esc:戻る", attr::HELP, cols);
        }
    }
}

/// 折り返し表示で、行の `off`（段の先頭）から幅 `cols` に入る 1 段の終わり（次の段の先頭のバイト位置）。
/// タブは段の左端から 8 桁ごと。幅より広い文字でも 1 段に 1 文字は入れる。
/// 段の後ろだけを見るので、改行の無い長い行でも先頭から数え直さない
fn row_end(line: &str, off: usize, cols: usize) -> usize {
    let b = line.as_bytes();
    let mut x = 0usize;
    let mut i = off;
    while i < b.len() {
        // ASCII は幅 1（よく出るので文字に直さずに数える）
        let (w, len) = match b[i] {
            b'\t' => ((8 - x % 8).min(cols.saturating_sub(x)).max(1), 1),
            0x20..=0x7e => (1, 1),
            _ => {
                let ch = line[i..].chars().next().unwrap();
                (char_width(ch), ch.len_utf8())
            }
        };
        if x > 0 && x + w > cols {
            return i;
        }
        x += w;
        i += len;
    }
    line.len()
}

/// 大文字小文字を区別せずに探した、`needle`（小文字にしたもの）が現れる範囲（行の中のバイト位置の始めと終わり）。
/// 小文字にすると 2 文字以上になる文字（İ など）の一部に一致したときは、その文字ごとを範囲にする
fn find_all(line: &str, needle: &str) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    if line.is_ascii() && needle.is_ascii() {
        let low = line.to_ascii_lowercase();
        return low.match_indices(needle).map(|(i, _)| (i, i + needle.len())).collect();
    }
    // 小文字にすると長さが変わる文字があるので、小文字の各バイトが元のどの文字から来たかを覚える
    let mut low = String::with_capacity(line.len());
    let mut from = Vec::with_capacity(line.len());
    for (i, ch) in line.char_indices() {
        for lc in ch.to_lowercase() {
            low.push(lc);
            from.resize(low.len(), (i, i + ch.len_utf8()));
        }
    }
    low.match_indices(needle).map(|(i, _)| (from[i].0, from[i + needle.len() - 1].1)).collect()
}

/// 行の中のバイト位置 b が表示される桁（タブは 8 桁ごと）
fn col_of(line: &str, b: usize) -> usize {
    let mut x = 0;
    for ch in line[..b].chars() {
        x += if ch == '\t' { 8 - x % 8 } else { char_width(ch) };
    }
    x
}

/// col_of と同じだが、cap 桁に達したらそこで数えるのをやめる
fn col_capped(line: &str, b: usize, cap: usize) -> usize {
    let mut x = 0;
    for ch in line[..b].chars() {
        if x >= cap {
            return cap;
        }
        x += if ch == '\t' { 8 - x % 8 } else { char_width(ch) };
    }
    x.min(cap)
}

/// 行を折り返したときの各段の先頭のうち `limit` より前のもの
fn row_starts(line: &str, cols: usize, limit: usize) -> Vec<usize> {
    let mut v = Vec::new();
    let mut off = 0;
    while off < limit {
        v.push(off);
        let e = row_end(line, off, cols);
        if e >= line.len() {
            break;
        }
        off = e;
    }
    v
}

/// 行のうち、横位置 `left` から幅 `cols` に見える部分（タブは 8 桁ごとに展開）。
/// 見える範囲を過ぎたらそこで止めるので、改行の無い長い行でも行全体を写したり展開したりしない
fn visible_text(line: &str, left: usize, cols: usize) -> String {
    let end = left + cols;
    let mut x = 0usize; // 論理位置
    let mut out = String::new();
    // 1 文字（幅 w）を置く。見える範囲を過ぎたら false
    let place = |out: &mut String, x: &mut usize, ch: char, w: usize| -> bool {
        if *x >= end || *x + w > end {
            return false;
        }
        if *x + w <= left {
            // まだ左にはみ出している
        } else if *x < left {
            out.push(' '); // 全角の途中で切れる
        } else {
            out.push(ch);
        }
        *x += w;
        true
    };
    for (n, seg) in line.split('\t').enumerate() {
        if n > 0 {
            let w = 8 - x % 8;
            for _ in 0..w {
                if !place(&mut out, &mut x, ' ', 1) {
                    return out;
                }
            }
        }
        for ch in display_chars(seg) {
            if !place(&mut out, &mut x, ch, char_width(ch)) {
                return out;
            }
        }
    }
    out
}

#[cfg(test)]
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
        (0..v.line_count()).map(|i| expand_tabs(&v.line(i))).collect()
    }

    #[test]
    fn visible_part_with_tabs_and_wide_chars() {
        assert_eq!(visible_text("ab\tc", 0, 20), "ab      c");
        assert_eq!(visible_text("ab\tc", 4, 20), "    c");
        assert_eq!(visible_text("ab\tc", 0, 5), "ab   ");
        // 全角が左端・右端で切れる
        assert_eq!(visible_text("あいう", 1, 10), " いう");
        assert_eq!(visible_text("あいう", 0, 5), "あい");
        // 描画と同じ結果になる（展開してから切ったものと一致）
        let s = "x\tあ\t\tz\tいいい\tend";
        for left in 0..30 {
            for cols in 1..20 {
                let full = expand_tabs(s);
                let mut want = String::new();
                let mut x = 0;
                for ch in full.chars() {
                    let w = char_width(ch);
                    if x + w > left + cols {
                        break;
                    }
                    if x + w <= left {
                    } else if x < left {
                        want.push(' ');
                    } else {
                        want.push(ch);
                    }
                    x += w;
                }
                assert_eq!(visible_text(s, left, cols), want, "left={} cols={}", left, cols);
            }
        }
    }

    /// フォントを変えて文字の桁数が変わったら、折り返しを数え直し、表示位置も新しい段に合わせる
    #[test]
    fn wrap_follows_font_change() {
        let set = |omega: usize| crate::grid::set_measurer(Box::new(move |c| if c == 'Ω' { omega } else { 1 }));
        let text = format!("{}\n", "Ω".repeat(80)); // Ω は 2 バイト
        let open = || Viewer::from_bytes("omega.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(10, 6); // 本文は 4 段
        let end = |v: &mut Viewer, g: &mut Grid| {
            v.draw(g);
            v.go_end();
            (v.top, v.top_off)
        };
        set(2);
        let mut v = open();
        let wide = end(&mut v, &mut g);
        // 全角 → 半角：描くだけで、開き直して最後へ行ったのと同じ位置になる
        set(1);
        v.draw(&mut g);
        let narrow = end(&mut open(), &mut g);
        assert_ne!(wide, narrow);
        assert_eq!((v.top, v.top_off), narrow);
        assert_eq!(end(&mut v, &mut g), narrow);
        // 途中の段：先頭に見えていた文字を含む段から（全角 5 文字の 4 段目 = 15 文字目 → 半角 10 文字の 2 段目）
        set(2);
        let mut v = open();
        v.draw(&mut g);
        v.scroll(3);
        assert_eq!((v.top, v.top_off), (0, 30));
        set(1);
        v.draw(&mut g);
        assert_eq!((v.top, v.top_off), (0, 20));
        // フォントが同じなら動かさない
        v.draw(&mut g);
        assert_eq!((v.top, v.top_off), (0, 20));
        set(1);
    }

    /// 改行の無い長い行（8MB のタブだけ）でも描画はすぐ終わる
    #[test]
    fn long_line_draws_quickly() {
        let n = 8 << 20;
        let mut v = Viewer::from_bytes("tabs.txt".into(), vec![b'\t'; n], n as u64);
        assert_eq!(v.line_count(), 1);
        let mut g = Grid::new(100, 30);
        // 検索で見つけた所を反転していても、行全体は見ない
        v.search = "\t".into();
        v.hilite = Some((0, 0, 1));
        let t = std::time::Instant::now();
        for _ in 0..20 {
            v.draw(&mut g);
        }
        v.left = 1000;
        v.draw(&mut g);
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "{:?}", t.elapsed());
        assert_eq!(reversed(&g, 1), (0..8).collect::<Vec<_>>(), "見つけたタブ 1 つ（8 桁）だけ");
    }

    /// 反転している桁（行ごと）
    fn reversed(g: &Grid, y: usize) -> Vec<usize> {
        (0..g.cols).filter(|&x| g.cells[y * g.cols + x].attr & attr::REVERSE != 0).collect()
    }

    /// 検索で見つけた文字列は反転して見せる（今見つけた 1 か所だけ。大文字小文字は区別しない）
    #[test]
    fn search_hits_are_reversed() {
        let text = "abc Needle x NEEDLE\r\n日本語ｎｅｅｄｌｅ\r\nnone\r\n";
        let mut v = Viewer::from_bytes("a.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(40, 10);
        v.draw(&mut g);
        assert!(reversed(&g, 1).is_empty(), "探す前は反転しない");
        v.search = "needle".into();
        v.find_next(false);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (4..10).collect::<Vec<_>>(), "同じ行の 2 つ目は塗らない");
        assert!(reversed(&g, 2).is_empty(), "全角は別の文字");
        assert!(reversed(&g, 3).is_empty());
        v.find_next(false);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (13..19).collect::<Vec<_>>(), "次を探すと、次の 1 か所に移る");
        // スクロールしても見つけた所は反転したまま
        v.scroll(1);
        v.scroll(-1);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (13..19).collect::<Vec<_>>());
        // 見つからない語を探した後は、前の位置を塗らない
        v.search = "nothing".into();
        v.find_next(false);
        v.draw(&mut g);
        assert!(reversed(&g, 1).is_empty());
        v.search = "ＮＥＥＤＬＥ".into();
        v.find_next(false);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (6..18).collect::<Vec<_>>(), "日本語（6 桁）の後ろの全角 6 文字");
        // 文字コードを変えると消える
        v.key_char('L');
        v.draw(&mut g);
        assert!((1..9).all(|y| reversed(&g, y).is_empty()));
        // 折り返し：段をまたぐ一致は両方の段で
        let text = "abcdefNEEDLExyz\n";
        let mut v = Viewer::from_bytes("w.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(10, 6);
        v.draw(&mut g);
        v.search = "needle".into();
        v.find_next(false);
        v.set_top(0);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (6..10).collect::<Vec<_>>());
        assert_eq!(reversed(&g, 2), vec![0, 1]);
        // 折り返さないで横に動かしたとき、長い行でも見えている位置に
        let s = format!("{}\tneedle{}needle", "a".repeat(200), "b".repeat(5000));
        let mut v = Viewer::from_bytes("l.txt".into(), s.clone().into_bytes(), s.len() as u64).wrapped(false);
        let mut g = Grid::new(40, 6);
        v.draw(&mut g);
        v.search = "needle".into();
        v.find_next(false);
        v.draw(&mut g);
        // タブで 208 桁目から。見えるのは 184 桁目から
        assert_eq!(v.left, 184);
        assert_eq!(reversed(&g, 1), (24..30).collect::<Vec<_>>());
        v.find_next(false);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1).len(), 6, "5000 桁先の 2 つ目へ動いて、そこだけ");
        // 小文字にすると 2 文字になる İ（i と結合文字の点）は、i で探して見つけたらその文字を反転する
        let text = "xİstanbul İ\n";
        let mut v = Viewer::from_bytes("i.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(40, 6);
        v.draw(&mut g);
        v.search = "i".into();
        v.find_next(false);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), vec![1]);
        // 点（İ の後ろ半分）から始まる一致も İ ごと
        let mut v = Viewer::from_bytes("i.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        v.draw(&mut g);
        v.search = "\u{307}s".into();
        v.find_next(false);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), vec![1, 2]);
    }

    #[test]
    fn mouse_selection_and_copy_text() {
        let text = "abc\tdef\r\n日本語のテキスト\r\nxyz\r\n";
        let mut v = Viewer::from_bytes("a.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(40, 10);
        v.draw(&mut g);
        // クリックしただけでは選ばない（Ctrl+C は今までどおり次頁）
        v.mouse_down(1, 1);
        v.mouse_up();
        assert_eq!(v.selected_text(), None);
        // 1 行の中：押した文字と離した文字の両方を含む。タブの上は「\t」
        v.mouse_down(1, 1);
        v.mouse_drag(9, 1); // 「abc」+ タブ（3〜7 桁）+「de」の e
        v.mouse_up();
        assert_eq!(v.selected_text().as_deref(), Some("bc\tde"));
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (1..10).collect::<Vec<_>>());
        // 全角：右半分を押しても、その文字から
        v.mouse_down(3, 2); // 「本」の右半分
        v.mouse_drag(6, 2); // 「の」の左半分
        assert_eq!(v.selected_text().as_deref(), Some("本語の"));
        // 後ろから前へ：行をまたぐと CRLF で区切る。行の終わりより右は行末まで
        v.mouse_down(1, 3);
        v.mouse_drag(30, 1);
        v.mouse_up();
        assert_eq!(v.selected_text().as_deref(), Some("\r\n日本語のテキスト\r\nxy"));
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), vec![11], "続く行の改行の分だけ（abc+タブ+def の後ろ）");
        assert_eq!(reversed(&g, 2), (0..17).collect::<Vec<_>>());
        assert_eq!(reversed(&g, 3), vec![0, 1]);
        // 本文より下まで引っ張ると最後の行の終わりまで
        v.mouse_down(0, 3);
        v.mouse_drag(0, 8);
        assert_eq!(v.selected_text().as_deref(), Some("xyz"));
        // 文字コードを変えると選択は消える
        v.key_char('L');
        assert_eq!(v.selected_text(), None);
    }

    /// Ctrl+A で全部を選び、Ctrl+C でコピーする文字列。最後の改行も含める
    #[test]
    fn ctrl_a_selects_everything() {
        let text = "abc\tdef\r\n日本語\r\nxyz\r\n";
        let mut v = Viewer::from_bytes("a.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(40, 10);
        v.draw(&mut g);
        assert!(v.key_vk(0x41, true, false));
        assert_eq!(v.selected_text().as_deref(), Some(text));
        assert!(v.message.contains("全部を選びました"), "{}", v.message);
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), (0..12).collect::<Vec<_>>(), "続く行の改行の分まで反転");
        assert_eq!(reversed(&g, 3), vec![0, 1, 2]);
        // クリックすれば選び直し
        v.mouse_down(0, 1);
        v.mouse_drag(1, 1);
        assert_eq!(v.selected_text().as_deref(), Some("ab"));
        // 改行で終わらないファイル・読み込みきれていないファイル
        let mut v = Viewer::from_bytes("b.txt".into(), b"one\ntwo".to_vec(), 100);
        v.draw(&mut g);
        v.key_vk(0x41, true, false);
        assert_eq!(v.selected_text().as_deref(), Some("one\r\ntwo"));
        assert!(v.message.contains("読み込んだところまで"), "{}", v.message);
        // 改行だけのファイルは改行をコピーする
        for (data, want) in [(&b"\n"[..], "\r\n"), (b"\r\n", "\r\n"), (b"\n\n", "\r\n\r\n")] {
            let mut v = Viewer::from_bytes("n.txt".into(), data.to_vec(), data.len() as u64);
            v.draw(&mut g);
            v.key_vk(0x41, true, false);
            assert_eq!(v.selected_text().as_deref(), Some(want), "{:?}", data);
            assert!(v.message.contains("全部を選びました"), "{}", v.message);
            v.draw(&mut g);
        }
        // 空のファイル
        let mut v = Viewer::from_bytes("c.txt".into(), Vec::new(), 0);
        v.draw(&mut g);
        v.key_vk(0x41, true, false);
        assert_eq!(v.selected_text(), None);
        assert_eq!(v.message, "選ぶ文字がありません");
    }

    #[test]
    fn mouse_selection_wrapped_and_scrolled() {
        // 折り返し：2 段目を押すと、その段の文字の位置になる
        let line: String = ('a'..='z').collect();
        let text = format!("{line}\n");
        let mut v = Viewer::from_bytes("w.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(10, 6);
        v.draw(&mut g);
        v.mouse_down(2, 2); // 2 段目の 3 文字目 = m
        v.mouse_drag(1, 3); // 3 段目の 2 文字目 = v
        assert_eq!(v.selected_text().as_deref(), Some("mnopqrstuv"));
        // 折り返さず横にずらしているとき
        let mut v = Viewer::from_bytes("w.txt".into(), text.as_bytes().to_vec(), text.len() as u64).wrapped(false);
        v.draw(&mut g);
        v.key_vk(windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RIGHT, false, false); // 8 桁右へ
        v.draw(&mut g);
        v.mouse_down(0, 1);
        v.mouse_drag(2, 1);
        assert_eq!(v.selected_text().as_deref(), Some("ijk"));
        v.draw(&mut g);
        assert_eq!(reversed(&g, 1), vec![0, 1, 2]);
        // 下へはみ出してドラッグするとスクロールして選択を伸ばす
        let text: String = (1..=50).map(|i| format!("line{i}\n")).collect();
        let mut v = Viewer::from_bytes("l.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        let mut g = Grid::new(20, 6); // 本文 4 行
        v.draw(&mut g);
        v.mouse_down(0, 1);
        v.mouse_drag(0, 5);
        v.draw(&mut g);
        v.mouse_drag(0, 5);
        v.draw(&mut g);
        v.mouse_up();
        assert_eq!(v.top, 2);
        assert_eq!(v.selected_text().unwrap().lines().last(), Some("line6"));
        // 選んでいなければ Ctrl+C は次頁
        let mut v = Viewer::from_bytes("l.txt".into(), text.as_bytes().to_vec(), text.len() as u64);
        v.draw(&mut g);
        v.key_vk(0x43, true, false);
        assert_eq!(v.top, 3);
    }

    /// 改行の無い長い行をまたいで選んでも、描くときは見える範囲だけ数える
    #[test]
    fn long_selected_line_draws_quickly() {
        let n = 8 << 20;
        let mut data = vec![b'\t'; n];
        data.extend_from_slice(b"\nnext\n");
        let mut v = Viewer::from_bytes("tabs.txt".into(), data, (n + 6) as u64).wrapped(false);
        let mut g = Grid::new(100, 30);
        v.draw(&mut g);
        v.mouse_down(3, 1);
        v.mouse_drag(2, 2);
        v.mouse_drag(2, 29); // 本文より下（行末まで）
        v.mouse_drag(2, 2);
        v.mouse_up();
        let t = std::time::Instant::now();
        for _ in 0..20 {
            v.draw(&mut g);
        }
        assert!(t.elapsed() < std::time::Duration::from_millis(500), "{:?}", t.elapsed());
        assert_eq!(reversed(&g, 1), (0..100).collect::<Vec<_>>(), "3 桁目は最初のタブ（0〜7 桁）の上");
        assert_eq!(reversed(&g, 2), vec![0, 1, 2]);
    }

    /// 検索欄は入力欄と同じ：↑↓ で前に検索した文字列、確定した文字列は履歴に入る
    #[test]
    fn search_history_in_prompt() {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_LEFT, VK_UP};
        let text = "one\ntwo\nthree\nfour\n";
        let mut v = Viewer::from_bytes("a.txt".into(), text.as_bytes().to_vec(), text.len() as u64).with_search_history(vec!["old".into()]);
        let mut g = Grid::new(60, 4);
        v.draw(&mut g);
        for c in "fthree\r".chars() {
            v.key_char(c);
        }
        assert_eq!(v.top, 2);
        assert_eq!(v.take_new_search().as_deref(), Some("three"));
        assert_eq!(v.take_new_search(), None);
        // f で前回の文字列が全選択で入っていて、そのまま Enter で同じ語を検索
        v.set_top(0);
        v.key_char('f');
        assert_eq!(v.searching.as_ref().unwrap().text(), "three");
        v.key_char('\r');
        assert_eq!(v.top, 2);
        // 打つと置き換わる
        v.set_top(0);
        v.key_char('f');
        v.key_char('t');
        assert_eq!(v.searching.as_ref().unwrap().text(), "t");
        v.key_char('\x1b');
        // ↑ でその前の履歴、↓ で前回の文字列に戻る
        v.key_char('f');
        v.key_vk(VK_UP, false, false);
        assert_eq!(v.searching.as_ref().unwrap().text(), "old");
        v.key_vk(0x28 /* VK_DOWN */, false, false);
        assert_eq!(v.searching.as_ref().unwrap().text(), "three");
        v.key_vk(VK_UP, false, false);
        assert_eq!(v.searching.as_ref().unwrap().text(), "old");
        // 入力欄の中で ← で戻って文字を足せる
        v.key_vk(VK_UP, false, false);
        v.key_char('\x15'); // Ctrl+U で消す
        for c in "fur".chars() {
            v.key_char(c);
        }
        v.key_vk(VK_LEFT, false, false);
        v.key_vk(VK_LEFT, false, false);
        v.key_char('o');
        assert_eq!(v.searching.as_ref().unwrap().text(), "four");
        v.draw(&mut g);
        assert!(body_line(&g, 3).starts_with("次を検索"), "{}", body_line(&g, 3));
        v.key_char('\r');
        assert_eq!(v.top, 3);
        assert_eq!(v.search_hist, ["old", "three", "four"]);
        // 行番号の入力には検索の履歴を出さない
        v.key_vk(0x4E, true, false);
        v.key_vk(VK_UP, false, false);
        assert_eq!(v.searching.as_ref().unwrap().text(), "");
        v.key_char('\x1b');
        assert!(v.searching.is_none());
    }

    /// less と同じく、開いてすぐ n N で最後に検索した文字列を探す
    #[test]
    fn n_right_after_open_uses_last_search() {
        let text = "one\nthree\ntwo\nthree\nfour\n";
        let open = |hist: Vec<String>| Viewer::from_bytes("a.txt".into(), text.as_bytes().to_vec(), text.len() as u64).with_search_history(hist);
        let mut v = open(vec!["old".into(), "three".into()]);
        let mut g = Grid::new(60, 4);
        v.draw(&mut g);
        v.key_char('n');
        assert_eq!(v.top, 1);
        assert_eq!(v.hilite, Some((1, 0, 5)));
        v.key_char('n');
        assert_eq!(v.top, 3);
        v.key_char('N');
        assert_eq!(v.top, 1);
        assert_eq!(v.take_new_search(), None, "n だけでは履歴を足さない");
        // 履歴が無ければ何もしない
        let mut v = open(Vec::new());
        v.draw(&mut g);
        v.key_char('n');
        assert_eq!(v.top, 0);
        assert_eq!(v.hilite, None);
    }

    fn body_line(g: &Grid, y: usize) -> String {
        g.cells[y * g.cols..(y + 1) * g.cols].iter().filter(|c| !c.cont).map(|c| c.ch).collect()
    }

    fn body(v: &mut Viewer, cols: usize, rows: usize) -> Vec<String> {
        let mut g = Grid::new(cols, rows);
        v.draw(&mut g);
        let text = |y: usize| -> String { (0..cols).map(|x| g.cells[y * cols + x]).filter(|c| !c.cont).map(|c| c.ch).collect() };
        let mut v: Vec<String> = (1..rows - 1).map(|y| text(y).trim_end().to_string()).collect();
        while v.last().is_some_and(|s| s.is_empty()) {
            v.pop();
        }
        v
    }

    /// 長い行は画面の幅で折り返し、スクロールは段ごと
    #[test]
    fn long_lines_wrap() {
        let mut v = Viewer::from_bytes("a.txt".into(), b"0123456789abcdefghij\nxy\n\xe3\x81\x82\xe3\x81\x84\xe3\x81\x86\xe3\x81\x88\xe3\x81\x8a\n".to_vec(), 40);
        // 幅 8、本文 4 段
        assert_eq!(body(&mut v, 8, 6), vec!["01234567", "89abcdef", "ghij", "xy"]);
        v.scroll(1);
        assert_eq!(body(&mut v, 8, 6), vec!["89abcdef", "ghij", "xy", "あいうえ"]);
        assert_eq!(v.top, 0);
        // 全角は段の境目で切らずに次の段へ（幅 7 なら 3 文字ずつ）
        v.set_top(2);
        assert_eq!(body(&mut v, 7, 6), vec!["あいう", "えお"]);
        // 最後へ：最後の 4 段が見える。戻ると 1 段ずつ
        body(&mut v, 8, 6);
        v.go_end();
        assert_eq!(body(&mut v, 8, 6), vec!["ghij", "xy", "あいうえ", "お"]);
        v.scroll(1);
        assert_eq!(v.top, 0, "最後より先へは行かない");
        v.scroll(-2);
        assert_eq!(body(&mut v, 8, 6), vec!["01234567", "89abcdef", "ghij", "xy"]);
        // タブは段の左端から 8 桁ごと
        let mut v = Viewer::from_bytes("t.txt".into(), b"abcdefghijk\tz".to_vec(), 13);
        assert_eq!(body(&mut v, 8, 5), vec!["abcdefgh", "ijk", "z"]);
        // W で切り替え：折り返さなければ右は切れ、←→ で横に動く
        assert!(v.key_char('w'));
        assert!(!v.wrap);
        assert_eq!(body(&mut v, 8, 5), vec!["abcdefgh"]);
        v.key_vk(windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RIGHT, false, false);
        assert_eq!(body(&mut v, 8, 5), vec!["ijk     ".trim_end()]);
    }

    /// 改行の無い長い行（8MB）を折り返しても、最後へ・ページ戻しはすぐ終わる
    #[test]
    fn long_line_wraps_quickly() {
        let n = 8 << 20;
        let mut v = Viewer::from_bytes("a.txt".into(), vec![b'a'; n], n as u64);
        let mut g = Grid::new(100, 30);
        v.draw(&mut g);
        let t = std::time::Instant::now();
        // ↓ を 20 回：最後のページの位置は数えない
        for _ in 0..20 {
            v.scroll(1);
            v.draw(&mut g);
        }
        assert_eq!(v.top_off, 2000);
        let down = t.elapsed();
        assert!(down < std::time::Duration::from_millis(300), "{:?}", down);
        // 最後へ・ページ戻し・最後で ↓：段の位置は 1 度だけ数える
        let t = std::time::Instant::now();
        v.go_end();
        for _ in 0..5 {
            v.scroll(-28);
        }
        v.go_end();
        for _ in 0..20 {
            v.scroll(1);
            v.draw(&mut g);
        }
        assert_eq!(v.top_off, n - n % 100 - 100 * 27);
        for _ in 0..5 {
            v.scroll(-28);
            v.draw(&mut g);
        }
        assert!(t.elapsed() < std::time::Duration::from_millis(2000), "{:?}", t.elapsed());
        assert_eq!(v.top_off, n - n % 100 - 100 * (28 * 5 + 27));
    }

    /// 長い行の後ろの方で見つかったら、その段を先頭に表示する。続けて探すと同じ行の次の一致へ
    #[test]
    fn search_shows_match_in_long_line() {
        let mut s = "a".repeat(250);
        s.push_str("Needle");
        s.push_str(&"b".repeat(300));
        s.push_str("ＮＥＥＤＬＥ needle\nnext needle\n");
        let mut v = Viewer::from_bytes("a.txt".into(), s.clone().into_bytes(), s.len() as u64);
        body(&mut v, 100, 6);
        v.search = "needle".into();
        v.find_next(false);
        assert_eq!((v.top, v.top_off), (0, 200));
        assert!(body(&mut v, 100, 6)[0].contains("Needle"));
        v.find_next(false);
        assert_eq!((v.top, v.top_off), (0, 500), "全角の後ろの needle の段");
        assert!(body(&mut v, 100, 6)[0].contains("needle"));
        v.find_next(false);
        assert_eq!((v.top, v.top_off), (1, 0));
        v.find_next(true);
        assert_eq!((v.top, v.top_off), (0, 500));
        v.find_next(true);
        assert_eq!((v.top, v.top_off), (0, 200));
        // 全角の検索語（大文字小文字は区別しない）
        v.search = "ｎｅｅｄｌｅ".into();
        v.set_top(0);
        v.find_next(false);
        assert_eq!((v.top, v.top_off), (0, 500));
        // 折り返さないときは横に動かして見せる
        v.wrap = false;
        v.set_top(1);
        v.search = "Needle".into();
        v.find_next(true);
        assert_eq!(v.top, 0);
        assert_eq!(v.left, 512);
        assert!(body(&mut v, 100, 6)[0].contains("ＮＥＥＤＬＥ needle"), "後ろ向きなので行の最後の一致");
        assert_eq!(find_all("xÄÄx", "äx"), vec![(3, 6)]);
        // 折り返さないとき、1 行だけのファイルでも行の中の一致を順に探す
        let s = format!("{}NEEDLE{}needle", "a".repeat(200), "b".repeat(200));
        let mut v = Viewer::from_bytes("a.txt".into(), s.clone().into_bytes(), s.len() as u64).wrapped(false);
        body(&mut v, 100, 6);
        v.search = "needle".into();
        v.find_next(false);
        assert_eq!(v.found, Some((0, 200)));
        assert!(body(&mut v, 100, 6)[0].contains("NEEDLE"));
        v.find_next(false);
        assert_eq!(v.found, Some((0, 406)));
        assert!(body(&mut v, 100, 6)[0].contains("needle"));
        v.find_next(false);
        assert_eq!(v.message, "「needle」は見つかりません");
        v.find_next(true);
        assert_eq!(v.found, Some((0, 200)));
        // 折り返していても、同じ段に 2 つあればどちらも見つける
        let mut v = Viewer::from_bytes("a.txt".into(), b"x needle needle\nneedle".to_vec(), 22);
        body(&mut v, 100, 6);
        v.search = "needle".into();
        v.find_next(false);
        assert_eq!(v.found, Some((0, 2)));
        v.find_next(false);
        assert_eq!(v.found, Some((0, 9)));
        v.find_next(false);
        assert_eq!(v.found, Some((1, 0)));
        v.find_next(true);
        assert_eq!(v.found, Some((0, 9)));    }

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
