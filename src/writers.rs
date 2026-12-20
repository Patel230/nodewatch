//! Who is writing to a given mount: /proc/<pid>/fd scan + /proc/<pid>/cmdline.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Writer {
    pub pid: u32,
    pub cmd: String,
    pub files: usize,
    pub sample: String, // first matching path
}

pub fn writers_for(mountpoint: &str) -> Result<Vec<Writer>> {
    let mut out: Vec<Writer> = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<u32>() else {
            continue;
        };
        let fd_dir = format!("/proc/{pid}/fd");
        let Ok(fds) = fs::read_dir(&fd_dir) else {
            continue;
        };
        let mut count = 0usize;
        let mut sample = String::new();
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path()) {
                let t = target.to_string_lossy();
                // Only count regular files under the mount (not the dir itself,
                // not deleted, not sockets/pipes which read as pipe:[...]).
                if t.starts_with(mountpoint)
                    && !t.contains(" (deleted)")
                    && !t.starts_with("pipe:")
                    && !t.starts_with("socket:")
                {
                    count += 1;
                    if sample.is_empty() {
                        sample = t.into_owned();
                    }
                }
            }
        }
        if count > 0 {
            let cmd = read_cmdline(pid);
            out.push(Writer {
                pid,
                cmd,
                files: count,
                sample,
            });
        }
    }
    out.sort_by_key(|w| std::cmp::Reverse(w.files));
    Ok(out)
}

fn read_cmdline(pid: u32) -> String {
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(b) => {
            let parts: Vec<String> = b
                .split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect();
            if parts.is_empty() {
                format!("<pid {pid}>")
            } else {
                parts.join(" ")
            }
        }
        Err(_) => format!("<pid {pid}>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn self_is_found_for_root() {
        // Our own process holds fds under / (e.g. this binary).
        let w = writers_for("/").unwrap();
        assert!(w.iter().any(|x| x.pid == std::process::id()));
    }
}
