//! fdmodoki — WinFD 風キーボード操作ファイラ
// テストの exe は端末に経過を出せるようコンソールのままにする
#![cfg_attr(not(test), windows_subsystem = "windows")]

/// テストから端末へ出す説明。テストは並んで動き、出す順が入り混じるので、どのテストのものか名前を付ける
/// （テストを動かすスレッドの名前がテストの名前）。
/// eprintln! は部分ごとに書き出し、その間に他のテストの出力が割り込むので、1 行を作ってから一度に書き出す
#[cfg(test)]
macro_rules! test_note {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let line = format!("[{}] {}\n", std::thread::current().name().unwrap_or("?"), format_args!($($arg)*));
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }};
}

mod app;
mod background;
mod config;
mod extcmd;
mod fsutil;
mod grid;
mod lineedit;
mod media;
mod ops;
mod picture;
mod viewer;

use std::cell::RefCell;
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::Ime::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use app::{App, Outcome};
use fsutil::wz;
use grid::{Grid, PALETTE};

const TIMER_JOB: usize = 1;
/// 右上の時計（毎秒確かめ、表示が変わったときだけ描き直す）
const TIMER_CLOCK: usize = 2;
/// $K で起動したプログラムが前に出てきたら、fdmodoki を前に戻す
const TIMER_FRONT: usize = 3;

struct Renderer {
    font: HFONT,
    logfont: LOGFONTW,
    cell_w: i32,
    cell_h: i32,
    ascent: i32,
    dpi: u32,
    /// 計測用 DC
    mdc: HDC,
}

struct State {
    app: App,
    grid: Grid,
    r: Renderer,
    ime_on: bool,
    title: String,
    /// 読み込んだ背景画像（パス, 輝度, 読めたもの）。読めなかったときも覚えて、毎回読み直さない
    bg: Option<(String, u32, Option<background::Background>)>,
}

/// 設定に合わせて背景画像を読み直す（パスか輝度が変わったときだけ）。読めなければステータス行に知らせる
fn sync_background(st: &mut State) {
    let path = st.app.cfg.bg_image.trim().to_string();
    let bright = st.app.cfg.bg_brightness;
    if path.is_empty() {
        st.bg = None;
        return;
    }
    if matches!(&st.bg, Some((p, b, _)) if *p == path && *b == bright) {
        return;
    }
    let loaded = match background::Background::load(Path::new(&path), bright) {
        Ok(b) => Some(b),
        Err(e) => {
            st.app.set_error(format!("背景画像 {} を読めません: {}", path, e));
            None
        }
    };
    st.bg = Some((path, bright, loaded));
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static EAT_SYSCHAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Alt を外部コマンドのメニューに使った（離したときにウィンドウのメニューへ移らないようにする）
    static ALT_USED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FRONT: RefCell<Option<Front>> = const { RefCell::new(None) };
}

/// $K で起動したプログラム。ウィンドウは起動してしばらく後に出るので、その間だけ見張る
struct Front {
    prog: String,
    /// 起動したプロセス（$TA・$M なら全部）と、見つけたその子孫
    roots: Vec<Root>,
    until: std::time::Instant,
}

/// 起動したプロセス。ハンドルを持っている間は、終わっても同じ PID が使い回されない
struct Root {
    pid: u32,
    start: u64,
    handle: std::os::windows::io::OwnedHandle,
}
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(f)))
}

fn rgb(c: u32) -> COLORREF {
    ((c >> 16) & 0xFF) | (c & 0xFF00) | ((c & 0xFF) << 16)
}

// ---------------------------------------------------------------- helpers

pub fn clipboard_text() -> Option<String> {
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return None;
        }
        let mut out = None;
        let h = GetClipboardData(13 /* CF_UNICODETEXT */);
        if !h.is_null() {
            let p = GlobalLock(h as _) as *const u16;
            if !p.is_null() {
                let mut len = 0;
                while *p.add(len) != 0 {
                    len += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)));
                GlobalUnlock(h as _);
            }
        }
        CloseClipboard();
        out
    }
}

pub fn shell_execute(hwnd: isize, verb: Option<&str>, file: &str, params: Option<&str>, dir: &Path) -> Result<(), String> {
    shell_execute_show(hwnd, verb, file, params, dir, SW_SHOWNORMAL)
}

fn shell_execute_show(hwnd: isize, verb: Option<&str>, file: &str, params: Option<&str>, dir: &Path, show: SHOW_WINDOW_CMD) -> Result<(), String> {
    let v = verb.map(wz);
    let f = wz(file);
    let p = params.map(wz);
    let d = wz(&fsutil::disp_path(dir));
    let r = unsafe {
        ShellExecuteW(
            hwnd as HWND,
            v.as_ref().map(|x| x.as_ptr()).unwrap_or(null()),
            f.as_ptr(),
            p.as_ref().map(|x| x.as_ptr()).unwrap_or(null()),
            d.as_ptr(),
            show,
        )
    } as isize;
    shell_result(r)
}

/// ShellExecute の結果（32 より大きければ成功）
fn shell_result(r: isize) -> Result<(), String> {
    if r > 32 {
        Ok(())
    } else {
        Err(match r {
            2 | 3 => "ファイルが見つかりません".into(),
            5 => "アクセスが拒否されました".into(),
            31 => "関連付けられたアプリケーションがありません".into(),
            _ => format!("実行できません (code {})", r),
        })
    }
}
/// 外部コマンドを起動する。keep なら起動後も fdmodoki を前に出しておく
pub fn run_external(hwnd: isize, prog: &str, args: &str, dir: &Path, keep: bool) -> Result<(), String> {
    let before = FRONT.with(|f| f.borrow_mut().take());
    if !keep {
        return shell_execute_show(hwnd, None, prog, Some(args).filter(|a| !a.is_empty()), dir, SW_SHOWNORMAL);
    }
    let root = shell_execute_process(hwnd, prog, args, dir, SW_SHOWNOACTIVATE)?;
    switch_keys(); // 起動する前に押されたものは数えない
    // $TA・$M で続けて起動するときは、前に起動したものも見張る
    let mut roots = before.map_or(Vec::new(), |b| b.roots);
    roots.extend(root);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    FRONT.with(|f| *f.borrow_mut() = Some(Front { prog: prog.to_string(), roots, until }));
    unsafe {
        SetForegroundWindow(hwnd as HWND);
        SetTimer(hwnd as HWND, TIMER_FRONT, 30, None);
    }
    Ok(())
}

/// 起動して、そのプロセスを返す（すでに動いているものに渡されて、新しいプロセスができなければ None）
fn shell_execute_process(hwnd: isize, prog: &str, args: &str, dir: &Path, show: SHOW_WINDOW_CMD) -> Result<Option<Root>, String> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Threading::GetProcessId;
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let (f, p, d) = (wz(prog), wz(args), wz(&fsutil::disp_path(dir)));
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        info.hwnd = hwnd as HWND;
        info.lpFile = f.as_ptr();
        info.lpParameters = p.as_ptr();
        info.lpDirectory = d.as_ptr();
        info.nShow = show;
        if ShellExecuteExW(&mut info) == 0 {
            shell_result((info.hInstApp as isize).min(32))?;
        }
        if info.hProcess.is_null() {
            return Ok(None);
        }
        let handle = std::os::windows::io::OwnedHandle::from_raw_handle(info.hProcess as _);
        Ok(start_time(info.hProcess).map(|start| Root { pid: GetProcessId(info.hProcess), start, handle }))
    }
}
/// プロセスが始まった時刻
fn start_time(h: HANDLE) -> Option<u64> {
    unsafe {
        let mut t: [FILETIME; 4] = std::mem::zeroed();
        let [start, exit, kernel, user] = &mut t;
        let ok = windows_sys::Win32::System::Threading::GetProcessTimes(h, start, exit, kernel, user) != 0;
        ok.then_some((start.dwHighDateTime as u64) << 32 | start.dwLowDateTime as u64)
    }
}
/// $K で起動したプログラムが前に出ていたら、fdmodoki を前に戻す。見張り終えたら false
fn keep_front(hwnd: HWND) -> bool {
    use std::time::{Duration, Instant};
    // マウスか Alt+Tab・Win で切り替えたのなら戻さない（前に調べたときから後に押されたものも分かる）
    let switched = switch_keys();
    FRONT.with(|f| {
        let mut f = f.borrow_mut();
        let Some(w) = f.as_mut().filter(|w| Instant::now() < w.until) else { return false };
        w.find_children();
        let fg = unsafe { GetForegroundWindow() };
        let mut pid = 0;
        let tid = unsafe { GetWindowThreadProcessId(fg, &mut pid) };
        if fg.is_null() || pid == std::process::id() {
            return true;
        }
        if switched || !started_by(pid, w) {
            return false;
        }
        // 続けて何度か前に出るプログラムもあるので、もう少しだけ見張る
        w.until = w.until.min(Instant::now() + Duration::from_secs(2));
        drop(f);
        unsafe {
            SetForegroundWindow(hwnd);
            if GetForegroundWindow() == fg && IsHungAppWindow(fg) == 0 {
                // Windows に断られたときは、前にあるウィンドウと入力をつないでから
                use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
                let me = GetCurrentThreadId();
                if AttachThreadInput(me, tid, 1) != 0 {
                    SetForegroundWindow(hwnd);
                    AttachThreadInput(me, tid, 0);
                }
            }
        }
        true
    })
}

/// ウィンドウを切り替えるのに使うものが、押されているか前に調べてから後に押されたか
fn switch_keys() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_TAB, VK_LWIN, VK_RWIN].iter().fold(false, |p, &k| p | (unsafe { GetAsyncKeyState(k as i32) } != 0))
}

impl Front {
    /// 起動したプロセスの子孫を覚える。間のプロセスが終わると親子関係をたどれなくなるので、見張っている間ずっと調べておく
    fn find_children(&mut self) {
        if self.roots.is_empty() {
            return;
        }
        let parents = parent_pids();
        // 増えなくなるまで（子の子も見つける）
        loop {
            let known = self.roots.len();
            for (&pid, parent) in &parents {
                let Some(born) = self.roots.iter().find(|r| r.pid == *parent).map(|r| r.start) else { continue };
                if self.roots.iter().any(|r| r.pid == pid) {
                    continue;
                }
                // 前に同じ PID だった別のプロセスの子は、親より古い
                self.roots.extend(open_process(pid).filter(|p| p.start >= born));
            }
            if self.roots.len() == known {
                return;
            }
        }
    }
}

/// 起動したプロセスかその子孫か、同じプログラムか（すでに動いていたものが代わりに前に出ることもある）
fn started_by(pid: u32, w: &Front) -> bool {
    // cmd は別のことに使われているものもあるので、同じプログラムというだけでは対象にしない
    w.roots.iter().any(|r| r.pid == pid)
        || open_process(pid).is_some_and(|p| {
            let image = image_path(&p).to_lowercase();
            image == w.prog.to_lowercase() && !image.ends_with("\\cmd.exe")
        })
}

fn open_process(pid: u32) -> Option<Root> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::System::Threading::*;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let handle = std::os::windows::io::OwnedHandle::from_raw_handle(h as _);
        start_time(h).map(|start| Root { pid, start, handle })
    }
}

/// 実行ファイルのパス
fn image_path(p: &Root) -> String {
    use std::os::windows::io::AsRawHandle;
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    let ok = unsafe { windows_sys::Win32::System::Threading::QueryFullProcessImageNameW(p.handle.as_raw_handle() as _, 0, buf.as_mut_ptr(), &mut n) } != 0;
    if ok { String::from_utf16_lossy(&buf[..n as usize]) } else { String::new() }
}
/// 動いているプロセスの PID → 親の PID
fn parent_pids() -> std::collections::HashMap<u32, u32> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let mut map = std::collections::HashMap::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return map;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e);
        while more != 0 {
            map.insert(e.th32ProcessID, e.th32ParentProcessID);
            more = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
    }
    map
}
/// ファイルに入っている小さいアイコン（無ければ 0）
pub fn file_icon(p: &Path) -> isize {
    let w = wz(&fsutil::disp_path(p));
    let mut h: HICON = null_mut();
    unsafe { windows_sys::Win32::UI::Shell::ExtractIconExW(w.as_ptr(), 0, null_mut(), &mut h, 1) };
    h as isize
}

/// クリップボードへ文字列を設定する
pub fn set_clipboard_text(s: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GMEM_MOVEABLE};
    let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if OpenClipboard(null_mut()) == 0 {
            return Err("クリップボードを開けません".into());
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2);
        let mut ok = false;
        if !h.is_null() {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                GlobalUnlock(h);
                ok = !SetClipboardData(13 /* CF_UNICODETEXT */, h as HANDLE).is_null();
            }
            if !ok {
                GlobalFree(h);
            }
        }
        CloseClipboard();
        if ok { Ok(()) } else { Err("クリップボードに設定できません".into()) }
    }
}

/// Windows 標準のプロパティを開く
pub fn shell_properties(hwnd: isize, file: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW};
    let verb = wz("properties");
    let f = wz(file);
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST;
        info.hwnd = hwnd as HWND;
        info.lpVerb = verb.as_ptr();
        info.lpFile = f.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        if ShellExecuteExW(&mut info) == 0 {
            return Err(format!("プロパティを開けません: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

pub fn start_timer(hwnd: isize) {
    unsafe { SetTimer(hwnd as HWND, TIMER_JOB, 100, None) };
}

// ---------------------------------------------------------------- renderer

impl Renderer {
    fn new(face: &str, size_px: i32, dpi: u32) -> Renderer {
        let mdc = unsafe { CreateCompatibleDC(null_mut()) };
        let mut r = Renderer { font: null_mut(), logfont: unsafe { std::mem::zeroed() }, cell_w: 8, cell_h: 16, ascent: 12, dpi, mdc };
        r.set_font(face, size_px);
        r
    }

    fn set_font(&mut self, face: &str, size_px: i32) {
        unsafe {
            let h = -(size_px * self.dpi as i32 / 96).max(6);
            let mut chosen = None;
            let norm = |s: &str| -> String {
                use unicode_normalization::UnicodeNormalization;
                s.nfkc().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase()
            };
            for name in [face, "BIZ UDゴシック", "BIZ UDGothic", "ＭＳ ゴシック", "MS Gothic", "Consolas"] {
                let mut lf: LOGFONTW = std::mem::zeroed();
                lf.lfHeight = h;
                lf.lfWeight = 400;
                lf.lfCharSet = 1; // DEFAULT_CHARSET
                lf.lfQuality = 5; // CLEARTYPE_QUALITY
                lf.lfPitchAndFamily = 1 | (3 << 4); // FIXED_PITCH | FF_MODERN
                let w: Vec<u16> = name.encode_utf16().take(31).collect();
                lf.lfFaceName[..w.len()].copy_from_slice(&w);
                let f = CreateFontIndirectW(&lf);
                let old = SelectObject(self.mdc, f);
                let mut buf = [0u16; 64];
                let n = GetTextFaceW(self.mdc, 64, buf.as_mut_ptr());
                SelectObject(self.mdc, old);
                // 戻り値の長さは終端の NUL を含む（付いたままだと設定のフォント名と一致しない）
                let got = String::from_utf16_lossy(&buf[..(n - 1).max(0) as usize]);
                let alias = |a: &str, b: &str| {
                    let (a, b) = (norm(a), norm(b));
                    a == b
                        || (a.contains("bizud") && b.contains("bizud") && a.contains("p") == b.contains("p"))
                        || (a.starts_with("ms") && b.starts_with("ms") && (a.contains("gothic") || a.contains("ゴシック")) && (b.contains("gothic") || b.contains("ゴシック")) && a.contains("msp") == b.contains("msp"))
                };
                if alias(&got, name) {
                    chosen = Some((f, lf));
                    break;
                }
                DeleteObject(f);
            }
            let (f, lf) = chosen.unwrap_or_else(|| {
                let mut lf: LOGFONTW = std::mem::zeroed();
                lf.lfHeight = h;
                lf.lfPitchAndFamily = 1;
                (CreateFontIndirectW(&lf), lf)
            });
            if !self.font.is_null() {
                DeleteObject(self.font);
            }
            self.font = f;
            self.logfont = lf;
            SelectObject(self.mdc, f);
            let mut tm: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(self.mdc, &mut tm);
            let mut sz: SIZE = std::mem::zeroed();
            let m: Vec<u16> = "M".encode_utf16().collect();
            GetTextExtentPoint32W(self.mdc, m.as_ptr(), 1, &mut sz);
            self.cell_w = sz.cx.max(1);
            self.cell_h = tm.tmHeight.max(1);
            self.ascent = tm.tmAscent;
            // 半角か全角かの判定に実フォントの字形幅を使う
            let mdc = self.mdc as usize;
            let cw = self.cell_w;
            grid::set_measurer(Box::new(move |ch: char| {
                let mut b = [0u16; 2];
                let s = ch.encode_utf16(&mut b);
                let mut sz: SIZE = std::mem::zeroed();
                GetTextExtentPoint32W(mdc as HDC, s.as_ptr(), s.len() as i32, &mut sz);
                if sz.cx * 2 > cw * 3 { 2 } else { 1 }
            }));
        }
    }

    fn paint(&self, hdc: HDC, g: &Grid, client: &RECT, bg_image: Option<(&background::Background, background::Mode)>) {
        unsafe {
            let w = client.right - client.left;
            let h = client.bottom - client.top;
            let mem = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, w.max(1), h.max(1));
            let oldb = SelectObject(mem, bmp);
            let oldf = SelectObject(mem, self.font);
            // 背景
            let bg = CreateSolidBrush(rgb(PALETTE[0].1));
            FillRect(mem, client, bg);
            DeleteObject(bg);
            // 背景画像（画像ビューアでは出さない）。背景が黒の文字は透過で重ねる
            let bg_image = bg_image.filter(|_| g.picture.is_none() && w > 0 && h > 0);
            if let Some((b, mode)) = bg_image {
                let bits = b.render(w as u32, h as u32, mode);
                let mut bi: BITMAPINFO = std::mem::zeroed();
                bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
                bi.bmiHeader.biWidth = w;
                bi.bmiHeader.biHeight = -h;
                bi.bmiHeader.biPlanes = 1;
                bi.bmiHeader.biBitCount = 32;
                SetDIBitsToDevice(mem, 0, 0, w as u32, h as u32, 0, 0, 0, h as u32, bits.as_ptr() as *const _, &bi, DIB_RGB_COLORS);
            }
            SetBkMode(mem, OPAQUE as _);

            let mut text: Vec<u16> = Vec::with_capacity(g.cols * 2);
            let mut dx: Vec<i32> = Vec::with_capacity(g.cols * 2);
            let mut boxes: Vec<(usize, usize, char, u8)> = Vec::new();
            for y in 0..g.rows {
                let mut x = 0;
                while x < g.cols {
                    let a = g.cells[y * g.cols + x].attr;
                    let start = x;
                    text.clear();
                    dx.clear();
                    let mut single: Vec<(usize, char, usize)> = Vec::new();
                    while x < g.cols && g.cells[y * g.cols + x].attr == a {
                        let c = g.cells[y * g.cols + x];
                        if c.cont {
                            x += 1;
                            continue;
                        }
                        let wcells = if x + 1 < g.cols && g.cells[y * g.cols + x + 1].cont { 2 } else { 1 };
                        if grid::is_box_char(c.ch) {
                            boxes.push((x, y, c.ch, a));
                            text.push(b' ' as u16);
                            dx.push(self.cell_w);
                        } else if (c.ch as u32) > 0xFFFF {
                            // サロゲートペアは個別描画
                            single.push((x, c.ch, wcells));
                            for _ in 0..wcells {
                                text.push(b' ' as u16);
                                dx.push(self.cell_w);
                            }
                        } else {
                            text.push(c.ch as u16);
                            dx.push(self.cell_w * wcells as i32);
                        }
                        x += wcells;
                    }
                    let (fg, bgc) = grid::color(a);
                    SetTextColor(mem, rgb(fg));
                    SetBkColor(mem, rgb(bgc));
                    // 右端の桁と最下行は、1 文字に満たない余りまで同じ背景で塗る（最大化などで余りが出る）
                    let rc = RECT {
                        left: start as i32 * self.cell_w,
                        top: y as i32 * self.cell_h,
                        right: if x >= g.cols { w.max(x as i32 * self.cell_w) } else { x as i32 * self.cell_w },
                        bottom: if y + 1 == g.rows { h.max((y as i32 + 1) * self.cell_h) } else { (y as i32 + 1) * self.cell_h },
                    };
                    if bg_image.is_some() && bgc == PALETTE[0].1 {
                        SetBkMode(mem, TRANSPARENT as _);
                        ExtTextOutW(mem, rc.left, rc.top, ETO_CLIPPED, &rc, text.as_ptr(), text.len() as u32, dx.as_ptr());
                        SetBkMode(mem, OPAQUE as _);
                    } else {
                        ExtTextOutW(mem, rc.left, rc.top, ETO_OPAQUE | ETO_CLIPPED, &rc, text.as_ptr(), text.len() as u32, dx.as_ptr());
                    }
                    for (sx, ch, wc) in single {
                        let mut b = [0u16; 2];
                        let s = ch.encode_utf16(&mut b);
                        let rc = RECT {
                            left: sx as i32 * self.cell_w,
                            top: y as i32 * self.cell_h,
                            right: (sx + wc) as i32 * self.cell_w,
                            bottom: (y as i32 + 1) * self.cell_h,
                        };
                        SetBkMode(mem, TRANSPARENT as _);
                        ExtTextOutW(mem, rc.left, rc.top, ETO_CLIPPED, &rc, s.as_ptr(), s.len() as u32, null());
                        SetBkMode(mem, OPAQUE as _);
                    }
                }
            }
            // 罫線は線で描く（フォントの全角/半角に左右されない）
            for (x, y, ch, a) in boxes {
                self.draw_box(mem, x, y, ch, rgb(grid::color(a).0));
            }
            if let Some(pa) = &g.picture {
                self.draw_picture(mem, pa);
            }
            for &(x, y, icon) in &g.icons {
                // 2 文字分の幅と行の高さに収まる正方形で、真ん中に
                let d = self.cell_h.min(self.cell_w * 2);
                let l = x as i32 * self.cell_w + (self.cell_w * 2 - d) / 2;
                let t = y as i32 * self.cell_h + (self.cell_h - d) / 2;
                DrawIconEx(mem, l, t, icon as HICON, d, d, 0, null_mut(), DI_NORMAL);
            }
            // キャレット
            if let Some((cx, cy)) = g.caret {
                let r = RECT {
                    left: cx as i32 * self.cell_w,
                    top: cy as i32 * self.cell_h + self.cell_h - (self.cell_h / 6).max(2),
                    right: cx as i32 * self.cell_w + self.cell_w,
                    bottom: (cy as i32 + 1) * self.cell_h,
                };
                let br = CreateSolidBrush(rgb(0x0000C0));
                FillRect(mem, &r, br);
                DeleteObject(br);
            }
            BitBlt(hdc, 0, 0, w, h, mem, 0, 0, SRCCOPY);
            SelectObject(mem, oldf);
            SelectObject(mem, oldb);
            DeleteObject(bmp);
            DeleteDC(mem);
        }
    }

    /// 画像を領域に描く。縮小は自前の面積平均、拡大（とドットの縦横比）は最近傍でドットを崩さない
    unsafe fn draw_picture(&self, dc: HDC, pa: &grid::PicArea) {
        let pic = &pa.pic;
        let (al, at) = (pa.x as i32 * self.cell_w, pa.y as i32 * self.cell_h);
        let (aw, ah) = (pa.w as i32 * self.cell_w, pa.h as i32 * self.cell_h);
        if aw <= 0 || ah <= 0 {
            return;
        }
        let (dw, dh) = picture::fit_size(pic.w, pic.h, pic.aspect, aw, ah, pa.actual, pa.enlarge);
        let place = |d: i32, a: i32, pan: f32| if d <= a { (a - d) / 2 } else { -(((d - a) as f32 * pan.clamp(0.0, 1.0)).round() as i32) };
        let dl = al + place(dw, aw, pa.pan.0);
        let dt = at + place(dh, ah, pa.pan.1);
        let (sw, sh, bits) = pic.scaled(dw as u32, dh as u32);
        let mut bi: BITMAPINFO = std::mem::zeroed();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = sw as i32;
        bi.bmiHeader.biHeight = -(sh as i32);
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        let saved = SaveDC(dc);
        IntersectClipRect(dc, al, at, al + aw, at + ah);
        SetStretchBltMode(dc, COLORONCOLOR);
        StretchDIBits(dc, dl, dt, dw, dh, 0, 0, sw as i32, sh as i32, bits.as_ptr() as *const _, &bi, DIB_RGB_COLORS, SRCCOPY);
        RestoreDC(dc, saved);
    }

    unsafe fn draw_box(&self, dc: HDC, x: usize, y: usize, ch: char, color: COLORREF) {
        let l = x as i32 * self.cell_w;
        let t = y as i32 * self.cell_h;
        let r = l + self.cell_w;
        let b = t + self.cell_h;
        let cx = l + self.cell_w / 2;
        let cy = t + self.cell_h / 2;
        let th = (self.cell_h / 16).max(1);
        let br = CreateSolidBrush(color);
        let (left, right, up, down) = match ch {
            '─' => (true, true, false, false),
            '│' => (false, false, true, true),
            '┌' => (false, true, false, true),
            '┐' => (true, false, false, true),
            '└' => (false, true, true, false),
            '┘' => (true, false, true, false),
            '├' => (false, true, true, true),
            '┤' => (true, false, true, true),
            '┬' => (true, true, false, true),
            '┴' => (true, true, true, false),
            _ => (true, true, true, true),
        };
        let fill = |rc: RECT| {
            FillRect(dc, &rc, br);
        };
        if left {
            fill(RECT { left: l, top: cy, right: cx + th, bottom: cy + th });
        }
        if right {
            fill(RECT { left: cx, top: cy, right: r, bottom: cy + th });
        }
        if up {
            fill(RECT { left: cx, top: t, right: cx + th, bottom: cy + th });
        }
        if down {
            fill(RECT { left: cx, top: cy, right: cx + th, bottom: b });
        }
        DeleteObject(br);
    }
}

// ---------------------------------------------------------------- window

fn grid_size(hwnd: HWND, r: &Renderer) -> (usize, usize) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    (((rc.right - rc.left) / r.cell_w).max(1) as usize, ((rc.bottom - rc.top) / r.cell_h).max(1) as usize)
}

fn invalidate(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
}

fn update_ime(hwnd: HWND, st: &mut State) {
    let want = st.app.wants_ime();
    unsafe {
        if want != st.ime_on {
            // 通常操作中は IME を無効にし、英字キーをコマンドとして受け取る
            if want {
                ImmAssociateContextEx(hwnd, null_mut(), IACE_DEFAULT);
            } else {
                ImmAssociateContextEx(hwnd, null_mut(), 0);
            }
            st.ime_on = want;
        }
        if want {
            if let Some((cx, cy)) = st.grid.caret {
                let himc = ImmGetContext(hwnd);
                if !himc.is_null() {
                    let cf = COMPOSITIONFORM {
                        dwStyle: CFS_POINT,
                        ptCurrentPos: POINT { x: cx as i32 * st.r.cell_w, y: cy as i32 * st.r.cell_h },
                        rcArea: std::mem::zeroed(),
                    };
                    ImmSetCompositionWindow(himc, &cf);
                    ImmSetCompositionFontW(himc, &st.r.logfont);
                    ImmReleaseContext(hwnd, himc);
                }
            }
        }
    }
}

fn after_input(hwnd: HWND, out: Outcome) {
    if let Outcome::Quit = out {
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    }
    invalidate(hwnd);
}

fn change_font_size(hwnd: HWND, delta: i32) {
    with_state(|st| {
        let size = (st.app.cfg.font_size + delta).clamp(8, 72);
        st.app.cfg.font_size = size;
        let face = st.app.cfg.font.clone();
        st.r.set_font(&face, size);
        let (c, r) = grid_size(hwnd, &st.r);
        st.grid.resize(c, r);
    });
    ensure_min_size(hwnd);
    invalidate(hwnd);
}

/// Shift の状態をファンクションキー欄に反映する（変わったときだけ描き直す）
fn sync_shift(hwnd: HWND, force: Option<bool>) {
    let down = force.unwrap_or_else(|| unsafe { GetKeyState(VK_SHIFT as i32) } < 0);
    let changed = with_state(|st| std::mem::replace(&mut st.app.shift_down, down) != down).unwrap_or(false);
    if changed {
        invalidate(hwnd);
    }
}

/// ファンクションキー欄が収まるウィンドウの幅（作業領域の幅まで）
/// ウィンドウの最小の大きさ：幅はファンクションキー欄が収まる幅、高さはいちばん高いダイアログが収まる行数。
/// どちらも画面（作業領域）より大きくはしない
fn min_window_size(hwnd: HWND, r: &Renderer) -> (i32, i32) {
    unsafe {
        let mut rc = RECT { left: 0, top: 0, right: app::FKEY_BAR_WIDTH as i32 * r.cell_w, bottom: app::MIN_ROWS as i32 * r.cell_h };
        AdjustWindowRectExForDpi(&mut rc, WS_OVERLAPPEDWINDOW, 0, 0, r.dpi);
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
        ((rc.right - rc.left).min(mi.rcWork.right - mi.rcWork.left), (rc.bottom - rc.top).min(mi.rcWork.bottom - mi.rcWork.top))
    }
}

/// 枠を除いた長さが cell の倍数になるように切り詰めた長さ（1 文字分は残す）
fn snap_len(len: i32, frame: i32, cell: i32) -> i32 {
    frame + ((len - frame) / cell).max(1) * cell
}

/// 枠のドラッグ中の大きさ rc を文字単位にそろえる。動かしている辺（edge は WM_SIZING の WMSZ_*）だけを動かす
fn snap_sizing(rc: &mut RECT, edge: u32, frame: (i32, i32), cell: (i32, i32)) {
    let w = snap_len(rc.right - rc.left, frame.0, cell.0);
    let h = snap_len(rc.bottom - rc.top, frame.1, cell.1);
    match edge {
        WMSZ_LEFT | WMSZ_TOPLEFT | WMSZ_BOTTOMLEFT => rc.left = rc.right - w,
        WMSZ_RIGHT | WMSZ_TOPRIGHT | WMSZ_BOTTOMRIGHT => rc.right = rc.left + w,
        _ => {}
    }
    match edge {
        WMSZ_TOP | WMSZ_TOPLEFT | WMSZ_TOPRIGHT => rc.top = rc.bottom - h,
        WMSZ_BOTTOM | WMSZ_BOTTOMLEFT | WMSZ_BOTTOMRIGHT => rc.bottom = rc.top + h,
        _ => {}
    }
}

/// 設定に書く 96 DPI での長さ。切り捨てると次の起動で 1 ピクセル縮んで 1 行減ることがあるので切り上げる
fn to_96(len: i32, dpi: u32) -> i32 {
    (len * 96 + dpi as i32 - 1) / dpi as i32
}

/// 文字を大きくしたなどで最小の大きさより小さくなっていれば広げる
fn ensure_min_size(hwnd: HWND) {
    let Some((mw, mh)) = with_state(|st| min_window_size(hwnd, &st.r)) else { return };
    unsafe {
        if IsZoomed(hwnd) != 0 || IsIconic(hwnd) != 0 {
            return;
        }
        let mut wr: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut wr);
        let (w, h) = (wr.right - wr.left, wr.bottom - wr.top);
        if w < mw || h < mh {
            SetWindowPos(hwnd, null_mut(), 0, 0, w.max(mw), h.max(mh), SWP_NOZORDER | SWP_NOMOVE | SWP_NOACTIVATE);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            with_state(|st| {
                let (c, r) = grid_size(hwnd, &st.r);
                if c != st.grid.cols || r != st.grid.rows {
                    st.grid.resize(c, r);
                }
                sync_background(st);
                st.app.draw(&mut st.grid);
                let mut rc: RECT = std::mem::zeroed();
                GetClientRect(hwnd, &mut rc);
                let bg = if st.app.cfg.bg_show { st.bg.as_ref().and_then(|b| b.2.as_ref()) } else { None };
                let bg = bg.map(|b| (b, background::Mode::from_str(&st.app.cfg.bg_mode)));
                st.r.paint(hdc, &st.grid, &rc, bg);
                update_ime(hwnd, st);
                let t = st.app.title();
                if t != st.title {
                    let w = wz(&t);
                    SetWindowTextW(hwnd, w.as_ptr());
                    st.title = t;
                }
            });
            EndPaint(hwnd, &ps);
            0
        }
        WM_ERASEBKGND => 1,
        WM_SIZE => {
            invalidate(hwnd);
            0
        }
        WM_SIZING => {
            // 半端な大きさにして端に何も表示できない余りが出ないように、文字単位で変える
            if let Some(cell) = with_state(|st| (st.r.cell_w, st.r.cell_h)) {
                let mut wr: RECT = std::mem::zeroed();
                let mut cr: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut wr);
                GetClientRect(hwnd, &mut cr);
                let frame = (wr.right - wr.left - cr.right, wr.bottom - wr.top - cr.bottom);
                snap_sizing(&mut *(lp as *mut RECT), wp as u32, frame, cell);
            }
            1
        }
        WM_KEYUP | WM_SYSKEYUP => {
            sync_shift(hwnd, None);
            if wp as u16 == VK_MENU && ALT_USED.with(|a| a.replace(false)) {
                return 0;
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_KILLFOCUS => {
            sync_shift(hwnd, Some(false));
            // Alt+Tab などでほかのウィンドウへ移ったら、外部コマンドのメニューは閉じる
            if with_state(|st| st.app.close_ext_menu()) == Some(true) {
                invalidate(hwnd);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_GETMINMAXINFO => {
            // ファンクションキー欄が収まる幅・ダイアログが収まる高さより小さくしない（画面より大きくはしない）
            if let Some((w, h)) = with_state(|st| min_window_size(hwnd, &st.r)) {
                let mmi = &mut *(lp as *mut MINMAXINFO);
                mmi.ptMinTrackSize.x = mmi.ptMinTrackSize.x.max(w);
                mmi.ptMinTrackSize.y = mmi.ptMinTrackSize.y.max(h);
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wp as u16;
            sync_shift(hwnd, None);
            // Shift / Ctrl を押しただけではコマンドにしない（ステータス行のメッセージも消さない）
            if matches!(vk, VK_SHIFT | VK_CONTROL) {
                return 0;
            }
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            let alt = msg == WM_SYSKEYDOWN && (lp >> 29) & 1 != 0;
            let repeat = (lp >> 30) & 1 != 0;
            // Alt: 外部コマンドのメニュー（押したままの繰り返しは無視）
            if vk == VK_MENU {
                if !repeat {
                    let used = !ctrl && with_state(|st| st.app.on_alt()) == Some(true);
                    ALT_USED.with(|a| a.set(used));
                    if used {
                        invalidate(hwnd);
                    }
                }
                return if ALT_USED.with(|a| a.get()) { 0 } else { DefWindowProcW(hwnd, msg, wp, lp) };
            }
            // Alt+英字: 外部コマンド。押し続けても 1 回だけ
            if alt && (0x41..=0x5A).contains(&vk) && ALT_USED.with(|a| a.get()) {
                EAT_SYSCHAR.with(|e| e.set(true));
                if !repeat {
                    with_state(|st| st.app.on_alt_letter(vk as u8 as char, shift));
                    invalidate(hwnd);
                }
                return 0;
            }
            // Alt との組み合わせは WinFD の割り当てがあるものだけ受け取る（Alt+F4 などは既定の動作）
            if msg == WM_SYSKEYDOWN
                && vk != VK_F10
                && !(alt && matches!(vk, VK_LEFT | VK_RIGHT | VK_RETURN | VK_F1 | VK_F2 | VK_F3 | VK_F5 | VK_F6))
            {
                // Alt+Space（システムメニュー）など
                if with_state(|st| st.app.close_ext_menu()) == Some(true) {
                    invalidate(hwnd);
                }
                return DefWindowProcW(hwnd, msg, wp, lp);
            }
            EAT_SYSCHAR.with(|e| e.set(msg == WM_SYSKEYDOWN));
            if ctrl && (vk == VK_OEM_PLUS || vk == VK_ADD) {
                change_font_size(hwnd, 1);
                return 0;
            }
            if ctrl && (vk == VK_OEM_MINUS || vk == VK_SUBTRACT) {
                change_font_size(hwnd, -1);
                return 0;
            }
            let out = with_state(|st| st.app.on_vk(vk, ctrl, shift, alt)).unwrap_or(Outcome::None);
            after_input(hwnd, out);
            0
        }
        // 受け取った Alt+キーの WM_SYSCHAR は捨てる（既定処理の警告音を防ぐ）
        WM_SYSCHAR if EAT_SYSCHAR.with(|e| e.replace(false)) => 0,
        WM_CHAR => {
            let code = wp as u32;
            // サロゲートペアは上位を保持して結合
            thread_local!(static HIGH: std::cell::Cell<u16> = const { std::cell::Cell::new(0) });
            let ch = if (0xD800..0xDC00).contains(&code) {
                HIGH.with(|h| h.set(code as u16));
                return 0;
            } else if (0xDC00..0xE000).contains(&code) {
                let hi = HIGH.with(|h| h.replace(0));
                char::decode_utf16([hi, code as u16]).next().and_then(|r| r.ok())
            } else {
                char::from_u32(code)
            };
            if let Some(ch) = ch {
                let out = with_state(|st| st.app.on_char(ch)).unwrap_or(Outcome::None);
                after_input(hwnd, out);
            }
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            with_state(|st| {
                let c = (x / st.r.cell_w).max(0) as usize;
                let r = (y / st.r.cell_h).max(0) as usize;
                st.app.on_click(c, r, msg == WM_LBUTTONDBLCLK, msg == WM_RBUTTONDOWN);
            });
            if msg != WM_RBUTTONDOWN {
                // ウィンドウの外へドラッグしても動きを受け取る（ビューアの選択）
                unsafe { SetCapture(hwnd) };
            }
            invalidate(hwnd);
            0
        }
        WM_MOUSEMOVE if wp & 0x0001 != 0 /* MK_LBUTTON */ => {
            let x = (lp & 0xFFFF) as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
            let moved = with_state(|st| {
                let c = (x / st.r.cell_w).max(0) as usize;
                let r = (y / st.r.cell_h).max(0) as usize;
                st.app.on_drag(c, r)
            });
            if moved == Some(true) {
                invalidate(hwnd);
            }
            0
        }
        WM_LBUTTONUP => {
            with_state(|st| st.app.on_button_up());
            unsafe { let _ = ReleaseCapture(); }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wp >> 16) & 0xFFFF) as i16 as i32;
            let ctrl = (wp & 0x0008) != 0; // MK_CONTROL
            if ctrl {
                change_font_size(hwnd, if delta > 0 { 1 } else { -1 });
            } else {
                let lines = -(delta / 40).clamp(-10, 10);
                let lines = if lines == 0 { -delta.signum() } else { lines };
                with_state(|st| st.app.on_wheel(lines as isize));
                invalidate(hwnd);
            }
            0
        }
        WM_TIMER => {
            if wp == TIMER_JOB {
                let (redraw, active) = with_state(|st| (st.app.tick(), st.app.job_active())).unwrap_or((false, false));
                if !active {
                    KillTimer(hwnd, TIMER_JOB);
                }
                if redraw {
                    invalidate(hwnd);
                }
            } else if wp == TIMER_FRONT {
                if !keep_front(hwnd) {
                    KillTimer(hwnd, TIMER_FRONT);
                    FRONT.with(|f| *f.borrow_mut() = None);
                }
            } else if wp == TIMER_CLOCK && with_state(|st| st.app.clock_tick()).unwrap_or(false) {
                invalidate(hwnd);
            }
            0
        }
        WM_ACTIVATE => {
            // 一覧は戻ってきても読み直さない（明示 Shift+R）。設定ファイルだけは、
            // Alt+F5 のエディタで書き換えられていれば読み直して反映する
            if (wp & 0xFFFF) as u32 != WA_INACTIVE {
                let font_changed = with_state(|st| {
                    let changed = st.app.reload_config_if_changed();
                    if changed {
                        let face = st.app.cfg.font.clone();
                        let size = st.app.cfg.font_size;
                        st.r.set_font(&face, size);
                        let (c, r) = grid_size(hwnd, &st.r);
                        st.grid.resize(c, r);
                    }
                    changed
                });
                if font_changed == Some(true) {
                    ensure_min_size(hwnd);
                }
                sync_shift(hwnd, None);
                invalidate(hwnd);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DPICHANGED => {
            let dpi = (wp & 0xFFFF) as u32;
            let rc = &*(lp as *const RECT);
            with_state(|st| {
                st.r.dpi = dpi;
                let face = st.app.cfg.font.clone();
                let size = st.app.cfg.font_size;
                st.r.set_font(&face, size);
            });
            SetWindowPos(hwnd, null_mut(), rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top, SWP_NOZORDER | SWP_NOACTIVATE);
            ensure_min_size(hwnd);
            invalidate(hwnd);
            0
        }
        WM_CLOSE => {
            let busy = with_state(|st| st.app.job_active()).unwrap_or(false);
            if busy {
                let t = wz("ファイル操作の実行中です。中断して終了しますか？");
                let c = wz("fdmodoki");
                if MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), MB_YESNO | MB_ICONWARNING) != IDYES {
                    return 0;
                }
            }
            let mut wr: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut wr);
            with_state(|st| {
                if IsZoomed(hwnd) == 0 && IsIconic(hwnd) == 0 {
                    st.app.cfg.win_w = to_96(wr.right - wr.left, st.r.dpi);
                    st.app.cfg.win_h = to_96(wr.bottom - wr.top, st.r.dpi);
                    st.app.cfg.win_x = Some(wr.left);
                    st.app.cfg.win_y = Some(wr.top);
                }
                st.app.save_config();
            });
            DestroyWindow(hwnd);
            0
        }
        media::WM_MEDIA => {
            if with_state(|st| st.app.on_media()).unwrap_or(false) {
                invalidate(hwnd);
            }
            0
        }
        WM_DESTROY => {
            media::shutdown();
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// タイトルバーのあたり（strip）が画面の作業領域（work）に十分見えているか。
/// 見えていなければ、つかんで動かせないのでその位置には出さない
fn title_visible(strip: &RECT, work: &RECT, dpi: u32) -> bool {
    let w = strip.right.min(work.right) - strip.left.max(work.left);
    let h = strip.bottom.min(work.bottom) - strip.top.max(work.top);
    let need_w = (100 * dpi as i32 / 96).min(strip.right - strip.left);
    w >= need_w && h >= 20 * dpi as i32 / 96
}

/// 終了時の位置 (x, y) に、幅 w96（96 DPI のとき）のウィンドウを出せるか。
/// 出せればその画面の DPI を返す。その位置に画面が無い（外したモニタなど）なら None
fn saved_position_dpi(x: i32, y: i32, w96: i32, sys_dpi: u32) -> Option<u32> {
    unsafe {
        // どの画面かを探すのはシステムの DPI で見積もった領域で
        let mon = MonitorFromRect(&title_strip(x, y, w96, sys_dpi), MONITOR_DEFAULTTONULL);
        if mon.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(mon, &mut mi) == 0 {
            return None;
        }
        let (mut dx, mut dy) = (0u32, 0u32);
        let dpi = if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0 && dy >= 96 { dy } else { sys_dpi };
        // 見えているかは、その画面の DPI で作り直した領域で調べる（倍率の違う画面でも同じ尺度で比べる）
        title_visible(&title_strip(x, y, w96, dpi), &mi.rcWork, dpi).then_some(dpi)
    }
}

/// 位置 (x, y) に出したときのタイトルバーのあたり（幅はウィンドウの幅、高さ 40 ピクセル。どちらも dpi に合わせる）
fn title_strip(x: i32, y: i32, w96: i32, dpi: u32) -> RECT {
    let w = if w96 > 200 { w96 } else { 600 } * dpi as i32 / 96;
    RECT { left: x, top: y, right: x + w, bottom: y + 40 * dpi as i32 / 96 }
}

/// exe に埋め込んだアイコン（build.rs で assets/fdmodoki.ico から）。small なら 16x16 用。
/// 見つからなければ Windows の標準のアイコン
pub fn app_icon(small: bool) -> HICON {
    unsafe {
        let (cx, cy) = if small { (SM_CXSMICON, SM_CYSMICON) } else { (SM_CXICON, SM_CYICON) };
        let h = LoadImageW(GetModuleHandleW(null()), 1 as _, IMAGE_ICON, GetSystemMetrics(cx), GetSystemMetrics(cy), LR_DEFAULTCOLOR);
        if h.is_null() { LoadIconW(null_mut(), IDI_APPLICATION) } else { h as HICON }
    }
}

fn main() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinst = GetModuleHandleW(null());
        let class = wz("fdmodoki_main");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: app_icon(false),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: app_icon(true),
        };
        RegisterClassExW(&wc);

        let cfg = config::Config::load();
        let dpi = {
            let dc = GetDC(null_mut());
            let d = GetDeviceCaps(dc, LOGPIXELSY as _) as u32;
            ReleaseDC(null_mut(), dc);
            d.max(96)
        };
        // 終了時の位置に画面があればそこへ（大きさはその画面の DPI に合わせる）。無ければ今までどおり Windows に任せる
        let pos = match (cfg.win_x, cfg.win_y) {
            (Some(x), Some(y)) => saved_position_dpi(x, y, cfg.win_w, dpi).map(|d| (x, y, d)),
            _ => None,
        };
        let dpi = pos.map_or(dpi, |p| p.2);
        let r = Renderer::new(&cfg.font, cfg.font_size, dpi);
        let (wx, wy) = pos.map_or((CW_USEDEFAULT, CW_USEDEFAULT), |p| (p.0, p.1));
        let (ww, wh) = if cfg.win_w > 200 && cfg.win_h > 150 {
            (cfg.win_w * dpi as i32 / 96, cfg.win_h * dpi as i32 / 96)
        } else {
            (r.cell_w * 120 + 40, r.cell_h * 40 + 60)
        };
        let title = wz("fdmodoki");
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            wx,
            wy,
            ww,
            wh,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        if hwnd.is_null() {
            return;
        }
        // 実際のモニタ DPI でフォントを作り直す
        let wdpi = GetDpiForWindow(hwnd);
        let mut r = r;
        if wdpi != 0 && wdpi != r.dpi {
            r.dpi = wdpi;
            r.set_font(&cfg.font, cfg.font_size);
        }
        let mut app = App::new(cfg);
        app.hwnd = hwnd as isize;
        SetTimer(hwnd, TIMER_CLOCK, 1000, None);
        let (c, rows) = grid_size(hwnd, &r);
        STATE.with(|s| {
            *s.borrow_mut() = Some(State { app, grid: Grid::new(c, rows), r, ime_on: true, title: String::new(), bg: None });
        });
        // 保存してあった大きさが、ファンクションキー欄の入る幅より狭ければ広げる
        ensure_min_size(hwnd);
        ShowWindow(hwnd, SW_SHOWDEFAULT);
        UpdateWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT { left: l, top: t, right: r, bottom: b }
    }

    /// $K で見張るのは起動したプロセスとその子だけ（ウィンドウは出さない）
    #[test]
    fn keep_front_watches_only_what_was_started() {
        use std::os::windows::process::CommandExt;
        let sys = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
        let (cmd, ping) = (fsutil::disp_path(&sys.join("cmd.exe")), fsutil::disp_path(&sys.join("PING.EXE")));
        let front = |prog: &str, root: Option<Root>| Front { prog: prog.into(), roots: root.into_iter().collect(), until: std::time::Instant::now() };
        let start = |args: &str| shell_execute_process(0, &cmd, args, &sys, SW_HIDE).unwrap().unwrap();
        let child = |pid: u32| {
            for _ in 0..200 {
                let found = parent_pids().into_iter().find(|&(p, parent)| parent == pid && open_process(p).is_some_and(|i| image_path(&i).eq_ignore_ascii_case(&ping)));
                if let Some((p, _)) = found {
                    return p;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            panic!("子が見つからない");
        };
        let mut w = front(&cmd, Some(start("/d /c ping -n 9 127.0.0.1")));
        let root = w.roots[0].pid;
        let kid = child(root);
        w.find_children();
        assert!(started_by(root, &w) && started_by(kid, &w));
        // 後から始まっても、関係のないものは対象にしない（同じ cmd でも）
        let mut other = std::process::Command::new(&cmd).args(["/d", "/c", "ping -n 9 127.0.0.1 >nul"]).creation_flags(0x0800_0000).spawn().unwrap();
        let other_kid = child(other.id());
        w.find_children();
        assert!(!started_by(other.id(), &w) && !started_by(other_kid, &w) && !started_by(std::process::id(), &w));
        // 起動した cmd が先に終わっても、その子と分かる
        let mut w = front(&cmd, Some(start("/d /c start \"\" /b ping -n 9 127.0.0.1")));
        let kid2 = child(w.roots[0].pid);
        for _ in 0..100 {
            if !parent_pids().contains_key(&w.roots[0].pid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        w.find_children();
        assert!(started_by(kid2, &w) && !started_by(kid, &w) && !started_by(other_kid, &w));
        // 間の cmd が終わっても、その先の子と分かる
        let mut w = front(&cmd, Some(start("/d /c \"cmd /d /c \"ping -n 2 127.0.0.1 & start /b ping -n 5 127.0.0.1\" & ping -n 5 127.0.0.1\"")));
        let root3 = w.roots[0].pid;
        let mut mid = None;
        let mut orphan = None;
        for _ in 0..300 {
            w.find_children();
            let parents = parent_pids();
            mid = mid.or(parents.iter().find(|&(p, parent)| *parent == root3 && open_process(*p).is_some_and(|i| image_path(&i).eq_ignore_ascii_case(&cmd))).map(|(p, _)| *p));
            if let Some(m) = mid.filter(|m| !parents.contains_key(m)) {
                orphan = parents.iter().find(|&(_, parent)| *parent == m).map(|(p, _)| *p);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // 子ができてから間の cmd が終わるまでに見回らなかったこともあるので、もう一度見回る（本体ではタイマーで続けて見回る）
        w.find_children();
        assert!(started_by(orphan.expect("間の cmd が終わり、その子が残る"), &w));
        assert!(!started_by(other_kid, &w) && !started_by(std::process::id(), &w));
        // すでに動いていた同じプログラム
        assert!(started_by(kid, &front(&ping.to_uppercase(), None)) && !started_by(root, &front(&cmd, None)));
        assert!(shell_execute_process(0, "x:\\no such.exe", "", &sys, SW_HIDE).is_err());
        let _ = other.wait();
    }

    #[test]
    fn sizing_snaps_dragged_edges_to_cells() {
        let t = |r: &RECT| (r.left, r.top, r.right, r.bottom);
        let (frame, cell) = ((16, 39), (8, 18));
        // 下の辺：高さだけがそろい、幅と上の辺は動かない
        let mut r = rc(100, 50, 1003, 50 + 39 + 18 * 30 + 17);
        snap_sizing(&mut r, WMSZ_BOTTOM, frame, cell);
        assert_eq!(t(&r), (100, 50, 1003, 50 + 39 + 18 * 30));
        // 左上の角：右と下の辺は動かない
        let mut r = rc(100, 50, 100 + 16 + 8 * 100 + 5, 50 + 39 + 18 * 30 + 1);
        snap_sizing(&mut r, WMSZ_TOPLEFT, frame, cell);
        assert_eq!(t(&r), (105, 51, 100 + 16 + 8 * 100 + 5, 50 + 39 + 18 * 30 + 1));
        // そろっていれば変えない
        let b = t(&r);
        snap_sizing(&mut r, WMSZ_BOTTOMRIGHT, frame, cell);
        assert_eq!(t(&r), b);
    }

    #[test]
    fn saved_size_does_not_shrink() {
        for dpi in [96u32, 120, 144, 168, 192] {
            for len in 600..1400 {
                let s = to_96(len, dpi);
                let back = s * dpi as i32 / 96;
                assert!(back >= len && back <= len + 2, "{} {} {}", dpi, len, back);
                assert_eq!(to_96(back, dpi), s);
            }
        }
    }

    /// 1 文字に満たない余りも、右端の桁・最下行と同じ背景で塗る
    #[test]
    fn remainder_is_painted_like_the_edge_cells() {
        let r = Renderer::new("MS Gothic", 16, 96);
        let mut g = Grid::new(10, 3);
        let a = (0..=255u8).find(|&a| grid::color(a).1 != PALETTE[0].1).unwrap();
        for c in &mut g.cells[20..] {
            c.attr = a;
        }
        g.cells[9].attr = a;
        let (w, h) = (10 * r.cell_w + r.cell_w - 1, 3 * r.cell_h + r.cell_h - 1);
        unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old = SelectObject(dc, bmp);
            r.paint(dc, &g, &rc(0, 0, w, h), None);
            let (edge, black) = (rgb(grid::color(a).1), rgb(PALETTE[0].1));
            let got = [GetPixel(dc, 1, h - 1), GetPixel(dc, w - 1, h - 1), GetPixel(dc, w - 1, 1), GetPixel(dc, w - 1, r.cell_h + 1)];
            SelectObject(dc, old);
            DeleteObject(bmp);
            DeleteDC(dc);
            ReleaseDC(null_mut(), screen);
            assert_eq!(got, [edge, edge, edge, black]);
        }
    }

    #[test]
    fn title_must_be_on_screen() {
        let work = rc(0, 0, 1920, 1040);
        // 画面の中
        assert!(title_visible(&rc(100, 100, 1100, 140), &work, 96));
        // 左に少しはみ出していても、つかめる部分が残っていればよい
        assert!(title_visible(&rc(-900, 100, 100, 140), &work, 96));
        // つかめるのが 50 ピクセルしかない
        assert!(!title_visible(&rc(-950, 100, 50, 140), &work, 96));
        // 画面の下・右の外（外したモニタの位置）
        assert!(!title_visible(&rc(100, 1100, 1100, 1140), &work, 96));
        assert!(!title_visible(&rc(2000, 100, 3000, 140), &work, 96));
        // タイトルバーが上にはみ出している
        assert!(!title_visible(&rc(100, -30, 1100, 10), &work, 96));
        // 左のモニタ（負の座標）
        assert!(title_visible(&rc(-1800, 50, -800, 90), &rc(-1920, 0, 0, 1040), 96));
    }

    #[test]
    fn title_strip_follows_monitor_dpi() {
        // 250 % の画面（DPI 240）の中ほど。その画面の DPI で作った領域なら見えていると判定する
        let work = rc(1920, 0, 1920 + 3840, 2160 - 96);
        for dpi in [96, 120, 144, 192, 240, 288] {
            assert!(title_visible(&title_strip(2500, 300, 1000, dpi), &work, dpi), "dpi {}", dpi);
        }
        let s = title_strip(0, 0, 1000, 240);
        assert_eq!((s.right, s.bottom), (2500, 100));
    }

    #[test]
    fn saved_position_off_screen_is_ignored() {
        // どの画面にも無い位置
        assert_eq!(saved_position_dpi(100_000, 100_000, 1000, 96), None);
        // 主画面の左上あたりには出せる
        assert!(saved_position_dpi(50, 50, 800, 96).is_some());
    }
}