mod cli;
mod commands;
mod disk;
mod doctor;
mod failure;
mod io;
mod live;
mod mcp;
mod net;
mod prune;
mod redact;
mod render;
mod scan;
mod smart;
mod state;
mod stop;
mod system;
mod tui;
mod when;
#[cfg(target_os = "linux")]
mod writers;

use clap::{CommandFactory, Parser};
use cli::{Cli, Cmd};
use commands::{Ctx, Output};
use failure::Failure;
use render::Paint;
use scan::Progress;
use std::io::{IsTerminal, Write};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if !e.use_stderr() => {
            // --help and --version
            let _ = e.print();
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            // clap stopped before it could tell us about --json.
            if std::env::args_os().any(|a| a == "--json") {
                let text = e.to_string();
                let message = text.trim_start_matches("error: ").trim();
                return fail(&Failure::usage(message), true);
            }
            let _ = e.print();
            return ExitCode::from(64);
        }
    };
    let json = cli.json;
    match run(cli) {
        Ok(out) => {
            if let Some(w) = &out.warning {
                note(&format!("nodewatch: {w}"));
            }
            // Completions are not JSON-shaped; wrapping them
            // would break shell installation and the TUI exit.
            let text = if json && !out.raw {
                to_text(&out)
            } else {
                out.text
            };
            emit(&text);
            let interrupted = stop::requested();
            ExitCode::from(if interrupted { 130 } else { out.exit })
        }
        Err(f) => fail(&f, json),
    }
}

/// Indented for people, one line for pipes; the content is the same.
fn to_text(out: &Output) -> String {
    let text = if std::io::stdout().is_terminal() {
        serde_json::to_string_pretty(&out.json)
    } else {
        serde_json::to_string(&out.json)
    };
    escape_controls(&text.unwrap_or_default()) + "\n"
}

/// JSON leaves 7F to 9F as they are, but some terminals obey them. They can
/// only be inside strings, so escaping them does not change the value.
fn escape_controls(json: &str) -> String {
    json.chars()
        .map(|c| match c {
            '\u{7f}'..='\u{9f}' => format!("\\u{:04x}", c as u32),
            c => c.to_string(),
        })
        .collect()
}

/// Print to stdout. A closed pipe (`| head`) is not an error.
fn emit(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|_| out.flush());
}

/// Print to stderr, which may be gone along with the terminal.
fn note(text: &str) {
    let _ = writeln!(std::io::stderr(), "{text}");
}

fn fail(f: &Failure, json: bool) -> ExitCode {
    if json {
        let json = serde_json::json!({ "error": f }).to_string();
        note(&escape_controls(&json));
    } else {
        note(&format!("nodewatch: {}", render::clean(&f.message)));
        if let Some(h) = &f.hint {
            note(&format!("  {h}"));
        }
    }
    ExitCode::from(f.exit)
}

fn text_only(text: String) -> Output {
    Output {
        json: serde_json::json!({ "text": text }),
        text,
        exit: 0,
        warning: None,
        raw: false,
    }
}

/// Stream one report per interval as JSON Lines (or short text lines).
/// Stops on Ctrl-C or after `count` samples (0 = until interrupted).
fn watch(
    interval: u64,
    count: usize,
    fail_on: Option<crate::cli::FailLevel>,
    json: bool,
) -> Result<Output, Failure> {
    // Interactive, unbounded, human watch on a terminal opens the
    // full-screen UI. Pipes, --json, --count and --fail-on keep the
    // streaming behaviour below.
    if !json && count == 0 && fail_on.is_none() && tui::run(Duration::from_secs(interval.max(1))) {
        let mut out = text_only(String::new());
        out.raw = true;
        out.exit = if stop::requested() { 130 } else { 0 };
        return Ok(out);
    }
    stop::on_interrupt();
    let interval = Duration::from_secs(interval.max(1));
    let mut done = 0usize;
    let mut exit = 0;
    loop {
        let ctx = Ctx {
            paint: Paint(false),
            json,
            cancel: stop::flag(),
            progress: &Progress::default(),
        };
        match commands::run(&Cmd::Report, &ctx) {
            Ok(out) => {
                if json {
                    let mut line =
                        serde_json::to_string(&out.json).unwrap_or_else(|_| "{}".to_string());
                    line = escape_controls(&line);
                    let mut stdout = std::io::stdout().lock();
                    let _ = writeln!(stdout, "{line}");
                    let _ = stdout.flush();
                } else {
                    // Text mode promises one short line per interval:
                    // the overall verdict, not the full report.
                    let overall = out
                        .json
                        .get("overall")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    let problems = out
                        .json
                        .get("problems")
                        .and_then(|v| v.as_array())
                        .map(|p| p.len())
                        .unwrap_or(0);
                    emit(&format!(
                        "overall: {overall} ({problems} problem{})\n",
                        if problems == 1 { "" } else { "s" }
                    ));
                }
                // report embeds the doctor verdict in its JSON/text;
                // re-derive the exit from the check list so --fail-on
                // behaves like `doctor` over every sample.
                if let Some(level) = fail_on {
                    exit = exit.max(worst_exit(&out, level));
                }
            }
            Err(f) => {
                // Keep streaming: one bad sample must not end the watch.
                if json {
                    let mut line = serde_json::json!({ "error": f }).to_string();
                    line = escape_controls(&line);
                    let mut stdout = std::io::stdout().lock();
                    let _ = writeln!(stdout, "{line}");
                    let _ = stdout.flush();
                } else {
                    note(&format!("nodewatch: {}", f.message));
                }
            }
        }
        done += 1;
        if count > 0 && done >= count {
            break;
        }
        if stop::requested() {
            break;
        }
        std::thread::sleep(interval);
    }
    let mut out = text_only(String::new());
    out.raw = true;
    out.exit = exit;
    Ok(out)
}

// `FailLevel` now lives in cli.rs as a clap ValueEnum.

/// Exit code for one sample under a --fail-on level: crit fails at
/// either level; warn fails only under --fail-on warn.
fn worst_exit(out: &Output, level: crate::cli::FailLevel) -> u8 {
    let overall = out.json.get("overall").and_then(|v| v.as_str());
    match (overall, level) {
        (Some("crit"), _) => 2,
        (Some("warn"), crate::cli::FailLevel::Warn) => 1,
        _ => 0,
    }
}

fn run(cli: Cli) -> Result<Output, Failure> {
    match cli.cmd.unwrap_or(Cmd::Report) {
        Cmd::Mcp { allow_prune } => {
            if std::io::stdin().is_terminal() {
                eprintln!("nodewatch: waiting for an MCP client on stdin; Ctrl-C to stop.");
                eprintln!("  To set one up, see: nodewatch mcp --help");
            }
            stop::on_terminate_unless_critical();
            mcp::serve(std::io::stdin().lock(), std::io::stdout(), allow_prune);
            // Not by returning: a reply nobody reads may still hold stdout.
            std::process::exit(0)
        }
        Cmd::Completions { shell } => {
            let mut buf = Vec::new();
            clap_complete::generate(shell, &mut Cli::command(), "nodewatch", &mut buf);
            let text = String::from_utf8_lossy(&buf).into_owned();
            // Never JSON-wrapped: the caller installs these bytes.
            Ok(Output {
                text,
                json: serde_json::json!({ "text": "" }),
                exit: 0,
                warning: None,
                raw: true,
            })
        }
        Cmd::Watch {
            interval,
            count,
            fail_on,
        } => watch(interval, count, fail_on, cli.json),
        // List first: `--apply --list` must list, never delete.
        Cmd::Prune { list: true, .. } => Ok(commands::quarantine_listing()),
        Cmd::Prune {
            apply: true,
            ids,
            all,
            yes,
            quarantine,
            ..
        } => prune(&ids, all, yes, quarantine, cli.json),
        Cmd::PurgeQuarantine {
            older_than,
            apply: true,
            yes,
        } => purge_quarantine(&older_than, yes, cli.json),
        Cmd::PurgeQuarantine { older_than, .. } => {
            let ctx = Ctx {
                paint: Paint::for_stdout(),
                json: cli.json,
                cancel: stop::flag(),
                progress: &Progress::default(),
            };
            commands::run(
                &Cmd::PurgeQuarantine {
                    older_than,
                    apply: false,
                    yes: false,
                },
                &ctx,
            )
        }
        Cmd::Restore { name } => {
            let dest = state::restore(&name).map_err(|e| {
                let msg = format!("{e:#}");
                if msg.contains("bad quarantine name") || msg.contains("no original name") {
                    Failure::usage(msg)
                } else if msg.contains("no quarantined item") {
                    Failure::not_found(msg)
                } else {
                    Failure::failed(msg)
                }
            })?;
            let _ = state::append_prune(&serde_json::json!({
                "time": when::rfc3339(state::now_unix()),
                "caller": "cli",
                "event": "restored",
                "item": { "name": name, "to": dest.to_string_lossy() },
            }));
            Ok(Output {
                text: format!("Restored to {}\n", dest.display()),
                json: serde_json::json!({
                    "schema_version": commands::SCHEMA,
                    "restored": dest.to_string_lossy(),
                }),
                exit: 0,
                warning: None,
                raw: false,
            })
        }
        cmd => {
            let scanning = matches!(cmd, Cmd::Scan { .. });
            // Install once for every long-running command, not only scans.
            stop::on_interrupt();
            let progress = Progress::default();
            let ctx = Ctx {
                paint: Paint::for_stdout(),
                json: cli.json,
                cancel: stop::flag(),
                progress: &progress,
            };
            if !scanning || cli.json || !std::io::stderr().is_terminal() {
                return commands::run(&cmd, &ctx);
            }
            with_progress(&progress, || commands::run(&cmd, &ctx))
        }
    }
}

/// Keep one status line up to date on stderr while `work` runs.
fn with_progress<T>(progress: &Progress, work: impl FnOnce() -> T) -> T {
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let started = Instant::now();
            let mut shown = false;
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                // Quick scans need no progress line.
                if started.elapsed() < Duration::from_millis(500) {
                    continue;
                }
                shown = true;
                eprint!(
                    "\r\x1b[KScanning: {} files, {}, {}s  (Ctrl-C shows what was found)",
                    progress.entries.load(Ordering::Relaxed),
                    disk::human(progress.bytes.load(Ordering::Relaxed)),
                    started.elapsed().as_secs()
                );
            }
            if shown {
                eprint!("\r\x1b[K");
            }
        });
        // Set even if `work` panics, or the scope would wait forever.
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _done = Done(&done);
        work()
    })
}

/// `purge-quarantine --apply`: ask to type `purge`, then delete.
/// Re-plans just before deleting, so a changed item is never purged.
fn purge_quarantine(older_than: &str, yes: bool, json: bool) -> Result<Output, Failure> {
    let secs = when::parse_span(older_than).map_err(|e| Failure::usage(format!("{e:#}")))?;
    let items = prune::quarantine_items();
    let planned = prune::purge_plan(&items, Duration::from_secs(secs));
    if planned.is_empty() {
        return Ok(Output {
            text: "Nothing to purge.\n".into(),
            json: serde_json::json!({
                "schema_version": commands::SCHEMA,
                "planned": [],
                "total_bytes": 0,
                "note": "nothing was deleted",
            }),
            exit: 0,
            warning: None,
            raw: false,
        });
    }
    let can_ask = std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !json;
    if !yes && !can_ask {
        return Err(
            Failure::usage("nothing purged: there is no terminal to ask on")
                .hint("add --yes to purge without asking, or run without --json on a terminal"),
        );
    }
    if !yes {
        let total: u64 = planned.iter().filter_map(|i| i.bytes).sum();
        eprint!(
            "Permanently delete {} quarantined item(s) (about {})? Type `purge` to continue: ",
            planned.len(),
            disk::human(total),
        );
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if answer.trim() != "purge" {
            return Ok(Output {
                text: "Nothing purged.\n".into(),
                json: serde_json::json!({
                    "schema_version": commands::SCHEMA,
                    "purged": [],
                    "note": "nothing was deleted",
                }),
                exit: 0,
                warning: None,
                raw: false,
            });
        }
    }
    stop::on_interrupt();
    stop::on_terminate();
    let names: Vec<String> = planned.iter().map(|i| i.name.clone()).collect();
    let applied = prune::purge_quarantine(&names, prune::Caller::Cli, stop::flag());
    let mut out = commands::prune_applied(&applied);
    out.text.insert_str(0, "Purged from quarantine:\n");
    Ok(out)
}

/// `prune --apply`: ask, or be told exactly what to delete.
fn prune(
    ids: &[String],
    all: bool,
    yes: bool,
    quarantine: bool,
    json: bool,
) -> Result<Output, Failure> {
    let can_ask = std::io::stdin().is_terminal() && std::io::stderr().is_terminal() && !json;
    if !yes && !can_ask {
        return Err(
            Failure::usage("nothing deleted: there is no terminal to ask on")
                .hint("choose items with --id ID (or --all), and add --yes"),
        );
    }
    if yes && ids.is_empty() && !all {
        return Err(
            Failure::usage("nothing deleted: --yes needs --id ID or --all")
                .hint("`nodewatch prune` lists the ids"),
        );
    }
    let mut cands = prune::candidates(stop::flag());
    if !ids.is_empty() {
        cands = prune::select(cands, ids).map_err(|id| {
            Failure::not_found(format!("nothing deleted: `{id}` is not on the list"))
                .hint("`nodewatch prune` lists what can be deleted now")
        })?;
    }
    if cands.is_empty() {
        let none = prune::apply_all(&[], prune::Caller::Cli, stop::flag(), quarantine);
        return Ok(Output {
            text: "Nothing to delete.\n".into(),
            ..commands::prune_applied(&none)
        });
    }
    if !yes {
        let n = cands.len();
        eprint!(
            "{}\nDelete {}? Type yes to continue: ",
            commands::prune_table(&cands),
            if n == 1 {
                "this item".to_string()
            } else {
                format!("these {n} items")
            }
        );
        let mut answer = String::new();
        let _ = std::io::stdin().read_line(&mut answer);
        if answer.trim() != "yes" {
            return Ok(Output {
                text: "Nothing deleted.\n".into(),
                json: serde_json::json!({
                    "schema_version": commands::SCHEMA,
                    "deleted": false,
                    "note": "nothing was deleted",
                }),
                exit: 0,
                warning: None,
                raw: false,
            });
        }
    }
    // From here on, Ctrl-C finishes the current item and leaves the rest.
    stop::on_interrupt();
    stop::on_terminate();
    let applied = prune::apply_all(&cands, prune::Caller::Cli, stop::flag(), quarantine);
    Ok(commands::prune_applied(&applied))
}
