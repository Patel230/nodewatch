//! Drive discovery and usage via /proc/self/mounts + statvfs.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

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
    pub fn used_pct(&self) -> f64 {
        if self.size == 0 {
            return 0.0;
        }
        self.used as f64 / self.size as f64 * 100.0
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

/// Largest top-level children of root, by bytes. Walks with walkdir; skips
/// unreadable entries and .git internals beyond counting them in size.
pub fn top_dirs(root: &str, max: usize) -> Result<Vec<DirSize>> {
    let mut sizes: Vec<(String, u64)> = Vec::new();
    for child in fs::read_dir(root).with_context(|| format!("read_dir {root}"))? {
        let child = child?;
        if !child.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let path = child.path();
        let mut total: u64 = 0;
        for e in walkdir::WalkDir::new(&path).follow_links(false) {
            let Ok(e) = e else { continue };
            if e.file_type().is_file() {
                if let Ok(md) = e.metadata() {
                    total += md.len();
                }
            }
        }
        sizes.push((path.to_string_lossy().into_owned(), total));
    }
    sizes.sort_by_key(|(_, s)| std::cmp::Reverse(*s));
    Ok(sizes
        .into_iter()
        .take(max)
        .map(|(path, bytes)| DirSize { path, bytes })
        .collect())
}

/// Biggest regular files under root.
pub fn largest_files(root: &str, n: usize) -> Result<Vec<DirSize>> {
    let mut files: Vec<(String, u64)> = Vec::new();
    for e in walkdir::WalkDir::new(root).follow_links(false) {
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
    #[test]
    fn stat_root_sane() {
        let ms = scan().unwrap();
        let root = ms.iter().find(|m| m.mountpoint == "/").unwrap();
        let st = stat(root).unwrap();
        assert!(st.size > 0 && st.used <= st.size);
    }
}
