//! On-demand, strictly scoped disk temp/cache cleaner for SuperBar Boost.
//!
//! Security & safety invariants:
//! - Never runs as a background daemon or polling timer (strictly user-initiated Scan -> Confirm -> Clean).
//! - Never touches Downloads, Recycle Bin, browser profiles, game shader caches, installers in use, or project folders.
//! - Never trims other processes' RAM or reports fake RAM savings; measures only actual bytes removed on disk.
//! - Blocks every symlink, directory junction, and mount point (`FILE_ATTRIBUTE_REPARSE_POINT`) during both scan and clean.
//! - Re-verifies path containment, reparse attributes, and minimum age immediately before deletion (TOCTOU defense).

use std::collections::BTreeSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const MAX_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 50_000;
/// Only clean temp/crash files older than 24 hours so active installers, builds, and running apps stay safe.
pub const DEFAULT_MIN_AGE: Duration = Duration::from_secs(24 * 3600);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    UserTemp,
    CrashReports,
    AppCache,
}

impl Category {
    pub const ALL: [Category; 3] = [Category::UserTemp, Category::CrashReports, Category::AppCache];

    pub fn label(self) -> &'static str {
        match self {
            Category::UserTemp => "Tệp tạm cũ (>24h)",
            Category::CrashReports => "Crash & WER (>24h)",
            Category::AppCache => "Cache tạm SuperBar",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub root: PathBuf,
    pub path: PathBuf,
    pub category: Category,
    pub bytes: u64,
    pub require_age: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryStats {
    pub files: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub user_temp: CategoryStats,
    pub crash_reports: CategoryStats,
    pub app_cache: CategoryStats,
    pub skipped_recent: usize,
    pub skipped_reparse: usize,
    pub truncated: bool,
    pub targets: Vec<Target>,
}

impl ScanReport {
    pub fn total_bytes(&self) -> u64 {
        self.user_temp.bytes + self.crash_reports.bytes + self.app_cache.bytes
    }

    pub fn total_files(&self) -> usize {
        self.user_temp.files + self.crash_reports.files + self.app_cache.files
    }

    pub fn stats(&self, c: Category) -> CategoryStats {
        match c {
            Category::UserTemp => self.user_temp,
            Category::CrashReports => self.crash_reports,
            Category::AppCache => self.app_cache,
        }
    }

    fn record(&mut self, t: Target) {
        let slot = match t.category {
            Category::UserTemp => &mut self.user_temp,
            Category::CrashReports => &mut self.crash_reports,
            Category::AppCache => &mut self.app_cache,
        };
        slot.files += 1;
        slot.bytes = slot.bytes.saturating_add(t.bytes);
        self.targets.push(t);
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CleanReport {
    pub removed_files: usize,
    pub freed_bytes: u64,
    pub skipped_locked: usize,
    pub skipped_unsafe: usize,
    pub removed_dirs: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BoostState {
    #[default]
    Idle,
    Scanning(u64),
    Ready(u64, ScanReport),
    Cleaning(u64, ScanReport),
    Done(CleanReport),
}

impl BoostState {
    pub fn busy(&self) -> bool {
        matches!(self, BoostState::Scanning(_) | BoostState::Cleaning(..))
    }
}

/// Injectable filesystem scopes so production uses real user temp/WER/SuperBar directories
/// while automated tests run strictly inside isolated temporary fixtures.
#[derive(Clone, Debug)]
pub struct Scopes {
    pub temp_dirs: Vec<PathBuf>,
    pub crash_dirs: Vec<PathBuf>,
    pub app_data_dir: Option<PathBuf>,
    pub min_age: Duration,
    pub current_pid: u32,
}

impl Scopes {
    pub fn system() -> Self {
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let mut temp_dirs = Vec::new();
        let mut crash_dirs = Vec::new();
        if let Some(base) = local {
            let temp = base.join("Temp");
            if temp.is_dir() {
                temp_dirs.push(temp);
            }
            for rel in ["CrashDumps", r"Microsoft\Windows\WER\ReportArchive", r"Microsoft\Windows\WER\ReportQueue"] {
                let p = base.join(rel);
                if p.is_dir() {
                    crash_dirs.push(p);
                }
            }
        }
        Self { temp_dirs, crash_dirs, app_data_dir: Some(smooth_platform::util::data_dir()), min_age: DEFAULT_MIN_AGE, current_pid: std::process::id() }
    }
}

fn is_reparse(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn is_old_enough(meta: &fs::Metadata, now: SystemTime, min_age: Duration) -> bool {
    let Ok(modified) = meta.modified() else { return false };
    now.duration_since(modified).is_ok_and(|age| age >= min_age)
}

fn safe_root(root: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(root).ok()?;
    if !meta.is_dir() || is_reparse(&meta) {
        return None;
    }
    Some(root.to_path_buf())
}

/// Verify `path` lies strictly beneath `root`, has no `..` traversal components,
/// and no intermediate directory between `root` and `path` is a reparse point.
fn safe_contained(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else { return false };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let Some(root_meta) = fs::symlink_metadata(root).ok() else { return false };
    if !root_meta.is_dir() || is_reparse(&root_meta) {
        return false;
    }
    let mut cur = root.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    for (idx, comp) in comps.iter().enumerate() {
        match comp {
            Component::Normal(part) => cur.push(part),
            _ => return false,
        }
        let Ok(meta) = fs::symlink_metadata(&cur) else { return false };
        if is_reparse(&meta) {
            return false;
        }
        if idx + 1 < comps.len() && !meta.is_dir() {
            return false;
        }
    }
    true
}

struct ScanCtx {
    now: SystemTime,
    min_age: Duration,
    seen: usize,
    report: ScanReport,
}

fn scan_tree(root: &Path, dir: &Path, depth: usize, category: Category, ctx: &mut ScanCtx) {
    if depth > MAX_DEPTH || ctx.seen >= MAX_ENTRIES {
        ctx.report.truncated = true;
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if ctx.seen >= MAX_ENTRIES {
            ctx.report.truncated = true;
            return;
        }
        ctx.seen += 1;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else { continue };
        if is_reparse(&meta) {
            ctx.report.skipped_reparse += 1;
            continue;
        }
        if meta.is_dir() {
            scan_tree(root, &path, depth + 1, category, ctx);
        } else if meta.is_file() {
            if is_old_enough(&meta, ctx.now, ctx.min_age) {
                ctx.report.record(Target { root: root.to_path_buf(), path, category, bytes: meta.len(), require_age: true });
            } else {
                ctx.report.skipped_recent += 1;
            }
        }
    }
}

/// Only match strictly disposable top-level temporary files in SuperBar's own data folder.
/// Never touches `config.toml`, `History.bin`, `*.json`, `taskbar.txt`, or `stash/`.
fn is_disposable_app_file(name: &str, current_pid: u32) -> Option<bool> {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tmp") || lower.ends_with(".bak") {
        return Some(true); // require age check
    }
    if let Some(pid_str) = lower.strip_prefix("clean-").and_then(|s| s.strip_suffix(".quit")) {
        if let Ok(pid) = pid_str.parse::<u32>() {
            if pid != current_pid && !process_alive(pid) {
                return Some(false); // dead PID clean-quit marker, safe to remove immediately
            }
        }
    }
    None
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else { return false };
        let alive = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        let _ = CloseHandle(handle);
        alive
    }
}

/// Scan all configured scopes without modifying anything on disk.
pub fn scan(scopes: &Scopes) -> ScanReport {
    scan_at(scopes, SystemTime::now())
}

fn scan_at(scopes: &Scopes, now: SystemTime) -> ScanReport {
    let mut ctx = ScanCtx { now, min_age: scopes.min_age, seen: 0, report: ScanReport::default() };

    for root in &scopes.temp_dirs {
        match safe_root(root) {
            Some(r) => scan_tree(&r, &r, 0, Category::UserTemp, &mut ctx),
            None if fs::symlink_metadata(root).is_ok_and(|m| is_reparse(&m)) => ctx.report.skipped_reparse += 1,
            None => {}
        }
    }

    for root in &scopes.crash_dirs {
        match safe_root(root) {
            Some(r) => scan_tree(&r, &r, 0, Category::CrashReports, &mut ctx),
            None if fs::symlink_metadata(root).is_ok_and(|m| is_reparse(&m)) => ctx.report.skipped_reparse += 1,
            None => {}
        }
    }

    if let Some(app_dir) = scopes.app_data_dir.as_deref() {
        if let Some(root) = safe_root(app_dir) {
            if let Ok(entries) = fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Ok(meta) = fs::symlink_metadata(&path) else { continue };
                    if is_reparse(&meta) {
                        ctx.report.skipped_reparse += 1;
                        continue;
                    }
                    if !meta.is_file() {
                        continue;
                    }
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
                    let Some(require_age) = is_disposable_app_file(name, scopes.current_pid) else { continue };
                    if !require_age || is_old_enough(&meta, ctx.now, ctx.min_age) {
                        ctx.report.record(Target { root: root.clone(), path, category: Category::AppCache, bytes: meta.len(), require_age });
                    } else {
                        ctx.report.skipped_recent += 1;
                    }
                }
            }
        }
    }

    ctx.report
}

/// Safely delete only the previously scanned targets after re-verifying every safety invariant.
pub fn clean(targets: &[Target], min_age: Duration) -> CleanReport {
    clean_at(targets, min_age, SystemTime::now())
}

fn clean_at(targets: &[Target], min_age: Duration, now: SystemTime) -> CleanReport {
    let mut out = CleanReport::default();
    let mut candidate_dirs: BTreeSet<(usize, PathBuf, PathBuf)> = BTreeSet::new();

    for t in targets {
        if !safe_contained(&t.root, &t.path) {
            out.skipped_unsafe += 1;
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&t.path) else { continue };
        if is_reparse(&meta) || !meta.is_file() {
            out.skipped_unsafe += 1;
            continue;
        }
        if t.require_age && !is_old_enough(&meta, now, min_age) {
            out.skipped_unsafe += 1;
            continue;
        }
        let actual_bytes = meta.len();
        match fs::remove_file(&t.path) {
            Ok(()) => {
                out.removed_files += 1;
                out.freed_bytes = out.freed_bytes.saturating_add(actual_bytes);
                if t.category != Category::AppCache {
                    let mut cur = t.path.parent();
                    while let Some(dir) = cur {
                        if dir == t.root || !dir.starts_with(&t.root) {
                            break;
                        }
                        let depth = dir.components().count();
                        candidate_dirs.insert((depth, dir.to_path_buf(), t.root.clone()));
                        cur = dir.parent();
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => out.skipped_locked += 1,
        }
    }

    // Prune newly empty non-root subdirectories bottom-up (deepest first).
    for (_, dir, root) in candidate_dirs.into_iter().rev() {
        if !safe_contained(&root, &dir) {
            continue;
        }
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !is_reparse(&m)) && fs::remove_dir(&dir).is_ok() {
            out.removed_dirs += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::windows::fs::OpenOptionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Sandbox {
        root: PathBuf,
    }
    impl Sandbox {
        fn new(label: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("superbar-boost-test-{label}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            Self { root }
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            // Remove any junctions safely before remove_dir_all so external targets are never touched.
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn write_file(path: &Path, bytes: usize) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let mut f = fs::File::create(path).unwrap();
        f.write_all(&vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn scans_and_cleans_stale_files_with_exact_bytes_and_preserves_fresh() {
        let sb = Sandbox::new("stale-fresh");
        let temp = sb.root.join("Temp");
        let crash = sb.root.join("CrashDumps");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&crash).unwrap();

        let old_tmp = temp.join("nested").join("old.tmp");
        let old_dmp = crash.join("app.dmp");
        let fresh_tmp = temp.join("fresh.tmp");
        write_file(&old_tmp, 1200);
        write_file(&old_dmp, 3400);
        write_file(&fresh_tmp, 5000);

        let now = SystemTime::now();
        let future_now = now + Duration::from_secs(48 * 3600);
        let scopes = Scopes { temp_dirs: vec![temp.clone()], crash_dirs: vec![crash.clone()], app_data_dir: None, min_age: Duration::from_secs(24 * 3600), current_pid: std::process::id() };

        // Make fresh_tmp newer than future_now - 24h by setting its modified time to future_now - 1h.
        let fresh_file = OpenOptions::new().write(true).open(&fresh_tmp).unwrap();
        fresh_file.set_modified(future_now - Duration::from_secs(3600)).unwrap();
        drop(fresh_file);

        let report = scan_at(&scopes, future_now);
        assert_eq!(report.user_temp, CategoryStats { files: 1, bytes: 1200 });
        assert_eq!(report.crash_reports, CategoryStats { files: 1, bytes: 3400 });
        assert_eq!(report.total_bytes(), 4600);
        assert_eq!(report.skipped_recent, 1);

        let res = clean_at(&report.targets, scopes.min_age, future_now);
        assert_eq!(res.removed_files, 2);
        assert_eq!(res.freed_bytes, 4600);
        assert_eq!(res.skipped_locked, 0);
        assert!(!old_tmp.exists());
        assert!(!old_dmp.exists());
        assert!(fresh_tmp.exists(), "fresh file (<24h) must never be deleted");
        assert!(!temp.join("nested").exists(), "empty subfolder should be pruned");
        assert!(temp.exists() && crash.exists(), "root directories must stay intact");
    }

    #[test]
    fn skips_locked_files_without_overcounting_bytes() {
        let sb = Sandbox::new("locked");
        let temp = sb.root.join("Temp");
        fs::create_dir_all(&temp).unwrap();
        let locked_path = temp.join("busy.tmp");
        let free_path = temp.join("free.tmp");
        write_file(&locked_path, 4096);
        write_file(&free_path, 1024);

        let future_now = SystemTime::now() + Duration::from_secs(48 * 3600);
        let scopes = Scopes { temp_dirs: vec![temp.clone()], crash_dirs: vec![], app_data_dir: None, min_age: Duration::from_secs(24 * 3600), current_pid: std::process::id() };
        let report = scan_at(&scopes, future_now);
        assert_eq!(report.total_bytes(), 5120);

        // Hold an exclusive Windows handle (share_mode = 0) so remove_file fails with sharing violation.
        let _guard = OpenOptions::new().read(true).write(true).share_mode(0).open(&locked_path).unwrap();
        let res = clean_at(&report.targets, scopes.min_age, future_now);
        assert_eq!(res.removed_files, 1);
        assert_eq!(res.freed_bytes, 1024, "must count only actually deleted bytes");
        assert_eq!(res.skipped_locked, 1);
        assert!(locked_path.exists());
        assert!(!free_path.exists());
    }

    #[test]
    fn blocks_directory_junction_escape_in_scan_and_clean() {
        let sb = Sandbox::new("junction");
        let temp = sb.root.join("Temp");
        let outside = sb.root.join("PreciousUserFolder");
        fs::create_dir_all(&temp).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let precious = outside.join("important.txt");
        write_file(&precious, 2048);

        let junction = temp.join("escape_link");
        let status = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&junction).arg(&outside).status().unwrap();
        assert!(status.success(), "mklink /J must succeed on Windows without admin");

        let future_now = SystemTime::now() + Duration::from_secs(48 * 3600);
        let scopes = Scopes { temp_dirs: vec![temp.clone()], crash_dirs: vec![], app_data_dir: None, min_age: Duration::from_secs(24 * 3600), current_pid: std::process::id() };
        let report = scan_at(&scopes, future_now);
        assert_eq!(report.total_files(), 0);
        assert!(report.skipped_reparse >= 1, "junction must be detected and skipped");

        // Even if a forged target points through the junction, clean() must refuse it.
        let forged = Target { root: temp.clone(), path: junction.join("important.txt"), category: Category::UserTemp, bytes: 2048, require_age: true };
        let res = clean_at(&[forged], scopes.min_age, future_now);
        assert_eq!(res.removed_files, 0);
        assert_eq!(res.skipped_unsafe, 1);
        assert!(precious.exists(), "precious file behind junction must remain untouched");

        // Remove the junction link itself before Sandbox drop.
        let _ = fs::remove_dir(&junction);
    }

    #[test]
    fn superbar_cache_preserves_persistent_data_and_removes_only_disposable_files() {
        let sb = Sandbox::new("appcache");
        let app = sb.root.join("SuperBar");
        fs::create_dir_all(app.join("stash")).unwrap();
        for keep in ["config.toml", "History.bin", "stash.json", "start-apps.json", "screen.json", "taskbar.txt"] {
            write_file(&app.join(keep), 512);
        }
        write_file(&app.join("stash").join("pic.png"), 512);
        let own_quit = app.join(format!("clean-{}.quit", std::process::id()));
        let dead_quit = app.join("clean-99999999.quit");
        let stale_tmp = app.join("config.toml.tmp");
        write_file(&own_quit, 1);
        write_file(&dead_quit, 1);
        write_file(&stale_tmp, 256);

        let future_now = SystemTime::now() + Duration::from_secs(48 * 3600);
        let scopes = Scopes { temp_dirs: vec![], crash_dirs: vec![], app_data_dir: Some(app.clone()), min_age: Duration::from_secs(24 * 3600), current_pid: std::process::id() };
        let report = scan_at(&scopes, future_now);
        assert_eq!(report.app_cache.files, 2);
        assert_eq!(report.app_cache.bytes, 257);

        let res = clean_at(&report.targets, scopes.min_age, future_now);
        assert_eq!(res.removed_files, 2);
        assert_eq!(res.freed_bytes, 257);
        assert!(!dead_quit.exists() && !stale_tmp.exists());
        assert!(own_quit.exists(), "active PID clean marker must stay");
        for keep in ["config.toml", "History.bin", "stash.json", "start-apps.json", "screen.json", "taskbar.txt"] {
            assert!(app.join(keep).exists(), "{keep} must never be deleted");
        }
        assert!(app.join("stash").join("pic.png").exists());
    }
}
