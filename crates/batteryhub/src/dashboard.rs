//! Device dashboard: one window per device with its level, charging state, connection, the
//! battery history of the last 7 days (charts with charging marked), charge / discharge sessions
//! and statistics. Opened from the device's right-click menu.
//!
//! It runs as its own short-lived process (`batteryhub-taskbar.exe --dashboard <tab> <device>`),
//! so the taskbar program keeps its small footprint and gets back nothing to free when it closes.
//! It reads the history file; the taskbar program sends it fresh readings (WM_COPYDATA) and tells
//! it when the history file was written. Painting happens only when something changed, the
//! timer runs only while an animation runs, and the hover crosshair redraws just the chart.
use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_F5, VK_SHIFT, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::device::{AWAITING_REPORT_LABEL, DeviceKind, DeviceStatus};
use crate::gui::{self, Buffer, Face, Fonts, Hits, Theme, Tween, rect};
use crate::history::{self, Point};
use crate::i18n::{n_, tr, trf};
use crate::stats::{self, Stats, fmt_hours, fmt_rate};

pub const CLASS: PCWSTR = w!("BatteryHub.Dashboard");
/// Posted by the taskbar program: the history file was written (read it again).
pub const WM_DASH_RELOAD: u32 = WM_APP + 30;
/// Posted by the taskbar program: show tab `wparam` and come to the front.
pub const WM_DASH_TAB: u32 = WM_APP + 31;
const COPY_STATUSES: usize = 1;
/// To the taskbar program: delete the measurements of the device whose key is the data.
pub const COPY_RESET: usize = 2;
/// To the taskbar program: a dashboard opened, send it every device now.
pub const COPY_HELLO: usize = 3;
/// To the taskbar program: forget the (disconnected) device whose key is the data: its
/// measurements, settings and entry.
pub const COPY_DELETE: usize = 4;
/// Explicit acknowledgement of deletion. Older taskbar builds returned 1 even when refusing it.
pub const COPY_DELETED: usize = 2;
/// To the taskbar program: remove the device's custom icon and use the built-in one again.
pub const COPY_RESET_ICON: usize = 5;
/// To the taskbar program: trigger an immediate device poll.
pub const COPY_REFRESH: usize = 6;
/// To the taskbar program: reload settings (thresholds / PauseInGames) and repaint.
pub const COPY_SETTINGS_CHANGED: usize = 7;
/// To an open dashboard: switch its selected device to the encoded status line.
const COPY_SELECT_DEVICE: usize = 8;
/// The taskbar program's hidden main window.
const TASKBAR_CLASS: PCWSTR = w!("BatteryHub.Taskbar.Main");
const TIMER_ANIM: usize = 1;
const TIMER_FEEDBACK: usize = 2;
const KEY_PROP: PCWSTR = w!("BatteryHub.DeviceKey");
const SETTINGS_KEY: &str = crate::install::TASKBAR.settings_key;
const EDITION: &str = crate::install::TASKBAR.short;

const TABS: [&str; 3] = [n_("Overview"), n_("History"), n_("Statistics")];
const RANGES: [(&str, u64); 3] = [(n_("24 hours"), 24 * 3600), (n_("3 days"), 3 * 24 * 3600), (n_("7 days"), 7 * 24 * 3600)];
const ID_TAB: u32 = 1; // + tab
const ID_RANGE: u32 = 10; // + range
const ID_RENAME: u32 = 20;
const ID_CHART: u32 = 30;
const ID_RESET: u32 = 25;
const ID_DELETE: u32 = 26;
const ID_RESET_ICON: u32 = 27;
const ID_REFRESH: u32 = 28;
const ID_THRESHOLD: u32 = 29;
const ID_GAME_MODE: u32 = 40;
const ID_THEME: u32 = 41;
const ID_THRESH_DEC: u32 = 42;
const ID_THRESH_INC: u32 = 43;
/// + device in the device bar.
const ID_DEVICE: u32 = 100;

fn anim_ms(ms: f32) -> f32 {
    let mut on: i32 = 1;
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut on as *mut i32 as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    if on == 0 { 1.0 } else { ms }
}

fn pill_tint(t: &Theme) -> f32 {
    if t.dark { 0.12 } else { 0.10 }
}

/// Next valid threshold from `settings::THRESHOLDS`: `dir` -1 decreases, +1 increases, 0 wraps.
fn next_threshold(cur: i32, dir: i32) -> i32 {
    let mut steps = crate::settings::THRESHOLDS;
    steps.sort_unstable();
    let idx = steps.iter().position(|&x| x == cur).unwrap_or_else(|| steps.iter().position(|&x| x >= cur).unwrap_or(steps.len() - 1));
    if dir < 0 {
        steps[idx.saturating_sub(1)]
    } else if dir > 0 {
        steps[(idx + 1).min(steps.len() - 1)]
    } else {
        steps[(idx + 1) % steps.len()]
    }
}

fn theme_from_pref(pref: Option<u32>) -> Theme {
    if pref == Some(1) { Theme::light() } else { Theme::dark() }
}

fn dashboard_theme() -> Theme {
    theme_from_pref(crate::util::reg_get_dword(SETTINGS_KEY, "DashboardTheme"))
}

/// The Device information grid, sized to its translated labels and the available client width.
struct InfoGrid {
    columns: usize,
    cell_width: i32,
    label_width: i32,
    gap: i32,
}

impl InfoGrid {
    fn new(width: i32, label_width: i32, gap: i32, min_value_width: i32) -> Self {
        let columns = (width / (label_width + 2 * gap + min_value_width)).clamp(1, 3);
        let cell_width = width.max(0) / columns;
        let gap = gap.min(cell_width / 4);
        let value_room = min_value_width.min(cell_width / 2);
        let label_width = label_width.min((cell_width - 2 * gap - value_room).max(0));
        Self { columns: columns as usize, cell_width, label_width, gap }
    }

    fn text_rects(&self, x: i32, y: i32, height: i32) -> (RECT, RECT) {
        let value_offset = self.label_width + self.gap;
        let value_width = self.cell_width - value_offset - self.gap;
        (rect(x, y, self.label_width, height), rect(x + value_offset, y, value_width, height))
    }
}

// ---- status passed between the processes -------------------------------------------------------

const SEP: char = '\u{1F}';

/// One device's status (and the name it reports itself, when the user renamed it) as one line.
pub fn encode_status(s: &DeviceStatus, reported: &str) -> String {
    let clean = |t: &str| t.replace([SEP, '\n'], " ");
    let kind = s.kind as u8;
    let hw = s.hw.map(|(v, p)| format!("{v:04X}:{p:04X}")).unwrap_or_default();
    let buds = s.buds.map(|b| format!("{},{},{},{}", b.left, b.left_charging as u8, b.right, b.right_charging as u8)).unwrap_or_default();
    [
        clean(&s.key),
        clean(&s.name),
        clean(reported),
        clean(&s.via),
        kind.to_string(),
        s.percent.to_string(),
        clean(&s.detail),
        clean(&s.level_text),
        (s.charging as u8).to_string(),
        (s.full as u8).to_string(),
        (s.asleep as u8).to_string(),
        (s.connected as u8).to_string(),
        s.millivolts.to_string(),
        hw,
        buds,
        s.dock_percent.map(|p| p.to_string()).unwrap_or_default(),
        (s.is_charging_estimated() as u8).to_string(),
        (s.awaiting_report as u8).to_string(),
        s.measured_at.map(|at| at.to_string()).unwrap_or_default(),
    ]
    .join(&SEP.to_string())
}

/// Reads a line of `encode_status`: (status, reported name).
pub fn decode_status(line: &str) -> Option<(DeviceStatus, String)> {
    let f: Vec<&str> = line.split(SEP).collect();
    if f.len() < 14 || f[0].is_empty() {
        return None;
    }
    let kind = match f[4].parse::<u8>().ok()? {
        1 => DeviceKind::Mouse,
        2 => DeviceKind::Headset,
        3 => DeviceKind::Keyboard,
        4 => DeviceKind::Gamepad,
        5 => DeviceKind::Phone,
        6 => DeviceKind::Microphone,
        7 => DeviceKind::Earbuds,
        8 => DeviceKind::Speaker,
        _ => DeviceKind::Other,
    };
    let hw = f[13].split_once(':').and_then(|(v, p)| Some((u16::from_str_radix(v, 16).ok()?, u16::from_str_radix(p, 16).ok()?)));
    let buds = f.get(14).and_then(|b| {
        let v: Vec<i32> = b.split(',').filter_map(|x| x.parse().ok()).collect();
        (v.len() == 4).then(|| crate::device::Buds { left: v[0], left_charging: v[1] == 1, right: v[2], right_charging: v[3] == 1, case: None })
    });
    let s = DeviceStatus {
        key: f[0].into(),
        buds,
        dock_percent: f.get(15).and_then(|p| p.parse().ok()),
        name: f[1].into(),
        via: f[3].into(),
        kind,
        percent: f[5].parse().unwrap_or(-1),
        detail: f[6].into(),
        level_text: f[7].into(),
        charging: f[8] == "1",
        charging_estimated: f.get(16) == Some(&"1"),
        awaiting_report: f.get(17) == Some(&"1"),
        measured_at: f.get(18).and_then(|at| at.parse().ok()),
        full: f[9] == "1",
        asleep: f[10] == "1",
        connected: f[11] == "1",
        millivolts: f[12].parse().unwrap_or(0),
        hw,
        ..Default::default()
    };
    Some((s, f[2].to_string()))
}

/// The question asked before a device's measurements are deleted.
pub fn reset_question(name: &str) -> String {
    trf(
        "Delete all measurements of {name}?\n\nIts battery history, charging and discharge sessions and statistics are deleted, and BatteryHub starts measuring it again from now. This cannot be undone.",
        &[("name", name)],
    )
}

/// The question asked before a disconnected device is deleted.
pub fn delete_question(name: &str) -> String {
    trf(
        "Delete {name}?\n\nIts battery history, statistics and settings are deleted and BatteryHub forgets the device. If it connects again, it shows up as a new device. This cannot be undone.",
        &[("name", name)],
    )
}

/// Forgets a device: through the taskbar program (it owns the history and the device list), or in
/// the history file and the settings when it does not run.
fn delete_device(from: HWND, key: &str) -> std::io::Result<()> {
    if let Some(main) = taskbar_window() {
        return request_history_change(main, from, COPY_DELETE, key);
    }
    remove_saved_measurements(&history::History::path(EDITION), SETTINGS_KEY, key)?;
    crate::settings::forget_device(SETTINGS_KEY, key);
    Ok(())
}

/// Removes a device's custom icon. The taskbar program owns the setting and its image cache, so
/// it is asked first; this process only drops its own copy of the image.
fn reset_icon(from: HWND, key: &str) {
    let old = crate::settings::icon_file(SETTINGS_KEY, key);
    if let Some(path) = &old {
        crate::custom_icon::forget(path);
    }
    if !send_to_taskbar(from, COPY_RESET_ICON, key.as_bytes()) {
        crate::settings::clear_icon_file(SETTINGS_KEY, key);
    }
}

fn taskbar_window() -> Option<HWND> {
    unsafe { FindWindowW(TASKBAR_CLASS, None).ok().filter(|&h| crate::install::is_same_exe_window(h)) }
}

fn send_to_taskbar(from: HWND, kind: usize, data: &[u8]) -> bool {
    let Some(main) = taskbar_window() else { return false };
    request_taskbar(main, from, kind, data).is_some()
}

fn request_taskbar(main: HWND, from: HWND, kind: usize, data: &[u8]) -> Option<usize> {
    let cds = COPYDATASTRUCT { dwData: kind, cbData: data.len() as u32, lpData: data.as_ptr() as *mut c_void };
    let mut result = 0;
    let sent = unsafe { SendMessageTimeoutW(main, WM_COPYDATA, WPARAM(from.0 as usize), LPARAM(&cds as *const _ as isize), SMTO_ABORTIFHUNG, 2000, Some(&mut result)).0 };
    (sent != 0).then_some(result)
}

/// Deletes a device's measurements: through the taskbar program (it owns the history), or in the
/// file itself when it does not run.
fn reset_measurements(from: HWND, key: &str) -> std::io::Result<()> {
    if let Some(main) = taskbar_window() {
        return request_history_change(main, from, COPY_RESET, key);
    }
    remove_saved_measurements(&history::History::path(EDITION), SETTINGS_KEY, key)
}

fn request_history_change(main: HWND, from: HWND, kind: usize, key: &str) -> std::io::Result<()> {
    let acknowledgement = if kind == COPY_DELETE { COPY_DELETED } else { 1 };
    if request_taskbar(main, from, kind, key.as_bytes()) == Some(acknowledgement) {
        return Ok(());
    }
    // The operation may have been refused or the taskbar may have timed out.
    Err(std::io::Error::from_raw_os_error(windows::Win32::Foundation::ERROR_RETRY.0 as i32))
}

pub fn show_history_error(from: HWND, error: &std::io::Error) {
    unsafe {
        MessageBoxW(
            Some(from),
            &HSTRING::from(error.to_string()),
            &HSTRING::from(tr("Battery history")),
            MB_OK | MB_ICONWARNING,
        );
    }
}

fn remove_saved_measurements(path: &Path, settings_key: &str, key: &str) -> std::io::Result<()> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut h = history::History::decode(&bytes);
    let connections = crate::settings::connection_keys(&crate::settings::merged_targets(settings_key), key);
    if h.remove_connections(&connections) {
        h.save_to(path)?;
    }
    Ok(())
}

/// The user's own icon for a device, decoded at the requested size (#476). The dashboard is a
/// separate process, so it reads the same registry setting the taskbar program uses.
fn custom_icon(key: &str, size: i32) -> Option<crate::custom_icon::Sprite> {
    let path = crate::settings::icon_file(SETTINGS_KEY, key)?;
    crate::custom_icon::load(&path, size.max(1) as u32)
}

/// Earbuds icon: two buds (head and stem) centred on (cx, cy), `size` px tall; a bud that is not
/// reported is faint.
#[allow(clippy::too_many_arguments)]
fn draw_buds(b: &mut Buffer, cx: f32, cy: f32, size: f32, c: COLORREF, left: bool, right: bool) {
    let n = size.round() as i32;
    let a = crate::gui::earbuds_icon(n, left, right);
    let (top, bottom) = crate::gui::EARBUDS_INK;
    let y = cy - n as f32 * (top + bottom) / 2.0;
    b.mask((cx - n as f32 / 2.0).round() as i32, y.round() as i32, n, &a, c);
}

// ---- used by the taskbar program ---------------------------------------------------------------

fn dashboards() -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        let mut after: Option<HWND> = None;
        while let Ok(h) = FindWindowExW(None, after, CLASS, None) {
            if h.0.is_null() {
                break;
            }
            after = Some(h);
            if crate::install::is_same_exe_window(h) {
                out.push(h);
            }
        }
    }
    out
}

pub fn any_open() -> bool {
    !dashboards().is_empty()
}

pub fn notify_history_changed() {
    for h in dashboards() {
        unsafe {
            let _ = PostMessageW(Some(h), WM_DASH_RELOAD, WPARAM(0), LPARAM(0));
        }
    }
}

type StatusSnapshot = (usize, Vec<(DeviceStatus, String)>);

struct StatusDelivery {
    running: bool,
    latest: Option<StatusSnapshot>,
}

static STATUS_DELIVERY: std::sync::Mutex<StatusDelivery> = std::sync::Mutex::new(StatusDelivery { running: false, latest: None });

/// Queues the latest snapshot without waiting for another process's windows.
pub fn send_statuses(from: HWND, list: Vec<(DeviceStatus, String)>) {
    let mut delivery = STATUS_DELIVERY.lock().unwrap_or_else(|e| e.into_inner());
    delivery.latest = Some((from.0 as usize, list));
    if delivery.running { return; }
    delivery.running = true;
    std::thread::spawn(|| loop {
        let snapshot = {
            let mut delivery = STATUS_DELIVERY.lock().unwrap_or_else(|e| e.into_inner());
            let Some(snapshot) = delivery.latest.take() else {
                delivery.running = false;
                return;
            };
            snapshot
        };
        deliver_statuses(snapshot);
    });
}

fn deliver_statuses((from, list): StatusSnapshot) {
    let all = dashboards();
    if all.is_empty() {
        return;
    }
    let text: String = list.iter().map(|(s, r)| encode_status(s, r)).collect::<Vec<_>>().join("\n");
    let bytes = text.into_bytes();
    let cds = COPYDATASTRUCT { dwData: COPY_STATUSES, cbData: bytes.len() as u32, lpData: bytes.as_ptr() as *mut c_void };
    for h in all {
        unsafe {
            // A dashboard that hangs must not stall the taskbar: time out after 200 ms.
            let _ = SendMessageTimeoutW(h, WM_COPYDATA, WPARAM(from), LPARAM(&cds as *const _ as isize), SMTO_ABORTIFHUNG, 200, None);
        }
    }
}

/// Opens the dashboard on `tab` showing `s`, reusing any already-open dashboard window.
pub fn open(s: &DeviceStatus, reported: &str, tab: u8) {
    let bytes = encode_status(s, reported).into_bytes();
    let cds = COPYDATASTRUCT { dwData: COPY_SELECT_DEVICE, cbData: bytes.len() as u32, lpData: bytes.as_ptr() as *mut c_void };
    let sender = taskbar_window().map_or(0, |w| w.0 as usize);
    for h in dashboards() {
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(h, Some(&mut pid));
            let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
            let sent = SendMessageTimeoutW(h, WM_COPYDATA, WPARAM(sender), LPARAM(&cds as *const _ as isize), SMTO_ABORTIFHUNG, 500, None).0;
            if sent != 0 {
                let _ = PostMessageW(Some(h), WM_DASH_TAB, WPARAM(tab as usize), LPARAM(0));
                return;
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--dashboard").arg(tab.to_string()).arg(encode_status(s, reported)).spawn();
    }
}

// ---- local time --------------------------------------------------------------------------------

/// Local wall-clock time of a unix time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Local {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
    /// 0 = Sunday.
    pub weekday: u16,
}

type ZoneCache = std::sync::Mutex<Option<(std::time::Instant, windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION)>>;
static TZ: ZoneCache = std::sync::Mutex::new(None);

/// The time zone set in Windows now, re-read at most once a minute (and at once after
/// `time_zone_changed`), so moving to another zone or a DST switch shows without a restart.
fn time_zone() -> Option<windows::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION> {
    use windows::Win32::System::Time::{DYNAMIC_TIME_ZONE_INFORMATION, GetDynamicTimeZoneInformation, TIME_ZONE_ID_INVALID};
    let mut g = TZ.lock().ok()?;
    if let Some((at, tz)) = g.as_ref()
        && at.elapsed().as_secs() < 60
    {
        return Some(*tz);
    }
    let mut tz = DYNAMIC_TIME_ZONE_INFORMATION::default();
    if unsafe { GetDynamicTimeZoneInformation(&mut tz) } == TIME_ZONE_ID_INVALID {
        *g = None;
        return None;
    }
    *g = Some((std::time::Instant::now(), tz));
    Some(tz)
}

/// Windows' time or time zone changed (WM_TIMECHANGE): the next conversion reads the zone again.
pub fn time_zone_changed() {
    if let Ok(mut g) = TZ.lock() {
        *g = None;
    }
}

/// Local date and time of `t`. Every time is stored in UTC (Unix seconds): only showing it turns it
/// into the zone Windows is set to now, with that zone's daylight-saving rules for `t`'s year, so
/// readings stay right after moving to another country or a DST switch.
pub fn local(t: u64) -> Local {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime, SystemTimeToTzSpecificLocalTimeEx};
    let ft_val = (t + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ft_val as u32, dwHighDateTime: (ft_val >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        let ok = FileTimeToSystemTime(&ft, &mut utc).is_ok()
            && match time_zone() {
                Some(tz) => SystemTimeToTzSpecificLocalTimeEx(Some(&tz), &utc, &mut loc).is_ok(),
                None => SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc).is_ok(),
            };
        if !ok {
            loc = utc;
        }
    }
    Local { year: loc.wYear, month: loc.wMonth, day: loc.wDay, hour: loc.wHour, minute: loc.wMinute, second: loc.wSecond, weekday: loc.wDayOfWeek }
}

/// Unix time of the local midnight that starts the day of `t`.
pub fn local_midnight(t: u64) -> u64 {
    let l = local(t);
    t - (l.hour as u64 * 3600 + l.minute as u64 * 60 + l.second as u64)
}

const DAYS: [&str; 7] = [n_("Sun"), n_("Mon"), n_("Tue"), n_("Wed"), n_("Thu"), n_("Fri"), n_("Sat")];

/// "14:02" today, "Tue 14:02" within a week, else "Nov 17 14:02".
pub fn fmt_when(t: u64, now: u64) -> String {
    let l = local(t);
    if local_midnight(t) == local_midnight(now) {
        format!("{:02}:{:02}", l.hour, l.minute)
    } else if now.saturating_sub(t) < 6 * 86_400 {
        format!("{} {:02}:{:02}", tr(DAYS[l.weekday as usize % 7]), l.hour, l.minute)
    } else {
        const MONTHS: [&str; 12] =
            [n_("Jan"), n_("Feb"), n_("Mar"), n_("Apr"), n_("May"), n_("Jun"), n_("Jul"), n_("Aug"), n_("Sep"), n_("Oct"), n_("Nov"), n_("Dec")];
        let date = trf("{month} {day}", &[("month", &tr(MONTHS[(l.month as usize).clamp(1, 12) - 1])), ("day", &l.day.to_string())]);
        format!("{date} {:02}:{:02}", l.hour, l.minute)
    }
}

/// "5 min ago", "3 h ago", "2 d ago".
pub fn fmt_ago(t: u64, now: u64) -> String {
    let s = now.saturating_sub(t);
    if s < 90 {
        tr("just now")
    } else if s < 3600 {
        trf("{time} ago", &[("time", &format!("{} {}", s / 60, tr("min")))])
    } else if s < 48 * 3600 {
        trf("{time} ago", &[("time", &format!("{} {}", s / 3600, tr("h")))])
    } else {
        trf("{time} ago", &[("time", &format!("{} {}", s / 86_400, tr("d")))])
    }
}

// ---- the window --------------------------------------------------------------------------------

struct Dash {
    hwnd: HWND,
    theme: Theme,
    s: f32,
    fonts: Fonts,
    /// Everything except the hover crosshair; repainted only when `dirty`.
    base: Option<Buffer>,
    dirty: bool,
    /// The chart area with the crosshair, while the mouse is over the chart.
    overlay: Option<Buffer>,
    status: DeviceStatus,
    reported: String,
    /// Current and previously seen devices (status, reported name), in strip order.
    devices: Vec<(DeviceStatus, String)>,
    series: Vec<Point>,
    /// Earbuds: each bud's own history (empty otherwise).
    series_l: Vec<Point>,
    series_r: Vec<Point>,
    stats: Stats,
    tab: usize,
    range: usize,
    /// x of the tab underline, and the chart drawing itself in from the left.
    underline: Tween,
    underline_w: Tween,
    reveal: Tween,
    hits: Hits,
    hover: Option<u32>,
    pressed: Option<u32>,
    tracking: bool,
    sidebar_top_idx: usize,
    sidebar_max_visible: usize,
    sidebar_list_rect: RECT,
    refreshed_at: Option<std::time::Instant>,
    /// The charts' plot areas (px), time ranges and series (0 device, 1 left bud, 2 right bud).
    charts: Vec<(RECT, u64, u64, u8)>,
    mouse: Option<POINT>,
}

thread_local! {
    static DASH: RefCell<Option<Dash>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Dash) -> R) -> Option<R> {
    DASH.with(|d| d.try_borrow_mut().ok().and_then(|mut d| d.as_mut().map(f)))
}

impl Dash {
    fn new(hwnd: HWND, status: DeviceStatus, reported: String, theme: Theme, s: f32, tab: usize) -> Self {
        Self {
            hwnd,
            theme,
            s,
            fonts: Fonts::default(),
            base: None,
            dirty: true,
            overlay: None,
            devices: vec![(status.clone(), reported.clone())],
            status,
            reported,
            series: Vec::new(),
            series_l: Vec::new(),
            series_r: Vec::new(),
            stats: Stats::default(),
            tab,
            range: 0,
            underline: Tween::new(0.0),
            underline_w: Tween::new(0.0),
            reveal: Tween::new(0.0),
            hits: Hits::default(),
            hover: None,
            pressed: None,
            tracking: false,
            sidebar_top_idx: 0,
            sidebar_max_visible: 1,
            sidebar_list_rect: RECT::default(),
            refreshed_at: None,
            charts: Vec::new(),
            mouse: None,
        }
    }

    fn px(&self, v: f32) -> i32 {
        (v * self.s).round() as i32
    }

    fn load_history(&mut self) {
        let h = std::fs::read(history::History::path(EDITION)).map(|b| history::History::decode(&b)).unwrap_or_default();
        // Only this device's points are kept.
        self.series = h.series(&self.status.key);
        self.series_l = h.series(&format!("{}#L", self.status.key));
        self.series_r = h.series(&format!("{}#R", self.status.key));
        self.recompute();
    }

    fn recompute(&mut self) {
        let current = self.status.has_live_state().then_some((self.status.percent, self.status.charging && !self.status.is_full()));
        self.stats = stats::compute(&self.series, current);
        self.dirty = true;
    }

    fn invalidate(&mut self) {
        self.dirty = true;
        if self.hwnd.0.is_null() {
            return;
        }
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn animating(&self) -> bool {
        self.underline.running() || self.underline_w.running() || self.reveal.running()
    }

    fn ensure_selected_visible(&mut self) {
        let Some(idx) = self.devices.iter().position(|(s, _)| s.key == self.status.key) else {
            return;
        };
        let vis = self.sidebar_max_visible.max(1);
        if idx < self.sidebar_top_idx {
            self.sidebar_top_idx = idx;
        } else if idx >= self.sidebar_top_idx + vis {
            self.sidebar_top_idx = idx + 1 - vis;
        }
    }

    fn mark_refreshed(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = SetTimer(Some(self.hwnd), TIMER_FEEDBACK, 1200, None);
            }
        }
        self.refreshed_at = Some(std::time::Instant::now());
        self.invalidate();
    }

    fn set_tab(&mut self, tab: usize) {
        if tab == self.tab || tab >= TABS.len() {
            return;
        }
        self.tab = tab;
        self.reveal = Tween::new(0.0);
        self.reveal.go(1.0, anim_ms(200.0));
        self.start_anim();
        self.invalidate();
    }

    /// Shows another device (clicked in the device bar).
    fn switch_device(&mut self, i: usize) {
        let Some((s, reported)) = self.devices.get(i).cloned() else { return };
        if s.key == self.status.key {
            return;
        }
        self.status = s;
        self.reported = reported;
        self.ensure_selected_visible();
        set_title(self.hwnd, &self.status.name);
        set_key_prop(self.hwnd, &self.status.key);
        self.load_history();
        self.reveal = Tween::new(0.0);
        self.reveal.go(1.0, anim_ms(200.0));
        self.start_anim();
        self.invalidate();
    }

    /// Switches (or refreshes) the selected device when requested from the taskbar strip.
    fn select_device(&mut self, s: DeviceStatus, reported: String) {
        if let Some(slot) = self.devices.iter_mut().find(|(o, _)| o.key == s.key) {
            *slot = (s.clone(), reported.clone());
        } else {
            self.devices.push((s.clone(), reported.clone()));
        }
        if self.status.key == s.key {
            self.status = s;
            self.reported = reported;
            self.ensure_selected_visible();
            self.recompute();
            self.invalidate();
            return;
        }
        self.status = s;
        self.reported = reported;
        self.ensure_selected_visible();
        set_title(self.hwnd, &self.status.name);
        set_key_prop(self.hwnd, &self.status.key);
        self.load_history();
        self.reveal = Tween::new(0.0);
        self.reveal.go(1.0, anim_ms(200.0));
        self.start_anim();
        self.invalidate();
    }

    fn series_of(&self, which: u8) -> &[Point] {
        match which {
            1 => &self.series_l,
            2 => &self.series_r,
            _ => &self.series,
        }
    }

    /// Earbuds with each bud's history: two charts instead of one.
    fn two_charts(&self) -> bool {
        self.status.kind == DeviceKind::Earbuds && (!self.series_l.is_empty() || !self.series_r.is_empty())
    }

    fn start_anim(&self) {
        if self.hwnd.0.is_null() {
            return;
        }
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_ANIM, 15, None);
        }
    }

    fn client(&self) -> (i32, i32) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        (rc.right - rc.left, rc.bottom - rc.top)
    }

    // ---- painting --------------------------------------------------------------------------

    fn render(&mut self) {
        let (w, h) = self.client();
        if self.base.as_ref().is_none_or(|b| b.size() != (w, h)) {
            self.base = Buffer::new(w, h);
            self.overlay = None;
        }
        let Some(mut b) = self.base.take() else { return };
        self.hits.clear();
        let t = self.theme;
        b.clear(t.bg);
        self.charts.clear();
        if w >= self.px(740.0) {
            self.render_pro(&mut b, w, h);
        } else {
            let pad = self.px(28.0);
            let top = self.device_bar(&mut b, pad, w);
            let y = self.header(&mut b, pad, top, w);
            let y = self.tabs(&mut b, pad, y, w);
            match self.tab {
                0 => self.overview(&mut b, pad, y, w, h),
                1 => self.history_tab(&mut b, pad, y, w, h),
                _ => self.stats_tab(&mut b, pad, y, w, h),
            }
            self.device_tooltip(&mut b, pad, w);
        }
        self.base = Some(b);
        self.dirty = false;
    }

    /// 2-Column Dashboard Pro layout: fixed Midnight Slate left sidebar + wide main workspace.
    fn render_pro(&mut self, b: &mut Buffer, w: i32, h: i32) {
        let t = self.theme;
        let sidebar_w = self.px(276.0);
        let pad = self.px(22.0);
        self.sidebar_pro(b, sidebar_w, h);
        let mx = sidebar_w + pad;
        let mw = (w - sidebar_w - 2 * pad).max(self.px(320.0));
        let y = self.hero_header_pro(b, mx, self.px(18.0), mw);
        match self.tab {
            0 => self.overview_pro(b, mx, y, mw, h),
            1 => self.history_tab_in(b, mx, y, mw, h),
            _ => self.stats_tab_in(b, mx, y, mw, h),
        }
        self.pro_hover_tooltip(b, w, h);
        let _ = t;
    }

    fn pro_hover_tooltip(&mut self, b: &mut Buffer, w: i32, h: i32) {
        let tip = match self.hover {
            Some(ID_GAME_MODE) => Some((ID_GAME_MODE, tr("Pause battery reads while a game is full screen"), true)),
            Some(ID_THRESHOLD | ID_THRESH_DEC | ID_THRESH_INC) => {
                let threshold = crate::settings::threshold(SETTINGS_KEY, &self.status.key);
                Some((self.hover.unwrap(), trf("Red warning at or below {level}%", &[("level", &threshold.to_string())]), false))
            }
            _ => None,
        };
        let Some((id, text, above)) = tip else { return };
        let Some(anchor) = self.hits.rect_of(id) else { return };
        let t = self.theme;
        let f = self.fonts.get(self.px(12.5), 400, Face::Text);
        let sz = b.measure(&text, f);
        let tw = (sz.cx + self.px(18.0)).min(w - self.px(16.0));
        let th = self.px(26.0);
        let tx = if above {
            anchor.left.clamp(self.px(8.0), (w - tw - self.px(8.0)).max(self.px(8.0)))
        } else {
            (anchor.right - tw).clamp(self.px(8.0), (w - tw - self.px(8.0)).max(self.px(8.0)))
        };
        let ty = if above {
            (anchor.top - th - self.px(6.0)).max(self.px(8.0))
        } else {
            (anchor.bottom + self.px(6.0)).min(h - th - self.px(8.0))
        };
        b.card(tx as f32, ty as f32, tw as f32, th as f32, self.px(6.0) as f32, t.card_hover, t.stroke);
        b.text(&text, f, t.text, rect(tx + self.px(8.0), ty, tw - self.px(16.0), th), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
    }

    fn sidebar_pro(&mut self, b: &mut Buffer, sidebar_w: i32, h: i32) {
        let t = self.theme;
        let sbg = if t.dark { crate::ui::rgb(31, 35, 45) } else { gui::mix(t.bg, t.card, 0.6) };
        b.fill(0, 0, sidebar_w, h, sbg);
        b.fill(sidebar_w - 1, 0, 1, h, t.stroke);
        let sx = self.px(16.0);
        let sw = sidebar_w - 2 * sx;
        let mut sy = self.px(18.0);
        // Brand mark + "BatteryHub PRO".
        let badge = self.px(28.0);
        b.rrect_gradient(
            sx as f32,
            sy as f32,
            badge as f32,
            badge as f32,
            self.px(8.0) as f32,
            crate::ui::rgb(56, 189, 248),
            crate::ui::rgb(99, 102, 241),
            1.0,
        );
        let bgf = self.fonts.get(self.px(15.0), 400, Face::Icons);
        b.text("\u{E83F}", bgf, crate::ui::rgb(255, 255, 255), rect(sx, sy, badge, badge), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let bf = self.fonts.get(self.px(16.5), 600, Face::Display);
        let brand = "BatteryHub";
        let bw = b.measure(brand, bf).cx;
        let bx = sx + badge + self.px(10.0);
        b.text(brand, bf, t.text, rect(bx, sy, bw + 4, badge), DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        let pf = self.fonts.get(self.px(11.0), 700, Face::Text);
        let pw = b.measure("PRO", pf).cx + self.px(10.0);
        let px_ = bx + bw + self.px(6.0);
        b.rrect(px_ as f32, (sy + self.px(5.0)) as f32, pw as f32, self.px(18.0) as f32, self.px(5.0) as f32, gui::mix(t.card, t.accent, pill_tint(&t)), 1.0);
        b.text("PRO", pf, t.accent, rect(px_, sy + self.px(5.0), pw, self.px(18.0)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);

        sy += badge + self.px(18.0);
        let sec_f = self.fonts.get(self.px(12.0), 600, Face::Text);
        let dev_hdr = tr("Devices").to_uppercase();
        b.text(&dev_hdr, sec_f, t.faint, rect(sx, sy, sw, self.px(18.0)), DT_LEFT | DT_SINGLELINE);
        sy += self.px(24.0);

        // Pinned footer: global Game Mode switch + Refresh / Appearance utility buttons.
        let foot_pad = self.px(16.0);
        let util_h = self.px(34.0);
        let util_y = h - foot_pad - util_h;
        let quick_h = self.px(42.0);
        let quick_y = util_y - self.px(10.0) - quick_h;
        let list_bottom = quick_y - self.px(12.0);

        // Vertical scrollable device list.
        let mut list: Vec<_> = self.devices.iter().map(|(s, _)| s.clone()).collect();
        if !list.iter().any(|s| s.key == self.status.key) {
            list.push(self.status.clone());
        }
        let card_h = self.px(72.0);
        let gap = self.px(10.0);
        let slot = (card_h + gap).max(1);
        let max_visible = ((list_bottom - sy + gap).max(card_h) / slot).max(1) as usize;
        self.sidebar_max_visible = max_visible;
        self.sidebar_list_rect = rect(0, sy, sidebar_w, (list_bottom - sy).max(0));
        self.sidebar_top_idx = self.sidebar_top_idx.min(list.len().saturating_sub(max_visible));

        let nf = self.fonts.get(self.px(14.5), 600, Face::Text);
        let nf_dim = self.fonts.get(self.px(14.5), 400, Face::Text);
        let subf = self.fonts.get(self.px(12.5), 400, Face::Text);
        let gf = self.fonts.get(self.px(16.0), 400, Face::Icons);
        let offline_color = t.orange;
        let list_start_y = sy;
        for (i, s) in list.iter().enumerate().skip(self.sidebar_top_idx).take(max_visible) {
            let sel = s.key == self.status.key;
            let offline = !s.connected;
            let fill = if sel {
                gui::mix(t.card, t.accent, pill_tint(&t))
            } else if self.hover == Some(ID_DEVICE + i as u32) {
                t.card_hover
            } else {
                t.card
            };
            let stroke = if sel {
                gui::mix(t.stroke, t.accent, 0.65)
            } else if offline {
                gui::mix(t.stroke, offline_color, 0.45)
            } else {
                t.stroke
            };
            b.card(sx as f32, sy as f32, sw as f32, card_h as f32, self.px(12.0) as f32, fill, stroke);
            if sel {
                b.rrect((sx + self.px(2.0)) as f32, (sy + self.px(12.0)) as f32, self.px(3.0) as f32, (card_h - self.px(24.0)) as f32, self.px(2.0) as f32, t.accent, 1.0);
            }
            let icon_r = rect(sx + self.px(10.0), sy + self.px(8.0), self.px(22.0), self.px(22.0));
            let ic = if sel { t.accent } else { t.dim };
            if s.kind == DeviceKind::Earbuds {
                let (l, r) = s.buds.map(|bb| (bb.left >= 0, bb.right >= 0)).unwrap_or((true, true));
                draw_buds(b, (icon_r.left + self.px(11.0)) as f32, (icon_r.top + self.px(11.0)) as f32, self.px(17.0) as f32, ic, l, r);
            } else if let Some(sp) = custom_icon(&s.key, self.px(18.0)) {
                b.rgba(&sp.px, sp.w, icon_r.left + ((icon_r.right - icon_r.left - sp.w) / 2), icon_r.top + ((icon_r.bottom - icon_r.top - sp.h) / 2), 1.0);
            } else {
                b.text(&s.kind.glyph().to_string(), gf, ic, icon_r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            let pct_w = self.px(42.0);
            if !offline && s.percent >= 0 {
                let th = crate::settings::threshold(SETTINGS_KEY, &s.key);
                let pc = if s.charging || s.is_charging_estimated() {
                    t.blue
                } else if crate::settings::is_low(s, th) {
                    t.red
                } else {
                    t.green
                };
                b.text(&format!("{}%", s.percent), nf, pc, rect(sx + sw - self.px(10.0) - pct_w, sy + self.px(8.0), pct_w, self.px(22.0)), DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
            } else if offline {
                b.text("\u{E711}", sec_f, offline_color, rect(sx + sw - self.px(10.0) - pct_w, sy + self.px(8.0), pct_w, self.px(22.0)), DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
            }
            let name_x = sx + self.px(34.0);
            let name_w = (sw - self.px(42.0) - pct_w).max(0);
            b.text(s.name.trim(), if sel { nf } else { nf_dim }, if sel { t.text } else { t.dim }, rect(name_x, sy + self.px(8.0), name_w, self.px(22.0)), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            let via_text = if !s.connected {
                tr("Disconnected")
            } else if s.via.is_empty() {
                s.kind.label()
            } else {
                tr(&s.via)
            };
            b.text(&via_text, subf, t.faint, rect(name_x, sy + self.px(32.0), sw - self.px(46.0), self.px(18.0)), DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
            // Mini battery bar.
            let bar_x = sx + self.px(12.0);
            let bar_w = sw - self.px(24.0);
            let bar_y = sy + card_h - self.px(11.0);
            let bar_h = self.px(4.0);
            b.rrect(bar_x as f32, bar_y as f32, bar_w as f32, bar_h as f32, (bar_h / 2) as f32, t.track, 1.0);
            if s.connected && s.percent > 0 {
                let th = crate::settings::threshold(SETTINGS_KEY, &s.key);
                let fill_w = (bar_w as f32 * s.percent.min(100) as f32 / 100.0).max(bar_h as f32);
                let (c0, c1) = if s.charging || s.is_charging_estimated() || s.is_full() {
                    (crate::ui::rgb(56, 189, 248), crate::ui::rgb(129, 140, 248))
                } else if crate::settings::is_low(s, th) {
                    (crate::ui::rgb(255, 107, 107), crate::ui::rgb(238, 82, 83))
                } else if t.dark {
                    (crate::ui::rgb(46, 213, 115), crate::ui::rgb(0, 210, 211))
                } else {
                    (crate::ui::rgb(13, 122, 62), crate::ui::rgb(0, 152, 136))
                };
                b.rrect_gradient(bar_x as f32, bar_y as f32, fill_w, bar_h as f32, (bar_h / 2) as f32, c0, c1, 1.0);
            }
            self.hits.add(rect(sx, sy, sw, card_h), ID_DEVICE + i as u32);
            sy += card_h + gap;
        }
        if list.len() > max_visible {
            let track_h = (list_bottom - list_start_y).max(self.px(24.0));
            let thumb_h = (track_h * max_visible as i32 / list.len() as i32).max(self.px(20.0));
            let max_top = (list.len() - max_visible).max(1) as i32;
            let thumb_y = list_start_y + (track_h - thumb_h) * self.sidebar_top_idx as i32 / max_top;
            b.rrect((sidebar_w - self.px(6.0)) as f32, thumb_y as f32, self.px(3.0) as f32, thumb_h as f32, self.px(1.5) as f32, gui::mix(t.stroke, t.dim, 0.45), 1.0);
        }

        // Global Game Mode toggle switch card (per-device low-battery threshold lives in Hero Header).
        let qf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let qgf = self.fonts.get(self.px(14.5), 400, Face::Icons);
        let game_on = crate::util::reg_get_dword(SETTINGS_KEY, "PauseInGames").unwrap_or(0) != 0;
        let gfill = if self.hover == Some(ID_GAME_MODE) { t.card_hover } else { t.card };
        b.card(sx as f32, quick_y as f32, sw as f32, quick_h as f32, self.px(11.0) as f32, gfill, t.stroke);
        b.text("\u{E7FC}", qgf, if game_on { t.accent } else { t.dim }, rect(sx + self.px(10.0), quick_y, self.px(18.0), quick_h), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        b.text("Game Mode", qf, t.text, rect(sx + self.px(32.0), quick_y, sw - self.px(82.0), quick_h), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        let sw_w = self.px(34.0);
        let sw_h = self.px(18.0);
        let sw_x = sx + sw - self.px(10.0) - sw_w;
        let sw_y = quick_y + (quick_h - sw_h) / 2;
        if game_on {
            b.rrect(sw_x as f32, sw_y as f32, sw_w as f32, sw_h as f32, (sw_h / 2) as f32, t.accent, 1.0);
        } else {
            b.card(sw_x as f32, sw_y as f32, sw_w as f32, sw_h as f32, (sw_h / 2) as f32, t.track, t.stroke);
        }
        let knob_d = self.px(12.0);
        let knob_x = if game_on { sw_x + sw_w - knob_d - self.px(3.0) } else { sw_x + self.px(3.0) };
        let knob_y = sw_y + (sw_h - knob_d) / 2;
        b.rrect(knob_x as f32, knob_y as f32, knob_d as f32, knob_d as f32, (knob_d / 2) as f32, if game_on { t.on_accent } else { t.dim }, 1.0);
        self.hits.add(rect(sx, quick_y, sw, quick_h), ID_GAME_MODE);

        // Bottom utility buttons: size Theme to fit its short label so Refresh gets maximum room.
        let th_w = (b.measure(&tr("Appearance"), qf).cx + self.px(34.0)).clamp(self.px(82.0), sw / 2);
        let ref_w = (sw - th_w - self.px(8.0)).max(self.px(80.0));
        let ref_r = rect(sx, util_y, ref_w, util_h);
        let ref_done = self.refreshed_at.is_some();
        let ref_stroke = if ref_done { gui::mix(t.stroke, t.green, 0.7) } else { t.stroke };
        b.card(ref_r.left as f32, ref_r.top as f32, ref_w as f32, util_h as f32, self.px(9.0) as f32, if self.hover == Some(ID_REFRESH) { t.card_hover } else { t.card }, ref_stroke);
        if ref_done {
            b.text("\u{E73E}", qgf, t.green, rect(ref_r.left + self.px(8.0), util_y, self.px(16.0), util_h), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            b.text(&tr("Done"), qf, t.green, rect(ref_r.left + self.px(25.0), util_y, ref_w - self.px(29.0), util_h), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        } else {
            b.text("\u{E72C}", qgf, t.accent, rect(ref_r.left + self.px(8.0), util_y, self.px(16.0), util_h), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            b.text(&tr("Refresh devices"), qf, t.text, rect(ref_r.left + self.px(25.0), util_y, ref_w - self.px(29.0), util_h), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        }
        self.hits.add(ref_r, ID_REFRESH);

        let th_r = rect(sx + ref_w + self.px(8.0), util_y, sw - ref_w - self.px(8.0), util_h);
        let tw = th_r.right - th_r.left;
        b.card(th_r.left as f32, th_r.top as f32, tw as f32, util_h as f32, self.px(9.0) as f32, if self.hover == Some(ID_THEME) { t.card_hover } else { t.card }, t.stroke);
        let t_icon = if t.dark { "\u{E706}" } else { "\u{E708}" };
        b.text(t_icon, qgf, t.dim, rect(th_r.left + self.px(8.0), util_y, self.px(16.0), util_h), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        b.text(&tr("Appearance"), qf, t.text, rect(th_r.left + self.px(25.0), util_y, tw - self.px(29.0), util_h), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        self.hits.add(th_r, ID_THEME);
    }

    fn hero_header_pro(&mut self, b: &mut Buffer, x: i32, top: i32, w: i32) -> i32 {
        let t = self.theme;
        let d = self.status.clone();
        let threshold = crate::settings::threshold(SETTINGS_KEY, &d.key);
        let r = self.px(25.0) as f32;
        let (cx, cy) = (x as f32 + r, top as f32 + r);
        let ring_t = self.px(4.0) as f32;
        let arc_c = if d.awaiting_report {
            t.faint
        } else if d.charging || d.is_charging_estimated() {
            t.blue
        } else if d.percent <= threshold {
            t.red
        } else {
            t.green
        };
        b.circle(cx, cy, r - ring_t - self.px(2.5) as f32, gui::mix(t.card, t.accent, pill_tint(&t)), 1.0);
        b.arc(cx, cy, r - ring_t / 2.0, ring_t, 1.0, t.track, 1.0);
        if d.connected && d.percent > 0 {
            b.arc(cx, cy, r - ring_t / 2.0, ring_t, d.percent.min(100) as f32 / 100.0, arc_c, 1.0);
        }
        if d.kind == DeviceKind::Earbuds {
            let (l, rr) = d.buds.map(|bb| (bb.left >= 0, bb.right >= 0)).unwrap_or((true, true));
            draw_buds(b, cx, cy, self.px(25.0) as f32, t.accent, l, rr);
        } else if let Some(sp) = custom_icon(&d.key, (2.0 * r).round() as i32) {
            b.rgba(&sp.px, sp.w, (cx - sp.w as f32 / 2.0).round() as i32, (cy - sp.h as f32 / 2.0).round() as i32, 1.0);
        } else {
            let gf = self.fonts.get(self.px(19.0), 400, Face::Icons);
            b.text(&d.kind.glyph().to_string(), gf, t.accent, rect(x, top, 2 * r as i32, 2 * r as i32), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }

        // Segmented tab pill on the top-right.
        let tf = self.fonts.get(self.px(14.5), 400, Face::Text);
        let tfsel = self.fonts.get(self.px(14.5), 600, Face::Text);
        let tab_h = self.px(34.0);
        let tab_pad = self.px(4.0);
        let widths: Vec<i32> = TABS.iter().map(|n| b.measure(&tr(n), tfsel).cx + self.px(20.0)).collect();
        let total_tw: i32 = widths.iter().sum::<i32>() + tab_pad * 2;
        let tab_x0 = x + w - total_tw;
        let tab_y = top + self.px(2.0);
        b.card(tab_x0 as f32, tab_y as f32, total_tw as f32, tab_h as f32, self.px(10.0) as f32, t.card, t.stroke);
        let mut tx = tab_x0 + tab_pad;
        for (i, name) in TABS.iter().enumerate() {
            let r_tab = rect(tx, tab_y + tab_pad, widths[i], tab_h - 2 * tab_pad);
            let sel = i == self.tab;
            if sel {
                b.rrect(r_tab.left as f32, r_tab.top as f32, widths[i] as f32, (tab_h - 2 * tab_pad) as f32, self.px(7.0) as f32, gui::mix(t.card, t.accent, pill_tint(&t)), 1.0);
            } else if self.hover == Some(ID_TAB + i as u32) {
                b.rrect(r_tab.left as f32, r_tab.top as f32, widths[i] as f32, (tab_h - 2 * tab_pad) as f32, self.px(7.0) as f32, t.card_hover, 1.0);
            }
            b.text(&tr(name), if sel { tfsel } else { tf }, if sel { t.text } else { t.dim }, r_tab, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(r_tab, ID_TAB + i as u32);
            tx += widths[i];
        }

        // Per-device low-battery threshold stepper right-aligned beneath the tabs.
        let step_y = tab_y + tab_h + self.px(6.0);
        let step_h = self.px(26.0);
        let ico_w = self.px(24.0);
        let btn_w = self.px(24.0);
        let val_w = self.px(42.0);
        let step_w = ico_w + btn_w + val_w + btn_w;
        let sx0 = x + w - step_w;
        b.card(sx0 as f32, step_y as f32, step_w as f32, step_h as f32, self.px(8.0) as f32, t.card, t.stroke);
        let igf = self.fonts.get(self.px(13.0), 400, Face::Icons);
        b.text("\u{EA8F}", igf, t.orange, rect(sx0 + self.px(2.0), step_y, ico_w, step_h), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let dec_r = rect(sx0 + ico_w, step_y, btn_w, step_h);
        if self.hover == Some(ID_THRESH_DEC) {
            b.rrect(dec_r.left as f32, (dec_r.top + 2) as f32, btn_w as f32, (step_h - 4) as f32, self.px(5.0) as f32, t.card_hover, 1.0);
        }
        let sf_bold = self.fonts.get(self.px(13.5), 600, Face::Text);
        b.text("\u{2212}", sf_bold, t.dim, dec_r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.add(dec_r, ID_THRESH_DEC);

        let val_r = rect(dec_r.right, step_y + self.px(2.0), val_w, step_h - self.px(4.0));
        b.rrect(val_r.left as f32, val_r.top as f32, val_w as f32, (step_h - self.px(4.0)) as f32, self.px(5.0) as f32, gui::mix(t.card, t.orange, pill_tint(&t)), 1.0);
        let pf = self.fonts.get(self.px(12.5), 700, Face::Text);
        b.text(&format!("{threshold}%"), pf, t.orange, val_r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.add(rect(dec_r.right, step_y, val_w, step_h), ID_THRESHOLD);

        let inc_r = rect(val_r.right, step_y, btn_w, step_h);
        if self.hover == Some(ID_THRESH_INC) {
            b.rrect(inc_r.left as f32, (inc_r.top + 2) as f32, btn_w as f32, (step_h - 4) as f32, self.px(5.0) as f32, t.card_hover, 1.0);
        }
        b.text("+", sf_bold, t.dim, inc_r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.add(inc_r, ID_THRESH_INC);

        let nx = x + 2 * r as i32 + self.px(14.0);
        let name_w = (tab_x0 - nx - self.px(16.0)).max(self.px(80.0));
        let nf = self.fonts.get(self.px(24.0), 600, Face::Display);
        b.text(&d.name, nf, t.text, rect(nx, top + self.px(2.0), name_w, self.px(32.0)), DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
        let sub = format!("{} · {}", d.kind.label(), if d.via.is_empty() { tr("Connected") } else { tr(&d.via) });
        let sf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let (state, state_c) = state_label(&d, &t);
        let chip_w = b.measure(&state, pf).cx + self.px(16.0);
        let row2_limit = sx0 - self.px(12.0);
        let max_sub_w = (row2_limit - nx - chip_w - self.px(10.0)).max(self.px(60.0));
        let sub_w = b.measure(&sub, sf).cx.min(max_sub_w);
        let sub_y = top + self.px(37.0);
        b.text(&sub, sf, t.dim, rect(nx, sub_y, sub_w + 2, self.px(20.0)), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        let chip_x = nx + sub_w + self.px(10.0);
        if chip_x + chip_w <= row2_limit {
            let chip_h = self.px(22.0);
            let chip_y = sub_y - self.px(1.0);
            b.rrect(chip_x as f32, chip_y as f32, chip_w as f32, chip_h as f32, self.px(6.0) as f32, gui::mix(t.card, state_c, pill_tint(&t)), 1.0);
            b.text(&state, pf, state_c, rect(chip_x, chip_y, chip_w, chip_h), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        top + self.px(76.0)
    }

    fn overview_pro(&mut self, b: &mut Buffer, x: i32, y: i32, mw: i32, h: i32) {
        let t = self.theme;
        let d = self.status.clone();
        let now = history::now_secs();
        let gap = self.px(12.0);
        let card_h = self.px(140.0);
        let cw = (mw - 2 * gap) / 3;
        let (tl, tl_note) = self.time_left();
        let (n, secs) = self.counted_discharges();
        let st = self.stats.clone();
        let threshold = crate::settings::threshold(SETTINGS_KEY, &d.key);

        // KPI 1: Unified icon-tile header matching KPI 2 & 3 + big % + remaining estimate + progress bar.
        let r0 = rect(x, y, cw, card_h);
        b.card(r0.left as f32, r0.top as f32, cw as f32, card_h as f32, self.px(12.0) as f32, t.card, t.stroke);
        let p = self.px(16.0);
        let tile = self.px(26.0);
        let tile_y = r0.top + p - self.px(3.0);
        b.rrect((r0.left + p) as f32, tile_y as f32, tile as f32, tile as f32, self.px(6.0) as f32, gui::mix(t.card, t.accent, pill_tint(&t)), 1.0);
        let kpi_gf = self.fonts.get(self.px(14.0), 400, Face::Icons);
        b.text("\u{E916}", kpi_gf, t.accent, rect(r0.left + p, tile_y, tile, tile), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let tf = self.fonts.get(self.px(14.5), 400, Face::Text);
        let tx = r0.left + p + tile + self.px(10.0);
        b.text(&tr("Time left"), tf, t.dim, rect(tx, tile_y, (r0.right - p - tx).max(0), tile), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        let big = self.fonts.get(self.px(28.0), 600, Face::Display);
        let level_c = if !d.connected || d.awaiting_report {
            t.faint
        } else if crate::settings::is_low(&d, threshold) {
            t.red
        } else {
            t.text
        };
        let lvl = d.level();
        let lvl_w = b.measure(&lvl, big).cx + self.px(4.0);
        b.text(&lvl, big, level_c, rect(r0.left + p, r0.top + p + self.px(24.0), lvl_w, self.px(32.0)), DT_LEFT | DT_VCENTER | DT_SINGLELINE);
        if let Some(remain_short) = &tl {
            let rem_x = r0.left + p + lvl_w + self.px(8.0);
            let rem_w = r0.right - p - rem_x;
            if rem_w >= self.px(40.0) {
                b.text(remain_short, tf, t.dim, rect(rem_x, r0.top + p + self.px(29.0), rem_w, self.px(24.0)), DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }
        }
        let bar_y = r0.top + p + self.px(62.0);
        let bar_w = cw - 2 * p;
        b.rrect((r0.left + p) as f32, bar_y as f32, bar_w as f32, self.px(5.0) as f32, self.px(2.5) as f32, t.track, 1.0);
        if d.connected && d.percent > 0 {
            let fill = (bar_w as f32 * d.percent.min(100) as f32 / 100.0).max(self.px(5.0) as f32);
            let (c0, c1) = if d.charging || d.is_charging_estimated() || d.is_full() {
                (crate::ui::rgb(56, 189, 248), crate::ui::rgb(129, 140, 248))
            } else if crate::settings::is_low(&d, threshold) {
                (crate::ui::rgb(255, 107, 107), crate::ui::rgb(238, 82, 83))
            } else if t.dark {
                (crate::ui::rgb(52, 218, 125), crate::ui::rgb(0, 210, 211))
            } else {
                (crate::ui::rgb(13, 122, 62), crate::ui::rgb(0, 152, 136))
            };
            b.rrect_gradient((r0.left + p) as f32, bar_y as f32, fill, self.px(5.0) as f32, self.px(2.5) as f32, c0, c1, 1.0);
        }
        let nf_note = self.fonts.get(self.px(13.5), 400, Face::Text);
        let note_top = bar_y + self.px(9.0);
        b.text(&tl_note, nf_note, t.faint, rect(r0.left + p, note_top, cw - 2 * p, (r0.bottom - note_top - self.px(6.0)).max(self.px(20.0))), DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS);

        // KPI 2 & 3 (clarify why "—" is shown instead of contradicting with partial-session text).
        let r1 = rect(x + cw + gap, y, cw, card_h);
        let rate_note = if st.discharge_rate.is_some() {
            tr("Average drop while on battery.")
        } else {
            tr("Needs at least an hour of measured use on battery, with a drop of 5% or more.")
        };
        self.stat_card(b, r1, '\u{E9D2}', &tr("Discharge rate"), st.discharge_rate.map(fmt_rate), &rate_note);
        let r2 = rect(x + 2 * (cw + gap), y, mw - 2 * (cw + gap), card_h);
        let life_note = if st.battery_life_h.is_some() && n > 0 {
            trf("Full to empty. Measured on battery: {time}, sessions: {count}.", &[("time", &fmt_hours(secs as f64 / 3600.0)), ("count", &n.to_string())])
        } else {
            tr("Needs at least an hour of measured use on battery, with a drop of 5% or more.")
        };
        self.stat_card(b, r2, '\u{E83F}', &tr("Battery life"), st.battery_life_h.map(fmt_hours), &life_note);

        // Chart card(s): Earbuds get a shared toolbar above L/R charts so range pills never vanish.
        let (rlabel, rspan) = RANGES[self.range];
        let chart_title = trf("Battery level, last {range}", &[("range", &tr(rlabel))]);
        let info = self.info_rows(now);
        let lf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let label_width = info.iter().map(|(label, _)| b.measure(label, lf).cx).max().unwrap_or(0) + self.px(2.0);
        let grid = InfoGrid::new(mw - 2 * self.px(16.0), label_width, self.px(8.0), self.px(84.0));
        let num_rows = info.len().div_ceil(grid.columns).max(1) as i32;
        let info_h = self.px(58.0) + num_rows * self.px(28.0);
        let chart_y = y + card_h + gap;
        let avail_chart_h = (h - chart_y - info_h - gap - self.px(18.0)).max(self.px(160.0));
        if self.two_charts() {
            let bar_h = self.px(28.0);
            let mut lx = x;
            for (label, c) in [(tr("On battery"), t.green), (tr("Charging"), t.blue)] {
                b.rrect(lx as f32, (chart_y + self.px(9.0)) as f32, self.px(10.0) as f32, self.px(10.0) as f32, self.px(3.0) as f32, c, 1.0);
                lx += self.px(14.0);
                let lw = b.measure(&label, lf).cx;
                b.text(&label, lf, t.dim, rect(lx, chart_y, lw + 4, bar_h), DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                lx += lw + self.px(16.0);
            }
            self.draw_range_pills(b, x + mw, chart_y + self.px(1.0));
            let top_c = chart_y + bar_h + self.px(6.0);
            let dual_h = (avail_chart_h - bar_h - self.px(6.0)).max(self.px(140.0));
            let half = (mw - gap) / 2;
            self.chart_card_ex(b, rect(x, top_c, half, dual_h), &trf("Left bud, last {range}", &[("range", &tr(rlabel))]), rspan, false, 1, false, false);
            self.chart_card_ex(b, rect(x + half + gap, top_c, mw - half - gap, dual_h), &trf("Right bud, last {range}", &[("range", &tr(rlabel))]), rspan, false, 2, false, false);
        } else {
            self.chart_card_ex(b, rect(x, chart_y, mw, avail_chart_h), &chart_title, rspan, false, 0, true, true);
        }

        // Info card + inline accessible Rename / Reset / Delete buttons in its top-right corner.
        let info_r = rect(x, chart_y + avail_chart_h + gap, mw, info_h);
        self.info_card(b, info_r, &info, &grid);
        let hf = self.fonts.get(self.px(15.5), 600, Face::Text);
        let info_title_w = b.measure(&tr("Device information"), hf).cx;
        let af = self.fonts.get(self.px(13.5), 400, Face::Text);
        let mut ax = info_r.right - self.px(14.0);
        let ay = info_r.top + self.px(10.0);
        let ah = self.px(28.0);
        let min_ax = info_r.left + self.px(16.0) + info_title_w + self.px(12.0);
        let mut actions: Vec<(u32, String, COLORREF, i32)> = Vec::new();
        if !d.connected {
            actions.push((ID_DELETE, tr("Delete device..."), t.red, self.px(12.0)));
        }
        if crate::settings::icon_file(SETTINGS_KEY, &d.key).is_some() {
            actions.push((ID_RESET_ICON, tr("Use the built-in icon"), t.accent, self.px(10.0)));
        }
        actions.push((ID_RESET, tr("Reset measurements..."), t.red, self.px(14.0)));
        actions.push((ID_RENAME, tr("Rename..."), t.accent, self.px(10.0)));
        for (id, label, col, extra_gap) in actions {
            let aw = b.measure(&label, af).cx + self.px(16.0);
            if ax - aw < min_ax {
                continue;
            }
            let ar = rect(ax - aw, ay, aw, ah);
            let fill = if self.hover == Some(id) { t.button_hover } else { t.button };
            let stroke = if self.hover == Some(id) { gui::mix(t.stroke, col, 0.55) } else { t.stroke };
            b.card(ar.left as f32, ar.top as f32, aw as f32, ah as f32, self.px(6.0) as f32, fill, stroke);
            b.text(&label, af, col, ar, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(ar, id);
            ax = ar.left - extra_gap;
        }
    }

    /// Every device as a chip, with separate styles for the selected and disconnected devices.
    /// Returns the y where the header starts.
    fn device_bar(&mut self, b: &mut Buffer, pad: i32, w: i32) -> i32 {
        let t = self.theme;
        let (y, h) = (self.px(14.0), self.px(34.0));
        let f = self.fonts.get(self.px(13.0), 400, Face::Text);
        let fsel = self.fonts.get(self.px(13.0), 600, Face::Text);
        let gf = self.fonts.get(self.px(15.0), 400, Face::Icons);
        let offline_color = if t.dark { crate::ui::rgb(230, 179, 101) } else { t.orange };
        let mut list: Vec<_> = self.devices.iter().map(|(s, _)| s).collect();
        if !list.iter().any(|s| s.key == self.status.key) {
            list.push(&self.status);
        }
        let marker_room = self.px(18.0);
        let has_pct = list.iter().any(|s| s.connected && s.percent >= 0);
        let pct_pad = if has_pct { self.px(38.0) } else { 0 };
        let max_cw = if has_pct { self.px(196.0) } else { self.px(144.0) };
        let name_width = list.iter().map(|s| b.measure(s.name.trim(), fsel).cx).max().unwrap_or(0);
        let btn_w = self.px(34.0);
        let chips_right = w - pad - btn_w - self.px(8.0);
        let cw = (name_width + self.px(46.0) + marker_room + pct_pad).min(max_cw).min((chips_right - pad).max(self.px(90.0)));
        // Refresh pill button anchored on the top-right.
        let bx = w - pad - btn_w;
        let br = rect(bx, y, btn_w, h);
        let rfill = if self.hover == Some(ID_REFRESH) { t.card_hover } else { t.card };
        b.card(bx as f32, y as f32, btn_w as f32, h as f32, (h / 2) as f32, rfill, t.stroke);
        b.text("\u{E72C}", gf, t.accent, br, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.add(br, ID_REFRESH);

        // Every device, in as many rows as they need.
        let (mut x, mut y) = (pad, y);
        for (i, s) in list.iter().enumerate() {
            let sel = s.key == self.status.key;
            let offline = !s.connected;
            if x + cw > chips_right && x > pad {
                x = pad;
                y += h + self.px(8.0);
            }
            let fill = if sel {
                gui::mix(t.card, t.accent, 0.22)
            } else if self.hover == Some(ID_DEVICE + i as u32) {
                t.card_hover
            } else {
                t.card
            };
            let stroke = if sel {
                gui::mix(t.stroke, t.accent, 0.6)
            } else if offline {
                gui::mix(t.stroke, offline_color, if t.dark { 0.41 } else { 0.6 })
            } else {
                t.stroke
            };
            b.card(x as f32, y as f32, cw as f32, h as f32, (h / 2) as f32, fill, stroke);
            let ic = if sel { t.accent } else { t.dim };
            let icon_r = rect(x + self.px(10.0), y, self.px(22.0), h);
            if s.kind == DeviceKind::Earbuds {
                let (l, r) = s.buds.map(|bb| (bb.left >= 0, bb.right >= 0)).unwrap_or((true, true));
                draw_buds(b, (icon_r.left + self.px(11.0)) as f32, (y + h / 2) as f32, self.px(17.0) as f32, ic, l, r);
            } else if let Some(sp) = custom_icon(&s.key, icon_r.right - icon_r.left) {
                b.rgba(&sp.px, sp.w, icon_r.left + ((icon_r.right - icon_r.left - sp.w) / 2), y + ((h - sp.h) / 2), 1.0);
            } else {
                b.text(&s.kind.glyph().to_string(), gf, ic, icon_r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            }
            let right_reserve = if !offline && s.connected && s.percent >= 0 {
                let pct_str = format!("{}%", s.percent);
                let pw = b.measure(&pct_str, fsel).cx + self.px(14.0);
                let dev_th = crate::settings::threshold(SETTINGS_KEY, &s.key);
                let pc = if s.charging || s.is_charging_estimated() {
                    t.blue
                } else if crate::settings::is_low(s, dev_th) {
                    t.red
                } else {
                    t.green
                };
                b.text(&pct_str, fsel, pc, rect(x + cw - pw, y, pw - self.px(10.0), h), DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
                pw + self.px(2.0)
            } else {
                self.px(6.0) + marker_room
            };
            let label_room = (cw - self.px(34.0) - right_reserve).max(0);
            let c = if !s.has_live_state() {
                t.faint
            } else if sel {
                t.text
            } else {
                t.dim
            };
            let label = s.name.trim();
            if !label.is_empty() && label_room > 0 {
                b.text(label, if sel { fsel } else { f }, c, rect(x + self.px(34.0), y, label_room, h), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            }
            if offline {
                let (cx, cy) = ((x + cw - self.px(14.0)) as f32, y as f32 + h as f32 / 2.0);
                let r = 4.5 * self.s;
                let d = r * std::f32::consts::FRAC_1_SQRT_2;
                b.arc(cx, cy, r, self.s, 1.0, offline_color, 1.0);
                b.line(cx - d, cy + d, cx + d, cy - d, self.s, offline_color, 1.0);
            }
            if list.len() > 1 {
                self.hits.add(rect(x, y, cw, h), ID_DEVICE + i as u32);
            }
            x += cw + self.px(8.0);
        }
        y + h + self.px(18.0)
    }

    fn device_tooltip_target(&self, hit: Option<u32>) -> Option<u32> {
        let id = hit?;
        let i = id.checked_sub(ID_DEVICE)?;
        let (s, _) = self.devices.get(i as usize)?;
        (!s.connected && s.key != self.status.key).then_some(id)
    }

    fn device_tooltip(&mut self, b: &mut Buffer, pad: i32, w: i32) {
        let hit = self.mouse.and_then(|m| self.hits.at(m.x, m.y));
        let Some(id) = self.device_tooltip_target(hit) else { return };
        let Some(chip) = self.hits.rect_of(id) else { return };
        let label = tr("Disconnected");
        let f = self.fonts.get(self.px(12.0), 400, Face::Text);
        let size = b.measure(&label, f);
        let (width, height) = (size.cx + self.px(16.0), size.cy + self.px(8.0));
        let (x, y) = (chip.left.min(w - pad - width), chip.bottom + self.px(4.0));
        let t = self.theme;
        b.card(x as f32, y as f32, width as f32, height as f32, 4.0 * self.s, t.card_hover, t.stroke);
        b.text(&label, f, t.text, rect(x, y, width, height), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }

    /// Updates the pointer and returns whether hover feedback requires repainting the base buffer.
    fn update_pointer(&mut self, mouse: Option<POINT>) -> bool {
        let previous_hover = self.hover;
        let previous_mouse = self.mouse;
        let hit = mouse.and_then(|m| self.hits.at(m.x, m.y));
        self.hover = hit;
        self.mouse = mouse;
        let chart_entry_or_exit = (hit.is_none() && is_chart(previous_hover)) || (previous_hover.is_none() && is_chart(hit));
        if hit != previous_hover && (mouse.is_none() || !chart_entry_or_exit) {
            return true;
        }
        // A status update can move a chip under the stationary pointer. The tooltip is painted
        // against the latest layout, so use that same layout for the previous pointer position.
        let previous_hit = previous_mouse.and_then(|m| self.hits.at(m.x, m.y));
        self.device_tooltip_target(previous_hit) != self.device_tooltip_target(hit)
    }

    fn header(&mut self, b: &mut Buffer, pad: i32, top: i32, w: i32) -> i32 {
        let t = self.theme;
        let d = self.status.clone();
        let low = crate::settings::is_low(&d, crate::settings::threshold(SETTINGS_KEY, &d.key));
        let threshold = crate::settings::threshold(SETTINGS_KEY, &d.key);
        let level_colour = |percent: i32, charging: bool| {
            if d.awaiting_report {
                t.faint
            } else if charging {
                t.blue
            } else if percent <= threshold {
                t.red
            } else {
                t.green
            }
        };
        // Device glyph in a tinted circle, ringed by its battery level.
        let r = self.px(30.0) as f32;
        let (cx, cy) = (pad as f32 + r, top as f32 + r);
        let ring_t = self.px(4.0) as f32;
        b.circle(cx, cy, r - ring_t - self.px(3.0) as f32, gui::mix(t.card, t.accent, 0.18), 1.0);
        b.arc(cx, cy, r - ring_t / 2.0, ring_t, 1.0, t.track, 1.0);
        if d.connected && d.percent > 0 {
            b.arc(cx, cy, r - ring_t / 2.0, ring_t, d.percent.min(100) as f32 / 100.0, level_colour(d.percent, d.charging || d.is_charging_estimated()), 1.0);
        }
        if d.kind == DeviceKind::Earbuds {
            let (l, rr) = d.buds.map(|bb| (bb.left >= 0, bb.right >= 0)).unwrap_or((true, true));
            draw_buds(b, cx, cy, self.px(30.0) as f32, t.accent, l, rr);
        } else if let Some(sp) = custom_icon(&d.key, (2.0 * r).round() as i32) {
            let box_r = rect(pad, top, 2 * r as i32, 2 * r as i32);
            b.rgba(
                &sp.px,
                sp.w,
                box_r.left + ((box_r.right - box_r.left - sp.w) / 2),
                box_r.top + ((box_r.bottom - box_r.top - sp.h) / 2),
                1.0,
            );
        } else {
            let gf = self.fonts.get(self.px(22.0), 400, Face::Icons);
            b.text(&d.kind.glyph().to_string(), gf, t.accent, rect(pad, top, 2 * r as i32, 2 * r as i32), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        let x = pad + 2 * r as i32 + self.px(18.0);
        // Right side: the level and the state.
        let right = w - pad;
        let big = self.fonts.get(self.px(34.0), 600, Face::Display);
        let level = d.level();
        let lw = b.measure(&level, big).cx;
        let level_c = if !d.connected || d.awaiting_report {
            t.faint
        } else if low {
            t.red
        } else {
            t.text
        };
        b.text(&level, big, level_c, rect(right - lw, top - self.px(4.0), lw, self.px(44.0)), DT_RIGHT | DT_SINGLELINE);
        let (state, state_c) = state_label(&d, &t);
        let small = self.fonts.get(self.px(13.0), 400, Face::Text);
        let sw = b.measure(&state, small).cx;
        let chip_w = (sw + self.px(20.0)).min((right - x - self.px(100.0)).max(self.px(80.0)));
        let chip_y = top + self.px(42.0);
        b.rrect((right - chip_w) as f32, chip_y as f32, chip_w as f32, self.px(22.0) as f32, self.px(11.0) as f32, gui::mix(t.card, state_c, 0.18), 1.0);
        b.text(&state, small, state_c, rect(right - chip_w, chip_y, chip_w, self.px(22.0)), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        // Level bar under the number; earbuds get one per bud, with its side and level.
        let bar_w = self.px(150.0).max(lw);
        let bar_y = chip_y + self.px(32.0);
        let bars: Vec<(String, i32, bool)> = match d.buds.filter(|_| d.connected) {
            Some(bb) => vec![(tr("L"), bb.left, bb.left_charging), (tr("R"), bb.right, bb.right_charging)],
            None => vec![(String::new(), if d.connected { d.percent } else { -1 }, d.charging || d.is_charging_estimated())],
        };
        let bf = self.fonts.get(self.px(11.0), 600, Face::Text);
        for (i, (label, percent, charging)) in bars.iter().enumerate() {
            let by = bar_y + i as i32 * self.px(14.0) - if label.is_empty() { 0 } else { self.px(4.0) };
            let bx = right - bar_w;
            let mut bw = bar_w;
            if !label.is_empty() {
                // The side on the left of the bar, its level on the right.
                let lv = if *percent >= 0 { format!("{percent}%") } else { "-".into() };
                let (lab_w, val_w) = (self.px(16.0), self.px(38.0));
                let row = |y: i32, x: i32, w: i32| rect(x, y - self.px(5.0), w, self.px(16.0));
                b.text(label, bf, t.dim, row(by, bx - lab_w, lab_w), DT_LEFT | DT_VCENTER | DT_SINGLELINE);
                bw -= val_w;
                b.text(&lv, bf, if *percent >= 0 { t.dim } else { t.faint }, row(by, bx + bw, val_w), DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
            }
            b.rrect(bx as f32, by as f32, bw as f32, self.px(6.0) as f32, self.px(3.0) as f32, t.track, 1.0);
            if *percent > 0 {
                let fill = (bw as f32 * (*percent).min(100) as f32 / 100.0).max(self.px(6.0) as f32);
                let (c0, c1) = if (low && label.is_empty()) || (*percent <= threshold && !*charging) {
                    (crate::ui::rgb(255, 107, 107), crate::ui::rgb(238, 82, 83))
                } else if *charging || d.is_full() {
                    (crate::ui::rgb(56, 189, 248), crate::ui::rgb(129, 140, 248))
                } else if t.dark {
                    (crate::ui::rgb(46, 213, 115), crate::ui::rgb(0, 210, 211))
                } else {
                    (crate::ui::rgb(15, 123, 15), crate::ui::rgb(0, 153, 153))
                };
                b.rrect_gradient(bx as f32, by as f32, fill, self.px(6.0) as f32, self.px(3.0) as f32, c0, c1, 1.0);
            }
        }
        let measured = d.measured_at.filter(|_| d.awaiting_report);
        if let Some(at) = measured {
            let age = fmt_ago(at, history::now_secs());
            let label = trf("measured {age}", &[("age", &age)]);
            let room = bar_w.max(chip_w);
            b.text(&label, small, t.dim, rect(right - room, bar_y + self.px(11.0), room, self.px(18.0)), DT_RIGHT | DT_SINGLELINE | DT_END_ELLIPSIS);
        }
        // Name, then what and how it is connected.
        let name_room = right - bar_w.max(chip_w) - self.px(24.0) - x;
        let nf = self.fonts.get(self.px(26.0), 600, Face::Display);
        b.text(&d.name, nf, t.text, rect(x, top - self.px(2.0), name_room, self.px(36.0)), DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
        let mut sub = format!("{} · {}", d.kind.label(), if d.via.is_empty() { tr("Connected") } else { tr(&d.via) });
        if !self.reported.is_empty() && self.reported != d.name {
            sub = format!("{sub} · {}", trf("reports itself as \"{name}\"", &[("name", &self.reported)]));
        }
        let sf = self.fonts.get(self.px(14.0), 400, Face::Text);
        b.text(&sub, sf, t.dim, rect(x, top + self.px(36.0), name_room, self.px(20.0)), DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
        // "Rename" as a small text button.
        let rf = self.fonts.get(self.px(13.0), 400, Face::Text);
        let label = tr("Rename...");
        let rw = b.measure(&label, rf).cx + self.px(16.0);
        let rr = rect(x - self.px(8.0), top + self.px(60.0), rw, self.px(24.0));
        if self.hover == Some(ID_RENAME) {
            b.rrect(rr.left as f32, rr.top as f32, rw as f32, self.px(24.0) as f32, self.px(4.0) as f32, t.button_hover, 1.0);
        }
        b.text(&label, rf, t.accent, rr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.add(rr, ID_RENAME);
        // "Reset measurements" beside it (asks first).
        let label = tr("Reset measurements...");
        let zw = b.measure(&label, rf).cx + self.px(16.0);
        let zr = rect(rr.right + self.px(4.0), rr.top, zw, self.px(24.0));
        if self.hover == Some(ID_RESET) {
            b.rrect(zr.left as f32, zr.top as f32, zw as f32, self.px(24.0) as f32, self.px(4.0) as f32, t.button_hover, 1.0);
        }
        b.text(&label, rf, t.red, zr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        self.hits.add(zr, ID_RESET);
        let mut next = zr.right + self.px(4.0);
        // A custom icon can be removed here as well as in the device menu (#476).
        if crate::settings::icon_file(SETTINGS_KEY, &d.key).is_some() {
            let label = tr("Use the built-in icon");
            let iw = b.measure(&label, rf).cx + self.px(16.0);
            let ir = rect(next, rr.top, iw, self.px(24.0));
            // Left out when the window is too narrow for it.
            if ir.right <= w - pad {
                if self.hover == Some(ID_RESET_ICON) {
                    b.rrect(ir.left as f32, ir.top as f32, iw as f32, self.px(24.0) as f32, self.px(4.0) as f32, t.button_hover, 1.0);
                }
                b.text(&label, rf, t.accent, ir, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                self.hits.add(ir, ID_RESET_ICON);
                next = ir.right + self.px(4.0);
            }
        }
        let row_limit = right - bar_w.max(chip_w) - self.px(12.0);
        // A disconnected device can be deleted altogether (asks first).
        if !d.connected {
            let label = tr("Delete device...");
            let dw = b.measure(&label, rf).cx + self.px(16.0);
            let dr = rect(next, rr.top, dw, self.px(24.0));
            if self.hover == Some(ID_DELETE) {
                b.rrect(dr.left as f32, dr.top as f32, dw as f32, self.px(24.0) as f32, self.px(4.0) as f32, t.button_hover, 1.0);
            }
            b.text(&label, rf, t.red, dr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(dr, ID_DELETE);
            next = dr.right + self.px(4.0);
        }
        // Quick interactive controls: low-battery threshold cycle + Game Mode toggle.
        let pill_gf = self.fonts.get(self.px(12.0), 400, Face::Icons);
        let th_label = format!("  {threshold}%");
        let th_w = b.measure(&th_label, rf).cx + self.px(26.0);
        let tr_rect = rect(next + self.px(4.0), rr.top, th_w, self.px(24.0));
        if tr_rect.right <= row_limit {
            let bg = if self.hover == Some(ID_THRESHOLD) { t.button_hover } else { gui::mix(t.card, t.orange, 0.14) };
            b.rrect(tr_rect.left as f32, tr_rect.top as f32, th_w as f32, self.px(24.0) as f32, self.px(6.0) as f32, bg, 1.0);
            b.text("\u{EA8F}", pill_gf, t.orange, rect(tr_rect.left + self.px(6.0), tr_rect.top, self.px(14.0), self.px(24.0)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            b.text(&format!("{threshold}%"), rf, t.text, rect(tr_rect.left + self.px(20.0), tr_rect.top, th_w - self.px(24.0), self.px(24.0)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(tr_rect, ID_THRESHOLD);
            next = tr_rect.right + self.px(6.0);
        }
        let game_on = crate::util::reg_get_dword(SETTINGS_KEY, "PauseInGames").unwrap_or(0) != 0;
        let game_text = "Game";
        let gw = b.measure(game_text, rf).cx + self.px(32.0);
        let gr = rect(next, rr.top, gw, self.px(24.0));
        if gr.right <= row_limit {
            let bg = if self.hover == Some(ID_GAME_MODE) {
                t.button_hover
            } else if game_on {
                gui::mix(t.card, t.accent, 0.24)
            } else {
                t.button
            };
            b.rrect(gr.left as f32, gr.top as f32, gw as f32, self.px(24.0) as f32, self.px(6.0) as f32, bg, 1.0);
            let gc = if game_on { t.accent } else { t.dim };
            b.text("\u{E7FC}", pill_gf, gc, rect(gr.left + self.px(7.0), gr.top, self.px(14.0), self.px(24.0)), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            b.text(game_text, rf, if game_on { t.text } else { t.dim }, rect(gr.left + self.px(22.0), gr.top, gw - self.px(26.0), self.px(24.0)), DT_LEFT | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(gr, ID_GAME_MODE);
        }
        top + self.px(if measured.is_some() { 110.0 } else { 96.0 })
    }

    fn tabs(&mut self, b: &mut Buffer, pad: i32, y: i32, w: i32) -> i32 {
        let t = self.theme;
        let f = self.fonts.get(self.px(14.0), 400, Face::Text);
        let fsel = self.fonts.get(self.px(14.0), 600, Face::Text);
        let mut x = pad;
        let h = self.px(36.0);
        for (i, name) in TABS.iter().enumerate() {
            let name = tr(name);
            let tw = b.measure(&name, fsel).cx + self.px(24.0);
            let r = rect(x, y, tw, h);
            if self.hover == Some(ID_TAB + i as u32) && i != self.tab {
                b.rrect(x as f32, (y + self.px(2.0)) as f32, tw as f32, (h - self.px(4.0)) as f32, self.px(4.0) as f32, t.button_hover, 1.0);
            }
            let sel = i == self.tab;
            b.text(&name, if sel { fsel } else { f }, if sel { t.text } else { t.dim }, r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            if sel {
                // The underline glides to the selected tab.
                let target = (x + self.px(12.0)) as f32;
                let tw2 = (tw - self.px(24.0)) as f32;
                if (self.underline.to - target).abs() > 0.5 {
                    if self.underline.to == 0.0 {
                        self.underline = Tween::new(target);
                        self.underline_w = Tween::new(tw2);
                    } else {
                        self.underline.go(target, 220.0);
                        self.underline_w.go(tw2, 220.0);
                    }
                }
            }
            self.hits.add(r, ID_TAB + i as u32);
            x += tw + self.px(4.0);
        }
        let line_y = y + h;
        b.fill(pad, line_y, w - 2 * pad, self.px(1.0).max(1), t.stroke);
        b.rrect(self.underline.value(), (line_y - self.px(3.0)) as f32, self.underline_w.value(), self.px(3.0) as f32, self.px(1.5) as f32, t.accent, 1.0);
        line_y + self.px(20.0)
    }

    /// A statistic card: icon, title, value (or "not enough data") and an explanation.
    #[allow(clippy::too_many_arguments)]
    fn stat_card(&mut self, b: &mut Buffer, r: RECT, icon: char, title: &str, value: Option<String>, note: &str) {
        let t = self.theme;
        b.card(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, self.px(12.0) as f32, t.card, t.stroke);
        let p = self.px(16.0);
        // The icon on a small tinted tile, the title beside it.
        let tile = self.px(26.0);
        let tile_y = r.top + p - self.px(3.0);
        b.rrect((r.left + p) as f32, tile_y as f32, tile as f32, tile as f32, self.px(6.0) as f32, gui::mix(t.card, t.accent, pill_tint(&t)), 1.0);
        let gf = self.fonts.get(self.px(14.0), 400, Face::Icons);
        b.text(&icon.to_string(), gf, t.accent, rect(r.left + p, tile_y, tile, tile), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        let tf = self.fonts.get(self.px(14.5), 400, Face::Text);
        let tx = r.left + p + tile + self.px(10.0);
        b.text(title, tf, t.dim, rect(tx, tile_y, r.right - p - tx, tile), DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        // No value yet: a dash; the note below says what it needs.
        let f = self.fonts.get(self.px(27.0), 600, Face::Display);
        let (text, c) = match &value {
            Some(v) => (v.clone(), t.text),
            None => ("\u{2014}".to_string(), t.faint),
        };
        b.text(
            &text,
            f,
            c,
            rect(r.left + p, r.top + p + self.px(26.0), r.right - r.left - 2 * p, self.px(34.0)),
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
        let nf = self.fonts.get(self.px(13.5), 400, Face::Text);
        b.text(
            note,
            nf,
            t.faint,
            rect(r.left + p, r.top + p + self.px(62.0), r.right - r.left - 2 * p, r.bottom - r.top - p - self.px(62.0) - self.px(6.0)),
            DT_LEFT | DT_WORDBREAK | DT_END_ELLIPSIS,
        );
    }

    /// Time left: on battery from the average rate; while charging, the time to full.
    fn time_left(&self) -> (Option<String>, String) {
        let st = &self.stats;
        let d = &self.status;
        if !d.connected {
            return (None, tr("The device is not connected."));
        }
        if d.awaiting_report {
            return (None, tr(AWAITING_REPORT_LABEL));
        }
        if d.is_full() {
            return (Some(tr("Full")), tr("On power and fully charged."));
        }
        // The average when there is one; before that an early estimate from what was measured so
        // far, said as such.
        let early = |e: &stats::Estimate, text: &str| trf(text, &[("time", &fmt_hours(e.secs as f64 / 3600.0)), ("rate", &fmt_rate(e.rate))]);
        if d.charging {
            return match st.time_left(d.percent, true) {
                Some((h, e)) if !e.early => (Some(fmt_hours(h)), tr("Until full, at the average charge rate.")),
                Some((h, e)) => {
                    (Some(fmt_hours(h)), early(&e, n_("Early estimate at {rate}, from {time} of measured charging. It gets more exact over time.")))
                }
                None => (None, tr("Charging. The time to full needs a measured charge first.")),
            };
        }
        match st.time_left(d.percent, false) {
            Some((h, e)) if !e.early => (Some(fmt_hours(h)), trf("On battery, at {rate} (average).", &[("rate", &fmt_rate(e.rate))])),
            Some((h, e)) => {
                (Some(fmt_hours(h)), early(&e, n_("Early estimate at {rate}, from {time} of measured use on battery. It gets more exact over time.")))
            }
            None => (None, tr("Shown from the first 1% drop measured on battery.")),
        }
    }

    fn counted_discharges(&self) -> (usize, u64) {
        let v: Vec<_> = self.stats.discharges.iter().filter(|s| stats::counts_discharge(s)).collect();
        (v.len(), v.iter().map(|s| s.secs()).sum())
    }

    fn counted_charges(&self) -> usize {
        self.stats.charges.iter().filter(|s| stats::counts_charge(s)).count()
    }

    fn overview(&mut self, b: &mut Buffer, pad: i32, y: i32, w: i32, h: i32) {
        let now = history::now_secs();
        let gap = self.px(12.0);
        let card_h = self.px(118.0);
        let cw = (w - 2 * pad - 3 * gap) / 4;
        let (tl, tl_note) = self.time_left();
        let (n, secs) = self.counted_discharges();
        let st = self.stats.clone();
        let cards: [(char, String, Option<String>, String); 4] = [
            ('\u{E916}', tr("Time left"), tl, tl_note),
            (
                '\u{E83F}',
                tr("Battery life"),
                st.battery_life_h.map(fmt_hours),
                if n > 0 {
                    trf(
                        "Full to empty. Measured on battery: {time}, sessions: {count}.",
                        &[("time", &fmt_hours(secs as f64 / 3600.0)), ("count", &n.to_string())],
                    )
                } else {
                    tr("Full to empty at the average rate.")
                },
            ),
            ('\u{E9D2}', tr("Discharge rate"), st.discharge_rate.map(fmt_rate), tr("Average drop while on battery.")),
            (
                '\u{E945}',
                tr("Last charged"),
                if self.status.charging && !self.status.awaiting_report { Some(tr("Now")) } else { st.last_charged.map(|t| fmt_ago(t, now)) },
                st.last_charged
                    .map(|t| trf("Charge ended {when}.", &[("when", &fmt_when(t, now))]))
                    .unwrap_or_else(|| tr("No charge recorded in the last 7 days.")),
            ),
        ];
        for (i, (icon, title, value, note)) in cards.into_iter().enumerate() {
            let r = rect(pad + i as i32 * (cw + gap), y, cw, card_h);
            self.stat_card(b, r, icon, &title, value, &note);
        }
        let y = y + card_h + gap;
        // Info card at the bottom, the chart fills the rest.
        let info = self.info_rows(now);
        let lf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let label_width = info.iter().map(|(label, _)| b.measure(label, lf).cx).max().unwrap_or(0) + self.px(2.0);
        let grid = InfoGrid::new(w - 2 * pad - 2 * self.px(16.0), label_width, self.px(8.0), self.px(84.0));
        let extra_rows = info.len().div_ceil(grid.columns).saturating_sub(3) as i32;
        let info_h = self.px(124.0) + extra_rows * self.px(28.0);
        let chart_h = (h - y - info_h - gap - pad).max(self.px(160.0));
        if self.two_charts() {
            // Earbuds: one chart per bud.
            let half = (w - 2 * pad - gap) / 2;
            self.chart_card(b, rect(pad, y, half, chart_h), &tr("Left bud, last 24 hours"), 24 * 3600, false, 1);
            self.chart_card(b, rect(pad + half + gap, y, half, chart_h), &tr("Right bud, last 24 hours"), 24 * 3600, false, 2);
        } else {
            self.chart_card(b, rect(pad, y, w - 2 * pad, chart_h), &tr("Last 24 hours"), 24 * 3600, false, 0);
        }
        self.info_card(b, rect(pad, y + chart_h + gap, w - 2 * pad, info_h), &info, &grid);
    }

    fn info_rows(&self, now: u64) -> Vec<(String, String)> {
        let d = &self.status;
        let mut rows: Vec<(&str, String)> = vec![
            (n_("Type"), d.kind.label()),
            (n_("Connection"), if d.via.is_empty() { "-".into() } else { tr(&d.via) }),
            (n_("Hardware ID"), d.hw.map(|(v, p)| format!("{v:04X}:{p:04X}")).unwrap_or_else(|| "-".into())),
            (n_("Readings stored"), trf("{count} (7 days)", &[("count", &self.stats.readings.to_string())])),
            (n_("History since"), self.stats.first_reading.map(|t| fmt_when(t, now)).unwrap_or_else(|| "-".into())),
            (n_("Device key"), d.key.clone()),
        ];
        if !d.detail.is_empty() {
            rows.insert(2, (n_("Details"), shown_detail(&d.detail)));
        }
        if let Some(dock) = d.dock_text() {
            rows.insert(2, (n_("Dock battery"), dock));
        }
        if d.millivolts > 0 {
            rows.insert(2, (n_("Battery voltage"), format!("{} mV", d.millivolts)));
        }
        rows.into_iter().map(|(label, value)| (tr(label), value)).collect()
    }

    fn info_card(&mut self, b: &mut Buffer, r: RECT, rows: &[(String, String)], grid: &InfoGrid) {
        let t = self.theme;
        b.card(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, self.px(12.0) as f32, t.card, t.stroke);
        let p = self.px(16.0);
        let hf = self.fonts.get(self.px(15.5), 600, Face::Text);
        b.text(&tr("Device information"), hf, t.text, rect(r.left + p, r.top + p - self.px(2.0), self.px(300.0), self.px(22.0)), DT_LEFT | DT_SINGLELINE);
        let lf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let vf = self.fonts.get(self.px(14.5), 400, Face::Text);
        let flags = DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
        for (i, (label, value)) in rows.iter().enumerate() {
            let cx = r.left + p + (i % grid.columns) as i32 * grid.cell_width;
            let cy = r.top + p + (1 + i / grid.columns) as i32 * self.px(28.0);
            let (label_rect, value_rect) = grid.text_rects(cx, cy, self.px(22.0));
            b.text(label, lf, t.faint, label_rect, flags);
            b.text(value, vf, t.text, value_rect, flags);
        }
    }

    fn history_tab(&mut self, b: &mut Buffer, pad: i32, y: i32, w: i32, h: i32) {
        self.history_tab_in(b, pad, y, w - 2 * pad, h);
    }

    fn history_tab_in(&mut self, b: &mut Buffer, x_left: i32, y: i32, avail_w: i32, h: i32) {
        let t = self.theme;
        let gap = self.px(12.0);
        // Range selector.
        let f = self.fonts.get(self.px(14.5), 400, Face::Text);
        let mut x = x_left;
        let rh = self.px(30.0);
        let widths: Vec<i32> = RANGES.iter().map(|(n, _)| b.measure(&tr(n), f).cx + self.px(24.0)).collect();
        let total: i32 = widths.iter().sum();
        b.card(x as f32, y as f32, total as f32, rh as f32, self.px(6.0) as f32, t.card, t.stroke);
        for (i, (name, _)) in RANGES.iter().enumerate() {
            let r = rect(x, y, widths[i], rh);
            if i == self.range {
                b.rrect(
                    (x + self.px(3.0)) as f32,
                    (y + self.px(3.0)) as f32,
                    (widths[i] - self.px(6.0)) as f32,
                    (rh - self.px(6.0)) as f32,
                    self.px(4.0) as f32,
                    gui::mix(t.card, t.accent, 0.25),
                    1.0,
                );
            } else if self.hover == Some(ID_RANGE + i as u32) {
                b.rrect(
                    (x + self.px(3.0)) as f32,
                    (y + self.px(3.0)) as f32,
                    (widths[i] - self.px(6.0)) as f32,
                    (rh - self.px(6.0)) as f32,
                    self.px(4.0) as f32,
                    t.card_hover,
                    1.0,
                );
            }
            b.text(&tr(name), f, if i == self.range { t.text } else { t.dim }, r, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(r, ID_RANGE + i as u32);
            x += widths[i];
        }
        let y = y + rh + gap;
        let lists_h = self.px(210.0);
        let bottom_pad = self.px(20.0);
        let chart_h = (h - y - lists_h - gap - bottom_pad).max(self.px(200.0));
        let (label, span) = RANGES[self.range];
        if self.two_charts() {
            if avail_w >= self.px(480.0) {
                let half = (avail_w - gap) / 2;
                self.chart_card(b, rect(x_left, y, half, chart_h), &trf("Left bud, last {range}", &[("range", &tr(label))]), span, true, 1);
                self.chart_card(b, rect(x_left + half + gap, y, avail_w - half - gap, chart_h), &trf("Right bud, last {range}", &[("range", &tr(label))]), span, true, 2);
            } else {
                let half = (chart_h - gap) / 2;
                self.chart_card(b, rect(x_left, y, avail_w, half), &trf("Left bud, last {range}", &[("range", &tr(label))]), span, true, 1);
                self.chart_card(
                    b,
                    rect(x_left, y + half + gap, avail_w, chart_h - half - gap),
                    &trf("Right bud, last {range}", &[("range", &tr(label))]),
                    span,
                    true,
                    2,
                );
            }
        } else {
            self.chart_card(b, rect(x_left, y, avail_w, chart_h), &trf("Battery level, last {range}", &[("range", &tr(label))]), span, true, 0);
        }
        let y = y + chart_h + gap;
        let half = (avail_w - gap) / 2;
        self.sessions_card(b, rect(x_left, y, half, lists_h), true);
        self.sessions_card(b, rect(x_left + half + gap, y, avail_w - half - gap, lists_h), false);
    }

    fn sessions_card(&mut self, b: &mut Buffer, r: RECT, charging: bool) {
        let t = self.theme;
        let now = history::now_secs();
        b.card(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, self.px(12.0) as f32, t.card, t.stroke);
        let p = self.px(16.0);
        let hf = self.fonts.get(self.px(15.5), 600, Face::Text);
        let gf = self.fonts.get(self.px(15.0), 400, Face::Icons);
        let (icon, title, c) = if charging { ('\u{E945}', tr("Charging history"), t.blue) } else { ('\u{E83F}', tr("Discharge history"), t.green) };
        b.text(&icon.to_string(), gf, c, rect(r.left + p, r.top + p, self.px(20.0), self.px(22.0)), DT_LEFT | DT_SINGLELINE);
        b.text(&title, hf, t.text, rect(r.left + p + self.px(24.0), r.top + p - self.px(1.0), self.px(300.0), self.px(22.0)), DT_LEFT | DT_SINGLELINE);
        let list: Vec<stats::Session> = if charging {
            self.stats.charges.iter().rev().filter(|s| s.to > s.from || s.completed).copied().collect()
        } else {
            self.stats.discharges.iter().rev().filter(|s| s.from > s.to).copied().collect()
        };
        let lf = self.fonts.get(self.px(14.5), 400, Face::Text);
        let row_h = self.px(28.0);
        let mut yy = r.top + p + self.px(30.0);
        if list.is_empty() {
            let msg = if charging { tr("No charging recorded in the last 7 days.") } else { tr("No time on battery recorded yet.") };
            b.text(&msg, lf, t.faint, rect(r.left + p, yy, r.right - r.left - 2 * p, row_h), DT_LEFT | DT_SINGLELINE | DT_VCENTER);
            return;
        }
        let inner = r.right - r.left - 2 * p;
        for s in list.iter() {
            if yy + row_h > r.bottom - p / 2 {
                break;
            }
            let when = if charging { fmt_when(s.start, now) } else { format!("{} - {}", fmt_when(s.start, now), fmt_when(s.end, now)) };
            let levels = format!("{}% → {}%", s.from, s.to);
            let tail = if charging {
                format!("{}{}", fmt_hours(s.secs() as f64 / 3600.0), if s.completed { format!(" · {}", tr("full")) } else { String::new() })
            } else {
                format!("{} · {}", fmt_hours(s.secs() as f64 / 3600.0), fmt_rate(-s.rate()))
            };
            let c1 = inner * 46 / 100;
            let c2 = inner * 22 / 100;
            b.text(&when, lf, t.dim, rect(r.left + p, yy, c1, row_h), DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            b.text(&levels, lf, t.text, rect(r.left + p + c1, yy, c2, row_h), DT_LEFT | DT_SINGLELINE | DT_VCENTER);
            b.text(&tail, lf, t.faint, rect(r.left + p + c1 + c2, yy, inner - c1 - c2, row_h), DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            yy += row_h;
            if yy + row_h <= r.bottom - p / 2 {
                b.fill(r.left + p, yy - 1, inner, 1, t.stroke);
            }
        }
    }

    fn stats_tab(&mut self, b: &mut Buffer, pad: i32, y: i32, w: i32, h: i32) {
        self.stats_tab_in(b, pad, y, w - 2 * pad, h);
    }

    fn stats_tab_in(&mut self, b: &mut Buffer, x_left: i32, y: i32, avail_w: i32, h: i32) {
        let now = history::now_secs();
        let gap = self.px(12.0);
        let cw = (avail_w - 2 * gap) / 3;
        let card_h = self.px(142.0);
        let st = self.stats.clone();
        let (n, secs) = self.counted_discharges();
        let nc = self.counted_charges();
        let (tl, tl_note) = self.time_left();
        let cards: [(char, String, Option<String>, String); 6] = [
            (
                '\u{E83F}',
                tr("Average battery life"),
                st.battery_life_h.map(fmt_hours),
                match st.battery_life_h {
                    Some(_) => trf(
                        "Full to empty at the average rate. Measured on battery: {time}, sessions: {count}.",
                        &[("time", &fmt_hours(secs as f64 / 3600.0)), ("count", &n.to_string())],
                    ),
                    None => tr("Needs at least an hour of measured use on battery, with a drop of 5% or more."),
                },
            ),
            ('\u{E916}', tr("Estimated time left"), tl, tl_note),
            (
                '\u{E9D2}',
                tr("Average discharge rate"),
                st.discharge_rate.map(fmt_rate),
                tr("Percent lost per hour of use on battery. Gaps in monitoring are left out."),
            ),
            (
                '\u{E945}',
                tr("Average charge rate"),
                st.charge_rate.map(fmt_rate),
                match nc {
                    0 => tr("Needs a measured charge of 5% or more."),
                    n => trf("Percent gained per hour. Charging sessions: {count}.", &[("count", &n.to_string())]),
                },
            ),
            ('\u{E81C}', tr("Full charge (0 → 100%)"), st.full_charge_h.map(fmt_hours), tr("Estimated from the average charge rate.")),
            (
                '\u{E823}',
                tr("Average charging session"),
                st.avg_charge_session_h.map(fmt_hours),
                st.last_charged
                    .map(|t| trf("Last charge ended {when}.", &[("when", &fmt_when(t, now))]))
                    .unwrap_or_else(|| tr("No charge recorded in the last 7 days.")),
            ),
        ];
        for (i, (icon, title, value, note)) in cards.into_iter().enumerate() {
            let r = rect(x_left + (i as i32 % 3) * (cw + gap), y + (i as i32 / 3) * (card_h + gap), cw, card_h);
            self.stat_card(b, r, icon, &title, value, &note);
        }
        // Monitoring summary.
        let t = self.theme;
        let y = y + 2 * (card_h + gap);
        let bottom_pad = self.px(20.0);
        let r = rect(x_left, y, avail_w, (h - y - bottom_pad).clamp(self.px(90.0), self.px(150.0)));
        b.card(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, self.px(12.0) as f32, t.card, t.stroke);
        let p = self.px(16.0);
        let hf = self.fonts.get(self.px(15.5), 600, Face::Text);
        b.text(
            &tr("How these figures are made"),
            hf,
            t.text,
            rect(r.left + p, r.top + p - self.px(2.0), r.right - r.left - 2 * p, self.px(22.0)),
            DT_LEFT | DT_SINGLELINE,
        );
        let nf = self.fonts.get(self.px(14.5), 400, Face::Text);
        let (readings, time) = (st.readings.to_string(), fmt_hours(st.monitored_secs as f64 / 3600.0));
        let first = match st.first_reading {
            Some(t) => trf("{count} readings over {time} of monitoring since {when}.", &[("count", &readings), ("time", &time), ("when", &fmt_when(t, now))]),
            None => trf("{count} readings over {time} of monitoring.", &[("count", &readings), ("time", &time)]),
        };
        let text = format!(
            "{first} {}",
            tr(
                "Only measured stretches count: time when BatteryHub was not running, the PC was off or the device was disconnected is left out, and nothing is filled in between readings. Sessions shorter than 30 minutes on battery or 5 minutes on power, or charges under 5%, are not used for averages."
            )
        );
        b.text(
            &text,
            nf,
            t.dim,
            rect(r.left + p, r.top + p + self.px(26.0), r.right - r.left - 2 * p, r.bottom - r.top - p - self.px(30.0)),
            DT_LEFT | DT_WORDBREAK,
        );
    }

    /// Card with a smooth chart of the level over `span` seconds up to now: green on battery, blue
    /// while charging (with a band behind it), nothing where there was no reading.
    #[allow(clippy::too_many_arguments)]
    fn chart_card(&mut self, b: &mut Buffer, r: RECT, title: &str, span: u64, markers: bool, which: u8) {
        self.chart_card_ex(b, r, title, span, markers, which, false, true);
    }

    fn draw_range_pills(&mut self, b: &mut Buffer, right_x: i32, y: i32) -> i32 {
        let t = self.theme;
        let lf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let rh = self.px(26.0);
        let widths: Vec<i32> = RANGES.iter().map(|(name, _)| b.measure(&tr(name), lf).cx + self.px(18.0)).collect();
        let total_rw: i32 = widths.iter().sum();
        let mut rx = right_x - total_rw;
        b.card(rx as f32, y as f32, total_rw as f32, rh as f32, self.px(7.0) as f32, t.bg, t.stroke);
        for (i, (name, _)) in RANGES.iter().enumerate() {
            let rr = rect(rx, y, widths[i], rh);
            if i == self.range {
                b.rrect((rx + self.px(2.0)) as f32, (y + self.px(2.0)) as f32, (widths[i] - self.px(4.0)) as f32, (rh - self.px(4.0)) as f32, self.px(5.0) as f32, gui::mix(t.card, t.accent, pill_tint(&t)), 1.0);
            } else if self.hover == Some(ID_RANGE + i as u32) {
                b.rrect((rx + self.px(2.0)) as f32, (y + self.px(2.0)) as f32, (widths[i] - self.px(4.0)) as f32, (rh - self.px(4.0)) as f32, self.px(5.0) as f32, t.card_hover, 1.0);
            }
            b.text(&tr(name), lf, if i == self.range { t.text } else { t.dim }, rr, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            self.hits.add(rr, ID_RANGE + i as u32);
            rx += widths[i];
        }
        total_rw
    }

    #[allow(clippy::too_many_arguments)]
    fn chart_card_ex(&mut self, b: &mut Buffer, r: RECT, title: &str, span: u64, markers: bool, which: u8, show_ranges: bool, show_legend: bool) {
        let t = self.theme;
        b.card(r.left as f32, r.top as f32, (r.right - r.left) as f32, (r.bottom - r.top) as f32, self.px(12.0) as f32, t.card, t.stroke);
        let p = self.px(16.0);
        let hf = self.fonts.get(self.px(15.5), 600, Face::Text);
        let lf = self.fonts.get(self.px(13.5), 400, Face::Text);
        let mut right_bound = r.right - p;
        if show_ranges {
            let total_rw = self.draw_range_pills(b, r.right - p, r.top + p - self.px(4.0));
            right_bound = r.right - p - total_rw - self.px(14.0);
        }
        let min_title_space = (r.left + p + b.measure(title, hf).cx).min(r.left + p + self.px(120.0));
        // Legend placed to the right of available header space (before range pills if shown).
        let mut lx = right_bound;
        if show_legend {
            for (label, c) in [(tr("Charging"), t.blue), (tr("On battery"), t.green)] {
                let lw = b.measure(&label, lf).cx;
                if lx - lw - self.px(24.0) < min_title_space {
                    break;
                }
                lx -= lw;
                b.text(&label, lf, t.dim, rect(lx, r.top + p - self.px(1.0), lw + 2, self.px(20.0)), DT_LEFT | DT_SINGLELINE);
                lx -= self.px(14.0);
                b.rrect(lx as f32, (r.top + p + self.px(4.0)) as f32, self.px(10.0) as f32, self.px(10.0) as f32, self.px(3.0) as f32, c, 1.0);
                lx -= self.px(14.0);
            }
        }
        let title_w = (lx - (r.left + p) - self.px(8.0)).max(0);
        b.text(title, hf, t.text, rect(r.left + p, r.top + p - self.px(2.0), title_w, self.px(22.0)), DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS);
        let axis_w = self.px(44.0);
        let plot = RECT { left: r.left + p + axis_w, top: r.top + p + self.px(36.0), right: r.right - p, bottom: r.bottom - p - self.px(24.0) };
        if plot.right - plot.left < 50 || plot.bottom - plot.top < 40 {
            return;
        }
        let now = history::now_secs();
        let from = now - span;
        self.charts.push((plot, from, now, which));
        self.hits.add(plot, ID_CHART + self.charts.len() as u32 - 1);
        let (x0, x1, y0, y1) = (plot.left as f32, plot.right as f32, plot.top as f32, plot.bottom as f32);
        let to_x = |tt: u64| x0 + (x1 - x0) * (tt.saturating_sub(from) as f32 / span as f32).clamp(0.0, 1.0);
        let to_y = |l: f64| y1 - (y1 - y0) * l as f32 / 100.0;
        // Grid: 0, 50, 100 % with labels.
        let af = self.fonts.get(self.px(12.5), 400, Face::Text);
        for l in [0u8, 25, 50, 75, 100] {
            let y = to_y(f64::from(l)).round() as i32;
            let c = if l % 50 == 0 { t.stroke } else { gui::mix(t.card, t.stroke, 0.5) };
            b.fill(plot.left, y, plot.right - plot.left, 1, c);
            if l % 50 == 0 {
                b.text(
                    &format!("{l}%"),
                    af,
                    t.faint,
                    rect(r.left + p, y - self.px(8.0), axis_w - self.px(8.0), self.px(16.0)),
                    DT_RIGHT | DT_SINGLELINE | DT_VCENTER,
                );
            }
        }
        // Subtle dashed warning line at the device's low-battery threshold.
        let thresh = crate::settings::threshold(SETTINGS_KEY, &self.status.key);
        if (1..100).contains(&thresh) {
            let ty = to_y(f64::from(thresh)).round() as i32;
            let tc = gui::mix(t.card, t.red, 0.55);
            let mut xx = plot.left;
            let dash = self.px(4.0).max(2);
            while xx < plot.right {
                b.fill(xx, ty, dash.min(plot.right - xx), 1, tc);
                xx += dash * 2;
            }
            if (8..=42).contains(&thresh) || (58..=92).contains(&thresh) {
                let tf_small = self.fonts.get(self.px(11.5), 600, Face::Text);
                b.text(&format!("{thresh}%"), tf_small, gui::mix(t.faint, t.red, 0.72), rect(r.left + p, ty - self.px(8.0), axis_w - self.px(8.0), self.px(16.0)), DT_RIGHT | DT_SINGLELINE | DT_VCENTER);
            }
        }
        // Time axis: every 6 h for a day, else local midnights.
        let mut ticks: Vec<(u64, String)> = Vec::new();
        if span <= 24 * 3600 {
            let mut tt = local_midnight(from);
            while tt <= now {
                if tt >= from {
                    let l = local(tt);
                    ticks.push((tt, format!("{:02}:00", l.hour)));
                }
                tt += 6 * 3600;
            }
        } else {
            let mut tt = local_midnight(from) + 86_400;
            while tt <= now {
                // Days are not always 24 h long (daylight saving): find the real midnight.
                let m = local_midnight(tt + 3 * 3600);
                ticks.push((m, tr(DAYS[local(m).weekday as usize % 7])));
                tt = m + 86_400;
            }
        }
        for (tt, label) in &ticks {
            let x = to_x(*tt).round() as i32;
            let mut yy = plot.top;
            while yy < plot.bottom {
                b.fill(x, yy, 1, self.px(2.0).max(1), t.stroke);
                yy += self.px(5.0).max(3);
            }
            let lw = b.measure(label, af).cx;
            b.text(label, af, t.faint, rect(x - lw / 2, plot.bottom + self.px(5.0), lw + 2, self.px(16.0)), DT_LEFT | DT_SINGLELINE);
        }
        // Data, drawn in from the left while `reveal` runs.
        let limit = x0 + (x1 - x0) * gui::ease_out(self.reveal.value());
        let segs = history::segments(self.series_of(which), from, now);
        let lw = (2.0 * self.s).max(1.5);
        if segs.is_empty() {
            let mf = self.fonts.get(self.px(14.5), 400, Face::Text);
            b.text(&tr("No readings in this period yet."), mf, t.faint, plot, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        }
        for seg in &segs {
            // A smooth curve like the sensor charts'; the newest reading is drawn up to its time.
            let line = history::curve(seg);
            for (i, &(a, ya)) in line.iter().enumerate() {
                let xa = to_x(a.t);
                if xa > limit {
                    break;
                }
                let c = if a.charging() { t.blue } else { t.green };
                if let Some(&(n, yn)) = line.get(i + 1) {
                    let (full, ya, yn) = (to_x(n.t), to_y(ya), to_y(yn));
                    let xb = full.min(limit);
                    let height = |x: f32| ya + (yn - ya) * ((x - xa) / (full - xa).max(0.001)).clamp(0.0, 1.0);
                    if a.charging() && xb > xa {
                        b.rrect(xa, y0, xb - xa, y1 - y0, 0.0, c, 0.10);
                    }
                    let nc = if n.charging() { t.blue } else { t.green };
                    for col in xa.round() as i32..xb.round() as i32 {
                        b.column_fade(col, height(col as f32 + 0.5), y1, nc, 0.22);
                    }
                    b.line(xa, ya, xb.max(xa), height(xb), lw, nc, 1.0);
                }
                // Charge start / end markers.
                if markers && i > 0 && a.charging() != line[i - 1].0.charging() {
                    b.circle(xa, to_y(ya), 4.0 * self.s, t.card, 1.0);
                    b.circle(xa, to_y(ya), 3.0 * self.s, t.blue, 1.0);
                }
            }
            if let Some(&(last, y)) = line.last()
                && to_x(last.t) <= limit
            {
                let c = if last.charging() { t.blue } else { t.green };
                b.circle(to_x(last.t), to_y(y), 3.5 * self.s, c, 1.0);
            }
        }
    }

    // ---- hover crosshair -------------------------------------------------------------------

    /// Level shown at time `tt`, from the readings (None in a gap or after the last reading).
    fn level_at(&self, which: u8, tt: u64) -> Option<Point> {
        let segs = history::segments(self.series_of(which), tt.saturating_sub(8 * 86_400), history::now_secs());
        for seg in segs {
            let (Some(first), Some(last)) = (seg.first(), seg.last()) else { continue };
            if tt < first.t || tt > last.t + 90 {
                continue;
            }
            return seg.iter().rev().find(|p| p.t <= tt).copied();
        }
        None
    }

    /// Draws the chart area with the crosshair into the overlay and shows it.
    fn paint_overlay(&mut self, hdc: HDC) {
        let Some(i) = self.hover.and_then(|h| h.checked_sub(ID_CHART)) else { return };
        let (Some(&(plot, from, to, which)), Some(m)) = (self.charts.get(i as usize), self.mouse) else { return };
        let t = self.theme;
        let pad = self.px(150.0);
        // The area covers the plot plus room for the label box.
        let area = RECT { left: (plot.left - pad).max(0), top: plot.top - self.px(4.0), right: plot.right + self.px(4.0), bottom: plot.bottom + self.px(4.0) };
        let (aw, ah) = (area.right - area.left, area.bottom - area.top);
        if self.overlay.as_ref().is_none_or(|o| o.size() != (aw, ah)) {
            self.overlay = Buffer::new(aw, ah);
        }
        let x = m.x.clamp(plot.left, plot.right);
        let tt = from + ((x - plot.left) as f64 / (plot.right - plot.left) as f64 * (to - from) as f64) as u64;
        let (ox, oy) = (x - area.left, plot.top - area.top);
        let ph = plot.bottom - plot.top;
        let (text, dot) = match self.level_at(which, tt) {
            Some(p) => {
                let on_curve = history::segments(self.series_of(which), from, to)
                    .iter()
                    .find_map(|seg| history::curve_at(&history::curve(seg), tt))
                    .unwrap_or(f64::from(p.level));
                let y = plot.bottom - (ph as f32 * on_curve as f32 / 100.0) as i32;
                (
                    format!("{}  ·  {}%  ·  {}", fmt_when(tt, history::now_secs()), p.level, if p.charging() { tr("charging") } else { tr("on battery") }),
                    Some((y, p.charging())),
                )
            }
            None => (format!("{}  ·  {}", fmt_when(tt, history::now_secs()), tr("no reading")), None),
        };
        let f = self.fonts.get((13.5 * self.s).round() as i32, 400, Face::Text);
        let (Some(o), Some(base)) = (self.overlay.as_mut(), self.base.as_ref()) else { return };
        unsafe {
            let _ = BitBlt(o.dc, 0, 0, aw, ah, Some(base.dc), area.left, area.top, SRCCOPY);
        }
        o.fill(ox, oy, 1, ph, t.dim);
        if let Some((y, chg)) = dot {
            o.circle(ox as f32 + 0.5, (y - area.top) as f32, 5.0 * self.s, t.card, 1.0);
            o.circle(ox as f32 + 0.5, (y - area.top) as f32, 3.5 * self.s, if chg { t.blue } else { t.green }, 1.0);
        }
        let sz = o.measure(&text, f);
        let (bw, bh) = (sz.cx + (20.0 * self.s) as i32, sz.cy + (10.0 * self.s) as i32);
        let mut bx = ox + (10.0 * self.s) as i32;
        if bx + bw > aw {
            bx = ox - bw - (10.0 * self.s) as i32;
        }
        let by = oy + (6.0 * self.s) as i32;
        o.card(bx as f32, by as f32, bw as f32, bh as f32, 4.0 * self.s, t.card_hover, t.stroke);
        o.text(&text, f, t.text, rect(bx, by, bw, bh), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        unsafe {
            let _ = BitBlt(hdc, area.left, area.top, aw, ah, Some(o.dc), 0, 0, SRCCOPY);
        }
    }
}

fn state_label(d: &DeviceStatus, t: &Theme) -> (String, COLORREF) {
    let (s, c) = state_label_en(d, t);
    (tr(s), c)
}

fn state_label_en(d: &DeviceStatus, t: &Theme) -> (&'static str, COLORREF) {
    if !d.connected {
        (n_("Disconnected"), t.faint)
    } else if d.asleep {
        (n_("Asleep"), t.faint)
    } else if d.awaiting_report {
        (AWAITING_REPORT_LABEL, t.faint)
    } else if d.shows_full() {
        (n_("Fully charged"), t.green)
    } else if d.charging || d.is_charging_estimated() {
        (n_("Charging"), t.blue)
    } else {
        (n_("On battery"), t.dim)
    }
}

fn hover_id(d: &Dash) -> Option<u32> {
    d.hover
}

/// The hit id is one of the charts.
fn is_chart(id: Option<u32>) -> bool {
    id.is_some_and(|i| (ID_CHART..ID_CHART + 3).contains(&i))
}

fn set_key_prop(hwnd: HWND, key: &str) {
    if hwnd.0.is_null() {
        return;
    }
    let id = crate::util::fnv1a(key) as usize | 1;
    unsafe {
        let _ = SetPropW(hwnd, KEY_PROP, Some(windows::Win32::Foundation::HANDLE(id as *mut c_void)));
    }
}

/// Returns `Some(id)` only when mouse-down and mouse-up hit the same non-chart control.
fn finish_press(pressed: &mut Option<u32>, hit: Option<u32>) -> Option<u32> {
    let was = pressed.take();
    if hit.is_some() && hit == was { hit } else { None }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                with(|d| {
                    if d.dirty || d.animating() || d.base.is_none() {
                        d.render();
                    }
                    if let Some(b) = &d.base {
                        b.blit(hdc);
                    }
                    if d.mouse.is_some() && is_chart(hover_id(d)) {
                        d.paint_overlay(hdc);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER if wp.0 == TIMER_ANIM => {
                let still = with(|d| {
                    d.dirty = true;
                    d.animating()
                })
                .unwrap_or(false);
                let _ = InvalidateRect(Some(hwnd), None, false);
                if !still {
                    let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_FEEDBACK => {
                let _ = KillTimer(Some(hwnd), TIMER_FEEDBACK);
                with(|d| {
                    d.refreshed_at = None;
                    d.invalidate();
                });
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
                with(|d| {
                    if !d.tracking {
                        let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        d.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let was = d.hover;
                    let redraw = d.update_pointer(Some(POINT { x, y }));
                    let h = d.hover;
                    if redraw {
                        d.invalidate();
                    } else if is_chart(h) || is_chart(was) {
                        // Only the crosshair moved: base stays, the chart area is drawn again.
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    let cursor = if h.is_some_and(|i| !is_chart(Some(i))) { IDC_HAND } else { IDC_ARROW };
                    SetCursor(LoadCursorW(None, cursor).ok());
                });
                LRESULT(0)
            }
            0x02A3 /* WM_MOUSELEAVE */ => {
                with(|d| {
                    d.tracking = false;
                    if d.update_pointer(None) {
                        d.invalidate();
                    }
                });
                LRESULT(0)
            }
            WM_SETCURSOR if (lp.0 & 0xFFFF) as u32 == HTCLIENT => LRESULT(1),
            WM_LBUTTONDOWN => {
                let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
                let captured = with(|d| {
                    d.pressed = d.hits.at(x, y);
                    d.pressed.is_some()
                })
                .unwrap_or(false);
                if captured {
                    SetCapture(hwnd);
                }
                LRESULT(0)
            }
            WM_CAPTURECHANGED => {
                with(|d| {
                    d.pressed = None;
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
                // Read `pressed` BEFORE `ReleaseCapture()` because `ReleaseCapture` synchronously
                // sends `WM_CAPTURECHANGED` and clears `d.pressed`.
                let (had_press, hit) = with(|d| {
                    let had = d.pressed.is_some();
                    let h = finish_press(&mut d.pressed, d.hits.at(x, y));
                    (had, h)
                })
                .unwrap_or((false, None));
                if had_press {
                    let _ = ReleaseCapture();
                }
                match hit {
                    Some(id) if (ID_TAB..ID_TAB + 3).contains(&id) => {
                        with(|d| d.set_tab((id - ID_TAB) as usize));
                    }
                    Some(id) if (ID_RANGE..ID_RANGE + 3).contains(&id) => {
                        with(|d| {
                            if d.range != (id - ID_RANGE) as usize {
                                d.range = (id - ID_RANGE) as usize;
                                d.reveal = Tween::new(0.0);
                                d.reveal.go(1.0, anim_ms(200.0));
                                d.start_anim();
                                d.invalidate();
                            }
                        });
                    }
                    Some(ID_RENAME) => {
                        if let Some((s, reported)) = with(|d| (d.status.clone(), d.reported.clone())) {
                            crate::rename::open(&s, &reported);
                        }
                    }
                    Some(ID_RESET) => {
                        // Asked outside `with`: the message box runs its own message loop.
                        if let Some(s) = with(|d| d.status.clone()) {
                            let answer = MessageBoxW(
                                Some(hwnd),
                                &HSTRING::from(reset_question(&s.name)),
                                &HSTRING::from(tr("Reset measurements")),
                                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                            );
                            if answer == IDYES {
                                if let Err(error) = reset_measurements(hwnd, &s.key) {
                                    show_history_error(hwnd, &error);
                                } else {
                                    with(|d| {
                                        d.load_history();
                                        d.invalidate();
                                    });
                                }
                            }
                        }
                    }
                    Some(ID_RESET_ICON) => {
                        if let Some(s) = with(|d| d.status.clone()) {
                            reset_icon(hwnd, &s.key);
                            with(|d| d.invalidate());
                        }
                    }
                    Some(ID_REFRESH) => {
                        if send_to_taskbar(hwnd, COPY_REFRESH, &[]) {
                            with(|d| d.mark_refreshed());
                        }
                    }
                    Some(id @ (ID_THRESHOLD | ID_THRESH_DEC | ID_THRESH_INC)) => {
                        if let Some(key) = with(|d| d.status.key.clone()) {
                            let cur = crate::settings::threshold(SETTINGS_KEY, &key);
                            let dir = match id {
                                ID_THRESH_DEC => -1,
                                ID_THRESH_INC => 1,
                                _ => 0,
                            };
                            let next = next_threshold(cur, dir);
                            if next != cur {
                                crate::settings::set_threshold(SETTINGS_KEY, &key, next);
                                send_to_taskbar(hwnd, COPY_SETTINGS_CHANGED, &[]);
                                with(|d| d.invalidate());
                            }
                        }
                    }
                    Some(ID_GAME_MODE) => {
                        let on = crate::util::reg_get_dword(SETTINGS_KEY, "PauseInGames").unwrap_or(0) != 0;
                        if let Some(k) = crate::install::create(crate::install::HKCU, SETTINGS_KEY) {
                            k.set_dword("PauseInGames", u32::from(!on));
                        }
                        send_to_taskbar(hwnd, COPY_SETTINGS_CHANGED, &[]);
                        with(|d| d.invalidate());
                    }
                    Some(ID_THEME) => {
                        let light = crate::util::reg_get_dword(SETTINGS_KEY, "DashboardTheme") == Some(1);
                        if let Some(k) = crate::install::create(crate::install::HKCU, SETTINGS_KEY) {
                            k.set_dword("DashboardTheme", u32::from(!light));
                        }
                        with(|d| {
                            d.theme = dashboard_theme();
                            gui::style_frame(hwnd, &d.theme);
                            d.invalidate();
                        });
                    }
                    Some(ID_DELETE) => {
                        // Asked outside `with`: the message box runs its own message loop.
                        if let Some(s) = with(|d| d.status.clone()).filter(|s| !s.connected) {
                            let answer = MessageBoxW(
                                Some(hwnd),
                                &HSTRING::from(delete_question(&s.name)),
                                &HSTRING::from(tr("Delete device")),
                                MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
                            );
                            if answer == IDYES {
                                if let Err(error) = delete_device(hwnd, &s.key) {
                                    show_history_error(hwnd, &error);
                                    return LRESULT(0);
                                }
                                // Another device, or close when it was the only one.
                                let next = with(|d| {
                                    d.devices.retain(|(o, _)| o.key != s.key);
                                    (!d.devices.is_empty()).then_some(0)
                                })
                                .flatten();
                                match next {
                                    Some(i) => {
                                        with(|d| d.switch_device(i));
                                    }
                                    None => {
                                        let _ = DestroyWindow(hwnd);
                                    }
                                }
                            }
                        }
                    }
                    Some(id) if id >= ID_DEVICE => {
                        with(|d| d.switch_device((id - ID_DEVICE) as usize));
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) as u16) as i16;
                if delta == 0 {
                    return LRESULT(0);
                }
                let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                with(|d| {
                    let lr = d.sidebar_list_rect;
                    if pt.x >= lr.left && pt.x < lr.right && pt.y >= lr.top && pt.y < lr.bottom {
                        let extra = usize::from(!d.devices.iter().any(|(s, _)| s.key == d.status.key));
                        let list_len = d.devices.len() + extra;
                        let max_top = list_len.saturating_sub(d.sidebar_max_visible.max(1));
                        let next = if delta > 0 { d.sidebar_top_idx.saturating_sub(1) } else { (d.sidebar_top_idx + 1).min(max_top) };
                        if next != d.sidebar_top_idx {
                            d.sidebar_top_idx = next;
                            let m = d.mouse;
                            d.update_pointer(m);
                            d.invalidate();
                        }
                    }
                });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let shift = (GetKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000) != 0;
                let ctrl = (GetKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0;
                if wp.0 == VK_ESCAPE.0 as usize {
                    let _ = DestroyWindow(hwnd);
                } else if wp.0 == VK_TAB.0 as usize {
                    with(|d| {
                        let next = if shift { (d.tab + TABS.len() - 1) % TABS.len() } else { (d.tab + 1) % TABS.len() };
                        d.set_tab(next);
                    });
                } else if wp.0 == VK_UP.0 as usize || wp.0 == VK_DOWN.0 as usize {
                    with(|d| {
                        let n = d.devices.len();
                        if n > 1 {
                            let cur = d.devices.iter().position(|(s, _)| s.key == d.status.key).unwrap_or(0);
                            let next = if wp.0 == VK_UP.0 as usize { (cur + n - 1) % n } else { (cur + 1) % n };
                            d.switch_device(next);
                        }
                    });
                } else if wp.0 == VK_F5.0 as usize || (ctrl && wp.0 == b'R' as usize) {
                    if send_to_taskbar(hwnd, COPY_REFRESH, &[]) {
                        with(|d| d.mark_refreshed());
                    }
                } else if matches!(wp.0, x if x == b'1' as usize || x == b'2' as usize || x == b'3' as usize) {
                    let r = wp.0 - b'1' as usize;
                    with(|d| {
                        if d.tab <= 1 && d.range != r {
                            d.range = r;
                            d.reveal = Tween::new(0.0);
                            d.reveal.go(1.0, anim_ms(200.0));
                            d.start_anim();
                            d.invalidate();
                        }
                    });
                }
                LRESULT(0)
            }
            WM_COPYDATA => {
                let Some(cds) = (lp.0 as *const COPYDATASTRUCT).as_ref() else {
                    return LRESULT(0);
                };
                if cds.cbData > 1_048_576 || !crate::install::is_same_exe_window(HWND(wp.0 as *mut c_void)) {
                    return LRESULT(0);
                }
                if cds.dwData == COPY_STATUSES && !cds.lpData.is_null() {
                    let bytes = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
                    let text = String::from_utf8_lossy(bytes).to_string();
                    with(|d| {
                        d.devices = text.lines().filter_map(decode_status).collect();
                        let fresh = d.devices.iter().find(|(s, _)| s.key == d.status.key).cloned();
                        match fresh {
                            Some((s, reported)) => {
                                d.status = s;
                                d.reported = reported;
                            }
                            None => d.status.connected = false,
                        }
                        set_title(hwnd, &d.status.name);
                        d.ensure_selected_visible();
                        d.recompute();
                        d.invalidate();
                    });
                } else if cds.dwData == COPY_SELECT_DEVICE && !cds.lpData.is_null() {
                    let bytes = std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize);
                    let text = String::from_utf8_lossy(bytes).to_string();
                    if let Some((s, reported)) = decode_status(&text) {
                        with(|d| d.select_device(s, reported));
                    }
                }
                LRESULT(1)
            }
            WM_DASH_RELOAD => {
                with(|d| {
                    d.load_history();
                    d.invalidate();
                });
                LRESULT(0)
            }
            WM_DASH_TAB => {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                let _ = SetForegroundWindow(hwnd);
                with(|d| d.set_tab(wp.0.min(2)));
                LRESULT(0)
            }
            WM_TIMECHANGE => {
                // Clock or time zone changed: times are shown in the new zone.
                time_zone_changed();
                with(|d| d.invalidate());
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                with(|d| {
                    let t = dashboard_theme();
                    if t.dark != d.theme.dark {
                        d.theme = t;
                        gui::style_frame(hwnd, &t);
                        d.invalidate();
                    }
                });
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let Some(r) = (lp.0 as *const RECT).as_ref() else {
                    return LRESULT(0);
                };
                with(|d| {
                    d.s = (wp.0 & 0xFFFF) as f32 / 96.0;
                    d.fonts.clear();
                    d.underline = Tween::new(0.0);
                    d.base = None;
                    d.dirty = true;
                });
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_SIZE => {
                with(|d| {
                    d.underline = Tween::new(0.0);
                    d.dirty = true;
                });
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let Some(mmi) = (lp.0 as *mut MINMAXINFO).as_mut() else {
                    return LRESULT(0);
                };
                let s = GetDpiForWindow(hwnd).max(96) as i32;
                mmi.ptMinTrackSize = POINT { x: 760 * s / 96, y: 540 * s / 96 };
                LRESULT(0)
            }
            WM_DESTROY => {
                let _ = RemovePropW(hwnd, KEY_PROP);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn set_title(hwnd: HWND, name: &str) {
    if hwnd.0.is_null() {
        return;
    }
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(format!("{name} - BatteryHub")));
    }
}

/// `--dashboard <tab> <device>`: runs the dashboard window until it is closed.
pub fn run_standalone(args: &[String]) {
    let tab: usize = args.first().and_then(|t| t.parse().ok()).unwrap_or(0).min(2);
    let Some((status, reported)) = args.get(1).and_then(|s| decode_status(s)) else { return };
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(Some(hinst.into()), PCWSTR(std::ptr::without_provenance(1)) /* MAKEINTRESOURCE(1) */).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        // Centred on the monitor under the mouse, 900 x 760 at 100 %.
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let _ = windows::Win32::UI::HiDpi::GetDpiForMonitor(mon, windows::Win32::UI::HiDpi::MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let s = dpi_x as f32 / 96.0;
        let work = mi.rcWork;
        let (w, h) = (((980.0 * s) as i32).min(work.right - work.left), ((760.0 * s) as i32).min(work.bottom - work.top));
        let (x, y) = (work.left + (work.right - work.left - w) / 2, work.top + (work.bottom - work.top - h) / 2);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS,
            &HSTRING::from(format!("{} - BatteryHub", status.name)),
            WS_OVERLAPPEDWINDOW,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return;
        };
        set_key_prop(hwnd, &status.key);
        let theme = dashboard_theme();
        gui::style_frame(hwnd, &theme);
        let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let mut d = Dash::new(hwnd, status, reported, theme, s, tab);
        d.load_history();
        d.reveal.go(1.0, anim_ms(220.0));
        DASH.with(|c| *c.borrow_mut() = Some(d));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        SetTimer(Some(hwnd), TIMER_ANIM, 15, None);
        // Every device for the device bar (the taskbar program answers with WM_COPYDATA).
        send_to_taskbar(hwnd, COPY_HELLO, &[]);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Drivers write their detail texts in English; the words are translated where they are shown.
fn shown_detail(detail: &str) -> String {
    const WHOLE: [&str; 3] = [n_("fully charged"), n_("charging"), n_("on power")];
    if WHOLE.contains(&detail) {
        return tr(detail);
    }
    detail.replace("case ", &format!("{} ", tr("case"))).replace(", level ", &format!(", {} ", tr("level")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resetting_joined_measurements_on_disk_clears_backups_for_every_connection_and_bud() {
        let settings_key = format!(r"Software\BatteryHubTest-reset-joined-{}", std::process::id());
        let path = std::env::temp_dir().join(format!("bh-reset-joined-{}.bin", std::process::id()));
        let mut h = history::History::default();
        let keys = ["receiver", "cable", "bluetooth"];
        let gap = history::gap_limit(1);
        for (i, key) in keys.iter().enumerate() {
            for suffix in ["", "#L", "#R"] {
                h.record(&format!("{key}{suffix}"), 100 + i as u64, 75, false, false, gap);
            }
            h.keep_before_join(key);
        }
        for member in &keys[1..] {
            assert!(h.merge_series(member, "receiver", gap));
            assert!(crate::settings::set_merged(&settings_key, member, "receiver"));
        }
        h.record("cable-extra#L", 105, 33, false, false, gap);
        h.save_to(&path).unwrap();
        remove_saved_measurements(&path, &settings_key, "receiver").unwrap();

        let mut saved = history::History::decode(&std::fs::read(&path).unwrap());
        std::fs::remove_file(path).unwrap();
        assert!(crate::install::delete_tree(crate::install::HKCU, &settings_key));
        for key in keys {
            saved.back_to_before_join(key);
        }
        assert_eq!(saved.keys().count(), 1);
        assert_eq!(saved.latest("cable-extra#L").unwrap().level, 33);
    }

    #[test]
    fn tooltip_is_erased_when_the_pointer_leaves_a_chip_that_expanded_under_it() {
        let (pad, width) = (28, 400);
        let theme = Theme::dark();
        for destination in [Some(POINT { x: width - pad, y: 0 }), None] {
            let selected = DeviceStatus { key: "selected".into(), name: "M1".into(), connected: true, ..Default::default() };
            let other = DeviceStatus { key: "other".into(), name: "Pad".into(), connected: true, ..Default::default() };
            let mut d = Dash::new(HWND::default(), selected, String::new(), theme, 1.0, 0);
            d.devices.push((other, String::new()));
            let mut b = Buffer::new(width, 140).unwrap();
            d.device_bar(&mut b, pad, width);
            let connected = d.hits.rect_of(ID_DEVICE + 1).unwrap();
            let stationary_pointer = POINT { x: connected.right + 4, y: connected.top + 17 };
            assert!(!d.update_pointer(Some(stationary_pointer)));
            assert_eq!(d.hover, None);

            d.devices[1].0.connected = false;
            d.devices[1].0.name = "Wireless gamepad".into();
            d.hits.clear();
            b.clear(theme.bg);
            d.device_bar(&mut b, pad, width);
            let without_tooltip = b.px().to_vec();
            d.device_tooltip(&mut b, pad, width);
            assert!(&*b.px() != without_tooltip.as_slice(), "the chip expanded under the stationary pointer");

            assert!(d.update_pointer(destination), "leaving the chip must repaint even when the cached hover was empty");
            b.px().copy_from_slice(&without_tooltip);
            d.device_tooltip(&mut b, pad, width);
            assert!(&*b.px() == without_tooltip.as_slice(), "the tooltip is gone after repainting");
        }
    }

    #[test]
    fn device_chips_share_width_and_keep_the_offline_marker_when_selected() {
        let status = |key: &str, name: &str, connected, asleep| DeviceStatus {
            key: key.into(),
            name: name.into(),
            kind: DeviceKind::Mouse,
            connected,
            asleep,
            ..Default::default()
        };
        for (theme, scale) in [(Theme::dark(), 1.0), (Theme::light(), 1.5)] {
            let mut d = Dash::new(HWND::default(), status("selected", "Mouse device", false, false), String::new(), theme, scale, 0);
            d.devices.push((status("sleeping", "Mouse", true, true), String::new()));
            d.devices.push((status("offline", "Pad", false, false), String::new()));
            let pad = d.px(28.0);
            let width = d.px(280.0);
            let mut b = Buffer::new(width, d.px(160.0)).unwrap();
            let draw = |d: &mut Dash, b: &mut Buffer| {
                d.hits.clear();
                b.clear(theme.bg);
                d.device_bar(b, pad, width);
                [ID_DEVICE, ID_DEVICE + 1, ID_DEVICE + 2].map(|id| d.hits.rect_of(id).unwrap())
            };
            let [selected, sleeping, offline] = draw(&mut d, &mut b);
            let chip_width = |r: RECT| r.right - r.left;
            assert_eq!(chip_width(selected), chip_width(offline));
            assert_eq!(chip_width(offline), chip_width(sleeping));
            assert_eq!(offline.left, pad);
            assert!(offline.top > sleeping.top && offline.right <= width - pad);
            let marker = POINT { x: offline.right - d.px(14.0), y: offline.top + d.px(17.0) };
            assert_eq!(d.hits.at(marker.x, marker.y), Some(ID_DEVICE + 2));
            let without_tooltip = b.px().to_vec();
            d.mouse = Some(marker);
            d.device_tooltip(&mut b, pad, width);
            assert!(&*b.px() != without_tooltip.as_slice(), "hovering a disconnected chip shows its tooltip");

            d.status = d.devices[2].0.clone();
            let [previously_selected, still_sleeping, now_selected] = draw(&mut d, &mut b);
            assert_eq!([previously_selected, still_sleeping, now_selected], [selected, sleeping, offline]);
            let selected_fill = gui::pixel(gui::mix(theme.card, theme.accent, 0.22));
            assert_ne!(b.px()[(marker.y * width + marker.x) as usize], selected_fill, "the selected chip still shows the offline marker");
            let without_tooltip = b.px().to_vec();
            d.mouse = Some(POINT { x: now_selected.left + d.px(14.0), y: now_selected.top + d.px(17.0) });
            d.device_tooltip(&mut b, pad, width);
            assert!(&*b.px() == without_tooltip.as_slice(), "hovering the selected chip leaves the buffer unchanged");

            d.devices[0].0.connected = true;
            assert_eq!(draw(&mut d, &mut b), [selected, sleeping, offline]);
        }
    }

    #[test]
    fn device_chip_labels_use_the_available_pixel_width() {
        let theme = Theme::dark();
        let names = ["AirPods Pro", "Wireless controller with a long name"];
        let mut d = Dash::new(HWND::default(), DeviceStatus { key: "selected".into(), ..Default::default() }, String::new(), theme, 1.0, 0);
        for name in names {
            d.devices.push((DeviceStatus { key: name.into(), name: name.into(), connected: true, ..Default::default() }, String::new()));
        }
        let width = 540;
        let mut actual = Buffer::new(width, 100).unwrap();
        let mut expected = Buffer::new(width, 100).unwrap();
        d.device_bar(&mut actual, 28, width);
        let font = d.fonts.get(13, 400, Face::Text);
        for (i, name) in names.iter().enumerate() {
            let chip = d.hits.rect_of(ID_DEVICE + 1 + i as u32).unwrap();
            let label = RECT { left: chip.left + 34, right: chip.right - 24, top: chip.top, bottom: chip.bottom };
            assert_eq!(actual.measure(name, font).cx > label.right - label.left, i == 1);
            expected.clear(theme.card);
            let ellipsis = if i == 1 { DT_END_ELLIPSIS } else { DRAW_TEXT_FORMAT::default() };
            expected.text(name, font, theme.dim, label, DT_LEFT | DT_VCENTER | DT_SINGLELINE | ellipsis);
            for y in label.top + 6..label.bottom - 6 {
                let range = (y * width + label.left) as usize..(y * width + label.right) as usize;
                assert_eq!(actual.px()[range.clone()], expected.px()[range], "{name}, row {y}");
            }
        }
    }

    #[test]
    fn device_information_fits_builtin_translations_at_narrow_widths() {
        let labels = ["Type", "Connection", "Battery voltage", "Dock battery", "Details", "Hardware ID", "Readings stored", "History since", "Device key"];
        let mut b = Buffer::new(1, 1).unwrap();
        let mut fonts = Fonts::default();
        for (code, source) in crate::i18n::BUILT_IN {
            let lang = crate::i18n::parse(source);
            let readings = crate::i18n::fill(&lang.texts["{count} (7 days)"], &[("count", "19")]);
            for scale in [1.0, 1.5, 2.0] {
                let px = |v: f32| (v * scale).round() as i32;
                let lf = fonts.get(px(12.0), 400, Face::Text);
                let vf = fonts.get(px(13.0), 400, Face::Text);
                let label_width = labels.iter().map(|label| b.measure(&lang.texts[*label], lf).cx).max().unwrap() + px(2.0);
                let value_width = [readings.as_str(), "evision:5088"].into_iter().map(|text| b.measure(text, vf).cx).max().unwrap();
                for client_width in [800.0, 640.0] {
                    let width = px(client_width) - 2 * px(28.0) - 2 * px(16.0);
                    let grid = InfoGrid::new(width, label_width, px(8.0), px(84.0));
                    if *code == "en" && client_width == 800.0 {
                        assert_eq!(grid.columns, 3);
                    }
                    for col in 0..grid.columns {
                        let x = col as i32 * grid.cell_width;
                        let (label, value) = grid.text_rects(x, 0, px(20.0));
                        assert!(label.right - label.left >= label_width, "{code} at {client_width} × {scale}");
                        assert!(value.left >= label.right + px(8.0));
                        assert!(value.right - value.left >= value_width, "{code} at {client_width} × {scale}");
                        assert!(value.right + px(8.0) <= x + grid.cell_width);
                        assert!(value.right <= width);
                    }
                }
            }
        }
    }

    #[test]
    fn device_information_reserves_value_space_for_an_oversized_label() {
        let grid = InfoGrid::new(200, 300, 8, 84);
        assert_eq!(grid.columns, 1);
        let (label, value) = grid.text_rects(0, 0, 20);
        assert_eq!(label.right + 8, value.left);
        assert_eq!(value.right - value.left, 84);
        assert_eq!(value.right, 192);
    }

    #[test]
    fn status_round_trip() {
        let s = DeviceStatus {
            key: "logi:unit:ABC".into(),
            name: "Office \"mouse\"".into(),
            via: "2.4 GHz receiver".into(),
            kind: DeviceKind::Mouse,
            percent: 42,
            detail: "L 80%, R 75%".into(),
            charging: true,
            millivolts: 3900,
            hw: Some((0x046D, 0xC547)),
            ..Default::default()
        };
        let (d, reported) = decode_status(&encode_status(&s, "PRO 2 LIGHTSPEED")).unwrap();
        assert_eq!(reported, "PRO 2 LIGHTSPEED");
        assert_eq!((d.key, d.name, d.kind, d.percent, d.charging, d.hw, d.millivolts), (s.key, s.name, s.kind, 42, true, s.hw, 3900));
        assert!(decode_status("").is_none());
        assert!(decode_status("a\u{1F}b").is_none());
    }

    #[test]
    fn charge_estimate_round_trips_as_a_separate_optional_field() {
        let s = DeviceStatus { key: "g435:0acb".into(), percent: 100, charging_estimated: true, ..Default::default() };
        let line = encode_status(&s, "");
        let d = decode_status(&line).unwrap().0;
        assert!(d.is_charging_estimated());
        assert!(!d.is_charging());
        assert!(!d.is_full());
        assert!(d.shows_full());

        let old = line.split(SEP).take(16).collect::<Vec<_>>().join(&SEP.to_string());
        assert!(!decode_status(&old).unwrap().0.is_charging_estimated());
        let asleep = DeviceStatus { asleep: true, ..s };
        assert!(!decode_status(&encode_status(&asleep, "")).unwrap().0.is_charging_estimated());
    }

    #[test]
    fn cached_reading_and_measurement_time_round_trip() {
        let s = DeviceStatus {
            key: "rapoo:1464".into(),
            percent: 71,
            charging: true,
            awaiting_report: true,
            measured_at: Some(42),
            ..Default::default()
        };
        let line = encode_status(&s, "");
        let d = decode_status(&line).unwrap().0;
        assert_eq!((d.percent, d.awaiting_report, d.measured_at), (71, true, Some(42)));
        assert!(!d.shows_charging());
        let old = line.split(SEP).take(17).collect::<Vec<_>>().join(&SEP.to_string());
        let d = decode_status(&old).unwrap().0;
        assert_eq!((d.percent, d.awaiting_report, d.measured_at), (71, false, None));
    }

    #[test]
    fn local_time_from_utc() {
        // Stored times are UTC; the local midnight of a time is at 00:00 local and not after it.
        for t in [1_795_300_000u64, 1_800_000_000, 1_811_111_111] {
            let m = local_midnight(t);
            assert!(m <= t && t - m < 86_400 + 3600);
            assert_eq!((local(m).hour, local(m).minute), (0, 0));
            assert_eq!(local(t).day, local(m).day);
        }
        let before = local(1_795_300_000).hour;
        time_zone_changed(); // read again: same results
        assert_eq!(local(1_795_300_000).hour, before);
    }

    #[test]
    fn time_texts() {
        let now = 1_795_300_000;
        assert_eq!(fmt_ago(now - 30, now), "just now");
        assert_eq!(fmt_ago(now - 600, now), "10 min ago");
        assert_eq!(fmt_ago(now - 5 * 3600, now), "5 h ago");
        assert_eq!(fmt_ago(now - 3 * 86_400, now), "3 d ago");
        let m = local_midnight(now);
        assert!(m <= now && now - m < 86_400 + 3600);
        let l = local(m);
        assert_eq!((l.hour, l.minute, l.second), (0, 0, 0));
        assert_eq!(fmt_when(m + 3600 * 14 + 120, m + 3600 * 15), "14:02");
    }

    #[test]
    fn buds_round_trip() {
        let s = DeviceStatus {
            key: "airpods:2014:AirPods Pro".into(),
            name: "AirPods Pro".into(),
            kind: DeviceKind::Earbuds,
            percent: 40,
            buds: Some(crate::device::Buds { left: -1, right: 40, left_charging: false, right_charging: true, case: None }),
            ..Default::default()
        };
        let (d, _) = decode_status(&encode_status(&s, "")).unwrap();
        assert_eq!((d.kind, d.buds), (DeviceKind::Earbuds, s.buds));
        // An older line without the buds field still reads.
        let line = encode_status(&s, "");
        let old: Vec<&str> = line.split(SEP).take(14).collect();
        assert_eq!(decode_status(&old.join(&SEP.to_string())).unwrap().0.buds, None);
    }

    #[test]
    fn dashboard_theme_defaults_to_dark_and_respects_light_override() {
        assert!(theme_from_pref(None).dark);
        assert!(theme_from_pref(Some(0)).dark);
        assert!(!theme_from_pref(Some(1)).dark);
    }

    #[test]
    fn pro_two_column_layout_populates_sidebar_and_main_controls() {
        let theme = Theme::dark();
        let d1 = DeviceStatus { key: "mouse:1".into(), name: "Delux M500 Pro".into(), kind: DeviceKind::Mouse, percent: 61, connected: true, ..Default::default() };
        let d2 = DeviceStatus { key: "bt:2".into(), name: "soundcore Motion 300".into(), kind: DeviceKind::Speaker, percent: 80, connected: true, ..Default::default() };
        let mut d = Dash::new(HWND::default(), d1.clone(), String::new(), theme, 1.0, 0);
        d.devices = vec![(d1, String::new()), (d2, String::new())];
        let (w, h) = (980, 760);
        let mut b = Buffer::new(w, h).unwrap();
        d.render_pro(&mut b, w, h);
        for id in [ID_DEVICE, ID_DEVICE + 1, ID_THEME, ID_REFRESH, ID_GAME_MODE, ID_THRESHOLD, ID_THRESH_DEC, ID_THRESH_INC, ID_TAB, ID_TAB + 1, ID_RANGE, ID_RANGE + 2] {
            assert!(d.hits.rect_of(id).is_some(), "missing hit rect for {id}");
        }
        assert!(!is_chart(Some(ID_GAME_MODE)));
    }

    #[test]
    fn sidebar_scrolls_when_devices_exceed_height() {
        let mut list = Vec::new();
        for i in 0..8 {
            list.push((DeviceStatus { key: format!("dev:{i}"), name: format!("Device {i}"), connected: true, percent: 50, ..Default::default() }, String::new()));
        }
        let mut d = Dash::new(HWND::default(), list[0].0.clone(), String::new(), Theme::dark(), 1.0, 0);
        d.devices = list;
        let (w, h) = (760, 540);
        let mut b = Buffer::new(w, h).unwrap();
        d.render_pro(&mut b, w, h);
        assert!(d.sidebar_max_visible < 8);
        assert!(d.hits.rect_of(ID_DEVICE).is_some());
        assert!(d.hits.rect_of(ID_DEVICE + 7).is_none());

        d.sidebar_top_idx = 8 - d.sidebar_max_visible;
        d.hits.clear();
        d.render_pro(&mut b, w, h);
        assert!(d.hits.rect_of(ID_DEVICE).is_none());
        assert!(d.hits.rect_of(ID_DEVICE + 7).is_some());
    }

    #[test]
    fn earbuds_two_charts_keeps_range_pills_accessible() {
        let mut s = DeviceStatus {
            key: "buds:1".into(),
            name: "soundcore R50i NC".into(),
            kind: DeviceKind::Earbuds,
            percent: 70,
            connected: true,
            buds: Some(crate::device::Buds { left: 70, right: 80, left_charging: false, right_charging: false, case: None }),
            ..Default::default()
        };
        let mut d = Dash::new(HWND::default(), s.clone(), String::new(), Theme::dark(), 1.0, 0);
        let now = history::now_secs();
        d.series_l = vec![Point { t: now - 3600, level: 75, flags: 0 }, Point { t: now - 60, level: 70, flags: 0 }];
        d.series_r = vec![Point { t: now - 3600, level: 85, flags: 0 }, Point { t: now - 60, level: 80, flags: 0 }];
        s.connected = true;
        d.devices = vec![(s, String::new())];
        let (w, h) = (840, 620);
        let mut b = Buffer::new(w, h).unwrap();
        d.render_pro(&mut b, w, h);
        for id in ID_RANGE..ID_RANGE + 3 {
            assert!(d.hits.rect_of(id).is_some(), "missing range button {id} for earbuds");
        }
    }

    #[test]
    fn themes_and_tinted_pills_meet_wcag_aa_contrast() {
        fn lum(c: COLORREF) -> f64 {
            let (r, g, b) = crate::ui::split(c);
            let lin = |v: u8| {
                let s = v as f64 / 255.0;
                if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
            };
            0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
        }
        fn ratio(a: COLORREF, b: COLORREF) -> f64 {
            let (la, lb) = (lum(a), lum(b));
            (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
        }
        for t in [Theme::dark(), Theme::light()] {
            for bg in [t.bg, t.card] {
                for fg in [t.text, t.dim, t.faint, t.accent, t.green, t.red, t.orange, t.blue] {
                    assert!(ratio(fg, bg) >= 4.5, "contrast < 4.5: dark={} fg={fg:?} bg={bg:?} ratio={:.2}", t.dark, ratio(fg, bg));
                }
            }
            for fg in [t.accent, t.green, t.red, t.orange, t.faint] {
                let pill_bg = gui::mix(t.card, fg, pill_tint(&t));
                assert!(ratio(fg, pill_bg) >= 4.5, "pill contrast < 4.5: dark={} fg={fg:?} ratio={:.2}", t.dark, ratio(fg, pill_bg));
            }
        }
    }

    #[test]
    fn finish_press_requires_matching_press_and_release() {
        let mut pressed = Some(ID_REFRESH);
        assert_eq!(finish_press(&mut pressed, Some(ID_REFRESH)), Some(ID_REFRESH));
        assert_eq!(pressed, None);

        let mut pressed = Some(ID_RENAME);
        assert_eq!(finish_press(&mut pressed, Some(ID_RESET)), None);
        assert_eq!(pressed, None);

        let mut pressed = None;
        assert_eq!(finish_press(&mut pressed, Some(ID_RESET)), None);
    }

    #[test]
    fn selecting_another_device_reuses_same_dashboard_state() {
        let d1 = DeviceStatus { key: "mouse:1".into(), name: "Delux M500 Pro".into(), kind: DeviceKind::Mouse, percent: 51, connected: true, ..Default::default() };
        let d2 = DeviceStatus { key: "bt:2".into(), name: "soundcore Motion 300".into(), kind: DeviceKind::Speaker, percent: 70, connected: true, ..Default::default() };
        let mut d = Dash::new(HWND::default(), d1, String::new(), Theme::dark(), 1.0, 0);
        d.dirty = false;
        d.select_device(d2.clone(), "soundcore Motion 300".into());
        assert_eq!(d.status.key, "bt:2");
        assert_eq!(d.devices.len(), 2);
        assert!(d.dirty);
    }

    #[test]
    fn threshold_stepper_uses_valid_settings_steps() {
        let mut cur = 15;
        for want in [20, 30, 40, 50, 50] {
            cur = next_threshold(cur, 1);
            assert_eq!(cur, want);
            assert!(crate::settings::THRESHOLDS.contains(&cur));
        }
        for want in [40, 30, 20, 15, 10, 5, 5] {
            cur = next_threshold(cur, -1);
            assert_eq!(cur, want);
            assert!(crate::settings::THRESHOLDS.contains(&cur));
        }
    }
}
