//! Isolated live video wallpaper engine (`superbar.exe --wallpaper`).
//!
//! Runs Media Foundation + hardware D3D11/DXGI video playback inside a dedicated child process
//! attached behind `SHELLDLL_DefView` (`WorkerW`) so codec or GPU failures can never destabilize
//! the taskbar shell, and turning live wallpaper off frees 100% of video/D3D11 memory.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use windows::core::{implement, w, Interface, BSTR, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_TIMEOUT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread, ID3D11Texture2D, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MapWindowPoints, MonitorFromWindow, UpdateWindow, ValidateRect, MONITORINFO, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFMediaEngine, IMFMediaEngineClassFactory, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl, MFCreateAttributes, MFCreateDXGIDeviceManager, MFShutdown, MFStartup,
    MFARGB, MFSTARTUP_NOSOCKET, MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_EVENT_CANPLAY, MF_MEDIA_ENGINE_EVENT_LOADEDDATA, MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
    MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetClientRect, GetForegroundWindow, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, KillTimer, PostMessageW, PostQuitMessage, RegisterClassExW, RegisterWindowMessageW, SendMessageTimeoutW,
    SetParent, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, GWLP_USERDATA, GWL_EXSTYLE, GWL_STYLE, MSG, SMTO_ABORTIFHUNG, SMTO_NORMAL, SM_CXSCREEN, SM_CYSCREEN,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_PAINT, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP, WS_VISIBLE,
};

const WM_PLAYER_READY: u32 = 0x8003;
const WM_LW_PAUSE: u32 = 0x8010;
const WM_LW_MUTE: u32 = 0x8011;
const WM_LW_REATTACH: u32 = 0x8012;

const TIMER_GUARD: usize = 1;
const GUARD_POLL_MS: u32 = 800;
const TIMER_FRAME: usize = 2;
const FRAME_POLL_MS: u32 = 16;

const VIDEO_EXTS: &[&str] = &["mp4", "mkv", "mov", "webm", "avi"];

/// Whether `path` points to a supported video file extension.
pub fn is_video_path(path: &str) -> bool {
    let p = Path::new(path.trim());
    p.extension().and_then(|e| e.to_str()).is_some_and(|ext| VIDEO_EXTS.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed)))
}

/// Pure playback gate used by both controller and worker.
pub fn should_play(has_video: bool, parent_paused: bool, fs_busy: bool) -> bool {
    has_video && !parent_paused && !fs_busy
}

/// Pure controller policy: pause video when user paused, in a fullscreen game, or display is off.
pub fn controller_paused(manual_paused: bool, in_game: bool, display_visible: bool) -> bool {
    manual_paused || in_game || !display_visible
}

/// Pure geometry check: does `win` cover the entire `monitor` rectangle?
pub fn rect_covers_monitor(win: RECT, monitor: RECT) -> bool {
    win.left <= monitor.left && win.top <= monitor.top && win.right >= monitor.right && win.bottom >= monitor.bottom
}

fn control_class_name(parent_pid: u32) -> String {
    format!("SuperBar.LiveWall.{parent_pid}")
}

// ---------------------------------------------------------------------------
// Controller owned by the taskbar shell (`App`)
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct Controller {
    child: Option<Child>,
    path: String,
    parent_pid: u32,
    paused: bool,
    muted: bool,
}

impl Controller {
    pub fn new() -> Self {
        Self { child: None, path: String::new(), parent_pid: std::process::id(), paused: false, muted: true }
    }

    fn reap(&mut self) {
        if let Some(child) = &mut self.child {
            if let Ok(Some(_)) = child.try_wait() {
                self.child = None;
            }
        }
    }

    fn control_hwnd(&self) -> Option<HWND> {
        let cls = HSTRING::from(control_class_name(self.parent_pid));
        unsafe { FindWindowW(&cls, None).ok().filter(|h| !h.0.is_null()) }
    }

    /// Synchronize the child worker process with desired settings and runtime state.
    pub fn sync(&mut self, enabled: bool, path: &str, paused: bool, muted: bool) {
        self.reap();
        let valid = enabled && !path.is_empty() && is_video_path(path) && Path::new(path).is_file();
        if !valid {
            self.stop();
            return;
        }
        let need_spawn = self.child.is_none() || !self.path.eq_ignore_ascii_case(path);
        if need_spawn {
            self.stop();
            self.spawn(path, paused, muted);
            return;
        }
        if let Some(ctrl) = self.control_hwnd() {
            if self.paused != paused {
                self.paused = paused;
                unsafe {
                    let _ = PostMessageW(Some(ctrl), WM_LW_PAUSE, WPARAM(usize::from(paused)), LPARAM(0));
                }
            }
            if self.muted != muted {
                self.muted = muted;
                unsafe {
                    let _ = PostMessageW(Some(ctrl), WM_LW_MUTE, WPARAM(usize::from(muted)), LPARAM(0));
                }
            }
        } else {
            self.paused = paused;
            self.muted = muted;
        }
    }

    /// Force a clean restart of the live wallpaper worker (e.g. user clicked Restart or display reset).
    pub fn restart(&mut self, enabled: bool, path: &str, paused: bool, muted: bool) {
        self.stop();
        self.sync(enabled, path, paused, muted);
    }

    /// Ask the live worker to re-attach to `WorkerW` (for example after Explorer restarts).
    pub fn reattach(&self) {
        if let Some(ctrl) = self.control_hwnd() {
            unsafe {
                let _ = PostMessageW(Some(ctrl), WM_LW_REATTACH, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn spawn(&mut self, path: &str, paused: bool, muted: bool) {
        let Ok(exe) = std::env::current_exe() else { return };
        let mut cmd = Command::new(exe);
        cmd.arg("--wallpaper").arg("--parent").arg(self.parent_pid.to_string());
        if paused {
            cmd.arg("--paused");
        }
        if !muted {
            cmd.arg("--unmuted");
        }
        cmd.arg(path);
        if let Ok(child) = cmd.spawn() {
            self.child = Some(child);
            self.path = path.to_string();
            self.paused = paused;
            self.muted = muted;
        }
    }

    pub fn stop(&mut self) {
        self.reap();
        let Some(mut child) = self.child.take() else {
            self.path.clear();
            return;
        };
        if let Some(ctrl) = self.control_hwnd() {
            unsafe {
                let _ = SendMessageTimeoutW(ctrl, WM_CLOSE, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 500, None);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
            }
        }
        self.path.clear();
    }
}

impl Drop for Controller {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Isolated `--wallpaper` worker process
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq, Eq)]
struct WorkerArgs {
    parent_pid: u32,
    paused: bool,
    muted: bool,
    video_path: PathBuf,
}

fn parse_worker_args(args: &[String]) -> Option<WorkerArgs> {
    let mut parent_pid = 0u32;
    let mut paused = false;
    let mut muted = true;
    let mut video_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--parent" => {
                i += 1;
                parent_pid = args.get(i)?.parse().ok()?;
            }
            "--paused" => paused = true,
            "--unmuted" => muted = false,
            other if !other.starts_with("--") && video_path.is_none() => {
                video_path = Some(PathBuf::from(other));
            }
            _ => {}
        }
        i += 1;
    }
    let video_path = video_path?;
    if !is_video_path(&video_path.to_string_lossy()) {
        return None;
    }
    Some(WorkerArgs { parent_pid, paused, muted, video_path })
}

#[implement(IMFMediaEngineNotify)]
struct EngineNotify {
    notify_hwnd: usize,
}

impl IMFMediaEngineNotify_Impl for EngineNotify_Impl {
    fn EventNotify(&self, event: u32, _param1: usize, _param2: u32) -> windows::core::Result<()> {
        if event == MF_MEDIA_ENGINE_EVENT_LOADEDDATA.0 as u32 || event == MF_MEDIA_ENGINE_EVENT_CANPLAY.0 as u32 {
            let hwnd = HWND(self.notify_hwnd as *mut _);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_PLAYER_READY, WPARAM(0), LPARAM(0));
            }
        }
        Ok(())
    }
}

struct VideoPlayer {
    mf_started: bool,
    engine: Option<IMFMediaEngine>,
    swap_chain: Option<IDXGISwapChain1>,
    device: Option<ID3D11Device>,
    video_hwnd: HWND,
    notify_hwnd: HWND,
    width: i32,
    height: i32,
}

impl VideoPlayer {
    fn new(video_hwnd: HWND, notify_hwnd: HWND) -> Self {
        let mf_started = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.is_ok();
        let (device, swap_chain) = if mf_started { init_d3d11_and_swapchain(video_hwnd).map(|(d, s)| (Some(d), Some(s))).unwrap_or((None, None)) } else { (None, None) };
        let (width, height) = client_size(video_hwnd);
        Self { mf_started, engine: None, swap_chain, device, video_hwnd, notify_hwnd, width, height }
    }

    fn open(&mut self, path: &Path, muted: bool, start_playing: bool) -> bool {
        self.close();
        let Some(dev) = &self.device else {
            return false;
        };
        if !self.mf_started || !path.is_file() {
            return false;
        }
        unsafe {
            let mut reset_token = 0u32;
            let mut dxgi_mgr = None;
            if MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_mgr).is_err() {
                return false;
            }
            let Some(dxgi_mgr) = dxgi_mgr else {
                return false;
            };
            if dxgi_mgr.ResetDevice(dev, reset_token).is_err() {
                return false;
            }

            let mut attrs = None;
            if MFCreateAttributes(&mut attrs, 4).is_err() {
                return false;
            }
            let Some(attrs) = attrs else {
                return false;
            };
            let notify: IMFMediaEngineNotify = EngineNotify { notify_hwnd: self.notify_hwnd.0 as usize }.into();
            if attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &dxgi_mgr).is_err()
                || attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify).is_err()
                || attrs.SetUINT32(&MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32).is_err()
            {
                return false;
            }

            let Ok(factory): windows::core::Result<IMFMediaEngineClassFactory> = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER) else {
                return false;
            };
            let Ok(engine) = factory.CreateInstance(0, &attrs) else {
                return false;
            };

            let _ = engine.SetLoop(true);
            let _ = engine.SetMuted(muted);
            let _ = engine.SetAutoPlay(start_playing);
            let url = BSTR::from(path.to_string_lossy().as_ref());
            if engine.SetSource(&url).is_err() {
                let _ = engine.Shutdown();
                return false;
            }
            let _ = engine.Load();
            self.engine = Some(engine);
            true
        }
    }

    fn play(&self) {
        if let Some(e) = &self.engine {
            unsafe {
                let _ = e.Play();
            }
        }
    }

    fn pause(&self) {
        if let Some(e) = &self.engine {
            unsafe {
                let _ = e.Pause();
            }
        }
    }

    fn set_mute(&self, muted: bool) {
        if let Some(e) = &self.engine {
            unsafe {
                let _ = e.SetMuted(muted);
            }
        }
    }

    fn resize(&mut self) {
        let (w, h) = client_size(self.video_hwnd);
        if w <= 0 || h <= 0 || (w == self.width && h == self.height) {
            return;
        }
        self.width = w;
        self.height = h;
        if let Some(sc) = &self.swap_chain {
            unsafe {
                let _ = sc.ResizeBuffers(0, w as u32, h as u32, DXGI_FORMAT_B8G8R8A8_UNORM, Default::default());
            }
            self.render_frame(true);
        }
    }

    fn tick_frame(&self) {
        self.render_frame(false);
    }

    fn update_video(&self) {
        self.render_frame(true);
    }

    fn render_frame(&self, force: bool) {
        let (Some(e), Some(sc)) = (&self.engine, &self.swap_chain) else {
            return;
        };
        unsafe {
            let ready = matches!(e.OnVideoStreamTick(), Ok(pts) if pts >= 0);
            if !ready && !force {
                return;
            }
            if !e.HasVideo().as_bool() {
                return;
            }
            let Ok(backbuffer): windows::core::Result<ID3D11Texture2D> = sc.GetBuffer(0) else {
                return;
            };
            let dst = RECT { left: 0, top: 0, right: self.width.max(1), bottom: self.height.max(1) };
            let black = MFARGB { rgbBlue: 0, rgbGreen: 0, rgbRed: 0, rgbAlpha: 255 };
            if e.TransferVideoFrame(&backbuffer, None, &dst, Some(&black)).is_ok() {
                let _ = sc.Present(1, DXGI_PRESENT(0));
            }
        }
    }

    fn close(&mut self) {
        if let Some(e) = self.engine.take() {
            unsafe {
                let _ = e.Shutdown();
            }
        }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.close();
        self.swap_chain.take();
        self.device.take();
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
}

fn init_d3d11_and_swapchain(hwnd: HWND) -> Option<(ID3D11Device, IDXGISwapChain1)> {
    unsafe {
        let mut dev = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        D3D11CreateDevice(None, D3D_DRIVER_TYPE_HARDWARE, Default::default(), flags, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).ok()?;
        let dev = dev?;
        if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        let dxgi_dev: IDXGIDevice = dev.cast().ok()?;
        let adapter = dxgi_dev.GetAdapter().ok()?;
        let factory: IDXGIFactory2 = adapter.GetParent().ok()?;

        let (w, h) = client_size(hwnd);
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w as u32,
            Height: h as u32,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let sc = factory.CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None).ok()?;
        Some((dev, sc))
    }
}

unsafe extern "system" fn find_defview_parent(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    unsafe {
        if let Ok(defview) = FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), None) {
            if !defview.0.is_null() {
                *(lparam.0 as *mut HWND) = hwnd;
                return windows::core::BOOL(0);
            }
        }
        windows::core::BOOL(1)
    }
}

fn find_desktop_host() -> Option<HWND> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), None).ok().filter(|h| !h.0.is_null())?;
        let mut res = 0usize;
        let _ = SendMessageTimeoutW(progman, 0x052C, WPARAM(0xD), LPARAM(0x1), SMTO_NORMAL, 1000, Some(&mut res));

        let mut defview_parent = HWND::default();
        let _ = EnumWindows(Some(find_defview_parent), LPARAM(&mut defview_parent as *mut HWND as isize));

        if !defview_parent.0.is_null() {
            if let Ok(workerw) = FindWindowExW(None, Some(defview_parent), w!("WorkerW"), None) {
                if !workerw.0.is_null() {
                    return Some(workerw);
                }
            }
        }
        Some(progman)
    }
}

fn attach_and_size(child: HWND) -> bool {
    let Some(host) = find_desktop_host() else {
        return false;
    };
    unsafe {
        let style = GetWindowLongPtrW(child, GWL_STYLE) as u32;
        let new_style = (style & !WS_POPUP.0) | WS_CHILD.0 | WS_VISIBLE.0 | WS_CLIPSIBLINGS.0;
        SetWindowLongPtrW(child, GWL_STYLE, new_style as isize);

        let ex = GetWindowLongPtrW(child, GWL_EXSTYLE) as u32;
        SetWindowLongPtrW(child, GWL_EXSTYLE, (ex | WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0) as isize);

        let _ = SetParent(child, Some(host));

        let w = GetSystemMetrics(SM_CXSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYSCREEN).max(1);
        let mut pt = POINT { x: 0, y: 0 };
        let _ = MapWindowPoints(None, Some(host), std::slice::from_mut(&mut pt));
        let _ = SetWindowPos(child, None, pt.x, pt.y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    true
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn is_fullscreen_busy(own_wall: HWND, parent_pid: u32) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == own_wall || !IsWindowVisible(fg).as_bool() || IsIconic(fg).as_bool() {
            return false;
        }
        if parent_pid != 0 {
            let mut fg_pid = 0u32;
            GetWindowThreadProcessId(fg, Some(&mut fg_pid));
            if fg_pid == parent_pid {
                return false;
            }
        }
        let cls = class_name(fg);
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return false;
        }
        let mut wr = RECT::default();
        if GetWindowRect(fg, &mut wr).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        rect_covers_monitor(wr, mi.rcMonitor)
    }
}

struct WorkerState {
    wall_hwnd: HWND,
    ctrl_hwnd: HWND,
    parent_pid: u32,
    parent_handle: Option<HANDLE>,
    taskbar_created: u32,
    player: VideoPlayer,
    has_video: bool,
    parent_paused: bool,
    fs_busy: bool,
    muted: bool,
}

thread_local! {
    static WORKER: RefCell<Option<WorkerState>> = const { RefCell::new(None) };
}

fn with_worker<R>(f: impl FnOnce(&mut WorkerState) -> R) -> Option<R> {
    WORKER.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn sync_worker_playback(st: &WorkerState) {
    if should_play(st.has_video, st.parent_paused, st.fs_busy) {
        st.player.play();
        unsafe {
            let _ = SetTimer(Some(st.wall_hwnd), TIMER_FRAME, FRAME_POLL_MS, None);
        }
    } else {
        unsafe {
            let _ = KillTimer(Some(st.wall_hwnd), TIMER_FRAME);
        }
        st.player.pause();
    }
}

fn parent_alive(handle: Option<HANDLE>) -> bool {
    let Some(h) = handle else { return true };
    unsafe { WaitForSingleObject(h, 0) == WAIT_TIMEOUT }
}

unsafe extern "system" fn worker_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let taskbar_created = with_worker(|st| st.taskbar_created).unwrap_or(0);
    if taskbar_created != 0 && msg == taskbar_created {
        attach_and_size(hwnd);
        with_worker(|st| st.player.resize());
        return LRESULT(0);
    }
    match msg {
        WM_LW_PAUSE => {
            with_worker(|st| {
                st.parent_paused = wp.0 != 0;
                sync_worker_playback(st);
            });
            LRESULT(0)
        }
        WM_LW_MUTE => {
            with_worker(|st| {
                st.muted = wp.0 != 0;
                st.player.set_mute(st.muted);
            });
            LRESULT(0)
        }
        WM_LW_REATTACH | WM_DISPLAYCHANGE | WM_SIZE => {
            attach_and_size(hwnd);
            with_worker(|st| st.player.resize());
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_GUARD => {
            let mut should_close = false;
            with_worker(|st| {
                if !parent_alive(st.parent_handle) {
                    should_close = true;
                    return;
                }
                let busy = is_fullscreen_busy(st.wall_hwnd, st.parent_pid);
                if busy != st.fs_busy {
                    st.fs_busy = busy;
                    sync_worker_playback(st);
                }
            });
            if should_close {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_FRAME => {
            with_worker(|st| {
                if should_play(st.has_video, st.parent_paused, st.fs_busy) {
                    st.player.tick_frame();
                }
            });
            LRESULT(0)
        }
        WM_PLAYER_READY => {
            with_worker(|st| {
                st.player.set_mute(st.muted);
                sync_worker_playback(st);
                st.player.update_video();
            });
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            with_worker(|st| st.player.update_video());
            unsafe {
                let _ = ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_GUARD);
                let _ = KillTimer(Some(hwnd), TIMER_FRAME);
            }
            WORKER.with(|s| {
                if let Some(st) = s.borrow_mut().take() {
                    if !st.ctrl_hwnd.0.is_null() {
                        unsafe {
                            let _ = DestroyWindow(st.ctrl_hwnd);
                        }
                    }
                    if let Some(h) = st.parent_handle {
                        unsafe {
                            let _ = CloseHandle(h);
                        }
                    }
                }
            });
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

unsafe extern "system" fn ctrl_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_LW_PAUSE | WM_LW_MUTE | WM_LW_REATTACH | WM_CLOSE => {
            let wall = HWND(unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut std::ffi::c_void);
            if !wall.0.is_null() {
                unsafe {
                    let _ = PostMessageW(Some(wall), msg, wp, lp);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Entrypoint for `superbar.exe --wallpaper --parent <pid> [--paused] [--unmuted] <video_path>`.
pub fn run_worker(args: &[String]) {
    let Some(parsed) = parse_worker_args(args) else { return };
    if !parsed.video_path.is_file() {
        return;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let parent_handle = if parsed.parent_pid != 0 {
            match OpenProcess(PROCESS_SYNCHRONIZE, false, parsed.parent_pid) {
                Ok(h) if !h.is_invalid() => Some(h),
                _ => {
                    CoUninitialize();
                    return;
                }
            }
        } else {
            None
        };

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let canvas_class = w!("SuperBar.LiveWall.Canvas");
        let wc = WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(worker_wndproc), hInstance: hinst.into(), lpszClassName: canvas_class, ..Default::default() };
        RegisterClassExW(&wc);

        let ctrl_name = HSTRING::from(control_class_name(parsed.parent_pid));
        let cwc = WNDCLASSEXW { cbSize: size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(ctrl_wndproc), hInstance: hinst.into(), lpszClassName: PCWSTR(ctrl_name.as_ptr()), ..Default::default() };
        RegisterClassExW(&cwc);

        let hwnd =
            CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, canvas_class, w!("SuperBar Live Wallpaper"), WS_POPUP, 0, 0, 1920, 1080, None, None, Some(hinst.into()), None).unwrap_or_default();
        if hwnd.0.is_null() {
            if let Some(h) = parent_handle {
                let _ = CloseHandle(h);
            }
            CoUninitialize();
            return;
        }

        let ctrl_hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, PCWSTR(ctrl_name.as_ptr()), PCWSTR(ctrl_name.as_ptr()), WS_POPUP, 0, 0, 0, 0, None, None, Some(hinst.into()), None)
            .unwrap_or_default();
        if !ctrl_hwnd.0.is_null() {
            SetWindowLongPtrW(ctrl_hwnd, GWLP_USERDATA, hwnd.0 as isize);
        }

        attach_and_size(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        let mut player = VideoPlayer::new(hwnd, hwnd);
        let fs_busy = is_fullscreen_busy(hwnd, parsed.parent_pid);
        let play_now = should_play(true, parsed.paused, fs_busy);
        let opened = player.open(&parsed.video_path, parsed.muted, play_now);
        if !opened {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));

        let st = WorkerState {
            wall_hwnd: hwnd,
            ctrl_hwnd,
            parent_pid: parsed.parent_pid,
            parent_handle,
            taskbar_created,
            player,
            has_video: opened,
            parent_paused: parsed.paused,
            fs_busy,
            muted: parsed.muted,
        };
        WORKER.with(|s| {
            *s.borrow_mut() = Some(st);
        });
        let _ = SetTimer(Some(hwnd), TIMER_GUARD, GUARD_POLL_MS, None);
        if opened && play_now {
            let _ = SetTimer(Some(hwnd), TIMER_FRAME, FRAME_POLL_MS, None);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        CoUninitialize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_video_extensions_and_worker_args() {
        assert!(is_video_path(r"C:\Videos\loop.MP4"));
        assert!(is_video_path("clip.webm"));
        assert!(!is_video_path("photo.png"));
        assert!(!is_video_path(""));

        let args = vec!["--parent".into(), "4242".into(), "--paused".into(), r"D:\wall\sky.mp4".into()];
        let parsed = parse_worker_args(&args).unwrap();
        assert_eq!(parsed, WorkerArgs { parent_pid: 4242, paused: true, muted: true, video_path: PathBuf::from(r"D:\wall\sky.mp4") });

        let invalid = vec!["--parent".into(), "4242".into(), r"D:\wall\pic.jpg".into()];
        assert!(parse_worker_args(&invalid).is_none());
    }

    #[test]
    fn playback_and_controller_pause_policy() {
        assert!(!controller_paused(false, false, true));
        assert!(controller_paused(true, false, true));
        assert!(controller_paused(false, true, true));
        assert!(controller_paused(false, false, false));

        assert!(should_play(true, false, false));
        assert!(!should_play(true, true, false));
        assert!(!should_play(true, false, true));
        assert!(!should_play(false, false, false));
    }

    #[test]
    fn covers_monitor_bounds() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(rect_covers_monitor(mon, mon));
        assert!(rect_covers_monitor(RECT { left: -8, top: -8, right: 1928, bottom: 1088 }, mon));
        assert!(!rect_covers_monitor(RECT { left: 0, top: 0, right: 1920, bottom: 1040 }, mon));
    }
}
