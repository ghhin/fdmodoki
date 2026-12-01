//! 背景画像（設定 bg_image / bg_brightness / bg_mode）
//!
//! 読み込むときに輝度を下げておき、画面の大きさと表示方法に合わせた 1 枚（BGRX）を作って覚えておく。
//! 表示方法（WinFD と同じ 3 通り）：
//! - 中央：元の大きさで中央に置く（はみ出す分は切れる）
//! - いっぱい：縦横比を保って、画像全体がウィンドウに収まる最大の大きさにする（余白は黒）
//! - タイル：元の大きさで左上から敷き詰める

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use crate::picture::Picture;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Center,
    Fit,
    Tile,
}

impl Mode {
    pub fn from_str(s: &str) -> Mode {
        match s {
            "center" => Mode::Center,
            "fit" => Mode::Fit,
            _ => Mode::Tile,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Center => "center",
            Mode::Fit => "fit",
            Mode::Tile => "tile",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Center => "中央に表示",
            Mode::Fit => "ウィンドウいっぱいに表示",
            Mode::Tile => "タイル状に表示",
        }
    }

    /// Shift+B で切り替える順（タイル → 中央 → いっぱい → タイル）
    pub fn next(self) -> Mode {
        match self {
            Mode::Tile => Mode::Center,
            Mode::Center => Mode::Fit,
            Mode::Fit => Mode::Tile,
        }
    }
}

/// 画面に合わせた背景（幅, 高さ, 表示方法, BGRX）
type Scaled = (u32, u32, Mode, Rc<Vec<u8>>);

pub struct Background {
    pic: Picture,
    /// 画面に合わせた背景（幅, 高さ, 表示方法, BGRX）
    cache: RefCell<Option<Scaled>>,
}

impl Background {
    /// 画像を読み、輝度（0〜100%）を反映する
    pub fn load(path: &Path, brightness: u32) -> Result<Background, String> {
        let data = std::fs::read(path).map_err(|e| e.to_string())?;
        let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        let pic = Picture::decode(&name, &data)?;
        Ok(Background::from_picture(pic, brightness))
    }

    pub fn from_picture(pic: Picture, brightness: u32) -> Background {
        let b = brightness.min(100);
        // ドットの縦の比率（MAG の 200 ライン画像は 2）は、各行を繰り返して普通の比率の画像にしておく
        // （どの表示方法でも、明るさを変えて作り直しても、縦につぶれない）
        let rep = pic.aspect.max(1) as usize;
        if b == 100 && rep == 1 {
            return Background { pic, cache: RefCell::new(None) };
        }
        let row = pic.w as usize * 4;
        let mut out = Vec::with_capacity(pic.bgrx.len() * rep);
        for line in pic.bgrx.chunks_exact(row) {
            let line: Vec<u8> = if b == 100 { line.to_vec() } else { line.iter().map(|&c| ((c as u32 * b + 50) / 100) as u8).collect() };
            for _ in 0..rep {
                out.extend_from_slice(&line);
            }
        }
        let pic = Picture::from_bgrx(pic.w, pic.h * rep as u32, out);
        Background { pic, cache: RefCell::new(None) }
    }

    /// `w` × `h` の背景（BGRX、上から下）
    pub fn render(&self, w: u32, h: u32, mode: Mode) -> Rc<Vec<u8>> {
        let (w, h) = (w.max(1), h.max(1));
        if let Some((cw, ch, cm, d)) = self.cache.borrow().as_ref() {
            if (*cw, *ch, *cm) == (w, h, mode) {
                return d.clone();
            }
        }
        let d = Rc::new(self.compose(w, h, mode));
        *self.cache.borrow_mut() = Some((w, h, mode, d.clone()));
        d
    }

    fn compose(&self, w: u32, h: u32, mode: Mode) -> Vec<u8> {
        let (pw, ph) = (self.pic.w, self.pic.h);
        let mut out = vec![0u8; w as usize * h as usize * 4];
        match mode {
            Mode::Tile => tile(&mut out, w, h, &self.pic.bgrx, pw, ph),
            Mode::Center => {
                let (x, y) = ((w as i64 - pw as i64) / 2, (h as i64 - ph as i64) / 2);
                blit(&mut out, w, h, &self.pic.bgrx, pw, ph, x, y);
            }
            Mode::Fit => {
                let k = (w as f64 / pw as f64).min(h as f64 / ph as f64);
                let dw = ((pw as f64 * k).round() as u32).clamp(1, w);
                let dh = ((ph as f64 * k).round() as u32).clamp(1, h);
                let src: Rc<Vec<u8>> = if dw <= pw && dh <= ph {
                    // 縮小は面積平均（同じ大きさならそのまま）
                    self.pic.scaled(dw, dh).2
                } else {
                    Rc::new(enlarge(&self.pic.bgrx, pw, ph, dw, dh))
                };
                blit(&mut out, w, h, &src, dw, dh, ((w - dw) / 2) as i64, ((h - dh) / 2) as i64);
            }
        }
        out
    }
}

/// 元の大きさで左上から敷き詰める
fn tile(out: &mut [u8], w: u32, h: u32, src: &[u8], sw: u32, sh: u32) {
    let (w, sw) = (w as usize, sw as usize);
    for y in 0..h as usize {
        let sy = y % sh as usize;
        let srow = &src[sy * sw * 4..(sy + 1) * sw * 4];
        let drow = &mut out[y * w * 4..(y + 1) * w * 4];
        let mut x = 0;
        while x < w {
            let n = sw.min(w - x);
            drow[x * 4..(x + n) * 4].copy_from_slice(&srow[..n * 4]);
            x += n;
        }
    }
}

/// `src` を (x, y) に置く（はみ出す分は切る）
#[allow(clippy::too_many_arguments)]
fn blit(out: &mut [u8], w: u32, h: u32, src: &[u8], sw: u32, sh: u32, x: i64, y: i64) {
    let x0 = x.max(0);
    let x1 = (x + sw as i64).min(w as i64);
    if x0 >= x1 {
        return;
    }
    for dy in y.max(0)..(y + sh as i64).min(h as i64) {
        let sy = (dy - y) as usize;
        let s = (sy * sw as usize + (x0 - x) as usize) * 4;
        let d = (dy as usize * w as usize + x0 as usize) * 4;
        let n = (x1 - x0) as usize * 4;
        out[d..d + n].copy_from_slice(&src[s..s + n]);
    }
}

/// 拡大（双線形補間）。画素の中心どうしを合わせる
fn enlarge(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh) = (sw as usize, sh as usize);
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    let map = |d: usize, dn: u32, sn: usize| -> (usize, usize, u32) {
        // 元の座標（固定小数点 8 ビット）
        let f = (((d as f64 + 0.5) * sn as f64 / dn as f64 - 0.5).max(0.0) * 256.0) as usize;
        let i = (f >> 8).min(sn - 1);
        (i, (i + 1).min(sn - 1), (f & 255) as u32)
    };
    let xs: Vec<_> = (0..dw as usize).map(|x| map(x, dw, sw)).collect();
    for y in 0..dh as usize {
        let (y0, y1, fy) = map(y, dh, sh);
        for (x, &(x0, x1, fx)) in xs.iter().enumerate() {
            for c in 0..3 {
                let p = |xx: usize, yy: usize| src[(yy * sw + xx) * 4 + c] as u32;
                let top = p(x0, y0) * (256 - fx) + p(x1, y0) * fx;
                let bot = p(x0, y1) * (256 - fx) + p(x1, y1) * fx;
                out[(y * dw as usize + x) * 4 + c] = ((top * (256 - fy) + bot * fy + 32768) >> 16) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 各画素に (x, y) を埋めた画像（B = 100、G = y、R = x）
    fn pic(w: u32, h: u32) -> Picture {
        let mut d = Vec::new();
        for y in 0..h {
            for x in 0..w {
                d.extend_from_slice(&[100, y as u8, x as u8, 0]);
            }
        }
        Picture::from_bgrx(w, h, d)
    }

    fn px(d: &[u8], w: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [d[i], d[i + 1], d[i + 2], d[i + 3]]
    }

    #[test]
    fn tile_repeats_from_top_left() {
        let bg = Background::from_picture(pic(3, 2), 100);
        let d = bg.render(8, 5, Mode::Tile);
        assert_eq!(d.len(), 8 * 5 * 4);
        for y in 0..5 {
            for x in 0..8 {
                assert_eq!(px(&d, 8, x, y), [100, (y % 2) as u8, (x % 3) as u8, 0], "({}, {})", x, y);
            }
        }
        // 画面より大きい画像は左上の部分
        let d = Background::from_picture(pic(10, 10), 100).render(4, 3, Mode::Tile);
        assert_eq!(px(&d, 4, 3, 2), [100, 2, 3, 0]);
    }

    #[test]
    fn center_places_at_original_size() {
        // 小さい画像：真ん中に元の大きさ、周りは黒
        let d = Background::from_picture(pic(2, 2), 100).render(6, 4, Mode::Center);
        assert_eq!(px(&d, 6, 0, 0), [0, 0, 0, 0]);
        assert_eq!(px(&d, 6, 2, 1), [100, 0, 0, 0]);
        assert_eq!(px(&d, 6, 3, 2), [100, 1, 1, 0]);
        assert_eq!(px(&d, 6, 4, 1), [0, 0, 0, 0]);
        // 大きい画像：中央の部分（はみ出す分は切れる）
        let d = Background::from_picture(pic(10, 10), 100).render(4, 2, Mode::Center);
        assert_eq!(px(&d, 4, 0, 0), [100, 4, 3, 0]);
        assert_eq!(px(&d, 4, 3, 1), [100, 5, 6, 0]);
    }

    #[test]
    fn fit_keeps_aspect_and_whole_image() {
        // 横長 40×20 を 10×10 に：10×5 に縮小して上下に黒の余白
        let mut d = Vec::new();
        for _ in 0..20 {
            d.extend(std::iter::repeat_n([200u8, 200, 200, 0], 40).flatten());
        }
        let bg = Background::from_picture(Picture::from_bgrx(40, 20, d), 100);
        let d = bg.render(10, 10, Mode::Fit);
        assert_eq!(px(&d, 10, 5, 1)[0], 0, "上の余白");
        assert_eq!(px(&d, 10, 0, 3)[0], 200);
        assert_eq!(px(&d, 10, 9, 6)[0], 200);
        assert_eq!(px(&d, 10, 5, 8)[0], 0, "下の余白");
        // 小さい画像は拡大する：2×1 を 8×8 に → 8×4（上下に 2 行ずつ余白）。左は黒、右は白へなめらかに
        let bg = Background::from_picture(Picture::from_bgrx(2, 1, vec![0, 0, 0, 0, 240, 240, 240, 0]), 100);
        let d = bg.render(8, 8, Mode::Fit);
        assert_eq!(px(&d, 8, 0, 1)[0], 0);
        assert_eq!(px(&d, 8, 0, 2)[0], 0, "左端は元の左の画素");
        assert_eq!(px(&d, 8, 7, 2)[0], 240, "右端は元の右の画素");
        let row: Vec<u8> = (0..8).map(|x| px(&d, 8, x, 3)[0]).collect();
        assert!(row.windows(2).all(|p| p[0] <= p[1]), "左から右へ明るくなる: {:?}", row);
        assert!(row[3] > 0 && row[4] < 240, "中ほどは中間の色: {:?}", row);
    }

    #[test]
    fn brightness_is_applied_and_render_is_cached() {
        let bg = Background::from_picture(Picture::from_bgrx(1, 1, vec![200, 100, 50, 0]), 30);
        let d = bg.render(2, 1, Mode::Tile);
        assert_eq!(px(&d, 2, 1, 0), [60, 30, 15, 0]);
        // 同じ大きさ・同じ表示方法なら作り直さない
        assert!(Rc::ptr_eq(&d, &bg.render(2, 1, Mode::Tile)));
        assert!(!Rc::ptr_eq(&d, &bg.render(3, 1, Mode::Tile)));
        assert!(!Rc::ptr_eq(&bg.render(3, 1, Mode::Tile), &bg.render(3, 1, Mode::Center)));
        // 0% は真っ黒、100 を超える指定は 100%
        let one = || Picture::from_bgrx(1, 1, vec![200, 100, 50, 0]);
        assert_eq!(px(&Background::from_picture(one(), 0).render(1, 1, Mode::Tile), 1, 0, 0), [0, 0, 0, 0]);
        assert_eq!(px(&Background::from_picture(one(), 150).render(1, 1, Mode::Tile), 1, 0, 0), [200, 100, 50, 0]);
    }

    #[test]
    fn line200_mag_is_stretched_vertically() {
        // 縦 2 倍指定の 8×2 は 8×4 として扱う（どの表示方法でも、明るさを変えても）
        let tall = |b| {
            let mut p = pic(8, 2);
            p.aspect = 2;
            Background::from_picture(p, b)
        };
        for mode in [Mode::Fit, Mode::Tile, Mode::Center] {
            let d = tall(100).render(8, 4, mode);
            for y in 0..4 {
                assert_eq!(px(&d, 8, 5, y), [100, (y / 2) as u8, 5, 0], "{mode:?} y={y}");
            }
        }
        let d = tall(50).render(8, 4, Mode::Fit);
        assert_eq!(px(&d, 8, 4, 3), [50, 1, 2, 0]);
        assert_eq!(px(&d, 8, 4, 1), [50, 0, 2, 0]);
        // タイルは 4 行ごとに繰り返す
        let d = tall(100).render(8, 8, Mode::Tile);
        assert_eq!(px(&d, 8, 0, 4), [100, 0, 0, 0]);
        assert_eq!(px(&d, 8, 0, 7), [100, 1, 0, 0]);
    }

    #[test]
    fn modes_cycle_and_parse() {
        assert_eq!(Mode::Tile.next(), Mode::Center);
        assert_eq!(Mode::Center.next(), Mode::Fit);
        assert_eq!(Mode::Fit.next(), Mode::Tile);
        for m in [Mode::Center, Mode::Fit, Mode::Tile] {
            assert_eq!(Mode::from_str(m.as_str()), m);
        }
    }

    #[test]
    fn load_reports_errors() {
        assert!(Background::load(Path::new(r"C:\どこにもない\bg.png"), 30).is_err());
        let p = std::env::temp_dir().join(format!("fdmodoki_bg_{}.png", std::process::id()));
        std::fs::write(&p, b"not an image").unwrap();
        assert!(Background::load(&p, 30).is_err());
        let _ = std::fs::remove_file(&p);
    }
}
