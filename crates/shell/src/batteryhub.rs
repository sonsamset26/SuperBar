//! Built-in BatteryHub engine inside SuperBar: polls wireless mice (2.4 GHz HID),
//! Bluetooth speakers, headsets, TWS earbuds, keyboards and gamepads on one quiet
//! background thread, owns 7-day history without disk races, computes 24h charts + ETA,
//! and communicates bidirectionally with the standalone BatteryHub Pro Dashboard.
use batteryhub::device::{self, DeviceKind, DeviceStatus, Missing};
use batteryhub::history::{self, History, Point};
use batteryhub::{dashboard, install, settings, stats, util};
use smooth_platform::Post;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;

const EDITION: &str = install::TASKBAR.short;
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const GAME_POLL_INTERVAL: Duration = Duration::from_secs(180);
const MIN_GRACE_SECS: u64 = 120;
const CHART_HOURS: u64 = 24;
const CHART_POINTS: usize = 36;

#[derive(Clone, Debug)]
pub struct Device {
    pub key: String,
    pub name: String,
    pub via: String,
    pub kind: DeviceKind,
    pub percent: i32,
    pub charging: bool,
    pub full: bool,
    pub asleep: bool,
    pub left: i32,
    pub right: i32,
    pub case: i32,
    pub rate_text: String,
    pub eta_text: String,
    pub chart: Vec<f32>,
}

impl PartialEq for Device {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && self.name == other.name
            && self.via == other.via
            && self.kind == other.kind
            && self.percent == other.percent
            && self.charging == other.charging
            && self.full == other.full
            && self.asleep == other.asleep
            && self.left == other.left
            && self.right == other.right
            && self.case == other.case
            && self.rate_text == other.rate_text
            && self.eta_text == other.eta_text
            && self.chart == other.chart
    }
}

impl Device {
    /// Short bar readout (number only; `L/R` for TWS earbuds).
    pub fn short_label(&self) -> String {
        if self.left >= 0 && self.right >= 0 {
            format!("{}/{}", self.left, self.right)
        } else if self.left >= 0 {
            format!("T {}", self.left)
        } else if self.right >= 0 {
            format!("P {}", self.right)
        } else if self.percent >= 0 {
            format!("{}", self.percent)
        } else {
            "—".into()
        }
    }

    /// Detailed hover tooltip.
    pub fn tooltip(&self) -> String {
        let mut parts = vec![self.name.clone()];
        if self.left >= 0 || self.right >= 0 {
            if self.left >= 0 {
                parts.push(format!("T {}%", self.left));
            }
            if self.right >= 0 {
                parts.push(format!("P {}%", self.right));
            }
            if self.case >= 0 {
                parts.push(format!("Hộp {}%", self.case));
            }
        } else if self.percent >= 0 {
            parts.push(format!("{}%", self.percent));
        }
        if self.full {
            parts.push("Đầy pin".into());
        } else if self.charging {
            parts.push("Đang sạc".into());
        } else if self.asleep {
            parts.push("Đang ngủ".into());
        }
        if !self.via.is_empty() {
            parts.push(self.via.clone());
        }
        parts.join(" · ")
    }

    pub fn status_text(&self) -> &'static str {
        if self.full {
            "Đầy pin"
        } else if self.charging {
            "Đang sạc"
        } else if self.asleep {
            "Đang ngủ"
        } else {
            "Đang dùng pin"
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub devices: Vec<Device>,
    pub scanning: bool,
}

impl Default for Snapshot {
    fn default() -> Self {
        Self { devices: vec![], scanning: true }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    /// Poll wireless devices. `full = true` re-enumerates HID + Bluetooth caches (hotplug / manual / resume).
    Poll {
        full: bool,
    },
    /// Open or switch BatteryHub Dashboard to the device identified by stable `key`.
    OpenDashboard(String),
    /// Push current tracked statuses to an open Dashboard window (in response to `COPY_HELLO`).
    SyncDashboard,
    /// Re-apply names, hidden set, order, thresholds, and PauseInGames from registry and repaint.
    ReloadSettings,
    /// Remove a deleted device from the worker's tracked map and push updated snapshot.
    ForgetDevice(Vec<String>),
    /// Update polling lifecycle state.
    Mode {
        enabled: bool,
        game: bool,
        visible: bool,
    },
    Stop,
}

struct Tracked {
    status: DeviceStatus,
    reported: String,
    seen: Instant,
}

/// Shared state synchronizing `History.bin` ownership between the worker thread
/// and fast synchronous `WM_COPYDATA` IPC acknowledgements from Dashboard.
struct SharedHistory {
    history: History,
    loaded: bool,
    path: PathBuf,
    /// Keys deleted while a poll may be in flight, skipped when that poll merges.
    deleted: HashSet<String>,
    reset: HashSet<String>,
}

impl SharedHistory {
    fn load_if_needed(&mut self, settings_key: &str) {
        if !self.loaded {
            self.history = History::load_from(&self.path, settings_key);
            self.loaded = true;
        }
    }
    fn save_locked(&mut self, flush_first: bool) -> std::io::Result<bool> {
        if flush_first {
            self.history.flush();
        }
        if !self.history.is_dirty() {
            return Ok(false);
        }
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.history.save_to(&self.path)?;
        Ok(true)
    }

    fn remove_connections(&mut self, connections: &[String]) -> std::io::Result<()> {
        // Recover the persisted data before mutation. Failed saves must not leave a half-applied deletion in memory.
        self.history.recover(&self.path)?;
        let before = self.history.clone();
        self.history.flush();
        self.history.remove_connections(connections);
        if let Err(e) = self.save_locked(false) {
            self.history = before;
            return Err(e);
        }
        Ok(())
    }

    fn reset_key(&mut self, settings_key: &str, key: &str) -> std::io::Result<()> {
        self.load_if_needed(settings_key);
        let connections = settings::connection_keys(&settings::merged_targets(settings_key), key);
        self.remove_connections(&connections)?;
        self.reset.extend(connections);
        Ok(())
    }

    fn delete_key(&mut self, settings_key: &str, key: &str) -> std::io::Result<Vec<String>> {
        self.load_if_needed(settings_key);
        let connections = settings::connection_keys(&settings::merged_targets(settings_key), key);
        self.remove_connections(&connections)?;
        self.deleted.extend(connections.iter().cloned());
        settings::forget_device(settings_key, key);
        Ok(connections)
    }
}

/// Thread-safe handle for synchronous `WM_COPYDATA` IPC from Dashboard / Rename dialogs.
#[derive(Clone)]
pub struct Ipc {
    tx: Sender<Cmd>,
    shared: Arc<Mutex<SharedHistory>>,
}

impl Ipc {
    /// Handle an incoming `WM_COPYDATA` message from a same-exe Dashboard window.
    /// Returns the exact Win32 `LRESULT` value expected by `dashboard.rs`.
    pub fn handle_copydata(&self, kind: usize, data: &[u8]) -> isize {
        match kind {
            dashboard::COPY_HELLO => {
                let _ = self.tx.send(Cmd::SyncDashboard);
                1
            }
            dashboard::COPY_REFRESH => {
                let _ = self.tx.send(Cmd::Poll { full: true });
                1
            }
            dashboard::COPY_SETTINGS_CHANGED => {
                let _ = self.tx.send(Cmd::ReloadSettings);
                1
            }
            dashboard::COPY_RESET_ICON => {
                let key = String::from_utf8_lossy(data).to_string();
                if !key.is_empty() {
                    settings::clear_icon_file(util::settings_key(), &key);
                    let _ = self.tx.send(Cmd::ReloadSettings);
                }
                1
            }
            dashboard::COPY_RESET => {
                let key = String::from_utf8_lossy(data).to_string();
                if key.is_empty() {
                    return 0;
                }
                let ok = self.shared.try_lock().is_ok_and(|mut h| h.reset_key(util::settings_key(), &key).is_ok());
                if ok {
                    dashboard::notify_history_changed();
                    let _ = self.tx.send(Cmd::ReloadSettings);
                    1
                } else {
                    0
                }
            }
            dashboard::COPY_DELETE => {
                let key = String::from_utf8_lossy(data).to_string();
                if key.is_empty() {
                    return 0;
                }
                let removed = self.shared.try_lock().ok().and_then(|mut h| h.delete_key(util::settings_key(), &key).ok());
                if let Some(connections) = removed {
                    dashboard::notify_history_changed();
                    let _ = self.tx.send(Cmd::ForgetDevice(connections));
                    dashboard::COPY_DELETED as isize
                } else {
                    0
                }
            }
            _ => 0,
        }
    }

    pub fn names_changed(&self) {
        let _ = self.tx.send(Cmd::ReloadSettings);
    }
}

/// Owned handle to the built-in BatteryHub worker thread.
pub struct Engine {
    tx: Sender<Cmd>,
    shared: Arc<Mutex<SharedHistory>>,
    join: Option<JoinHandle<std::io::Result<()>>>,
    stopping: Arc<AtomicBool>,
}

impl Engine {
    pub fn ipc(&self) -> Ipc {
        Ipc { tx: self.tx.clone(), shared: self.shared.clone() }
    }

    pub fn poll(&self, full: bool) {
        let _ = self.tx.send(Cmd::Poll { full });
    }

    pub fn open_dashboard(&self, key: String) {
        let _ = self.tx.send(Cmd::OpenDashboard(key));
    }

    pub fn set_mode(&self, enabled: bool, game: bool, visible: bool) {
        let _ = self.tx.send(Cmd::Mode { enabled, game, visible });
    }

    /// Stop publishing immediately; only the worker performs its final save. A timeout is not success.
    pub fn stop(&mut self) -> bool {
        self.stopping.store(true, Ordering::Release);
        let _ = self.tx.send(Cmd::Stop);
        let Some(handle) = self.join.as_ref() else {
            return false;
        };
        let until = Instant::now() + Duration::from_millis(2500);
        while !handle.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        if !handle.is_finished() {
            return false;
        }
        self.join.take().is_some_and(|h| matches!(h.join(), Ok(Ok(()))))
    }

    pub fn flush(&self) -> bool {
        self.shared.try_lock().is_ok_and(|mut h| h.save_locked(true).is_ok())
    }
}

/// Record a device's main battery and per-bud `#L`/`#R` series into `History`.
fn record_device_history(history: &mut History, s: &DeviceStatus, now_secs: u64, gap: u64) {
    if s.percent >= 0 {
        history.record(&s.key, now_secs, s.percent, s.charging, s.full, gap);
    }
    if let Some(buds) = s.buds {
        if buds.left >= 0 {
            let lkey = format!("{}#L", s.key);
            history.record(&lkey, now_secs, buds.left, buds.left_charging, buds.left >= 100 && buds.left_charging, gap);
        }
        if buds.right >= 0 {
            let rkey = format!("{}#R", s.key);
            history.record(&rkey, now_secs, buds.right, buds.right_charging, buds.right >= 100 && buds.right_charging, gap);
        }
    }
}

/// Decide the next poll wait duration based on config, display visibility, and game state.
/// `None` means sleep indefinitely until a command wakes the worker.
fn next_poll_wait(enabled: bool, visible: bool, game: bool, pause_in_games: bool) -> Option<Duration> {
    if !enabled || !visible {
        return None;
    }
    if game {
        if pause_in_games {
            return None;
        }
        return Some(GAME_POLL_INTERVAL);
    }
    Some(POLL_INTERVAL)
}

#[derive(Default)]
struct Coalesced {
    stop: bool,
    poll: Option<bool>,
    open_dashboard: Option<String>,
    sync_dashboard: bool,
    reload_settings: bool,
    forget: Vec<String>,
    mode: Option<(bool, bool, bool)>,
}

fn coalesce_cmd(acc: &mut Coalesced, cmd: Cmd) {
    match cmd {
        Cmd::Stop => acc.stop = true,
        Cmd::Poll { full } => acc.poll = Some(acc.poll.unwrap_or(false) || full),
        Cmd::OpenDashboard(key) => acc.open_dashboard = Some(key),
        Cmd::SyncDashboard => acc.sync_dashboard = true,
        Cmd::ReloadSettings => acc.reload_settings = true,
        Cmd::ForgetDevice(keys) => acc.forget.extend(keys),
        Cmd::Mode { enabled, game, visible } => acc.mode = Some((enabled, game, visible)),
    }
}

fn drain_cmds(first: Cmd, rx: &Receiver<Cmd>) -> Coalesced {
    let mut acc = Coalesced::default();
    coalesce_cmd(&mut acc, first);
    while let Ok(next) = rx.try_recv() {
        coalesce_cmd(&mut acc, next);
    }
    acc
}

fn pause_in_games_enabled() -> bool {
    util::reg_get_dword(util::settings_key(), "PauseInGames").unwrap_or(0) != 0
}

fn select_for_dashboard<'a>(all: &'a [(DeviceStatus, String)], key: &str) -> Option<&'a (DeviceStatus, String)> {
    all.iter().find(|(d, _)| d.key == key)
}

/// Start the built-in BatteryHub background worker thread.
/// `host_hwnd` must be a valid HWND of `superbar.exe` so `dashboard.rs` accepts `WM_COPYDATA`.
pub fn start(post: Post<Snapshot>, host_hwnd: isize, initially_enabled: bool) -> Engine {
    let (tx, rx) = channel::<Cmd>();
    let history_path = util::data_dir(EDITION).join("History.bin");
    let shared = Arc::new(Mutex::new(SharedHistory { history: History::default(), loaded: false, path: history_path, deleted: HashSet::new(), reset: HashSet::new() }));
    let shared_bg = shared.clone();
    let stopping = Arc::new(AtomicBool::new(false));
    let stop = stopping.clone();

    let join = std::thread::Builder::new()
        .name("batteryhub".into())
        .stack_size(512 << 10)
        .spawn(move || {
            let sender_hwnd = HWND(host_hwnd as *mut _);
            batteryhub::i18n::set_language("vi");
            let mut tracked: HashMap<String, Tracked> = HashMap::new();
            let mut order: Vec<String> = Vec::new();
            let mut enabled = initially_enabled;
            let mut game = false;
            let mut visible = true;
            let mut last_poll: Option<Instant> = None;

            let dashboard_list = |tracked: &HashMap<String, Tracked>, order: &[String], hidden: &HashSet<String>| -> Vec<(DeviceStatus, String)> {
                order.iter().filter(|k| !hidden.contains(*k)).filter_map(|k| tracked.get(k)).map(|t| (t.status.clone(), t.reported.clone())).collect()
            };

            let publish = |tracked: &HashMap<String, Tracked>, order: &[String], hidden: &HashSet<String>, push_dashboard: bool| {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let now_secs = history::now_secs();
                let devices = {
                    let guard = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
                    order.iter().filter(|k| !hidden.contains(*k)).filter_map(|k| tracked.get(k)).map(|t| build_device(&t.status, &guard.history, now_secs)).collect()
                };
                if push_dashboard && dashboard::any_open() {
                    dashboard::send_statuses(sender_hwnd, dashboard_list(tracked, order, hidden));
                }
                if !stop.load(Ordering::Acquire) {
                    post(Snapshot { devices, scanning: false });
                }
            };

            let apply_settings = |tracked: &mut HashMap<String, Tracked>, order: &mut Vec<String>| -> HashSet<String> {
                let names = settings::names(util::settings_key());
                let hidden: HashSet<String> = settings::hidden(util::settings_key());
                let saved_order = settings::order(util::settings_key());
                for t in tracked.values_mut() {
                    t.status.name = names.get(&t.status.key).cloned().unwrap_or_else(|| t.reported.clone());
                }
                order.retain(|k| tracked.contains_key(k));
                settings::apply_order(order, &saved_order);
                hidden
            };

            let run_poll = |full: bool, tracked: &mut HashMap<String, Tracked>, order: &mut Vec<String>, last_poll: &mut Option<Instant>| {
                if full {
                    batteryhub::drivers::bluetooth::forget_paired();
                }
                let names = settings::names(util::settings_key());
                let hidden: HashSet<String> = settings::hidden(util::settings_key());
                let saved_order = settings::order(util::settings_key());
                {
                    let mut h = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
                    h.load_if_needed(util::settings_key());
                    h.deleted.clear();
                    h.reset.clear();
                }
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let fresh = device::poll_devices(full);
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let now_secs = history::now_secs();
                let now = Instant::now();
                let gap = history::gap_limit(1);
                let mut seen_now: HashSet<String> = HashSet::new();
                let wrote_history = {
                    let mut guard = shared_bg.lock().unwrap_or_else(|e| e.into_inner());
                    let deleted_during_poll = std::mem::take(&mut guard.deleted);
                    let reset_during_poll = std::mem::take(&mut guard.reset);
                    for mut s in fresh {
                        if matches!(s.kind, DeviceKind::Cpu | DeviceKind::Gpu | DeviceKind::Memory | DeviceKind::Network) {
                            continue;
                        }
                        if !s.connected || deleted_during_poll.contains(&s.key) {
                            continue;
                        }
                        let reported = s.name.clone();
                        if let Some(custom) = names.get(&s.key) {
                            s.name = custom.clone();
                        }
                        if !reset_during_poll.contains(&s.key) {
                            record_device_history(&mut guard.history, &s, now_secs, gap);
                        }
                        seen_now.insert(s.key.clone());
                        if !order.contains(&s.key) {
                            order.push(s.key.clone());
                        }
                        tracked.insert(s.key.clone(), Tracked { status: s, reported, seen: now });
                    }
                    guard.history.prune(now_secs);
                    guard.save_locked(false).unwrap_or(false)
                };

                // Retain only genuinely sleeping HID devices whose hardware is still present;
                // remove unplugged receivers and disconnected Bluetooth devices immediately.
                tracked.retain(|k, t| {
                    if seen_now.contains(k) {
                        return true;
                    }
                    let age = now.duration_since(t.seen).as_secs();
                    let present = device::hid_device_present(&t.status);
                    match device::missing_device(t.status.hw, present, t.status.grace_sec, age, MIN_GRACE_SECS) {
                        Missing::Remove => false,
                        Missing::Asleep => {
                            t.status.asleep = true;
                            t.status.charging = false;
                            true
                        }
                        Missing::Keep => true,
                    }
                });
                order.retain(|k| tracked.contains_key(k));
                settings::apply_order(order, &saved_order);
                *last_poll = Some(now);

                if wrote_history && dashboard::any_open() {
                    dashboard::notify_history_changed();
                }
                publish(tracked, order, &hidden, true);
            };

            if enabled {
                run_poll(true, &mut tracked, &mut order, &mut last_poll);
            } else {
                post(Snapshot { devices: vec![], scanning: false });
            }
            let mut last_bt_sig = enabled.then(batteryhub::drivers::bluetooth::connection_signature);

            while !stop.load(Ordering::Acquire) {
                let wait = next_poll_wait(enabled, visible, game, enabled && visible && pause_in_games_enabled());
                let next_cmd = match wait {
                    Some(dur) => match rx.recv_timeout(dur) {
                        Ok(c) => Some(c),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => break,
                    },
                    None => match rx.recv() {
                        Ok(c) => Some(c),
                        Err(_) => break,
                    },
                };

                let Some(first) = next_cmd else {
                    // Periodic timer fired: reuse HID_CACHE unless Bluetooth topology changed.
                    let sig = batteryhub::drivers::bluetooth::connection_signature();
                    let bt_changed = last_bt_sig.as_ref() != Some(&sig);
                    if bt_changed {
                        last_bt_sig = Some(sig);
                    }
                    run_poll(bt_changed, &mut tracked, &mut order, &mut last_poll);
                    continue;
                };

                let batch = drain_cmds(first, &rx);
                if batch.stop {
                    break;
                }

                let mut need_poll = batch.poll;
                if let Some((new_enabled, new_game, new_visible)) = batch.mode {
                    let became_enabled = new_enabled && !enabled;
                    let left_game = game && !new_game;
                    let became_visible = !visible && new_visible;
                    (enabled, game, visible) = (new_enabled, new_game, new_visible);
                    if !enabled {
                        tracked.clear();
                        order.clear();
                        post(Snapshot { devices: vec![], scanning: false });
                        continue;
                    }
                    if became_enabled {
                        need_poll = Some(true);
                    } else if (left_game || became_visible) && last_poll.is_none_or(|t| t.elapsed() >= POLL_INTERVAL) {
                        need_poll = Some(need_poll.unwrap_or(false) || became_visible);
                    }
                }

                if !batch.forget.is_empty() {
                    for key in &batch.forget {
                        tracked.remove(key);
                    }
                    let hidden = apply_settings(&mut tracked, &mut order);
                    publish(&tracked, &order, &hidden, true);
                }

                if batch.reload_settings {
                    let hidden = apply_settings(&mut tracked, &mut order);
                    publish(&tracked, &order, &hidden, true);
                }

                if let Some(full) = need_poll.filter(|_| enabled) {
                    run_poll(full, &mut tracked, &mut order, &mut last_poll);
                    last_bt_sig = Some(batteryhub::drivers::bluetooth::connection_signature());
                }

                if !stop.load(Ordering::Acquire) && batch.sync_dashboard && dashboard::any_open() {
                    let hidden: HashSet<String> = settings::hidden(util::settings_key());
                    dashboard::send_statuses(sender_hwnd, dashboard_list(&tracked, &order, &hidden));
                }

                if let Some(key) = batch.open_dashboard.filter(|_| !stop.load(Ordering::Acquire)) {
                    let _ = shared_bg.lock().unwrap_or_else(|e| e.into_inner()).save_locked(true);
                    let hidden: HashSet<String> = settings::hidden(util::settings_key());
                    let all = dashboard_list(&tracked, &order, &hidden);
                    if let Some((d, reported)) = select_for_dashboard(&all, &key) {
                        dashboard::open(d, reported, 0);
                        // If Dashboard was already open, refresh its full sidebar immediately too.
                        if dashboard::any_open() {
                            dashboard::send_statuses(sender_hwnd, all);
                        }
                    }
                }
            }

            shared_bg.lock().unwrap_or_else(|e| e.into_inner()).save_locked(true).map(|_| ())
        })
        .ok();

    Engine { tx, shared, join, stopping }
}

fn translate_via(via: &str) -> String {
    if via.is_empty() {
        return String::new();
    }
    let t = batteryhub::i18n::tr(via);
    if t != via {
        return t;
    }
    match via {
        "2.4 GHz receiver" => "Bộ thu 2,4 GHz".into(),
        "USB cable" => "Cáp USB".into(),
        other => other.into(),
    }
}

fn build_device(s: &DeviceStatus, history: &History, now_secs: u64) -> Device {
    let pts = history.series(&s.key);
    let current = (s.percent >= 0 && !s.asleep).then_some((s.percent, s.charging));
    let st = stats::compute(&pts, current);

    let (rate_text, eta_text) = if s.percent >= 0 && !s.asleep {
        if let Some((hours, est)) = st.time_left(s.percent, s.charging) {
            (stats::fmt_rate(est.rate), format!("~{}", stats::fmt_hours(hours)))
        } else if let Some(est) = st.discharge_estimate() {
            (stats::fmt_rate(est.rate), String::new())
        } else {
            (String::new(), String::new())
        }
    } else {
        (String::new(), String::new())
    };

    let chart = sample_chart(&pts, now_secs);
    let (left, right, case) = match s.buds {
        Some(b) => (b.left, b.right, b.case.map_or(-1, |c| c.0)),
        None => (-1, -1, -1),
    };

    Device {
        key: s.key.clone(),
        name: s.name.clone(),
        via: translate_via(&s.via),
        kind: s.kind,
        percent: s.percent,
        charging: s.charging,
        full: s.full,
        asleep: s.asleep,
        left,
        right,
        case,
        rate_text,
        eta_text,
        chart,
    }
}

/// Sample normalized 0.0..=1.0 battery levels over the last 24 hours for Smooth's native chart.
fn sample_chart(pts: &[Point], now_secs: u64) -> Vec<f32> {
    if pts.len() < 2 {
        return vec![];
    }
    let window = CHART_HOURS * 3600;
    let start = now_secs.saturating_sub(window);
    let recent: Vec<&Point> = pts.iter().filter(|p| p.t >= start).collect();
    if recent.len() < 2 {
        return vec![];
    }
    let first_t = recent.first().map_or(start, |p| p.t);
    let span = now_secs.saturating_sub(first_t).max(60);
    let mut out = Vec::with_capacity(CHART_POINTS);
    let mut idx = 0usize;
    for i in 0..CHART_POINTS {
        let t = first_t + (span * i as u64) / (CHART_POINTS as u64 - 1);
        while idx + 1 < recent.len() && recent[idx + 1].t <= t {
            idx += 1;
        }
        out.push((recent[idx].level as f32 / 100.0).clamp(0.0, 1.0));
    }
    out
}

#[allow(dead_code)]
fn _history_path_check(p: &Path) -> bool {
    p.file_name().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use batteryhub::device::Buds;

    #[test]
    fn formats_mouse_and_earbuds_readouts() {
        let mouse = Device {
            key: "attackshark:FA65".into(),
            name: "Deluxe M500 Pro".into(),
            via: translate_via("2.4 GHz receiver"),
            kind: DeviceKind::Mouse,
            percent: 74,
            charging: false,
            full: false,
            asleep: false,
            left: -1,
            right: -1,
            case: -1,
            rate_text: String::new(),
            eta_text: String::new(),
            chart: vec![],
        };
        assert_eq!(mouse.short_label(), "74");
        assert_eq!(mouse.via, "Bộ thu 2,4 GHz");
        assert_eq!(mouse.tooltip(), "Deluxe M500 Pro · 74% · Bộ thu 2,4 GHz");

        let buds = Device {
            key: "bt:r50i".into(),
            name: "soundcore R50i NC".into(),
            via: "Bluetooth".into(),
            kind: DeviceKind::Earbuds,
            percent: 85,
            charging: false,
            full: false,
            asleep: false,
            left: 90,
            right: 85,
            case: 70,
            rate_text: String::new(),
            eta_text: String::new(),
            chart: vec![],
        };
        assert_eq!(buds.short_label(), "90/85");
        assert_eq!(buds.tooltip(), "soundcore R50i NC · T 90% · P 85% · Hộp 70% · Bluetooth");
    }

    #[test]
    fn samples_24h_chart_cleanly() {
        let now = 1_700_000_000;
        let pts = vec![Point { t: now - 3600, level: 80, flags: 0 }, Point { t: now - 1800, level: 75, flags: 0 }, Point { t: now, level: 70, flags: 0 }];
        let c = sample_chart(&pts, now);
        assert_eq!(c.len(), CHART_POINTS);
        assert!((c[0] - 0.80).abs() < 0.01);
        assert!((c[CHART_POINTS - 1] - 0.70).abs() < 0.01);
    }

    #[test]
    fn records_earbuds_left_and_right_history_series() {
        let mut h = History::default();
        let s = DeviceStatus {
            key: "bt:buds".into(),
            name: "R50i".into(),
            kind: DeviceKind::Earbuds,
            percent: 82,
            connected: true,
            buds: Some(Buds { left: 90, left_charging: false, right: 82, right_charging: true, case: Some((70, false)) }),
            ..Default::default()
        };
        record_device_history(&mut h, &s, 1_700_000_000, 3600);
        assert_eq!(h.series("bt:buds").len(), 1);
        assert_eq!(h.series("bt:buds#L").last().map(|p| p.level), Some(90));
        assert_eq!(h.series("bt:buds#R").last().map(|p| (p.level, p.charging())), Some((82, true)));
    }

    #[test]
    fn shared_history_reset_persists_without_resurrection() {
        let dir = std::env::temp_dir().join(format!("superbar-bh-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("History.bin");
        let mut h = History::default();
        h.record("dev:a", 1_700_000_000, 80, false, false, 3600);
        h.record("dev:a", 1_700_000_700, 75, false, false, 3600);
        h.record("dev:b", 1_700_000_000, 50, false, false, 3600);
        let mut shared = SharedHistory { history: h, loaded: true, path: path.clone(), deleted: HashSet::new(), reset: HashSet::new() };
        assert!(shared.save_locked(true).unwrap());

        // Reset dev:a through the single owner — subsequent save must NOT resurrect dev:a.
        shared.reset_key("Software\\SuperBar\\NonExistentTestKey", "dev:a").unwrap();
        assert!(shared.history.series("dev:a").is_empty());
        assert_eq!(shared.history.series("dev:b").len(), 1);

        // Reload from disk to confirm atomic persistence.
        let reloaded = History::decode(&std::fs::read(&path).unwrap());
        assert!(reloaded.series("dev:a").is_empty());
        assert_eq!(reloaded.series("dev:b").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_precedes_removal_and_preserves_unrelated_history() {
        let dir = std::env::temp_dir().join(format!("superbar-bh-recovery-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("History.bin");
        std::fs::create_dir(&path).unwrap();
        let history = History::load_from(&path, "Software\\SuperBar\\NonExistentTestKey");
        std::fs::remove_dir(&path).unwrap();
        let mut disk = History::default();
        let now = history::now_secs();
        disk.record("dev:a", now, 80, false, false, 3600);
        disk.record("dev:a#L", now, 70, false, false, 3600);
        disk.record("dev:b", now, 50, false, false, 3600);
        disk.save_to(&path).unwrap();
        let mut shared = SharedHistory { history, loaded: true, path: path.clone(), deleted: HashSet::new(), reset: HashSet::new() };
        shared.remove_connections(&["dev:a".into()]).unwrap();
        let persisted = History::decode(&std::fs::read(&path).unwrap());
        assert!(persisted.series("dev:a").is_empty());
        assert!(persisted.series("dev:a#L").is_empty());
        assert_eq!(persisted.series("dev:b").len(), 1);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn reset_failure_keeps_memory_history() {
        let dir = std::env::temp_dir().join(format!("superbar-bh-failure-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("History.bin");
        std::fs::create_dir(&path).unwrap(); // file replacement must fail
        let mut history = History::default();
        history.record("dev:a", 1_700_000_000, 80, false, false, 3600);
        let before = history.clone();
        let mut shared = SharedHistory { history, loaded: true, path: path.clone(), deleted: HashSet::new(), reset: HashSet::new() };
        assert!(shared.remove_connections(&["dev:a".into()]).is_err());
        assert_eq!(shared.history, before);
        std::fs::remove_dir(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn selects_dashboard_device_by_stable_key_regardless_of_order() {
        let a = (DeviceStatus { key: "k:mouse".into(), name: "Mouse".into(), ..Default::default() }, "Mouse".into());
        let b = (DeviceStatus { key: "k:speaker".into(), name: "Speaker".into(), ..Default::default() }, "Speaker".into());
        let list = vec![b, a];
        assert_eq!(select_for_dashboard(&list, "k:mouse").map(|(d, _)| d.name.as_str()), Some("Mouse"));
        assert!(select_for_dashboard(&list, "k:missing").is_none());
    }

    #[test]
    fn coalesces_duplicate_polls_and_preserves_control_commands() {
        let (tx, rx) = channel();
        tx.send(Cmd::Poll { full: false }).unwrap();
        tx.send(Cmd::Poll { full: true }).unwrap();
        tx.send(Cmd::ReloadSettings).unwrap();
        tx.send(Cmd::OpenDashboard("k:1".into())).unwrap();
        let first = rx.recv().unwrap();
        let batch = drain_cmds(first, &rx);
        assert_eq!(batch.poll, Some(true));
        assert!(batch.reload_settings);
        assert_eq!(batch.open_dashboard.as_deref(), Some("k:1"));
        assert!(!batch.stop);
    }

    #[test]
    fn poll_schedule_adapts_to_game_visibility_and_enabled_flags() {
        assert_eq!(next_poll_wait(false, true, false, false), None);
        assert_eq!(next_poll_wait(true, false, false, false), None);
        assert_eq!(next_poll_wait(true, true, false, false), Some(POLL_INTERVAL));
        assert_eq!(next_poll_wait(true, true, true, false), Some(GAME_POLL_INTERVAL));
        assert_eq!(next_poll_wait(true, true, true, true), None);
    }
}
