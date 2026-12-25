//! Times for people (local) and for programs (RFC 3339, UTC), without a
//! date library.

use anyhow::{bail, Result};

/// `2026-12-23T08:24:32Z`
pub fn rfc3339(ts: i64) -> String {
    let (y, mo, d) = civil(ts.div_euclid(86_400));
    let s = ts.rem_euclid(86_400);
    format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// Days since 1970-01-01 to (year, month, day), proleptic Gregorian.
fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `22 Dec 13:50`, in local time.
#[cfg(unix)]
pub fn local(ts: i64) -> String {
    // `libc::time_t` is deprecated on musl 1.2.0; i64 is its width
    // on every supported target (LP64).
    let t: i64 = ts;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return rfc3339(ts);
    }
    let month = MONTHS.get(tm.tm_mon as usize).unwrap_or(&"?");
    format!("{} {month} {:02}:{:02}", tm.tm_mday, tm.tm_hour, tm.tm_min)
}

#[cfg(not(unix))]
pub fn local(ts: i64) -> String {
    let (_, mo, d) = civil(ts.div_euclid(86_400));
    let s = ts.rem_euclid(86_400);
    let month = MONTHS[(mo - 1) as usize];
    format!("{d} {month} {:02}:{:02} UTC", s / 3600, s / 60 % 60)
}

/// `45s`, `12m`, `5h`, `3d 4h`
pub fn span(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        3600..=86_399 => format!("{}h", secs / 3600),
        _ if secs % 86_400 < 3600 => format!("{}d", secs / 86_400),
        _ => format!("{}d {}h", secs / 86_400, secs % 86_400 / 3600),
    }
}

/// `90s`, `30m`, `24h`, `7d` or `2w`, in seconds.
pub fn parse_span(s: &str) -> Result<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (n, unit) = s.split_at(split);
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 604_800,
        _ => bail!("`{s}` is not a period; use a number and a unit, such as 30m, 24h, 7d or 2w"),
    };
    match n.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)) {
        Some(secs) if secs > 0 && secs <= 100 * 366 * 86_400 => Ok(secs),
        _ => bail!("`{s}` is not a usable period; try 24h or 7d"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc3339_known_times() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_798_014_094), "2026-12-23T08:21:34Z");
    }
    #[test]
    fn spans_round_trip() {
        assert_eq!(parse_span("24h").unwrap(), 86_400);
        assert_eq!(parse_span("2w").unwrap(), 1_209_600);
        for bad in ["", "h", "24", "0h", "-1h", "1y", "99999999999999999999d"] {
            assert!(parse_span(bad).is_err(), "{bad}");
        }
        assert_eq!(span(59), "59s");
        assert_eq!(span(86_400), "1d");
        assert_eq!(span(86_400 * 3 + 4 * 3600), "3d 4h");
    }
}
