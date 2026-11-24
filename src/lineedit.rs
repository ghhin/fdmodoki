//! 1 行入力欄

use crate::grid::{attr, char_width, Grid};

pub enum EditResult {
    None,
    Enter,
    Cancel,
}

pub struct LineEdit {
    pub buf: Vec<char>,
    pub pos: usize,
    scroll: usize,
    hist: Vec<String>,
    hist_idx: Option<usize>,
    /// 初回入力で全置換するか（初期値が選択状態）
    fresh: bool,
}

impl LineEdit {
    pub fn new(init: &str, hist: Vec<String>) -> LineEdit {
        let buf: Vec<char> = init.chars().collect();
        LineEdit { pos: buf.len(), buf, scroll: 0, hist, hist_idx: None, fresh: false }
    }

    pub fn with_pos(mut self, pos: usize) -> Self {
        self.pos = pos.min(self.buf.len());
        self
    }

    pub fn selected(mut self) -> Self {
        self.fresh = true;
        self
    }

    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    fn set(&mut self, s: &str) {
        self.buf = s.chars().collect();
        self.pos = self.buf.len();
    }

    pub fn key_char(&mut self, c: char) -> EditResult {
        let fresh = std::mem::replace(&mut self.fresh, false);
        match c {
            '\r' => return EditResult::Enter,
            '\x1b' => return EditResult::Cancel,
            '\x08' => {
                if fresh {
                    self.set("");
                } else if self.pos > 0 {
                    self.pos -= 1;
                    self.buf.remove(self.pos);
                }
            }
            '\x15' => self.set(""), // Ctrl+U
            '\x16' => {
                // Ctrl+V
                if let Some(t) = crate::clipboard_text() {
                    if fresh {
                        self.set("");
                    }
                    for ch in t.chars().filter(|c| *c != '\r' && *c != '\n') {
                        self.buf.insert(self.pos, ch);
                        self.pos += 1;
                    }
                }
            }
            // Ctrl+A: 全選択（続けて打つと置き換え、BS で消去、←→ で解除）
            '\x01' => {
                self.pos = self.buf.len();
                self.fresh = true;
            }
            '\x05' => self.pos = self.buf.len(), // Ctrl+E
            c if (c as u32) >= 0x20 && c != '\u{7f}' => {
                if fresh {
                    self.set("");
                }
                self.buf.insert(self.pos, c);
                self.pos += 1;
            }
            _ => {}
        }
        EditResult::None
    }

    /// 仮想キー。選択状態（初期値の全置換）は、ここで実際に処理したキーでだけ解除する。
    /// 文字キーの WM_KEYDOWN でも呼ばれるので、それ以外では `fresh` を変えない
    /// （変えると最初の文字が既存の値の末尾に追加されてしまう）。
    pub fn key_vk(&mut self, vk: u16) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
        if !matches!(vk, VK_LEFT | VK_RIGHT | VK_HOME | VK_END | VK_DELETE | VK_UP | VK_DOWN) {
            return;
        }
        let fresh = std::mem::replace(&mut self.fresh, false);
        match vk {
            VK_LEFT => self.pos = self.pos.saturating_sub(1),
            VK_RIGHT => self.pos = (self.pos + 1).min(self.buf.len()),
            VK_HOME => self.pos = 0,
            VK_END => self.pos = self.buf.len(),
            VK_DELETE => {
                if fresh {
                    self.set("");
                } else if self.pos < self.buf.len() {
                    self.buf.remove(self.pos);
                }
            }
            VK_UP => {
                if self.hist.is_empty() {
                    return;
                }
                let i = match self.hist_idx {
                    None => self.hist.len() - 1,
                    Some(0) => 0,
                    Some(i) => i - 1,
                };
                self.hist_idx = Some(i);
                let s = self.hist[i].clone();
                self.set(&s);
            }
            VK_DOWN => {
                if let Some(i) = self.hist_idx {
                    if i + 1 < self.hist.len() {
                        self.hist_idx = Some(i + 1);
                        let s = self.hist[i + 1].clone();
                        self.set(&s);
                    } else {
                        self.hist_idx = None;
                        self.set("");
                    }
                }
            }
            _ => {}
        }
    }

    /// 幅 w の欄に描画し、キャレット位置を grid に設定
    pub fn draw(&mut self, g: &mut Grid, x: usize, y: usize, w: usize) {
        if w < 2 {
            return;
        }
        let widths: Vec<usize> = self.buf.iter().map(|c| char_width(*c)).collect();
        let caret_x = |from: usize| -> usize { widths[from..self.pos].iter().sum() };
        if self.pos < self.scroll {
            self.scroll = self.pos;
        }
        while self.scroll < self.pos && caret_x(self.scroll) >= w {
            self.scroll += 1;
        }
        let s: String = self.buf[self.scroll..].iter().collect();
        let a = if self.fresh { attr::CURSOR } else { attr::INPUT };
        g.fill(x, y, w, ' ', attr::INPUT);
        g.put(x, y, &s, a, w);
        g.caret = Some((x + caret_x(self.scroll), y));
    }
}
