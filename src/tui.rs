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
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph},
    Frame, Terminal,
};
use std::io;
use std::time::{Duration, Instant};

use crate::disk::{human, Stats};
use crate::render::gauge_line;

struct App {
    stats: Vec<Stats>,
    top: Vec<(String, u64)>, // (path, bytes) for selected drive
    selected: usize,
    interval: Duration,
    last: Instant,
    message: String,
    top_rx: Option<std::sync::mpsc::Receiver<Vec<(String, u64)>>>,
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
                match k.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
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
                    KeyCode::Char(c @ '1'..='9') => {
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
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(40), Constraint::Length(1)])
        .split(area);

    // Drive gauges
    let mut lines: Vec<Line> = Vec::new();
    for (i, st) in app.stats.iter().enumerate() {
        let sel = i == app.selected;
        let style = if sel {
            Style::default().add_modifier(Modifier::BOLD).fg(Color::Cyan)
        } else {
            Style::default()
        };
        lines.push(Line::from(vec![
            Span::styled(if sel { "▶ " } else { "  " }, style),
            Span::styled(gauge_line(st), style),
        ]));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" drives (j/k select) ")),
        chunks[0],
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
    f.render_widget(
        List::new(items).block(Block::default().borders(Borders::ALL).title(title)),
        chunks[1],
    );

    f.render_widget(
        Paragraph::new(format!("q quit · r refresh · j/k select · {interval}s auto-refresh", interval = app.interval.as_secs()))
            .style(Style::default().fg(Color::DarkGray)),
        chunks[2],
    );
}
