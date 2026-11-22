//! LHA（.lzh）書庫の作成
//!
//! MS-DOS の LHA でも読めるよう、次の形式で書く。
//! - 圧縮方式 lh5（8KB 窓の LZSS + ブロックごとの静的ハフマン符号）。小さくならないファイルは lh0（無圧縮）
//! - ヘッダーレベル 1、OS ID は 'M'（MS-DOS）、日時は MS-DOS 形式（現地時刻、2 秒単位）
//! - ファイル名は Shift_JIS、区切りは「\」。230 バイトを超えるパスだけ拡張ヘッダー（0x01 / 0x02）に入れる
//! - 空のディレクトリだけ -lhd- の項目にする（中身のあるディレクトリはパスで表す）
//!
//! 展開は delharc で行う（archive.rs）。

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::time::SystemTime;

use crate::fsutil::local_time;

const DICBIT: usize = 13;
const WSIZE: usize = 1 << DICBIT; // 8192
const MAXMATCH: usize = 256;
const THRESHOLD: usize = 3;
const NC: usize = 255 + MAXMATCH + 2 - THRESHOLD; // 510
const CBIT: u32 = 9;
const NT: usize = 16 + 3; // 19
const TBIT: u32 = 5;
const NP: usize = DICBIT + 1; // 14
const PBIT: u32 = 4;
/// 1 ブロックの符号数（ヘッダーの 16 ビットに収める）
const BLOCK_CODES: usize = 0x4000;
const HASH_BITS: u32 = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MAX_CHAIN: usize = 256;
const BUF: usize = 2 * WSIZE;
/// レベル 1 ヘッダーのファイル名欄に入る最大長（ヘッダー長は 1 バイト）
const MAX_NAME_FIELD: usize = 230;

pub enum LhaErr {
    /// 元ファイルを読めない（そのファイルだけ失敗）
    Read(io::Error),
    /// 書庫へ書けない（書庫全体が失敗）
    Write(io::Error),
    Cancelled,
}

// ---------------------------------------------------------------------------
// CRC-16（LHA で使う ARC 方式：多項式 0xA001、初期値 0）

const fn crc_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u16;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xA001 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC_TABLE: [u16; 256] = crc_table();

pub fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc = CRC_TABLE[((crc ^ b as u16) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc
}

// ---------------------------------------------------------------------------
// ビット出力（上位ビットから）

struct Bits<W: Write> {
    w: W,
    acc: u64,
    n: u32,
    out: Vec<u8>,
    written: u64,
}

impl<W: Write> Bits<W> {
    fn new(w: W) -> Self {
        Bits { w, acc: 0, n: 0, out: Vec::with_capacity(1 << 16), written: 0 }
    }

    fn put(&mut self, n: u32, v: u32) {
        if n == 0 {
            return;
        }
        self.acc = (self.acc << n) | (v as u64 & ((1u64 << n) - 1));
        self.n += n;
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
        self.acc &= (1u64 << self.n) - 1;
    }

    fn flush_out(&mut self) -> io::Result<()> {
        self.w.write_all(&self.out)?;
        self.written += self.out.len() as u64;
        self.out.clear();
        Ok(())
    }

    fn finish(mut self) -> io::Result<(W, u64)> {
        if self.n > 0 {
            self.out.push((self.acc << (8 - self.n)) as u8);
            self.n = 0;
        }
        self.flush_out()?;
        Ok((self.w, self.written))
    }
}

// ---------------------------------------------------------------------------
// ハフマン符号（最大 16 ビット、正準符号）

/// 出現頻度から符号長を求める。使う記号が 2 つ未満なら全て 0（呼び出し側で特別扱い）。
fn make_lengths(freq: &[u32]) -> Vec<u8> {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    let n = freq.len();
    let mut len = vec![0u8; n];
    let syms: Vec<usize> = (0..n).filter(|&i| freq[i] > 0).collect();
    if syms.len() < 2 {
        return len;
    }
    // ハフマン木を作り、各葉の深さを求める
    let k = syms.len();
    let mut parent = vec![usize::MAX; 2 * k];
    let mut heap = BinaryHeap::new();
    for (i, &s) in syms.iter().enumerate() {
        heap.push(Reverse((freq[s] as u64, i)));
    }
    let mut next = k;
    while heap.len() > 1 {
        let Reverse((fa, a)) = heap.pop().unwrap();
        let Reverse((fb, b)) = heap.pop().unwrap();
        parent[a] = next;
        parent[b] = next;
        heap.push(Reverse((fa + fb, next)));
        next += 1;
    }
    let mut count = [0u32; 18];
    for i in 0..k {
        let mut d = 0;
        let mut x = i;
        while parent[x] != usize::MAX {
            x = parent[x];
            d += 1;
        }
        count[d.min(16)] += 1;
    }
    // 16 ビットを超えた分を調整（Kraft の和をちょうど 1 にする）
    let mut cum: u64 = (1..=16).map(|i| (count[i] as u64) << (16 - i)).sum();
    while cum > 1 << 16 {
        count[16] -= 1;
        for i in (1..16).rev() {
            if count[i] > 0 {
                count[i] -= 1;
                count[i + 1] += 2;
                break;
            }
        }
        cum -= 1;
    }
    // 頻度の高い記号から短い符号を割り当てる
    let mut order = syms;
    order.sort_by(|&a, &b| freq[b].cmp(&freq[a]).then(a.cmp(&b)));
    let mut it = order.into_iter();
    for (l, &c) in count.iter().enumerate().take(17).skip(1) {
        for _ in 0..c {
            len[it.next().unwrap()] = l as u8;
        }
    }
    len
}

/// 符号長から正準ハフマン符号を作る（短い符号ほど小さい値、同じ長さは記号順）
fn make_codes(len: &[u8]) -> Vec<u16> {
    let mut count = [0u32; 18];
    for &l in len {
        if l > 0 {
            count[l as usize] += 1;
        }
    }
    let mut start = [0u32; 18];
    for i in 1..=16 {
        start[i + 1] = (start[i] + count[i]) << 1;
    }
    len.iter()
        .map(|&l| {
            if l == 0 {
                0
            } else {
                let c = start[l as usize];
                start[l as usize] += 1;
                c as u16
            }
        })
        .collect()
}

fn single_root(freq: &[u32]) -> usize {
    freq.iter().position(|&f| f > 0).unwrap_or(0)
}

fn used(freq: &[u32]) -> usize {
    freq.iter().filter(|&&f| f > 0).count()
}

fn bit_len(mut p: u32) -> usize {
    let mut c = 0;
    while p != 0 {
        p >>= 1;
        c += 1;
    }
    c
}

// ---------------------------------------------------------------------------
// lh5 の符号化（ブロック単位）

struct Encoder<W: Write> {
    bits: Bits<W>,
    codes: Vec<(u16, u16)>,
    c_freq: Vec<u32>,
    p_freq: Vec<u32>,
}

impl<W: Write> Encoder<W> {
    fn new(w: W) -> Self {
        Encoder { bits: Bits::new(w), codes: Vec::with_capacity(BLOCK_CODES), c_freq: vec![0; NC], p_freq: vec![0; NP] }
    }

    fn literal(&mut self, b: u8) -> io::Result<()> {
        self.push(b as u16, 0)
    }

    /// 長さ len（3〜256）、距離 dist（1〜）の一致
    fn copy(&mut self, len: usize, dist: usize) -> io::Result<()> {
        let p = (dist - 1) as u16;
        self.p_freq[bit_len(p as u32)] += 1;
        self.push((len + 256 - THRESHOLD) as u16, p)
    }

    fn push(&mut self, c: u16, p: u16) -> io::Result<()> {
        self.c_freq[c as usize] += 1;
        self.codes.push((c, p));
        if self.codes.len() >= BLOCK_CODES {
            self.send_block()?;
        }
        Ok(())
    }

    /// 符号長の表（T 木・P 木用）を書く
    fn write_pt_len(&mut self, len: &[u8], nbit: u32, special: Option<usize>) {
        let mut n = len.len();
        while n > 0 && len[n - 1] == 0 {
            n -= 1;
        }
        self.bits.put(nbit, n as u32);
        let mut i = 0;
        while i < n {
            let k = len[i] as u32;
            i += 1;
            if k <= 6 {
                self.bits.put(3, k);
            } else {
                self.bits.put(k - 3, (1 << (k - 3)) - 2);
            }
            if Some(i) == special {
                while i < 6 && len[i] == 0 {
                    i += 1;
                }
                self.bits.put(2, ((i - 3) & 3) as u32);
            }
        }
    }

    fn count_t_freq(c_len: &[u8]) -> Vec<u32> {
        let mut t = vec![0u32; NT];
        let mut n = NC;
        while n > 0 && c_len[n - 1] == 0 {
            n -= 1;
        }
        let mut i = 0;
        while i < n {
            let k = c_len[i] as usize;
            i += 1;
            if k == 0 {
                let mut count = 1;
                while i < n && c_len[i] == 0 {
                    i += 1;
                    count += 1;
                }
                if count <= 2 {
                    t[0] += count;
                } else if count <= 18 {
                    t[1] += 1;
                } else if count == 19 {
                    t[0] += 1;
                    t[1] += 1;
                } else {
                    t[2] += 1;
                }
            } else {
                t[k + 2] += 1;
            }
        }
        t
    }

    fn write_c_len(&mut self, c_len: &[u8], t_len: &[u8], t_code: &[u16]) {
        let mut n = NC;
        while n > 0 && c_len[n - 1] == 0 {
            n -= 1;
        }
        self.bits.put(CBIT, n as u32);
        let mut i = 0;
        while i < n {
            let k = c_len[i] as usize;
            i += 1;
            if k == 0 {
                let mut count = 1;
                while i < n && c_len[i] == 0 {
                    i += 1;
                    count += 1;
                }
                if count <= 2 {
                    for _ in 0..count {
                        self.bits.put(t_len[0] as u32, t_code[0] as u32);
                    }
                } else if count <= 18 {
                    self.bits.put(t_len[1] as u32, t_code[1] as u32);
                    self.bits.put(4, (count - 3) as u32);
                } else if count == 19 {
                    self.bits.put(t_len[0] as u32, t_code[0] as u32);
                    self.bits.put(t_len[1] as u32, t_code[1] as u32);
                    self.bits.put(4, 15);
                } else {
                    self.bits.put(t_len[2] as u32, t_code[2] as u32);
                    self.bits.put(CBIT, (count - 20) as u32);
                }
            } else {
                self.bits.put(t_len[k + 2] as u32, t_code[k + 2] as u32);
            }
        }
    }

    fn send_block(&mut self) -> io::Result<()> {
        if self.codes.is_empty() {
            return Ok(());
        }
        self.bits.put(16, self.codes.len() as u32);
        // 文字・長さの木（C 木）。その符号長は T 木で符号化する
        let c_len = make_lengths(&self.c_freq);
        if used(&self.c_freq) >= 2 {
            let t_freq = Self::count_t_freq(&c_len);
            let t_len = make_lengths(&t_freq);
            let t_code = make_codes(&t_len);
            if used(&t_freq) >= 2 {
                self.write_pt_len(&t_len, TBIT, Some(3));
            } else {
                self.bits.put(TBIT, 0);
                self.bits.put(TBIT, single_root(&t_freq) as u32);
            }
            self.write_c_len(&c_len, &t_len, &t_code);
        } else {
            self.bits.put(TBIT, 0);
            self.bits.put(TBIT, 0);
            self.bits.put(CBIT, 0);
            self.bits.put(CBIT, single_root(&self.c_freq) as u32);
        }
        let c_code = make_codes(&c_len);
        // 距離の木（P 木）
        let p_len = make_lengths(&self.p_freq);
        if used(&self.p_freq) >= 2 {
            self.write_pt_len(&p_len, PBIT, None);
        } else {
            self.bits.put(PBIT, 0);
            self.bits.put(PBIT, single_root(&self.p_freq) as u32);
        }
        let p_code = make_codes(&p_len);
        let codes = std::mem::take(&mut self.codes);
        for &(c, p) in &codes {
            let c = c as usize;
            self.bits.put(c_len[c] as u32, c_code[c] as u32);
            if c >= 256 {
                let b = bit_len(p as u32);
                self.bits.put(p_len[b] as u32, p_code[b] as u32);
                if b > 1 {
                    self.bits.put(b as u32 - 1, p as u32 & ((1 << (b - 1)) - 1));
                }
            }
        }
        self.codes = codes;
        self.codes.clear();
        self.c_freq.iter_mut().for_each(|f| *f = 0);
        self.p_freq.iter_mut().for_each(|f| *f = 0);
        self.bits.flush_out()
    }

    fn finish(mut self) -> io::Result<(W, u64)> {
        self.send_block()?;
        self.bits.finish()
    }
}

// ---------------------------------------------------------------------------
// LZSS（ハッシュ連鎖で最長一致を探し、1 文字先読みで比べる）

struct Window<'a, R: Read> {
    src: &'a mut R,
    buf: Vec<u8>,
    end: usize,
    pos: usize,
    eof: bool,
    head: Vec<i32>,
    prev: Vec<i32>,
    crc: u16,
    total: u64,
}

impl<R: Read> Window<'_, R> {
    fn hash(&self, i: usize) -> usize {
        let b = &self.buf;
        (((b[i] as usize) << 10) ^ ((b[i + 1] as usize) << 5) ^ (b[i + 2] as usize)) & (HASH_SIZE - 1)
    }

    fn insert(&mut self, i: usize) {
        if i + 2 < self.end {
            let h = self.hash(i);
            self.prev[i] = self.head[h];
            self.head[h] = i as i32;
        }
    }

    /// 先読みが MAXMATCH を下回らないように読み足す（必要なら窓を前へずらす）
    fn fill(&mut self, progress: &mut dyn FnMut(u64) -> bool) -> Result<(), LhaErr> {
        while !self.eof && self.end - self.pos <= MAXMATCH + 1 {
            if self.end == BUF {
                let w = WSIZE as i32;
                self.buf.copy_within(WSIZE..self.end, 0);
                self.end -= WSIZE;
                self.pos -= WSIZE;
                for h in self.head.iter_mut() {
                    *h = if *h >= w { *h - w } else { -1 };
                }
                for i in 0..BUF - WSIZE {
                    let v = self.prev[i + WSIZE];
                    self.prev[i] = if v >= w { v - w } else { -1 };
                }
                for v in self.prev[BUF - WSIZE..].iter_mut() {
                    *v = -1;
                }
            }
            let n = loop {
                match self.src.read(&mut self.buf[self.end..]) {
                    Ok(n) => break n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(LhaErr::Read(e)),
                }
            };
            if n == 0 {
                self.eof = true;
            } else {
                self.crc = crc16(self.crc, &self.buf[self.end..self.end + n]);
                self.total += n as u64;
                self.end += n;
                if !progress(self.total) {
                    return Err(LhaErr::Cancelled);
                }
            }
        }
        Ok(())
    }

    /// 位置 i からの最長一致 (長さ, 距離)
    fn find(&self, i: usize) -> (usize, usize) {
        let limit = MAXMATCH.min(self.end - i);
        if limit < THRESHOLD {
            return (0, 0);
        }
        let b = &self.buf;
        let mut best = THRESHOLD - 1;
        let mut best_dist = 0;
        let mut cand = self.head[self.hash(i)];
        let mut chain = 0;
        while cand >= 0 && chain < MAX_CHAIN {
            let c = cand as usize;
            let dist = i - c;
            if dist >= WSIZE {
                break;
            }
            if b[c + best] == b[i + best] && b[c] == b[i] {
                let mut l = 0;
                while l < limit && b[c + l] == b[i + l] {
                    l += 1;
                }
                if l > best {
                    best = l;
                    best_dist = dist;
                    if l == limit {
                        break;
                    }
                }
            }
            cand = self.prev[c];
            chain += 1;
        }
        if best >= THRESHOLD { (best, best_dist) } else { (0, 0) }
    }
}

/// `src` を lh5 で圧縮して `out` へ書く。戻り値: (out, 圧縮後の大きさ, 元の大きさ, CRC-16)
fn compress<R: Read, W: Write>(src: &mut R, out: W, progress: &mut dyn FnMut(u64) -> bool) -> Result<(W, u64, u64, u16), LhaErr> {
    let mut win = Window {
        src,
        buf: vec![0u8; BUF],
        end: 0,
        pos: 0,
        eof: false,
        head: vec![-1; HASH_SIZE],
        prev: vec![-1; BUF],
        crc: 0,
        total: 0,
    };
    let mut enc = Encoder::new(out);
    let w = |e: io::Error| LhaErr::Write(e);
    win.fill(progress)?;
    while win.pos < win.end {
        let pos = win.pos;
        let (l1, d1) = win.find(pos);
        win.insert(pos);
        if l1 >= THRESHOLD {
            // 1 文字先の方が長く一致するなら、ここは文字として出す
            if l1 < 32 && pos + 1 < win.end {
                let (l2, _) = win.find(pos + 1);
                if l2 > l1 {
                    enc.literal(win.buf[pos]).map_err(w)?;
                    win.pos += 1;
                    win.fill(progress)?;
                    continue;
                }
            }
            enc.copy(l1, d1).map_err(w)?;
            for i in pos + 1..pos + l1 {
                win.insert(i);
            }
            win.pos += l1;
        } else {
            enc.literal(win.buf[pos]).map_err(w)?;
            win.pos += 1;
        }
        win.fill(progress)?;
    }
    let (crc, total) = (win.crc, win.total);
    let (out, written) = enc.finish().map_err(w)?;
    Ok((out, written, total, crc))
}

// ---------------------------------------------------------------------------
// 書庫（ヘッダーレベル 1）

/// MS-DOS 形式の日時（現地時刻）。範囲外は 1980-01-01 / 2107-12-31
pub fn dos_time(t: Option<SystemTime>) -> u32 {
    let Some(lt) = t.and_then(local_time) else { return 0x0021_0000 };
    let (y, mo, d, h, mi, s) = if lt.year < 1980 {
        (1980, 1, 1, 0, 0, 0)
    } else if lt.year > 2107 {
        (2107, 12, 31, 23, 59, 58)
    } else {
        (lt.year, lt.month, lt.day, lt.hour, lt.min, lt.sec)
    };
    let date = ((y as u32 - 1980) << 9) | ((mo as u32) << 5) | d as u32;
    let time = ((h as u32) << 11) | ((mi as u32) << 5) | (s as u32 / 2);
    (date << 16) | time
}

/// パス（Shift_JIS の各要素）からファイル名欄と拡張ヘッダーを作る
fn name_fields(parts: &[Vec<u8>], is_dir: bool) -> (Vec<u8>, Vec<(u8, Vec<u8>)>) {
    let mut joined = parts.join(&b'\\');
    if is_dir {
        joined.push(b'\\');
    }
    if joined.len() <= MAX_NAME_FIELD {
        return (joined, Vec::new());
    }
    // 長いパス：ディレクトリ名（0xFF 区切り）とファイル名を拡張ヘッダーに入れる
    let (dirs, file) = if is_dir { (parts, None) } else { (&parts[..parts.len() - 1], parts.last()) };
    let mut ext = Vec::new();
    if let Some(f) = file {
        ext.push((0x01, f.clone()));
    }
    if !dirs.is_empty() {
        let mut d = dirs.join(&0xFFu8);
        d.push(0xFF);
        ext.push((0x02, d));
    }
    (Vec::new(), ext)
}

#[allow(clippy::too_many_arguments)]
fn header(method: &[u8; 5], comp: u64, orig: u64, time: u32, name: &[u8], crc: u16, ext: &[(u8, Vec<u8>)]) -> io::Result<Vec<u8>> {
    let ext_sizes: Vec<usize> = ext.iter().map(|(_, d)| 1 + d.len() + 2).collect();
    let ext_total: u64 = ext_sizes.iter().map(|&s| s as u64).sum();
    let too_big = || io::Error::other("4GB 以上のファイルは LHA に入れられません");
    let skip = u32::try_from(comp + ext_total).map_err(|_| too_big())?;
    let orig = u32::try_from(orig).map_err(|_| too_big())?;
    if name.len() > MAX_NAME_FIELD || ext_sizes.iter().any(|&s| s > 0xFFFF) {
        return Err(io::Error::other("名前が長すぎます"));
    }
    let mut h = vec![0u8, 0u8];
    h.extend_from_slice(method);
    h.extend_from_slice(&skip.to_le_bytes());
    h.extend_from_slice(&orig.to_le_bytes());
    h.extend_from_slice(&time.to_le_bytes());
    h.push(0x20); // 属性（レベル 1 では 0x20）
    h.push(1); // ヘッダーレベル
    h.push(name.len() as u8);
    h.extend_from_slice(name);
    h.extend_from_slice(&crc.to_le_bytes());
    h.push(b'M');
    h.extend_from_slice(&(ext_sizes.first().copied().unwrap_or(0) as u16).to_le_bytes());
    h[0] = (h.len() - 2) as u8;
    h[1] = h[2..].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    for (i, (ty, data)) in ext.iter().enumerate() {
        h.push(*ty);
        h.extend_from_slice(data);
        h.extend_from_slice(&(ext_sizes.get(i + 1).copied().unwrap_or(0) as u16).to_le_bytes());
    }
    Ok(h)
}

/// 作成中の LHA 書庫
pub struct LhaArchive {
    f: File,
}

impl LhaArchive {
    pub fn new(f: File) -> Self {
        LhaArchive { f }
    }

    /// ファイルを 1 つ追加する。失敗したら書きかけの項目を取り除く（取り除けなければ Write）。
    /// 戻り値は元の大きさ。
    pub fn add_file(
        &mut self,
        parts: &[Vec<u8>],
        time: u32,
        src: &mut File,
        progress: &mut dyn FnMut(u64) -> bool,
    ) -> Result<u64, LhaErr> {
        let start = self.f.stream_position().map_err(LhaErr::Write)?;
        let r = self.add_file_at(start, parts, time, src, progress);
        if r.is_err() {
            if let Err(e) = self.f.set_len(start).and_then(|_| self.f.seek(SeekFrom::Start(start))) {
                return Err(LhaErr::Write(e));
            }
        }
        r
    }

    fn add_file_at(
        &mut self,
        start: u64,
        parts: &[Vec<u8>],
        time: u32,
        src: &mut File,
        progress: &mut dyn FnMut(u64) -> bool,
    ) -> Result<u64, LhaErr> {
        let (name, ext) = name_fields(parts, false);
        let w = LhaErr::Write;
        // 仮のヘッダー（大きさ・CRC は後で書き直す。長さは変わらない）
        let placeholder = header(b"-lh5-", 0, 0, time, &name, 0, &ext).map_err(LhaErr::Read)?;
        self.f.write_all(&placeholder).map_err(w)?;
        let data_start = start + placeholder.len() as u64;
        let (_, mut comp, orig, mut crc) = compress(src, &mut self.f, progress)?;
        let mut method = b"-lh5-";
        let mut orig = orig;
        if orig == 0 || comp >= orig {
            // 小さくならない：無圧縮（lh0）で入れ直す
            self.f.set_len(data_start).map_err(w)?;
            self.f.seek(SeekFrom::Start(data_start)).map_err(w)?;
            src.seek(SeekFrom::Start(0)).map_err(LhaErr::Read)?;
            let mut buf = vec![0u8; 1 << 16];
            crc = 0;
            orig = 0;
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(LhaErr::Read(e)),
                };
                self.f.write_all(&buf[..n]).map_err(w)?;
                crc = crc16(crc, &buf[..n]);
                orig += n as u64;
                if !progress(orig) {
                    return Err(LhaErr::Cancelled);
                }
            }
            comp = orig;
            method = b"-lh0-";
        }
        let h = header(method, comp, orig, time, &name, crc, &ext).map_err(LhaErr::Read)?;
        debug_assert_eq!(h.len(), placeholder.len());
        self.f.seek(SeekFrom::Start(start)).map_err(w)?;
        self.f.write_all(&h).map_err(w)?;
        self.f.seek(SeekFrom::End(0)).map_err(w)?;
        Ok(orig)
    }

    /// 空のディレクトリの項目（-lhd-）
    pub fn add_dir(&mut self, parts: &[Vec<u8>], time: u32) -> io::Result<()> {
        let (name, ext) = name_fields(parts, true);
        let h = header(b"-lhd-", 0, 0, time, &name, 0, &ext)?;
        self.f.write_all(&h)
    }

    /// 終端（0 バイト）を書いて閉じる前のファイルを返す
    pub fn finish(mut self) -> io::Result<File> {
        self.f.write_all(&[0])?;
        Ok(self.f)
    }
}

/// 名前の 1 要素を Shift_JIS にする（表せない文字があれば None）
pub fn to_sjis(s: &str) -> Option<Vec<u8>> {
    let (b, _, bad) = encoding_rs::SHIFT_JIS.encode(s);
    if bad { None } else { Some(b.into_owned()) }
}

#[cfg(test)]
pub(super) fn compress_to_vec(data: &[u8]) -> (Vec<u8>, u16) {
    let mut r = data;
    let (v, _, _, crc) = match compress(&mut r, Vec::new(), &mut |_| true) {
        Ok(x) => x,
        Err(_) => panic!("compress"),
    };
    (v, crc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kraft(len: &[u8]) -> u64 {
        len.iter().filter(|&&l| l > 0).map(|&l| 1u64 << (16 - l)).sum()
    }

    #[test]
    fn huffman_lengths_are_limited_and_complete() {
        // フィボナッチ数列の頻度は木が最も深くなる（制限しなければ 16 ビットを超える）
        let mut fib = vec![1u32, 1];
        while fib.len() < 30 {
            let n = fib[fib.len() - 1] + fib[fib.len() - 2];
            fib.push(n);
        }
        for freq in [fib.clone(), { let mut f = fib.clone(); f.resize(NC, 0); f }, vec![5, 0, 0, 9], vec![1; NC], vec![3, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]] {
            let len = make_lengths(&freq);
            assert!(len.iter().all(|&l| l <= 16), "{:?}", len);
            assert_eq!(kraft(&len), 1 << 16, "{:?}", len);
            assert!(freq.iter().zip(&len).all(|(&f, &l)| (f > 0) == (l > 0)));
            // 正準符号は接頭辞にならない
            let code = make_codes(&len);
            let used: Vec<(u16, u8)> = code.iter().zip(&len).filter(|(_, &l)| l > 0).map(|(&c, &l)| (c, l)).collect();
            for (i, &(a, la)) in used.iter().enumerate() {
                for &(b, lb) in &used[i + 1..] {
                    let l = la.min(lb);
                    assert_ne!(a >> (la - l), b >> (lb - l), "接頭辞の衝突");
                }
            }
        }
        assert!(make_lengths(&fib).iter().any(|&l| l == 16));
        assert!(make_lengths(&[0, 7, 0]).iter().all(|&l| l == 0));
    }

    #[test]
    fn crc16_matches_arc() {
        // CRC-16/ARC の検査値
        assert_eq!(crc16(0, b"123456789"), 0xBB3D);
    }
}
