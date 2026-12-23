//! Text helpers shared by the CLI and the TUI.

use crate::disk::{human, Stats};
use crate::doctor::Severity;

/// ANSI colour, or nothing when it is off.
#[derive(Debug, Clone, Copy)]
pub struct Paint(pub bool);

impl Paint {
    /// Colour for stdout: only on a terminal, and never with NO_COLOR.
    pub fn for_stdout() -> Self {
        use std::io::IsTerminal;
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb");
        Self(cfg!(unix) && std::io::stdout().is_terminal() && !set("NO_COLOR") && !dumb)
    }
    fn wrap(self, code: &str, s: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn bold(self, s: &str) -> String {
        self.wrap("1", s)
    }
    pub fn dim(self, s: &str) -> String {
        self.wrap("2", s)
    }
    pub fn severity(self, sev: Severity, s: &str) -> String {
        match sev {
            Severity::Crit => self.wrap("1;31", s),
            Severity::Warn => self.wrap("33", s),
            Severity::Unknown => self.wrap("36", s),
            Severity::Ok => self.wrap("32", s),
        }
    }
}

/// How urgent a drive's fullness is, with the same limits as `doctor`.
pub fn fullness(st: &Stats) -> Severity {
    let (warn, crit) = crate::doctor::Thresholds::default().disk;
    match st.used_pct() {
        p if p >= crit => Severity::Crit,
        p if p >= warn => Severity::Warn,
        _ => Severity::Ok,
    }
}

pub fn gauge_header() -> String {
    format!(
        "{:<20} {:>9} {:>9}  {:>4} {:<10} {:>9} {:>6}",
        "DRIVE", "USED", "SIZE", "FULL", "", "FREE", "INODES"
    )
}

/// One drive in 74 columns, which leaves room for a border at 80.
pub fn gauge_line(st: &Stats) -> String {
    let pct = st.used_pct();
    format!(
        "{:<20} {:>9} {:>9}  {:>3.0}% {} {:>9} {:>6}",
        shorten(&st.mount.mountpoint, 20),
        human(st.used),
        human(st.size),
        pct,
        bar_for(pct, 10),
        human(st.avail),
        st.inode_pct()
            .map_or_else(|| "-".to_string(), |p| format!("{p:.0}%")),
    )
}

fn bar_for(pct: f64, width: usize) -> String {
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    "█".repeat(filled) + &"░".repeat(width - filled)
}

/// Keep the end of a long path, which tells more than its start.
pub fn shorten(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n + 1 - max).collect();
    format!("…{tail}")
}

/// Break a line at spaces to fit `width`, indenting what follows.
pub fn wrap(line: &str, width: usize) -> Vec<String> {
    const INDENT: usize = 8;
    if line.chars().count() <= width || width <= 2 * INDENT {
        return vec![line.to_string()];
    }
    let mut out = Vec::new();
    let mut rest: Vec<char> = line.chars().collect();
    while rest.len() > width {
        // Only break after some text, or the indent alone would be a line.
        let text = rest.iter().position(|c| *c != ' ').unwrap_or(0);
        let at = (text + 1..=width)
            .rev()
            .find(|i| rest[*i] == ' ')
            .unwrap_or(width);
        out.push(rest[..at].iter().collect());
        let tail = rest[at..].iter().skip_while(|c| **c == ' ');
        rest = std::iter::repeat_n(' ', INDENT)
            .chain(tail.copied())
            .collect();
    }
    if rest.iter().any(|c| *c != ' ') {
        out.push(rest.into_iter().collect());
    }
    out
}

/// Keep the start of a long line.
pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max - 1).collect::<String>() + "…"
    }
}

/// File names may hold escape codes or newlines; never let them through to
/// a terminal.
pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

pub fn fmt_signed_delta(b: i64) -> String {
    let sign = if b >= 0 { "+" } else { "-" };
    format!("{sign}{}", human(b.unsigned_abs()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bar_full_and_empty() {
        assert_eq!(bar_for(0.0, 4), "░░░░");
        assert_eq!(bar_for(100.0, 4), "████");
    }
    #[test]
    fn delta_signs() {
        assert_eq!(fmt_signed_delta(2048), "+2.0 KiB");
        assert_eq!(fmt_signed_delta(-2048), "-2.0 KiB");
    }
    #[test]
    fn text_fits_and_is_safe() {
        assert_eq!(shorten("/mnt/data", 9), "/mnt/data");
        assert_eq!(shorten("/mnt/long/data", 6), "…/data");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(clean("a\x1b[2Jb\nc"), "a\u{fffd}[2Jb\u{fffd}c");
        assert_eq!(gauge_header().chars().count(), 74);
        assert_eq!(Paint(false).bold("x"), "x");
    }
    #[test]
    fn wrapping_keeps_every_word() {
        assert_eq!(wrap("short", 20), ["short"]);
        assert_eq!(
            wrap("CRIT one two three four five", 20),
            ["CRIT one two three", "        four five"]
        );
        let long = "x".repeat(70);
        let got = wrap(&long, 20);
        assert!(got.iter().all(|l| l.chars().count() <= 20));
        assert_eq!(got.concat().matches('x').count(), 70);
        assert_eq!(wrap(&" ".repeat(50), 20).len(), 1);
    }
}
