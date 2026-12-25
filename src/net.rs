//! Network listeners and service state. Linux reads `/proc/net/{tcp,tcp6,udp,udp6}`
//! directly (no `ss` shell-out); systemd and Docker state come from their
//! CLIs only when present, and are reported as Unknown when they are not.
//! Nothing here ever changes anything.

use serde::Serialize;
use std::fmt::Write as _;
use std::process::{Command, Stdio};

/// A listening socket. `pid`/`process` are None when the socket inode
/// cannot be attributed (needs root for other users' processes).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Listener {
    pub proto: String, // "tcp", "tcp6", "udp", "udp6"
    pub addr: String,
    pub port: u16,
    pub pid: Option<u32>,
    pub process: Option<String>,
}

/// One systemd service in a failed state.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FailedUnit {
    pub unit: String,
    pub scope: String, // "system" or "user"
}

/// One Docker container.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Container {
    pub name: String,
    pub status: String,
    pub healthy: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetReport {
    pub listeners: Vec<Listener>,
    pub failed_units: Vec<FailedUnit>,
    pub containers: Vec<Container>,
    /// True when no source could be read at all.
    pub unavailable: bool,
    /// Names of sources that were present but failed (e.g. daemon
    /// down). A failed source is unknown, not "nothing there".
    pub sources_failed: Vec<String>,
}

/// Parse one `/proc/net/{tcp,udp}` line into (family, addr, port).
/// `local_address` is hex `addr:port` with the address in network order
/// for IPv6 (four 32-bit words, each byte-swapped).
fn parse_addr(field: &str) -> Option<(bool, String, u16)> {
    let (addr_hex, port_hex) = field.split_once(':')?;
    let port = u16::from_str_radix(port_hex, 16).ok()?;
    // The kernel prints each address as 32-bit words in host (little-endian)
    // order. Decode each word's bytes reversed, then read the network-order
    // bytes in sequence: 0100007F -> 127.0.0.1, and the ::1 word
    // 01000000 -> 00 00 00 01.
    let bytes: Vec<u8> = addr_hex
        .as_bytes()
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap_or(""), 16))
        .collect::<Result<_, _>>()
        .ok()?;
    if bytes.len() == 4 {
        let b = [bytes[3], bytes[2], bytes[1], bytes[0]];
        return Some((false, format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]), port));
    }
    if bytes.len() == 16 {
        // Each 4-byte word is little-endian: reverse the word, then read
        // the two 16-bit groups in network order.
        let mut groups = [0u16; 8];
        for (w, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
            let net = [word[3], word[2], word[1], word[0]];
            groups[w * 2] = u16::from(net[0]) << 8 | u16::from(net[1]);
            groups[w * 2 + 1] = u16::from(net[2]) << 8 | u16::from(net[3]);
        }
        let mut s = String::new();
        for (i, g) in groups.iter().enumerate() {
            if i > 0 {
                s.push(':');
            }
            s.push_str(&format!("{g:x}"));
        }
        return Some((true, s, port));
    }
    None
}

/// Owning process of a socket inode, by scanning `/proc/*/fd` symlinks.
/// Only processes of the current user are visible; None otherwise.
fn owner_of(inode: u64) -> Option<(u32, String)> {
    let target = format!("socket:[{inode}]");
    for e in std::fs::read_dir("/proc").ok()?.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if fd
                .path()
                .read_link()
                .ok()
                .and_then(|p| p.to_str().map(str::to_owned))
                == Some(target.clone())
            {
                let name = std::fs::read_to_string(e.path().join("comm"))
                    .ok()
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                return Some((pid, name));
            }
        }
    }
    None
}

fn listeners_from(path: &str, proto: &str, want_state: Option<&str>) -> Vec<Listener> {
    let Ok(data) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    data.lines()
        .skip(1)
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let _sl = f.next()?;
            let local = f.next()?;
            let _rem = f.next()?;
            let state = f.next()?;
            if let Some(want) = want_state {
                if state != want {
                    return None;
                }
            }
            let _tx = f.next()?;
            let _rx = f.next()?;
            let _tm = f.next()?;
            let _retr = f.next()?;
            let _uid = f.next()?;
            let _timeout = f.next()?;
            let inode = f.next()?.parse().ok()?;
            let (_, addr, port) = parse_addr(local)?;
            let (pid, process) = owner_of(inode)
                .map(|(p, n)| (Some(p), Some(n)))
                .unwrap_or((None, None));
            Some(Listener {
                proto: proto.to_string(),
                addr,
                port,
                pid,
                process,
            })
        })
        .collect()
}

/// TCP/UDP listeners. "0A" is LISTEN for TCP; UDP sockets are
/// reported regardless of state (they bind without a state).
#[cfg(target_os = "linux")]
pub fn listeners() -> Vec<Listener> {
    let mut out = listeners_from("/proc/net/tcp", "tcp", Some("0A"))
        .into_iter()
        .chain(listeners_from("/proc/net/tcp6", "tcp6", Some("0A")))
        .chain(listeners_from("/proc/net/udp", "udp", None))
        .chain(listeners_from("/proc/net/udp6", "udp6", None))
        .collect::<Vec<_>>();
    out.sort_by(|a, b| a.port.cmp(&b.port).then(a.addr.cmp(&b.addr)));
    out
}

#[cfg(not(target_os = "linux"))]
pub fn listeners() -> Vec<Listener> {
    Vec::new()
}

/// `systemctl list-units --state=failed`, parsed from text output.
/// Returns (units, source_ok): absent binary is ok-empty; a
/// non-zero exit means the source failed and the result is unknown.
#[cfg(target_os = "linux")]
fn failed_units_checked(scope: &str) -> (Vec<FailedUnit>, bool) {
    let mut cmd = Command::new("systemctl");
    if scope == "user" {
        cmd.arg("--user");
    }
    let out = cmd
        .args([
            "list-units",
            "--type=service",
            "--state=failed",
            "--no-legend",
            "--plain",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok();
    let Some(out) = out else {
        return (Vec::new(), true);
    };
    if !out.status.success() {
        return (Vec::new(), false);
    }
    let units = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .map(|u| FailedUnit {
            unit: u,
            scope: scope.to_string(),
        })
        .collect();
    (units, true)
}

#[cfg(not(target_os = "linux"))]
fn failed_units_checked(_scope: &str) -> (Vec<FailedUnit>, bool) {
    (Vec::new(), true)
}

/// `docker ps -a` containers. Returns (containers, source_ok):
/// absent binary is ok-empty; a non-zero exit means unknown.
fn containers_checked() -> (Vec<Container>, bool) {
    let out = Command::new("docker")
        .args(["ps", "-a", "--format", "{{.Names}}\t{{.Status}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok();
    let Some(out) = out else {
        return (Vec::new(), true);
    };
    if !out.status.success() {
        return (Vec::new(), false);
    }
    let containers = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (name, status) = l.split_once('\t')?;
            Some(Container {
                name: name.to_string(),
                status: status.to_string(),
                healthy: status.contains("(healthy)"),
            })
        })
        .collect();
    (containers, true)
}

/// Whole picture. `unavailable` only when every source was absent.
/// A present-but-failed source (systemctl/docker ran and errored)
/// is recorded in `sources_failed`, not treated as empty.
pub fn report() -> NetReport {
    let listeners = listeners();
    let (sys_failed, system_ok) = failed_units_checked("system");
    let (user_failed, user_ok) = failed_units_checked("user");
    let (containers, docker_ok) = containers_checked();
    let mut sources_failed = Vec::new();
    if !system_ok {
        sources_failed.push("systemctl".to_string());
    }
    if !user_ok {
        sources_failed.push("systemctl --user".to_string());
    }
    if !docker_ok {
        sources_failed.push("docker".to_string());
    }
    let failed = sys_failed
        .into_iter()
        .chain(user_failed)
        .collect::<Vec<_>>();
    NetReport {
        unavailable: listeners.is_empty() && failed.is_empty() && containers.is_empty(),
        listeners,
        failed_units: failed,
        containers,
        sources_failed,
    }
}

/// One-line summary for text output; never panics on empty input.
pub fn text(r: &NetReport) -> String {
    if r.unavailable {
        return "network and services not read: no sources available\n".into();
    }
    let mut out = String::new();
    if !r.listeners.is_empty() {
        let _ = writeln!(out, "Listeners ({})", r.listeners.len());
        for l in &r.listeners {
            let who = match (&l.pid, &l.process) {
                (Some(p), Some(n)) if !n.is_empty() => format!("  pid {p} ({n})"),
                _ => String::new(),
            };
            let _ = writeln!(out, "  {:<5} {}:{}{}", l.proto, l.addr, l.port, who);
        }
    }
    if !r.failed_units.is_empty() {
        let _ = writeln!(
            out,
            "Failed services: {}",
            r.failed_units
                .iter()
                .map(|u| format!("{} ({})", u.unit, u.scope))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    if !r.containers.is_empty() {
        let up = r
            .containers
            .iter()
            .filter(|c| c.status.starts_with("Up"))
            .count();
        let _ = writeln!(out, "Containers: {up} up of {}", r.containers.len());
        for c in r.containers.iter().filter(|c| !c.status.starts_with("Up")) {
            let _ = writeln!(out, "  not up: {} ({})", c.name, c.status);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ipv4_listener() {
        // 00000000:0016 = 0.0.0.0:22
        assert_eq!(
            parse_addr("00000000:0016"),
            Some((false, "0.0.0.0".into(), 22))
        );
        // 0100007F = 127.0.0.1 in /proc byte order
        assert_eq!(
            parse_addr("0100007F:3039"),
            Some((false, "127.0.0.1".into(), 12345))
        );
        assert_eq!(parse_addr("garbage"), None);
        assert_eq!(parse_addr("00000000:ZZZZ"), None);
    }

    #[test]
    fn parse_ipv6_listener() {
        // ::1 in /proc order: last word is 01000000
        let (v6, addr, port) = parse_addr("00000000000000000000000001000000:1F90").unwrap();
        assert!(v6 && port == 8080);
        assert!(addr.ends_with(":1"), "{addr}");
    }

    #[test]
    fn udp_line_with_state_01_is_parsed() {
        // UDP sockets use state 01 (ESTABLISHED); no state filter applies.
        let dir = std::env::temp_dir().join(format!("nodewatch-udp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("udp");
        std::fs::write(&path, "sl  local_address rem_address   st tx_queue rx_queue tr tm->when inode refcount pointer\n 0: 00000000:14E9 00000000:0000 01 00000000:00000000 00:00000000 99999999 1 0000000000000000 100 0 0\n").unwrap();
        let got = listeners_from(path.to_str().unwrap(), "udp", None);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].proto.as_str(), got[0].port), ("udp", 5353));
    }

    #[test]
    fn empty_report_is_unavailable() {
        let r = NetReport {
            listeners: vec![],
            failed_units: vec![],
            containers: vec![],
            unavailable: true,
            sources_failed: vec![],
        };
        assert!(text(&r).contains("not read"));
    }
}
