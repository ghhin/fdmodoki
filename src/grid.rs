//! 文字グリッド（仮想テキスト画面）。
//! 全角文字は 2 セルを占有し、2 セル目は `cont = true` の継続セルになる。

use std::cell::RefCell;
use std::collections::HashMap;
use unicode_normalization::UnicodeNormalization;
use unicode_width::UnicodeWidthChar;

/// 色属性（パレットのインデックス）
pub type Attr = u8;

pub mod attr {
    use super::Attr;
    pub const NORMAL: Attr = 0;
    pub const DIR: Attr = 1;
    pub const HIDDEN: Attr = 2;
    pub const MARKED: Attr = 3;
    pub const CURSOR: Attr = 4;
    pub const CURSOR_MARKED: Attr = 5;
    pub const HEADER: Attr = 6;
    pub const HELP: Attr = 7;
    pub const DIALOG: Attr = 8;
    pub const DIALOG_HI: Attr = 9;
    pub const INPUT: Attr = 10;
    pub const EXEC: Attr = 11;
    pub const FRAME: Attr = 12;
    pub const ERROR: Attr = 13;
    pub const BAR: Attr = 14;
    pub const INFO: Attr = 15;
    pub const LINK: Attr = 16;
    pub const DIM: Attr = 17;
    /// ファンクションキー欄のラベル
    pub const FKEY: Attr = 18;
    /// ファンクションキー欄の、対応する英字キーの文字
    pub const FKEY_KEY: Attr = 19;
    /// 一覧：システム属性 (S) の付いたファイル・ディレクトリ
    pub const ATTR_S: Attr = 20;
    /// 一覧：隠し属性 (H)
    pub const ATTR_H: Attr = 21;
    /// 一覧：読み取り専用属性 (R)
    pub const ATTR_R: Attr = 22;
    /// 一覧：ファイル（属性の付いていない、実行ファイル以外）。他の場所の NORMAL とは別に色を変えられる
    pub const FILE: Attr = 23;
    /// テキストビューアの本文
    pub const VIEW: Attr = 24;
    /// 他の属性に足すと文字色と背景色を入れ替える（一覧のカーソル：その行の色の反転）
    pub const REVERSE: Attr = 0x80;
}

/// (前景色, 背景色) を 0xRRGGBB で
pub const PALETTE: [(u32, u32); 25] = [
    (0xC0C0C0, 0x000000), // NORMAL
    (0x40E0FF, 0x000000), // DIR
    (0x707070, 0x000000), // HIDDEN
    (0xFFFF40, 0x000000), // MARKED
    (0x000000, 0x40B0C0), // CURSOR
    (0x000000, 0xE0E040), // CURSOR_MARKED
    (0xFFFFFF, 0x000080), // HEADER
    (0x000000, 0xA0A0A0), // HELP
    (0xFFFFFF, 0x0030A0), // DIALOG
    (0xFFFF60, 0x0030A0), // DIALOG_HI
    (0x000000, 0xE0E0E0), // INPUT
    (0x70FF70, 0x000000), // EXEC
    (0x60A0C0, 0x000000), // FRAME
    (0xFFFFFF, 0xA00000), // ERROR
    (0x000000, 0x40C040), // BAR
    (0xE0E0E0, 0x202020), // INFO
    (0xFF80FF, 0x000000), // LINK
    (0x808080, 0x0030A0), // DIM (dialog)
    (0x000000, 0x00E0E0), // FKEY
    (0x000000, 0xFFFF00), // FKEY_KEY
    (0xFF00FF, 0x000000), // ATTR_S
    (0x0000FF, 0x000000), // ATTR_H
    (0x00FF00, 0x000000), // ATTR_R
    (0xC0C0C0, 0x000000), // FILE
    (0xC0C0C0, 0x000000), // VIEW
];

thread_local! {
    // 設定で変えた文字色（u32::MAX なら PALETTE のまま）。描画するスレッド（ウィンドウのスレッド）ごとに持つので、
    // 並んで走る試験どうしで色を上書きし合わない
    static FG: [std::cell::Cell<u32>; PALETTE.len()] = const { [const { std::cell::Cell::new(u32::MAX) }; PALETTE.len()] };
}

/// 文字色を設定の色に変える
pub fn set_fg(a: Attr, rgb: u32) {
    FG.with(|f| f[a as usize].set(rgb));
}

/// 表示する (前景色, 背景色)。文字色は設定で変えていればその色
pub fn color(a: Attr) -> (u32, u32) {
    if a & attr::REVERSE != 0 {
        let (fg, bg) = color(a & !attr::REVERSE);
        return (bg, fg);
    }
    let (fg, bg) = PALETTE[a as usize];
    match FG.with(|f| f[a as usize].get()) {
        u32::MAX => (fg, bg),
        c => (c, bg),
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Cell {
    pub ch: char,
    pub attr: Attr,
    /// 全角文字の右半分
    pub cont: bool,
}

impl Default for Cell {
    fn default() -> Self {
        Cell { ch: ' ', attr: attr::NORMAL, cont: false }
    }
}

pub struct Grid {
    pub cols: usize,
    pub rows: usize,
    pub cells: Vec<Cell>,
    /// IME 変換ウィンドウ / キャレット位置 (col,row)
    pub caret: Option<(usize, usize)>,
    /// 文字の上に描く画像（画像ビューア）
    pub picture: Option<PicArea>,
    /// 2 文字分の場所に描くアイコン（左端の col, row, HICON）
    pub icons: Vec<(usize, usize, isize)>,
}

/// 画像を描く領域（セル単位）と表示方法
pub struct PicArea {
    pub pic: std::rc::Rc<crate::picture::Picture>,
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
    /// true: 等倍、false: 領域に合わせて拡大縮小
    pub actual: bool,
    /// 全体表示で小さい画像を拡大する
    pub enlarge: bool,
    /// 等倍で領域に収まらないときの表示位置（0.0〜1.0、横・縦）
    pub pan: (f32, f32),
}

impl Grid {
    pub fn new(cols: usize, rows: usize) -> Self {
        Grid { cols, rows, cells: vec![Cell::default(); cols * rows], caret: None, picture: None, icons: Vec::new() }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.cols = cols.max(1);
        self.rows = rows.max(1);
        self.cells = vec![Cell::default(); self.cols * self.rows];
    }

    pub fn clear(&mut self, a: Attr) {
        for c in self.cells.iter_mut() {
            *c = Cell { ch: ' ', attr: a, cont: false };
        }
        self.caret = None;
        self.picture = None;
        self.icons.clear();
    }

    pub fn fill(&mut self, x: usize, y: usize, w: usize, ch: char, a: Attr) {
        if y >= self.rows {
            return;
        }
        for i in x..(x + w).min(self.cols) {
            self.cells[y * self.cols + i] = Cell { ch, attr: a, cont: false };
        }
    }

    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, a: Attr) {
        for yy in y..(y + h).min(self.rows) {
            self.fill(x, yy, w, ' ', a);
        }
    }

    /// 文字列を書き込む。書き込んだセル幅を返す。`maxw` を超える分は切り捨て。
    pub fn put(&mut self, x: usize, y: usize, s: &str, a: Attr, maxw: usize) -> usize {
        if y >= self.rows {
            return 0;
        }
        let limit = (x + maxw).min(self.cols);
        let mut cx = x;
        for ch in display_chars(s) {
            let w = char_width(ch);
            if w == 0 {
                continue;
            }
            if cx + w > limit {
                break;
            }
            let idx = y * self.cols + cx;
            self.cells[idx] = Cell { ch, attr: a, cont: false };
            if w == 2 {
                self.cells[idx + 1] = Cell { ch: ' ', attr: a, cont: true };
            }
            cx += w;
        }
        cx - x
    }

    /// 罫線付きの箱を描く
    pub fn frame(&mut self, x: usize, y: usize, w: usize, h: usize, a: Attr, title: &str) {
        if w < 2 || h < 2 {
            return;
        }
        self.fill_rect(x, y, w, h, a);
        self.fill(x + 1, y, w - 2, '─', a);
        self.fill(x + 1, y + h - 1, w - 2, '─', a);
        for yy in y + 1..y + h - 1 {
            self.fill(x, yy, 1, '│', a);
            self.fill(x + w - 1, yy, 1, '│', a);
        }
        self.fill(x, y, 1, '┌', a);
        self.fill(x + w - 1, y, 1, '┐', a);
        self.fill(x, y + h - 1, 1, '└', a);
        self.fill(x + w - 1, y + h - 1, 1, '┘', a);
        if !title.is_empty() {
            let t = format!(" {} ", title);
            let tw = str_width(&t).min(w.saturating_sub(4));
            self.put(x + (w - tw) / 2, y, &t, a, tw);
        }
    }
}

// ---------------------------------------------------------------------------
// 文字幅

/// 文字の幅を測る関数（フォントを選んだウィンドウ側から渡す）
type Measurer = Box<dyn Fn(char) -> usize>;

thread_local! {
    static MEASURER: RefCell<Option<Measurer>> = RefCell::new(None);
    static WIDTH_CACHE: RefCell<HashMap<char, u8>> = RefCell::new(HashMap::new());
    static WIDTH_GEN: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// 実フォントで文字の幅を測る関数を設定する（フォント変更時に呼ぶ）
pub fn set_measurer(f: Box<dyn Fn(char) -> usize>) {
    MEASURER.with(|m| *m.borrow_mut() = Some(f));
    WIDTH_CACHE.with(|c| c.borrow_mut().clear());
    WIDTH_GEN.with(|g| g.set(g.get() + 1));
}

/// 文字幅の測り方（フォント）が変わるたびに増える番号。文字幅から計算したものを覚えておくときは、これが同じ間だけ使う
pub fn width_generation() -> u64 {
    WIDTH_GEN.with(|g| g.get())
}

pub fn is_box_char(ch: char) -> bool {
    matches!(ch, '─' | '│' | '┌' | '┐' | '└' | '┘' | '├' | '┤' | '┬' | '┴' | '┼')
}

/// 表示セル幅（0,1,2）
pub fn char_width(ch: char) -> usize {
    if is_box_char(ch) {
        return 1;
    }
    if (ch as u32) < 0x20 || ch == '\u{7f}' {
        return 1; // 制御文字は置換して表示
    }
    let narrow = ch.width().unwrap_or(1);
    if ch.is_ascii() || narrow != 1 {
        return narrow;
    }
    // 全角と決まっていない文字は、フォントによって半角でも全角でも描かれるので実フォントの字形幅で決める。
    // （width_cjk は Ω・α・Ж などの文字を曖昧幅に含めないので、それとの違いでは選べない）
    if let Some(w) = WIDTH_CACHE.with(|c| c.borrow().get(&ch).copied()) {
        return w as usize;
    }
    // 表示するときは NFC にする（Ω オーム記号 U+2126 → ギリシャ文字 U+03A9）ので、その字形で測る
    let mut nfc = std::iter::once(ch).nfc();
    let shown = match (nfc.next(), nfc.next()) {
        (Some(c), None) => c,
        _ => ch,
    };
    let w = MEASURER.with(|m| m.borrow().as_ref().map(|f| f(shown))).unwrap_or(narrow);
    let w = w.clamp(1, 2);
    WIDTH_CACHE.with(|c| c.borrow_mut().insert(ch, w as u8));
    w
}

/// 表示用の文字列（NFC 正規化 + 制御文字置換）
/// macOS 由来の濁点分離 (NFD) ファイル名もまとまって表示される。
pub fn display_chars(s: &str) -> impl Iterator<Item = char> + '_ {
    s.nfc().map(|c| if (c as u32) < 0x20 || c == '\u{7f}' { '?' } else { c })
}

pub fn str_width(s: &str) -> usize {
    display_chars(s).map(char_width).sum()
}

/// 幅 `w` に収まるよう末尾を切る
pub fn truncate(s: &str, w: usize) -> String {
    let mut out = String::new();
    let mut cw = 0;
    for ch in display_chars(s) {
        let c = char_width(ch);
        if cw + c > w {
            break;
        }
        cw += c;
        out.push(ch);
    }
    out
}

/// 幅 `w` ごとに折り返す（2 行目以降は字下げ 2）
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(4);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cw = 0;
    for ch in display_chars(s) {
        let c = char_width(ch);
        if cw + c > w {
            out.push(std::mem::take(&mut cur));
            cur.push_str("  ");
            cw = 2;
        }
        cur.push(ch);
        cw += c;
    }
    out.push(cur);
    out
}

/// 先頭を切って末尾 `w` 幅を残す（パス表示用）
pub fn truncate_left(s: &str, w: usize) -> String {
    if str_width(s) <= w {
        return s.to_string();
    }
    let chars: Vec<char> = display_chars(s).collect();
    let mut cw = char_width('…'); // 先頭の '…'（曖昧幅なのでフォント依存）
    let mut start = chars.len();
    while start > 0 {
        let c = char_width(chars[start - 1]);
        if cw + c > w {
            break;
        }
        cw += c;
        start -= 1;
    }
    let mut out = String::from("…");
    out.extend(&chars[start..]);
    out
}

/// ファイル名を幅に収める。拡張子は残して途中を `…` で省略
/// （`~` は 8.3 形式の短い名前などファイル名そのものに使われるので、省略の印には使わない）
pub fn fit_name(name: &str, w: usize) -> String {
    if str_width(name) <= w {
        return name.to_string();
    }
    let ew_dots = char_width('…'); // 曖昧幅なのでフォント依存（1 か 2）
    if w < ew_dots + 2 {
        return truncate(name, w);
    }
    if let Some(dot) = name.rfind('.') {
        let ext = &name[dot..];
        let ew = str_width(ext);
        if dot > 0 && ew <= 8 && ew + ew_dots + 1 < w {
            let base = truncate(&name[..dot], w - ew - ew_dots);
            return format!("{}…{}", base, ext);
        }
    }
    format!("{}…", truncate(name, w - ew_dots))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 全角で描くフォントでは Ω・α なども 2 桁と数え、次の文字と重ならない
    #[test]
    fn width_follows_font_for_letters_too() {
        assert_eq!(char_width('Ω'), 1);
        // MS ゴシックなどのように、ギリシャ文字・キリル文字・①を全角で描くフォント
        set_measurer(Box::new(|c| if matches!(c, '\u{391}'..='\u{3c9}' | '\u{410}'..='\u{44f}' | '①') { 2 } else { 1 }));
        for c in ['\u{3a9}', '\u{2126}', 'α', 'Ж', '①', 'あ'] {
            assert_eq!(char_width(c), 2, "{c:?}");
        }
        for c in ['M', 'é', 'ｱ'] {
            assert_eq!(char_width(c), 1, "{c:?}");
        }
        assert_eq!(char_width('\u{301}'), 0);
        let mut g = Grid::new(10, 1);
        assert_eq!(g.put(0, 0, "1M\u{2126}な", attr::NORMAL, 10), 6);
        assert!(g.cells[2].ch == '\u{3a9}' && g.cells[3].cont && g.cells[4].ch == 'な');
        // 同じスレッドで続けて走る試験に残さない
        set_measurer(Box::new(|_| 1));
    }

    #[test]
    fn long_names_are_shortened_with_ellipsis() {
        let dots = char_width('…');
        let w = 10;
        let s = fit_name("abcdefghijkl.txt", w);
        assert!(s.contains('…') && !s.contains('~') && s.ends_with(".txt"), "{s}");
        assert!(str_width(&s) <= w && str_width(&s) + dots > w, "{s}");
        // ~ を含む名前はそのまま（省略の印と紛れない）
        assert_eq!(fit_name("PROGRA~1", 10), "PROGRA~1");
        let s = fit_name("abcdefghijklmnop", 8);
        assert!(s.ends_with('…') && str_width(&s) <= 8, "{s}");
    }
}
