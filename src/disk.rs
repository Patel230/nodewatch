//! Drive discovery and usage via /proc/self/mounts + statvfs.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mount {
    pub device: String,
    pub mountpoint: String,
    pub fstype: String,
    pub options: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stats {
    pub mount: Mount,
    pub size: u64,
    pub used: u64,
    pub avail: u64,
    pub inodes: u64,
    pub inodes_used: u64,
    /// Set if this is a second mount of a drive listed under another
    /// mountpoint (a bind mount), so it is not counted twice.
    #[serde(default)]
    pub alias_of: Option<String>,
}

impl Stats {
    /// Percent used the way `df` reports it: of the space ordinary users can
    /// have (ext4 keeps ~5% back for root), rounded up. 100 means "full".
    pub fn used_pct(&self) -> f64 {
        let usable = self.used as u128 + self.avail as u128;
        if usable == 0 {
            return 0.0;
        }
        (self.used as u128 * 100).div_ceil(usable) as f64
    }
    /// None where the filesystem has no fixed number of inodes (FAT, btrfs).
    pub fn inode_pct(&self) -> Option<f64> {
        (self.inodes > 0).then(|| self.inodes_used as f64 / self.inodes as f64 * 100.0)
    }
}

#[cfg(target_os = "linux")]
pub fn scan() -> Result<Vec<Mount>> {
    let data = fs::read_to_string("/proc/self/mounts").context("reading /proc/self/mounts")?;
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in data.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let (dev, mp, fst, opts) = (f[0], f[1], f[2], f[3]);
        if !dev.starts_with("/dev/") {
            continue;
        }
        if matches!(
            fst,
            "tmpfs"
                | "squashfs"
                | "devtmpfs"
                | "efivarfs"
                | "overlay"
                | "pipefs"
                | "hugetlbfs"
                | "configfs"
                | "devpts"
                | "mqueue"
                | "rpc_pipefs"
                | "autofs"
        ) {
            continue;
        }
        if !seen.insert(format!("{dev}|{mp}")) {
            continue;
        }
        // Containers mount single files, such as /etc/hosts.
        if Path::new(&unescape(mp)).is_file() {
            continue;
        }
        out.push(Mount {
            device: dev.to_string(),
            mountpoint: unescape(mp),
            fstype: fst.to_string(),
            options: opts.to_string(),
        });
    }
    out.sort_by(|a, b| a.mountpoint.cmp(&b.mountpoint));
    Ok(out)
}

#[cfg(not(target_os = "linux"))]
pub fn scan() -> Result<Vec<Mount>> {
    // macOS / Windows: enumerate via sysinfo disks.
    let mut out = Vec::new();
    let mut disks = sysinfo::Disks::new_with_refreshed_list();
    for d in disks.list() {
        out.push(Mount {
            device: d.name().to_string_lossy().into_owned(),
            mountpoint: d.mount_point().to_string_lossy().into_owned(),
            fstype: d.file_system().to_string_lossy().into_owned(),
            options: String::new(),
        });
    }
    out.sort_by(|a, b| a.mountpoint.cmp(&b.mountpoint));
    Ok(out)
}

fn unescape(s: &str) -> String {
    // /proc/self/mounts escapes raw bytes as \ooo; a multi-byte UTF-8
    // character is several escapes, so decode bytes, not chars.
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &bytes[i + 1..i + 4];
            if oct.iter().all(u8::is_ascii_digit) {
                if let Ok(b) = u8::from_str_radix(core::str::from_utf8(oct).unwrap(), 8) {
                    out.push(b);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // statvfs field widths differ (u32 on macOS, u64 on Linux)
pub fn stat(m: &Mount) -> Result<Stats> {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let cpath = std::ffi::CString::new(m.mountpoint.as_str())
        .map_err(|_| anyhow::anyhow!("mountpoint contains NUL"))?;
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // Blocks are counted in f_frsize; f_bsize is only the preferred I/O size
    // (1 MiB on macOS).
    let bsize = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    let used_blocks = (st.f_blocks as u64).saturating_sub(st.f_bfree as u64);
    let inodes_used = (st.f_files as u64).saturating_sub(st.f_ffree as u64);
    Ok(Stats {
        mount: m.clone(),
        size: st.f_blocks as u64 * bsize,
        used: used_blocks * bsize,
        avail: st.f_bavail as u64 * bsize,
        inodes: st.f_files as u64,
        inodes_used,
        alias_of: None,
    })
}

/// Non-Unix: no statvfs — take real capacity from sysinfo's disk list,
/// matched by mount point. Inodes are not exposed there, so they report 0.
/// A mount with no sysinfo entry is unknown, not a zero-size drive.
#[cfg(not(unix))]
pub fn stat(m: &Mount, disks: &sysinfo::Disks) -> Result<Stats> {
    for d in disks.list() {
        if d.mount_point().to_string_lossy() == m.mountpoint {
            let total = d.total_space();
            let avail = d.available_space();
            return Ok(Stats {
                mount: m.clone(),
                size: total,
                used: total.saturating_sub(avail),
                avail,
                inodes: 0,
                inodes_used: 0,
                alias_of: None,
            });
        }
    }
    Err(anyhow::anyhow!(
        "no sysinfo disk for mount {}",
        m.mountpoint
    ))
}

#[derive(Debug, Clone, Default)]
pub struct Readings {
    /// Every mount of a real drive, second mounts included (see `alias_of`).
    pub mounts: Vec<Stats>,
    /// Drives of which no mount could be read: (mountpoint, reason).
    pub failed: Vec<(String, String)>,
}

pub fn readings() -> Result<Readings> {
    let mut out = Readings::default();
    let mut failed = Vec::new();
    // Enumerate sysinfo disks once, not per mount.
    #[cfg(not(unix))]
    let sysinfo_disks = sysinfo::Disks::new_with_refreshed_list();
    for m in scan()? {
        #[cfg(unix)]
        let r = stat(&m);
        #[cfg(not(unix))]
        let r = stat(&m, &sysinfo_disks);
        match r {
            Ok(s) => out.mounts.push(s),
            Err(e) => failed.push((m, format!("{e:#}"))),
        }
    }
    out.failed = unread_drives(&out.mounts, failed);
    // If the bind info could not be read, alias marking would guess wrong.
    if let Some(binds) = bind_mounts() {
        mark_aliases(&mut out.mounts, &binds);
    }
    Ok(out)
}

/// Docker mounts folders of a drive in places only root can see. That hides
/// nothing if the drive itself was read, so keep one entry per missing drive.
fn unread_drives(read: &[Stats], failed: Vec<(Mount, String)>) -> Vec<(String, String)> {
    let mut seen: Vec<String> = read.iter().map(|s| s.mount.device.clone()).collect();
    let mut out = Vec::new();
    for (m, why) in failed {
        if !seen.contains(&m.device) {
            seen.push(m.device);
            out.push((m.mountpoint, why));
        }
    }
    out
}

/// The mounts that could be read.
pub fn all_stats() -> Result<Vec<Stats>> {
    Ok(readings()?.mounts)
}

/// Each drive once.
pub fn drives() -> Result<Vec<Stats>> {
    let mut all = all_stats()?;
    all.retain(|s| s.alias_of.is_none());
    Ok(all)
}

/// Where else this drive is mounted.
pub fn aliases<'a>(all: &'a [Stats], mountpoint: &str) -> Vec<&'a str> {
    all.iter()
        .filter(|s| s.alias_of.as_deref() == Some(mountpoint))
        .map(|s| s.mount.mountpoint.as_str())
        .collect()
}

/// A mount is an alias if another mount of the same device shows all of it.
/// Two mounts can also show different folders of a drive, as in containers
/// and with btrfs; then neither is an alias.
fn mark_aliases(all: &mut [Stats], binds: &HashMap<String, String>) {
    let root = |s: &Stats| {
        let r = binds.get(&s.mount.mountpoint);
        Path::new(r.map_or("/", String::as_str)).to_path_buf()
    };
    let roots: Vec<_> = all.iter().map(root).collect();
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|i| roots[*i].components().count());
    for (n, i) in order.iter().enumerate() {
        all[*i].alias_of = order[..n]
            .iter()
            .find(|k| {
                all[**k].alias_of.is_none()
                    && all[**k].mount.device == all[*i].mount.device
                    && roots[*i].starts_with(&roots[**k])
            })
            .map(|k| all[*k].mount.mountpoint.clone());
    }
}

/// Used bytes of the drive mounted at `path`, if that shows the whole drive.
/// None if `path` is not a whole drive, or the bind info could not be read.
pub fn whole_drive_used(path: &str) -> Option<u64> {
    let all = all_stats().ok()?;
    let s = all.iter().find(|s| s.mount.mountpoint == path)?;
    let binds = bind_mounts()?;
    (!binds.contains_key(path)).then_some(s.used)
}

/// Mountpoints that show only a folder of their filesystem, and which one.
#[cfg(target_os = "linux")]
fn bind_mounts() -> Option<HashMap<String, String>> {
    // "36 35 98:0 /root/of/mount /mountpoint options..."
    let data = fs::read_to_string("/proc/self/mountinfo").ok()?;
    Some(
        data.lines()
            .filter_map(|l| {
                let mut f = l.split(' ').skip(3);
                let (root, mountpoint) = (f.next()?, f.next()?);
                (root != "/").then(|| (unescape(mountpoint), unescape(root)))
            })
            .collect(),
    )
}

#[cfg(not(target_os = "linux"))]
fn bind_mounts() -> Option<HashMap<String, String>> {
    // No /proc/self/mountinfo off Linux; sysinfo disks have no bind info.
    None
}

/// Something mounted at or below `p`, on whatever kind of filesystem.
/// Err when mounts cannot be checked (no /proc/self/mountinfo, or it
/// could not be read), so callers cannot treat "unknown" as "none".
#[cfg(target_os = "linux")]
pub fn mount_inside(p: &Path) -> Result<Option<String>> {
    let data =
        fs::read_to_string("/proc/self/mountinfo").context("reading /proc/self/mountinfo")?;
    Ok(data
        .lines()
        .filter_map(|l| l.split(' ').nth(4).map(unescape))
        .find(|m| Path::new(m).starts_with(p)))
}

#[cfg(not(target_os = "linux"))]
pub fn mount_inside(_p: &Path) -> Result<Option<String>> {
    Err(anyhow::anyhow!(
        "cannot check for mounts inside on this platform"
    ))
}

/// Every path under which the same folder can be reached. None if it is a
/// whole drive.
#[cfg(target_os = "linux")]
pub fn names_of(path: &Path) -> Result<Option<Vec<PathBuf>>> {
    let binds = bind_mounts().context("reading /proc/self/mountinfo")?;
    Ok(names_in(&all_stats()?, &binds, path))
}

#[cfg(target_os = "linux")]
fn names_in(all: &[Stats], binds: &HashMap<String, String>, path: &Path) -> Option<Vec<PathBuf>> {
    let root = |s: &Stats| {
        let r = binds.get(&s.mount.mountpoint);
        PathBuf::from(r.map_or("/", String::as_str))
    };
    let Some(home) = all
        .iter()
        .filter(|s| path.starts_with(&s.mount.mountpoint))
        .max_by_key(|s| s.mount.mountpoint.len())
    else {
        return Some(vec![path.to_path_buf()]);
    };
    // Where the folder is inside its filesystem.
    let inside = root(home).join(path.strip_prefix(&home.mount.mountpoint).ok()?);
    if inside == Path::new("/") {
        return None;
    }
    Some(
        all.iter()
            .filter(|s| s.mount.device == home.mount.device)
            .filter_map(|s| {
                let rest = inside.strip_prefix(root(s)).ok()?;
                let mount = PathBuf::from(&s.mount.mountpoint);
                // Joining nothing would add a slash.
                Some(match rest.as_os_str().is_empty() {
                    true => mount,
                    false => mount.join(rest),
                })
            })
            .collect(),
    )
}

/// The drive that holds `path`: the longest mountpoint above it.
pub fn drive_of<'a>(all: &'a [Stats], path: &Path) -> Option<&'a Stats> {
    let hit = all
        .iter()
        .filter(|s| path.starts_with(&s.mount.mountpoint))
        .max_by_key(|s| s.mount.mountpoint.len())?;
    match &hit.alias_of {
        Some(main) => all.iter().find(|s| s.mount.mountpoint == *main),
        None => Some(hit),
    }
}

/// Human renders bytes as IEC units.
pub fn human(b: u64) -> String {
    if b < 1024 {
        return format!("{b}B");
    }
    let mut f = b as f64;
    let units = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut u: Option<usize> = None;
    while f >= 1024.0 {
        f /= 1024.0;
        u = Some(u.map(|v| v + 1).unwrap_or(0));
        if u == Some(units.len() - 1) {
            break;
        }
    }
    match u {
        None => format!("{b}B"),
        Some(i) if f >= 100.0 => format!("{f:.0} {}", units[i]),
        Some(i) => format!("{f:.1} {}", units[i]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn human_units() {
        assert_eq!(human(500), "500B");
        assert_eq!(human(2048), "2.0 KiB");
        assert_eq!(human(1_073_741_824), "1.0 GiB");
        assert_eq!(human(4_194_304_000), "3.9 GiB");
    }
    #[test]
    fn unescape_octal() {
        assert_eq!(unescape("/mnt/my\\040dir"), "/mnt/my dir");
    }
    #[test]
    fn scan_finds_root() {
        let ms = scan().unwrap();
        assert!(ms.iter().any(|m| m.mountpoint == "/"));
    }
    fn stats(used: u64, avail: u64, size: u64) -> Stats {
        Stats {
            mount: Mount {
                device: "/dev/x".into(),
                mountpoint: "/x".into(),
                fstype: "ext4".into(),
                options: String::new(),
            },
            size,
            used,
            avail,
            inodes: 0,
            inodes_used: 0,
            alias_of: None,
        }
    }
    #[test]
    fn used_pct_matches_df_with_reserved_blocks() {
        // 5 of 100 blocks reserved for root: full for users at 95 used.
        assert_eq!(stats(95, 0, 100).used_pct(), 100.0);
        // Real numbers from a drive df calls 94%; used/size would say 89%.
        let gb = 1_000_000_000;
        assert_eq!(stats(445 * gb, 31 * gb, 502 * gb).used_pct(), 94.0);
        assert_eq!(stats(0, 0, 0).used_pct(), 0.0);
        assert_eq!(stats(0, 10, 10).used_pct(), 0.0);
    }
    #[test]
    fn only_drives_seen_nowhere_are_unread() {
        let mount = |dev: &str, mp: &str| Mount {
            device: dev.into(),
            mountpoint: mp.into(),
            fstype: "ext4".into(),
            options: String::new(),
        };
        let read = [stats(1, 1, 2)]; // /dev/x
        let failed = ["/dev/x", "/dev/y", "/dev/y"]
            .iter()
            .enumerate()
            .map(|(i, d)| (mount(d, &format!("/{i}")), "why".to_string()))
            .collect();
        let got = unread_drives(&read, failed);
        assert_eq!(got, [("/1".to_string(), "why".to_string())]);
    }
    #[test]
    fn a_drive_mounted_twice_counts_once() {
        let mk = |dev: &str, mp: &str| {
            let mut s = stats(1, 1, 2);
            s.mount.device = dev.into();
            s.mount.mountpoint = mp.into();
            s
        };
        let mut all = vec![
            mk("/dev/a", "/"),
            mk("/dev/b", "/home/ci"),
            mk("/dev/b", "/mnt/data"),
        ];
        let binds = HashMap::from([("/home/ci".to_string(), "/ci".to_string())]);
        mark_aliases(&mut all, &binds);
        let got: Vec<_> = all.iter().map(|s| s.alias_of.as_deref()).collect();
        assert_eq!(got, [None, Some("/mnt/data"), None]);
        assert_eq!(aliases(&all, "/mnt/data"), ["/home/ci"]);
        // Different folders of one drive, and no mount of all of it.
        let mut parts = vec![mk("/dev/c", "/data"), mk("/dev/c", "/logs")];
        let roots = [("/data", "/v1"), ("/logs", "/v2")];
        let roots = roots.map(|(m, r)| (m.to_string(), r.to_string())).into();
        mark_aliases(&mut parts, &roots);
        assert!(parts.iter().all(|s| s.alias_of.is_none()));
        let drive = |p: &str| &drive_of(&all, Path::new(p)).unwrap().mount.mountpoint;
        assert_eq!(drive("/home/ci/x"), "/mnt/data");
        assert_eq!(drive("/home/cinema"), "/");
        #[cfg(target_os = "linux")]
        {
            let names = |p: &str| {
                let n = names_in(&all, &binds, Path::new(p))?;
                Some(
                    n.iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>(),
                )
            };
            assert_eq!(names("/mnt/data"), None, "a whole drive");
            let both = ["/home/ci/x", "/mnt/data/ci/x"].map(String::from).to_vec();
            assert_eq!(names("/home/ci/x").as_ref(), Some(&both));
            assert_eq!(names("/mnt/data/ci/x"), Some(both));
            assert_eq!(names("/mnt/data/y").unwrap(), ["/mnt/data/y"]);
            assert_eq!(names("/home/ci").unwrap(), ["/home/ci", "/mnt/data/ci"]);
        }
    }
    #[test]
    fn stat_root_sane() {
        let ms = scan().unwrap();
        let root = ms.iter().find(|m| m.mountpoint == "/").unwrap();
        let st = stat(root).unwrap();
        assert!(st.size > 0 && st.used <= st.size);
    }
}
