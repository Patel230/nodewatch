//! Interactive TUI: drive gauges + top dirs, refresh on a timer.
//! Keys: q quit · r refresh · 1-4 select drive.

use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame, Terminal,
};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::disk::{human, Stats};
use crate::prune::Candidate;
use crate::render::gauge_line;
use crate::system::ProcSampler;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Disks,
    System,
    Procs,
}

type TopDirs = Vec<(String, u64)>; // (path, bytes)

/// How long a finished walk stays current before the timer repeats it. A walk
/// can take minutes and read a whole drive's metadata; `r` forces one.
const SCAN_TTL: Duration = Duration::from_secs(300);

/// A top-dirs walk running in the background. Dropping it stops the walk.
struct DirScan {
    mount: String,
    started: Instant,
    cancel: Arc<AtomicBool>,
    rx: Receiver<Result<TopDirs, String>>,
}

impl DirScan {
    fn start(mount: String) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let (root, stop) = (mount.clone(), cancel.clone());
        std::thread::spawn(move || {
            let _ = match crate::disk::top_dirs_cancellable(&root, 12, &stop) {
                Ok(Some(d)) => tx.send(Ok(d.into_iter().map(|x| (x.path, x.bytes)).collect())),
                Ok(None) => return, // cancelled, nobody is listening
                Err(e) => tx.send(Err(format!("{e:#}"))),
            };
        });
        Self {
            mount,
            started: Instant::now(),
            cancel,
            rx,
        }
    }
}

impl Drop for DirScan {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// The last finished walk of one mount.
struct ScanResult {
    at: Instant,
    dirs: Result<TopDirs, String>,
}

struct App {
    stats: Vec<Stats>,
    selected: usize,
    interval: Duration,
    last: Instant,
    message: String,
    scan: Option<DirScan>, // at most one walk at a time
    scanned: HashMap<String, ScanResult>,
    tab: Tab,
    sys: Option<crate::system::SystemInfo>,
    sampler: ProcSampler,
    procs: Option<Vec<crate::system::ProcStat>>, // None until measured
    ios: Vec<crate::system::IoStat>,
    cmd_line: String,
    cmd_output: Vec<String>,
    cmd_focus: bool,
    /// Listed by `:prune --apply` and waiting for a typed "yes".
    pending_prune: Option<Vec<Candidate>>,
    /// Confirmed; deleted once the screen says so.
    deleting: Option<Vec<Candidate>>,
}

impl App {
    fn new(interval: u64) -> Self {
        Self {
            stats: Vec::new(),
            selected: 0,
            interval: Duration::from_secs(interval.max(1)),
            last: Instant::now(),
            message: String::new(),
            scan: None,
            scanned: HashMap::new(),
            tab: Tab::Disks,
            sys: None,
            sampler: ProcSampler::new(),
            procs: None,
            ios: Vec::new(),
            cmd_line: String::new(),
            cmd_output: Vec::new(),
            cmd_focus: false,
            pending_prune: None,
            deleting: None,
        }
    }

    /// Refresh the fast readings, and start a top-dirs walk if one is due.
    fn refresh(&mut self) {
        self.stats = crate::disk::all_stats().unwrap_or_default();
        if self.selected >= self.stats.len() {
            self.selected = 0;
        }
        self.last = Instant::now();
        self.sys = crate::system::SystemInfo::load_all().ok();
        if let Some(procs) = self.sampler.sample(20) {
            self.procs = Some(procs);
        }
        self.ios = crate::system::disk_io();
        self.ensure_scan(false);
    }

    fn selected_mount(&self) -> Option<&str> {
        self.stats
            .get(self.selected)
            .map(|st| st.mount.mountpoint.as_str())
    }

    /// Make sure the selected drive's top dirs are current or being walked.
    /// Never starts a second walk of a drive that is already being walked, and
    /// stops the walk of a drive that is no longer selected.
    fn ensure_scan(&mut self, force: bool) {
        if self.tab != Tab::Disks {
            return;
        }
        let Some(mount) = self.selected_mount().map(str::to_string) else {
            return;
        };
        if self.scan.as_ref().is_some_and(|s| s.mount == mount) {
            return;
        }
        let fresh = self
            .scanned
            .get(&mount)
            .is_some_and(|r| r.at.elapsed() < SCAN_TTL);
        self.scan = if fresh && !force {
            None
        } else {
            Some(DirScan::start(mount))
        };
    }

    fn run_command(&mut self, input: &str) {
        let input = input.trim();
        let (name, rest) = match input.split_once(char::is_whitespace) {
            Some((n, r)) => (n, r.trim()),
            None => (input, ""),
        };
        let args: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
        self.cmd_line.clear();
        self.cmd_focus = false;
        match name {
            "q" | "quit" => { /* handled by caller */ }
            "clear" => {
                self.cmd_output.clear();
            }
            "prune" if args.iter().any(|a| a == "--apply") => {
                self.ask_prune(crate::prune::candidates());
            }
            _ => match crate::commands::run(name, &args) {
                Ok(text) => {
                    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
                    lines.insert(0, format!("$ {input}"));
                    self.cmd_output = lines;
                }
                Err(e) => self.cmd_output = vec![format!("$ {input}"), format!("error: {e:#}")],
            },
        }
    }

    /// Show what would be deleted and wait for an answer.
    fn ask_prune(&mut self, cands: Vec<Candidate>) {
        self.set_output(&crate::commands::prune_list_text(&cands));
        if !cands.is_empty() {
            self.pending_prune = Some(cands);
            self.cmd_focus = true;
        }
    }

    /// Delete the listed candidates only if the answer is exactly "yes".
    fn answer_prune(&mut self, cands: Vec<Candidate>, answer: &str) {
        self.cmd_line.clear();
        self.cmd_focus = false;
        if answer.trim() == "yes" {
            self.set_output(&format!("deleting {} items…", cands.len()));
            self.deleting = Some(cands);
        } else {
            self.set_output("prune cancelled — nothing deleted");
        }
    }

    /// Carry out a confirmed prune. Blocks until done; true if it ran.
    fn run_delete(&mut self) -> bool {
        let Some(cands) = self.deleting.take() else {
            return false;
        };
        self.set_output(&crate::commands::prune_apply_text(&cands));
        true
    }

    fn set_output(&mut self, text: &str) {
        self.cmd_output = text.lines().map(|l| l.to_string()).collect();
    }

    fn poll_scan(&mut self) {
        let Some(scan) = &self.scan else { return };
        let dirs = match scan.rx.try_recv() {
            Ok(dirs) => dirs,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("scan stopped unexpectedly".into()),
        };
        let at = Instant::now();
        self.scanned
            .insert(scan.mount.clone(), ScanResult { at, dirs });
        self.scan = None;
    }
}

pub fn run(interval: u64) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut term = Terminal::new(backend)?;
    let mut app = App::new(interval);
    app.refresh();
    let res = run_loop(&mut term, &mut app);
    disable_raw_mode()?;
    execute!(stdout, LeaveAlternateScreen)?;
    res
}

fn run_loop(term: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    loop {
        app.poll_scan();
        term.draw(|f| draw(f, app))?;
        if app.run_delete() {
            // Keys pressed meanwhile were not meant for the normal screen,
            // where Esc quits.
            while event::poll(Duration::ZERO)? {
                event::read()?;
            }
            app.refresh();
            continue;
        }
        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Release {
                    continue;
                }
                if app.cmd_focus {
                    match k.code {
                        KeyCode::Esc => {
                            if let Some(cands) = app.pending_prune.take() {
                                app.answer_prune(cands, "");
                            }
                            app.cmd_focus = false;
                            app.cmd_line.clear();
                        }
                        KeyCode::Enter => {
                            let input = app.cmd_line.clone();
                            if let Some(cands) = app.pending_prune.take() {
                                app.answer_prune(cands, &input);
                                continue;
                            }
                            // ':' was consumed to enter command mode, so the
                            // line itself never contains the leading colon.
                            if input.trim() == "q" || input.trim() == "quit" {
                                return Ok(());
                            }
                            app.run_command(&input);
                        }
                        KeyCode::Backspace => {
                            app.cmd_line.pop();
                        }
                        KeyCode::Char(c) => {
                            app.cmd_line.push(c);
                        }
                        _ => {}
                    }
                    continue;
                }
                match k.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char(':') => {
                        app.cmd_focus = true;
                        app.cmd_line.clear();
                    }
                    KeyCode::Char('r') => {
                        app.refresh();
                        app.ensure_scan(true);
                        app.message = "refreshed".into();
                    }
                    KeyCode::Char('j') | KeyCode::Down => {
                        if !app.stats.is_empty() {
                            app.selected = (app.selected + 1) % app.stats.len();
                            app.refresh();
                        }
                    }
                    KeyCode::Char('k') | KeyCode::Up => {
                        if !app.stats.is_empty() {
                            app.selected = app.selected.saturating_sub(1);
                            app.refresh();
                        }
                    }
                    KeyCode::Char('1') => {
                        app.tab = Tab::Disks;
                        app.refresh();
                    }
                    KeyCode::Char('2') => {
                        app.tab = Tab::System;
                        app.refresh();
                    }
                    KeyCode::Char('3') => {
                        app.tab = Tab::Procs;
                        app.refresh();
                    }
                    KeyCode::Char('4') => {
                        if !app.stats.is_empty() {
                            app.selected = (app.selected + 1) % app.stats.len();
                            app.refresh();
                        }
                    }
                    KeyCode::Char(c @ '5'..='9') => {
                        let i = (c as usize) - ('1' as usize);
                        if i < app.stats.len() {
                            app.selected = i;
                            app.refresh();
                        }
                    }
                    _ => {}
                }
            }
        }
        if app.last.elapsed() >= app.interval {
            app.refresh();
        }
    }
}

fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    let show_output = !app.cmd_output.is_empty() || app.cmd_focus;
    let constraints: Vec<Constraint> = if app.pending_prune.is_some() {
        // Give the list being confirmed as much room as possible.
        vec![
            Constraint::Length(1),
            Constraint::Percentage(20),
            Constraint::Min(3),
            Constraint::Length(1),
        ]
    } else if show_output {
        vec![
            Constraint::Length(1),
            Constraint::Percentage(35),
            Constraint::Percentage(35),
            Constraint::Length(1),
        ]
    } else {
        vec![
            Constraint::Length(1),
            Constraint::Percentage(60),
            Constraint::Percentage(35),
            Constraint::Length(1),
        ]
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let tab_name = match app.tab {
        Tab::Disks => "1 Disks",
        Tab::System => "2 System",
        Tab::Procs => "3 Processes",
    };
    f.render_widget(
        Paragraph::new(format!(
            "nodewatch · {tab_name}   (1 disks · 2 system · 3 procs)"
        ))
        .style(
            Style::default()
                .add_modifier(Modifier::BOLD)
                .fg(Color::Cyan),
        ),
        chunks[0],
    );

    if show_output {
        match app.tab {
            Tab::Disks => draw_disks(f, app, chunks[1], None),
            Tab::System => draw_system(f, app, chunks[1]),
            Tab::Procs => draw_procs(f, app, chunks[1], chunks[1]),
        }
        let items: Vec<ListItem> = app
            .cmd_output
            .iter()
            .map(|l| ListItem::new(l.clone()))
            .collect();
        let hidden = items
            .len()
            .saturating_sub(chunks[2].height.saturating_sub(2) as usize);
        let title = match (&app.pending_prune, hidden) {
            (None, _) => " output ".to_string(),
            (Some(_), 0) => " delete these? ".to_string(),
            (Some(_), n) => {
                format!(" delete these? ({n} more not shown — `nodewatch prune` lists all) ")
            }
        };
        f.render_widget(
            List::new(items).block(Block::default().borders(Borders::ALL).title(title)),
            chunks[2],
        );
    } else {
        match app.tab {
            Tab::Disks => draw_disks(f, app, chunks[1], Some(chunks[2])),
            Tab::System => draw_system(f, app, chunks[1]),
            Tab::Procs => draw_procs(f, app, chunks[1], chunks[2]),
        }
    }

    let footer = if app.deleting.is_some() {
        "deleting… this can take minutes and cannot be cancelled".to_string()
    } else if app.pending_prune.is_some() {
        format!(
            "type yes + Enter to DELETE, Esc to cancel: {}",
            app.cmd_line
        )
    } else if app.cmd_focus {
        format!(":{}", app.cmd_line)
    } else {
        format!(
            ": command · q quit · r refresh · j/k select · {interval}s auto-refresh",
            interval = app.interval.as_secs()
        )
    };
    f.render_widget(
        Paragraph::new(footer).style(Style::default().fg(Color::DarkGray)),
        chunks[3],
    );
}

fn draw_disks(f: &mut Frame, app: &App, top_area: Rect, bottom_area: Option<Rect>) {
    // Drive gauges
    let mut lines: Vec<Line> = Vec::new();
    for (i, st) in app.stats.iter().enumerate() {
        let sel = i == app.selected;
        let style = if sel {
            Style::default()
                .add_modifier(Modifier::BOLD)
                .fg(Color::Cyan)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(if sel { "▶ " } else { "  " }, style),
            Span::styled(gauge_line(st), style),
        ]));
    }
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" drives (j/k select) "),
        ),
        top_area,
    );

    // Top dirs for selected drive
    let mount = app.selected_mount();
    let result = mount.and_then(|m| app.scanned.get(m));
    let scan = app
        .scan
        .as_ref()
        .filter(|s| Some(s.mount.as_str()) == mount);
    let items: Vec<ListItem> = match result.map(|r| &r.dirs) {
        Some(Ok(dirs)) => dirs
            .iter()
            .map(|(p, b)| ListItem::new(format!("{:>10}  {p}", human(*b))))
            .collect(),
        Some(Err(e)) => vec![ListItem::new(format!("scan failed: {e}"))],
        None => Vec::new(),
    };
    let status = match (scan, result) {
        (Some(s), _) => format!("(scanning… {}s) ", s.started.elapsed().as_secs()),
        (None, Some(r)) => format!("(scanned {}s ago) ", r.at.elapsed().as_secs()),
        (None, None) => String::new(),
    };
    let title = format!(" top dirs — {} {status}", mount.unwrap_or("no drive"));
    if let Some(bottom_area) = bottom_area {
        f.render_widget(
            List::new(items).block(Block::default().borders(Borders::ALL).title(title)),
            bottom_area,
        );
    }
}

fn draw_system(f: &mut Frame, app: &App, area: Rect) {
    let Some(sys) = &app.sys else {
        f.render_widget(
            Paragraph::new("collecting…").block(Block::default().borders(Borders::ALL)),
            area,
        );
        return;
    };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(format!(
        "{}  ·  {}  ·  kernel {}  ·  up {}",
        sys.hostname,
        sys.os,
        sys.kernel,
        crate::system::fmt_uptime(sys.uptime_secs)
    )));
    lines.push(Line::from(format!(
        "load {:>5.2} {:>5.2} {:>5.2}",
        sys.load[0], sys.load[1], sys.load[2]
    )));
    lines.push(Line::from(format!(
        "CPU {}  {} cores / {} threads  (max {:.0} MHz, since-boot usage {:.0}%)",
        sys.cpu.model, sys.cpu.cores, sys.cpu.threads, sys.cpu.max_mhz, sys.cpu.usage_pct
    )));
    for (zone, t) in &sys.temps {
        lines.push(Line::from(format!("temp {zone}: {t:.0}°C")));
    }
    lines.push(Line::from(format!(
        "RAM  {} used / {} total  (free {}, avail {}, cache {})",
        crate::disk::human(sys.mem.used),
        crate::disk::human(sys.mem.total),
        crate::disk::human(sys.mem.free),
        crate::disk::human(sys.mem.available),
        crate::disk::human(sys.mem.cached)
    )));
    if sys.swap.total > 0 {
        lines.push(Line::from(format!(
            "SWAP {} used / {} total",
            crate::disk::human(sys.swap.used),
            crate::disk::human(sys.swap.total)
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("devices:"));
    for d in &sys.devices {
        lines.push(Line::from(format!(
            "  {:<10} {:>9}  {:<5} {:<34} serial={}  wear={}  temp={}",
            d.name,
            crate::disk::human(d.size_bytes),
            d.transport,
            d.model,
            d.serial,
            d.wear_label(),
            d.temp_label()
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("disk IO (since boot):"));
    for io in &app.ios {
        lines.push(Line::from(format!(
            "  {:<10} {:>9} read  {:>9} write  ({} reads / {} writes)",
            io.device,
            crate::disk::human(io.read_bytes),
            crate::disk::human(io.write_bytes),
            io.reads,
            io.writes
        )));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" system ")),
        area,
    );
}

fn draw_procs(f: &mut Frame, app: &App, top_area: Rect, _bottom: Rect) {
    let title = match app.procs {
        Some(_) => " top processes (CPU now, 100% = one core) ",
        None => " top processes (measuring…) ",
    };
    let items: Vec<ListItem> = app
        .procs
        .iter()
        .flatten()
        .map(|p| {
            ListItem::new(format!(
                "{:>7}  {:>6.1}% cpu  {:>5.1}% mem  {:>8}  {:<28} [{}]",
                p.pid,
                p.cpu_pct,
                p.mem_pct,
                crate::disk::human(p.rss_kb * 1024),
                p.name,
                p.state
            ))
        })
        .collect();
    f.render_widget(
        List::new(items).block(Block::default().borders(Borders::ALL).title(title)),
        top_area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Mount;
    use crate::prune::Action;

    fn app_with_drives(mounts: &[&str]) -> App {
        let mut app = App::new(3);
        app.stats = mounts
            .iter()
            .map(|m| Stats {
                mount: Mount {
                    device: "/dev/x".into(),
                    mountpoint: m.to_string(),
                    fstype: "ext4".into(),
                    options: String::new(),
                },
                size: 100,
                used: 10,
                avail: 90,
                inodes: 0,
                inodes_used: 0,
            })
            .collect();
        app
    }

    /// A walk that only finishes when the test sends its result.
    fn slow_scan(mount: &str) -> (std::sync::mpsc::Sender<Result<TopDirs, String>>, DirScan) {
        let (tx, rx) = std::sync::mpsc::channel();
        let scan = DirScan {
            mount: mount.into(),
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            rx,
        };
        (tx, scan)
    }

    #[test]
    fn slow_walk_survives_refreshes_and_is_shown() {
        let mut app = app_with_drives(&["/nodewatch-test-a"]);
        let (tx, scan) = slow_scan("/nodewatch-test-a");
        let cancel = scan.cancel.clone();
        app.scan = Some(scan);
        for force in [false, true, false] {
            app.ensure_scan(force);
            app.poll_scan();
        }
        assert!(!cancel.load(Ordering::Relaxed), "walk was restarted");
        tx.send(Ok(vec![("/nodewatch-test-a/d".into(), 7)]))
            .expect("result was thrown away");
        app.poll_scan();
        let shown = &app.scanned["/nodewatch-test-a"].dirs;
        assert_eq!(shown, &Ok(vec![("/nodewatch-test-a/d".into(), 7)]));
        // Fresh result: the timer must not start another walk.
        app.ensure_scan(false);
        assert!(app.scan.is_none());
    }

    #[test]
    fn changing_drive_stops_the_old_walk() {
        let mut app = app_with_drives(&["/nodewatch-test-a", "/nodewatch-test-b"]);
        let (_tx, scan) = slow_scan("/nodewatch-test-a");
        let cancel = scan.cancel.clone();
        app.scan = Some(scan);
        app.selected = 1;
        app.ensure_scan(false);
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(app.scan.as_ref().unwrap().mount, "/nodewatch-test-b");
    }

    #[test]
    fn no_walk_outside_the_disks_tab() {
        let mut app = app_with_drives(&["/nodewatch-test-a"]);
        app.tab = Tab::Procs;
        app.ensure_scan(true);
        assert!(app.scan.is_none());
    }

    #[test]
    fn prune_deletes_only_after_yes() {
        let dir = std::env::temp_dir().join(format!("nodewatch-prune-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cands = vec![Candidate {
            action: Action::StaleTmp {
                max_age: Duration::ZERO,
            },
            path: dir.to_string_lossy().into_owned(),
            bytes: 0,
            desc: "test".into(),
        }];
        let mut app = App::new(3);
        for answer in ["", "y", "no", "YES please"] {
            app.ask_prune(cands.clone());
            assert!(app.cmd_focus && app.cmd_output.iter().any(|l| l.contains("stale-tmp")));
            let pending = app.pending_prune.take().expect("must wait for an answer");
            app.answer_prune(pending, answer);
            assert!(!app.run_delete());
            assert!(dir.exists(), "deleted after answering {answer:?}");
        }
        app.ask_prune(cands);
        let pending = app.pending_prune.take().unwrap();
        app.answer_prune(pending, "yes");
        assert!(dir.exists(), "the screen must say so first");
        assert!(app.run_delete());
        assert!(!dir.exists());
    }
}
