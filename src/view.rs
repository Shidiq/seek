//! Formatting helpers for the result list.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// "1.2 K", "34 M", "999 B". Empty for folders.
pub fn size(bytes: u64, is_dir: bool) -> String {
    if is_dir {
        return String::new();
    }
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else if v < 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.0} {}", UNITS[u])
    }
}

struct Tm {
    year: i32,
    yday: i32,
    mon: i32,
    mday: i32,
    hour: i32,
    min: i32,
}

fn local(ts: i64) -> Tm {
    let t = ts as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed struct we own; `t` is a valid time_t.
    let tm = unsafe {
        let mut tm = std::mem::zeroed::<libc::tm>();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    Tm {
        year: tm.tm_year + 1900,
        yday: tm.tm_yday,
        mon: tm.tm_mon,
        mday: tm.tm_mday,
        hour: tm.tm_hour,
        min: tm.tm_min,
    }
}

/// "14:05" today, "Dec 18" this year, "2024-05-13" otherwise.
pub fn date(mtime: u32, now: i64) -> String {
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (t, n) = (local(mtime as i64), local(now));
    if t.year == n.year && t.yday == n.yday {
        format!("{:02}:{:02}", t.hour, t.min)
    } else if t.year == n.year {
        format!("{} {:>2}", MON[t.mon as usize % 12], t.mday)
    } else {
        format!("{}-{:02}-{:02}", t.year, t.mon + 1, t.mday)
    }
}

/// Shorten a folder path for display: `$HOME` → `~`, cloud roots → `iCloud:` /
/// `GoogleDrive:` etc.
pub fn folder(path: &str, home: &str) -> String {
    let cloud_docs = format!("{home}/Library/Mobile Documents/com~apple~CloudDocs");
    let cloud_storage = format!("{home}/Library/CloudStorage/");
    if let Some(rest) = path.strip_prefix(&cloud_docs) {
        return format!("iCloud:{}", if rest.is_empty() { "/" } else { rest });
    }
    if let Some(rest) = path.strip_prefix(&cloud_storage) {
        // "GoogleDrive-me@example.com/My Drive/x" → "GoogleDrive:/My Drive/x"
        let (provider, tail) = rest.split_once('/').map_or((rest, ""), |(p, t)| (p, t));
        let short = provider.split_once('-').map_or(provider, |(p, _)| p);
        return format!("{short}:/{tail}");
    }
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.into(),
    }
}

/// Keep the end of `s` within `width` columns, prefixing "…" when cut.
pub fn truncate_left(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.into();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: Vec<char> = Vec::new();
    let mut w = 1; // the ellipsis
    for c in s.chars().rev() {
        let cw = c.width().unwrap_or(0);
        if w + cw > width {
            break;
        }
        w += cw;
        out.push(c);
    }
    out.push('…');
    out.iter().rev().collect()
}

/// Local "YYYY-MM-DD HH:MM:SS" for log lines.
pub fn stamp(t: i64) -> String {
    // SAFETY: localtime_r on stack values we own.
    let tm = unsafe {
        let tt = t as libc::time_t;
        let mut tm = std::mem::zeroed::<libc::tm>();
        libc::localtime_r(&tt, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size(0, false), "0 B");
        assert_eq!(size(999, false), "999 B");
        assert_eq!(size(1536, false), "1.5 K");
        assert_eq!(size(30 * 1024 * 1024, false), "30 M");
        assert_eq!(size(5, true), "");
    }

    #[test]
    fn folders() {
        let h = "/Users/me";
        assert_eq!(folder("/Users/me", h), "~");
        assert_eq!(folder("/Users/me/code", h), "~/code");
        assert_eq!(folder("/Users/meow", h), "/Users/meow");
        assert_eq!(
            folder(
                "/Users/me/Library/Mobile Documents/com~apple~CloudDocs/Desktop",
                h
            ),
            "iCloud:/Desktop"
        );
        assert_eq!(
            folder(
                "/Users/me/Library/CloudStorage/GoogleDrive-a@b.com/My Drive/x",
                h
            ),
            "GoogleDrive:/My Drive/x"
        );
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate_left("abcdef", 10), "abcdef");
        assert_eq!(truncate_left("abcdef", 4), "…def");
        assert_eq!(truncate_left("ab", 0), "");
    }

    #[test]
    fn dates() {
        let now = 1_766_050_000; // 2025-12-18
        assert_eq!(date(now as u32, now).len(), 5); // HH:MM
        assert!(date((now - 40 * 86400) as u32, now).len() <= 6);
        assert!(date(1_600_000_000, now).starts_with("2020-"));
    }
}
