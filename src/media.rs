//! 音声・動画の再生（Windows.Media.Playback.MediaPlayer）
//!
//! 音声は画面の裏で再生する（一覧の操作はそのまま続けられる）。
//! 動画は別ウィンドウを開き、Windows.UI.Composition で映像を映す。
//! MediaPlayer の通知（開けた・終わった・失敗した）は別スレッドで届くので、
//! 印を付けてメインウィンドウへ WM_MEDIA を送り、UI スレッドの `poll` で処理する。

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{Interface, Ref, HSTRING};
use windows::Foundation::{Size, TimeSpan, TypedEventHandler, Uri};
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{MediaPlaybackState, MediaPlayer, MediaPlayerFailedEventArgs, MediaPlayerSurface};
use windows::System::DispatcherQueueController;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{CompositionStretch, Compositor, SpriteVisual};
use windows::Win32::System::WinRT::Composition::ICompositorDesktopInterop;
use windows::Win32::System::WinRT::{CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{GetStockObject, MonitorFromWindow, GetMonitorInfoW, MONITORINFO, BLACK_BRUSH, MONITOR_DEFAULTTONEAREST, HBRUSH};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::fsutil::{disp_path, wz};

/// MediaPlayer からの知らせ（メインウィンドウへ送る）
pub const WM_MEDIA: u32 = WM_APP + 1;

/// 動画ウィンドウで ← → を押したときに動かす秒数
const SEEK_SECS: i64 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Audio,
    Video,
}

/// 拡張子から音声・動画かを判定する
pub fn kind(name: &str) -> Option<Kind> {
    const AUDIO: &[&str] = &["wav", "mp3", "wma", "m4a", "aac", "flac", "aif", "aiff", "ogg", "opus", "ac3"];
    const VIDEO: &[&str] = &["avi", "mp4", "m4v", "mkv", "mov", "wmv", "asf", "mpg", "mpeg", "webm", "ts", "m2ts", "mts", "3gp", "3g2"];
    let (b, ext) = name.rsplit_once('.')?;
    if b.is_empty() {
        return None;
    }
    let ext = ext.to_ascii_lowercase();
    if AUDIO.contains(&ext.as_str()) {
        Some(Kind::Audio)
    } else if VIDEO.contains(&ext.as_str()) {
        Some(Kind::Video)
    } else {
        None
    }
}

/// パスを file: URI にする（ASCII の英数字と / : - . _ ~ 以外の ASCII 文字は %XX に）
pub fn file_uri(p: &Path) -> String {
    let s = disp_path(p).replace('\\', "/");
    let (head, rest) = match s.strip_prefix("//") {
        Some(r) => ("file://", r.to_string()),
        None => ("file:///", s),
    };
    let mut out = String::from(head);
    for c in rest.chars() {
        // 日本語などはそのまま（%XX にすると Media Foundation がファイルを見つけられない）
        if !c.is_ascii() || c.is_ascii_alphanumeric() || "/:-._~".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", c as u32));
        }
    }
    out
}

/// 別スレッドから届く知らせの印
#[derive(Default)]
struct Flags {
    opened: AtomicBool,
    ended: AtomicBool,
    failed: Mutex<Option<String>>,
}

fn post(hwnd: isize) {
    if hwnd != 0 {
        unsafe { PostMessageW(hwnd as HWND, WM_MEDIA, 0, 0) };
    }
}

/// MediaPlayer を作ってファイルを読ませる（まだ再生はしない）
fn new_player(path: &Path, notify: isize) -> windows::core::Result<(MediaPlayer, Arc<Flags>)> {
    let flags = Arc::new(Flags::default());
    let player = MediaPlayer::new()?;
    player.SetAutoPlay(false)?;
    let f = flags.clone();
    player.MediaOpened(&TypedEventHandler::new(move |_, _| {
        f.opened.store(true, Ordering::SeqCst);
        post(notify);
        Ok(())
    }))?;
    let f = flags.clone();
    player.MediaEnded(&TypedEventHandler::new(move |_, _| {
        f.ended.store(true, Ordering::SeqCst);
        post(notify);
        Ok(())
    }))?;
    let f = flags.clone();
    player.MediaFailed(&TypedEventHandler::new(move |_, a: Ref<MediaPlayerFailedEventArgs>| {
        let msg = match a.ok() {
            Ok(a) => {
                let m = a.ErrorMessage().map(|s| s.to_string()).unwrap_or_default();
                let m = m.trim().to_string();
                if !m.is_empty() {
                    m
                } else {
                    a.ExtendedErrorCode().map(|h| h.message()).unwrap_or_default().trim().to_string()
                }
            }
            Err(_) => String::new(),
        };
        let msg = if msg.is_empty() { "この形式は再生できません".to_string() } else { msg };
        *f.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
        post(notify);
        Ok(())
    }))?;
    set_source(&player, path)?;
    Ok((player, flags))
}

fn set_source(player: &MediaPlayer, path: &Path) -> windows::core::Result<()> {
    let uri = Uri::CreateUri(&HSTRING::from(file_uri(path)))?;
    player.SetSource(&MediaSource::CreateFromUri(&uri)?)
}

/// 失敗したら 1 回だけ読み直す（コピー直後でほかのプログラムが調べている間などに失敗することがある）
fn retry(player: &MediaPlayer, path: &Path, retried: &mut bool) -> bool {
    if *retried || !path.is_file() {
        return false;
    }
    *retried = true;
    std::thread::sleep(std::time::Duration::from_millis(300));
    set_source(player, path).and_then(|_| player.Play()).is_ok()
}

fn err_text(e: windows::core::Error) -> String {
    let m = e.message();
    if m.trim().is_empty() { format!("{:?}", e.code()) } else { m.trim().to_string() }
}

// ---------------------------------------------------------------- 音声

struct Audio {
    player: MediaPlayer,
    path: PathBuf,
    flags: Arc<Flags>,
    retried: bool,
}

// ---------------------------------------------------------------- 動画

struct Video {
    hwnd: isize,
    /// 知らせを送るメインウィンドウ（閉じたときに前面へ戻す）
    main: isize,
    path: PathBuf,
    player: MediaPlayer,
    flags: Arc<Flags>,
    /// 開けたあと、映像の大きさにウィンドウを合わせたか
    sized: bool,
    paused: bool,
    retried: bool,
    // 映像を映すために持ち続ける Composition の部品
    _surface: MediaPlayerSurface,
    _target: DesktopWindowTarget,
    _visual: SpriteVisual,
}

thread_local! {
    static AUDIO: RefCell<Option<Audio>> = const { RefCell::new(None) };
    static VIDEO: RefCell<Option<Video>> = const { RefCell::new(None) };
    /// 動画ウィンドウが閉じられた（「再生しています」の表示を消す）
    static VIDEO_CLOSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Composition はスレッドに DispatcherQueue が要る。一度作ったら持ち続ける
    static COMP: RefCell<Option<(DispatcherQueueController, Compositor)>> = const { RefCell::new(None) };
}

/// 再生が終わった・失敗したときの知らせ
pub enum Done {
    /// 音声の再生が終わった。表示を描き直す
    Changed,
    /// 動画ウィンドウが閉じられた
    VideoClosed,
    /// 再生できなかった
    Failed(PathBuf, String),
}

/// 音声を再生する（今の再生は止める）
pub fn play_audio(path: &Path, notify: isize) -> Result<(), String> {
    stop_audio();
    let (player, flags) = new_player(path, notify).map_err(err_text)?;
    if let Err(e) = player.Play() {
        let _ = player.Close();
        return Err(err_text(e));
    }
    AUDIO.with(|a| *a.borrow_mut() = Some(Audio { player, path: path.to_path_buf(), flags, retried: false }));
    Ok(())
}

pub fn stop_audio() {
    let old = AUDIO.with(|a| a.borrow_mut().take());
    if let Some(a) = old {
        let _ = a.player.Close();
    }
}

/// 再生中の音声のパス
pub fn audio_path() -> Option<PathBuf> {
    AUDIO.with(|a| a.borrow().as_ref().map(|a| a.path.clone()))
}

/// WM_MEDIA を受けたら呼ぶ。終わった音声を片付け、動画ウィンドウの大きさを合わせる
pub fn poll() -> Option<Done> {
    // 音声
    let audio = AUDIO.with(|a| {
        let mut a = a.borrow_mut();
        let mut failed = a.as_ref().and_then(|x| x.flags.failed.lock().unwrap_or_else(|e| e.into_inner()).take());
        if failed.is_some() {
            if let Some(x) = a.as_mut() {
                if retry(&x.player, &x.path, &mut x.retried) {
                    failed = None;
                }
            }
        }
        let ended = a.as_ref().is_some_and(|x| x.flags.ended.load(Ordering::SeqCst));
        if failed.is_some() || ended {
            a.take().map(|x| (x, failed))
        } else {
            None
        }
    });
    if let Some((a, failed)) = audio {
        let _ = a.player.Close();
        return Some(match failed {
            Some(m) => Done::Failed(a.path, m),
            None => Done::Changed,
        });
    }
    // 動画
    if VIDEO_CLOSED.with(|c| c.replace(false)) {
        return Some(Done::VideoClosed);
    }
    enum V {
        Failed(isize, PathBuf, String),
        Size(isize, u32, u32),
    }
    let v = VIDEO.with(|v| {
        let mut v = v.borrow_mut();
        let x = v.as_mut()?;
        let failed = x.flags.failed.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(m) = failed {
            if !retry(&x.player, &x.path, &mut x.retried) {
                return Some(V::Failed(x.hwnd, x.path.clone(), m));
            }
        }
        if x.flags.ended.swap(false, Ordering::SeqCst) {
            x.paused = true;
        }
        if !x.sized && x.flags.opened.load(Ordering::SeqCst) {
            x.sized = true;
            let s = x.player.PlaybackSession().ok()?;
            let (w, h) = (s.NaturalVideoWidth().unwrap_or(0), s.NaturalVideoHeight().unwrap_or(0));
            return Some(V::Size(x.hwnd, w, h));
        }
        None
    });
    match v {
        Some(V::Failed(hwnd, path, m)) => {
            unsafe { DestroyWindow(hwnd as HWND) };
            Some(Done::Failed(path, m))
        }
        Some(V::Size(hwnd, w, h)) => {
            if w > 0 && h > 0 {
                fit_window(hwnd, w, h);
            }
            set_video_title();
            None
        }
        None => {
            set_video_title();
            None
        }
    }
}

/// 終了時：再生を止め、動画ウィンドウを閉じる
pub fn shutdown() {
    stop_audio();
    let h = VIDEO.with(|v| v.borrow().as_ref().map(|x| x.hwnd));
    if let Some(h) = h {
        unsafe { DestroyWindow(h as HWND) };
    }
}

fn compositor() -> windows::core::Result<Compositor> {
    COMP.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((_, comp)) = c.as_ref() {
            return Ok(comp.clone());
        }
        let opt = DispatcherQueueOptions {
            dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        };
        let ctl = unsafe { CreateDispatcherQueueController(opt)? };
        let comp = Compositor::new()?;
        *c = Some((ctl, comp.clone()));
        Ok(comp)
    })
}

const VIDEO_CLASS: &str = "fdmodoki_video";

fn register_class() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    let class = wz(VIDEO_CLASS);
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(video_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(null()),
            hIcon: LoadIconW(null_mut(), IDI_APPLICATION),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH) as HBRUSH,
            lpszMenuName: null(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);
    }
}

/// 動画を別ウィンドウで再生する（開いていれば閉じてから開き直す）
pub fn open_video(path: &Path, notify: isize) -> Result<(), String> {
    let old = VIDEO.with(|v| v.borrow().as_ref().map(|x| x.hwnd));
    if let Some(h) = old {
        unsafe { DestroyWindow(h as HWND) };
        // 開き直しなので「閉じた」とは扱わない（新しい「再生しています」を消さない）
        VIDEO_CLOSED.with(|c| c.set(false));
    }
    let comp = compositor().map_err(err_text)?;
    register_class();
    let class = wz(VIDEO_CLASS);
    let title = wz(&video_title(path, false));
    let hwnd = unsafe {
        let dpi = if notify != 0 { GetDpiForWindow(notify as HWND).max(96) } else { 96 };
        let (w, h) = (640 * dpi as i32 / 96, 360 * dpi as i32 / 96);
        CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            w,
            h,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!("ウィンドウを作れません: {}", std::io::Error::last_os_error()));
    }
    let made = (|| -> windows::core::Result<Video> {
        let (player, flags) = new_player(path, notify)?;
        let interop: ICompositorDesktopInterop = comp.cast()?;
        let target = unsafe { interop.CreateDesktopWindowTarget(windows::Win32::Foundation::HWND(hwnd as _), true)? };
        let visual = comp.CreateSpriteVisual()?;
        visual.SetRelativeSizeAdjustment(windows_numerics::Vector2 { X: 1.0, Y: 1.0 })?;
        let surface = player.GetSurface(&comp)?;
        let brush = comp.CreateSurfaceBrushWithSurface(&surface.CompositionSurface()?)?;
        brush.SetStretch(CompositionStretch::Uniform)?;
        visual.SetBrush(&brush)?;
        target.SetRoot(&visual)?;
        Ok(Video {
            hwnd: hwnd as isize,
            main: notify,
            path: path.to_path_buf(),
            player,
            flags,
            sized: false,
            paused: false,
            retried: false,
            _surface: surface,
            _target: target,
            _visual: visual,
        })
    })();
    let v = match made {
        Ok(v) => v,
        Err(e) => {
            unsafe { DestroyWindow(hwnd) };
            return Err(err_text(e));
        }
    };
    let player = v.player.clone();
    VIDEO.with(|x| *x.borrow_mut() = Some(v));
    unsafe {
        resize_surface(hwnd);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
    }
    if let Err(e) = player.Play() {
        // ウィンドウを閉じる（WM_DESTROY で VIDEO から外してプレイヤーも閉じる）。呼び出し側は関連付けで開く
        unsafe { DestroyWindow(hwnd) };
        return Err(err_text(e));
    }
    Ok(())
}

fn video_title(path: &Path, paused: bool) -> String {
    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{}{} - fdmodoki", name, if paused { "（一時停止）" } else { "" })
}

fn set_video_title() {
    let t = VIDEO.with(|v| v.borrow().as_ref().map(|x| (x.hwnd, video_title(&x.path, x.paused))));
    if let Some((h, t)) = t {
        let w = wz(&t);
        unsafe { SetWindowTextW(h as HWND, w.as_ptr()) };
    }
}

/// 映像の大きさ（DPI に合わせて拡大）にウィンドウを合わせる。画面の 8 割を超えるなら縮める
fn fit_window(hwnd: isize, vw: u32, vh: u32) {
    unsafe {
        let h = hwnd as HWND;
        let dpi = GetDpiForWindow(h).max(96) as f64;
        let mut w = vw as f64 * dpi / 96.0;
        let mut hh = vh as f64 * dpi / 96.0;
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST), &mut mi);
        let wa = mi.rcWork;
        let (maxw, maxh) = ((wa.right - wa.left) as f64 * 0.8, (wa.bottom - wa.top) as f64 * 0.8);
        let k = (maxw / w).min(maxh / hh).min(1.0);
        w *= k;
        hh *= k;
        let mut rc = RECT { left: 0, top: 0, right: w as i32, bottom: hh as i32 };
        AdjustWindowRectEx(&mut rc, WS_OVERLAPPEDWINDOW, 0, 0);
        let (ow, oh) = (rc.right - rc.left, rc.bottom - rc.top);
        let mut cur: RECT = std::mem::zeroed();
        GetWindowRect(h, &mut cur);
        // はみ出すなら作業領域の中へ寄せる
        let x = cur.left.min(wa.right - ow).max(wa.left);
        let y = cur.top.min(wa.bottom - oh).max(wa.top);
        SetWindowPos(h, null_mut(), x, y, ow, oh, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// 映像を作る大きさをクライアント領域に合わせる（縮小・拡大の画質のため）
unsafe fn resize_surface(hwnd: HWND) {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    unsafe { GetClientRect(hwnd, &mut rc) };
    let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
    if w > 0 && h > 0 {
        VIDEO.with(|v| {
            if let Ok(v) = v.try_borrow() {
                if let Some(v) = v.as_ref() {
                    let _ = v.player.SetSurfaceSize(Size { Width: w as f32, Height: h as f32 });
                }
            }
        });
    }
}

/// 一時停止・再開。終わっていたら最初から
fn toggle_pause() {
    VIDEO.with(|v| {
        let mut v = v.borrow_mut();
        let Some(x) = v.as_mut() else { return };
        let Ok(s) = x.player.PlaybackSession() else { return };
        let playing = matches!(s.PlaybackState(), Ok(MediaPlaybackState::Playing | MediaPlaybackState::Buffering | MediaPlaybackState::Opening));
        if playing && !x.paused {
            let _ = x.player.Pause();
            x.paused = true;
        } else {
            if x.flags.ended.swap(false, Ordering::SeqCst) || at_end(&s) {
                let _ = s.SetPosition(TimeSpan { Duration: 0 });
            }
            let _ = x.player.Play();
            x.paused = false;
        }
    });
    set_video_title();
}

fn at_end(s: &windows::Media::Playback::MediaPlaybackSession) -> bool {
    match (s.Position(), s.NaturalDuration()) {
        (Ok(p), Ok(d)) => d.Duration > 0 && p.Duration >= d.Duration - 1_000_000,
        _ => false,
    }
}

/// 秒単位で前後へ
fn seek(secs: i64) {
    VIDEO.with(|v| {
        let v = v.borrow();
        let Some(x) = v.as_ref() else { return };
        let Ok(s) = x.player.PlaybackSession() else { return };
        let (Ok(p), d) = (s.Position(), s.NaturalDuration()) else { return };
        let mut t = (p.Duration + secs * 10_000_000).max(0);
        if let Ok(d) = d {
            if d.Duration > 0 {
                t = t.min(d.Duration);
            }
        }
        let _ = s.SetPosition(TimeSpan { Duration: t });
    });
}

unsafe extern "system" fn video_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            unsafe { resize_surface(hwnd) };
            0
        }
        WM_KEYDOWN => {
            match wp as u16 {
                VK_SPACE => toggle_pause(),
                VK_LEFT => seek(-SEEK_SECS),
                VK_RIGHT => seek(SEEK_SECS),
                VK_HOME => seek(-1_000_000_000),
                VK_ESCAPE | VK_RETURN | 0x51 /* Q */ => unsafe {
                    DestroyWindow(hwnd);
                },
                _ => {}
            }
            0
        }
        WM_LBUTTONUP => {
            toggle_pause();
            0
        }
        WM_DESTROY => {
            // 自分のウィンドウのときだけ片付ける（開き直しで新しいものが入っていることがある）
            let v = VIDEO.with(|v| {
                let mut v = v.borrow_mut();
                if v.as_ref().is_some_and(|x| x.hwnd == hwnd as isize) { v.take() } else { None }
            });
            if let Some(v) = v {
                let _ = v.player.Close();
                VIDEO_CLOSED.with(|c| c.set(true));
                post(v.main);
                if v.main != 0 && unsafe { GetForegroundWindow() } == hwnd {
                    unsafe { SetForegroundWindow(v.main as HWND) };
                }
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// 開いている動画ウィンドウ
    pub fn video_hwnd() -> Option<isize> {
        VIDEO.with(|v| v.borrow().as_ref().map(|x| x.hwnd))
    }

    #[test]
    fn kinds() {
        assert_eq!(kind("a.MP3"), Some(Kind::Audio));
        assert_eq!(kind("a.wav"), Some(Kind::Audio));
        assert_eq!(kind("movie.mp4"), Some(Kind::Video));
        assert_eq!(kind("x.AVI"), Some(Kind::Video));
        assert_eq!(kind("a.mid"), None);
        assert_eq!(kind(".mp3"), None);
        assert_eq!(kind("a.txt"), None);
    }

    #[test]
    fn uris() {
        assert_eq!(file_uri(Path::new(r"C:\a b\曲#1 100%.mp3")), "file:///C:/a%20b/曲%231%20100%25.mp3");
        assert_eq!(file_uri(Path::new(r"\\?\C:\x\y.wav")), "file:///C:/x/y.wav");
        assert_eq!(file_uri(Path::new(r"\\srv\share\m.mp4")), "file://srv/share/m.mp4");
        assert_eq!(file_uri(Path::new(r"\\?\UNC\srv\share\m.mp4")), "file://srv/share/m.mp4");
    }

    /// 0.3 秒の無音 WAV
    fn silent_wav(p: &Path) {
        write_silent_wav(p, 300);
    }

    /// ms ミリ秒の無音 WAV（ほかの試験からも使う）
    pub fn write_silent_wav(p: &Path, ms: u32) {
        let rate = 8000u32;
        let n = rate * ms / 1000;
        let mut b = Vec::new();
        b.extend_from_slice(b"RIFF");
        b.extend_from_slice(&(36 + n).to_le_bytes());
        b.extend_from_slice(b"WAVEfmt ");
        b.extend_from_slice(&16u32.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes()); // PCM
        b.extend_from_slice(&1u16.to_le_bytes()); // mono
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&rate.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&8u16.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&n.to_le_bytes());
        b.extend(std::iter::repeat_n(128u8, n as usize));
        std::fs::write(p, b).unwrap();
    }

    fn wait(f: impl Fn() -> bool) -> bool {
        let t = std::time::Instant::now();
        while t.elapsed() < std::time::Duration::from_secs(10) {
            if f() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn player_plays_to_end_and_reports_failure() {
        let dir = std::env::temp_dir().join(format!("fdmodoki_media_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 空白・記号・日本語・絵文字を含む名前でも開ける（URI の変換の確認）
        for n in ["plain.wav", "曲 #1 100%.wav", "ｱｲ・〜.wav", "😀.wav"] {
            let ok = dir.join(n);
            silent_wav(&ok);
            let (p, f) = new_player(&ok, 0).unwrap();
            p.SetVolume(0.0).unwrap();
            p.Play().unwrap();
            assert!(wait(|| f.ended.load(Ordering::SeqCst)), "{}: 再生が終わらない: {:?}", n, f.failed.lock().unwrap());
            assert!(f.opened.load(Ordering::SeqCst));
            p.Close().unwrap();
        }

        // 中身が音声でないファイルは失敗の知らせが来る
        let bad = dir.join("bad.mp3");
        std::fs::write(&bad, b"this is not audio").unwrap();
        let (p, f) = new_player(&bad, 0).unwrap();
        p.Play().unwrap();
        assert!(wait(|| f.failed.lock().unwrap().is_some()));
        p.Close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 動画ウィンドウを閉じると（再生開始に失敗したときの後始末も同じ）、登録もプレイヤーも片付く
    #[test]
    fn video_window_cleans_up_on_destroy() {
        let dir = std::env::temp_dir().join(format!("fdmodoki_video_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("v.wav");
        write_silent_wav(&p, 2000);
        open_video(&p, 0).unwrap();
        let (hwnd, player) = VIDEO.with(|v| v.borrow().as_ref().map(|x| (x.hwnd, x.player.clone()))).expect("登録される");
        assert!(unsafe { IsWindow(hwnd as HWND) } != 0);
        unsafe { DestroyWindow(hwnd as HWND) };
        assert!(VIDEO.with(|v| v.borrow().is_none()), "閉じたら登録が外れる");
        assert!(unsafe { IsWindow(hwnd as HWND) } == 0);
        // プレイヤーは閉じられている（閉じた後の操作はエラーになる）
        assert!(player.Play().is_err());
        // 閉じたことを知らせる（1 回だけ）
        assert!(matches!(poll(), Some(Done::VideoClosed)));
        assert!(poll().is_none());
        // 別の動画で開き直すのは「閉じた」ではない
        open_video(&p, 0).unwrap();
        open_video(&p, 0).unwrap();
        assert!(!matches!(poll(), Some(Done::VideoClosed)));
        unsafe { DestroyWindow(video_hwnd().unwrap() as HWND) };
        assert!(matches!(poll(), Some(Done::VideoClosed)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_open_is_retried_once() {
        let dir = std::env::temp_dir().join(format!("fdmodoki_retry_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // 開いた時点では読めない（ここでは無い）ファイルが、あとで読めるようになった
        let p = dir.join("あとから.wav");
        let (pl, f) = new_player(&p, 0).unwrap();
        pl.SetVolume(0.0).unwrap();
        pl.Play().unwrap();
        assert!(wait(|| f.failed.lock().unwrap().is_some()));
        f.failed.lock().unwrap().take();
        let mut retried = false;
        // 無いままなら読み直さない
        assert!(!retry(&pl, &p, &mut retried));
        assert!(!retried);
        silent_wav(&p);
        assert!(retry(&pl, &p, &mut retried));
        assert!(wait(|| f.ended.load(Ordering::SeqCst)), "{:?}", f.failed.lock().unwrap());
        // 2 回目は読み直さない
        assert!(!retry(&pl, &p, &mut retried));
        pl.Close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
