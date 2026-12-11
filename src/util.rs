/// Human-readable size with binary units.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

/// Quote a string for a POSIX shell (ssh joins its arguments into one shell string).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+=:@%,".contains(&b))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Files listed per section before "... and N more" (unless verbose).
pub const PLAN_LIMIT: usize = 20;

pub fn list_limit(verbose: bool) -> usize {
    if verbose { usize::MAX } else { PLAN_LIMIT }
}

/// `    ... and N more (-v lists all)` if `total` exceeds `shown`.
pub fn more_line(total: usize, shown: usize) -> String {
    if total > shown {
        format!("    ... and {} more (-v lists all)\n", total - shown)
    } else {
        String::new()
    }
}

pub fn short(hash: &Option<String>) -> &str {
    match hash {
        Some(h) => &h[..h.len().min(8)],
        None => "none",
    }
}

/// Nanoseconds since the epoch → `YYYY-MM-DD HH:MM:SS UTC`.
pub fn fmt_time(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(1023), "1023 B");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.0 GiB");
    }

    #[test]
    fn times() {
        assert_eq!(fmt_time(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(fmt_time(951_782_400_000_000_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(
            fmt_time(1_796_932_898_500_000_000),
            "2026-12-10 20:01:38 UTC"
        );
        assert_eq!(fmt_time(-1_000_000_000), "1969-12-31 23:59:59 UTC");
    }

    #[test]
    fn quoting() {
        assert_eq!(shell_quote("/pl/active/x"), "/pl/active/x");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$(rm -rf ~)"), "'$(rm -rf ~)'");
        assert_eq!(shell_quote(""), "''");
    }
}
