//! Command execution shared by CLI subcommands and the TUI command palette.
//! Every command returns text for display; `prune --apply` is the only one
//! that mutates the filesystem, and it is allowlist-only.

use crate::{disk, render, state};
use anyhow::Result;

pub fn run(cmd: &str, args: &[String]) -> Result<String> {
    let mut out = String::new();
    match cmd {
        "status" => {
            for st in disk::all_stats()? {
                out.push_str(&render::gauge_line(&st));
                out.push('\n');
            }
            if !args.iter().any(|a| a == "--no-record") {
                let snap = state::Snapshot {
                    ts: state::now_unix(),
                    mounts: disk::all_stats()?
                        .iter()
                        .map(|s| state::MountStat {
                            device: s.mount.device.clone(),
                            mountpoint: s.mount.mountpoint.clone(),
                            size: s.size,
                            used: s.used,
                            inodes_used: s.inodes_used,
                            inodes: s.inodes,
                        })
                        .collect(),
                };
                let _ = state::append_snapshot(&snap);
            }
        }
        "sys" => {
            out.push_str(&crate::commands::cmd_sys_text(args)?);
        }
        "scan" => {
            let targets: Vec<String> = match args.first() {
                Some(m) if !m.starts_with('-') => vec![m.clone()],
                _ => disk::all_stats()?
                    .into_iter()
                    .map(|s| s.mount.mountpoint)
                    .collect(),
            };
            for t in &targets {
                out.push_str(&format!("== {t} ==\n"));
                for d in disk::top_dirs(t, 10).unwrap_or_default() {
                    out.push_str(&format!("  {:>9}  {}\n", disk::human(d.bytes), d.path));
                }
                out.push_str("-- biggest files --\n");
                for f in disk::largest_files(t, 10).unwrap_or_default() {
                    out.push_str(&format!("  {:>9}  {}\n", disk::human(f.bytes), f.path));
                }
                out.push('\n');
            }
        }
        "writers" => {
            let targets: Vec<String> = match args.first() {
                Some(m) if !m.starts_with('-') => vec![m.clone()],
                _ => disk::all_stats()?
                    .into_iter()
                    .map(|s| s.mount.mountpoint)
                    .collect(),
            };
            for t in &targets {
                let ws = crate::writers::writers_for(t).unwrap_or_default();
                out.push_str(&format!("== {t}: {} writers ==\n", ws.len()));
                for w in ws.iter().take(15) {
                    out.push_str(&format!(
                        "  pid {:>7}  {:>4} files  {}\n",
                        w.pid,
                        w.files,
                        truncate(&w.cmd, 110)
                    ));
                    out.push_str(&format!("      e.g. {}\n", truncate(&w.sample, 110)));
                }
            }
        }
        "prune" => {
            let apply = args.iter().any(|a| a == "--apply");
            let cands = crate::prune::candidates();
            if cands.is_empty() {
                out.push_str("nothing to prune\n");
                return Ok(out);
            }
            let mut total: u64 = 0;
            for c in &cands {
                out.push_str(&format!(
                    "{:>10}  {}  {}\n",
                    disk::human(c.bytes),
                    c.label(),
                    c.desc
                ));
                total += c.bytes;
            }
            out.push_str(&format!(
                "\n{} candidates, ~{} reclaimable\n",
                cands.len(),
                disk::human(total)
            ));
            if !apply {
                out.push_str("dry-run — run `:prune --apply` to delete\n");
                return Ok(out);
            }
            let mut freed: u64 = 0;
            for c in &cands {
                match crate::prune::apply(c) {
                    Ok(b) => {
                        freed += b;
                        out.push_str(&format!("  freed {} ({})\n", disk::human(b), c.label()));
                    }
                    Err(e) => out.push_str(&format!("  FAILED {}: {e:#}\n", c.label())),
                }
            }
            out.push_str(&format!("freed {}\n", disk::human(freed)));
        }
        "history" => {
            let snaps = state::load_recent(10)?;
            if snaps.is_empty() {
                out.push_str("no history yet — run `:status` once\n");
            } else if snaps.len() < 2 {
                out.push_str("need ≥2 snapshots — run `:status` again\n");
            } else {
                let (prev, cur) = (&snaps[snaps.len() - 2], &snaps[snaps.len() - 1]);
                out.push_str(&format!("growth since {} → {}:\n", prev.ts, cur.ts));
                for (mp, delta) in state::diff(prev, cur) {
                    out.push_str(&format!(
                        "  {:<28} {:>12}\n",
                        mp,
                        render::fmt_signed_delta(delta)
                    ));
                }
            }
        }
        "smart" => {
            let infos = crate::smart::all();
            if infos.is_empty() {
                out.push_str("smartctl not installed — install smartmontools\n");
            } else {
                for info in &infos {
                    out.push_str(&format!(
                        "{:<12} {:<10} temp={}  wear={}  power-on-hours={}\n",
                        info.device,
                        info.label(),
                        info.temperature_c
                            .map(|t| format!("{t:.0}°C"))
                            .unwrap_or_else(|| "--".into()),
                        info.wear_pct
                            .map(|w| format!("{w}%"))
                            .unwrap_or_else(|| "--".into()),
                        info.power_on_hours
                            .map(|h| h.to_string())
                            .unwrap_or_else(|| "--".into())
                    ));
                }
            }
        }
        "doctor" => {
            let checks = crate::doctor::run(crate::doctor::Thresholds::default());
            for c in &checks {
                let tag = match c.severity {
                    crate::doctor::Severity::Ok => " OK ",
                    crate::doctor::Severity::Warn => "WARN",
                    crate::doctor::Severity::Crit => "CRIT",
                };
                out.push_str(&format!("[{tag}] {:<28} {}\n", c.name, c.detail));
            }
        }
        "io" => {
            for r in crate::io::sample_rates(std::time::Duration::from_secs(1)) {
                out.push_str(&format!(
                    "{:<10} {:>9.1} KiB/s read  {:>9.1} KiB/s write\n",
                    r.device, r.read_kbs, r.write_kbs
                ));
            }
        }
        "help" => out.push_str(HELP),
        other => {
            out.push_str(&format!("unknown command `{other}` — try `:help`\n"));
        }
    }
    Ok(out)
}

pub const HELP: &str = "\
commands (type : then Enter):
  :status [--no-record]   drive gauges + inodes (appends history snapshot)
  :sys [--procs N]        full machine: CPU, RAM, devices, temps, processes
  :scan [mount]           top dirs + biggest files (default: all drives)
  :writers [mount]        processes with open files (default: all drives)
  :prune                  safe cleanup candidates (dry-run)
  :prune --apply          actually delete (allowlist only)
  :history                growth since previous snapshot
  :smart                  SMART health (needs root for most drives)
  :doctor                 threshold alerts: disk/inode/temp/swap/load
  :io                     disk I/O rates over a 1s sample
  :help                   this help
  :clear                  clear the output panel
  :q                      quit
keys: 1 disks · 2 system · 3 processes · j/k select · r refresh";

pub fn cmd_sys_text(args: &[String]) -> Result<String> {
    let procs: usize = args
        .iter()
        .position(|a| a == "--procs")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let info = crate::system::SystemInfo::load_all()?;
    let mut out = String::new();
    out.push_str(&format!(
        "{}  ·  {}  ·  kernel {}  ·  up {}\n",
        info.hostname,
        info.os,
        info.kernel,
        crate::system::fmt_uptime(info.uptime_secs)
    ));
    out.push_str(&format!("load {:>5.2} {:>5.2} {:>5.2}   CPU {}  {} cores / {} threads  (max {:.0} MHz, since-boot usage {:.0}%)\n",
        info.load[0], info.load[1], info.load[2], info.cpu.model, info.cpu.cores, info.cpu.threads, info.cpu.max_mhz, info.cpu.usage_pct));
    for (zone, t) in &info.temps {
        out.push_str(&format!("temp: {zone} {t:.0}°C\n"));
    }
    out.push_str(&format!(
        "RAM  {} used / {} total  (free {}, avail {}, cache {})\n",
        disk::human(info.mem.used),
        disk::human(info.mem.total),
        disk::human(info.mem.free),
        disk::human(info.mem.available),
        disk::human(info.mem.cached)
    ));
    if info.swap.total > 0 {
        out.push_str(&format!(
            "SWAP {} used / {} total\n",
            disk::human(info.swap.used),
            disk::human(info.swap.total)
        ));
    }
    out.push_str("-- devices --\n");
    for d in &info.devices {
        out.push_str(&format!(
            "  {:<10} {:>9}  {:<5} {:<34} serial={}  wear={}  temp={}\n",
            d.name,
            disk::human(d.size_bytes),
            d.transport,
            d.model,
            d.serial,
            d.wear_label(),
            d.temp_label()
        ));
    }
    out.push_str("-- disk IO (since boot) --\n");
    for io in crate::system::disk_io() {
        out.push_str(&format!(
            "  {:<10} {:>9} read  {:>9} write  ({} reads / {} writes)\n",
            io.device,
            disk::human(io.read_bytes),
            disk::human(io.write_bytes),
            io.reads,
            io.writes
        ));
    }
    out.push_str("-- top processes --\n");
    for p in crate::system::top_processes(procs)? {
        out.push_str(&format!(
            "  {:>7}  {:>6.1}% cpu  {:>5.1}% mem  {:>8}  {:<28} [{}]\n",
            p.pid,
            p.cpu_pct,
            p.mem_pct,
            disk::human(p.rss_kb * 1024),
            p.name,
            p.state
        ));
    }
    Ok(out)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unknown_command_is_friendly() {
        let out = run("nope", &[]).unwrap();
        assert!(out.contains("unknown command"));
    }
    #[test]
    fn help_lists_all_commands() {
        for c in [
            "status", "sys", "scan", "writers", "prune", "history", "smart", "doctor", "io",
            "help", "clear",
        ] {
            assert!(HELP.contains(c), "HELP missing {c}");
        }
    }
}
