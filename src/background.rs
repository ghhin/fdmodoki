//! 背景画像（設定 bg_image / bg_brightness）
//!
//! 読み込むときに輝度を下げておき、画面の大きさに合わせた 1 枚（BGRX）を作って覚えておく。
//! 画像が画面を縦横とも覆えないときはタイル状に並べ、縦横とも画面より大きいときは
//! 画面を覆う大きさまで（縦横比を保って）縮小し、中央を使う。

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use crate::picture::Picture;

pub struct Background {
    pic: Picture,
    /// 画面の大きさに合わせた背景（幅, 高さ, BGRX）
    cache: RefCell<Option<(u32, u32, Rc<Vec<u8>>)>>,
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
        let pic = if b == 100 {
            pic
        } else {
            let dim: Vec<u8> = pic.bgrx.iter().map(|&c| ((c as u32 * b + 50) / 100) as u8).collect();
            Picture::from_bgrx(pic.w, pic.h, dim)
        };
        Background { pic, cache: RefCell::new(None) }
    }

    /// `w` × `h` の背景（BGRX、上から下）
    pub fn render(&self, w: u32, h: u32) -> Rc<Vec<u8>> {
        let (w, h) = (w.max(1), h.max(1));
        if let Some((cw, ch, d)) = self.cache.borrow().as_ref() {
            if (*cw, *ch) == (w, h) {
                return d.clone();
            }
        }
        let d = Rc::new(self.compose(w, h));
        *self.cache.borrow_mut() = Some((w, h, d.clone()));
        d
    }

    fn compose(&self, w: u32, h: u32) -> Vec<u8> {
        let (pw, ph) = (self.pic.w, self.pic.h);
        // 縦横とも画面より大きければ、画面を覆う大きさまで縮小（中央を使う）
        let (sw, sh, src) = if pw > w && ph > h {
            let k = (w as f64 / pw as f64).max(h as f64 / ph as f64);
            let dw = ((pw as f64 * k).ceil() as u32).clamp(w, pw);
            let dh = ((ph as f64 * k).ceil() as u32).clamp(h, ph);
            self.pic.scaled(dw, dh)
        } else {
            (pw, ph, self.pic.bgrx.clone())
        };
        // 縮小したときは中央を、そうでなければ左上から並べる
        let (ox, oy) = if sw >= w && sh >= h { ((sw - w) / 2, (sh - h) / 2) } else { (0, 0) };
        let mut out = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h as usize {
            let sy = (y + oy as usize) % sh as usize;
            let srow = &src[sy * sw as usize * 4..(sy + 1) * sw as usize * 4];
            let drow = &mut out[y * w as usize * 4..(y + 1) * w as usize * 4];
            // 横は同じ行を繰り返し写す（タイル）
            let mut x = 0usize;
            let mut sx = ox as usize % sw as usize;
            while x < w as usize {
                let n = (sw as usize - sx).min(w as usize - x);
                drow[x * 4..(x + n) * 4].copy_from_slice(&srow[sx * 4..(sx + n) * 4]);
                x += n;
                sx = 0;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 各画素の B に (x, y) を埋めた画像（G = y、R = x）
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
    fn small_image_is_tiled() {
        let bg = Background::from_picture(pic(3, 2), 100);
        let d = bg.render(8, 5);
        assert_eq!(d.len(), 8 * 5 * 4);
        for y in 0..5 {
            for x in 0..8 {
                assert_eq!(px(&d, 8, x, y), [100, (y % 2) as u8, (x % 3) as u8, 0], "({}, {})", x, y);
            }
        }
        // 片方だけ画面より大きいときもタイル（はみ出した分は切れる）
        let bg = Background::from_picture(pic(10, 2), 100);
        let d = bg.render(6, 5);
        assert_eq!(px(&d, 6, 5, 4), [100, 0, 5, 0]);
    }

    #[test]
    fn large_image_is_shrunk_to_cover() {
        // 40×20 を 10×10 に：縦に合わせて 20×10 に縮小し、横の中央を使う
        let mut d = Vec::new();
        for _y in 0..20 {
            for x in 0..40u32 {
                // 左半分は黒、右半分は白
                let v = if x < 20 { 0 } else { 200 };
                d.extend_from_slice(&[v, v, v, 0]);
            }
        }
        let bg = Background::from_picture(Picture::from_bgrx(40, 20, d), 100);
        let d = bg.render(10, 10);
        // 中央 10 列を切り出す：左 5 列が黒、右 5 列が白
        assert_eq!(px(&d, 10, 0, 0)[0], 0);
        assert_eq!(px(&d, 10, 4, 9)[0], 0);
        assert_eq!(px(&d, 10, 5, 0)[0], 200);
        assert_eq!(px(&d, 10, 9, 9)[0], 200);
    }

    #[test]
    fn brightness_is_applied_and_render_is_cached() {
        let bg = Background::from_picture(Picture::from_bgrx(1, 1, vec![200, 100, 50, 0]), 30);
        let d = bg.render(2, 1);
        assert_eq!(px(&d, 2, 1, 0), [60, 30, 15, 0]);
        // 同じ大きさなら作り直さない
        assert!(Rc::ptr_eq(&d, &bg.render(2, 1)));
        assert!(!Rc::ptr_eq(&d, &bg.render(3, 1)));
        // 0% は真っ黒、100 を超える指定は 100%
        assert_eq!(px(&Background::from_picture(Picture::from_bgrx(1, 1, vec![200, 100, 50, 0]), 0).render(1, 1), 1, 0, 0), [0, 0, 0, 0]);
        assert_eq!(px(&Background::from_picture(Picture::from_bgrx(1, 1, vec![200, 100, 50, 0]), 150).render(1, 1), 1, 0, 0), [200, 100, 50, 0]);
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
