//! 画像の読み込みと縮小（PNG・JPEG・GIF・BMP・WebP・ICO・TIFF と、PC-98 などの MAG 形式）

use std::cell::RefCell;

/// 縮小した画像（幅, 高さ, BGRX）
type Scaled = (u32, u32, std::rc::Rc<Vec<u8>>);

/// 表示用に読み込んだ画像（BGRX の上から下の並び。透明部分は背景色と合成済み）
pub struct Picture {
    pub w: u32,
    pub h: u32,
    pub bgrx: std::rc::Rc<Vec<u8>>,
    /// 1 ドットの縦の比率（MAG の 200 ライン画像は 2）
    pub aspect: u32,
    /// 形式の名前（表示用）
    pub format: String,
    /// 縮小した画像のキャッシュ（幅, 高さ, BGRX）
    cache: RefCell<Option<Scaled>>,
}

/// 透明部分を合成する背景色
const BACK: u32 = 0x30;
/// 読み込む画像の上限（ピクセル数）
const MAX_PIXELS: u64 = 120_000_000;

/// 画像として表示する拡張子か
pub fn is_image(name: &str) -> bool {
    const EXT: &[&str] = &["png", "jpg", "jpeg", "jpe", "jfif", "gif", "bmp", "dib", "webp", "ico", "tif", "tiff", "mag"];
    match name.rsplit_once('.') {
        Some((b, ext)) if !b.is_empty() => EXT.contains(&ext.to_ascii_lowercase().as_str()),
        _ => false,
    }
}

impl Picture {
    fn new(w: u32, h: u32, bgrx: Vec<u8>, aspect: u32, format: &str) -> Picture {
        Picture { w, h, bgrx: std::rc::Rc::new(bgrx), aspect, format: format.to_string(), cache: RefCell::new(None) }
    }

    /// BGRX（上から下）から作る
    pub fn from_bgrx(w: u32, h: u32, bgrx: Vec<u8>) -> Picture {
        Picture::new(w, h, bgrx, 1, "BGRX")
    }

    /// `name` は形式の判定の手がかり（中身からも判定する）
    pub fn decode(name: &str, data: &[u8]) -> Result<Picture, String> {
        if data.starts_with(b"MAKI02  ") {
            return mag::decode(data);
        }
        if name.to_ascii_lowercase().ends_with(".mag") {
            return Err("MAG 形式として読めません（先頭が MAKI02 ではありません）".into());
        }
        decode_common(name, data)
    }

    /// `dw` × `dh` に縮小した画像（面積平均）。元より大きい指定は元の大きさに抑える。
    pub fn scaled(&self, dw: u32, dh: u32) -> (u32, u32, std::rc::Rc<Vec<u8>>) {
        let dw = dw.clamp(1, self.w);
        let dh = dh.clamp(1, self.h);
        if let Some((w, h, d)) = self.cache.borrow().as_ref() {
            if (*w, *h) == (dw, dh) {
                return (dw, dh, d.clone());
            }
        }
        if (dw, dh) == (self.w, self.h) {
            return (dw, dh, self.bgrx.clone());
        }
        let d = std::rc::Rc::new(shrink(&self.bgrx, self.w, self.h, dw, dh));
        *self.cache.borrow_mut() = Some((dw, dh, d.clone()));
        (dw, dh, d)
    }
}

/// 画面に描く大きさ（ピクセル）。`aw` × `ah` は表示領域。
/// 全体表示では領域に収まるよう縮小し、`enlarge` のときだけ小さい画像を拡大する。
/// 等倍・拡大しないときも、ドットの縦横比（MAG の 200 ライン）は反映する。
pub fn fit_size(pic_w: u32, pic_h: u32, aspect: u32, aw: i32, ah: i32, actual: bool, enlarge: bool) -> (i32, i32) {
    let (iw, ih) = (pic_w as f64, pic_h as f64 * aspect as f64);
    let mut scale = if actual { 1.0 } else { (aw.max(1) as f64 / iw).min(ah.max(1) as f64 / ih) };
    if !actual && !enlarge {
        scale = scale.min(1.0);
    }
    (((iw * scale).round() as i32).max(1), ((ih * scale).round() as i32).max(1))
}

fn decode_common(name: &str, data: &[u8]) -> Result<Picture, String> {
    use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
    let mut rd = ImageReader::new(std::io::Cursor::new(data));
    if let Ok(f) = ImageFormat::from_path(name) {
        rd.set_format(f);
    }
    let rd = rd.with_guessed_format().map_err(|e| e.to_string())?;
    let format = rd.format().map(|f| format!("{:?}", f).to_uppercase()).unwrap_or_else(|| "?".into());
    let mut dec = rd.into_decoder().map_err(|e| format!("画像として読めません: {}", e))?;
    let (w, h) = dec.dimensions();
    if w == 0 || h == 0 || w as u64 * h as u64 > MAX_PIXELS {
        return Err(format!("画像が大きすぎます（{} × {}）", w, h));
    }
    // 写真の向き（EXIF）を反映する
    let orient = dec.orientation().unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(dec).map_err(|e| format!("画像として読めません: {}", e))?;
    img.apply_orientation(orient);
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = Vec::with_capacity(w as usize * h as usize * 4);
    for p in rgba.pixels() {
        let [r, g, b, a] = p.0;
        let mix = |c: u8| ((c as u32 * a as u32 + BACK * (255 - a as u32) + 127) / 255) as u8;
        out.extend_from_slice(&[mix(b), mix(g), mix(r), 0]);
    }
    Ok(Picture::new(w, h, out, 1, &format))
}

/// 縮小の重み：縮小後の各位置へ、元のどの画素がどれだけの幅で入るか。
/// 長さを `d` 倍した単位で数える（縮小後の 1 画素 = `s`、元の 1 画素 = `d`）。
/// 境界をまたぐ画素は、またいだ分の幅だけ両方に入る。各位置の重みの合計は `s`。
fn shrink_weights(s: usize, d: usize) -> Vec<Vec<(usize, u64)>> {
    (0..d)
        .map(|x| {
            let (a, b) = (x * s, (x + 1) * s);
            (a / d..b.div_ceil(d))
                .map(|i| (i, (b.min((i + 1) * d) - a.max(i * d)) as u64))
                .filter(|&(_, w)| w > 0)
                .collect()
        })
        .collect()
}

/// 面積平均による縮小（BGRX）。横・縦の順に 1 方向ずつ縮める。
/// 途中の結果は 256 倍の精度で持ち、加算は 64bit で行う（極端に細長い画像でもあふれない）。
fn shrink(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    // 横
    let wx = shrink_weights(sw, dw);
    let mut mid = vec![0u16; dw * sh * 3];
    for y in 0..sh {
        let row = &src[y * sw * 4..(y + 1) * sw * 4];
        for (x, ws) in wx.iter().enumerate() {
            let mut acc = [0u64; 3];
            for &(i, w) in ws {
                for c in 0..3 {
                    acc[c] += row[i * 4 + c] as u64 * w;
                }
            }
            let n = sw as u64;
            for c in 0..3 {
                mid[(y * dw + x) * 3 + c] = ((acc[c] * 256 + n / 2) / n) as u16;
            }
        }
    }
    // 縦
    let wy = shrink_weights(sh, dh);
    let mut out = vec![0u8; dw * dh * 4];
    let mut acc = vec![0u64; dw * 3];
    let n = sh as u64 * 256;
    for (y, ws) in wy.iter().enumerate() {
        acc.iter_mut().for_each(|v| *v = 0);
        for &(sy, w) in ws {
            let row = &mid[sy * dw * 3..(sy + 1) * dw * 3];
            for (a, &v) in acc.iter_mut().zip(row) {
                *a += v as u64 * w;
            }
        }
        for x in 0..dw {
            for c in 0..3 {
                out[(y * dw + x) * 4 + c] = ((acc[x * 3 + c] + n / 2) / n) as u8;
            }
        }
    }
    out
}

/// MAG 形式（MAKI02。まきちゃんネットの仕様書 MAGBIBLE による）
pub mod mag {
    use super::Picture;

    /// フラグの値ごとのコピー元（左へ何ピクセル, 上へ何ライン）。1 ピクセルは 2 バイト
    pub(super) const DX: [usize; 16] = [0, 1, 2, 4, 0, 1, 0, 1, 2, 0, 1, 2, 0, 1, 2, 0];
    pub(super) const DY: [usize; 16] = [0, 0, 0, 0, 1, 1, 2, 2, 2, 4, 4, 4, 8, 8, 8, 16];

    fn u16le(d: &[u8], at: usize) -> Option<usize> {
        d.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize)
    }
    fn u32le(d: &[u8], at: usize) -> Option<usize> {
        d.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize)
    }

    const BROKEN: &str = "MAG のデータが壊れています";

    pub fn decode(d: &[u8]) -> Result<Picture, String> {
        if !d.starts_with(b"MAKI02  ") {
            return Err("MAG 形式ではありません".into());
        }
        // コメントは EOF（0x1A）まで。ヘッダはその次から
        let eof = d[8..].iter().position(|&b| b == 0x1A).ok_or(BROKEN)? + 8;
        let h = eof + 1;
        let hd = d.get(h..h + 32).ok_or(BROKEN)?;
        let mode = hd[3];
        let (sx, sy, ex, ey) = (u16le(hd, 4).unwrap(), u16le(hd, 6).unwrap(), u16le(hd, 8).unwrap(), u16le(hd, 10).unwrap());
        let (fa, fb, fb_size, px, px_size) =
            (u32le(hd, 12).unwrap(), u32le(hd, 16).unwrap(), u32le(hd, 20).unwrap(), u32le(hd, 24).unwrap(), u32le(hd, 28).unwrap());
        let colors = if mode & 0x80 != 0 { 256 } else { 16 };
        // 横は 16 色で 8 ドット、256 色で 4 ドット単位で記録されている
        let unit = if colors == 256 { 4 } else { 8 };
        if ex < sx || ey < sy {
            return Err(BROKEN.into());
        }
        let x0 = sx / unit * unit;
        let x1 = ex / unit * unit + unit - 1;
        let width = x1 - x0 + 1;
        let height = ey - sy + 1;
        let line = if colors == 256 { width } else { width / 2 }; // 1 ラインのバイト数
        let flags = line / 4; // フラグ 1 バイト = 2 ピクセル = 4 バイト
        let pal = d.get(h + 32..h + 32 + colors * 3).ok_or(BROKEN)?;
        let fa_data = d.get(h + fa..).ok_or(BROKEN)?;
        let fb_data = d.get(h + fb..h + fb + fb_size).or_else(|| d.get(h + fb..)).ok_or(BROKEN)?;
        let px_data = d.get(h + px..h + px + px_size).or_else(|| d.get(h + px..)).ok_or(BROKEN)?;

        // 壊れたヘッダーで巨大な領域を確保しないよう、先にフラグ A の量と画素数を確かめる
        if (flags * height).div_ceil(8) > fa_data.len() || (width * height) as u64 > super::MAX_PIXELS {
            return Err(BROKEN.into());
        }
        let mut vram = vec![0u8; line * height];
        let mut flag = vec![0u8; flags];
        let (mut ia, mut ib, mut ip) = (0usize, 0usize, 0usize);
        for y in 0..height {
            // フラグ A の 1 ビットごとに、立っていればフラグ B の 1 バイトを 1 ライン上のフラグと XOR
            for f in flag.iter_mut() {
                let byte = *fa_data.get(ia >> 3).ok_or(BROKEN)?;
                let bit = (byte >> (7 - (ia & 7))) & 1;
                ia += 1;
                if bit != 0 {
                    *f ^= *fb_data.get(ib).ok_or(BROKEN)?;
                    ib += 1;
                }
            }
            for (i, &f) in flag.iter().enumerate() {
                for (k, v) in [f >> 4, f & 15].into_iter().enumerate() {
                    let u = i * 2 + k; // ピクセル（2 バイト）の位置
                    let dst = y * line + u * 2;
                    if v == 0 {
                        let s = px_data.get(ip..ip + 2).ok_or(BROKEN)?;
                        vram[dst..dst + 2].copy_from_slice(s);
                        ip += 2;
                    } else {
                        let (dx, dy) = (DX[v as usize], DY[v as usize]);
                        if u < dx || y < dy {
                            return Err(BROKEN.into());
                        }
                        let src = (y - dy) * line + (u - dx) * 2;
                        vram.copy_within(src..src + 2, dst);
                    }
                }
            }
        }
        // パレットは G R B の順
        let color = |i: usize| [pal[i * 3 + 2], pal[i * 3], pal[i * 3 + 1], 0u8];
        let mut out = Vec::with_capacity(width * height * 4);
        for &b in &vram {
            if colors == 256 {
                out.extend_from_slice(&color(b as usize));
            } else {
                out.extend_from_slice(&color((b >> 4) as usize));
                out.extend_from_slice(&color((b & 15) as usize));
            }
        }
        let aspect = if mode & 1 != 0 { 2 } else { 1 };
        Ok(Picture::new(width as u32, height as u32, out, aspect, if colors == 256 { "MAG 256色" } else { "MAG 16色" }))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// 仕様書どおりの MAG 書き出し（試験用）。`idx` は色番号（幅は 8 / 4 ドットの倍数）
    pub fn encode_mag(w: usize, h: usize, idx: &[u8], pal: &[[u8; 3]], c256: bool, line200: bool) -> Vec<u8> {
        let line = if c256 { w } else { w / 2 };
        let mut vram = vec![0u8; line * h];
        for y in 0..h {
            for x in 0..w {
                let c = idx[y * w + x];
                if c256 {
                    vram[y * line + x] = c;
                } else {
                    vram[y * line + x / 2] |= if x % 2 == 0 { c << 4 } else { c & 15 };
                }
            }
        }
        let units = line / 2;
        let mut flags = vec![vec![0u8; units]; h];
        let mut pixels = Vec::new();
        const ORDER: [usize; 15] = [1, 4, 5, 6, 7, 9, 10, 2, 8, 11, 12, 13, 14, 3, 15];
        for y in 0..h {
            for u in 0..units {
                let cur = &vram[y * line + u * 2..y * line + u * 2 + 2];
                let mut f = 0;
                for &v in ORDER.iter() {
                    let (dx, dy) = (super::mag::DX[v], super::mag::DY[v]);
                    if u >= dx && y >= dy {
                        let s = (y - dy) * line + (u - dx) * 2;
                        if &vram[s..s + 2] == cur {
                            f = v;
                            break;
                        }
                    }
                }
                flags[y][u] = f as u8;
                if f == 0 {
                    pixels.extend_from_slice(cur);
                }
            }
        }
        // 2 ピクセルを 1 バイトに、下から 1 ライン上と XOR
        let mut fb: Vec<Vec<u8>> = flags.iter().map(|r| r.chunks(2).map(|c| (c[0] << 4) | c[1]).collect()).collect();
        for y in (1..h).rev() {
            for i in 0..fb[y].len() {
                fb[y][i] ^= fb[y - 1][i];
            }
        }
        let (mut a, mut b) = (Vec::new(), Vec::new());
        let mut bits = 0usize;
        for row in &fb {
            for &v in row {
                if bits.is_multiple_of(8) {
                    a.push(0u8);
                }
                if v != 0 {
                    *a.last_mut().unwrap() |= 0x80 >> (bits % 8);
                    b.push(v);
                }
                bits += 1;
            }
        }
        for v in [&mut a, &mut b] {
            if v.len() % 2 == 1 {
                v.push(0);
            }
        }
        let mut out = b"MAKI02  TEST>nazo<             comment\x1A".to_vec();
        let hdr_at = out.len();
        let ncol = if c256 { 256 } else { 16 };
        let fa_off = 32 + ncol * 3;
        let fb_off = fa_off + a.len();
        let px_off = fb_off + b.len();
        let mut hd = vec![0u8; 32];
        hd[3] = (if c256 { 0x80 } else { 0 }) | (if line200 { 1 } else { 0 });
        hd[8..10].copy_from_slice(&((w - 1) as u16).to_le_bytes());
        hd[10..12].copy_from_slice(&((h - 1) as u16).to_le_bytes());
        for (at, v) in [(12, fa_off), (16, fb_off), (20, b.len()), (24, px_off), (28, pixels.len())] {
            hd[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
        }
        out.extend_from_slice(&hd);
        for i in 0..ncol {
            let [r, g, bb] = pal.get(i).copied().unwrap_or([0, 0, 0]);
            out.extend_from_slice(&[g, r, bb]);
        }
        out.extend_from_slice(&a);
        out.extend_from_slice(&b);
        out.extend_from_slice(&pixels);
        assert_eq!(out.len() - hdr_at, px_off + pixels.len());
        out
    }

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed | 1;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    /// タイル・縦じま・横じま・乱数を混ぜた絵（コピーの全種類が出るように）
    fn pattern(w: usize, h: usize, colors: u8, seed: u32) -> Vec<u8> {
        let r = noise(w * h, seed);
        (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let v = match (y / 5) % 4 {
                    0 => (x / 4 + y / 8) as u8,
                    1 => ((x / 8) % 3) as u8 * 5,
                    2 => (y % 3) as u8,
                    _ => r[i],
                };
                v % colors
            })
            .collect()
    }

    fn pal(n: usize) -> Vec<[u8; 3]> {
        (0..n).map(|i| [(i * 17) as u8, (i * 5 + 3) as u8, 255 - i as u8]).collect()
    }

    fn check(pic: &Picture, idx: &[u8], pal: &[[u8; 3]]) {
        for (i, &c) in idx.iter().enumerate() {
            let [r, g, b] = pal[c as usize];
            assert_eq!(&pic.bgrx[i * 4..i * 4 + 3], &[b, g, r], "pixel {}", i);
        }
    }

    #[test]
    fn mag_roundtrip_16_and_256_colors() {
        for (w, h, seed) in [(64, 40, 1), (8, 1, 2), (640, 100, 3), (24, 70, 4)] {
            let idx = pattern(w, h, 16, seed);
            let data = encode_mag(w, h, &idx, &pal(16), false, false);
            let pic = Picture::decode("x.mag", &data).unwrap();
            assert_eq!((pic.w, pic.h, pic.aspect), (w as u32, h as u32, 1));
            assert_eq!(pic.format, "MAG 16色");
            check(&pic, &idx, &pal(16));
        }
        for (w, h, seed) in [(36, 20, 5), (4, 3, 6), (320, 64, 7)] {
            let idx = pattern(w, h, 255, seed);
            let data = encode_mag(w, h, &idx, &pal(256), true, false);
            let pic = Picture::decode("y.MAG", &data).unwrap();
            assert_eq!((pic.w, pic.h), (w as u32, h as u32));
            check(&pic, &idx, &pal(256));
        }
        // 200 ライン（縦長のドット）
        let idx = pattern(16, 8, 16, 9);
        let pic = Picture::decode("z.mag", &encode_mag(16, 8, &idx, &pal(16), false, true)).unwrap();
        assert_eq!(pic.aspect, 2);
        // 拡張子が違っても中身で判定する
        assert!(Picture::decode("z.bin", &encode_mag(16, 8, &idx, &pal(16), false, false)).is_ok());
    }

    #[test]
    fn mag_broken_data_is_an_error_not_a_panic() {
        let idx = pattern(64, 40, 16, 11);
        let data = encode_mag(64, 40, &idx, &pal(16), false, false);
        for n in 0..data.len() {
            let _ = Picture::decode("x.mag", &data[..n]);
        }
        assert!(Picture::decode("x.mag", &data[..data.len() - 10]).is_err());
        for (i, b) in noise(3000, 13).chunks(3).enumerate() {
            let mut d = data.clone();
            let at = (b[0] as usize * 256 + b[1] as usize + i) % d.len();
            d[at] = b[2];
            let _ = Picture::decode("x.mag", &d);
        }
        assert!(Picture::decode("x.mag", b"not a mag file").is_err());
        // 寸法だけ巨大なヘッダー
        let mut d = data.clone();
        let h = d.iter().position(|&b| b == 0x1A).unwrap() + 1;
        d[h + 8..h + 12].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
        assert!(Picture::decode("x.mag", &d).is_err());
    }

    #[test]
    fn common_formats_and_alpha() {
        use image::{ImageFormat, Rgba, RgbaImage};
        let mut img = RgbaImage::new(5, 3);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([x as u8 * 50, y as u8 * 100, 7, if x == 4 { 0 } else { 255 }]);
        }
        for (ext, fmt) in [("png", ImageFormat::Png), ("bmp", ImageFormat::Bmp), ("gif", ImageFormat::Gif), ("tif", ImageFormat::Tiff), ("webp", ImageFormat::WebP)] {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::ImageRgba8(img.clone()).write_to(&mut buf, fmt).unwrap();
            let pic = Picture::decode(&format!("a.{}", ext), buf.get_ref()).unwrap_or_else(|e| panic!("{}: {}", ext, e));
            assert_eq!((pic.w, pic.h), (5, 3), "{}", ext);
            if ext != "gif" {
                // 不透明な点はそのまま（B G R）
                assert_eq!(&pic.bgrx[(5 + 2) * 4..(5 + 2) * 4 + 3], &[7, 100, 100], "{}", ext);
            }
            if ext == "png" {
                // 透明な点は背景色
                assert_eq!(&pic.bgrx[4 * 4..4 * 4 + 3], &[BACK as u8; 3]);
            }
        }
        // JPEG（非可逆なので大きさだけ）。拡張子と中身が違っても中身で読む
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(img.clone()).to_rgb8()).write_to(&mut buf, ImageFormat::Jpeg).unwrap();
        let pic = Picture::decode("photo.png", buf.get_ref()).unwrap();
        assert_eq!((pic.w, pic.h, pic.format.as_str()), (5, 3, "JPEG"));
        assert!(Picture::decode("a.png", b"PNG").is_err());
        assert!(Picture::decode("a.png", &buf.get_ref()[..40]).is_err());
    }

    /// 実物の画像：$env:FDMODOKI_SAMPLE_IMAGES のフォルダ（下の階層も）の画像をすべて読み込めるか
    #[test]
    fn sample_images_decode() {
        let Some(dir) = std::env::var_os("FDMODOKI_SAMPLE_IMAGES") else { return };
        fn walk(p: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(p).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if is_image(&p.to_string_lossy()) {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        walk(std::path::Path::new(&dir), &mut files);
        assert!(!files.is_empty(), "画像がありません");
        let mut bad = Vec::new();
        for f in &files {
            let data = std::fs::read(f).unwrap();
            match Picture::decode(&f.to_string_lossy(), &data) {
                Ok(p) => test_note!("{}: {} x {} {}", f.display(), p.w, p.h, p.format),
                Err(e) => bad.push(format!("{}: {}", f.display(), e)),
            }
        }
        assert!(bad.is_empty(), "{:#?}", bad);
    }

    #[test]
    fn shrink_weights_partial_pixels() {
        let px = |v: u8| [v, v, v, 0];
        // 黒・白・黒 → 2 画素：どちらも黒 1 画素分と白 0.5 画素分の平均（255 × 0.5 / 1.5 = 85）
        let src: Vec<u8> = [0u8, 255, 0].iter().flat_map(|&v| px(v)).collect();
        let (_, _, d) = Picture::new(3, 1, src.clone(), 1, "t").scaled(2, 1);
        assert_eq!(&d[..], &[85, 85, 85, 0, 85, 85, 85, 0]);
        // 縦も同じ
        let (_, _, d) = Picture::new(1, 3, src, 1, "t").scaled(1, 2);
        assert_eq!(&d[..], &[85, 85, 85, 0, 85, 85, 85, 0]);
        // 5 → 3 などでも、一様な画像は一様なまま
        let src: Vec<u8> = (0..5 * 7).flat_map(|_| px(200)).collect();
        let (_, _, d) = Picture::new(5, 7, src, 1, "t").scaled(3, 4);
        assert!(d.chunks(4).all(|p| p == [200, 200, 200, 0]));
    }

    #[test]
    fn shrink_extreme_aspect_does_not_overflow() {
        // 許容画素数以内の、極端に横長・縦長の白い画像を 1 画素へ
        let n = 17_000_000usize;
        let white = vec![255u8; n * 4];
        let (_, _, d) = Picture::new(n as u32, 1, white.clone(), 1, "t").scaled(1, 1);
        assert_eq!(&d[..3], &[255, 255, 255]);
        let (_, _, d) = Picture::new(1, n as u32, white, 1, "t").scaled(1, 1);
        assert_eq!(&d[..3], &[255, 255, 255]);
    }

    #[test]
    fn fit_size_enlarges_only_when_asked() {
        // 小さい画像：既定は元の大きさ、拡大の設定なら領域いっぱい
        assert_eq!(fit_size(224, 144, 1, 1000, 600, false, false), (224, 144));
        assert_eq!(fit_size(224, 144, 1, 1000, 600, false, true), (933, 600));
        // 大きい画像はどちらでも縮小
        assert_eq!(fit_size(1920, 1200, 1, 960, 900, false, false), (960, 600));
        assert_eq!(fit_size(1920, 1200, 1, 960, 900, false, true), (960, 600));
        // 200 ラインの MAG は拡大しなくても縦 2 倍（縦横比は保つ）
        assert_eq!(fit_size(640, 200, 2, 1000, 900, false, false), (640, 400));
        assert_eq!(fit_size(640, 200, 2, 1000, 200, false, false), (320, 200));
        // 等倍は設定に関係なく元の大きさ
        assert_eq!(fit_size(224, 144, 1, 100, 100, true, true), (224, 144));
    }

    #[test]
    fn shrink_averages_areas() {
        // 4×2 → 2×1：左右それぞれ 2×2 の平均
        let px = |v: u8| [v, v, v, 0];
        let src: Vec<u8> = [0u8, 100, 10, 30, 200, 100, 50, 70].iter().flat_map(|&v| px(v)).collect();
        let pic = Picture::new(4, 2, src, 1, "test");
        let (w, h, d) = pic.scaled(2, 1);
        assert_eq!((w, h), (2, 1));
        assert_eq!(&d[..], &[100, 100, 100, 0, 40, 40, 40, 0]);
        // 元より大きい指定は元のまま（同じ中身を共有）
        let (w, h, d) = pic.scaled(10, 10);
        assert_eq!((w, h), (4, 2));
        assert!(std::rc::Rc::ptr_eq(&d, &pic.bgrx));
        assert!(is_image("a.MAG") && is_image("b.jpeg") && !is_image("c.txt") && !is_image(".png"));
    }
}
