# Working on nodewatch

To *use* nodewatch, read `skills/nodewatch/SKILL.md` instead.

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

Install the hooks once after cloning (`./scripts/install-hooks.sh`): they
run `fmt` + clippy before every commit, `fmt` + clippy + tests before every
push, and reject commit subjects without a type (`Fix:`, `Add:`, …),
`Co-Authored-By` trailers, and secret-shaped tokens.

CI also runs `cargo check` for macOS, Windows and aarch64 musl.

## Layout

- `cli.rs` defines the commands. `commands.rs` runs them and returns text and
  JSON. The CLI (`main.rs`), the TUI palette (`tui.rs`) and the MCP server
  (`mcp.rs`) all call `commands::run`; put behaviour there, not in a caller.
- `doctor.rs` judges readings that others take: `disk.rs`, `system.rs`,
  `smart.rs`. `scan.rs`, `writers.rs`, `state.rs` and `io.rs` answer one
  question each.
- `prune.rs` is the only file that deletes.
- `redact.rs` hides secrets in command lines; every command line shown to
  anyone goes through it.

## Rules

- Never run `prune --apply` on a real machine to test. Tests delete only
  folders they made themselves.
- Everything `prune` offers must be regenerable, on the fixed list, and
  checked again right before deletion. Callers pass ids, never paths.
- Unknown is `null` in JSON and said in words in text. Never report it as 0
  or leave it out.
- `status`, `doctor`, `io` and `smart` print JSON arrays. Add fields; do not
  rename, remove or wrap them.
- Nothing outside `main.rs` and `tui.rs` may print: stdout belongs to MCP
  messages in `nodewatch mcp`.
- Pass file names through `render::clean` before showing them.
- If a command changes, update `skills/nodewatch/SKILL.md`, `README.md` and
  the tools in `mcp.rs`.
