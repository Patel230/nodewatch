mod commands;
mod disk;
mod doctor;
mod io;
mod prune;
mod render;
mod smart;
mod state;
mod system;
mod tui;
mod writers;

use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use disk::{human, Stats};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "nodewatch", about = "Know your machine", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// All drives: usage gauges, inodes. Appends a history snapshot.
    Status {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Do not append a history snapshot.
        #[arg(long)]
        no_record: bool,
    },
    /// Top dirs + biggest files under a mount (default: every drive).
    Scan {
        /// Mountpoint to scan (default: all).
        mount: Option<String>,
        /// How many top dirs to show.
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// How many biggest files to show.
        #[arg(long, default_value_t = 10)]
        files: usize,
    },
    /// Processes with open files under a mount.
    Writers {
        /// Mountpoint to inspect (default: all).
        mount: Option<String>,
    },
    /// Safe cleanup candidates. Dry-run by default; --apply to delete.
    Prune {
        /// Actually delete (default is dry-run).
        #[arg(long)]
        apply: bool,
    },
    /// Growth between the last two history snapshots.
    History {
        /// Show last N snapshots instead of a diff.
        #[arg(long)]
        last: Option<usize>,
    },
    /// Full machine: CPU, RAM, processes, IO, devices, temps.
    Sys {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
        /// Number of top processes to show.
        #[arg(long, default_value_t = 10)]
        procs: usize,
    },
    /// SMART health for all block devices (needs root for most drives).
    Smart {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Health checks: disk/inode/temp/swap/load thresholds. Exit 2 on crit, 1 on warn.
    Doctor {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Disk I/O rates over a 1s sample.
    Io {
        /// Machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Generate shell completions (bash, zsh, fish, powershell, elvish).
    Completions {
        /// Shell to generate for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Interactive TUI dashboard.
    Watch {
        /// Refresh interval in seconds.
        #[arg(long, default_value_t = 3)]
        interval: u64,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nodewatch: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Status { json, no_record } => cmd_status(json, no_record),
        Cmd::Scan { mount, top, files } => cmd_scan(mount.as_deref(), top, files),
        Cmd::Writers { mount } => cmd_writers(mount.as_deref()),
        Cmd::Prune { apply } => cmd_prune(apply),
        Cmd::History { last } => cmd_history(last),
        Cmd::Sys { json, procs } => cmd_sys(json, procs),
        Cmd::Smart { json } => cmd_smart(json),
        Cmd::Doctor { json } => cmd_doctor(json),
        Cmd::Io { json } => cmd_io(json),
        Cmd::Completions { shell } => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "nodewatch",
                &mut std::io::stdout(),
            );
            Ok(())
        }
        Cmd::Watch { interval } => tui::run(interval),
    }
}

fn cmd_status(json: bool, no_record: bool) -> Result<()> {
    let stats = disk::all_stats()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&stats)?);
    } else {
        println!(
            "{:<28} {:>10} / {:>10}  {:<22} {:>5}  inodes {:>6}",
            "MOUNT", "USED", "SIZE", "BAR", "USE%", "INODE%"
        );
        for st in &stats {
            println!("{}", render::gauge_line(st));
        }
    }
    if !no_record {
        let snap = state::Snapshot {
            ts: state::now_unix(),
            mounts: stats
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
    Ok(())
}

fn cmd_scan(mount: Option<&str>, top: usize, files: usize) -> Result<()> {
    let targets: Vec<String> = match mount {
        Some(m) => vec![m.to_string()],
        None => disk::all_stats()?
            .into_iter()
            .map(|s| s.mount.mountpoint)
            .collect(),
    };
    for t in &targets {
        println!("== {t} ==");
        println!("-- top dirs --");
        for d in disk::top_dirs(t, top).with_context(|| format!("scan {t}"))? {
            println!("  {:>9}  {}", human(d.bytes), d.path);
        }
        println!("-- biggest files --");
        for f in disk::largest_files(t, files).with_context(|| format!("scan files {t}"))? {
            println!("  {:>9}  {}", human(f.bytes), f.path);
        }
        println!();
    }
    Ok(())
}

fn cmd_writers(mount: Option<&str>) -> Result<()> {
    let targets: Vec<String> = match mount {
        Some(m) => vec![m.to_string()],
        None => disk::all_stats()?
            .into_iter()
            .map(|s| s.mount.mountpoint)
            .collect(),
    };
    for t in &targets {
        let ws = writers::writers_for(t)?;
        println!("== {t}: {} writers ==", ws.len());
        for w in ws.iter().take(15) {
            println!(
                "  pid {:>7}  {:>4} files  {}",
                w.pid,
                w.files,
                truncate(&w.cmd, 110)
            );
            println!("      e.g. {}", truncate(&w.sample, 110));
        }
        if ws.len() > 15 {
            println!("  … {} more", ws.len() - 15);
        }
    }
    Ok(())
}

fn cmd_prune(apply: bool) -> Result<()> {
    let cands = prune::candidates();
    if cands.is_empty() {
        println!("nothing to prune");
        return Ok(());
    }
    let mut total: u64 = 0;
    for c in &cands {
        println!("{:>10}  {}  {}", human(c.bytes), c.label(), c.desc);
        total += c.bytes;
    }
    println!(
        "\n{} candidates, ~{} reclaimable",
        cands.len(),
        human(total)
    );
    if !apply {
        println!("dry-run — re-run with --apply to delete");
        return Ok(());
    }
    let mut freed: u64 = 0;
    for c in &cands {
        match prune::apply(c) {
            Ok(b) => {
                freed += b;
                println!("  freed {} ({})", human(b), c.label());
            }
            Err(e) => eprintln!("  FAILED {}: {e:#}", c.label()),
        }
    }
    println!("freed {total_freed} (reported)", total_freed = human(freed));
    Ok(())
}

fn cmd_sys(json: bool, procs: usize) -> Result<()> {
    let info = system::SystemInfo::load_all()?;
    if json {
        let mut v = serde_json::to_value(&info)?;
        if let Some(m) = v.as_object_mut() {
            m.insert(
                "processes".into(),
                serde_json::to_value(system::top_processes(procs)?).unwrap_or_default(),
            );
            m.insert(
                "disk_io".into(),
                serde_json::to_value(system::disk_io()).unwrap_or_default(),
            );
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    println!(
        "{}  ·  {}  ·  kernel {}  ·  up {}",
        info.hostname,
        info.os,
        info.kernel,
        system::fmt_uptime(info.uptime_secs)
    );
    println!("load {:>5.2} {:>5.2} {:>5.2}   CPU {}  {} cores / {} threads  (max {:.0} MHz, avg usage since boot {:.0}%)",
        info.load[0], info.load[1], info.load[2], info.cpu.model, info.cpu.cores, info.cpu.threads, info.cpu.max_mhz, info.cpu.usage_pct);
    if let Some(t) = info.temps.first() {
        println!("temp: {} {:.0}°C", t.0, t.1);
    }
    println!(
        "RAM  {} used / {} total  (free {}, avail {}, cache {})",
        disk::human(info.mem.used),
        disk::human(info.mem.total),
        disk::human(info.mem.free),
        disk::human(info.mem.available),
        disk::human(info.mem.cached)
    );
    if info.swap.total > 0 {
        println!(
            "SWAP {} used / {} total",
            disk::human(info.swap.used),
            disk::human(info.swap.total)
        );
    }
    println!("-- devices --");
    for d in &info.devices {
        println!(
            "  {:<10} {:>9}  {:<5} {:<34} serial={}  wear={}  temp={}",
            d.name,
            disk::human(d.size_bytes),
            d.transport,
            d.model,
            d.serial,
            d.wear_label(),
            d.temp_label()
        );
    }
    println!("-- disk IO (since boot) --");
    for io in system::disk_io() {
        println!(
            "  {:<10} {:>9} read  {:>9} write  ({} reads / {} writes)",
            io.device,
            disk::human(io.read_bytes),
            disk::human(io.write_bytes),
            io.reads,
            io.writes
        );
    }
    println!("-- top processes --");
    for p in system::top_processes(procs)? {
        println!(
            "  {:>7}  {:>6.1}% cpu  {:>5.1}% mem  {:>8}  {:<28} [{}]",
            p.pid,
            p.cpu_pct,
            p.mem_pct,
            disk::human(p.rss_kb * 1024),
            p.name,
            p.state
        );
    }
    Ok(())
}

fn cmd_smart(json: bool) -> Result<()> {
    let infos = smart::all();
    if json {
        println!("{}", serde_json::to_string_pretty(&infos)?);
        return Ok(());
    }
    if infos.is_empty() {
        println!("smartctl not installed — install smartmontools for SMART health");
        return Ok(());
    }
    for info in &infos {
        println!(
            "{:<12} {:<10} temp={}  wear={}  power-on-hours={}  ({})",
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
                .unwrap_or_else(|| "--".into()),
            info.raw
        );
    }
    Ok(())
}

fn cmd_doctor(json: bool) -> Result<()> {
    let checks = doctor::run(doctor::Thresholds::default());
    if json {
        println!("{}", serde_json::to_string_pretty(&checks)?);
        std::process::exit(doctor::exit_code(&checks));
    }
    for c in &checks {
        let tag = match c.severity {
            doctor::Severity::Ok => " OK ",
            doctor::Severity::Warn => "WARN",
            doctor::Severity::Crit => "CRIT",
        };
        println!("[{tag}] {:<28} {}", c.name, c.detail);
    }
    let n_crit = checks
        .iter()
        .filter(|c| c.severity == doctor::Severity::Crit)
        .count();
    let n_warn = checks
        .iter()
        .filter(|c| c.severity == doctor::Severity::Warn)
        .count();
    println!(
        "{} checks: {} ok, {} warn, {} crit",
        checks.len(),
        checks.len() - n_warn - n_crit,
        n_warn,
        n_crit
    );
    std::process::exit(doctor::exit_code(&checks));
}

fn cmd_io(json: bool) -> Result<()> {
    let rates = io::sample_rates(std::time::Duration::from_secs(1));
    if json {
        println!("{}", serde_json::to_string_pretty(&rates)?);
        return Ok(());
    }
    for r in &rates {
        println!(
            "{:<10} {:>9.1} KiB/s read  {:>9.1} KiB/s write  ({} r/s, {} w/s)",
            r.device, r.read_kbs, r.write_kbs, r.reads_per_sec as u64, r.writes_per_sec as u64
        );
    }
    Ok(())
}

fn cmd_history(last: Option<usize>) -> Result<()> {
    let snaps = state::load_recent(10)?;
    if snaps.is_empty() {
        println!("no history yet — run `nodewatch status` once");
        return Ok(());
    }
    if let Some(n) = last {
        for s in snaps.iter().rev().take(n) {
            println!(
                "{}  {}",
                s.ts,
                s.mounts
                    .iter()
                    .map(|m| format!("{}:{}", m.mountpoint, human(m.used)))
                    .collect::<Vec<_>>()
                    .join("  ")
            );
        }
        return Ok(());
    }
    if snaps.len() < 2 {
        println!("need ≥2 snapshots for a diff — run `nodewatch status` again");
        return Ok(());
    }
    let (prev, cur) = (&snaps[snaps.len() - 2], &snaps[snaps.len() - 1]);
    println!("growth since snapshot {} → {}:", prev.ts, cur.ts);
    for (mp, delta) in state::diff(prev, cur) {
        println!("  {:<28} {:>12}", mp, render::fmt_signed_delta(delta));
    }
    Ok(())
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}

// Keep Stats referenced in non-TUI builds.
#[allow(dead_code)]
fn _unused(_: &Stats) {}
