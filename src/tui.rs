//! Interactive TUI: drive gauges + top dirs, refresh on a timer.
//! Slow work runs on other threads, so keys always respond.

use anyhow::Result;
use clap::Parser;
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
    Frame, Terminal,
};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::commands::{self, Ctx};
use crate::disk::{human, Stats};
use crate::doctor::Severity;
use crate::prune::{self, Candidate};
use crate::render::{self, clean, gauge_header, gauge_line, Paint};
use crate::scan::{self, Progress};
use crate::system::ProcSampler;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Disks,
    System,
    Procs,
}

/// What the "top dirs" panel shows for one drive.
#[derive(Debug, Clone, PartialEq)]
struct TopDirs {
    dirs: Vec<scan::Dir>,
    /// Folders and files that could not be read.
    unreadable: u64,
}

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
            let opts = scan::Options {
                top: 30,
                files: 0,
                // Nobody asked for this scan, so it must not get in the way.
                threads: 1,
                ..Default::default()
            };
            let result = scan::run(&root, &opts, &stop, &Progress::default());
            // If it was cancelled, nobody is listening.
            let _ = tx.send(match result {
                Ok(r) => Ok(TopDirs {
                    dirs: r.dirs,
                    unreadable: r.unreadable.count,
                }),
                Err(e) => Err(format!("{e:#}")),
            });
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

/// What a palette command came back with.
enum Finished {
    Text(String),
    /// `prune --apply`: the list to confirm.
    ToConfirm(Vec<Candidate>),
}

/// A palette command running in the background. Dropping it asks it to stop.
struct Job {
    title: String,
    started: Instant,
    cancel: Arc<AtomicBool>,
    progress: Arc<Progress>,
    rx: Receiver<Finished>,
}

impl Job {
    fn start(
        title: String,
        work: impl FnOnce(&AtomicBool, &Progress) -> Finished + Send + 'static,
    ) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Progress::default());
        let (stop, count) = (cancel.clone(), progress.clone());
        std::thread::spawn(move || {
            let _ = tx.send(work(&stop, &count));
        });
        Self {
            title,
            started: Instant::now(),
            cancel,
            progress,
            rx,
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

type RefreshPayload = Result<
    (
        Vec<Stats>,
        Vec<String>,
        Option<crate::system::SystemInfo>,
        Vec<crate::system::IoStat>,
    ),
    String,
>;

/// A slow refresh (disk readings, system info) running off the UI
/// thread, so keys never block on a /proc or /sys walk.
struct Refresh {
    rx: Receiver<RefreshPayload>,
}

impl Refresh {
    fn start() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let readings = crate::disk::readings();
            let sys = crate::system::SystemInfo::load_all().ok();
            let _ = tx.send(match readings {
                Ok(r) => Ok((
                    r.mounts,
                    r.failed.into_iter().map(|(m, _)| m).collect(),
                    sys,
                    crate::system::disk_io(),
                )),
                Err(e) => Err(format!("{e:#}")),
            });
        });
        Self { rx }
    }
}

/// A deletion running off the UI thread.
struct Delete {
    rx: Receiver<commands::Output>,
}

impl Delete {
    fn start(cands: Vec<Candidate>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let out = commands::prune_applied(&prune::apply_all(
                &cands,
                prune::Caller::Tui,
                crate::stop::flag(),
            ));
            let _ = tx.send(out);
        });
        Self { rx }
    }
}

/// The last finished walk of one mount.
struct ScanResult {
    at: Instant,
    dirs: Result<TopDirs, String>,
}

struct App {
    stats: Vec<Stats>,
    /// Drives that are mounted but could not be read.
    unread: Vec<String>,
    selected: usize,
    interval: Duration,
    last: Instant,
    scan: Option<DirScan>, // at most one walk at a time
    scanned: HashMap<String, ScanResult>,
    tab: Tab,
    sys: Option<crate::system::SystemInfo>,
    sampler: ProcSampler,
    procs: Option<Vec<crate::system::ProcStat>>, // None until measured
    cpu_ticks: Option<(u64, u64)>,
    cpu_now: Option<f64>,
    ios: Vec<crate::system::IoStat>,
    refresh: Option<Refresh>,
    delete: Option<Delete>,
    cmd_line: String,
    cmd_output: Vec<String>,
    /// First line of cmd_output on screen.
    scroll: usize,
    /// Lines the output panel had room for when last drawn.
    page: std::cell::Cell<usize>,
    /// Lines of output after wrapping, when last drawn.
    lines: std::cell::Cell<usize>,
    cmd_focus: bool,
    job: Option<Job>,
    quit: bool,
    /// Listed by `:prune --apply` and waiting for a typed "yes".
    pending_prune: Option<Vec<Candidate>>,
    /// Confirmed; deleted once the screen says so.
    deleting: Option<Vec<Candidate>>,
}

impl App {
    fn new(interval: u64) -> Self {
        Self {
            stats: Vec::new(),
            unread: Vec::new(),
            selected: 0,
            interval: Duration::from_secs(interval.max(1)),
            last: Instant::now(),
            scan: None,
            scanned: HashMap::new(),
            tab: Tab::Disks,
            sys: None,
            sampler: ProcSampler::new(),
            procs: None,
            cpu_ticks: None,
            cpu_now: None,
            ios: Vec::new(),
            refresh: None,
            delete: None,
            cmd_line: String::new(),
            cmd_output: Vec::new(),
            scroll: 0,
            page: std::cell::Cell::new(1),
            lines: std::cell::Cell::new(0),
            cmd_focus: false,
            job: None,
            quit: false,
            pending_prune: None,
            deleting: None,
        }
    }

    /// Kick off a background refresh of the fast readings. The UI thread
    /// only applies results from `poll_refresh`, so keys never block
    /// on a /proc or /sys walk.
    fn refresh(&mut self) {
        if self.refresh.is_none() {
            self.refresh = Some(Refresh::start());
        }
        self.ensure_scan(false);
    }

    fn poll_refresh(&mut self) {
        let Some(refresh) = &self.refresh else { return };
        let got = match refresh.rx.try_recv() {
            Ok(got) => got,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => return,
        };
        self.refresh = None;
        let Ok((mut mounts, unread, sys, ios)) = got else {
            return;
        };
        mounts.retain(|s| s.alias_of.is_none());
        self.stats = mounts;
        self.unread = unread;
        if self.selected >= self.stats.len() {
            self.selected = 0;
        }
        self.last = Instant::now();
        self.sys = sys;
        self.ios = ios;
        // Process sample on the UI thread: it is cheap relative to the
        // disk/system walks above and keeps the sampler's window honest.
        if let Some(procs) = self.sampler.sample(50) {
            self.procs = Some(procs);
            let ticks = crate::system::cpu_ticks();
            self.cpu_now = self
                .cpu_ticks
                .zip(ticks)
                .and_then(|(was, now)| crate::system::cpu_pct_between(was, now));
            self.cpu_ticks = ticks;
        } else if self.cpu_ticks.is_none() {
            self.cpu_ticks = crate::system::cpu_ticks();
        }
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
            // Leaving the Drives tab stops a walk started there.
            self.scan = None;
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
        let input = input.trim().to_string();
        self.cmd_line.clear();
        self.cmd_focus = false;
        match input.as_str() {
            "" => return,
            "q" | "quit" => {
                self.quit = true;
                return;
            }
            "clear" => return self.close_panel(),
            "help" => return self.set_output(commands::HELP),
            _ => {}
        }
        let words = std::iter::once("nodewatch").chain(input.split_whitespace());
        let cmd = match crate::cli::Cli::try_parse_from(words) {
            Ok(cli) => match cli.cmd {
                Some(cmd) => cmd,
                None => crate::cli::Cmd::Report,
            },
            // Mistakes and --help both end up here, with the text to show.
            Err(e) => return self.set_output(&format!("{e}\n:help lists the commands")),
        };
        self.set_output("");
        self.job = Some(Job::start(input, move |cancel, progress| {
            if let crate::cli::Cmd::Prune {
                apply: true, ids, ..
            } = &cmd
            {
                // --yes is ignored: this screen always asks.
                let all = prune::candidates(cancel);
                return match ids.is_empty() {
                    true => Finished::ToConfirm(all),
                    false => match prune::select(all, ids) {
                        Ok(cands) => Finished::ToConfirm(cands),
                        Err(id) => Finished::Text(format!(
                            "nothing deleted: `{id}` is not on the list; see :prune"
                        )),
                    },
                };
            }
            let ctx = Ctx {
                paint: Paint(false),
                json: false,
                cancel,
                progress,
            };
            Finished::Text(match commands::run(&cmd, &ctx) {
                Ok(out) => match out.warning {
                    Some(w) => format!("{}\nwarning: {w}", out.text),
                    None => out.text,
                },
                Err(f) => {
                    let hint = f.hint.map(|h| format!("\n{h}")).unwrap_or_default();
                    format!("error: {}{hint}", f.message)
                }
            })
        }));
    }

    fn poll_job(&mut self) {
        let Some(job) = &self.job else { return };
        let finished = match job.rx.try_recv() {
            Ok(f) => f,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                Finished::Text("error: the command stopped unexpectedly".into())
            }
        };
        self.job = None;
        match finished {
            Finished::Text(t) => self.set_output(&t),
            Finished::ToConfirm(cands) => self.ask_prune(cands),
        }
    }

    /// Esc and Ctrl-C while a command runs: a scan returns what it has so
    /// far, anything else is abandoned.
    fn stop_job(&mut self) {
        let Some(job) = &self.job else { return };
        let first = !job.cancel.swap(true, Ordering::Relaxed);
        if !first || !job.title.starts_with("scan") {
            self.job = None;
            self.set_output("stopped");
        }
    }

    fn panel_open(&self) -> bool {
        !self.cmd_output.is_empty() || self.cmd_focus || self.job.is_some()
    }

    fn close_panel(&mut self) {
        self.cmd_output.clear();
        self.scroll = 0;
    }

    fn scroll_by(&mut self, lines: isize) {
        let last = self.lines.get().saturating_sub(self.page.get());
        self.scroll = self.scroll.saturating_add_signed(lines).min(last);
    }

    /// Show what would be deleted and wait for an answer.
    fn ask_prune(&mut self, cands: Vec<Candidate>) {
        if cands.is_empty() {
            return self.set_output("nothing to delete");
        }
        self.set_output(&commands::prune_table(&cands));
        self.pending_prune = Some(cands);
        // Whatever was being typed was not an answer to this question.
        self.cmd_line.clear();
        self.cmd_focus = true;
    }

    /// Delete the listed candidates only if the answer is exactly "yes".
    fn answer_prune(&mut self, cands: Vec<Candidate>, answer: &str) {
        self.cmd_line.clear();
        self.cmd_focus = false;
        if answer.trim() == "yes" {
            self.set_output(&format!("deleting {} items…", cands.len()));
            self.deleting = Some(cands);
        } else {
            self.set_output("cancelled — nothing deleted");
        }
    }

    /// Start a confirmed deletion on a worker. Non-blocking.
    fn start_delete(&mut self) {
        if let Some(cands) = self.deleting.take() {
            self.delete = Some(Delete::start(cands));
        }
    }

    fn poll_delete(&mut self) {
        let Some(del) = &self.delete else { return };
        let out = match del.rx.try_recv() {
            Ok(out) => out,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.delete = None;
                self.set_output("deletion stopped unexpectedly");
                return;
            }
        };
        self.delete = None;
        self.set_output(&match out.warning {
            Some(w) => format!("{}warning: {w}", out.text),
            None => out.text,
        });
        self.refresh();
    }

    /// Carry out a confirmed prune. Test helper: start a worker and
    /// wait for it, mirroring what the loop does via `poll_delete`.
    #[cfg(test)]
    fn run_delete(&mut self) -> bool {
        if self.deleting.is_none() && self.delete.is_none() {
            return false;
        }
        self.start_delete();
        let end = Instant::now() + Duration::from_secs(30);
        while self.delete.is_some() {
            assert!(Instant::now() < end, "deletion never finished");
            self.poll_delete();
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    fn set_output(&mut self, text: &str) {
        self.cmd_output = text.lines().map(clean).collect();
        self.scroll = 0;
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

/// Puts the terminal back however the TUI ends.
struct Screen;

impl Screen {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let screen = Self; // from here on, dropping it restores
        execute!(io::stdout(), EnterAlternateScreen)?;
        // Restore before a panic message is printed, or it is lost with the
        // alternate screen.
        let default = std::panic::take_hook();
        let ui = std::thread::current().id();
        std::panic::set_hook(Box::new(move |info| {
            // Work on other threads may fail without ending the TUI.
            if std::thread::current().id() == ui {
                Self::leave();
                default(info);
            }
        }));
        Ok(screen)
    }
    fn leave() {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        Self::leave();
    }
}

pub fn run(interval: u64) -> Result<()> {
    crate::stop::on_terminate();
    let _screen = Screen::enter()?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut app = App::new(interval);
    app.refresh();
    run_loop(&mut term, &mut app)
}

fn run_loop(term: &mut Terminal<CrosstermBackend<io::Stdout>>, app: &mut App) -> Result<()> {
    while !app.quit && !crate::stop::requested() {
        app.poll_scan();
        app.poll_job();
        app.poll_refresh();
        app.poll_delete();
        if app.deleting.is_some() {
            app.start_delete();
        }
        term.draw(|f| draw(f, app))?;
        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(k) = event::read()? {
                if k.kind != KeyEventKind::Release {
                    app.key(k);
                }
            }
        }
        if app.last.elapsed() >= app.interval {
            app.refresh();
        }
    }
    Ok(())
}

impl App {
    fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            // Stops what is going on, and quits if nothing is.
            if self.cmd_focus {
                self.cancel_prompt();
            } else if self.job.is_some() {
                self.stop_job();
            } else {
                self.quit = true;
            }
            return;
        }
        if self.cmd_focus {
            match k.code {
                KeyCode::Esc => self.cancel_prompt(),
                KeyCode::Enter => {
                    let input = self.cmd_line.clone();
                    match self.pending_prune.take() {
                        Some(cands) => self.answer_prune(cands, &input),
                        None => self.run_command(&input),
                    }
                }
                KeyCode::Backspace => {
                    self.cmd_line.pop();
                }
                KeyCode::PageUp => self.scroll_by(-(self.page.get() as isize)),
                KeyCode::PageDown => self.scroll_by(self.page.get() as isize),
                KeyCode::Char(c) if !ctrl => self.cmd_line.push(c),
                _ => {}
            }
            return;
        }
        match k.code {
            KeyCode::PageUp => self.scroll_by(-(self.page.get() as isize)),
            KeyCode::PageDown => self.scroll_by(self.page.get() as isize),
            KeyCode::Down if self.panel_open() => self.scroll_by(1),
            KeyCode::Up if self.panel_open() => self.scroll_by(-1),
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if self.job.is_some() => self.stop_job(),
            KeyCode::Esc if self.panel_open() => self.close_panel(),
            KeyCode::Esc => self.quit = true,
            KeyCode::Char(':') if self.job.is_none() => {
                self.cmd_focus = true;
                self.cmd_line.clear();
            }
            KeyCode::Char('r') => {
                self.refresh();
                self.ensure_scan(true);
            }
            KeyCode::Char('j') | KeyCode::Down => self.select(1),
            KeyCode::Char('k') | KeyCode::Up => self.select(-1),
            KeyCode::Char('1') => self.show(Tab::Disks),
            KeyCode::Char('2') => self.show(Tab::System),
            KeyCode::Char('3') => self.show(Tab::Procs),
            _ => {}
        }
    }

    fn cancel_prompt(&mut self) {
        match self.pending_prune.take() {
            Some(cands) => self.answer_prune(cands, ""),
            None => {
                self.cmd_focus = false;
                self.cmd_line.clear();
            }
        }
    }

    fn select(&mut self, step: isize) {
        let last = self.stats.len().saturating_sub(1);
        self.selected = self.selected.saturating_add_signed(step).min(last);
        self.refresh();
    }

    fn show(&mut self, tab: Tab) {
        self.tab = tab;
        self.refresh();
    }
}

fn draw(f: &mut Frame, app: &App) {
    let show_output = app.panel_open();
    // Room for every drive, a header and the border.
    let drives = (app.stats.len() as u16 + 3).min(f.area().height / 2);
    let top = match (app.tab, show_output) {
        // Give a list being confirmed as much room as possible.
        _ if app.pending_prune.is_some() => Constraint::Length(4),
        (Tab::Disks, _) => Constraint::Length(drives),
        (_, true) => Constraint::Percentage(30),
        (_, false) => Constraint::Min(3),
    };
    let bottom = match (app.tab, show_output) {
        (_, true) | (Tab::Disks, _) => Constraint::Min(3),
        _ => Constraint::Length(0),
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), top, bottom, Constraint::Length(1)])
        .split(f.area());

    draw_tabs(f, app, chunks[0]);
    match app.tab {
        Tab::Disks => draw_disks(f, app, chunks[1], (!show_output).then_some(chunks[2])),
        Tab::System => draw_system(f, app, chunks[1]),
        Tab::Procs => draw_procs(f, app, chunks[1]),
    }
    if show_output {
        draw_output(f, app, chunks[2]);
    }
    let dim = Style::default().fg(Color::DarkGray);
    let footer = Paragraph::new(footer(app));
    let asking = app.pending_prune.is_some() || app.delete.is_some() || app.deleting.is_some();
    f.render_widget(
        footer.style(if asking {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else if app.cmd_focus {
            Style::default()
        } else {
            dim
        }),
        chunks[3],
    );
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let mut spans = vec![Span::styled(
        "nodewatch  ",
        Style::default().add_modifier(Modifier::BOLD),
    )];
    for (tab, name) in [
        (Tab::Disks, " 1 Drives "),
        (Tab::System, " 2 System "),
        (Tab::Procs, " 3 Processes "),
    ] {
        let style = if tab == app.tab {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
        };
        spans.push(Span::styled(name, style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn footer(app: &App) -> String {
    if app.delete.is_some() {
        "deleting… (Ctrl-C stops after the current item)".into()
    } else if app.pending_prune.is_some() {
        format!(
            "type yes + Enter to DELETE, Esc to cancel: {}",
            app.cmd_line
        )
    } else if app.cmd_focus {
        format!(":{}▏", app.cmd_line)
    } else if app.job.is_some() {
        "Esc stop · q quit".into()
    } else if app.panel_open() {
        "PgUp/PgDn scroll · Esc close · : command · q quit".into()
    } else {
        ": command (:help lists them) · j/k select · r refresh · q quit".into()
    }
}

fn draw_output(f: &mut Frame, app: &App, area: Rect) {
    let page = area.height.saturating_sub(2) as usize;
    app.page.set(page.max(1));
    let width = area.width.saturating_sub(2) as usize;
    let wrapped: Vec<String> = app
        .cmd_output
        .iter()
        .flat_map(|l| render::wrap(l, width))
        .collect();
    let total = wrapped.len();
    app.lines.set(total);
    // The window may have grown since the last scroll.
    let first = app.scroll.min(total.saturating_sub(page));
    let last = (first + page).min(total);
    let range = if total > page {
        format!("{}-{last} of {total}", first + 1)
    } else {
        String::new()
    };
    let (title, lines) = if let Some(job) = &app.job {
        let secs = job.started.elapsed().as_secs();
        let files = job.progress.entries.load(Ordering::Relaxed);
        let mut status = format!("running, {secs}s");
        if files > 0 {
            let bytes = human(job.progress.bytes.load(Ordering::Relaxed));
            status += &format!(": {files} files, {bytes} so far");
        }
        (format!(" {} ", job.title), vec![Line::from(status)])
    } else {
        let title = match &app.pending_prune {
            Some(_) if total > page => format!(" delete these? {range}, PgDn for more "),
            Some(_) => " delete these? ".into(),
            None => format!(" output {range} "),
        };
        let lines = wrapped
            .into_iter()
            .skip(first)
            .take(page)
            .map(|l| {
                // The severity words `doctor` and `report` start lines with.
                let color = match l.split_whitespace().next() {
                    Some("CRIT") => Some(Severity::Crit),
                    Some("WARN") => Some(Severity::Warn),
                    _ => None,
                };
                Line::styled(l, color.map_or(Style::default(), severity_style))
            })
            .collect();
        (title, lines)
    };
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

fn severity_style(s: Severity) -> Style {
    match s {
        Severity::Crit => Style::default().fg(Color::Red),
        Severity::Warn => Style::default().fg(Color::Yellow),
        _ => Style::default(),
    }
}

fn draw_disks(f: &mut Frame, app: &App, top_area: Rect, bottom_area: Option<Rect>) {
    let mut lines = vec![Line::styled(
        format!("  {}", gauge_header()),
        Style::default().fg(Color::DarkGray),
    )];
    // Keep the selected drive in view if they do not all fit.
    let rows = (top_area.height.saturating_sub(3) as usize).max(1);
    let first = (app.selected + 1).saturating_sub(rows);
    for (i, st) in app.stats.iter().enumerate().skip(first).take(rows) {
        let mut style = severity_style(render::fullness(st));
        if i == app.selected {
            style = style.add_modifier(Modifier::BOLD);
        }
        let mark = if i == app.selected { "▶ " } else { "  " };
        lines.push(Line::styled(
            format!("{mark}{}", clean(&gauge_line(st))),
            style,
        ));
    }
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" drives ")
                .title_bottom(match app.unread.as_slice() {
                    [] => String::new(),
                    u => format!(" could not be read: {} ", clean(&u.join(", "))),
                }),
        ),
        top_area,
    );
    let Some(bottom_area) = bottom_area else {
        return;
    };

    // Biggest folders of the selected drive.
    let mount = app.selected_mount();
    let result = mount.and_then(|m| app.scanned.get(m));
    let scan = app
        .scan
        .as_ref()
        .filter(|s| Some(s.mount.as_str()) == mount);
    let mut note = String::new();
    let items: Vec<ListItem> = match result.map(|r| &r.dirs) {
        Some(Ok(top)) => {
            if top.unreadable > 0 {
                note = " > at least; some folders need sudo ".into();
            }
            top.dirs
                .iter()
                .map(|d| {
                    let more = if d.complete { ' ' } else { '>' };
                    ListItem::new(format!("{more}{:>10}  {}", human(d.bytes), clean(&d.path)))
                })
                .collect()
        }
        Some(Err(e)) => vec![ListItem::new(format!("scan failed: {}", clean(e)))],
        None => Vec::new(),
    };
    let status = match (scan, result) {
        (Some(s), _) => format!("(scanning… {}s) ", s.started.elapsed().as_secs()),
        (None, Some(r)) => format!("(scanned {}s ago) ", r.at.elapsed().as_secs()),
        (None, None) => String::new(),
    };
    let title = format!(
        " biggest folders on {} {status}",
        clean(mount.unwrap_or("no drive"))
    );
    f.render_widget(
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_bottom(note),
        ),
        bottom_area,
    );
}

fn draw_system(f: &mut Frame, app: &App, area: Rect) {
    let text = match &app.sys {
        Some(sys) => commands::sys_text(sys, app.cpu_now, &app.ios),
        None => "this machine's details could not be read".into(),
    };
    f.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title(" system ")),
        area,
    );
}

fn draw_procs(f: &mut Frame, app: &App, area: Rect) {
    let title = match app.procs {
        Some(_) => " busiest processes (100% CPU = one core) ",
        None => " busiest processes (measuring…) ",
    };
    let header = ListItem::new(commands::proc_header()).style(Style::default().fg(Color::DarkGray));
    let items = std::iter::once(header).chain(
        app.procs
            .iter()
            .flatten()
            .map(|p| ListItem::new(commands::proc_line(p))),
    );
    f.render_widget(
        List::new(items).block(Block::default().borders(Borders::ALL).title(title)),
        area,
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
                alias_of: None,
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
        let found = TopDirs {
            dirs: vec![scan::Dir {
                path: "/nodewatch-test-a/d".into(),
                bytes: 7,
                entries: 1,
                complete: true,
            }],
            unreadable: 0,
        };
        tx.send(Ok(found.clone())).expect("result was thrown away");
        app.poll_scan();
        let shown = &app.scanned["/nodewatch-test-a"].dirs;
        assert_eq!(shown, &Ok(found));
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

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }
    fn type_line(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
        press(app, KeyCode::Enter);
    }
    fn ctrl_c(app: &mut App) {
        app.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    }
    fn finish_job(app: &mut App) {
        let end = Instant::now() + Duration::from_secs(60);
        while app.job.is_some() {
            assert!(Instant::now() < end, "command never finished");
            app.poll_job();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn commands_run_in_the_background_and_can_be_stopped() {
        let mut app = App::new(3);
        app.tab = Tab::Procs;
        app.job = Some(Job::start("slow".into(), |cancel, _| {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            Finished::Text("late".into())
        }));
        let cancel = app.job.as_ref().unwrap().cancel.clone();
        app.poll_job();
        assert!(app.job.is_some() && app.panel_open());
        ctrl_c(&mut app);
        assert!(cancel.load(Ordering::Relaxed) && app.job.is_none());
        assert!(!app.quit, "the first Ctrl-C only stops the command");
        press(&mut app, KeyCode::Esc);
        assert!(!app.panel_open() && !app.quit, "Esc closes the panel first");
        ctrl_c(&mut app);
        assert!(app.quit);
    }

    #[test]
    fn palette_uses_the_same_commands_as_the_shell() {
        let mut app = App::new(3);
        app.tab = Tab::Procs;
        for (line, want) in [
            ("history --since soon", "not a period"),
            ("scan /nope-x", "/nope-x"),
            ("nope", "unrecognized subcommand"),
            ("watch", "only works from a shell"),
            ("prune --apply --id /etc", "nothing deleted"),
            ("help", ":doctor"),
        ] {
            press(&mut app, KeyCode::Char(':'));
            type_line(&mut app, line);
            finish_job(&mut app);
            let out = app.cmd_output.join("\n");
            assert!(out.contains(want), "{line}: {out}");
            assert!(app.pending_prune.is_none());
        }
        press(&mut app, KeyCode::Char(':'));
        type_line(&mut app, "q");
        assert!(app.quit);
    }

    #[test]
    fn output_scrolls_within_bounds() {
        let mut app = App::new(3);
        app.set_output(&"x\n".repeat(25));
        app.page.set(10);
        app.lines.set(25);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.scroll, 10);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.scroll, 15, "stops at the last page");
        for _ in 0..3 {
            press(&mut app, KeyCode::PageUp);
        }
        assert_eq!(app.scroll, 0);
    }

    #[test]
    fn draws_at_any_size() {
        use ratatui::backend::TestBackend;
        let mut app = app_with_drives(&["/", "/mnt/a", "/mnt/b"]);
        app.sys = crate::system::SystemInfo::load_all().ok();
        for (w, h) in [(80, 24), (120, 40), (20, 5), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            for tab in [Tab::Disks, Tab::System, Tab::Procs] {
                app.tab = tab;
                for text in ["", "one\ntwo"] {
                    app.set_output(text);
                    term.draw(|f| draw(f, &app)).unwrap();
                }
            }
            if (w, h) == (80, 24) {
                app.tab = Tab::Disks;
                app.set_output("");
                term.draw(|f| draw(f, &app)).unwrap();
                let screen = term.backend().to_string();
                assert!(screen.contains("INODES"), "cut off at 80 columns");
                assert!(screen.contains("/mnt/b"));
            }
        }
    }

    #[test]
    fn prune_deletes_only_after_yes() {
        let base = std::fs::canonicalize("/tmp").unwrap();
        let dir = base.join(format!(".tmpnodewatch-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cands = vec![Candidate {
            action: Action::StaleTmp {
                max_age: Duration::ZERO,
            },
            id: "tmp:test".into(),
            path: Some(dir.to_string_lossy().into_owned()),
            mountpoint: None,
            bytes: Some(0),
            description: "test".into(),
            consequence: String::new(),
        }];
        let mut app = App::new(3);
        for answer in ["", "y", "no", "YES please"] {
            app.ask_prune(cands.clone());
            assert!(app.cmd_focus && app.cmd_output.iter().any(|l| l.contains("tmp:test")));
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
