//! Snapshot history: `status` appends one JSON line per run to
//! ~/.local/state/nodewatch/history.jsonl, and `history` compares the
//! drives now with the snapshot nearest to the time asked about.

use crate::disk::Stats;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub ts: i64,
    pub mounts: Vec<MountStat>,
    /// Machine readings at snapshot time, for baselines. Additive:
    /// old lines without them still parse (serde defaults).
    #[serde(default)]
    pub load1: Option<f64>,
    #[serde(default)]
    pub cpu_pct: Option<f64>,
    #[serde(default)]
    pub mem_used_pct: Option<f64>,
    #[serde(default)]
    pub temps: Vec<(String, f64)>,
    /// Top process names by CPU at snapshot time.
    #[serde(default)]
    pub top_procs: Vec<String>,
    /// Listening sockets at snapshot time.
    #[serde(default)]
    pub listeners: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct MachineReading {
    pub load1: Option<f64>,
    pub cpu_pct: Option<f64>,
    pub mem_used_pct: Option<f64>,
    pub temps: Vec<(String, f64)>,
    pub top_procs: Vec<String>,
    pub listeners: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountStat {
    pub device: String,
    pub mountpoint: String,
    pub size: u64,
    pub used: u64,
    pub inodes_used: u64,
    pub inodes: u64,
}

impl Snapshot {
    pub fn with_machine(stats: &[Stats], m: &MachineReading) -> Self {
        Self {
            ts: now_unix(),
            mounts: stats
                .iter()
                .map(|s| MountStat {
                    device: s.mount.device.clone(),
                    mountpoint: s.mount.mountpoint.clone(),
                    size: s.size,
                    used: s.used,
                    inodes_used: s.inodes_used.unwrap_or(0),
                    inodes: s.inodes.unwrap_or(0),
                })
                .collect(),
            load1: m.load1,
            cpu_pct: m.cpu_pct,
            mem_used_pct: m.mem_used_pct,
            temps: m.temps.clone(),
            top_procs: m.top_procs.clone(),
            listeners: m.listeners,
        }
    }
}

pub fn state_dir() -> PathBuf {
    if cfg!(test) {
        // Tests must not write to the user's own history. A test can
        // point at a same-filesystem dir (e.g. under /tmp) with
        // NODEWATCH_TEST_STATE, so quarantine renames stay valid.
        if let Some(x) = std::env::var_os("NODEWATCH_TEST_STATE").map(PathBuf::from) {
            if x.is_absolute() {
                return x;
            }
        }
        return PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-state");
    }
    // The specification says to ignore a relative path, and an empty one.
    if let Some(x) = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from) {
        if x.is_absolute() {
            return x.join("nodewatch");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(&home);
        // A relative or empty HOME must not put state in the cwd.
        if home.is_absolute() {
            return home.join(".local/state/nodewatch");
        }
    }
    // No absolute home known: stay in the system temp dir, per-user.
    std::env::temp_dir().join(format!("nodewatch-{}", process_user()))
}

pub fn history_file() -> PathBuf {
    state_dir().join("history.jsonl")
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn process_user() -> String {
    unsafe { libc::getuid() }.to_string()
}
#[cfg(not(unix))]
fn process_user() -> String {
    "user".to_string()
}

/// Append one JSON line to a file in the state directory, privately and
/// durably: 0700 directory, 0600 file, one write, fsync.
fn append(file: &str, line: &impl Serialize) -> Result<()> {
    let path = state_dir().join(file);
    let write = || -> Result<()> {
        #[cfg(unix)]
        fs::create_dir_all(state_dir())?;
        #[cfg(not(unix))]
        fs::create_dir_all(state_dir())?;
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(state_dir(), fs::Permissions::from_mode(0o700));
        }
        let mut line = serde_json::to_string(line)?;
        line.push('\n');
        let mut opts = fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&path)?;
        #[cfg(unix)]
        {
            // An existing file keeps its old mode; tighten it.
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        // One write so a crash cannot leave a torn line the next append
        // concatenates onto.
        let mut written = 0;
        while written < line.len() {
            let n = f.write(&line.as_bytes()[written..])?;
            if n == 0 {
                break;
            }
            written += n;
        }
        f.sync_data().ok();
        Ok(())
    };
    write().with_context(|| format!("writing {}", path.display()))
}

pub fn append_snapshot(snap: &Snapshot) -> Result<()> {
    append("history.jsonl", snap)
}

/// Keep a record of what was deleted, when, and through which interface.
pub fn append_prune(entry: &impl Serialize) -> Result<()> {
    append("prune.jsonl", entry)
}

/// Where quarantined items wait, in the state dir.
pub fn quarantine_dir() -> Result<PathBuf> {
    Ok(state_dir().join("quarantine"))
}

/// Restore a quarantined item by its quarantine name. Refuses when
/// the original location exists again (never overwrite), or when
/// the name is not a plain file name.
/// The shape `apply` gives a quarantined item: a unix timestamp, `-`,
/// then the original `.tmp*` name. Anything else was not put there
/// by us; restore must not treat it as one of ours.
fn valid_quarantine_name(name: &str) -> bool {
    let Some((ts, rest)) = name.split_once('-') else {
        return false;
    };
    !ts.is_empty()
        && ts.bytes().all(|b| b.is_ascii_digit())
        && ts.parse::<i64>().is_ok()
        && rest.starts_with(".tmp")
}

/// Rename without overwriting: on Linux, `renameat2` with
/// `RENAME_NOREPLACE`; elsewhere, check for an existing destination
/// first and rename, treating a destination that appeared in between
/// as an error.
#[cfg(target_os = "linux")]
fn rename_no_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let src_c = std::ffi::CString::new(src.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    let dest_c = std::ffi::CString::new(dest.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in path"))?;
    // Raw syscall: musl's libc does not export renameat2, but the
    // kernel syscall exists on every Linux the binary targets.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            src_c.as_ptr(),
            libc::AT_FDCWD,
            dest_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
#[cfg(not(target_os = "linux"))]
fn rename_no_replace(src: &Path, dest: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(dest).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    fs::rename(src, dest)
}

pub fn restore(name: &str) -> Result<PathBuf> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name == "."
        || name == ".."
        || !valid_quarantine_name(name)
    {
        bail!("bad quarantine name");
    }
    let dir = quarantine_dir()?;
    let src = dir.join(name);
    if !src.exists() {
        bail!("no quarantined item named {name}");
    }
    // The stored name is `<ts>-<original>`; restore to /tmp/<original>.
    let Some(original) = name.split_once('-').map(|(_, rest)| rest) else {
        bail!("quarantined item has no original name");
    };
    if original.is_empty() || original.contains('/') || original.contains('\\') {
        bail!("quarantined item has no plain original name");
    }
    let dest = Path::new("/tmp").join(original);
    if dest.parent() != Some(Path::new("/tmp")) {
        bail!("bad quarantine name");
    }
    if fs::symlink_metadata(&dest).is_ok() {
        bail!("{} already exists again; not overwriting", dest.display());
    }
    rename_no_replace(&src, &dest).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            anyhow::anyhow!("{} already exists again; not overwriting", dest.display())
        } else {
            e.into()
        }
    })?;
    Ok(dest)
}

/// Every snapshot, oldest first. Damaged lines are skipped.
pub fn load() -> Result<Vec<Snapshot>> {
    let p = history_file();
    let data = match fs::read(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r.with_context(|| format!("reading {}", p.display()))?,
    };
    let mut out: Vec<Snapshot> = data
        .split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect();
    out.sort_by_key(|s| s.ts);
    // Rotation: keep 90 days, or the last 10 000, whichever is fewer.
    // Persist the drop, or the same dead entries are re-read every run.
    let cutoff = now_unix() - 90 * 86_400;
    let before = out.len();
    out.retain(|s| s.ts >= cutoff);
    out.drain(..out.len().saturating_sub(10_000));
    if out.len() != before {
        rewrite_history(&out)?;
    }
    Ok(out)
}

/// Rewrite history with only the kept snapshots, with the same
/// 0700 directory / 0600 file permissions `append` uses. The new
/// file is written beside the old one and renamed over it, so a
/// crash cannot leave a truncated history.
fn rewrite_history(kept: &[Snapshot]) -> Result<()> {
    let dir = state_dir();
    let path = history_file();
    #[cfg(unix)]
    fs::create_dir_all(&dir)?;
    #[cfg(not(unix))]
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }
    let tmp = dir.join(format!(".history.jsonl.tmp.{}", std::process::id()));
    let mut body = String::new();
    for s in kept {
        body.push_str(&serde_json::to_string(s)?);
        body.push('\n');
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    {
        let mut f = opts.open(&tmp)?;
        #[cfg(unix)]
        {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(body.as_bytes())?;
        f.sync_data().ok();
    }
    fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// The snapshot to compare with for a change over the last `secs`: the one
/// nearest to that age, but not one much too young if there is an older one.
/// Those from after `now` were saved while the clock was wrong, so their age
/// is not known.
pub fn baseline(snaps: &[Snapshot], secs: i64, now: i64) -> Option<&Snapshot> {
    let past = || snaps.iter().filter(|s| s.ts <= now);
    past()
        .filter(|s| now - s.ts >= secs / 4 * 3)
        .min_by_key(|s| (now - s.ts).abs_diff(secs))
        .or_else(|| past().min_by_key(|s| s.ts))
}

/// Save a snapshot unless there is one from the last hour, so that `history`
/// has something to compare with even if nobody runs `status`.
/// Only the tail of the file is read: a recent snapshot sits there.
pub fn record_if_due(stats: &[Stats]) -> Result<()> {
    record_if_due_with(stats, &MachineReading::default())
}

/// As `record_if_due`, carrying machine readings for baselines.
pub fn record_if_due_with(stats: &[Stats], m: &MachineReading) -> Result<()> {
    let now = now_unix();
    if !stats.is_empty() && !recent_snapshot()?.is_some_and(|ts| (0..3600).contains(&(now - ts))) {
        append_snapshot(&Snapshot::with_machine(stats, m))?;
    }
    Ok(())
}

/// Timestamp of the newest snapshot in the file, if any. Scans the
/// tail backwards (64 KiB is plenty for a few dozen snapshots), so a
/// recent snapshot is found without parsing the whole history. A
/// malformed or half-written last line falls back to the one before.
fn recent_snapshot() -> Result<Option<i64>> {
    use std::io::{Read, Seek, SeekFrom};
    let p = history_file();
    let mut f = match fs::File::open(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        r => r.with_context(|| format!("reading {}", p.display()))?,
    };
    let len = f.metadata()?.len();
    if len == 0 {
        return Ok(None);
    }
    let start = len.saturating_sub(64 * 1024);
    f.seek(SeekFrom::Start(start))
        .with_context(|| format!("reading {}", p.display()))?;
    let mut data = Vec::new();
    f.read_to_end(&mut data)
        .with_context(|| format!("reading {}", p.display()))?;
    let tail = data.as_slice();
    for line in tail.rsplit(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        if let Ok(s) = serde_json::from_slice::<Snapshot>(line) {
            return Ok(Some(s.ts));
        }
    }
    Ok(None)
}

/// Drives in the snapshot that are not mounted now.
pub fn missing(base: &Snapshot, now: &[Stats]) -> Vec<String> {
    base.mounts
        .iter()
        .map(|m| &m.mountpoint)
        .filter(|m| !now.iter().any(|s| s.mount.mountpoint == **m))
        .cloned()
        .collect()
}

/// How one drive changed since a snapshot.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Change {
    pub mountpoint: String,
    pub used_bytes: u64,
    /// None if this drive cannot be compared; `note` says why.
    pub used_delta_bytes: Option<i64>,
    pub inodes_delta: Option<i64>,
    /// Only given for periods long enough to extrapolate from.
    pub bytes_per_day: Option<i64>,
    pub days_until_full: Option<f64>,
    pub note: Option<&'static str>,
}

/// Per-metric 7-day baselines, built from snapshots. Each field is None
/// when the history holds fewer than 3 samples for it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Baselines {
    pub load1: Option<Baseline>,
    pub cpu_pct: Option<Baseline>,
    pub mem_used_pct: Option<Baseline>,
    pub listeners: Option<Baseline>,
    pub window_secs: i64,
}

/// Baselines from snapshots in the last `window_secs` (default 7 days).
/// Old snapshots without machine readings contribute nothing.
pub fn baselines(snaps: &[Snapshot], window_secs: i64) -> Baselines {
    let now = now_unix();
    let window: Vec<&Snapshot> = snaps
        .iter()
        .filter(|s| s.ts <= now && now - s.ts <= window_secs)
        .collect();
    let collect = |get: &dyn Fn(&Snapshot) -> Option<f64>| -> Option<Baseline> {
        let vals: Vec<f64> = window.iter().filter_map(|s| get(s)).collect();
        baseline_of(&vals, window_secs)
    };
    Baselines {
        load1: collect(&|s| s.load1),
        cpu_pct: collect(&|s| s.cpu_pct),
        mem_used_pct: collect(&|s| s.mem_used_pct),
        listeners: collect(&|s| s.listeners.map(|n| n as f64)),
        window_secs,
    }
}

/// Robust baseline for one metric over the last `window_secs`: median and
/// median absolute deviation. None with fewer than 3 samples, or when the
/// window holds nothing.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Baseline {
    pub median: f64,
    pub mad: f64,
    pub samples: usize,
    pub window_secs: i64,
}

pub fn baseline_of(values: &[f64], window_secs: i64) -> Option<Baseline> {
    if values.len() < 3 {
        return None;
    }
    let mut sorted: Vec<f64> = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = |v: &[f64]| -> f64 {
        let n = v.len();
        if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        }
    };
    let med = median(&sorted);
    let mut dev: Vec<f64> = sorted.iter().map(|v| (v - med).abs()).collect();
    dev.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Some(Baseline {
        median: med,
        mad: median(&dev),
        samples: values.len(),
        window_secs,
    })
}

/// True when `now` is above the baseline by more than 2 MADs (or 25%
/// when the spread is zero, so a perfectly steady metric still flags).
pub fn is_anomalous(b: &Baseline, now: f64) -> bool {
    if b.mad > 0.0 {
        now > b.median + 2.0 * b.mad
    } else {
        now > b.median * 1.25 + 1e-9
    }
}

/// Least-squares fit of `used` against time for one mount over all
/// snapshots. Returns slope (bytes/day) and r²; only trustworthy with
/// at least 3 points spanning at least 6h. Mirrors argus/mydiskisfull practice:
/// A forecast without a fit quality is a guess.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trend {
    pub bytes_per_day: f64,
    pub r_squared: f64,
    pub samples: usize,
    pub span_secs: i64,
}

pub fn trend(snaps: &[Snapshot], mountpoint: &str) -> Option<Trend> {
    let pts: Vec<(f64, f64)> = snaps
        .iter()
        .filter_map(|s| {
            s.mounts
                .iter()
                .find(|m| m.mountpoint == mountpoint)
                .map(|m| (s.ts as f64, m.used as f64))
        })
        .collect();
    if pts.len() < 3 {
        return None;
    }
    let span = pts.last().unwrap().0 - pts.first().unwrap().0;
    if span < 6.0 * 3600.0 {
        return None;
    }
    let n = pts.len() as f64;
    let mx = pts.iter().map(|p| p.0).sum::<f64>() / n;
    let my = pts.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = pts.iter().map(|p| (p.0 - mx) * (p.0 - mx)).sum();
    if sxx == 0.0 {
        return None;
    }
    let sxy: f64 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let slope = sxy / sxx;
    let intercept = my - slope * mx;
    let ss_tot: f64 = pts.iter().map(|p| (p.1 - my) * (p.1 - my)).sum();
    let ss_res: f64 = pts
        .iter()
        .map(|p| {
            let pred = slope * p.0 + intercept;
            (p.1 - pred) * (p.1 - pred)
        })
        .sum();
    let r_squared = if ss_tot > 0.0 {
        1.0 - ss_res / ss_tot
    } else {
        1.0
    };
    Some(Trend {
        bytes_per_day: slope * 86_400.0,
        r_squared,
        samples: pts.len(),
        span_secs: span as i64,
    })
}

/// Forecast for a drive now: needs a positive, well-fitting trend
/// (r² >= 0.85, as mydiskisfull requires) and a current reading.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Forecast {
    pub mountpoint: String,
    pub bytes_per_day: f64,
    pub r_squared: f64,
    pub samples: usize,
    pub days_until_full: Option<f64>,
}

pub fn forecast(snaps: &[Snapshot], now: &[Stats], ts: i64) -> Vec<Forecast> {
    // The current reading belongs in the fit: a snapshot saved an hour
    // ago is not the present.
    let mut all: Vec<Snapshot> = snaps.to_vec();
    all.push(Snapshot::with_machine(now, &MachineReading::default()));
    if let Some(last) = all.last_mut() {
        last.ts = ts;
    }
    now.iter()
        .filter_map(|s| {
            let t = trend(&all, &s.mount.mountpoint)?;
            if t.r_squared < 0.85 || t.bytes_per_day <= 0.0 {
                return None;
            }
            Some(Forecast {
                mountpoint: s.mount.mountpoint.clone(),
                bytes_per_day: t.bytes_per_day,
                r_squared: t.r_squared,
                samples: t.samples,
                days_until_full: Some(s.avail as f64 / t.bytes_per_day),
            })
        })
        .collect()
}

/// A trend over less than this says little about tomorrow.
const MIN_TREND_SECS: i64 = 6 * 3600;

pub fn growth(base: &Snapshot, now: &[Stats], ts: i64) -> Vec<Change> {
    let age = ts - base.ts;
    let delta = |now: u64, was: u64| (now as i128 - was as i128) as i64;
    now.iter()
        .map(|s| {
            let there = base
                .mounts
                .iter()
                .find(|m| m.mountpoint == s.mount.mountpoint);
            // Names like /dev/sdb1 can move between drives at every boot.
            let was = there.filter(|m| m.device == s.mount.device || m.size == s.size);
            let used = was.map(|m| delta(s.used, m.used));
            let per_day = used
                .filter(|_| age >= MIN_TREND_SECS)
                .map(|d| (d as f64 / age as f64 * 86_400.0) as i64);
            Change {
                mountpoint: s.mount.mountpoint.clone(),
                used_bytes: s.used,
                used_delta_bytes: used,
                inodes_delta: was
                    .filter(|_| s.inodes.is_some_and(|n| n > 0))
                    .and_then(|m| Some(delta(s.inodes_used?, m.inodes_used))),
                bytes_per_day: per_day,
                days_until_full: per_day
                    .filter(|d| *d > 0)
                    .map(|d| s.avail as f64 / d as f64),
                note: match (there, was) {
                    (None, _) => Some("not in that snapshot"),
                    (Some(_), None) => Some("a different drive was mounted there"),
                    _ => None,
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Mount;

    /// Serializes every test that sets NODEWATCH_TEST_STATE: the
    /// variable is process-global, so a per-test lock would not stop
    /// another test swapping the state dir underneath this one.
    static TEST_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn stats(mount: &str, used: u64, avail: u64) -> Stats {
        Stats {
            mount: Mount {
                device: "d".into(),
                mountpoint: mount.into(),
                fstype: "ext4".into(),
                options: String::new(),
            },
            size: used + avail,
            used,
            avail,
            inodes: None,
            inodes_used: None,
            alias_of: None,
        }
    }
    fn at(ts: i64, stats: &[Stats]) -> Snapshot {
        Snapshot {
            ts,
            ..Snapshot::with_machine(stats, &MachineReading::default())
        }
    }

    #[test]
    fn growth_over_a_day() {
        let base = at(1000, &[stats("/x", 10, 90)]);
        let now = [stats("/x", 30, 70), stats("/new", 5, 5)];
        let g = growth(&base, &now, 1000 + 2 * 86_400);
        assert_eq!(g[0].used_delta_bytes, Some(20));
        assert_eq!(g[0].bytes_per_day, Some(10));
        assert_eq!(g[0].days_until_full, Some(7.0));
        assert_eq!(g[0].inodes_delta, None, "no inode counts");
        assert_eq!(g[1].used_delta_bytes, None, "unknown is not zero");
        // One minute says nothing about a day.
        let g = growth(&base, &now, 1060);
        assert_eq!(g[0].used_delta_bytes, Some(20));
        assert_eq!((g[0].bytes_per_day, g[0].days_until_full), (None, None));
        // Device names change between boots; the drive is the same.
        let mut renamed = stats("/x", 30, 70);
        renamed.mount.device = "e".into();
        let g = growth(&base, &[renamed.clone()], 1060);
        assert_eq!((g[0].used_delta_bytes, g[0].note), (Some(20), None));
        renamed.size = 5000;
        let g = growth(&base, &[renamed], 1060);
        assert_eq!(g[0].used_delta_bytes, None);
        assert!(g[0].note.unwrap().contains("different drive"));
        assert_eq!(missing(&base, &[stats("/y", 1, 1)]), ["/x"]);
        // Shrinking never fills up.
        let g = growth(&base, &[stats("/x", 5, 95)], 1000 + 86_400);
        assert_eq!(g[0].used_delta_bytes, Some(-5));
        assert_eq!(g[0].days_until_full, None);
    }
    #[test]
    fn baseline_median_and_mad() {
        let b = baseline_of(&[1.0, 2.0, 3.0, 4.0, 5.0], 7 * 86_400).unwrap();
        assert_eq!((b.median, b.mad, b.samples), (3.0, 1.0, 5));
        assert!(is_anomalous(&b, 6.0), "3 + 2*1");
        assert!(!is_anomalous(&b, 5.0), "at the fence, not above it");
        assert!(baseline_of(&[1.0, 2.0], 60).is_none(), "too few samples");
        // Zero spread: fall back to a 25% rise.
        let flat = baseline_of(&[10.0, 10.0, 10.0], 60).unwrap();
        assert!(is_anomalous(&flat, 13.0) && !is_anomalous(&flat, 12.0));
    }

    #[test]
    fn trend_and_forecast_need_a_fit() {
        let mk = |ts: i64, used: u64| Snapshot {
            ts,
            mounts: vec![MountStat {
                device: "d".into(),
                mountpoint: "/x".into(),
                size: 100,
                used,
                inodes_used: 0,
                inodes: 0,
            }],
            ..Snapshot::with_machine(&[], &MachineReading::default())
        };
        let snaps: Vec<_> = (0..5i64)
            .map(|i| mk(i * 86_400, 10 + i as u64 * 10))
            .collect();
        let t = trend(&snaps, "/x").unwrap();
        assert!((t.bytes_per_day - 10.0).abs() < 1e-9, "10/day");
        assert!(t.r_squared > 0.99, "linear");
        // Noisy, flat data must not forecast.
        let flat: Vec<_> = (0..4i64).map(|i| mk(i * 86_400, 10)).collect();
        assert!(forecast(&flat, &[stats("/x", 10, 90)], 4 * 86_400).is_empty());
        // A real forecast: 10/day, 90 free -> 9 days.
        let f = forecast(&snaps, &[stats("/x", 60, 90)], 5 * 86_400);
        assert_eq!(f.len(), 1);
        assert!((f[0].days_until_full.unwrap() - 9.0).abs() < 1e-9);
    }

    #[test]
    fn baseline_is_old_enough() {
        const H: i64 = 3600;
        let now = 1000 * H;
        let pick = |ages: &[i64]| {
            let snaps: Vec<_> = ages.iter().map(|a| at(now - a * H, &[])).collect();
            baseline(&snaps, 24 * H, now).map(|s| (now - s.ts) / H)
        };
        assert_eq!(pick(&[1, 20, 25, 90]), Some(25));
        // One saved just now must not hide the last useful one.
        assert_eq!(pick(&[0, 72]), Some(72));
        assert_eq!(pick(&[0, 1, 5]), Some(5), "the oldest there is");
        assert_eq!(pick(&[-3, 30]), Some(30), "from the future");
        assert_eq!(pick(&[-3]), None);
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn baselines_ignore_future_snapshots() {
        let now = now_unix();
        let mk = |ts: i64| Snapshot {
            ts,
            ..Snapshot::with_machine(
                &[],
                &MachineReading {
                    load1: Some(1.0),
                    ..Default::default()
                },
            )
        };
        // Three future samples must not form a baseline.
        let future: Vec<_> = (1..=3).map(|i| mk(now + i * 3600)).collect();
        assert!(baselines(&future, 7 * 86_400).load1.is_none());
        // Future samples mixed with in-window ones must not count.
        let mixed: Vec<_> = (1..=3)
            .map(|i| mk(now - i * 3600))
            .chain((1..=2).map(|i| mk(now + i * 3600)))
            .collect();
        let b = baselines(&mixed, 7 * 86_400).load1.unwrap();
        assert_eq!(b.samples, 3);
    }

    #[test]
    #[cfg(unix)]
    fn restore_never_overwrites_existing_destination() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        let state = std::env::temp_dir().join(format!("nw-test-restore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(state.join("quarantine")).unwrap();
        std::env::set_var("NODEWATCH_TEST_STATE", &state);
        let name = format!("{}-.tmpvictim", now_unix());
        let src = state.join("quarantine").join(&name);
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("x"), b"quarantined").unwrap();
        let dest = PathBuf::from("/tmp").join(".tmpvictim");
        let _ = fs::remove_dir_all(&dest);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("x"), b"existing").unwrap();
        assert!(restore(&name).is_err());
        assert_eq!(fs::read(dest.join("x")).unwrap(), b"existing");
        assert!(src.join("x").exists(), "quarantined item must stay put");
        let _ = fs::remove_dir_all(&dest);
        std::env::remove_var("NODEWATCH_TEST_STATE");
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    #[cfg(unix)]
    fn load_persists_rotation() {
        let _guard = TEST_STATE_LOCK.lock().unwrap();
        let state = std::env::temp_dir().join(format!("nw-test-load-{}", std::process::id()));
        let _ = fs::remove_dir_all(&state);
        fs::create_dir_all(&state).unwrap();
        std::env::set_var("NODEWATCH_TEST_STATE", &state);
        let now = now_unix();
        append_snapshot(&at(now - 200 * 86_400, &[stats("/x", 10, 90)])).unwrap();
        append_snapshot(&at(now - 3600, &[stats("/x", 20, 80)])).unwrap();
        let kept = load().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].ts, now - 3600);
        // The dropped entry is gone from the file itself.
        let raw = fs::read_to_string(history_file()).unwrap();
        assert_eq!(raw.lines().count(), 1);
        assert!(raw.contains(&format!("\"ts\":{}", now - 3600)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&state).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(history_file()).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        std::env::remove_var("NODEWATCH_TEST_STATE");
        let _ = fs::remove_dir_all(&state);
    }
}
