//! Render helpers shared by CLI and TUI.

use crate::disk::{human, Stats};

/// A single drive gauge line, e.g. `  /mnt/ssd256   7.9 GiB / 234 GiB  ███░░  4%  inodes 3%`.
pub fn gauge_line(st: &Stats) -> String {
    let pct = st.used_pct();
    let bar = bar_for(pct, 20);
    format!(
        "{:<28} {:>8} / {:>8}  {} {:>4.0}%  inodes {:>4.0}%",
        st.mount.mountpoint,
        human(st.used),
        human(st.size),
        bar,
        pct,
        st.inode_pct(),
    )
}

fn bar_for(pct: f64, width: usize) -> String {
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    "█".repeat(filled) + &"░".repeat(width - filled)
}

pub fn fmt_signed_delta(b: i128) -> String {
    let abs = b.unsigned_abs();
    let sign = if b >= 0 { "+" } else { "-" };
    format!("{sign}{}", human(abs as u64))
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
}
