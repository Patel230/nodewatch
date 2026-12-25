//! Full-screen `watch` interface. A dependency-free terminal UI built on
//! libc termios only: the binary stays zero-dependency beyond the same
//! crates the CLI already uses.
//!
//! The event loop is: refresh the active screen, draw once, poll for a
//! key. Screens reuse the same public entry points the CLI and MCP use
//! (`SystemInfo::load_all`, `disk::readings`, `doctor::check_with_live`,
//! `prune::candidates`/`apply_all`), so the TUI cannot disagree with them.
//! Nothing is deleted by browsing: destructive actions require a second
//! keypress on an explicit confirm, and prune re-lists and re-selects
//! by id before touching anything, exactly like the CLI.

use std::collections::HashSet;
#[cfg(unix)]
use std::io::IsTerminal;
use std::io::{self as std_io, Read, Write};
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::disk::human;
use crate::doctor::{self, Check, Severity};
use crate::prune::{self, Candidate, QuarantineItem};
use crate::render::{clean, shorten};
use crate::{disk, io as disk_io, net, state, system, when};

const ESC: &str = "\x1b";
/// Base SGR codes. Kind colours are never spelled out twice: every
/// thing on screen goes through a `Kind` below, so the same thing
/// always has the same icon and colour, and different things never
/// share either.
const C_RESET: &str = "0";
const C_BOLD: &str = "1";
const C_DIM: &str = "2";
/// 256-colour SGR codes (38;5;<n>).
fn c256(n: u8) -> String {
    format!("38;5;{n}")
}

/// One kind of thing on screen: a unique icon and a unique colour.
/// The mapping is total — every row, tab, bar and verdict is drawn
/// through this, so "same thing, same icon+colour" holds by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// App identity / the Overview tab.
    Brand,
    /// Memory (RAM).
    Memory,
    /// CPU load.
    Cpu,
    /// Load average.
    Load,
    /// A sensor temperature.
    Temp,
    /// A mounted drive.
    Drive,
    /// A process row.
    Process,
    /// A health check that passed.
    Ok,
    /// A health check that could not be measured.
    Unknown,
    /// A health check warning.
    Warn,
    /// A health check critical.
    Crit,
    /// A stale /tmp candidate.
    TempFile,
    /// The Go build cache.
    GoCache,
    /// The Docker build cache.
    DockerCache,
    /// Any other regenerable cache.
    Cache,
    /// A quarantined item.
    Quarantined,
    /// A TCP listener.
    Tcp,
    /// A UDP listener.
    Udp,
    /// A failed systemd unit.
    FailedUnit,
    /// A container.
    Container,
    /// A drive I/O rate.
    Io,
    /// The selected row.
    Selected,
    /// A confirmed action.
    Success,
    /// An error / refused action.
    Error,
    /// A prompt awaiting confirmation.
    Confirm,
    /// Help / informational text.
    Info,
}

impl Kind {
    /// Icon glyph for this kind (one cell wide where possible).
    fn icon(self) -> &'static str {
        match self {
            Kind::Brand => "◈",
            Kind::Memory => "▤",
            Kind::Cpu => "⚙",
            Kind::Load => "↗",
            Kind::Temp => "Ͽ",
            Kind::Drive => "▣",
            Kind::Process => "▸",
            Kind::Ok => "✓",
            Kind::Unknown => "?",
            Kind::Warn => "▲",
            Kind::Crit => "✕",
            Kind::TempFile => "✚",
            Kind::GoCache => "◆",
            Kind::DockerCache => "▧",
            Kind::Cache => "◐",
            Kind::Quarantined => "⇪",
            Kind::Tcp => "≡",
            Kind::Udp => "≋",
            Kind::FailedUnit => "⚠",
            Kind::Container => "▦",
            Kind::Io => "⇅",
            Kind::Selected => "▶",
            Kind::Success => "✔",
            Kind::Error => "✘",
            Kind::Confirm => "!",
            Kind::Info => "i",
        }
    }
    /// Unique colour for this kind.
    fn color(self) -> String {
        match self {
            Kind::Brand => c256(141),
            Kind::Memory => c256(120),
            Kind::Cpu => c256(75),
            Kind::Load => c256(109),
            Kind::Temp => c256(208),
            Kind::Drive => c256(37),
            Kind::Process => c256(81),
            Kind::Ok => c256(42),
            Kind::Unknown => c256(244),
            Kind::Warn => c256(226),
            Kind::Crit => c256(196),
            Kind::TempFile => c256(167),
            Kind::GoCache => c256(99),
            Kind::DockerCache => c256(87),
            Kind::Cache => c256(183),
            Kind::Quarantined => c256(130),
            Kind::Tcp => c256(44),
            Kind::Udp => c256(212),
            Kind::FailedUnit => c256(202),
            Kind::Container => c256(78),
            Kind::Io => c256(215),
            Kind::Selected => c256(229),
            Kind::Success => c256(48),
            Kind::Error => c256(197),
            Kind::Confirm => c256(227),
            Kind::Info => c256(111),
        }
    }
    /// Icon + colour, bold. Use for row markers.
    fn marker(self) -> (String, String) {
        (
            self.icon().to_string(),
            format!("{C_BOLD};{}", self.color()),
        )
    }
    /// Row body colour (no bold): the kind's own colour.
    fn body(self) -> String {
        self.color()
    }
    /// Kind of a cleanup candidate, by its stable id.
    fn for_candidate(id: &str) -> Kind {
        if id.starts_with("tmp:") {
            Kind::TempFile
        } else if id == "go-build-cache" {
            Kind::GoCache
        } else if id == "docker-build-cache" {
            Kind::DockerCache
        } else {
            Kind::Cache
        }
    }
    /// Kind of a listener, by protocol.
    fn for_proto(proto: &str) -> Kind {
        if proto.starts_with("tcp") {
            Kind::Tcp
        } else {
            Kind::Udp
        }
    }
    /// Kind of a severity verdict.
    fn for_severity(sev: Severity) -> Kind {
        match sev {
            Severity::Ok => Kind::Ok,
            Severity::Unknown => Kind::Unknown,
            Severity::Warn => Kind::Warn,
            Severity::Crit => Kind::Crit,
        }
    }
    /// Colour for a bar fill at `pct` — always the same mapping.
    fn for_bar(pct: f64) -> (Kind, char) {
        if pct >= 90.0 {
            (Kind::Crit, '█')
        } else if pct >= 80.0 {
            (Kind::Warn, '█')
        } else {
            (Kind::Ok, '█')
        }
    }
}

/// A single-cell marker: icon in its kind's colour.
fn icon(f: &mut Frame, x: usize, y: usize, kind: Kind) {
    let (g, col) = kind.marker();
    f.set(x, y, &g, &col);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Drives,
    Processes,
    Health,
    Cleanup,
    Quarantine,
    Net,
}

impl Tab {
    fn all() -> [Tab; 7] {
        [
            Tab::Overview,
            Tab::Drives,
            Tab::Processes,
            Tab::Health,
            Tab::Cleanup,
            Tab::Quarantine,
            Tab::Net,
        ]
    }
    /// The kind whose colour/icon identifies this tab in the header.
    fn kind(self) -> Kind {
        match self {
            Tab::Overview => Kind::Brand,
            Tab::Drives => Kind::Drive,
            Tab::Processes => Kind::Process,
            Tab::Health => Kind::Ok,
            Tab::Cleanup => Kind::TempFile,
            Tab::Quarantine => Kind::Quarantined,
            Tab::Net => Kind::Tcp,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Drives => "Drives",
            Tab::Processes => "Processes",
            Tab::Health => "Health",
            Tab::Cleanup => "Cleanup",
            Tab::Quarantine => "Quarantine",
            Tab::Net => "Net",
        }
    }
    fn key(self) -> char {
        match self {
            Tab::Overview => '1',
            Tab::Drives => '2',
            Tab::Processes => '3',
            Tab::Health => '4',
            Tab::Cleanup => '5',
            Tab::Quarantine => '6',
            Tab::Net => '7',
        }
    }
}

#[derive(Clone)]
struct Frame {
    cols: usize,
    rows: usize,
    buf: Vec<Option<(String, String)>>,
}

impl Frame {
    fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols: cols.max(20),
            rows: rows.max(5),
            buf: vec![None; cols.max(20) * rows.max(5)],
        }
    }
    fn set(&mut self, x: usize, y: usize, text: &str, color: &str) {
        if y >= self.rows || x >= self.cols {
            return;
        }
        let mut cx = x;
        for ch in text.chars() {
            if cx >= self.cols {
                break;
            }
            self.buf[y * self.cols + cx] = Some((ch.to_string(), color.to_string()));
            cx += 1;
        }
    }
    fn row(&mut self, y: usize, x: usize, text: &str, color: &str) -> usize {
        self.set(x, y, text, color);
        x + text.chars().count()
    }
    /// Diff against the previous frame and emit only changed cells.
    fn flush(&self, out: &mut impl Write, prev: &mut Frame) -> std_io::Result<()> {
        let mut last: Option<(usize, usize, String)> = None;
        for y in 0..self.rows {
            for x in 0..self.cols {
                let cell = &self.buf[y * self.cols + x];
                let prev_cell = &prev.buf[y * self.cols + x];
                if cell == prev_cell {
                    continue;
                }
                // Cursor sits right after the previous cell only if
                // the previous cell was in the same row, at x-1.
                let adjacent = last
                    .as_ref()
                    .is_some_and(|(lx, ly, _)| *ly == y && *lx + 1 == x);
                if !adjacent {
                    write!(out, "{ESC}[{};{}H", y + 1, x + 1)?;
                }
                let (ch, color) = match cell {
                    Some((c, col)) => (c.clone(), col.clone()),
                    None => (" ".into(), C_RESET.into()),
                };
                // Only emit SGR when the colour actually changes; the
                // previous implementation re-set the colour for every
                // cell, which made frames noisy and broke diffing tools.
                if last.as_ref().is_none_or(|(_, _, c)| *c != color) {
                    write!(out, "{ESC}[{color}m")?;
                }
                write!(out, "{ch}")?;
                last = Some((x, y, color));
            }
        }
        if let Some((_, _, color)) = &last {
            if color != C_RESET {
                write!(out, "{ESC}[{C_RESET}m")?;
            }
        }
        // Remember what is on screen so the next frame diffs against it.
        *prev = self.clone();
        out.flush()
    }
}

#[cfg(unix)]
fn term_size() -> (usize, usize) {
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            (ws.ws_col as usize, ws.ws_row as usize)
        } else {
            (80, 24)
        }
    }
}

#[cfg(unix)]
struct RawMode {
    orig: libc::termios,
}
#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.orig);
        }
    }
}

#[cfg(unix)]
fn enter_raw() -> Option<RawMode> {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut t) != 0 {
            return None;
        }
        let orig = t;
        t.c_lflag &= !(libc::ECHO | libc::ICANON | libc::IEXTEN | libc::ISIG);
        t.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
        t.c_cc[libc::VMIN] = 0;
        t.c_cc[libc::VTIME] = 1;
        if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) != 0 {
            return None;
        }
        Some(RawMode { orig })
    }
}

#[cfg(unix)]
fn read_key(timeout: Duration) -> Option<Key> {
    if timeout.is_zero() {
        return None;
    }
    let mut fds = [libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    }];
    let fd = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len().try_into().unwrap_or(1),
            timeout.as_millis().try_into().unwrap_or(1_000),
        )
    };
    if fd <= 0 {
        return None;
    }
    let mut buf = [0u8; 32];
    match std_io::stdin().read(&mut buf) {
        Ok(0) | Err(_) => None,
        Ok(n) => match buf[0] {
            b'\x1b' => {
                if n >= 3 && buf[1] == b'[' {
                    match buf[2] {
                        b'A' => Some(Key::Up),
                        b'B' => Some(Key::Down),
                        b'D' => Some(Key::Left),
                        b'C' => Some(Key::Right),
                        b'5' if n >= 4 && buf[3] == b'~' => Some(Key::PageUp),
                        b'6' if n >= 4 && buf[3] == b'~' => Some(Key::PageDown),
                        b'H' => Some(Key::Home),
                        b'F' => Some(Key::End),
                        b'<' => {
                            // SGR mouse report: ESC [< Cb ; Cx ; Cy M/m
                            // Cb: 64 = wheel up, 65 = wheel down, 0 = press.
                            let mut parts = [0u16; 3];
                            let mut idx = 0usize;
                            for &b in &buf[3..n] {
                                match b {
                                    b';' => idx += 1,
                                    b'M' | b'm' => break,
                                    b'0'..=b'9' => {
                                        if idx < 3 {
                                            parts[idx] =
                                                parts[idx].saturating_mul(10) + (b - b'0') as u16;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            match parts[0] {
                                64 => Some(Key::WheelUp),
                                65 => Some(Key::WheelDown),
                                0 if buf[n - 1] == b'M' => Some(Key::Click(
                                    parts[1].saturating_sub(1) as usize,
                                    parts[2].saturating_sub(1) as usize,
                                )),
                                _ => None,
                            }
                        }
                        _ => None,
                    }
                } else if n == 1 {
                    Some(Key::Esc)
                } else {
                    None
                }
            }
            b'\r' | b'\n' => Some(Key::Enter),
            b'\x03' => Some(Key::CtrlC),
            b'q' => Some(Key::Quit),
            b'h' | b'H' => Some(Key::Help),
            b'r' | b'R' => Some(Key::Refresh),
            b'1'..=b'7' => Some(Key::Digit(buf[0] - b'0')),
            b' ' => Some(Key::Space),
            b'y' | b'Y' => Some(Key::Yes),
            b'n' | b'N' => Some(Key::No),
            b'D' | b'd' => Some(Key::Delete),
            b'u' | b'U' => Some(Key::Restore),
            b'p' | b'P' => Some(Key::Purge),
            b'\x04' => Some(Key::Quit),
            b'\x7f' => Some(Key::Backspace),
            other => Some(Key::Char(other as char)),
        },
    }
}

/// Signal names for the confirm dialog (SIGTERM/SIGKILL only).
fn sig_name(sig: i32) -> &'static str {
    match sig {
        9 => "SIGKILL",
        15 => "SIGTERM",
        _ => "signal",
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    CtrlC,
    Quit,
    Help,
    Refresh,
    Digit(u8),
    Space,
    Yes,
    No,
    Delete,
    Restore,
    Purge,
    Esc,
    Backspace,
    Char(char),
    WheelUp,
    WheelDown,
    Click(usize, usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Confirm(ConfirmAction),
    Help,
    /// Typing a process filter (btop's `f`).
    Filter,
    /// Showing one process's detail (Enter on a process row).
    Detail,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfirmAction {
    DeleteSelected,
    DeleteAll,
    QuarantineSelected,
    RestoreSelected,
    PurgeAll,
    /// Terminate/kill the selected process (Processes tab).
    SignalSelected,
}

/// Which column the Processes tab sorts by; Left/Right cycle it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SortCol {
    Cpu,
    Mem,
    Rss,
    Pid,
    Name,
}
impl SortCol {
    fn next(self) -> Self {
        match self {
            SortCol::Cpu => SortCol::Mem,
            SortCol::Mem => SortCol::Rss,
            SortCol::Rss => SortCol::Pid,
            SortCol::Pid => SortCol::Name,
            SortCol::Name => SortCol::Cpu,
        }
    }
    fn prev(self) -> Self {
        match self {
            SortCol::Cpu => SortCol::Name,
            SortCol::Mem => SortCol::Cpu,
            SortCol::Rss => SortCol::Mem,
            SortCol::Pid => SortCol::Rss,
            SortCol::Name => SortCol::Pid,
        }
    }
    fn label(self) -> &'static str {
        match self {
            SortCol::Cpu => "CPU",
            SortCol::Mem => "MEM",
            SortCol::Rss => "RSS",
            SortCol::Pid => "PID",
            SortCol::Name => "NAME",
        }
    }
}

/// Fixed-size ring of recent samples, oldest first. Feeds the
/// sparklines/graphs; capped so long runs do not grow memory.
const HIST: usize = 48;

struct Ring<T> {
    buf: Vec<T>,
}
impl<T> Ring<T> {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }
    fn push(&mut self, v: T) {
        self.buf.push(v);
        if self.buf.len() > HIST {
            self.buf.remove(0);
        }
    }
    fn iter(&self) -> std::slice::Iter<'_, T> {
        self.buf.iter()
    }
    fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// One byte of history as a block glyph (btop-style area chart):
/// the lower 4/8 sub-cells fill from the value.
fn spark_char(frac: f64) -> char {
    const GLYPHS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let idx = (frac.clamp(0.0, 1.0) * 8.0).round() as usize;
    GLYPHS[idx.min(8)]
}

/// One row of a graph: `w` columns, each a spark glyph for the
/// sample at that position (right-aligned, oldest on the left).
fn sparkline(vals: &[f64], w: usize, kind: Kind) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(w);
    if vals.is_empty() {
        return out;
    }
    let max = vals.iter().copied().fold(0.0f64, f64::max).max(0.001);
    let start = vals.len().saturating_sub(w);
    for i in 0..w {
        if let Some(&v) = vals.get(start + i) {
            out.push((spark_char(v / max).to_string(), kind.body()));
        } else {
            out.push((" ".to_string(), kind.body()));
        }
    }
    out
}

struct App {
    tab: Tab,
    cursor: usize,
    selected: HashSet<usize>, // candidate indexes (Cleanup) / quarantine indexes
    mode: Mode,
    interval: Duration,
    tick: usize,
    last_msg: Option<(String, String)>,
    cancel: AtomicBool,
    sys: Option<system::SystemInfo>,
    activity: Option<system::Activity>,
    drives: Vec<disk::Stats>,
    drives_err: Option<String>,
    checks: Vec<Check>,
    candidates: Vec<Candidate>,
    quarantine: Vec<QuarantineItem>,
    net: Option<net::NetReport>,
    io_rates: Vec<disk_io::Rate>,
    /// Process history: CPU%, mem%, load1 per refresh.
    hist_cpu: Ring<f64>,
    hist_mem: Ring<f64>,
    hist_load: Ring<f64>,
    /// Per-device I/O rates (KB/s read+write) per refresh.
    hist_io: Vec<(String, Ring<f64>)>,
    paused: bool,
    sort: SortCol,
    sort_desc: bool,
    filter: String,
    detail_pid: Option<u32>,
    /// Signal pending confirmation: (pid, SIGTERM=15 / SIGKILL=9).
    pending_signal: Option<(u32, i32)>,
}

impl App {
    fn new(interval: Duration) -> Self {
        Self {
            tab: Tab::Overview,
            cursor: 0,
            selected: HashSet::new(),
            mode: Mode::Normal,
            interval,
            tick: 0,
            last_msg: None,
            cancel: AtomicBool::new(false),
            sys: None,
            activity: None,
            drives: Vec::new(),
            drives_err: None,
            checks: Vec::new(),
            candidates: Vec::new(),
            quarantine: Vec::new(),
            net: None,
            io_rates: Vec::new(),
            hist_cpu: Ring::new(),
            hist_mem: Ring::new(),
            hist_load: Ring::new(),
            hist_io: Vec::new(),
            paused: false,
            sort: SortCol::Cpu,
            sort_desc: true,
            filter: String::new(),
            detail_pid: None,
            pending_signal: None,
        }
    }

    /// The process rows currently shown: filtered by `filter`, then
    /// sorted by `sort`/`sort_desc`. Recomputed on draw so a sort or
    /// filter change shows immediately.
    fn process_rows(&self) -> Vec<&system::ProcStat> {
        let Some(a) = &self.activity else {
            return Vec::new();
        };
        let mut rows: Vec<&system::ProcStat> = a
            .procs
            .iter()
            .filter(|p| {
                self.filter.is_empty()
                    || p.name.to_lowercase().contains(&self.filter.to_lowercase())
                    || p.pid.to_string() == self.filter
            })
            .collect();
        let desc = self.sort_desc;
        rows.sort_by(|x, y| {
            let ord = match self.sort {
                SortCol::Cpu => x
                    .cpu_pct
                    .partial_cmp(&y.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal),
                SortCol::Mem => x
                    .mem_pct
                    .partial_cmp(&y.mem_pct)
                    .unwrap_or(std::cmp::Ordering::Equal),
                SortCol::Rss => x.rss_kb.cmp(&y.rss_kb),
                SortCol::Pid => x.pid.cmp(&y.pid),
                SortCol::Name => x.name.cmp(&y.name),
            };
            if desc {
                ord.reverse()
            } else {
                ord
            }
        });
        rows
    }

    fn record_history(&mut self) {
        if let Some(c) = self.activity.as_ref().and_then(|a| a.cpu_pct) {
            self.hist_cpu.push(c);
        }
        if let Some(s) = &self.sys {
            self.hist_mem.push(s.mem_used_pct());
            if cfg!(unix) {
                self.hist_load.push(s.load[0]);
            }
        }
        for r in &self.io_rates {
            let v = r.read_kbs + r.write_kbs;
            match self.hist_io.iter_mut().find(|(d, _)| d == &r.device) {
                Some((_, ring)) => ring.push(v),
                None => self.hist_io.push((r.device.clone(), {
                    let mut ring = Ring::new();
                    ring.push(v);
                    ring
                })),
            }
        }
    }

    fn refresh(&mut self) {
        if self.paused {
            return;
        }
        self.tick += 1;
        // Drives + system every tick; health/IO every other tick so the
        // live-baseline sampling in doctor does not dominate the loop.
        self.drives = match disk::readings() {
            Ok(r) => {
                self.drives_err = None;
                r.mounts
            }
            Err(e) => {
                self.drives_err = Some(format!("{e:#}"));
                Vec::new()
            }
        };
        self.drives.retain(|s| s.alias_of.is_none());
        if let Ok(s) = system::SystemInfo::load_all() {
            self.sys = Some(s);
        }
        if self.tick % 2 == 1 || self.activity.is_none() {
            self.activity = Some(system::activity(10, system::ProcSort::Cpu));
        }
        if self.tick % 2 == 1 {
            self.refresh_checks();
            self.refresh_io();
        }
        match self.tab {
            Tab::Cleanup => {
                let before = self.candidates.len();
                self.candidates = prune::candidates(&self.cancel);
                if self.cursor >= self.candidates.len() {
                    self.cursor = self.candidates.len().saturating_sub(1);
                }
                let _ = before;
            }
            Tab::Quarantine => self.quarantine = prune::quarantine_items(),
            Tab::Net => self.net = Some(net::report()),
            _ => {}
        }
        self.record_history();
    }

    fn refresh_checks(&mut self) {
        let disks = disk::readings().map_err(|e| format!("{e:#}"));
        let sys = system::SystemInfo::load_all().map_err(|e| format!("{e:#}"));
        let net = net::report();
        let io_ok = self.io_rates.is_empty() || !matches!(self.tab, Tab::Health);
        let _ = io_ok;
        self.checks = doctor::check_with_live(
            &doctor::Thresholds::default(),
            &disks,
            &sys,
            &crate::smart::all(),
            &net,
            &doctor::Extra {
                baselines: None,
                live: None,
                io: &[],
                io_ok: true,
            },
        );
    }

    fn refresh_io(&mut self) {
        // io sampling blocks ~1s; only do it when the Net/IO data is
        // actually on screen, and keep the last good rates otherwise.
        if self.tab == Tab::Net {
            if let Ok(r) = disk_io::sample_rates(Duration::from_secs(1), &self.cancel) {
                self.io_rates = r;
            }
        }
    }

    #[cfg(unix)]
    fn draw(&mut self, out: &mut impl Write, prev: &mut Frame) -> std_io::Result<()> {
        let (cols, rows) = term_size();
        if cols != prev.cols || rows != prev.rows {
            *prev = Frame::new(cols, rows);
        }
        let mut f = Frame::new(cols, rows);
        self.draw_header(&mut f, cols);
        match self.tab {
            Tab::Overview => self.draw_overview(&mut f, cols, rows),
            Tab::Drives => self.draw_drives(&mut f, cols, rows),
            Tab::Processes => self.draw_processes(&mut f, cols, rows),
            Tab::Health => self.draw_health(&mut f, cols, rows),
            Tab::Cleanup => self.draw_cleanup(&mut f, cols, rows),
            Tab::Quarantine => self.draw_quarantine(&mut f, cols, rows),
            Tab::Net => self.draw_net(&mut f, cols, rows),
        }
        self.draw_footer(&mut f, cols, rows);
        if let Mode::Help = self.mode {
            self.draw_help(&mut f, cols, rows);
        }
        if let Mode::Confirm(_) = self.mode {
            self.draw_confirm(&mut f, cols, rows);
        }
        if let Mode::Filter = self.mode {
            self.draw_filter(&mut f, cols, rows);
        }
        if let Some((msg, color)) = &self.last_msg {
            let y = rows.saturating_sub(2);
            f.row(y, 0, &format!(" {msg}"), color);
        }
        f.flush(out, prev)
    }

    fn draw_header(&self, f: &mut Frame, cols: usize) {
        icon(f, 0, 0, Kind::Brand);
        f.row(0, 1, " nodewatch ", &Kind::Brand.marker().1);
        let mut x = 1 + " nodewatch ".chars().count();
        for t in Tab::all() {
            let active = t == self.tab;
            // Active tab uses its own kind colour, not a raw reverse
            // video: reverse video would paint the tab text with the
            // terminal's background, which reads as garbled text.
            let color = if active {
                format!("{C_BOLD};{}", t.kind().color())
            } else {
                C_DIM.into()
            };
            let label = format!(" {}:{} ", t.key(), t.label());
            f.row(0, x, &label, &color);
            x += label.chars().count();
            if x >= cols - 1 {
                break;
            }
        }
    }

    fn draw_footer(&self, f: &mut Frame, cols: usize, rows: usize) {
        let y = rows.saturating_sub(1);
        let line = " ↑/↓ move  Space select  1-7 tabs  r refresh  q quit  h help ";
        f.row(y, 0, &line[..line.len().min(cols)], C_DIM);
    }

    /// A progress bar whose fill uses one of the shared verdict kinds,
    /// so a 92% drive, a 92% CPU and a 92% temperature all read the
    /// same colour and the same icon everywhere.
    fn bar(&self, f: &mut Frame, x: usize, y: usize, pct: f64, width: usize) {
        let w = width.min(f.cols.saturating_sub(x));
        let filled = ((pct / 100.0) * w as f64).round() as usize;
        let (kind, glyph) = Kind::for_bar(pct);
        let mut s = String::new();
        for i in 0..w {
            s.push(if i < filled { glyph } else { '░' });
        }
        f.set(x, y, &s, &kind.body());
    }

    fn draw_overview(&self, f: &mut Frame, cols: usize, rows: usize) {
        let mut y = 2usize;
        let inner = cols.saturating_sub(2);
        // History sparklines (btop-style): one row per metric, drawn
        // from the rings filled by record_history().
        // Label and graph share the row: label at x=3, graph from x=16
        // (labels are ≤12 chars, so they never collide with the graph).
        let draw_hist = |f: &mut Frame, y: usize, label: &str, kind: Kind, ring: &Ring<f64>| {
            let vals: Vec<f64> = ring.iter().copied().collect();
            icon(f, 1, y, kind);
            f.row(y, 3, label, &kind.marker().1);
            let w = inner.saturating_sub(22).max(8);
            let cells = sparkline(&vals, w, kind);
            let mut x = 16;
            for (ch, col) in cells {
                f.set(x, y, &ch, &col);
                x += 1;
            }
            if let Some(last) = vals.last() {
                f.row(y, x + 1, &format!("{last:.1}"), &kind.body());
            }
        };
        if !self.hist_cpu.is_empty() {
            draw_hist(f, y, "CPU history", Kind::Cpu, &self.hist_cpu);
            y += 1;
        }
        if !self.hist_mem.is_empty() {
            draw_hist(f, y, "Mem history", Kind::Memory, &self.hist_mem);
            y += 1;
        }
        if !self.hist_load.is_empty() {
            draw_hist(f, y, "Load history", Kind::Load, &self.hist_load);
            y += 1;
        }
        if y > 2 {
            y += 1;
        }
        if let Some(s) = &self.sys {
            let mem_pct = s.mem_used_pct();
            icon(f, 1, y, Kind::Brand);
            f.row(
                y,
                2,
                &format!(
                    "{}  up {}",
                    clean(&s.hostname),
                    system::fmt_uptime(s.uptime_secs)
                ),
                &Kind::Brand.marker().1,
            );
            y += 1;
            icon(f, 1, y, Kind::Memory);
            f.row(y, 3, "Memory", &Kind::Memory.marker().1);
            self.bar(f, 10, y, mem_pct, (inner / 2).max(8));
            f.row(
                y,
                12 + (inner / 2).max(8),
                &format!(
                    "{mem_pct:.0}%  {} of {}",
                    human(s.mem.total.saturating_sub(s.mem.available)),
                    human(s.mem.total)
                ),
                &Kind::Memory.body(),
            );
            y += 1;
            if let Some(c) = self.activity.as_ref().and_then(|a| a.cpu_pct) {
                icon(f, 1, y, Kind::Cpu);
                f.row(y, 3, "CPU", &Kind::Cpu.marker().1);
                self.bar(f, 10, y, c, (inner / 2).max(8));
                f.row(
                    y,
                    12 + (inner / 2).max(8),
                    &format!("{c:.0}% busy now"),
                    &Kind::Cpu.body(),
                );
                y += 1;
            }
            if cfg!(unix) {
                icon(f, 1, y, Kind::Load);
                f.row(
                    y,
                    3,
                    &format!(
                        "Load {:.2} {:.2} {:.2}  ({} threads)",
                        s.load[0], s.load[1], s.load[2], s.cpu.threads
                    ),
                    &Kind::Load.body(),
                );
                y += 1;
            }
            y += 1;
            for (zone, c) in s.temps.iter().take(4) {
                icon(f, 1, y, Kind::Temp);
                f.row(
                    y,
                    3,
                    &format!("{}  {:.0}°C", system::sensor_label(zone), c),
                    &Kind::Temp.body(),
                );
                y += 1;
            }
        } else {
            icon(f, 1, y, Kind::Error);
            f.row(y, 3, "system readings unavailable", &Kind::Error.body());
            y += 1;
        }
        if !self.drives.is_empty() {
            y += 1;
            icon(f, 1, y, Kind::Drive);
            f.row(y, 3, "Drives", &Kind::Drive.marker().1);
            y += 1;
            for st in self.drives.iter().take(4) {
                icon(f, 1, y, Kind::Drive);
                f.row(y, 3, &clean(&st.mount.mountpoint), &Kind::Drive.body());
                self.bar(f, 18, y, st.used_pct(), (inner / 2).max(8));
                f.row(
                    y,
                    20 + (inner / 2).max(8),
                    &format!("{:.0}%", st.used_pct()),
                    &Kind::Drive.body(),
                );
                y += 1;
            }
        }
        if let Some((msg, _)) = &self.last_msg {
            let _ = msg;
        }
        let _ = rows;
    }

    fn draw_drives(&self, f: &mut Frame, cols: usize, rows: usize) {
        let mut y = 2;
        if let Some(err) = &self.drives_err {
            icon(f, 1, y, Kind::Error);
            f.row(
                y,
                3,
                &format!("could not read drives: {}", clean(err)),
                &Kind::Error.body(),
            );
            return;
        }
        let inner = cols.saturating_sub(2);
        for (i, st) in self.drives.iter().enumerate() {
            let sel = i == self.cursor;
            let pct = st.used_pct();
            let bar_w = (inner / 2).max(8);
            if sel {
                icon(f, 1, y, Kind::Selected);
            } else {
                icon(f, 1, y, Kind::Drive);
            }
            f.row(
                y,
                3,
                &format!("{:<28}", clean(&st.mount.mountpoint)),
                &Kind::Drive.body(),
            );
            self.bar(f, 32, y, pct, bar_w);
            f.row(
                y,
                34 + bar_w,
                &format!("{pct:.0}%  {} free of {}", human(st.avail), human(st.size)),
                &Kind::Drive.body(),
            );
            if let Some(ip) = st.inode_pct() {
                icon(f, 1, y + 1, Kind::Unknown);
                f.row(y + 1, 3, &format!("inodes {ip:.0}%"), &Kind::Unknown.body());
            }
            y += 2;
            if y >= rows - 2 {
                break;
            }
        }
    }

    fn draw_processes(&self, f: &mut Frame, cols: usize, rows: usize) {
        let mut y = 2;
        let rows_shown = self.process_rows();
        // Column header: the active sort column is marked.
        // Status line lives on the last row of the body (rows-2), which
        // is below every tab's content, so it never overwrites a row.
        // (The header is row 0 and the footer is the last row.)
        let hdr = format!(
            "{:>6}  {:>6}  {:>9}  {:<6}  {}  (sorted by {} {})",
            "CPU%",
            "MEM%",
            "RSS KB",
            "STATE",
            "NAME",
            self.sort.label(),
            if self.sort_desc { "↓" } else { "↑" }
        );
        icon(f, 1, y, Kind::Process);
        f.row(y, 3, &hdr, &Kind::Process.marker().1);
        y += 1;
        if !self.filter.is_empty() {
            icon(f, 1, y, Kind::Info);
            f.row(
                y,
                3,
                &format!("filter: {}", self.filter),
                &Kind::Info.body(),
            );
            y += 1;
        }
        if self.paused {
            icon(f, 1, y, Kind::Warn);
            f.row(y, 3, "paused — Space to resume", &Kind::Warn.body());
            y += 1;
        }
        if rows_shown.is_empty() {
            icon(f, 1, y, Kind::Info);
            f.row(
                y,
                3,
                if self.activity.is_none() {
                    "sampling…"
                } else {
                    "no processes match"
                },
                &Kind::Info.body(),
            );
            return;
        }
        for (i, p) in rows_shown.iter().enumerate() {
            let sel = i == self.cursor;
            if sel {
                icon(f, 1, y, Kind::Selected);
            } else {
                icon(f, 1, y, Kind::Process);
            }
            f.row(
                y,
                3,
                &format!(
                    "{:>6.1}  {:>6.1}  {:>9}  {:<6}  {}",
                    p.cpu_pct,
                    p.mem_pct,
                    p.rss_kb,
                    clean(&p.state),
                    clean(&p.name)
                ),
                &Kind::Process.body(),
            );
            y += 1;
            if y >= rows - 2 {
                break;
            }
        }
        if let Some(pid) = self.detail_pid {
            self.draw_detail(f, cols, rows, pid);
        }
    }

    fn draw_detail(&self, f: &mut Frame, cols: usize, rows: usize, pid: u32) {
        let w = 64usize.min(cols);
        let x0 = (cols.saturating_sub(w)) / 2;
        let y0 = rows.saturating_sub(8) / 2;
        let cmd = system::command_line(pid).unwrap_or_else(|| "?".into());
        let pid_s = pid.to_string();
        let lines: Vec<(&str, &str)> = vec![("pid", &pid_s), ("cmd", &cmd)];
        for i in 0..6 {
            let mut s = String::new();
            for _ in 0..w {
                s.push(' ');
            }
            f.set(
                x0,
                y0 + i,
                &s,
                &format!("{C_BOLD};{}", Kind::Process.color()),
            );
        }
        icon(f, x0 + 1, y0, Kind::Process);
        f.row(x0 + 3, y0, "process detail", &Kind::Process.marker().1);
        for (i, (k, v)) in lines.iter().enumerate() {
            f.row(
                x0 + 3,
                y0 + 1 + i,
                &format!("{k}: {}", shorten(v, w.saturating_sub(6))),
                &Kind::Process.body(),
            );
        }
        f.row(x0 + 3, y0 + 5, "Enter / Esc to close", C_DIM);
    }

    fn draw_health(&self, f: &mut Frame, cols: usize, rows: usize) {
        let mut y = 2;
        let _ = cols;
        if self.checks.is_empty() {
            icon(f, 1, y, Kind::Info);
            f.row(y, 3, "checking…", &Kind::Info.body());
            return;
        }
        let mut sorted: Vec<&Check> = self.checks.iter().collect();
        sorted.sort_by_key(|c| match c.severity {
            Severity::Crit => 0,
            Severity::Warn => 1,
            Severity::Unknown => 2,
            Severity::Ok => 3,
        });
        for (i, c) in sorted.iter().enumerate() {
            let sel = i == self.cursor;
            let kind = Kind::for_severity(c.severity);
            if sel {
                icon(f, 1, y, Kind::Selected);
            } else {
                icon(f, 1, y, kind);
            }
            f.row(y, 3, &format!("{:<24}", clean(&c.name)), &kind.body());
            let detail = clean(&c.detail);
            f.row(
                y,
                29,
                &shorten(&detail, cols.saturating_sub(30)),
                &kind.body(),
            );
            y += 1;
            if y >= rows - 2 {
                break;
            }
        }
    }

    fn draw_cleanup(&self, f: &mut Frame, cols: usize, rows: usize) {
        let mut y = 2;
        if self.candidates.is_empty() {
            icon(f, 1, y, Kind::Ok);
            f.row(
                y,
                3,
                "Nothing to clean — no stale caches or temporary folders found.",
                &Kind::Ok.body(),
            );
            return;
        }
        for (i, c) in self.candidates.iter().enumerate() {
            let sel = i == self.cursor;
            let marked = self.selected.contains(&i);
            let kind = Kind::for_candidate(&c.id);
            if sel {
                icon(f, 1, y, Kind::Selected);
            } else {
                icon(f, 1, y, kind);
            }
            let mark_col = if marked { kind.body() } else { C_DIM.into() };
            f.row(y, 3, if marked { "[x]" } else { "[ ]" }, &mark_col);
            let size = c.bytes.map(human).unwrap_or_else(|| "unknown".into());
            f.row(
                y,
                7,
                &format!(
                    "{size:>9}  {:<22} {}",
                    clean(&c.id),
                    shorten(&c.description, cols.saturating_sub(42))
                ),
                &kind.body(),
            );
            if sel {
                y += 1;
                f.row(y, 3, &clean(&c.consequence), C_DIM);
            }
            y += 1;
            if y >= rows - 2 {
                break;
            }
        }
    }

    fn draw_quarantine(&self, f: &mut Frame, _cols: usize, rows: usize) {
        let mut y = 2;
        if self.quarantine.is_empty() {
            icon(f, 1, y, Kind::Info);
            f.row(y, 3, "Quarantine is empty.", &Kind::Info.body());
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        for (i, q) in self.quarantine.iter().enumerate() {
            let sel = i == self.cursor;
            if sel {
                icon(f, 1, y, Kind::Selected);
            } else {
                icon(f, 1, y, Kind::Quarantined);
            }
            let age = q
                .quarantined_at
                .map(|ts| when::span((now - ts).max(0) as u64))
                .unwrap_or_else(|| "unknown age".into());
            let size = q.bytes.map(human).unwrap_or_else(|| "unknown".into());
            f.row(
                y,
                3,
                &format!("{size:>9}  {age:>7}  {}", clean(&q.name)),
                &Kind::Quarantined.body(),
            );
            y += 1;
            if y >= rows - 2 {
                break;
            }
        }
    }

    fn draw_net(&self, f: &mut Frame, cols: usize, rows: usize) {
        let mut y = 2;
        if let Some(r) = &self.net {
            if !r.sources_failed.is_empty() {
                icon(f, 1, y, Kind::Unknown);
                f.row(
                    y,
                    3,
                    &format!(
                        "not checked: {} could not be read",
                        r.sources_failed.join(", ")
                    ),
                    &Kind::Unknown.body(),
                );
                y += 1;
            }
            for u in &r.failed_units {
                icon(f, 1, y, Kind::FailedUnit);
                f.row(
                    y,
                    3,
                    &format!("failed unit: {}", clean(&u.unit)),
                    &Kind::FailedUnit.body(),
                );
                y += 1;
                if y >= rows - 2 {
                    break;
                }
            }
            for c_ in &r.containers {
                icon(f, 1, y, Kind::Container);
                f.row(
                    y,
                    3,
                    &format!("container: {}  {}", clean(&c_.name), clean(&c_.status)),
                    &Kind::Container.body(),
                );
                y += 1;
                if y >= rows - 2 {
                    break;
                }
            }
            for (i, l) in r.listeners.iter().enumerate() {
                let sel = i == self.cursor;
                let kind = Kind::for_proto(&l.proto);
                if sel {
                    icon(f, 1, y, Kind::Selected);
                } else {
                    icon(f, 1, y, kind);
                }
                f.row(
                    y,
                    3,
                    &format!(
                        "{:<5} {:<16}:{:>5}  {}",
                        l.proto,
                        clean(&l.addr),
                        l.port,
                        l.process.as_deref().unwrap_or("?")
                    ),
                    &kind.body(),
                );
                y += 1;
                if y >= rows - 2 {
                    break;
                }
            }
            if !self.io_rates.is_empty() {
                y += 1;
                icon(f, 1, y, Kind::Io);
                f.row(y, 3, "Drive I/O (last second)", &Kind::Io.marker().1);
                y += 1;
                for r_ in &self.io_rates {
                    icon(f, 1, y, Kind::Io);
                    f.row(
                        y,
                        3,
                        &format!(
                            "{:<10} {:>10}/s read  {:>10}/s write",
                            clean(&r_.device),
                            human((r_.read_kbs * 1024.0) as u64),
                            human((r_.write_kbs * 1024.0) as u64)
                        ),
                        &Kind::Io.body(),
                    );
                    if let Some((_, ring)) = self.hist_io.iter().find(|(d, _)| d == &r_.device) {
                        let vals: Vec<f64> = ring.iter().copied().collect();
                        let cells = sparkline(&vals, cols.saturating_sub(16).max(8), Kind::Io);
                        let mut x = 16;
                        for (ch, col) in cells {
                            f.set(x, y, &ch, &col);
                            x += 1;
                        }
                    }
                    y += 1;
                    if y >= rows - 2 {
                        break;
                    }
                }
            }
        } else {
            icon(f, 1, y, Kind::Info);
            f.row(y, 3, "loading…", &Kind::Info.body());
        }
    }

    fn draw_help(&self, f: &mut Frame, cols: usize, rows: usize) {
        let w = cols.min(72);
        let x0 = (cols.saturating_sub(w)) / 2;
        let y0 = rows.saturating_sub(26) / 2;
        // Every key row carries the icon + colour of what it acts on.
        let lines: Vec<(&str, Kind)> = vec![
            ("nodewatch watch — keys", Kind::Brand),
            ("", Kind::Info),
            (
                "1-7            switch tab (Overview, Drives, Processes,",
                Kind::Info,
            ),
            (
                "               Health, Cleanup, Quarantine, Net)",
                Kind::Info,
            ),
            ("↑ / ↓          move selection", Kind::Selected),
            ("PgUp/PgDn      jump by 10 rows", Kind::Selected),
            ("Home / End    first / last row", Kind::Selected),
            ("Space          pause / resume (Processes)", Kind::Process),
            (
                "← / →          cycle sort column (Processes)",
                Kind::Process,
            ),
            (
                "f              filter processes (Enter/Esc done)",
                Kind::Info,
            ),
            ("Enter          process detail (Processes)", Kind::Process),
            (
                "t / k          SIGTERM / SIGKILL selected (asks first)",
                Kind::Crit,
            ),
            ("+ / -          refresh interval ±1s", Kind::Info),
            (
                "Space          mark / unmark a cleanup item",
                Kind::TempFile,
            ),
            (
                "d              delete selected (asks twice, re-checks ids)",
                Kind::Crit,
            ),
            (
                "a              delete everything listed (asks twice)",
                Kind::Crit,
            ),
            (
                "Q              quarantine selected (asks twice)",
                Kind::Quarantined,
            ),
            (
                "u              restore the selected quarantined item",
                Kind::Quarantined,
            ),
            (
                "p              purge all quarantined items (asks twice)",
                Kind::Error,
            ),
            ("r              refresh now", Kind::Info),
            ("h / ?          this help", Kind::Info),
            ("q / Ctrl-C     quit", Kind::Info),
            ("", Kind::Info),
            (
                "Cleanup deletes only what `nodewatch prune` lists, by id,",
                Kind::Info,
            ),
            (
                "after a fresh listing. Quarantine moves stale /tmp items",
                Kind::Info,
            ),
            (
                "instead of deleting them; restore puts them back.",
                Kind::Info,
            ),
        ];
        for (i, (line, kind)) in lines.iter().enumerate() {
            let y = y0 + i;
            if y < rows {
                let mut s = String::new();
                for _ in 0..w {
                    s.push(' ');
                }
                f.set(x0, y, &s, &format!("{C_BOLD};{}", Kind::Info.color()));
                icon(f, x0 + 1, y, *kind);
                f.row(x0 + 3, y, line, &kind.body());
            }
        }
    }

    fn draw_filter(&self, f: &mut Frame, _cols: usize, rows: usize) {
        let y = rows.saturating_sub(2);
        icon(f, 1, y, Kind::Info);
        f.row(y, 3, &format!("/{}▌", self.filter), &Kind::Info.body());
    }

    fn draw_confirm(&self, f: &mut Frame, cols: usize, rows: usize) {
        let Mode::Confirm(action) = self.mode else {
            return;
        };
        let (title, body): (String, String) = match action {
            ConfirmAction::DeleteSelected => (
                "Delete selected cleanup items?".to_string(),
                format!(
                    "{} item(s) will be re-listed and deleted by id. This cannot be undone.",
                    self.selected.len()
                ),
            ),
            ConfirmAction::DeleteAll => (
                "Delete everything listed?".to_string(),
                format!(
                    "{} candidate(s) will be re-listed and deleted by id. This cannot be undone.",
                    self.candidates.len()
                ),
            ),
            ConfirmAction::QuarantineSelected => (
                "Move selected items into quarantine?".to_string(),
                format!(
                    "{} item(s) will be moved (not deleted) and can be restored.",
                    self.selected.len()
                ),
            ),
            ConfirmAction::RestoreSelected => (
                "Restore the selected quarantined item?".to_string(),
                "The item returns to its original location; nothing is overwritten.".to_string(),
            ),
            ConfirmAction::PurgeAll => (
                "Permanently purge all quarantined items?".to_string(),
                format!(
                    "{} item(s) will be permanently deleted. This cannot be undone.",
                    self.quarantine.len()
                ),
            ),
            ConfirmAction::SignalSelected => {
                let (pid, sig) = self.pending_signal.unwrap_or((0, 15));
                (
                    format!("Send {} to pid {pid}?", sig_name(sig)),
                    format!(
                        "{} will be sent to process {pid}. This can stop the process.",
                        sig_name(sig)
                    ),
                )
            }
        };
        let w = 64usize.min(cols);
        let x0 = (cols.saturating_sub(w)) / 2;
        let y0 = rows.saturating_sub(6) / 2;
        for i in 0..4 {
            let mut s = String::new();
            for _ in 0..w {
                s.push(' ');
            }
            f.set(
                x0,
                y0 + i,
                &s,
                &format!("{C_BOLD};{}", Kind::Confirm.color()),
            );
        }
        icon(f, x0 + 1, y0, Kind::Confirm);
        f.row(x0 + 3, y0, &title, &Kind::Confirm.marker().1);
        f.row(x0 + 3, y0 + 1, &body, &Kind::Confirm.body());
        f.row(
            x0 + 3,
            y0 + 2,
            "y = yes, n / Esc = cancel",
            &Kind::Confirm.body(),
        );
        f.row(x0 + 3, y0 + 3, "Re-checked right before acting.", C_DIM);
    }

    /// Status line, always in a kind's colour: success, error or info.
    fn msg(&mut self, text: String, kind: Kind) {
        self.last_msg = Some((text, kind.body()));
    }

    fn do_delete(&mut self, ids: &[String], quarantine: bool) {
        // Re-list and re-select by id: the list may have changed since
        // the screen was drawn. This mirrors `nodewatch prune --apply`.
        let fresh = prune::candidates(&self.cancel);
        let want = if ids.is_empty() {
            fresh.iter().map(|c| c.id.clone()).collect::<Vec<_>>()
        } else {
            ids.to_vec()
        };
        let chosen = match prune::select(fresh, &want) {
            Ok(c) => c,
            Err(id) => {
                self.msg(
                    format!("{id} is not listed any more — nothing deleted"),
                    Kind::Error,
                );
                return;
            }
        };
        if chosen.is_empty() {
            self.msg("nothing selected".into(), Kind::Info);
            return;
        }
        let applied = prune::apply_all(&chosen, prune::Caller::Cli, &self.cancel, quarantine);
        let deleted = applied.results.iter().filter(|r| r.deleted).count();
        let skipped = applied.results.len() - deleted;
        self.msg(
            format!(
                "{} deleted{}",
                deleted,
                if skipped > 0 {
                    format!(", {skipped} skipped")
                } else {
                    String::new()
                }
            ),
            if skipped == 0 {
                Kind::Success
            } else {
                Kind::Warn
            },
        );
        self.selected.clear();
        self.candidates = prune::candidates(&self.cancel);
    }

    fn do_restore(&mut self) {
        let Some(q) = self.quarantine.get(self.cursor) else {
            return;
        };
        match state::restore(&q.name) {
            Ok(dest) => {
                self.msg(format!("restored to {}", dest.display()), Kind::Success);
                self.quarantine = prune::quarantine_items();
            }
            Err(e) => self.msg(format!("restore failed: {e:#}"), Kind::Error),
        }
    }

    fn do_purge(&mut self) {
        let names: Vec<String> = self.quarantine.iter().map(|q| q.name.clone()).collect();
        if names.is_empty() {
            return;
        }
        let applied = prune::purge_quarantine(&names, prune::Caller::Cli, &self.cancel);
        let done = applied.results.iter().filter(|r| r.deleted).count();
        self.msg(
            format!("purged {done} of {} quarantined item(s)", names.len()),
            Kind::Success,
        );
        self.quarantine = prune::quarantine_items();
    }

    /// Send a signal to a process, only after the confirm dialog.
    #[cfg(unix)]
    fn do_signal(&mut self, pid: u32, sig: i32) {
        let name = sig_name(sig);
        let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
        if rc == 0 {
            self.msg(format!("sent {name} to pid {pid}"), Kind::Success);
        } else {
            self.msg(
                format!(
                    "could not signal pid {pid}: {}",
                    std_io::Error::last_os_error()
                ),
                Kind::Error,
            );
        }
        self.pending_signal = None;
    }

    /// Non-Unix (Windows): no signal layer, so report it and do nothing.
    #[cfg(not(unix))]
    fn do_signal(&mut self, _pid: u32, _sig: i32) {
        self.msg(
            "signals are not supported on this platform".into(),
            Kind::Error,
        );
    }

    fn handle(&mut self, key: Key, out: &mut impl Write) {
        match self.mode {
            Mode::Filter => {
                match key {
                    Key::Enter | Key::Esc => self.mode = Mode::Normal,
                    Key::Backspace => {
                        self.filter.pop();
                    }
                    Key::Char(c) => {
                        if !c.is_control() {
                            self.filter.push(c);
                        }
                    }
                    Key::Quit => {}
                    _ => {}
                }
                return;
            }
            Mode::Detail => {
                if matches!(key, Key::Enter | Key::Esc | Key::Quit) {
                    self.detail_pid = None;
                    self.mode = Mode::Normal;
                }
                return;
            }
            Mode::Confirm(action) => {
                match key {
                    Key::Yes => {
                        self.mode = Mode::Normal;
                        match action {
                            ConfirmAction::DeleteSelected => {
                                let ids: Vec<String> = self
                                    .selected
                                    .iter()
                                    .filter_map(|&i| self.candidates.get(i).map(|c| c.id.clone()))
                                    .collect();
                                self.do_delete(&ids, false);
                            }
                            ConfirmAction::DeleteAll => self.do_delete(&[], false),
                            ConfirmAction::QuarantineSelected => {
                                let ids: Vec<String> = self
                                    .selected
                                    .iter()
                                    .filter_map(|&i| self.candidates.get(i).map(|c| c.id.clone()))
                                    .collect();
                                self.do_delete(&ids, true);
                            }
                            ConfirmAction::RestoreSelected => self.do_restore(),
                            ConfirmAction::PurgeAll => self.do_purge(),
                            ConfirmAction::SignalSelected => {
                                if let Some((pid, sig)) = self.pending_signal {
                                    self.do_signal(pid, sig);
                                }
                            }
                        }
                    }
                    Key::No | Key::Esc | Key::Quit => {
                        self.mode = Mode::Normal;
                        self.pending_signal = None;
                    }
                    _ => {}
                }
                return;
            }
            Mode::Help => {
                if matches!(key, Key::Help | Key::Esc | Key::Quit) {
                    self.mode = Mode::Normal;
                }
                return;
            }
            Mode::Normal => {}
        }
        match key {
            Key::Quit | Key::CtrlC => {
                let _ = write!(out, "{ESC}[?25h");
                std::process::exit(0);
            }
            Key::Help | Key::Char('?') => self.mode = Mode::Help,
            Key::Digit(d) => {
                if let Some(tab) = Tab::all().into_iter().nth((d as usize).saturating_sub(1)) {
                    self.tab = tab;
                    self.cursor = 0;
                    self.selected.clear();
                }
            }
            Key::Refresh => self.refresh(),
            Key::Char('+') => {
                self.interval =
                    Duration::from_secs(self.interval.as_secs().saturating_add(1).max(1));
                self.msg(
                    format!("refresh every {}s", self.interval.as_secs()),
                    Kind::Info,
                );
            }
            Key::Char('-') => {
                let s = self.interval.as_secs().saturating_sub(1).max(1);
                self.interval = Duration::from_secs(s);
                self.msg(format!("refresh every {s}s"), Kind::Info);
            }
            Key::Up => self.cursor = self.cursor.saturating_sub(1),
            Key::Down => self.cursor = self.cursor.saturating_add(1),
            Key::PageUp => self.cursor = self.cursor.saturating_sub(10),
            Key::PageDown => self.cursor += 10,
            Key::Home => self.cursor = 0,
            Key::End => self.cursor = usize::MAX,
            Key::WheelUp => self.cursor = self.cursor.saturating_sub(3),
            Key::WheelDown => self.cursor += 3,
            Key::Click(_, y) => {
                if y >= 2 {
                    self.cursor = y - 2;
                }
            }
            Key::Left => {
                if self.tab == Tab::Processes {
                    self.sort = self.sort.prev();
                    self.cursor = 0;
                }
            }
            Key::Right => {
                if self.tab == Tab::Processes {
                    self.sort = self.sort.next();
                    self.cursor = 0;
                }
            }
            Key::Space => {
                if self.tab == Tab::Processes {
                    self.paused = !self.paused;
                    self.msg(
                        if self.paused { "paused" } else { "resumed" }.into(),
                        Kind::Info,
                    );
                } else if self.tab == Tab::Cleanup && self.cursor < self.candidates.len() {
                    if self.selected.remove(&self.cursor) {
                    } else {
                        self.selected.insert(self.cursor);
                    }
                }
            }
            Key::Enter => {
                if self.tab == Tab::Processes {
                    if let Some(p) = self.process_rows().get(self.cursor) {
                        self.detail_pid = Some(p.pid);
                        self.mode = Mode::Detail;
                    }
                }
            }
            Key::Char('f') => {
                if self.tab == Tab::Processes {
                    self.mode = Mode::Filter;
                }
            }
            Key::Char('t') => {
                if self.tab == Tab::Processes {
                    if let Some(p) = self.process_rows().get(self.cursor) {
                        self.pending_signal = Some((p.pid, 15));
                        self.mode = Mode::Confirm(ConfirmAction::SignalSelected);
                    }
                }
            }
            Key::Char('k') => {
                if self.tab == Tab::Processes {
                    if let Some(p) = self.process_rows().get(self.cursor) {
                        self.pending_signal = Some((p.pid, 9));
                        self.mode = Mode::Confirm(ConfirmAction::SignalSelected);
                    }
                }
            }
            Key::Delete => {
                if self.tab == Tab::Cleanup && !self.selected.is_empty() {
                    self.mode = Mode::Confirm(ConfirmAction::DeleteSelected);
                }
            }
            // `q` quits everywhere (Quit key); `a` deletes everything
            // listed, `Q` quarantines the selection instead.
            Key::Char('a') => {
                if self.tab == Tab::Cleanup && !self.candidates.is_empty() {
                    self.mode = Mode::Confirm(ConfirmAction::DeleteAll);
                }
            }
            Key::Char('Q') => {
                if self.tab == Tab::Cleanup && !self.candidates.is_empty() {
                    self.mode = Mode::Confirm(ConfirmAction::QuarantineSelected);
                }
            }
            Key::Restore => {
                if self.tab == Tab::Quarantine && !self.quarantine.is_empty() {
                    self.mode = Mode::Confirm(ConfirmAction::RestoreSelected);
                }
            }
            Key::Purge => {
                if self.tab == Tab::Quarantine && !self.quarantine.is_empty() {
                    self.mode = Mode::Confirm(ConfirmAction::PurgeAll);
                }
            }
            _ => {}
        }
    }
}

/// Run the TUI. Returns true if it ran (terminal present), false if the
/// caller should fall back to plain streaming.
#[cfg(unix)]
pub fn run(interval: Duration) -> bool {
    if !std_io::stdin().is_terminal() || !std_io::stdout().is_terminal() {
        return false;
    }
    let _raw = match enter_raw() {
        Some(r) => r,
        None => return false,
    };
    let mut out = std_io::stdout().lock();
    // Enable SGR mouse reporting (wheel + clicks) and hide the cursor.
    let _ = write!(out, "{ESC}[?25l{ESC}[?1000h{ESC}[?1006h{ESC}[2J{ESC}[H");
    let _ = out.flush();
    let mut app = App::new(interval);
    let mut prev = Frame::new(80, 24);
    app.refresh();
    let deadline = Instant::now();
    let mut last_draw = Instant::now();
    loop {
        if app.cancel.load(Ordering::Relaxed) {
            break;
        }
        let _ = deadline;
        if last_draw.elapsed() >= Duration::from_millis(120) {
            app.draw(&mut out, &mut prev).ok();
            last_draw = Instant::now();
        }
        let now = Instant::now();
        let poll = app.interval.saturating_sub(now.duration_since(last_draw));
        let key = read_key(poll.min(Duration::from_millis(250)));
        match key {
            Some(k) => {
                let need_refresh = matches!(k, Key::Digit(_) | Key::Refresh);
                app.handle(k, &mut out);
                if need_refresh {
                    app.refresh();
                }
            }
            None => {
                // Timed out: refresh on the interval boundary.
                if Instant::now().duration_since(last_draw) >= app.interval {
                    app.refresh();
                }
            }
        }
    }
    let _ = write!(out, "{ESC}[?1000l{ESC}[?1006l{ESC}[?25h{ESC}[2J{ESC}[H");
    let _ = out.flush();
    true
}

/// Non-Unix (Windows): no raw-mode/poll terminal layer, so the TUI is
/// unavailable; the caller falls back to streaming.
#[cfg(not(unix))]
pub fn run(_interval: Duration) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_kinds() -> [Kind; 25] {
        [
            Kind::Brand,
            Kind::Memory,
            Kind::Cpu,
            Kind::Load,
            Kind::Temp,
            Kind::Drive,
            Kind::Process,
            Kind::Ok,
            Kind::Unknown,
            Kind::Warn,
            Kind::Crit,
            Kind::TempFile,
            Kind::GoCache,
            Kind::DockerCache,
            Kind::Cache,
            Kind::Quarantined,
            Kind::Tcp,
            Kind::Udp,
            Kind::FailedUnit,
            Kind::Container,
            Kind::Io,
            Kind::Selected,
            Kind::Success,
            Kind::Error,
            Kind::Confirm,
        ]
    }

    #[test]
    fn every_kind_has_a_distinct_icon_and_colour() {
        // The TUI's contract: same thing, same icon+colour; different
        // things, different icon and colour. Info is the fallback and
        // shares with nothing either.
        let kinds = all_kinds();
        let mut icons = std::collections::HashSet::new();
        let mut colours = std::collections::HashSet::new();
        for k in kinds {
            assert!(icons.insert(k.icon()), "duplicate icon for {k:?}");
            assert!(colours.insert(k.color()), "duplicate colour for {k:?}");
        }
        assert!(!icons.contains(Kind::Info.icon()));
        assert!(!colours.contains(&Kind::Info.color()));
    }

    #[test]
    fn candidate_and_proto_kinds_are_stable() {
        assert_eq!(Kind::for_candidate("tmp:.tmpabc"), Kind::TempFile);
        assert_eq!(Kind::for_candidate("go-build-cache"), Kind::GoCache);
        assert_eq!(Kind::for_candidate("docker-build-cache"), Kind::DockerCache);
        assert_eq!(Kind::for_candidate("other"), Kind::Cache);
        assert_eq!(Kind::for_proto("tcp"), Kind::Tcp);
        assert_eq!(Kind::for_proto("tcp6"), Kind::Tcp);
        assert_eq!(Kind::for_proto("udp"), Kind::Udp);
        assert_eq!(Kind::for_proto("udp6"), Kind::Udp);
        assert_eq!(Kind::for_severity(Severity::Crit), Kind::Crit);
        assert_eq!(Kind::for_severity(Severity::Ok), Kind::Ok);
    }

    #[test]
    fn bars_use_verdict_kinds() {
        assert_eq!(Kind::for_bar(95.0).0, Kind::Crit);
        assert_eq!(Kind::for_bar(85.0).0, Kind::Warn);
        assert_eq!(Kind::for_bar(10.0).0, Kind::Ok);
    }

    #[test]
    fn sparkline_maps_values_to_block_glyphs() {
        let cells = sparkline(&[0.0, 50.0, 100.0], 3, Kind::Cpu);
        assert_eq!(cells.len(), 3);
        assert_eq!(cells[0].0, " ");
        assert_eq!(cells[1].0, "\u{2584}"); // 50% rounds to 4/8
        assert_eq!(cells[2].0, "\u{2588}");
        assert!(cells.iter().all(|(_, c)| c == &Kind::Cpu.body()));
        assert!(sparkline(&[], 4, Kind::Cpu).is_empty());
    }

    #[test]
    fn spark_char_clamps_and_keeps_order() {
        assert!(spark_char(0.0) <= spark_char(0.5));
        assert!(spark_char(0.5) <= spark_char(1.0));
        assert_eq!(spark_char(2.0), '\u{2588}');
        assert_eq!(spark_char(-1.0), ' ');
    }
}
