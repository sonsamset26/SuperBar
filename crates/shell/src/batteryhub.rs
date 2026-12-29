//! Built-in BatteryHub engine inside Smooth: polls wireless mice (2.4 GHz HID),
//! Bluetooth speakers, headsets, TWS earbuds, keyboards and gamepads on one quiet
//! background thread, records 7-day history, computes 24h charts + ETA, and opens
//! the full BatteryHub Pro Dashboard directly from the same `smooth.exe` binary.
use batteryhub::device::{DeviceKind, DeviceStatus};
use batteryhub::history::{self, History, Point};
use batteryhub::{dashboard, install, settings, stats, util};
use smooth_platform::Post;
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::HWND;

const EDITION: &str = install::TASKBAR.short;
const SETTINGS_KEY: &str = install::TASKBAR.settings_key;
const POLL_INTERVAL: Duration = Duration::from_secs(60);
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

#[derive(Clone, Copy, Debug)]
pub enum Cmd {
    Poll,
    OpenDashboard(usize),
    Stop,
}

struct Tracked {
    status: DeviceStatus,
    reported: String,
    seen: Instant,
}

/// Start the built-in BatteryHub background worker thread.
/// `host_hwnd` must be a valid HWND of `smooth.exe` so `dashboard.rs` accepts `WM_COPYDATA` (`is_same_exe_window`).
pub fn start(post: Post<Snapshot>, host_hwnd: isize) -> Sender<Cmd> {
    let (tx, rx) = channel::<Cmd>();
    smooth_platform::util::thread("batteryhub", move || {
        let sender_hwnd = HWND(host_hwnd as *mut _);
        batteryhub::i18n::set_language("vi");
        let mut history = History::load(EDITION, SETTINGS_KEY);
        let history_path = util::data_dir(EDITION).join("History.bin");
        let mut tracked: HashMap<String, Tracked> = HashMap::new();
        let mut order: Vec<String> = Vec::new();

        let save_history = |history: &mut History| {
            if history.is_dirty() {
                if let Some(parent) = history_path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let _ = history.save_to(&history_path);
            }
        };

        let dashboard_list = |tracked: &HashMap<String, Tracked>, order: &[String], hidden: &HashSet<String>| -> Vec<(DeviceStatus, String)> {
            order
                .iter()
                .filter(|k| !hidden.contains(*k))
                .filter_map(|k| tracked.get(k))
                .map(|t| (t.status.clone(), t.reported.clone()))
                .collect()
        };

        let run_poll = |history: &mut History, tracked: &mut HashMap<String, Tracked>, order: &mut Vec<String>| {
            let names = settings::names(SETTINGS_KEY);
            let hidden: HashSet<String> = settings::hidden(SETTINGS_KEY);
            let saved_order = settings::order(SETTINGS_KEY);
            let now_secs = history::now_secs();
            let now = Instant::now();
            let gap = history::gap_limit(1);

            let fresh = batteryhub::poll_all_devices();
            let mut seen_now: HashSet<String> = HashSet::new();

            for mut s in fresh {
                if matches!(s.kind, DeviceKind::Cpu | DeviceKind::Gpu | DeviceKind::Memory | DeviceKind::Network) {
                    continue;
                }
                if !s.connected {
                    continue;
                }
                let reported = s.name.clone();
                if let Some(custom) = names.get(&s.key) {
                    s.name = custom.clone();
                }
                if s.percent >= 0 {
                    history.record(&s.key, now_secs, s.percent, s.charging, s.full, gap);
                }
                seen_now.insert(s.key.clone());
                if !order.contains(&s.key) {
                    order.push(s.key.clone());
                }
                tracked.insert(s.key.clone(), Tracked { status: s, reported, seen: now });
            }

            // Gracefully retain briefly sleeping devices within their grace window.
            tracked.retain(|k, t| {
                if seen_now.contains(k) {
                    return true;
                }
                let grace = Duration::from_secs(t.status.grace_sec.max(120) as u64);
                if now.duration_since(t.seen) <= grace {
                    t.status.asleep = true;
                    t.status.charging = false;
                    true
                } else {
                    false
                }
            });
            order.retain(|k| tracked.contains_key(k));
            settings::apply_order(order, &saved_order);

            history.prune(now_secs);
            save_history(history);

            if dashboard::any_open() {
                dashboard::send_statuses(sender_hwnd, dashboard_list(tracked, order, &hidden));
            }

            let devices = order
                .iter()
                .filter(|k| !hidden.contains(*k))
                .filter_map(|k| tracked.get(k))
                .map(|t| build_device(&t.status, history, now_secs))
                .collect();

            post(Snapshot { devices, scanning: false });
        };

        // Initial poll right after startup.
        run_poll(&mut history, &mut tracked, &mut order);
        let mut last_bt_sig = batteryhub::drivers::bluetooth::connection_signature();

        loop {
            match rx.recv_timeout(POLL_INTERVAL) {
                Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(Cmd::Poll) => {
                    batteryhub::drivers::bluetooth::forget_paired();
                    run_poll(&mut history, &mut tracked, &mut order);
                    last_bt_sig = batteryhub::drivers::bluetooth::connection_signature();
                }
                Ok(Cmd::OpenDashboard(index)) => {
                    save_history(&mut history);
                    let hidden: HashSet<String> = settings::hidden(SETTINGS_KEY);
                    let all = dashboard_list(&tracked, &order, &hidden);
                    if let Some((d, reported)) = all.get(index).or_else(|| all.first()) {
                        dashboard::open(d, reported, 0);
                        // Push full live device list with our real `host_hwnd` so the Dashboard sidebar lists every device.
                        let payload = all.clone();
                        smooth_platform::util::thread("bh-dash-sync", move || {
                            let from = HWND(host_hwnd as *mut _);
                            for delay in [180u64, 450, 950] {
                                std::thread::sleep(Duration::from_millis(delay));
                                if dashboard::any_open() {
                                    dashboard::send_statuses(from, payload.clone());
                                }
                            }
                        });
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    let sig = batteryhub::drivers::bluetooth::connection_signature();
                    if sig != last_bt_sig {
                        batteryhub::drivers::bluetooth::forget_paired();
                        last_bt_sig = sig;
                    }
                    run_poll(&mut history, &mut tracked, &mut order);
                }
            }
        }
        save_history(&mut history);
    });
    tx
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let pts = vec![
            Point { t: now - 3600, level: 80, flags: 0 },
            Point { t: now - 1800, level: 75, flags: 0 },
            Point { t: now, level: 70, flags: 0 },
        ];
        let c = sample_chart(&pts, now);
        assert_eq!(c.len(), CHART_POINTS);
        assert!((c[0] - 0.80).abs() < 0.01);
        assert!((c[CHART_POINTS - 1] - 0.70).abs() < 0.01);
    }
}
