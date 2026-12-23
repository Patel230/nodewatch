//! Drive discovery and usage via /proc/self/mounts + statvfs.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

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
    pub fn inode_pct(&self) -> f64 {
        if self.inodes == 0 {
            return 0.0;
        }
        self.inodes_used as f64 / self.inodes as f64 * 100.0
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
            "tmpfs" | "squashfs" | "devtmpfs" | "efivarfs" | "overlay"
        ) {
            continue;
        }
        if !seen.insert(format!("{dev}|{mp}")) {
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
    // /proc/self/mounts escapes spaces as \040 etc.
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let mut oct = String::new();
            for _ in 0..3 {
                if let Some(&n) = chars.peek() {
                    if n.is_ascii_digit() {
                        oct.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }
            }
            if let Ok(b) = u8::from_str_radix(&oct, 8) {
                out.push(b as char);
                continue;
            }
        }
        out.push(c);
    }
    out
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // statvfs field widths differ (u32 on macOS, u64 on Linux)
pub fn stat(m: &Mount) -> Result<Stats> {
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let cpath = std::ffi::CString::new(m.mountpoint.as_str())
        .map_err(|_| anyhow::anyhow!("mountpoint contains NUL"))?;
    let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut st) };
    if rc != 0 {
        bail!("statvfs {} failed", m.mountpoint);
    }
    let bsize = st.f_bsize as u64;
    Ok(Stats {
        mount: m.clone(),
        size: st.f_blocks as u64 * bsize,
        used: (st.f_blocks as u64 - st.f_bfree as u64) * bsize,
        avail: st.f_bavail as u64 * bsize,
        inodes: st.f_files as u64,
        inodes_used: (st.f_files - st.f_ffree) as u64,
    })
}

/// Non-Unix: no statvfs — take real capacity from sysinfo's disk list,
/// matched by mount point. Inodes are not exposed there, so they report 0.
#[cfg(not(unix))]
pub fn stat(m: &Mount) -> Result<Stats> {
    let mut disks = sysinfo::Disks::new_with_refreshed_list();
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
            });
        }
    }
    Ok(Stats {
        mount: m.clone(),
        size: 0,
        used: 0,
        avail: 0,
        inodes: 0,
        inodes_used: 0,
    })
}

pub fn all_stats() -> Result<Vec<Stats>> {
    let mut out = Vec::new();
    for m in scan()? {
        if let Ok(s) = stat(&m) {
            out.push(s);
        }
    }
    Ok(out)
}

/// DirSize is one directory's disk usage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DirSize {
    pub path: String,
    pub bytes: u64,
}

/// Largest top-level children of root, by bytes. Stays on root's filesystem,
/// so `/` leaves out other drives and /proc. Skips unreadable entries.
pub fn top_dirs(root: &str, max: usize) -> Result<Vec<DirSize>> {
    let never = AtomicBool::new(false);
    Ok(top_dirs_cancellable(root, max, &never)?.unwrap_or_default())
}

/// `top_dirs` that gives up and returns None soon after `cancel` is set.
pub fn top_dirs_cancellable(
    root: &str,
    max: usize,
    cancel: &AtomicBool,
) -> Result<Option<Vec<DirSize>>> {
    fs::read_dir(root).with_context(|| format!("read_dir {root}"))?;
    let mut sizes: Vec<(String, u64)> = Vec::new();
    // The walk is depth-first, so everything after a top-level directory
    // belongs to it until the next depth-1 entry.
    for e in walkdir::WalkDir::new(root)
        .min_depth(1)
        .follow_links(false)
        .same_file_system(true)
    {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let Ok(e) = e else { continue };
        if e.depth() == 1 {
            // Mountpoints are yielded but not entered; do not list them as 0B.
            if e.file_type().is_dir() && same_device(root, e.path()) {
                sizes.push((e.path().to_string_lossy().into_owned(), 0));
            }
        } else if e.file_type().is_file() {
            if let (Ok(md), Some(top)) = (e.metadata(), sizes.last_mut()) {
                top.1 += md.len();
            }
        }
    }
    sizes.sort_by_key(|(_, s)| std::cmp::Reverse(*s));
    Ok(Some(
        sizes
            .into_iter()
            .take(max)
            .map(|(path, bytes)| DirSize { path, bytes })
            .collect(),
    ))
}

#[cfg(unix)]
fn same_device(a: &str, b: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => true, // cannot tell; keep it listed
    }
}

#[cfg(not(unix))]
fn same_device(_: &str, _: &std::path::Path) -> bool {
    true
}

/// Biggest regular files under root, on the same filesystem.
pub fn largest_files(root: &str, n: usize) -> Result<Vec<DirSize>> {
    let mut files: Vec<(String, u64)> = Vec::new();
    for e in walkdir::WalkDir::new(root)
        .follow_links(false)
        .same_file_system(true)
    {
        let Ok(e) = e else { continue };
        if e.file_type().is_file() {
            if let Ok(md) = e.metadata() {
                if md.len() > 0 {
                    files.push((e.path().to_string_lossy().into_owned(), md.len()));
                }
            }
        }
    }
    files.sort_by_key(|(_, s)| std::cmp::Reverse(*s));
    Ok(files
        .into_iter()
        .take(n)
        .map(|(path, bytes)| DirSize { path, bytes })
        .collect())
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
    fn top_dirs_sums_each_child_and_can_cancel() {
        let root = std::env::temp_dir().join(format!("nodewatch-top-{}", std::process::id()));
        fs::create_dir_all(root.join("big/nested")).unwrap();
        fs::create_dir_all(root.join("small")).unwrap();
        fs::write(root.join("big/a"), [0u8; 100]).unwrap();
        fs::write(root.join("big/nested/b"), [0u8; 200]).unwrap();
        fs::write(root.join("small/c"), [0u8; 10]).unwrap();
        fs::write(root.join("loose"), [0u8; 999]).unwrap();
        let path = root.to_str().unwrap();
        let got = top_dirs(path, 10).unwrap();
        let cancelled = top_dirs_cancellable(path, 10, &AtomicBool::new(true)).unwrap();
        fs::remove_dir_all(&root).unwrap();
        let sizes: Vec<u64> = got.iter().map(|d| d.bytes).collect();
        assert_eq!(sizes, [300, 10]);
        assert!(got[0].path.ends_with("big") && got[1].path.ends_with("small"));
        assert!(cancelled.is_none());
        assert!(top_dirs(path, 10).is_err(), "missing root is an error");
    }
    #[test]
    #[cfg(target_os = "linux")]
    fn top_dirs_leaves_out_other_filesystems() {
        // /dev is small and normally has /dev/shm or /dev/pts mounted in it.
        for d in top_dirs("/dev", 1000).unwrap() {
            assert!(
                same_device("/dev", std::path::Path::new(&d.path)),
                "{}",
                d.path
            );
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
