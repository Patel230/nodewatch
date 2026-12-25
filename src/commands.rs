//! What each command does. The CLI, the TUI palette and the MCP server all
//! call `run`, so they cannot disagree. Nothing here prints, and `run` never
//! deletes anything.

use crate::cli::Cmd;
use crate::doctor::{self, Check, Severity};
use crate::failure::Failure;
use crate::prune::{Applied, Candidate};
use crate::render::{self, clean, fmt_signed_delta, truncate, Paint};
use crate::scan::{self, Progress};
use crate::system::{self, SystemInfo};
use crate::{disk, io, smart, state, when};
use disk::{human, Stats};
use serde::Serialize;
use serde_json::{json, Value};
use std::fmt::Write;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// Version of the JSON objects that carry it. Adding fields does not change
/// it; removing or redefining one does.
pub(crate) const SCHEMA: u32 = 1;

pub struct Output {
    pub text: String,
    pub json: Value,
    pub exit: u8,
    /// Something went wrong that did not stop the command.
    pub warning: Option<String>,
    /// Emit `text` verbatim even under --json (completions).
    pub raw: bool,
}

impl Output {
    fn new(text: String, json: Value) -> Self {
        Self {
            text,
            json,
            exit: 0,
            warning: None,
            raw: false,
        }
    }
}

pub struct Ctx<'a> {
    pub paint: Paint,
    /// The caller wants JSON, and so an answer in bounded time.
    pub json: bool,
    pub cancel: &'a AtomicBool,
    pub progress: &'a Progress,
}

type Outcome = Result<Output, Failure>;

pub fn run(cmd: &Cmd, ctx: &Ctx) -> Outcome {
    match cmd {
        Cmd::Report => report(ctx),
        Cmd::Doctor { all } => doctor_cmd(*all, ctx),
        Cmd::Status { no_record } => status(*no_record, ctx),
        Cmd::Scan {
            path,
            top,
            files,
            depth,
            by,
            timeout,
        } => {
            let opts = scan::Options {
                top: *top,
                files: *files,
                depth: *depth as usize,
                by: *by,
                deadline: scan::deadline(timeout.unwrap_or(if ctx.json { 60 } else { 0 })),
                ..Default::default()
            };
            scan_cmd(path.as_deref(), opts, ctx)
        }
        Cmd::Writers { path, sample, top } => writers(path.as_deref(), *sample, *top, ctx),
        Cmd::Prune { apply: false, .. } => Ok(prune_list(&crate::prune::candidates(ctx.cancel))),
        Cmd::Prune { apply: true, .. } => Err(Failure::usage("deleting needs confirmation")),
        Cmd::PurgeQuarantine {
            older_than,
            apply: false,
            ..
        } => {
            let secs = crate::when::parse_span(older_than)
                .map_err(|e| Failure::usage(format!("{e:#}")))?;
            Ok(purge_plan(Duration::from_secs(secs)))
        }
        Cmd::PurgeQuarantine { apply: true, .. } => {
            Err(Failure::usage("purging needs confirmation"))
        }
        Cmd::History { since, last } => history(since, *last),
        Cmd::Sys { procs, by } => sys(*procs, *by),
        // Off Linux there is nothing to read these from.
        Cmd::Io | Cmd::Smart if cfg!(not(target_os = "linux")) => {
            Err(Failure::unavailable("this command only works on Linux"))
        }
        Cmd::Io => Ok(io_cmd(ctx)),
        Cmd::Smart => {
            let infos = smart::all();
            Ok(Output::new(smart::text(&infos), to_json(&infos)))
        }
        Cmd::Net => {
            let r = crate::net::report();
            Ok(Output::new(
                crate::net::text(&r),
                with(&r, json!({ "schema_version": SCHEMA })),
            ))
        }
        Cmd::Guide => Ok(Output::new(
            GUIDE.into(),
            json!({ "schema_version": SCHEMA, "guide": GUIDE }),
        )),
        Cmd::Watch { .. } | Cmd::Mcp { .. } | Cmd::Completions { .. } | Cmd::Restore { .. } => {
            Err(Failure::usage("this command only works from a shell"))
        }
    }
}

pub const GUIDE: &str = include_str!("../skills/nodewatch/SKILL.md");

fn to_json(v: &impl Serialize) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Add fields to the object form of `v`.
fn with(v: &impl Serialize, extra: Value) -> Value {
    let mut v = to_json(v);
    if let (Some(o), Value::Object(extra)) = (v.as_object_mut(), extra) {
        o.extend(extra);
    }
    v
}

// ---- report ----------------------------------------------------------------

fn drive_json(st: &Stats, all: &[Stats]) -> Value {
    json!({
        "mountpoint": st.mount.mountpoint,
        "also_mounted_at": disk::aliases(all, &st.mount.mountpoint),
        "size_bytes": st.size,
        "used_bytes": st.used,
        "free_bytes": st.avail,
        "used_pct": st.used_pct(),
        "inodes_pct": st.inode_pct().map(round1),
    })
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

/// One measurement pass shared by `report` and `doctor`: readings,
/// baselines, live samples, io rates and checks. `warning` carries
/// history-read failures instead of silently defaulting.
struct Gathered {
    disks: Result<disk::Readings, String>,
    sys: Result<SystemInfo, String>,
    now: system::Activity,
    checks: Vec<Check>,
    net: crate::net::NetReport,
    io_ok: bool,
    warning: Option<String>,
}

fn gather(ctx: &Ctx) -> Gathered {
    let disks = disk::readings().map_err(|e| format!("{e:#}"));
    let sys = SystemInfo::load_all().map_err(|e| format!("{e:#}"));
    let now = system::activity(5, system::ProcSort::Cpu);
    let (history, warning) = match crate::state::load() {
        Ok(h) => (h, None),
        Err(e) => (
            Vec::new(),
            Some(format!("history could not be read: {e:#}")),
        ),
    };
    let baselines = crate::state::baselines(&history, 7 * 86_400);
    let net = crate::net::report();
    // No history needed: take live samples when either baseline is
    // missing, so a half-populated history still benefits.
    let live = if baselines.load1.is_none() || baselines.cpu_pct.is_none() {
        crate::live::collect(3, std::time::Duration::from_secs(1), ctx.cancel)
    } else {
        Vec::new()
    };
    let (io, io_ok) = match crate::io::sample_rates(Duration::from_secs(1), ctx.cancel) {
        Ok(r) => (r, true),
        Err(_) => (Vec::new(), false),
    };
    let checks = doctor::check_with_live(
        &doctor::Thresholds::default(),
        &disks,
        &sys,
        &smart::all(),
        &net,
        &doctor::Extra {
            baselines: Some(&baselines),
            live: if live.is_empty() { None } else { Some(&live) },
            io: &io,
            io_ok,
        },
    );
    Gathered {
        disks,
        sys,
        now,
        checks,
        net,
        io_ok,
        warning,
    }
}

fn report(ctx: &Ctx) -> Outcome {
    let g = gather(ctx);
    let disks = &g.disks;
    let sys = &g.sys;
    let now = &g.now;
    let net = &g.net;
    let checks = &g.checks;
    let by = |want: &dyn Fn(&Check) -> bool| -> Vec<&Check> {
        checks.iter().filter(|c| want(c)).collect()
    };
    let problems = by(&|c| c.is_problem());
    let unknown = by(&|c| c.severity == Severity::Unknown);

    let mut text = String::new();
    let p = ctx.paint;
    if let Ok(s) = &sys {
        let up = system::fmt_uptime(s.uptime_secs);
        let _ = writeln!(text, "{}   up {up}", p.bold(&clean(&s.hostname)));
    }
    let _ = writeln!(text, "{}", summary_line(checks, p));
    for c in &problems {
        let _ = writeln!(text, "  {}", check_line(c, p));
    }
    let _ = writeln!(text);
    if let Ok(s) = &sys {
        let _ = write!(
            text,
            "Memory  {} of {} used",
            human(s.mem.total.saturating_sub(s.mem.available)),
            human(s.mem.total)
        );
        if s.swap.total > 0 {
            let _ = write!(
                text,
                "     Swap  {} of {} used",
                human(s.swap.used),
                human(s.swap.total)
            );
        }
        if let Some(c) = now.cpu_pct {
            let _ = write!(text, "     CPU  {c:.0}%");
        }
        let _ = writeln!(text, "\n");
    }
    let _ = writeln!(text, "What to do:      nodewatch doctor");
    let _ = writeln!(text, "All commands:    nodewatch --help");

    let ts = state::now_unix();
    let json = json!({
                "schema_version": SCHEMA,
                "time": when::rfc3339(ts),
                "overall": doctor::overall(checks),
                "problems": problems,
                "not_checked": unknown,
                "checks_ok": doctor::count(checks, Severity::Ok),
                "io_ok": g.io_ok,
                "host": sys.as_ref().ok().map(|s| json!({
                    "hostname": s.hostname,
                    "os": s.os,
                    "kernel": s.kernel,
                    "uptime_secs": s.uptime_secs,
                })),
                "cpu": sys.as_ref().ok().map(|s| json!({
                    "threads": s.cpu.threads,
                    "usage_now_pct": now.cpu_pct.map(round1),
                    "load_1_5_15_min": cfg!(unix).then_some(s.load),
                })),
                "memory": sys.as_ref().ok().map(|s| json!({
                    "total_bytes": s.mem.total,
                    "available_bytes": s.mem.available,
                    "swap_total_bytes": s.swap.total,
                    "swap_used_bytes": s.swap.used,
                })),
            "drives": match &g.disks {
                Ok(r) => Some(r.mounts.iter().filter(|s| s.alias_of.is_none()).map(|s| drive_json(s, &r.mounts)).collect::<Vec<_>>()),
                Err(_) => None,
            },
            "drives_error": g.disks.as_ref().err().map(|e| e.as_str()),
        "busiest_processes": procs_json(&now.procs, false),
        // Summary only: the full listener table lives in `nodewatch net`.
        "network": {
            "listeners": net.listeners.len(),
            "failed_units": net.failed_units,
            "containers_up": net.containers.iter().filter(|c| c.status.starts_with("Up")).count(),
            "containers_total": net.containers.len(),
        },
    });
    let mut out = Output::new(text, json);
    out.warning = g.warning;
    // Carry machine readings so baselines can be built over time.
    let machine = state::MachineReading {
        load1: sys
            .as_ref()
            .ok()
            .and_then(|s| cfg!(unix).then_some(s.load[0])),
        cpu_pct: now.cpu_pct,
        mem_used_pct: sys.as_ref().ok().and_then(|s| {
            (s.mem.total > 0).then(|| {
                100.0 * s.mem.total.saturating_sub(s.mem.available) as f64 / s.mem.total as f64
            })
        }),
        temps: sys
            .as_ref()
            .ok()
            .map(|s| s.temps.clone())
            .unwrap_or_default(),
        top_procs: now.procs.iter().take(5).map(|p| p.name.clone()).collect(),
        listeners: Some(net.listeners.len()),
    };
    if let Ok(r) = disks {
        out.warning = match (
            out.warning.take(),
            not_saved(state::record_if_due_with(&r.mounts, &machine)),
        ) {
            (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
            (a, b) => a.or(b),
        };
    }
    Ok(out)
}

fn not_saved(r: anyhow::Result<()>) -> Option<String> {
    r.err()
        .map(|e| format!("no snapshot saved for `history`: {e:#}"))
}

// ---- doctor ----------------------------------------------------------------

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn summary_line(checks: &[Check], p: Paint) -> String {
    let crit = doctor::count(checks, Severity::Crit);
    let warn = doctor::count(checks, Severity::Warn);
    let unknown = doctor::count(checks, Severity::Unknown);
    let mut parts = Vec::new();
    if crit > 0 {
        parts.push(p.severity(Severity::Crit, &format!("{crit} critical")));
    }
    if warn > 0 {
        let s = plural(warn, "warning", "warnings");
        parts.push(p.severity(Severity::Warn, &s));
    }
    if parts.is_empty() {
        parts.push(p.severity(Severity::Ok, "No problems found"));
    }
    parts.push(format!("{} ok", doctor::count(checks, Severity::Ok)));
    if unknown > 0 {
        parts.push(format!("{unknown} not checked"));
    }
    parts.join(", ")
}

fn check_line(c: &Check, p: Paint) -> String {
    format!(
        "{}  {:<21} {}",
        p.severity(c.severity, &format!("{:<4}", c.severity.tag())),
        clean(&c.name),
        clean(&c.detail)
    )
}

fn doctor_cmd(all: bool, ctx: &Ctx) -> Outcome {
    let g = gather(ctx);
    let checks = g.checks;
    let p = ctx.paint;
    let mut text = summary_line(&checks, p) + "\n";
    for c in checks.iter().filter(|c| c.severity != Severity::Ok) {
        let _ = writeln!(text, "\n{}", check_line(c, p));
        for n in &c.next {
            let _ = writeln!(text, "      -> {:<36} {}", clean(&n.command), n.why);
        }
        if let Some(a) = c.advice {
            let _ = writeln!(text, "      -> {a}");
        }
    }
    let ok: Vec<&Check> = checks
        .iter()
        .filter(|c| c.severity == Severity::Ok)
        .collect();
    if all && !ok.is_empty() {
        let _ = writeln!(text);
        for c in ok {
            let _ = writeln!(text, "{}", check_line(c, p));
        }
    } else if !all && !ok.is_empty() {
        let _ = writeln!(
            text,
            "\n{}",
            p.dim("Checks that passed: nodewatch doctor --all")
        );
    }
    Ok(Output {
        exit: doctor::exit_code(&checks),
        warning: g.warning,
        ..Output::new(text, to_json(&checks))
    })
}

// ---- status ----------------------------------------------------------------

fn status(no_record: bool, ctx: &Ctx) -> Outcome {
    let disk::Readings {
        mounts: stats,
        failed,
    } = disk::readings()?;
    let mut text = format!("{}\n", ctx.paint.bold(&render::gauge_header()));
    for st in stats.iter().filter(|s| s.alias_of.is_none()) {
        let line = clean(&render::gauge_line(st));
        let line = match render::fullness(st) {
            Severity::Ok => line,
            sev => ctx.paint.severity(sev, &line),
        };
        let _ = writeln!(text, "{line}");
        for a in disk::aliases(&stats, &st.mount.mountpoint) {
            let _ = writeln!(text, "  (also mounted at {})", clean(a));
        }
    }
    let json = stats
        .iter()
        .map(|s| {
            with(
                s,
                json!({
                    "used_pct": s.used_pct(),
                    "inodes_pct": s.inode_pct().map(round1),
                }),
            )
        })
        .collect();
    let mut out = Output::new(text, json);
    if !no_record {
        // Carry machine readings so baselines accumulate from `status`
        // runs too, not only from `report`.
        let machine = match SystemInfo::load_all() {
            Ok(s) => state::MachineReading {
                load1: cfg!(unix).then_some(s.load[0]),
                cpu_pct: None,
                mem_used_pct: Some(s.mem_used_pct()),
                temps: s.temps,
                top_procs: Vec::new(),
                ..Default::default()
            },
            Err(e) => {
                out.warning = Some(format!("machine readings not recorded: {e:#}"));
                state::MachineReading::default()
            }
        };
        out.warning = match (
            out.warning.take(),
            not_saved(state::append_snapshot(&state::Snapshot::with_machine(
                &stats, &machine,
            ))),
        ) {
            (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
            (a, b) => a.or(b),
        };
    }
    if !failed.is_empty() {
        // The JSON is an array of drives that were read, so this goes beside it.
        let list: Vec<String> = failed
            .iter()
            .map(|(m, why)| format!("{} ({why})", clean(m)))
            .collect();
        let w = format!("mounted, but could not be read: {}", list.join(", "));
        out.warning = Some(match out.warning {
            Some(first) => format!("{first}\n{w}"),
            None => w,
        });
    }
    Ok(out)
}

// ---- scan ------------------------------------------------------------------

fn scan_cmd(path: Option<&str>, opts: scan::Options, ctx: &Ctx) -> Outcome {
    let mut failed: Vec<(String, Failure)> = Vec::new();
    let roots: Vec<String> = match path {
        Some(p) => vec![p.to_string()],
        None => {
            let r = disk::readings()?;
            for (mount, why) in r.failed {
                let f = Failure::failed(format!("{mount}: {why}"));
                failed.push((mount, f));
            }
            r.mounts
                .into_iter()
                .filter(|s| s.alias_of.is_none())
                .map(|s| s.mount.mountpoint)
                .collect()
        }
    };
    let mut text = String::new();
    let mut scans = Vec::new();
    for (i, root) in roots.iter().enumerate() {
        // Share what is left of the time between the drives still to do.
        let mut opts = opts.clone();
        if let Some(d) = opts.deadline {
            let now = std::time::Instant::now();
            let left = d.saturating_duration_since(now);
            opts.deadline = Some(now + left / (roots.len() - i) as u32);
        }
        let r = match scan::run(root, &opts, ctx.cancel, ctx.progress) {
            Ok(r) => r,
            Err(e) => {
                // Only "is not a folder" is a usage error; other
                // failures keep their real exit code.
                let msg = format!("{e:#}");
                let f = if msg.contains("is not a folder") {
                    Failure::usage(msg)
                } else {
                    Failure::from(e)
                };
                let f = if f.code == "not_found" {
                    f.hint("`nodewatch status` lists the drives")
                } else {
                    f
                };
                failed.push((root.clone(), f));
                continue;
            }
        };
        if !scans.is_empty() {
            text.push('\n');
        }
        scan_text(&r, &opts, ctx.paint, &mut text);
        scans.push(r);
    }
    // One bad drive must not cost the answer about the others.
    if scans.is_empty() && !failed.is_empty() {
        return Err(failed.remove(0).1);
    }
    for (_, f) in &failed {
        let _ = writeln!(text, "\nNot scanned: {}", clean(&f.message));
    }
    let failed: Vec<Value> = failed
        .iter()
        .map(|(root, f)| json!({ "root": root, "error": f }))
        .collect();
    let json = json!({ "schema_version": SCHEMA, "scans": scans, "failed": failed });
    Ok(Output::new(text, json))
}

fn scan_text(r: &scan::Report, opts: &scan::Options, p: Paint, out: &mut String) {
    let by_files = opts.by == scan::By::Files;
    let partial = if r.complete { "" } else { " at least" };
    let _ = writeln!(
        out,
        "{}  {partial}{}{}, {} files and folders",
        p.bold(&clean(&r.root)),
        if r.complete { "" } else { " " },
        human(r.counted_bytes),
        r.entries
    );
    let row = |out: &mut String, complete: bool, bytes: u64, entries: Option<u64>, path: &str| {
        let more = if complete { ' ' } else { '>' };
        let count = match entries {
            Some(n) if by_files => format!("{n:>10} files  "),
            _ => String::new(),
        };
        let _ = writeln!(out, "  {more}{:>9}  {count}{}", human(bytes), clean(path));
    };
    let _ = writeln!(out, "Biggest folders:");
    for d in &r.dirs {
        row(out, d.complete, d.bytes, Some(d.entries), &d.path);
    }
    if r.dirs_omitted > 0 {
        let _ = writeln!(out, "   … {} more; use --top to see them", r.dirs_omitted);
    }
    if r.root_files_entries > 0 {
        let (bytes, n) = (r.root_files_bytes, Some(r.root_files_entries));
        row(
            out,
            r.root_files_complete,
            bytes,
            n,
            "(files directly here)",
        );
    }
    if !r.files.is_empty() {
        let _ = writeln!(out, "Biggest files:");
        for f in &r.files {
            row(out, true, f.bytes, None, &f.path);
        }
    }
    if let Some(why) = r.stopped_by {
        let why = match why {
            "timeout" => "Stopped at the time limit",
            _ => "Stopped early",
        };
        let _ = writeln!(out, "{why}: sizes marked > are minimums.");
    }
    if r.unreadable.count > 0 {
        let _ = writeln!(
            out,
            "Could not read {} (such as {}); sizes marked > leave them out. sudo shows all.",
            plural(
                r.unreadable.count as usize,
                "folder or file",
                "folders or files"
            ),
            clean(r.unreadable.examples.first().map_or("?", |s| s))
        );
    }
    if let Some(used) = r.filesystem_used_bytes {
        let gap = used.saturating_sub(r.counted_bytes);
        // Small gaps are the filesystem's own bookkeeping.
        if r.stopped_by.is_none() && gap > used / 20 {
            let _ = writeln!(
                out,
                "The drive reports {} used, {} more than counted: unreadable folders, or deleted\nfiles still open (`nodewatch writers` shows those).",
                human(used),
                human(gap)
            );
        }
    }
}

// ---- writers ---------------------------------------------------------------

#[cfg(not(target_os = "linux"))]
fn writers(_: Option<&str>, _: u64, _: usize, _: &Ctx) -> Outcome {
    Err(Failure::unavailable("`writers` only works on Linux"))
}

#[cfg(target_os = "linux")]
fn writers(path: Option<&str>, sample: u64, top: usize, ctx: &Ctx) -> Outcome {
    let r = crate::writers::run(path, Duration::from_secs(sample), top, ctx.cancel)?;
    let mut text = format!(
        "Writing to {}, measured over {:.1}s\n",
        clean(r.target.as_deref().unwrap_or("any drive")),
        r.sample_secs
    );
    let rate = |w: &crate::writers::Writer| match w.write_bytes_per_sec {
        Some(b) => format!("{}/s", human(b as u64)),
        None => "unknown".into(),
    };
    let label =
        |w: &crate::writers::Writer| truncate(&clean(w.command.as_deref().unwrap_or(&w.name)), 55);
    if r.writers.is_empty() {
        text.push_str("  no process has a file open for writing there\n");
    }
    for w in &r.writers {
        let _ = writeln!(text, "{:>12}  pid {:<8} {}", rate(w), w.pid, label(w));
        if let Some(s) = w.sample_paths.first() {
            let more = match w.open_for_write {
                0 | 1 => String::new(),
                n => format!(" (+{} more)", n - 1),
            };
            let _ = writeln!(text, "{:14}{}{more}", "", render::shorten(&clean(s), 54));
        }
        if w.deleted_open_bytes > 0 {
            let _ = writeln!(
                text,
                "{:14}holds {} of deleted files; freed when it exits",
                "",
                human(w.deleted_open_bytes)
            );
        }
    }
    if r.writers_omitted > 0 {
        let _ = writeln!(
            text,
            "  … {} more; use --top to see them",
            r.writers_omitted
        );
    }
    if !r.other_active_writers.is_empty() {
        text.push_str(
            "Also writing, but no open file seen there (short bursts, another drive, or a\ncontainer that sees the folder under another path):\n",
        );
        for w in &r.other_active_writers {
            let _ = writeln!(text, "{:>12}  pid {:<8} {}", rate(w), w.pid, label(w));
        }
    }
    text.push_str("Rates are for all drives together; Linux does not split them per drive.\n");
    if r.processes_not_permitted > 0 {
        let _ = writeln!(
            text,
            "{} processes of other users could not be checked; sudo includes them.",
            r.processes_not_permitted
        );
    }
    let json = with(
        &r,
        json!({
            "schema_version": SCHEMA,
            "rates_cover": "all drives together, per process",
        }),
    );
    Ok(Output::new(text, json))
}

// ---- prune -----------------------------------------------------------------

/// What pruning would delete, as text. Also shown before asking.
pub fn prune_table(cands: &[Candidate]) -> String {
    let mut out = String::new();
    for c in cands {
        let size = match c.bytes {
            None => "unknown".into(),
            Some(0) => "empty".into(),
            Some(b) => human(b),
        };
        let _ = writeln!(
            out,
            "{size:>10}  {:<20} {}",
            clean(&c.id),
            clean(&c.description)
        );
    }
    let tmp = |c: &&Candidate| c.id.starts_with("tmp:");
    let (temps, all) = (cands.iter().filter(tmp).count(), cands.len());
    if temps < all {
        out.push_str("Caches are rebuilt when needed; the next builds are slower.\n");
    }
    if temps > 0 {
        out.push_str(
            "Temporary files are gone for good; nothing changed in them for over a day.\n",
        );
    }
    out
}

/// Quarantined items, oldest first, with their ages. Shared by
/// `prune --list` and the MCP `list_quarantine` tool.
pub fn quarantine_listing() -> Output {
    let items = crate::prune::quarantine_items();
    let now = crate::state::now_unix();
    let mut text = String::new();
    if items.is_empty() {
        text.push_str("Quarantine is empty.\n");
    } else {
        for i in &items {
            let age = i
                .quarantined_at
                .map(|ts| crate::when::span((now - ts).max(0) as u64))
                .unwrap_or_else(|| "unknown age".into());
            let size = i.bytes.map(disk::human).unwrap_or_else(|| "unknown".into());
            let _ = writeln!(text, "  {size:>10}  {age:>6}  {}", clean(&i.name));
        }
    }
    Output::new(
        text,
        json!({ "schema_version": SCHEMA, "quarantined": items }),
    )
}

/// Dry-run for a purge: the items that would be deleted, oldest
/// first, with their ages and sizes. Deletes nothing.
pub fn purge_plan(max_age: Duration) -> Output {
    let items = crate::prune::quarantine_items();
    let planned = crate::prune::purge_plan(&items, max_age);
    let total: u64 = planned.iter().filter_map(|i| i.bytes).sum();
    let mut text = String::new();
    if planned.is_empty() {
        text.push_str("Nothing to purge.\n");
    } else {
        let _ = writeln!(
            text,
            "Would permanently delete {} quarantined item(s) older than {}:",
            planned.len(),
            crate::when::span(max_age.as_secs())
        );
        for i in &planned {
            let age = i
                .quarantined_at
                .map(|ts| crate::when::span((crate::state::now_unix() - ts).max(0) as u64))
                .unwrap_or_else(|| "unknown age".into());
            let size = i.bytes.map(disk::human).unwrap_or_else(|| "unknown".into());
            let _ = writeln!(text, "  {size:>10}  {age:>6}  {}", clean(&i.name));
        }
        let _ = writeln!(
            text,
            "\nTotal about {}. Nothing deleted yet.",
            disk::human(total)
        );
    }
    Output::new(
        text,
        json!({
            "schema_version": SCHEMA,
            "planned": planned,
            "total_bytes": total,
            "note": "nothing was deleted",
        }),
    )
}

fn prune_list(cands: &[Candidate]) -> Output {
    let known: u64 = cands.iter().filter_map(|c| c.bytes).sum();
    let json = json!({
        "schema_version": SCHEMA,
        "candidates": cands,
        "known_bytes": known,
        "note": "nothing was deleted",
    });
    if cands.is_empty() {
        return Output::new("Nothing to delete.\n".into(), json);
    }
    let mut text = String::from("Can be deleted:\n");
    text.push_str(&prune_table(cands));
    // One readings pass for the whole table, not one per drive.
    let readings = disk::readings().ok();
    if let Some(r) = &readings {
        for st in r.mounts.iter().filter(|s| s.alias_of.is_none()) {
            let bytes: u64 = cands
                .iter()
                .filter(|c| c.mountpoint.as_ref() == Some(&st.mount.mountpoint))
                .filter_map(|c| c.bytes)
                .sum();
            if bytes > 0 {
                let after = Stats {
                    used: st.used.saturating_sub(bytes),
                    avail: st.avail + bytes,
                    ..st.clone()
                };
                let _ = writeln!(
                    text,
                    "\nWould free about {} on {}: from {:.0}% to about {:.0}% full.",
                    human(bytes),
                    clean(&st.mount.mountpoint),
                    st.used_pct(),
                    after.used_pct()
                );
            }
        }
    }
    text.push_str(
        "\nNothing deleted. To delete everything listed: nodewatch prune --apply\n\
         To delete one item:                          nodewatch prune --apply --id ID\n",
    );
    Output::new(text, json)
}

pub fn prune_applied(a: &Applied) -> Output {
    let mut text = String::new();
    for r in &a.results {
        let id = clean(&r.id);
        let note = r.message.as_deref().map(clean);
        let _ = match (r.deleted, note) {
            (true, None) => writeln!(text, "  deleted      {id}"),
            (true, Some(n)) => writeln!(text, "  deleted      {id} ({n})"),
            (false, n) if r.partly_deleted => {
                writeln!(text, "  PARTLY gone  {id}: {}", n.unwrap_or_default())
            }
            (false, n) => writeln!(text, "  NOT deleted  {id}: {}", n.unwrap_or_default()),
        };
    }
    for d in &a.drives {
        let _ = writeln!(
            text,
            "{}: {} free before, {} free now",
            clean(&d.mountpoint),
            human(d.free_bytes_before),
            human(d.free_bytes_after)
        );
    }
    Output {
        exit: if a.all_deleted() { 0 } else { 70 },
        warning: a
            .log_error
            .as_ref()
            .map(|e| format!("this deletion was not logged: {e}")),
        ..Output::new(text, with(a, json!({ "schema_version": SCHEMA })))
    }
}

// ---- history ---------------------------------------------------------------

fn history(since: &str, last: Option<usize>) -> Outcome {
    if last == Some(0) {
        return Err(Failure::usage("--last needs at least 1"));
    }
    let snaps = state::load()?;
    if let Some(n) = last {
        let shown = &snaps[snaps.len().saturating_sub(n)..];
        let mut text = String::new();
        for s in shown.iter().rev() {
            let drives: Vec<String> = s
                .mounts
                .iter()
                .map(|m| format!("{} {}", clean(&m.mountpoint), human(m.used)))
                .collect();
            let _ = writeln!(text, "{:<13} {}", when::local(s.ts), drives.join("  "));
        }
        let json = json!({
            "schema_version": SCHEMA,
            "snapshots": shown
                .iter()
                .map(|s| with(s, json!({ "time": when::rfc3339(s.ts) })))
                .collect::<Vec<_>>(),
            "snapshots_available": snaps.len(),
        });
        if snaps.is_empty() {
            text = NO_HISTORY.into();
        }
        return Ok(Output::new(text, json));
    }

    let secs = when::parse_span(since).map_err(|e| Failure::usage(format!("{e:#}")))?;
    // One readings pass for both the comparison and the unread check.
    let readings = disk::readings()?;
    let stats: Vec<Stats> = readings
        .mounts
        .iter()
        .filter(|s| s.alias_of.is_none())
        .cloned()
        .collect();
    let now = state::now_unix();
    // From now on there will be something to compare with.
    let saved = not_saved(state::record_if_due(&stats));
    let Some(base) = state::baseline(&snaps, secs as i64, now) else {
        let reason = match snaps.is_empty() {
            true => FIRST_SNAPSHOT,
            false => "The saved snapshots are dated in the future, so the clock was wrong and growth is not known.\n",
        };
        let json = json!({
            "schema_version": SCHEMA,
            "requested_secs": secs,
            "baseline": null,
            "reason": reason.trim(),
            "changes": [],
        });
        return Ok(Output {
            warning: saved,
            ..Output::new(reason.into(), json)
        });
    };
    let age = now.saturating_sub(base.ts).max(0) as u64;
    // Say so if the nearest snapshot is not really from the time asked about.
    let close = age.abs_diff(secs) <= secs / 4;
    let changes = state::growth(base, &stats, now);
    // Least-squares forecast over every snapshot, not just the baseline.
    let forecasts = state::forecast(&snaps, &stats, now);

    let mut text = format!(
        "Change since {} ({} ago)\n",
        when::local(base.ts),
        when::span(age)
    );
    let mut same = 0;
    for c in &changes {
        let mount = clean(&c.mountpoint);
        match c.used_delta_bytes {
            None => {
                let _ = writeln!(text, "  {mount:<24} {}", c.note.unwrap_or("unknown"));
            }
            Some(0) => same += 1,
            Some(d) => {
                let full = match c.days_until_full {
                    Some(days) if days < 1.0 => "   full within a day at this rate".into(),
                    Some(days) if days < 60.0 => {
                        format!("   full in about {days:.0} days at this rate")
                    }
                    _ => String::new(),
                };
                let _ = writeln!(text, "  {mount:<24} {:>10}{full}", fmt_signed_delta(d));
            }
        }
    }
    if !forecasts.is_empty() {
        let _ = writeln!(text);
        let _ = writeln!(
            text,
            "Forecast (least-squares over {} snapshots):",
            snaps.len()
        );
        for f in &forecasts {
            let _ = writeln!(
                text,
                "  {:<24} {:.1} GiB/day, r² {:.2} — full in ~{:.0} days",
                clean(&f.mountpoint),
                f.bytes_per_day / (1024.0 * 1024.0 * 1024.0),
                f.r_squared,
                f.days_until_full.unwrap_or(0.0)
            );
        }
    }
    // Second mounts are in snapshots too, so compare with every mount.
    let (unread, missing): (Vec<_>, Vec<_>) = state::missing(base, &readings.mounts)
        .into_iter()
        .partition(|m| readings.failed.iter().any(|(f, _)| f == m));
    for m in &unread {
        let _ = writeln!(text, "  {:<24} mounted, but could not be read", clean(m));
    }
    for m in &missing {
        let _ = writeln!(text, "  {:<24} was mounted then, but is not now", clean(m));
    }
    if same > 0 {
        let _ = writeln!(text, "  {}: no change", plural(same, "drive", "drives"));
    }
    if !close {
        let _ = writeln!(
            text,
            "There is no snapshot from {} ago; this is the nearest one.",
            when::span(secs)
        );
    }
    let json = json!({
        "schema_version": SCHEMA,
        "requested_secs": secs,
        "baseline": {
            "time": when::rfc3339(base.ts),
            "age_secs": age,
            "matches_request": close,
        },
        "changes": changes,
        "forecasts": forecasts,
        "not_mounted_now": missing,
        "could_not_be_read": unread,
        "snapshots_available": snaps.len(),
    });
    Ok(Output {
        warning: saved,
        ..Output::new(text, json)
    })
}

const FIRST_SNAPSHOT: &str = "Growth is not known yet: there was no earlier snapshot to compare with. One is saved now, so ask again later.\n";
const NO_HISTORY: &str =
    "No snapshots yet, so growth is not known. `nodewatch status` saves one each time it runs.\n";

// ---- sys -------------------------------------------------------------------

fn procs_json(procs: &[system::ProcStat], commands: bool) -> Vec<Value> {
    procs
        .iter()
        .map(|p| {
            let mut v = with(p, json!({ "rss_bytes": p.rss_kb * 1024 }));
            v["cpu_pct"] = json!(round1(p.cpu_pct));
            v["mem_pct"] = json!(round1(p.mem_pct));
            if commands {
                v["command"] =
                    json!(system::command_line(p.pid).map(|c| truncate(&c, system::MAX_COMMAND)));
            }
            v
        })
        .collect()
}

fn proc_header() -> String {
    format!(
        "{:>8} {:>7} {:>6} {:>9}  NAME",
        "PID", "CPU", "MEM", "MEMORY"
    )
}

fn proc_line(p: &system::ProcStat) -> String {
    format!(
        "{:>8} {:>6.1}% {:>5.1}% {:>9}  {}",
        p.pid,
        p.cpu_pct,
        p.mem_pct,
        human(p.rss_kb * 1024),
        clean(&p.name)
    )
}

/// The machine without its processes; also the TUI's System tab.
fn sys_text(s: &SystemInfo, cpu_now: Option<f64>, ios: &[system::IoStat]) -> String {
    let mut t = format!(
        "{}   {}   kernel {}   up {}\n",
        clean(&s.hostname),
        clean(&s.os),
        clean(&s.kernel),
        system::fmt_uptime(s.uptime_secs)
    );
    let _ = writeln!(
        t,
        "CPU     {}, {} cores, {} threads",
        clean(&s.cpu.model),
        s.cpu.cores,
        s.cpu.threads
    );
    if let Some(c) = cpu_now {
        let _ = writeln!(t, "        {c:.0}% busy now");
    }
    if cfg!(unix) {
        let _ = writeln!(
            t,
            "Load    {:.1}  {:.1}  {:.1}   (1, 5 and 15 minutes; {} is fully busy)",
            s.load[0], s.load[1], s.load[2], s.cpu.threads
        );
    } else {
        let _ = writeln!(t, "Load    not measured on this system");
    }
    let _ = writeln!(
        t,
        "Memory  {} available of {}   ({} file cache)",
        human(s.mem.available),
        human(s.mem.total),
        human(s.mem.cached)
    );
    if s.swap.total > 0 {
        let _ = writeln!(
            t,
            "Swap    {} used of {}",
            human(s.swap.used),
            human(s.swap.total)
        );
    }
    if !s.temps.is_empty() {
        let temps: Vec<String> = s
            .temps
            .iter()
            .map(|(z, c)| format!("{} {c:.0}°C", clean(&system::sensor_label(&clean(z)))))
            .collect();
        let _ = writeln!(t, "Temp    {}", temps.join("   "));
    }
    if !s.devices.is_empty() {
        let _ = writeln!(t, "Drives");
    }
    for d in &s.devices {
        let temp = d.temp_c.map_or(String::new(), |c| format!("  {c:.0}°C"));
        let _ = writeln!(
            t,
            "  {:<9} {:>9}  {:<5} {}{temp}",
            clean(&d.name),
            human(d.size_bytes),
            clean(&d.kind),
            clean(&d.model)
        );
        if let Some(io) = ios.iter().find(|i| i.device == d.name) {
            let _ = writeln!(
                t,
                "  {:9} {:>9} read, {} written since start-up",
                "",
                human(io.read_bytes),
                human(io.write_bytes)
            );
        }
    }
    t
}

fn sys(procs: usize, by: system::ProcSort) -> Outcome {
    let now = system::activity(procs, by);
    let info = SystemInfo::load_all()?;
    let ios = system::disk_io();
    let mut text = sys_text(&info, now.cpu_pct, &ios);
    let _ = writeln!(text, "Busiest processes (100% CPU = one core)");
    let _ = writeln!(text, "{}", proc_header());
    for p in &now.procs {
        let _ = writeln!(text, "{}", proc_line(p));
    }
    let mut json = with(
        &info,
        json!({
            "schema_version": SCHEMA,
            "processes": procs_json(&now.procs, true),
            "disk_io": ios,
            "temperatures": info
                .temps
                .iter()
                .map(|(z, c)| json!({
                    "sensor": z,
                    "measures": system::sensor_label(z),
                    "celsius": c,
                }))
                .collect::<Vec<_>>(),
        }),
    );
    // `usage_pct` is the average since start-up; this is the present.
    json["cpu"]["usage_now_pct"] = json!(now.cpu_pct.map(round1));
    if info.cpu.max_mhz.is_none() {
        json["cpu"]["max_mhz"] = Value::Null;
    }
    if cfg!(not(unix)) {
        json["load"] = Value::Null;
    }
    Ok(Output::new(text, json))
}

// ---- io --------------------------------------------------------------------

fn io_cmd(ctx: &Ctx) -> Output {
    let rates = io::sample_rates(Duration::from_secs(1), ctx.cancel).unwrap_or_default();
    let mut text = String::new();
    for r in &rates {
        let _ = writeln!(
            text,
            "{:<10} {:>10}/s read {:>10}/s write   ({:.0} reads/s, {:.0} writes/s)",
            clean(&r.device),
            human((r.read_kbs * 1024.0) as u64),
            human((r.write_kbs * 1024.0) as u64),
            r.reads_per_sec,
            r.writes_per_sec
        );
    }
    if rates.is_empty() {
        text = "no drive activity could be read\n".into();
    }
    let json = rates
        .iter()
        .map(|r| {
            with(
                r,
                json!({
                    "read_bytes_per_sec": (r.read_kbs * 1024.0).round(),
                    "write_bytes_per_sec": (r.write_kbs * 1024.0).round(),
                }),
            )
        })
        .collect();
    Output::new(text, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    fn run_line(line: &str) -> Outcome {
        let cli = Cli::try_parse_from(line.split(' ')).unwrap();
        let ctx = Ctx {
            paint: Paint(false),
            json: true,
            cancel: &AtomicBool::new(false),
            progress: &Progress::default(),
        };
        run(&cli.cmd.unwrap(), &ctx)
    }

    #[test]
    fn existing_json_keeps_its_shape() {
        // Scripts rely on these being arrays with these fields.
        let has = |v: &Value, keys: &[&str]| {
            for item in v.as_array().expect("array") {
                for k in keys {
                    assert!(item.get(k).is_some(), "{k} missing in {item}");
                }
            }
        };
        let status = run_line("nodewatch status --no-record").unwrap().json;
        has(
            &status,
            &["mount", "size", "used", "avail", "inodes", "inodes_used"],
        );
        assert!(status[0]["mount"]["mountpoint"].is_string());
        has(
            &run_line("nodewatch doctor").unwrap().json,
            &["name", "severity", "detail"],
        );
        has(
            &run_line("nodewatch io").unwrap().json,
            &[
                "device",
                "read_kbs",
                "write_kbs",
                "reads_per_sec",
                "writes_per_sec",
            ],
        );
        has(
            &run_line("nodewatch smart").unwrap().json,
            &["device", "passed", "needs_root", "temperature_c", "raw"],
        );
        let sys = run_line("nodewatch sys --procs 3").unwrap().json;
        for k in [
            "hostname", "load", "cpu", "mem", "swap", "devices", "temps", "disk_io",
        ] {
            assert!(sys.get(k).is_some(), "{k}");
        }
        assert_eq!(sys["processes"].as_array().unwrap().len(), 3);
        assert!(sys["processes"][0]["rss_kb"].is_u64());

        // Golden shape: object commands carry schema_version 1 and
        // their documented top-level keys; array commands stay arrays
        // (per AGENTS.md, never wrapped in an object). Field
        // removals or shape changes break this test.
        let golden: &[(&str, &[&str])] = &[
            (
                "nodewatch report",
                &["schema_version", "time", "overall", "problems", "drives"],
            ),
            (
                "nodewatch net",
                &["schema_version", "listeners", "failed_units", "containers"],
            ),
            (
                "nodewatch scan /tmp --timeout 5",
                &["schema_version", "scans", "failed"],
            ),
            ("nodewatch writers /tmp", &["schema_version", "rates_cover"]),
            ("nodewatch history --since 1d", &["schema_version"]),
            ("nodewatch prune", &["schema_version"]),
            (
                "nodewatch sys --procs 2",
                &["schema_version", "processes", "disk_io"],
            ),
        ];
        for (line, keys) in golden {
            let j = run_line(line).unwrap().json;
            assert_eq!(j["schema_version"].as_u64(), Some(1), "{line}");
            for k in *keys {
                assert!(j.get(*k).is_some(), "{line}: missing top-level key {k}");
            }
        }
        assert!(run_line("nodewatch status --no-record")
            .unwrap()
            .json
            .is_array());
        assert!(run_line("nodewatch doctor").unwrap().json.is_array());
        assert!(run_line("nodewatch io").unwrap().json.is_array());
        assert!(run_line("nodewatch net").unwrap().json.is_object());
    }

    #[test]
    fn report_is_short_and_complete() {
        let out = run_line("nodewatch report").unwrap();
        let j = &out.json;
        assert!(["ok", "warn", "crit"].contains(&j["overall"].as_str().unwrap()));
        assert!(!j["drives"].as_array().unwrap().is_empty());
        assert_eq!(out.exit, 0, "the verdict is in `overall`");
        assert!(j.to_string().len() < 8000, "{} bytes", j.to_string().len());
    }

    #[test]
    fn missing_paths_are_not_found() {
        for line in ["nodewatch scan /nope-x", "nodewatch writers /nope-x"] {
            let f = run_line(line).err().expect(line);
            assert_eq!((f.code, f.exit), ("not_found", 66), "{line}");
        }
        let f = run_line("nodewatch history --since soon").err().unwrap();
        assert_eq!(f.exit, 64);
    }

    #[test]
    fn run_never_deletes() {
        for line in [
            "nodewatch prune --apply",
            "nodewatch prune --apply --all --yes",
        ] {
            assert!(run_line(line).is_err(), "{line}");
        }
    }

    #[test]
    fn guide_and_help_match_the_commands() {
        use clap::CommandFactory;
        let known: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        for (doc, prefix) in [(GUIDE, "nodewatch ")] {
            for part in doc.split(prefix).skip(1) {
                let word: String = part
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase())
                    .collect();
                let next = part.chars().nth(word.len());
                // Only words written as commands: followed by a space, a
                // newline or a closing backtick, and in code style.
                if word.is_empty() || !matches!(next, Some(' ' | '\n' | '`') | None) {
                    continue;
                }
                assert!(known.contains(&word), "`{prefix}{word}` is not a command");
            }
        }
        // Reverse: every real command is mentioned in the guide, so
        // agents are never pointed at a command they were not told
        // about. Shell-only commands (watch/mcp/completions) are
        // mentioned too, even though `run()` rejects them.
        for cmd in &known {
            assert!(
                GUIDE.contains(&format!("nodewatch {cmd}")),
                "guide does not mention `nodewatch {cmd}`"
            );
        }
    }
}
