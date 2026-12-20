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
use std::io;
use std::time::{Duration, Instant};

use crate::disk::{human, Stats};
use crate::render::gauge_line;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Disks,
    System,
    Procs,
}

struct App {
    stats: Vec<Stats>,
    top: Vec<(String, u64)>, // (path, bytes) for selected drive
    selected: usize,
    interval: Duration,
    last: Instant,
    message: String,
    top_rx: Option<std::sync::mpsc::Receiver<Vec<(String, u64)>>>,
    tab: Tab,
    sys: Option<crate::system::SystemInfo>,
    procs: Vec<crate::system::ProcStat>,
    ios: Vec<crate::system::IoStat>,
    cmd_line: String,
    cmd_output: Vec<String>,
    cmd_focus: bool,
}

impl App {
    fn new(interval: u64) -> Self {
        Self {
            stats: Vec::new(),
            top: Vec::new(),
            selected: 0,
            interval: Duration::from_secs(interval.max(1)),
            last: Instant::now(),
            message: String::new(),
            top_rx: None,
            tab: Tab::Disks,
            sys: None,
            procs: Vec::new(),
            ios: Vec::new(),
            cmd_line: String::new(),
            cmd_output: Vec::new(),
            cmd_focus: false,
        }
    }

    /// Refresh drive stats synchronously (fast: statvfs only) and kick off
    /// the slow top-dirs walk in the background.
    fn refresh(&mut self) {
        self.stats = crate::disk::all_stats().unwrap_or_default();
        if self.selected >= self.stats.len() {
            self.selected = 0;
        }
        self.last = Instant::now();
        self.sys = crate::system::SystemInfo::load_all().ok();
        self.procs = crate::system::top_processes(20).unwrap_or_default();
        self.ios = crate::system::disk_io();
        if let Some(st) = self.stats.get(self.selected).cloned() {
            let (tx, rx) = std::sync::mpsc::channel();
            self.top_rx = Some(rx);
            std::thread::spawn(move || {
                if let Ok(d) = crate::disk::top_dirs(&st.mount.mountpoint, 12) {
                    let _ = tx.send(d.into_iter().map(|x| (x.path, x.bytes)).collect());
                }
            });
        }
    }

    fn run_command(&mut self, input: &str) {
        let input = input.trim();
        let (name, rest) = match input.split_once(char::is_whitespace) {
            Some((n, r)) => (n, r.trim()),
            None => (input, ""),
        };
        let args: Vec<String> = rest.split_whitespace().map(|s| s.to_string()).collect();
        match name {
            "q" | "quit" => { /* handled by caller */ }
            "clear" => {
                self.cmd_output.clear();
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
        self.cmd_line.clear();
        self.cmd_focus = false;
    }

    fn poll_top(&mut self) {
        if let Some(rx) = &self.top_rx {
            if let Ok(top) = rx.try_recv() {
                self.top = top;
                self.top_rx = None;
            }
        }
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
        app.poll_top();
        term.draw(|f| draw(f, app))?;
        if event::poll(Duration::from_millis(200))? {
            if let Event::Key(k) = event::read()? {
                if k.kind == KeyEventKind::Release {
                    continue;
                }
                if app.cmd_focus {
                    match k.code {
                        KeyCode::Esc => {
                            app.cmd_focus = false;
                            app.cmd_line.clear();
                        }
                        KeyCode::Enter => {
                            let input = app.cmd_line.clone();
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
    let constraints: Vec<Constraint> = if show_output {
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
        f.render_widget(
            List::new(items).block(Block::default().borders(Borders::ALL).title(" output ")),
            chunks[2],
        );
    } else {
        match app.tab {
            Tab::Disks => draw_disks(f, app, chunks[1], Some(chunks[2])),
            Tab::System => draw_system(f, app, chunks[1]),
            Tab::Procs => draw_procs(f, app, chunks[1], chunks[2]),
        }
    }

    let footer = if app.cmd_focus {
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
    let items: Vec<ListItem> = app
        .top
        .iter()
        .map(|(p, b)| ListItem::new(format!("{:>10}  {p}", human(*b))))
        .collect();
    let title = match app.stats.get(app.selected) {
        Some(st) => format!(" top dirs — {} ", st.mount.mountpoint),
        None => " top dirs ".to_string(),
    };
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
    let items: Vec<ListItem> = app
        .procs
        .iter()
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
        List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" top processes (by lifetime CPU) "),
        ),
        top_area,
    );
}
