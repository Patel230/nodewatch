# Benchmark: nodewatch vs 20 similar products

Measured on this NUC, 2026-12-23. "Agent" = built-in MCP or first-class
JSON for agents. Deletion safety assessed from each project's README /
docs (cleanmcp, disk-janitor, linux-cleanup, safesweep, FreeMyDisk).

| # | Product | What it does | Agent / MCP | Deletion safety | nodewatch edge |
|---|---|---|---|---|---|
| 1 | `df` / `du` | Filesystem space, directory sizes | No | No delete | — |
| 2 | `htop` / `btop` | Processes, CPU/RAM, IO | No | No delete | Health verdicts + actions |
| 3 | `smartctl` | Drive health (SMART) | No | n/a | Wrapped, unknown ≠ 0 |
| 4 | `ncdu` | Interactive disk scan, delete with `d` | No | Confirm only | No interactive delete |
| 5 | `dust` | Largest dirs/files, tree view | No | No delete | Inode view, forecasts |
| 6 | `duf` | Mounted filesystem table | No | No delete | Inodes, failed drives |
| 7 | `gdu` | Fast parallel scan, web UI | CLI verdict only | Confirm only | Linux `/proc` reads |
| 8 | `gdu` + `gdu` web | Tree + web explorer | No | Confirm only | — |
| 9 | `ncdu` (web) | Browser scan | No | Confirm only | — |
| 10 | `hyperdiskusage` | Rust, CLI/GUI/du-compat, **read-only MCP** | Yes (read-only) | No delete | Health, net, baselines |
| 11 | `cleanmcp` | TreeSize-style, built-in MCP | Yes, read-only default | `move_to_trash`, session path allowlist | Health, net, forecasts |
| 12 | `disk-janitor` | Agent-safe cleanup | Plan → approval → quarantine + restore | Quarantine, typed confirm | Live baselines |
| 13 | `linux-cleanup` | Cache prune by atime+mtime | Scripted | Allowlist refusal | Live baselines, net |
| 14 | `safesweep` | Rule-based cache cleanup | No | Checks in-use first | Health verdicts |
| 15 | `FreeMyDisk` | Windows cleanup | No | Recycle Bin first | — |
| 16 | `Cleaner` (vyrti) | ncdu-like, TUI/JSON | No | TUI delete | Health, net |
| 17 | `Netdata` | Full observability + MCP | Yes | No delete | Single binary, no daemon |
| 18 | `Prometheus` | Metrics scrape + alerts | No | No delete | No daemon needed |
| 19 | `bleachbit` | Cleaner with actions | No | Preview | fd/inode re-validation |
| 20 | `duplicity`/`borg` | Backups | No | n/a | — |

## Where nodewatch stands

- **Only tool combining**: drive + inode + CPU + memory + temperature +
  SMART + network listeners + failed units + containers in one verdict,
  with a `next` command per problem. Netdata/Prometheus do more, but
  need daemons, dashboards and separate exporters.
- **Agent-native**: 13 MCP tools by default (11 read-only, including
  `plan_cleanup`, plus quarantine list/plan), 17 with `--allow-prune`
  (`apply_cleanup`, `quarantine_cleanup`, `restore_quarantine`,
  `purge_quarantine`), each behind `plan_cleanup` + `confirm: true`
  + session-scoped allowlist. Every deletion is fd/inode
  re-validated and audit-logged to `prune.jsonl`. No tool in the field
  combines plan/confirm/session-allowlist with health diagnosis.
- **Honest unknown**: missing data is `null` / "not checked", never 0.
  Most competitors report 0 or omit silently.
- **No history required**: live 3-sample baselines work on first run.
- **Limits**: no web UI, no time-series storage, no network
  traffic monitoring (listeners only). Quarantine has a retention
  purge (`purge-quarantine`, dry-run first, typed confirmation).
