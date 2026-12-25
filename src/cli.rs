//! The command line. The MCP server also drives these commands.

use crate::scan::By;
use crate::system::ProcSort;
use clap::{Parser, Subcommand, ValueEnum};

/// Level for `watch --fail-on`: `crit` fails on critical samples,
/// `warn` also fails on warnings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailLevel {
    Warn,
    Crit,
}

const EXAMPLES: &str = "\
Examples:
  nodewatch                  Short summary of this machine
  nodewatch doctor           What is wrong, and what to do about it
  nodewatch scan /home       What is using space here
  nodewatch prune            What is safe to delete (deletes nothing)

For scripts and AI agents:
  nodewatch report --json    Everything important in one answer
  nodewatch guide            How an agent should use nodewatch
  nodewatch mcp              MCP server on stdin/stdout

Exit codes: 0 ok; 64 bad usage; 66 path or id not found; 69 not available here;
70 failed; 77 permission denied; 130 interrupted. `doctor` also uses 1 for
warnings and 2 for critical problems.";

#[derive(Debug, Parser)]
#[command(
    name = "nodewatch",
    about = "Know your machine: what is wrong, what is using space, what is safe to delete",
    version,
    after_help = EXAMPLES
)]
pub struct Cli {
    /// Print JSON instead of text. Errors become JSON on stderr.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Cmd {
    /// Short summary: problems, memory, CPU. Same as no command.
    Report,
    /// What is wrong, and what to do about it. Exit 2 if critical, 1 if warnings.
    Doctor {
        /// Also list the checks that passed.
        #[arg(long)]
        all: bool,
    },
    /// All drives: space and inodes. Also saves a snapshot for `history`.
    Status {
        /// Do not save a snapshot.
        #[arg(long)]
        no_record: bool,
    },
    /// What is using space: biggest folders and files (default: every drive).
    #[command(after_help = "\
Counts real disk use, like `du`, and stays on one drive. If it was stopped or
could not read a folder it says so, and sizes are then minimums.

Examples:
  nodewatch scan /home --depth 2
  nodewatch scan /mnt/data --by files     Finds what uses up inodes
  nodewatch scan / --json --timeout 100")]
    Scan {
        /// Folder or drive to scan.
        path: Option<String>,
        /// How many folders to show.
        #[arg(long, default_value_t = 10)]
        top: usize,
        /// How many files to show.
        #[arg(long, default_value_t = 10)]
        files: usize,
        /// How many levels of folders to list.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=10))]
        depth: u8,
        /// Rank folders by size or by number of files.
        #[arg(long, value_enum, default_value_t = By::Size)]
        by: By,
        /// Stop after this many seconds and show what was found; 0 means no
        /// limit [default: 60 with --json, otherwise no limit]
        #[arg(long, value_name = "SECS")]
        timeout: Option<u64>,
    },
    /// Which processes are writing to a drive or folder (default: every drive).
    Writers {
        /// Folder or drive to look at.
        path: Option<String>,
        /// Seconds to measure for.
        #[arg(long, value_name = "SECS", default_value_t = 2, value_parser = clap::value_parser!(u64).range(1..=60))]
        sample: u64,
        /// How many processes to show.
        #[arg(long, default_value_t = 15)]
        top: usize,
    },
    /// What is safe to delete. Deletes nothing unless given --apply.
    #[command(after_help = "\
Only regenerable caches and your own stale temporary folders are ever listed.

Examples:
  nodewatch prune                                 List, with ids
  nodewatch prune --apply                         Ask, then delete everything listed
  nodewatch prune --apply --id go-build-cache     Ask, then delete one item
  nodewatch prune --apply --id go-build-cache --yes --json     Do not ask

Without a terminal to ask on, --yes and either --id or --all are required.
Deletions are logged in ~/.local/state/nodewatch/prune.jsonl.")]
    Prune {
        /// Delete, after asking.
        #[arg(long)]
        apply: bool,
        /// Delete only this item; repeat for more.
        #[arg(long = "id", value_name = "ID", requires = "apply")]
        ids: Vec<String>,
        /// Delete everything listed.
        #[arg(long, requires = "apply", conflicts_with = "ids")]
        all: bool,
        /// Do not ask first.
        #[arg(long, requires = "apply")]
        yes: bool,
        /// Move stale /tmp items into quarantine instead of deleting.
        /// They can be restored with `nodewatch restore`.
        #[arg(long, requires = "apply")]
        quarantine: bool,
        /// List quarantined items and exit.
        #[arg(long, conflicts_with = "apply")]
        list: bool,
    },
    /// Restore a quarantined item by its quarantine name.
    Restore {
        /// Quarantine name, as shown by `nodewatch prune --list`.
        name: String,
    },
    /// Permanently delete quarantined items older than a period.
    /// Dry-run by default; with --apply it asks to type `purge`.
    #[command(after_help = "\
Lists quarantined items that have been waiting at least --older-than.
With --apply it asks you to type `purge` before deleting anything;
--yes skips the question for scripts. Purge only touches items in
the quarantine folder, and only after re-checking they are yours,
unused, and unchanged. Purged items cannot be restored.")]
    PurgeQuarantine {
        /// Only items quarantined at least this long ago: 24h, 7d or 2w.
        #[arg(long = "older-than", default_value = "7d", value_name = "PERIOD")]
        older_than: String,
        /// Delete, after asking.
        #[arg(long)]
        apply: bool,
        /// Do not ask first.
        #[arg(long, requires = "apply")]
        yes: bool,
    },
    /// How much each drive grew.
    #[command(after_help = "\
Compares the drives now with the saved snapshot nearest to the time you ask
for. `nodewatch status` saves one each time; for a steady record, use cron:
  0 * * * * nodewatch status >/dev/null")]
    History {
        /// Compare with this long ago: 30m, 24h, 7d, 2w.
        #[arg(long, default_value = "24h", value_name = "PERIOD")]
        since: String,
        /// List the last N snapshots instead.
        #[arg(long, value_name = "N", conflicts_with = "since")]
        last: Option<usize>,
    },
    /// Full machine: CPU, memory, busiest processes, drives, temperatures.
    Sys {
        /// Number of processes to show.
        #[arg(long, default_value_t = 10)]
        procs: usize,
        /// Rank processes by CPU or memory.
        #[arg(long, value_enum, default_value_t = ProcSort::Cpu)]
        by: ProcSort,
    },
    /// How fast each drive is reading and writing, measured over a second.
    Io,
    /// Drive health from SMART. Most drives need root: sudo nodewatch smart
    Smart,
    /// Listening sockets, failed systemd units and containers.
    Net,
    /// Live full-screen dashboard on a terminal; a stream on pipes.
    #[command(after_help = "\
On a terminal (no --json, --count or --fail-on) this opens a full-screen
dashboard: Overview, Drives, Processes, Health, Cleanup, Quarantine and
Net tabs, refreshed every --interval seconds. Keys: 1-7 tabs, arrows move,
Space marks cleanup items, d/a/Q/u/p act (each asks first), h help, q quit.

Piped or scripted use keeps the old behaviour: one JSON object per interval
with --json, one short text line without. Ctrl-C stops it.")]
    Watch {
        /// Seconds between samples.
        #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
        /// Stop after this many samples; 0 means run until interrupted.
        #[arg(long, default_value_t = 0)]
        count: usize,
        /// Exit 2 if any sample is critical, 1 if any is a warning
        /// (same codes as `doctor`). Without this, watch always exits 0.
        #[arg(long, value_enum, value_name = "LEVEL")]
        fail_on: Option<FailLevel>,
    },
    /// MCP server on stdin/stdout, for AI agents. Read-only by default.
    #[command(after_help = "\
Add it to Claude Code:
  claude mcp add --scope user nodewatch -- nodewatch mcp
Other clients take this block:
  {\"mcpServers\": {\"nodewatch\": {\"command\": \"nodewatch\", \"args\": [\"mcp\"]}}}")]
    Mcp {
        /// Also offer a tool that deletes items listed by `nodewatch prune`.
        #[arg(long)]
        allow_prune: bool,
    },
    /// Print the guide for AI agents.
    Guide,
    /// Generate shell completions.
    Completions {
        /// Shell to generate for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(line: &str) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(line.split(' '))
    }

    #[test]
    fn definition_is_valid() {
        Cli::command().debug_assert();
    }
    #[test]
    fn json_works_before_and_after_the_command() {
        assert!(parse("nodewatch --json").unwrap().json);
        assert!(parse("nodewatch --json doctor").unwrap().json);
        assert!(parse("nodewatch doctor --json").unwrap().json);
        assert!(!parse("nodewatch doctor").unwrap().json);
    }
    #[test]
    fn deletion_flags_need_apply() {
        for bad in [
            "nodewatch prune --yes",
            "nodewatch prune --all",
            "nodewatch prune --id x",
            "nodewatch prune --apply --all --id x",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        assert!(parse("nodewatch prune --apply --id a --id b --yes").is_ok());
    }
    #[test]
    fn older_flags_still_work() {
        for ok in [
            "nodewatch status --json --no-record",
            "nodewatch scan / --top 5 --files 5",
            "nodewatch history --last 3",
            "nodewatch sys --procs 5",
        ] {
            assert!(parse(ok).is_ok(), "{ok}");
        }
    }
}
