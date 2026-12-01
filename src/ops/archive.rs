//! 圧縮・解凍
//!
//! - ZIP は自前で読み書きする（ファイル名の文字コードと上書き保護を自分で制御するため）。
//!   - 圧縮：ファイル名は UTF-8（非 ASCII なら UTF-8 フラグ付き）、Deflate。
//!   - 解凍：UTF-8 として正しい名前は UTF-8、そうでなければ Shift_JIS（CP932）として読む。
//! - LHA（.lzh / .lha）も自前で扱う。展開は delharc、作成は lh5・ヘッダーレベル 1（ops/lha.rs）。
//!   名前は Shift_JIS（展開時は UTF-8 として正しければ UTF-8）。
//! - tar / tar.gz（.tgz）も自前で読み書きする（Linux とのやりとり用）。
//!   - 作成：名前は UTF-8（長い名前は GNU 形式）。権限はディレクトリ 755・ファイル 644、
//!     先頭が「#!」か ELF のファイルは 755（スクリプトや実行ファイルが Linux でそのまま動くように）。
//!   - 展開：名前は UTF-8 として正しければ UTF-8、そうでなければ Shift_JIS。リンク・特殊ファイルは展開しない。
//! - それ以外の形式（7z / rar / tar.bz2 / tar.xz / cab / iso など）は Windows 標準の tar.exe（bsdtar）で
//!   解凍先の中の作業フォルダへ展開してから、通常の移動と同じ手順（上書き確認・保護）で配置する。
//!
//! どちらも既存ファイルの扱いはコピーと同じ：一時ファイルへ書き出し、確認してから置き換える。
//! 書庫の中の危険な名前（絶対パス・「..」・ドライブ指定・予約名など）は展開せずに報告する。

use super::*;
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

use zip::extra_fields::ExtraField;
use zip::read::ZipFile;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::fsutil::{filetime_to_system, from_local_time, local_time, LocalTime};

use super::lha::{self, LhaArchive, LhaErr};

/// 作成中の書庫
enum Out {
    // ZipWriter は 8 KB 余りあって大きいので Box に入れる
    Zip(Box<ZipWriter<BufWriter<File>>>),
    Lha(LhaArchive),
    Tar(tar::Builder<TarSink>),
}

impl Out {
    fn finish(self) -> io::Result<File> {
        match self {
            Out::Zip(zw) => zw.finish().map_err(zip_err).and_then(|w| w.into_inner().map_err(|e| e.into_error())),
            Out::Lha(a) => a.finish(),
            Out::Tar(b) => b.into_inner()?.finish(),
        }
    }
}

/// tar の書き込み先（そのまま / gzip で圧縮）
enum TarSink {
    Plain(BufWriter<File>),
    Gz(Box<flate2::write::GzEncoder<BufWriter<File>>>),
}

impl Write for TarSink {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        match self {
            TarSink::Plain(w) => w.write(b),
            TarSink::Gz(w) => w.write(b),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            TarSink::Plain(w) => w.flush(),
            TarSink::Gz(w) => w.flush(),
        }
    }
}

impl TarSink {
    fn finish(self) -> io::Result<File> {
        let w = match self {
            TarSink::Plain(w) => w,
            TarSink::Gz(g) => g.finish()?,
        };
        w.into_inner().map_err(|e| e.into_error())
    }
}

/// tar の項目の中身を渡す（進み具合を表示し、中断できる。読めなかったら覚えておく）。
/// 見出しに書いた大きさより先は読まず、足りなければエラーにする（書庫が壊れないように）
struct TarFeed<'a> {
    f: &'a mut File,
    w: &'a Worker,
    base: u64,
    done: u64,
    left: u64,
    cancelled: bool,
    read_err: Option<io::Error>,
}

impl Read for TarFeed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        if self.w.cancelled() {
            self.cancelled = true;
            return Err(io::Error::other("中断しました"));
        }
        let want = buf.len().min(self.left.min(CHUNK as u64) as usize);
        let n = loop {
            match self.f.read(&mut buf[..want]) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.read_err = Some(io::Error::new(e.kind(), e.to_string()));
                    return Err(e);
                }
                Ok(n) => break n,
            }
        };
        if n == 0 {
            let e = io::Error::new(io::ErrorKind::UnexpectedEof, "読んでいる途中でファイルが小さくなりました");
            self.read_err = Some(io::Error::new(e.kind(), e.to_string()));
            return Err(e);
        }
        self.left -= n as u64;
        self.done += n as u64;
        let mut p = self.w.p();
        p.cur_done = self.done;
        p.proc_bytes = self.base + self.done;
        Ok(n)
    }
}

type TarReader = tar::Archive<Box<dyn Read>>;

/// tar / tar.gz を開く（gzip は連結されたものも最後まで読む）
fn open_tar(archive: &Path, gz: bool) -> Result<TarReader, String> {
    let f = File::open(archive).map_err(|e| format!("{}: {}", disp_path(archive), err_text(&e)))?;
    let r = BufReader::with_capacity(CHUNK, f);
    let r: Box<dyn Read> = if gz { Box::new(GzMembers::new(r)) } else { Box::new(r) };
    Ok(tar::Archive::new(r))
}

/// 連結された gzip（複数メンバー）を順に伸長する。各メンバーの末尾（CRC・長さ）は flate2 が検査する。
/// 最後のメンバーの後ろが 0 だけ（ブロック単位の詰め物）なら終わりとみなす（gzip と同じ）
struct GzMembers<R: io::BufRead> {
    cur: Option<flate2::bufread::GzDecoder<R>>,
    done: bool,
}

impl<R: io::BufRead> GzMembers<R> {
    fn new(r: R) -> Self {
        GzMembers { cur: Some(flate2::bufread::GzDecoder::new(r)), done: false }
    }
}

impl<R: io::BufRead> Read for GzMembers<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.done || buf.is_empty() {
                return Ok(0);
            }
            let dec = self.cur.as_mut().expect("gzip");
            let n = dec.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            // メンバーが終わった。続きがあれば次のメンバー、0 だけなら終わり
            let mut r = self.cur.take().expect("gzip").into_inner();
            let mut padding = false;
            loop {
                let b = r.fill_buf()?;
                if b.is_empty() {
                    self.done = true;
                    return Ok(0);
                }
                if b[0] != 0 {
                    if padding {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "gzip の後ろに余分なデータがあります"));
                    }
                    break;
                }
                padding = true;
                let z = b.iter().take_while(|&&c| c == 0).count();
                r.consume(z);
            }
            self.cur = Some(flate2::bufread::GzDecoder::new(r));
        }
    }
}

/// tar の終わりより後ろを読み切る（tar.gz では gzip 末尾の CRC・長さの検査まで進める）
fn tar_drain_rest(ta: TarReader) -> io::Result<()> {
    io::copy(&mut ta.into_inner(), &mut io::sink()).map(|_| ())
}

/// tar の項目の種類
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum TarKind {
    File,
    Dir,
    Link,
    /// FIFO・デバイスなど
    Special,
    /// 拡張見出し（pax のグローバル見出しなど。項目ではない）
    Meta,
}

fn tar_kind(e: &tar::Entry<'_, Box<dyn Read>>) -> TarKind {
    use tar::EntryType as T;
    match e.header().entry_type() {
        T::Regular | T::Continuous | T::GNUSparse => TarKind::File,
        T::Directory => TarKind::Dir,
        T::Symlink | T::Link => TarKind::Link,
        T::XGlobalHeader | T::XHeader | T::GNULongName | T::GNULongLink => TarKind::Meta,
        _ => TarKind::Special,
    }
}

fn tar_name(e: &tar::Entry<'_, Box<dyn Read>>) -> String {
    decode_name(&e.path_bytes())
}

fn tar_mtime(e: &tar::Entry<'_, Box<dyn Read>>) -> Option<SystemTime> {
    // 9999 年末より後は日時として扱わない（壊れた・細工された見出しで桁あふれさせない）
    const MAX: u64 = 253_402_300_799;
    e.header().mtime().ok().filter(|&s| s > 0 && s <= MAX).and_then(|s| SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(s)))
}

/// tar に入れるファイルの権限。先頭が「#!」（スクリプト）か ELF（Linux の実行ファイル）なら実行可能にする
fn tar_file_mode(f: &mut File) -> io::Result<u32> {
    use io::{Seek, SeekFrom};
    let mut head = [0u8; 4];
    let mut n = 0;
    while n < 4 {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    f.seek(SeekFrom::Start(0))?;
    Ok(if head[..n].starts_with(b"#!") || head[..n] == *b"\x7fELF" { 0o755 } else { 0o644 })
}

fn tar_header(kind: tar::EntryType, size: u64, mode: u32, modified: Option<SystemTime>) -> tar::Header {
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(kind);
    h.set_size(size);
    h.set_mode(mode);
    h.set_uid(0);
    h.set_gid(0);
    let t = modified.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    h.set_mtime(t);
    h
}

/// 書庫の項目を一時ファイルへ書き出す処理（ZIP / LHA で共通の展開手順に渡す）
type Fill<'a> = dyn FnMut(&Worker, &mut File, u64) -> Result<(), CopyErr> + 'a;

fn pump_err(e: PumpErr) -> CopyErr {
    match e {
        PumpErr::Cancelled => CopyErr::Cancelled,
        PumpErr::Read(e) | PumpErr::Write(e) => CopyErr::Io(e),
    }
}

/// MS-DOS 形式の日時（現地時刻）→ SystemTime
fn dos_to_system(ts: u32) -> Option<SystemTime> {
    let (date, time) = ((ts >> 16) as u16, ts as u16);
    from_local_time(&LocalTime {
        year: 1980 + (date >> 9),
        month: (date >> 5) & 15,
        day: date & 31,
        hour: time >> 11,
        min: (time >> 5) & 63,
        sec: (time & 31) * 2,
    })
}

/// LHA の項目名（生のバイト列を組み立ててから復号する。Shift_JIS の 2 バイト目の「\」を区切りと誤らないため）
pub(super) fn lha_name(h: &delharc::LhaHeader) -> String {
    let mut file: Option<Vec<u8>> = None;
    let mut dir: Vec<u8> = Vec::new();
    for e in h.iter_extra() {
        match e {
            [0x01, d @ ..] => file = Some(d.to_vec()),
            [0x02, d @ ..] => dir = d.iter().map(|&b| if b == 0xFF { b'/' } else { b }).collect(),
            _ => {}
        }
    }
    let file = file.unwrap_or_else(|| {
        let f: &[u8] = &h.filename;
        // レベル 0 では NUL の後ろに別の情報が続くことがある
        let f = if h.level == 0 { f.split(|&b| b == 0).next().unwrap_or(&[]) } else { f };
        f.iter().map(|&b| if b == 0xFF { b'/' } else { b }).collect()
    });
    if !dir.is_empty() && !dir.ends_with(b"/") {
        dir.push(b'/');
    }
    dir.extend_from_slice(&file);
    decode_lha_name(&dir)
}

/// LHA の名前は Shift_JIS が基本。Shift_JIS として正しい並びなら、UTF-8 としても読めても Shift_JIS とする
/// （半角カナの並びなどは UTF-8 としても成立してしまう）。Shift_JIS として読めないときだけ UTF-8 を試す。
fn decode_lha_name(raw: &[u8]) -> String {
    let (s, had_errors) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(raw);
    if !had_errors {
        return s.into_owned();
    }
    match std::str::from_utf8(raw) {
        Ok(u) => u.to_string(),
        Err(_) => s.into_owned(),
    }
}

/// 書庫として読む長さ。見出しと圧縮後の大きさに従って項目をたどり、最後の項目より後ろが
/// 0x1A（Ctrl+Z）だけなら、そこまでを書庫とする（詰め物は中身の外側だけ。中身の末尾の 0x1A は削らない）。
/// 見出しが読めないなど判断できないときは全体を返し、エラーは解凍時に報告する。
fn lha_data_len(f: &File) -> io::Result<u64> {
    use io::{Seek, SeekFrom};
    struct Count<R> {
        r: R,
        n: u64,
    }
    impl<R: Read> Read for Count<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let k = self.r.read(buf)?;
            self.n += k as u64;
            Ok(k)
        }
    }
    let len = f.metadata()?.len();
    let mut rd = BufReader::new(f);
    let mut pos = 0u64;
    let end = loop {
        if pos >= len {
            break len;
        }
        rd.seek(SeekFrom::Start(pos))?;
        let mut first = [0u8; 1];
        rd.read_exact(&mut first)?;
        if first[0] == 0x1A {
            // 残りがすべて 0x1A なら詰め物（0x1A で始まる正しい見出しもあり得るので全部確かめる）
            let mut left = len - pos - 1;
            let mut buf = [0u8; 8192];
            let mut pad = true;
            while left > 0 && pad {
                let n = rd.read(&mut buf[..(left as usize).min(8192)])?;
                if n == 0 {
                    break;
                }
                pad = buf[..n].iter().all(|&b| b == 0x1A);
                left -= n as u64;
            }
            if pad {
                break pos;
            }
        }
        rd.seek(SeekFrom::Start(pos))?;
        let mut c = Count { r: &mut rd, n: 0 };
        match delharc::LhaHeader::read(&mut c) {
            Ok(Some(h)) => pos = pos.saturating_add(c.n).saturating_add(h.compressed_size),
            // 終端の 0 か、読めない見出し
            _ => break len,
        }
    };
    drop(rd);
    io::Seek::seek(&mut &*f, SeekFrom::Start(0))?;
    Ok(end)
}

type LhaReader = delharc::LhaDecodeReader<io::Take<BufReader<File>>>;

/// LHA 書庫を開く。末尾の Ctrl+Z（0x1A）の詰め物（パソコン通信での転送などで付く）は書庫の外として扱う。
/// 終端の 0 バイトが無くても、詰め物の手前で終わっていればエラーにしない。
fn open_lha(archive: &Path) -> Result<LhaReader, String> {
    let f = File::open(archive).map_err(|e| format!("{}: {}", disp_path(archive), err_text(&e)))?;
    let len = lha_data_len(&f).map_err(|e| format!("{}: {}", disp_path(archive), err_text(&e)))?;
    delharc::LhaDecodeReader::new(BufReader::new(f).take(len)).map_err(|e| format!("{}: LHA として読めません: {}", disp_path(archive), e))
}

/// 書庫の中の 1 項目（閲覧用）
#[derive(Clone, Debug)]
pub struct ArcItem {
    /// パスの要素（展開してはいけない名前は一覧に含めない）
    pub parts: Vec<String>,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// 書庫の中での順番（読み出しに使う）
    pub index: usize,
}

#[derive(Debug, Default)]
pub struct ArcListing {
    pub items: Vec<ArcItem>,
    /// 一覧に含めなかった項目（危険な名前・リンク）の数
    pub skipped: usize,
    /// 途中で読めなくなったときの説明（それまでの項目は items にある）
    pub error: Option<String>,
}

/// zip / lzh の中の一覧（中身は読まない）
pub fn list_archive(archive: &Path) -> Result<ArcListing, String> {
    let name = archive.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut out = ArcListing::default();
    let push = |out: &mut ArcListing, name: &str, is_dir: bool, is_link: bool, size: u64, modified: Option<SystemTime>, index: usize| {
        match safe_parts(name) {
            Ok(p) if p.is_empty() => {}
            Ok(_) if is_link => out.skipped += 1,
            Ok(parts) => out.items.push(ArcItem { parts, is_dir, size, modified, index }),
            Err(_) => out.skipped += 1,
        }
    };
    match archive_format(&name) {
        Some(ArchiveFormat::Zip) => {
            let f = File::open(archive).map_err(|e| format!("{}: {}", disp_path(archive), err_text(&e)))?;
            let mut za = ZipArchive::new(BufReader::new(f)).map_err(|e| format!("{}: ZIP として読めません: {}", disp_path(archive), e))?;
            for i in 0..za.len() {
                match za.by_index_raw(i) {
                    Ok(e) => {
                        let n = decode_name(e.name_raw());
                        let is_dir = n.ends_with(['/', '\\']);
                        push(&mut out, &n, is_dir, e.is_symlink(), e.size(), entry_mtime(&e), i);
                    }
                    Err(e) => {
                        out.error = Some(format!("{} 番目の項目を読めません: {}", i + 1, e));
                        break;
                    }
                }
            }
        }
        Some(ArchiveFormat::Lha) => {
            let mut rd = open_lha(archive)?;
            let mut i = 0;
            loop {
                let h = rd.header();
                let n = lha_name(h);
                let is_dir = h.is_directory();
                // LHa for UNIX はシンボリックリンクを「名前|リンク先」のディレクトリ項目で表す
                push(&mut out, &n, is_dir, is_dir && n.contains('|'), h.original_size, lha_mtime(h), i);
                i += 1;
                match rd.next_file() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        out.error = Some(format!("以降の項目を読めません（書庫が壊れています）: {}", e));
                        break;
                    }
                }
            }
        }
        Some(f @ (ArchiveFormat::Tar | ArchiveFormat::TarGz)) => {
            let mut ta = open_tar(archive, f == ArchiveFormat::TarGz)?;
            let entries = ta.entries().map_err(|e| format!("{}: tar として読めません: {}", disp_path(archive), e))?;
            for (i, e) in entries.enumerate() {
                match e {
                    Ok(e) => match tar_kind(&e) {
                        TarKind::Meta => {}
                        TarKind::Special => out.skipped += 1,
                        k => push(&mut out, &tar_name(&e), k == TarKind::Dir, k == TarKind::Link, e.size(), tar_mtime(&e), i),
                    },
                    Err(e) => {
                        out.error = Some(format!("以降の項目を読めません（書庫が壊れています）: {}", e));
                        break;
                    }
                }
            }
        }
        _ => return Err(format!("{}: 中を見られるのは zip・lzh・tar・tar.gz だけです", disp_path(archive))),
    }
    Ok(out)
}

/// 書庫の `index` 番目の項目を先頭 `limit` バイトまで読む。戻り値は（中身, 元の大きさ）。
/// 最後まで読んだときは CRC も確かめる。
pub fn read_archive_entry(archive: &Path, index: usize, limit: u64) -> Result<(Vec<u8>, u64), String> {
    let name = archive.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let mut data = Vec::new();
    match archive_format(&name) {
        Some(ArchiveFormat::Zip) => {
            let f = File::open(archive).map_err(|e| err_text(&e))?;
            let mut za = ZipArchive::new(BufReader::new(f)).map_err(|e| format!("ZIP として読めません: {}", e))?;
            if za.by_index_raw(index).map_err(|e| e.to_string())?.encrypted() {
                return Err("パスワード付きの項目には対応していません".into());
            }
            let e = za.by_index(index).map_err(|e| e.to_string())?;
            let total = e.size();
            // 最後まで読むと zip の側で CRC を確かめる
            e.take(limit).read_to_end(&mut data).map_err(|e| err_text(&e))?;
            Ok((data, total))
        }
        Some(ArchiveFormat::Lha) => {
            let mut rd = open_lha(archive)?;
            for _ in 0..index {
                if !rd.next_file().map_err(|e| format!("書庫が壊れています: {}", e))? {
                    return Err("項目が見つかりません（書庫が変わりました）".into());
                }
            }
            if !rd.is_decoder_supported() {
                return Err(format!("対応していない圧縮方式です（{}）", String::from_utf8_lossy(&rd.header().compression)));
            }
            let total = rd.header().original_size;
            (&mut rd).take(limit).read_to_end(&mut data).map_err(|e| err_text(&e))?;
            if (data.len() as u64) >= total {
                rd.crc_check().map_err(|_| "CRC が一致しません（書庫が壊れています）".to_string())?;
            }
            Ok((data, total))
        }
        Some(f @ (ArchiveFormat::Tar | ArchiveFormat::TarGz)) => {
            let mut ta = open_tar(archive, f == ArchiveFormat::TarGz)?;
            let mut entries = ta.entries().map_err(|e| format!("tar として読めません: {}", e))?;
            let e = entries
                .nth(index)
                .ok_or_else(|| "項目が見つかりません（書庫が変わりました）".to_string())?
                .map_err(|e| format!("書庫が壊れています: {}", e))?;
            let total = e.size();
            e.take(limit).read_to_end(&mut data).map_err(|e| err_text(&e))?;
            Ok((data, total))
        }
        _ => Err("中を見られるのは zip・lzh・tar・tar.gz だけです".into()),
    }
}

fn lha_mtime(h: &delharc::LhaHeader) -> Option<SystemTime> {
    use delharc::header::TimestampResult;
    match h.parse_last_modified() {
        TimestampResult::Utc(t) => {
            let s = t.timestamp();
            Some(if s >= 0 {
                SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s as u64)
            } else {
                SystemTime::UNIX_EPOCH - std::time::Duration::from_secs(s.unsigned_abs())
            })
        }
        TimestampResult::Naive(_) => dos_to_system(h.last_modified),
        TimestampResult::None => None,
    }
}

const CHUNK: usize = 1 << 20;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArchiveFormat {
    /// 自前で読み書き
    Zip,
    /// 自前で読み書き（作成は MS-DOS の LHA でも読める形式）
    Lha,
    /// 自前で読み書き
    Tar,
    /// 自前で読み書き（.tar.gz / .tgz）
    TarGz,
    /// tar.exe で展開
    Other,
}

/// 名前から書庫の形式を判定する（解凍できるものだけ）
pub fn archive_format(name: &str) -> Option<ArchiveFormat> {
    let n = name.to_lowercase();
    if n.ends_with(".zip") {
        return Some(ArchiveFormat::Zip);
    }
    if n.ends_with(".lzh") || n.ends_with(".lha") {
        return Some(ArchiveFormat::Lha);
    }
    if n.ends_with(".tar") {
        return Some(ArchiveFormat::Tar);
    }
    if n.ends_with(".tar.gz") || n.ends_with(".tgz") {
        return Some(ArchiveFormat::TarGz);
    }
    const OTHER: &[&str] = &[
        ".7z", ".rar", ".tbz", ".tbz2", ".tar.bz2", ".txz", ".tar.xz", ".tzst", ".tar.zst", ".tar.lzma", ".cab", ".iso", ".cpio", ".xar",
    ];
    OTHER.iter().any(|e| n.ends_with(e)).then_some(ArchiveFormat::Other)
}

/// 作れる書庫なら拡張子（「tar.gz」のように 2 段のものも含む）
pub fn pack_ext(name: &str) -> Option<&'static str> {
    let n = name.to_lowercase();
    ["tar.gz", "tgz", "tar", "zip", "lzh", "lha"].into_iter().find(|e| n.ends_with(&format!(".{}", e)))
}

/// 書庫内の名前をパスの要素へ分ける。展開してはいけない名前は理由を返す。
pub(super) fn safe_parts(name: &str) -> Result<Vec<String>, &'static str> {
    if name.starts_with(['/', '\\']) {
        return Err("絶対パスの項目は展開しません");
    }
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9",
        "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let mut v = Vec::new();
    for c in name.split(['/', '\\']) {
        if c.is_empty() || c == "." {
            continue;
        }
        if c == ".." {
            return Err("「..」を含む項目は展開しません");
        }
        if c.contains(':') {
            return Err("ドライブ指定や「:」を含む項目は展開しません");
        }
        if c.chars().any(|ch| (ch as u32) < 0x20 || "<>\"|?*".contains(ch)) {
            return Err("Windows で使えない文字を含む項目は展開しません");
        }
        if c.ends_with(['.', ' ']) {
            return Err("末尾が「.」か空白の名前は展開しません");
        }
        let stem = c.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        if RESERVED.contains(&stem.as_str()) {
            return Err("デバイス名（CON・NUL など）の項目は展開しません");
        }
        v.push(c.to_string());
    }
    Ok(v)
}

/// ZIP の項目名：UTF-8 として正しければ UTF-8、そうでなければ Shift_JIS（CP932）
pub(super) fn decode_name(raw: &[u8]) -> String {
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::SHIFT_JIS.decode_without_bom_handling(raw).0.into_owned(),
    }
}

/// tar.exe のメッセージ（UTF-8 でなければ CP932）
fn decode_console(raw: &[u8]) -> String {
    decode_name(raw)
}

fn entry_mtime(e: &ZipFile<'_, BufReader<File>>) -> Option<SystemTime> {
    for f in e.extra_data_fields() {
        match f {
            ExtraField::Ntfs(n) if n.mtime() != 0 => return Some(filetime_to_system(n.mtime())),
            ExtraField::ExtendedTimestamp(t) => {
                if let Some(s) = t.mod_time() {
                    return Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s as u64));
                }
            }
            _ => {}
        }
    }
    let d = e.last_modified()?;
    from_local_time(&LocalTime {
        year: d.year(),
        month: d.month() as u16,
        day: d.day() as u16,
        hour: d.hour() as u16,
        min: d.minute() as u16,
        sec: d.second() as u16,
    })
}

fn zip_options(modified: Option<SystemTime>) -> SimpleFileOptions {
    let mut o = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    if let Some(dt) = modified.and_then(local_time).and_then(|t| {
        DateTime::from_date_and_time(t.year, t.month as u8, t.day as u8, t.hour as u8, t.min as u8, t.sec as u8).ok()
    }) {
        o = o.last_modified_time(dt);
    }
    o
}

fn zip_err(e: zip::result::ZipError) -> io::Error {
    match e {
        zip::result::ZipError::Io(e) => e,
        e => io::Error::other(e.to_string()),
    }
}

/// `dir` に一時ファイルを新規作成する
fn create_temp(dir: &Path) -> io::Result<(PathBuf, File)> {
    for _ in 0..16 {
        let t = temp_path(dir);
        match OpenOptions::new().write(true).create_new(true).open(&t) {
            Ok(f) => return Ok((t, f)),
            Err(e) if is_exists_err(&e) || e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::from_raw_os_error(ERROR_FILE_EXISTS))
}

fn tar_exe() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("tar.exe")
}

/// 圧縮しないもの（作成中の書庫）
struct Exclude {
    paths: Vec<PathBuf>,
    ids: Vec<FileId>,
}

enum PumpErr {
    Cancelled,
    Read(io::Error),
    Write(io::Error),
}

/// 圧縮を打ち切る理由
enum Stop {
    Cancelled,
    /// 書庫自体へ書き込めない
    Fatal(String),
}

impl Worker {
    /// 読み込み側から書き込み側へ写す（中断・進捗つき）
    fn pump<R: Read + ?Sized, W: Write + ?Sized>(&self, r: &mut R, w: &mut W, base: u64) -> Result<u64, PumpErr> {
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            if self.cancelled() {
                return Err(PumpErr::Cancelled);
            }
            let n = match r.read(&mut buf) {
                Ok(0) => return Ok(done),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(PumpErr::Read(e)),
            };
            w.write_all(&buf[..n]).map_err(PumpErr::Write)?;
            done += n as u64;
            let mut p = self.p();
            p.cur_done = done;
            p.proc_bytes = base + done;
        }
    }

    fn begin_item(&self, shown: &Path, size: u64) -> u64 {
        let mut p = self.p();
        p.current = disp_path(shown);
        p.cur_size = size;
        p.cur_done = 0;
        p.proc_bytes
    }

    fn end_item(&self, base: u64, size: u64) {
        let mut p = self.p();
        p.proc_bytes = base + size;
        p.cur_done = size;
    }

    // ================================================================ 圧縮

    pub(super) fn pack(&mut self, sources: &[PathBuf], dest: &Path) {
        let (mut files, mut bytes) = (0u64, 0u64);
        for s in sources {
            if self.cancelled() {
                return;
            }
            self.count_tree(s, &mut files, &mut bytes);
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = "圧縮中".into();
        }
        let Some(first) = sources.first() else { return };
        let info = FileInfo { size: bytes, modified: Some(SystemTime::now()) };
        // 既存の書庫への上書きは先に確認する（作ってから断られると無駄になる）
        let (mut target, mut replace) = match self.decide(first, dest, None, Some(&info)) {
            Decision::Write { target, replace } => (target, replace),
            Decision::Skip => return self.item_skip(dest),
            Decision::Fail(m) => return self.note_error(m),
            Decision::Abort => return self.cancel.store(true, Ordering::Relaxed),
        };
        let (Some(dir), Some(fname)) = (target.parent(), target.file_name()) else {
            return self.note_error(format!("{}: 作成先が不正です", disp_path(&target)));
        };
        // 作成先のフォルダは確定まで保持し、実体のパスへ書く（途中でリンクへ差し替えられない）
        let (_dir_held, dir) = match hold_dest(dir) {
            Ok(x) => x,
            Err(m) => return self.note_error(m),
        };
        target = dir.join(fname);
        let (tmp, file) = match create_temp(&dir) {
            Ok(x) => x,
            Err(e) => return self.note_error(format!("{}: 書庫を作成できません: {}", disp_path(&target), err_text(&e))),
        };
        // 作成中の一時ファイルと書庫自身は入れない（親フォルダごと圧縮する場合）。名前とファイル ID の両方で判定
        let exclude = Exclude {
            paths: vec![tmp.clone(), target.clone()],
            ids: [file_id(&tmp).ok(), file_id(&target).ok()].into_iter().flatten().collect(),
        };
        // 書庫へ入れた数。書庫の保存が確定してから成功として数える
        let mut packed = (0u64, 0u64);
        let mut out = match archive_format(&target.to_string_lossy()) {
            Some(ArchiveFormat::Lha) => Out::Lha(LhaArchive::new(file)),
            Some(ArchiveFormat::Tar) => Out::Tar(tar::Builder::new(TarSink::Plain(BufWriter::with_capacity(CHUNK, file)))),
            Some(ArchiveFormat::TarGz) => Out::Tar(tar::Builder::new(TarSink::Gz(Box::new(flate2::write::GzEncoder::new(
                BufWriter::with_capacity(CHUNK, file),
                flate2::Compression::default(),
            ))))),
            _ => Out::Zip(Box::new(ZipWriter::new(BufWriter::with_capacity(CHUNK, file)).set_auto_large_file())),
        };
        let mut stop = None;
        for s in sources {
            let name = match s.file_name().map(|n| n.to_str()) {
                Some(Some(n)) => n.to_string(),
                Some(None) => {
                    self.item_fail(format!("{}: 名前を UTF-8 に変換できないため圧縮できません", disp_path(s)));
                    continue;
                }
                None => {
                    self.item_fail(format!("{}: ルートは圧縮できません", disp_path(s)));
                    continue;
                }
            };
            if let Err(e) = self.pack_item(&mut out, s, &[name], &exclude, &target, &mut packed) {
                stop = Some(e);
                break;
            }
        }
        let finished = match stop {
            // 一時ファイルを消す前に閉じる（開いたままだと削除できない）
            Some(Stop::Cancelled) => {
                drop(out);
                Err(None)
            }
            Some(Stop::Fatal(m)) => {
                drop(out);
                Err(Some(m))
            }
            None => out
                .finish()
                .and_then(|f| f.sync_all())
                .map_err(|e| Some(format!("{}: 書庫へ書き込めません: {}", disp_path(&target), err_text(&e)))),
        };
        if let Err(m) = finished {
            // 書きかけの書庫は捨てる（既存の書庫はそのまま）
            self.discard_temp(&tmp);
            match m {
                Some(m) => {
                    self.note_error(m);
                    self.pack_lost(packed.0);
                }
                None => self.cancel.store(true, Ordering::Relaxed),
            }
            return;
        }
        loop {
            match self.commit(&tmp, &target, replace.as_ref()) {
                Commit::Done => {
                    let mut p = self.p();
                    p.ok_files += packed.0;
                    p.ok_bytes += packed.1;
                    return;
                }
                Commit::Conflict => match self.decide(first, &target, None, Some(&info)) {
                    Decision::Write { target: t, replace: r } => {
                        target = t;
                        replace = r;
                    }
                    Decision::Skip => {
                        self.discard_temp(&tmp);
                        return self.item_skip(&target);
                    }
                    Decision::Fail(m) => {
                        self.discard_temp(&tmp);
                        self.note_error(m);
                        return self.pack_lost(packed.0);
                    }
                    Decision::Abort => {
                        self.discard_temp(&tmp);
                        return self.cancel.store(true, Ordering::Relaxed);
                    }
                },
                Commit::Failed(e) => {
                    self.discard_temp(&tmp);
                    self.note_error(format!("{}: 書庫を保存できません: {}", disp_path(&target), err_text(&e)));
                    return self.pack_lost(packed.0);
                }
            }
        }
    }

    /// 書庫を保存できなかったとき、書庫へ入れたつもりのファイルを失敗として数える
    fn pack_lost(&self, files: u64) {
        if files > 0 {
            let mut p = self.p();
            p.failed += files;
            p.errors.push(format!("書庫を保存できなかったため、{} 個のファイルは圧縮されていません", files));
        }
    }

    fn pack_item(
        &mut self,
        out: &mut Out,
        path: &Path,
        parts: &[String],
        exclude: &Exclude,
        archive: &Path,
        packed: &mut (u64, u64),
    ) -> Result<(), Stop> {
        if self.cancelled() {
            return Err(Stop::Cancelled);
        }
        if exclude.paths.iter().any(|x| path_eq(x, path)) {
            return Ok(());
        }
        let fatal = |e: io::Error| Stop::Fatal(format!("{}: 書庫へ書き込めません: {}", disp_path(archive), err_text(&e)));
        let md = match probe(path) {
            Ok(Some(m)) => m,
            Ok(None) => {
                self.item_fail(format!("{}: 見つかりません", disp_path(path)));
                return Ok(());
            }
            Err(e) => {
                self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                return Ok(());
            }
        };
        // LHA の名前は Shift_JIS（MS-DOS の LHA でも読めるように）。表せない文字があれば入れない
        let sjis: Option<Vec<Vec<u8>>> = match out {
            Out::Lha(_) => match parts.iter().map(|p| lha::to_sjis(p)).collect::<Option<Vec<_>>>() {
                Some(v) => Some(v),
                None => {
                    self.item_fail(format!("{}: Shift_JIS で表せない文字を含むため LHA に入れられません", disp_path(path)));
                    return Ok(());
                }
            },
            Out::Zip(_) | Out::Tar(_) => None,
        };
        match kind_of(&md) {
            Kind::FileLink | Kind::DirLink => {
                self.item_fail(format!("{}: リンク／ジャンクションは圧縮しません", disp_path(path)));
                Ok(())
            }
            Kind::Dir => {
                let Some((names, _)) = self.list_dir(path) else { return Ok(()) };
                match out {
                    Out::Zip(zw) => {
                        zw.add_directory(format!("{}/", parts.join("/")), zip_options(md.modified().ok()))
                            .map_err(|e| fatal(zip_err(e)))?;
                    }
                    // LHA は空のディレクトリだけ項目にする（中身のあるものはパスで表す）
                    Out::Lha(a) if names.is_empty() => {
                        a.add_dir(sjis.as_deref().unwrap_or_default(), lha::dos_time(md.modified().ok())).map_err(fatal)?;
                    }
                    Out::Lha(_) => {}
                    Out::Tar(b) => {
                        let mut h = tar_header(tar::EntryType::Directory, 0, 0o755, md.modified().ok());
                        b.append_data(&mut h, format!("{}/", parts.join("/")), io::empty()).map_err(fatal)?;
                    }
                }
                for n in names {
                    let child = path.join(&n);
                    match n.to_str() {
                        Some(s) => {
                            let mut c = parts.to_vec();
                            c.push(s.to_string());
                            self.pack_item(out, &child, &c, exclude, archive, packed)?;
                        }
                        None => self.item_fail(format!("{}: 名前を UTF-8 に変換できないため圧縮できません", disp_path(&child))),
                    }
                }
                Ok(())
            }
            Kind::File => {
                if let Ok(id) = file_id(path) {
                    if exclude.ids.iter().any(|x| id_eq(x, &id)) {
                        return Ok(());
                    }
                }
                let size = md.len();
                if matches!(out, Out::Lha(_)) && size > u32::MAX as u64 {
                    self.item_fail(format!("{}: 4GB 以上のファイルは LHA に入れられません", disp_path(path)));
                    return Ok(());
                }
                let base = self.begin_item(path, size);
                let mut f = match File::open(path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.end_item(base, size);
                        self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                        return Ok(());
                    }
                };
                let r = match out {
                    Out::Zip(zw) => {
                        let opts = zip_options(md.modified().ok()).large_file(size >= 0xFFFF_FFFF);
                        zw.start_file(parts.join("/"), opts).map_err(|e| fatal(zip_err(e)))?;
                        match self.pump(&mut f, zw, base) {
                            Ok(n) => Ok(n),
                            Err(PumpErr::Cancelled) => Err(LhaErr::Cancelled),
                            Err(PumpErr::Write(e)) => Err(LhaErr::Write(e)),
                            Err(PumpErr::Read(e)) => {
                                // 読めなかったファイルは書庫から外して続ける
                                zw.abort_file().map_err(|e| fatal(zip_err(e)))?;
                                Err(LhaErr::Read(e))
                            }
                        }
                    }
                    Out::Lha(a) => {
                        let me: &Worker = self;
                        let mut progress = |n: u64| {
                            {
                                let mut p = me.p();
                                p.cur_done = n;
                                p.proc_bytes = base + n;
                            }
                            !me.cancelled()
                        };
                        // 失敗した項目は LhaArchive が取り除く
                        a.add_file(sjis.as_deref().unwrap_or_default(), lha::dos_time(md.modified().ok()), &mut f, &mut progress)
                    }
                    Out::Tar(b) => {
                        let mode = match tar_file_mode(&mut f) {
                            Ok(m) => m,
                            Err(e) => {
                                self.end_item(base, size);
                                self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                                return Ok(());
                            }
                        };
                        let mut h = tar_header(tar::EntryType::Regular, size, mode, md.modified().ok());
                        let mut feed = TarFeed { f: &mut f, w: self, base, done: 0, left: size, cancelled: false, read_err: None };
                        match b.append_data(&mut h, parts.join("/"), &mut feed) {
                            Ok(()) => Ok(size),
                            Err(_) if feed.cancelled => Err(LhaErr::Cancelled),
                            // 見出しを書いた後なので項目だけを外せない。書きかけの書庫は捨てる
                            Err(_) if feed.read_err.is_some() => {
                                let e = feed.read_err.take().unwrap();
                                return Err(Stop::Fatal(format!(
                                    "{}: 読めなくなったため書庫の作成をやめました: {}",
                                    disp_path(path),
                                    err_text(&e)
                                )));
                            }
                            Err(e) => Err(LhaErr::Write(e)),
                        }
                    }
                };
                self.end_item(base, size);
                match r {
                    Ok(n) => {
                        // 成功として数えるのは書庫の保存が確定してから（pack）
                        self.p().proc_files += 1;
                        packed.0 += 1;
                        packed.1 += n;
                        Ok(())
                    }
                    Err(LhaErr::Cancelled) => Err(Stop::Cancelled),
                    Err(LhaErr::Write(e)) => Err(fatal(e)),
                    Err(LhaErr::Read(e)) => {
                        self.item_fail(format!("{}: {}", disp_path(path), err_text(&e)));
                        Ok(())
                    }
                }
            }
        }
    }
    // ================================================================ 解凍

    pub(super) fn unpack(&mut self, archive: &Path, dest: &Path) {
        match probe(dest) {
            Ok(None) => {
                if let Err(e) = std::fs::create_dir(dest) {
                    return self.note_error(format!("{}: ディレクトリを作成できません: {}", disp_path(dest), err_text(&e)));
                }
            }
            Ok(Some(_)) => {}
            Err(e) => return self.note_error(format!("{}: 確認できません: {}", disp_path(dest), err_text(&e))),
        }
        // 解凍先は最後まで保持し、実体のパスへ書く
        let (_dest_held, dest) = match hold_dest(dest) {
            Ok(x) => x,
            Err(m) => return self.note_error(m),
        };
        let name = archive.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match archive_format(&name) {
            Some(ArchiveFormat::Zip) => self.unpack_zip(archive, &dest),
            Some(ArchiveFormat::Lha) => self.unpack_lha(archive, &dest),
            Some(f @ (ArchiveFormat::Tar | ArchiveFormat::TarGz)) => self.unpack_tar_native(archive, &dest, f == ArchiveFormat::TarGz),
            Some(ArchiveFormat::Other) if self.sel.is_some() => {
                self.note_error(format!("{}: 一部だけの解凍は zip・lzh・tar・tar.gz だけです", disp_path(archive)))
            }
            Some(ArchiveFormat::Other) => self.unpack_tar(archive, &dest),
            None => self.note_error(format!("{}: 対応していない形式です", disp_path(archive))),
        }
    }

    /// 項目名を解凍先での相対パスにする。Ok(None) は選ばれていない項目（一部だけの解凍のとき）。
    /// 一部だけの解凍では、危険な名前の項目は一覧に出ず選べないので、報告せずに飛ばす。
    fn entry_parts(&self, name: &str) -> Result<Option<Vec<String>>, &'static str> {
        match &self.sel {
            None => safe_parts(name).map(Some),
            Some(s) => Ok(safe_parts(name).ok().and_then(|p| s.place(&p))),
        }
    }

    /// `dest` の下に `parts` のディレクトリを用意する（リンクの中へは書かない）。
    /// 用意したディレクトリは `held` で解凍が終わるまで保持する（確認済みのフォルダを
    /// 問い合わせの待ち時間などにリンクへ差し替えられ、解凍先の外へ書かされることを防ぐ）。
    fn ensure_dirs(&self, dest: &Path, parts: &[String], held: &mut HashMap<PathBuf, File>) -> Result<(), String> {
        let mut p = dest.to_path_buf();
        for c in parts {
            p.push(c);
            if !held.contains_key(&p) {
                let (h, _) = self.prepare_dir(&p)?;
                held.insert(p.clone(), h);
            }
        }
        Ok(())
    }

    fn unpack_zip(&mut self, archive: &Path, dest: &Path) {
        let f = match File::open(archive) {
            Ok(f) => f,
            Err(e) => return self.note_error(format!("{}: {}", disp_path(archive), err_text(&e))),
        };
        let mut za = match ZipArchive::new(BufReader::new(f)) {
            Ok(z) => z,
            Err(e) => return self.note_error(format!("{}: ZIP として読めません: {}", disp_path(archive), e)),
        };
        let (mut files, mut bytes) = (0u64, 0u64);
        for i in 0..za.len() {
            if let Ok(e) = za.by_index_raw(i) {
                let name = decode_name(e.name_raw());
                let chosen = matches!(self.entry_parts(&name), Ok(Some(p)) if !p.is_empty());
                if !name.ends_with(['/', '\\']) && (self.sel.is_none() || chosen) {
                    files += 1;
                    bytes += e.size();
                }
            }
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = "解凍中".into();
        }
        let mut held = HashMap::new();
        for i in 0..za.len() {
            if self.cancelled() {
                break;
            }
            let (name, is_link, encrypted, size, mtime) = match za.by_index_raw(i) {
                Ok(e) => (decode_name(e.name_raw()), e.is_symlink(), e.encrypted(), e.size(), entry_mtime(&e)),
                Err(e) => {
                    self.item_fail(format!("{}: {} 番目の項目を読めません: {}", disp_path(archive), i + 1, e));
                    continue;
                }
            };
            // ディレクトリかどうかは復号後の名前で判断する（Shift_JIS の 2 バイト目が「\」のことがある）
            let is_dir = name.ends_with(['/', '\\']);
            let parts = match self.entry_parts(&name) {
                Ok(None) => continue,
                Ok(Some(p)) if p.is_empty() => continue,
                Ok(Some(p)) => p,
                Err(m) => {
                    self.item_fail(format!("{}: {}: {}", disp_path(archive), name, m));
                    continue;
                }
            };
            if is_dir {
                if let Err(m) = self.ensure_dirs(dest, &parts, &mut held) {
                    self.note_error(m);
                }
                continue;
            }
            let dst = parts.iter().fold(dest.to_path_buf(), |p, c| p.join(c));
            if is_link {
                self.item_fail(format!("{}: シンボリックリンクは展開しません", disp_path(&dst)));
                continue;
            }
            if encrypted {
                self.item_fail(format!("{}: パスワード付きの項目には対応していません", disp_path(&dst)));
                continue;
            }
            if let Err(m) = self.ensure_dirs(dest, &parts[..parts.len() - 1], &mut held) {
                self.item_fail(m);
                continue;
            }
            let mut fill = |w: &Worker, out: &mut File, base: u64| -> Result<(), CopyErr> {
                let mut e = za.by_index(i).map_err(|e| CopyErr::Io(zip_err(e)))?;
                w.pump(&mut e, out, base).map(|_| ()).map_err(pump_err)
            };
            if let Flow::Abort = self.unpack_entry(archive, &dst, FileInfo { size, modified: mtime }, &mut fill) {
                self.cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
    }

    fn unpack_entry(&mut self, archive: &Path, dst: &Path, info: FileInfo, fill: &mut Fill<'_>) -> Flow {
        let base = self.begin_item(dst, info.size);
        let mut dst = dst.to_path_buf();
        let mut tmp: Option<PathBuf> = None;
        let outcome = loop {
            if self.cancelled() {
                break Outcome::Aborted;
            }
            let (target, replace) = match self.decide(archive, &dst, None, Some(&info)) {
                Decision::Skip => break Outcome::Skipped,
                Decision::Abort => break Outcome::Aborted,
                Decision::Fail(m) => break Outcome::Failed(m),
                Decision::Write { target, replace } => (target, replace),
            };
            if tmp.as_ref().map(|t| t.parent() != target.parent()).unwrap_or(true) {
                if let Some(t) = tmp.take() {
                    self.discard_temp(&t);
                }
                match self.extract_to_temp(&target, info.modified, base, fill) {
                    Ok(t) => tmp = Some(t),
                    Err(CopyErr::Cancelled) => break Outcome::Aborted,
                    Err(CopyErr::Io(e)) => break Outcome::Failed(format!("{}: {}", disp_path(&target), err_text(&e))),
                }
            }
            match self.commit(tmp.as_ref().unwrap(), &target, replace.as_ref()) {
                Commit::Done => {
                    tmp = None;
                    break Outcome::Ok;
                }
                Commit::Conflict => {
                    dst = target;
                    continue;
                }
                Commit::Failed(e) => break Outcome::Failed(format!("{}: {}", disp_path(&target), err_text(&e))),
            }
        };
        if let Some(t) = tmp {
            self.discard_temp(&t);
        }
        self.end_item(base, info.size);
        match outcome {
            Outcome::Ok => self.item_ok(1, info.size),
            Outcome::Skipped => self.item_skip(&dst),
            Outcome::Failed(m) => self.item_fail(m),
            Outcome::Aborted => return Flow::Abort,
        }
        Flow::Continue
    }

    /// 項目を `target` と同じフォルダの一時ファイルへ展開する（壊れていれば CRC エラーで失敗）
    fn extract_to_temp(&self, target: &Path, mtime: Option<SystemTime>, base: u64, fill: &mut Fill<'_>) -> Result<PathBuf, CopyErr> {
        let dir = target.parent().unwrap_or(Path::new("."));
        let (tmp, mut out) = create_temp(dir).map_err(CopyErr::Io)?;
        let r = fill(self, &mut out, base).and_then(|_| match mtime {
            Some(t) => out.set_modified(t).map_err(CopyErr::Io),
            None => Ok(()),
        });
        drop(out);
        match r {
            Ok(()) => Ok(tmp),
            Err(e) => {
                self.discard_temp(&tmp);
                Err(e)
            }
        }
    }

    fn unpack_lha(&mut self, archive: &Path, dest: &Path) {
        let open = || open_lha(archive);
        // 集計（見出しだけを読み飛ばす）
        let (mut files, mut bytes) = (0u64, 0u64);
        if let Ok(mut rd) = open() {
            loop {
                let h = rd.header();
                let chosen = self.sel.is_none() || matches!(self.entry_parts(&lha_name(h)), Ok(Some(p)) if !p.is_empty());
                if !h.is_directory() && chosen {
                    files += 1;
                    bytes += h.original_size;
                }
                match rd.next_file() {
                    Ok(true) => {}
                    _ => break,
                }
            }
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = "解凍中".into();
        }
        let mut rd = match open() {
            Ok(r) => r,
            Err(m) => return self.note_error(m),
        };
        let mut held = HashMap::new();
        loop {
            if self.cancelled() {
                break;
            }
            let h = rd.header().clone();
            let name = lha_name(&h);
            let is_dir = h.is_directory();
            match self.entry_parts(&name) {
                Ok(None) => {}
                Ok(Some(p)) if p.is_empty() => {}
                Err(m) => self.item_fail(format!("{}: {}: {}", disp_path(archive), name, m)),
                // LHa for UNIX はシンボリックリンクを「名前|リンク先」のディレクトリ項目で表す
                Ok(Some(_)) if is_dir && name.contains('|') => {
                    self.item_fail(format!("{}: {}: シンボリックリンクは展開しません", disp_path(archive), name))
                }
                Ok(Some(parts)) if is_dir => {
                    if let Err(m) = self.ensure_dirs(dest, &parts, &mut held) {
                        self.note_error(m);
                    }
                }
                Ok(Some(parts)) => {
                    let dst = parts.iter().fold(dest.to_path_buf(), |p, c| p.join(c));
                    if !rd.is_decoder_supported() {
                        let method = String::from_utf8_lossy(&h.compression).to_string();
                        self.item_fail(format!("{}: 対応していない圧縮方式です（{}）", disp_path(&dst), method));
                    } else if let Err(m) = self.ensure_dirs(dest, &parts[..parts.len() - 1], &mut held) {
                        self.item_fail(m);
                    } else {
                        let info = FileInfo { size: h.original_size, modified: lha_mtime(&h) };
                        let mut fill = |w: &Worker, out: &mut File, base: u64| -> Result<(), CopyErr> {
                            w.pump(&mut rd, out, base).map_err(pump_err)?;
                            rd.crc_check().map(|_| ()).map_err(|_| CopyErr::Io(io::Error::other("CRC が一致しません（書庫が壊れています）")))
                        };
                        if let Flow::Abort = self.unpack_entry(archive, &dst, info, &mut fill) {
                            self.cancel.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
            match rd.next_file() {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    self.note_error(format!("{}: 以降の項目を読めません（書庫が壊れています）: {}", disp_path(archive), e));
                    break;
                }
            }
        }
    }

    /// tar / tar.gz を自前で展開する
    fn unpack_tar_native(&mut self, archive: &Path, dest: &Path, gz: bool) {
        // 集計（gzip は全体を一度伸長することになるが、ファイル数と合計を先に出す）
        let (mut files, mut bytes) = (0u64, 0u64);
        if let Ok(mut ta) = open_tar(archive, gz) {
            // gzip は CRC で中身の正しさが分かるので、集計中に壊れていると分かれば何も置かずにやめる
            // （壊れたメンバーの中身で既存のファイルを置き換えない）
            let broken = |w: &mut Self, e: io::Error| w.note_error(format!("{}: 書庫が壊れているため解凍しません: {}", disp_path(archive), e));
            let mut intact = true;
            match ta.entries() {
                Err(e) if gz => return broken(self, e),
                Err(_) => {}
                Ok(entries) => for e in entries {
                    if self.cancelled() {
                        return;
                    }
                    let e = match e {
                        Ok(e) => e,
                        Err(e) if gz => return broken(self, e),
                        Err(_) => {
                            intact = false;
                            break;
                        }
                    };
                    let chosen = self.sel.is_none() || matches!(self.entry_parts(&tar_name(&e)), Ok(Some(p)) if !p.is_empty());
                    if tar_kind(&e) == TarKind::File && chosen {
                        files += 1;
                        bytes += e.size();
                    }
                }
            }
            // gzip は末尾の CRC・長さまで読んで初めて壊れているか分かるので、展開を始める前に確かめる
            if gz && intact {
                if let Err(e) = tar_drain_rest(ta) {
                    return broken(self, e);
                }
            }
        }
        {
            let mut p = self.p();
            p.total_files = files;
            p.total_bytes = bytes;
            p.phase = "解凍中".into();
        }
        let mut ta = match open_tar(archive, gz) {
            Ok(t) => t,
            Err(m) => return self.note_error(m),
        };
        let entries = match ta.entries() {
            Ok(e) => e,
            Err(e) => return self.note_error(format!("{}: tar として読めません: {}", disp_path(archive), e)),
        };
        let mut held = HashMap::new();
        for e in entries {
            if self.cancelled() {
                break;
            }
            let mut e = match e {
                Ok(e) => e,
                Err(e) => {
                    self.note_error(format!("{}: 以降の項目を読めません（書庫が壊れています）: {}", disp_path(archive), e));
                    break;
                }
            };
            let kind = tar_kind(&e);
            if kind == TarKind::Meta {
                continue;
            }
            let name = tar_name(&e);
            let parts = match self.entry_parts(&name) {
                Ok(None) => continue,
                Ok(Some(p)) if p.is_empty() => continue,
                Ok(Some(p)) => p,
                Err(m) => {
                    self.item_fail(format!("{}: {}: {}", disp_path(archive), name, m));
                    continue;
                }
            };
            let dst = parts.iter().fold(dest.to_path_buf(), |p, c| p.join(c));
            match kind {
                TarKind::Dir => {
                    if let Err(m) = self.ensure_dirs(dest, &parts, &mut held) {
                        self.note_error(m);
                    }
                }
                TarKind::Link => self.item_fail(format!("{}: リンクは展開しません", disp_path(&dst))),
                TarKind::Special => self.item_fail(format!("{}: 特殊ファイル（FIFO・デバイスなど）は展開しません", disp_path(&dst))),
                TarKind::Meta => {}
                TarKind::File => {
                    if let Err(m) = self.ensure_dirs(dest, &parts[..parts.len() - 1], &mut held) {
                        self.item_fail(m);
                        continue;
                    }
                    let info = FileInfo { size: e.size(), modified: tar_mtime(&e) };
                    let size = info.size;
                    let mut fill = |w: &Worker, out: &mut File, base: u64| -> Result<(), CopyErr> {
                        let n = w.pump(&mut e, out, base).map_err(pump_err)?;
                        if n < size {
                            return Err(CopyErr::Io(io::Error::other("書庫が途中で終わっています")));
                        }
                        Ok(())
                    };
                    if let Flow::Abort = self.unpack_entry(archive, &dst, info, &mut fill) {
                        self.cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
    }

    /// tar.exe で作業フォルダへ展開し、中身を移動で配置する
    fn unpack_tar(&mut self, archive: &Path, dest: &Path) {
        let exe = tar_exe();
        if !exe.exists() {
            return self.note_error(format!("{} が見つからないため、この形式は解凍できません", disp_path(&exe)));
        }
        let input = match File::open(archive) {
            Ok(f) => f,
            Err(e) => return self.note_error(format!("{}: {}", disp_path(archive), err_text(&e))),
        };
        let size = input.metadata().map(|m| m.len()).unwrap_or(0);
        {
            let mut p = self.p();
            p.phase = "展開中".into();
            p.current = disp_path(archive);
            p.cur_size = size;
        }
        // 解凍先の中に作業フォルダを作る（同じボリュームなので配置は名前変更で済む）
        let mut work = None;
        for _ in 0..16 {
            let w = dest.join(temp_name("dir"));
            match std::fs::create_dir(&w) {
                Ok(()) => {
                    work = Some(w);
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return self.note_error(format!("{}: 作業フォルダを作成できません: {}", disp_path(dest), err_text(&e))),
            }
        }
        let Some(work) = work else {
            return self.note_error(format!("{}: 作業フォルダを作成できません", disp_path(dest)));
        };
        // 書庫は標準入力（ファイルのハンドルなのでシーク可）、展開先はカレントディレクトリで渡す。
        // コマンドライン引数にパスを書かないので、ANSI に無い文字を含むパスでも化けない。
        // 作業フォルダも保持する（展開・配置の間に差し替えられないように）。削除の前に手放す
        let work_held = match self.prepare_dir(&work) {
            Ok((h, _)) => h,
            Err(m) => {
                self.note_error(m);
                if let Err(e) = remove_tree_own(&work) {
                    self.note_error(format!("{}: 作業フォルダを削除できません: {}", disp_path(&work), err_text(&e)));
                }
                return;
            }
        };
        let ok = self.run_tar(&exe, input, &work, archive);
        if ok && !self.cancelled() {
            let (mut files, mut bytes) = (0u64, 0u64);
            self.count_tree(&work, &mut files, &mut bytes);
            {
                let mut p = self.p();
                p.total_files = files;
                p.total_bytes = bytes;
                p.phase = "解凍中".into();
            }
            if let Some((names, _)) = self.list_dir(&work) {
                for n in names {
                    if let Flow::Abort = self.move_item(&work.join(&n), &dest.join(&n)) {
                        self.cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }
        }
        // 結果の表示から作業フォルダの名前を消す（スキップした項目などは解凍先のパスで示す）
        {
            let w = disp_path(&work);
            let d = disp_path(dest);
            let mut g = self.p();
            let Progress { errors, skipped_items, .. } = &mut *g;
            errors.retain(|m| !(m.starts_with(&w) && m.contains("移動元ディレクトリ")));
            for m in errors.iter_mut().chain(skipped_items.iter_mut()) {
                if m.contains(&w) {
                    *m = m.replace(&w, &d);
                }
            }
        }
        drop(work_held);
        if let Err(e) = remove_tree_own(&work) {
            self.note_error(format!("{}: 作業フォルダを削除できません: {}", disp_path(&work), err_text(&e)));
        }
    }

    /// tar.exe を実行する。成功したら true。中断されたら tar を止める。
    fn run_tar(&self, exe: &Path, input: File, work: &Path, archive: &Path) -> bool {
        let mut child = match Command::new(exe)
            .arg("-xf")
            .arg("-")
            .current_dir(PathBuf::from(disp_path(work)))
            .stdin(Stdio::from(input))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                self.note_error(format!("{}: tar.exe を起動できません: {}", disp_path(archive), err_text(&e)));
                return false;
            }
        };
        let mut stderr = child.stderr.take();
        let reader = std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(s) = stderr.as_mut() {
                let _ = s.read_to_end(&mut v);
            }
            v
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break Some(st),
                Ok(None) => {
                    if self.cancelled() {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(e) => {
                    self.note_error(format!("{}: {}", disp_path(archive), err_text(&e)));
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let msg = decode_console(&reader.join().unwrap_or_default());
        match status {
            Some(st) if st.success() => true,
            Some(_) => {
                // 途中で失敗した場合、展開済みのファイルも壊れている可能性があるので配置しない
                let lines: Vec<&str> = msg.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                self.note_error(format!("{}: 解凍できませんでした（何も配置していません）", disp_path(archive)));
                for l in lines.iter().take(20) {
                    self.note_error(format!("  {}", l.strip_prefix("tar.exe: ").unwrap_or(l)));
                }
                if lines.len() > 20 {
                    self.note_error(format!("  ほか {} 件", lines.len() - 20));
                }
                false
            }
            None => false,
        }
    }
}

/// 自分で作った作業フォルダを中身ごと削除する（リンクは辿らない。読み取り専用でも削除）
fn remove_tree_own(p: &Path) -> io::Result<()> {
    let md = match probe(p)? {
        Some(m) => m,
        None => return Ok(()),
    };
    match kind_of(&md) {
        Kind::Dir => {
            for e in std::fs::read_dir(p)? {
                remove_tree_own(&e?.path())?;
            }
            let _ = clear_readonly(p);
            std::fs::remove_dir(p)
        }
        Kind::DirLink => std::fs::remove_dir(p),
        Kind::File | Kind::FileLink => remove_own(p),
    }
}
