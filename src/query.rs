//! Query language: Everything-style filters plus fzf-style fuzzy terms.
//!
//! ```text
//! ext:pdf  ext:py;ipynb      extension (files)
//! path:spert  path:a/b       substring of the full path (smart case)
//! folder:  file:             type
//! dm:today dm:yesterday dm:7d dm:2w dm:3m dm:1y dm:2024 dm:2024-05 dm:2024-05-13
//! size:>100mb size:<=2k size:1mb..1gb size:10mb (= at least)
//! cloud:                     cloud placeholders only (not downloaded)
//! !ext:pdf                   any filter can be negated
//! everything else            fuzzy on the file name: 'exact ^prefix suffix$ !not
//! ```

use crate::index::{Entry, Index, NONE};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Lowercase extensions without the dot.
    Ext(Vec<String>),
    /// Substring of the full path. `ignore_case` when the term has no uppercase.
    Path {
        term: String,
        ignore_case: bool,
    },
    Folder,
    File,
    /// mtime in `[since, until)`, Unix seconds.
    Modified {
        since: i64,
        until: i64,
    },
    /// size in `[min, max]` bytes (files only).
    Size {
        min: u64,
        max: u64,
    },
    Cloud,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub kind: Kind,
    pub negate: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    /// Remaining terms, matched fuzzily against file names.
    pub fuzzy: String,
    pub filters: Vec<Filter>,
    /// Filters that could not be understood (ignored).
    pub errors: Vec<String>,
}

const PREFIXES: [&str; 8] = [
    "ext:", "path:", "folder:", "file:", "dir:", "dm:", "size:", "cloud:",
];

/// Parse `raw` against the clock `now` (Unix seconds; used by `dm:`).
pub fn parse(raw: &str, now: i64) -> Query {
    let mut q = Query::default();
    let mut fuzzy: Vec<&str> = Vec::new();
    for tok in raw.split_whitespace() {
        let (negate, body) = match tok.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, tok),
        };
        let lower = body.to_ascii_lowercase();
        let Some(prefix) = PREFIXES.iter().find(|p| lower.starts_with(*p)) else {
            fuzzy.push(tok);
            continue;
        };
        let value = &body[prefix.len()..];
        let kind = match *prefix {
            "folder:" | "dir:" | "file:" | "cloud:" => {
                let k = match *prefix {
                    "file:" => Kind::File,
                    "cloud:" => Kind::Cloud,
                    _ => Kind::Folder,
                };
                // `folder:spert` = `folder: spert`
                if !value.is_empty() {
                    fuzzy.push(value);
                }
                Ok(Some(k))
            }
            "ext:" => Ok(parse_ext(value)),
            "path:" => Ok((!value.is_empty()).then(|| Kind::Path {
                term: if value.chars().any(char::is_uppercase) {
                    value.to_string()
                } else {
                    value.to_lowercase()
                },
                ignore_case: !value.chars().any(char::is_uppercase),
            })),
            "size:" => parse_size(value).map_err(|e| format!("size:{value}: {e}")),
            "dm:" => parse_dm(value, now).map_err(|e| format!("dm:{value}: {e}")),
            _ => unreachable!(),
        };
        match kind {
            Ok(Some(kind)) => q.filters.push(Filter { kind, negate }),
            // Incomplete while typing (`ext:`): ignore quietly.
            Ok(None) => {}
            Err(e) => q.errors.push(e),
        }
    }
    q.fuzzy = fuzzy.join(" ");
    q
}

fn parse_ext(v: &str) -> Option<Kind> {
    let exts: Vec<String> = v
        .split([';', ','])
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    (!exts.is_empty()).then_some(Kind::Ext(exts))
}

fn parse_bytes(s: &str) -> Result<u64, String> {
    let s = s.trim().to_ascii_lowercase();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num.parse().map_err(|_| format!("bad number {num:?}"))?;
    let mult: u64 = match unit {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        "t" | "tb" | "tib" => 1 << 40,
        _ => return Err(format!("unknown unit {unit:?} (use b, kb, mb, gb, tb)")),
    };
    Ok((n * mult as f64).round() as u64)
}

fn parse_size(v: &str) -> Result<Option<Kind>, String> {
    if v.is_empty() || matches!(v, ">" | "<" | ">=" | "<=" | "=") {
        return Ok(None);
    }
    if let Some((a, b)) = v.split_once("..") {
        let min = if a.is_empty() { 0 } else { parse_bytes(a)? };
        let max = if b.is_empty() {
            u64::MAX
        } else {
            parse_bytes(b)?
        };
        return Ok(Some(Kind::Size { min, max }));
    }
    let (op, rest) = [">=", "<=", ">", "<", "="]
        .iter()
        .find_map(|op| v.strip_prefix(op).map(|r| (*op, r)))
        .unwrap_or((">=", v));
    let n = parse_bytes(rest)?;
    let (min, max) = match op {
        ">=" => (n, u64::MAX),
        ">" => (n.saturating_add(1), u64::MAX),
        "<=" => (0, n),
        "<" => (0, n.saturating_sub(1)),
        _ => (n, n),
    };
    Ok(Some(Kind::Size { min, max }))
}

/// Local midnight at or before `t`, shifted by `days`.
fn local_midnight(t: i64, days: i64) -> i64 {
    // SAFETY: localtime_r / mktime on stack values we own.
    unsafe {
        let tt = t as libc::time_t;
        let mut tm = std::mem::zeroed::<libc::tm>();
        libc::localtime_r(&tt, &mut tm);
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_mday += days as libc::c_int;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

fn local_date(y: i32, mon: i32, d: i32) -> i64 {
    // SAFETY: mktime on a stack value we own; it normalizes out-of-range fields.
    unsafe {
        let mut tm = std::mem::zeroed::<libc::tm>();
        tm.tm_year = y - 1900;
        tm.tm_mon = mon - 1;
        tm.tm_mday = d;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm) as i64
    }
}

fn parse_dm(v: &str, now: i64) -> Result<Option<Kind>, String> {
    let v = v.to_ascii_lowercase();
    if v.is_empty() {
        return Ok(None);
    }
    let far = i64::MAX;
    let k = |since, until| Ok(Some(Kind::Modified { since, until }));
    match v.as_str() {
        "today" => return k(local_midnight(now, 0), far),
        "yesterday" => return k(local_midnight(now, -1), local_midnight(now, 0)),
        _ => {}
    }
    // Relative: 30min, 12h, 7d, 2w, 3m (months), 1y.
    let split = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let (num, unit) = v.split_at(split);
    if !num.is_empty() && !unit.is_empty() && !unit.starts_with('-') {
        let n: i64 = num.parse().map_err(|_| "bad number".to_string())?;
        let secs = match unit {
            "min" => 60,
            "h" => 3600,
            "d" => 86400,
            "w" => 7 * 86400,
            "m" | "mo" => 30 * 86400,
            "y" => 365 * 86400,
            _ => return Err(format!("unknown unit {unit:?} (use min, h, d, w, m, y)")),
        };
        return k(now - n * secs, far);
    }
    // Absolute: 2024, 2024-05, 2024-05-13 (that whole period, local time).
    let parts: Vec<&str> = v.split('-').collect();
    let nums: Result<Vec<i32>, _> = parts.iter().map(|p| p.parse::<i32>()).collect();
    match nums.as_deref() {
        Ok([y]) if parts[0].len() == 4 => k(local_date(*y, 1, 1), local_date(y + 1, 1, 1)),
        Ok([y, m]) if (1..=12).contains(m) => k(local_date(*y, *m, 1), local_date(*y, m + 1, 1)),
        Ok([y, m, d]) if (1..=12).contains(m) && (1..=31).contains(d) => {
            k(local_date(*y, *m, *d), local_date(*y, *m, d + 1))
        }
        _ => Err("use today, yesterday, 7d, 2w, 3m, 1y, 2024, 2024-05 or 2024-05-13".into()),
    }
}

/// Case-insensitive (ASCII) substring test; `needle` must already be lowercase.
pub fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if hay.len() < needle.len() {
        return false;
    }
    if !needle.is_ascii() {
        return String::from_utf8_lossy(hay)
            .to_lowercase()
            .contains(std::str::from_utf8(needle).unwrap_or(""));
    }
    let (first, upper) = (needle[0], needle[0].to_ascii_uppercase());
    hay.windows(needle.len())
        .any(|w| (w[0] == first || w[0] == upper) && w.eq_ignore_ascii_case(needle))
}

fn contains(hay: &[u8], term: &str, ignore_case: bool) -> bool {
    if ignore_case {
        contains_ci(hay, term.as_bytes())
    } else {
        memchr::memmem::find(hay, term.as_bytes()).is_some()
    }
}

/// Filters prepared against one state of the index (path filters need a pass over
/// the tree). Cheap per-entry checks run before fuzzy scoring.
pub struct Prepared<'a> {
    filters: &'a [Filter],
    /// Per path filter without '/': does the entry or an ancestor's name contain it?
    path_masks: Vec<Option<Vec<bool>>>,
}

impl<'a> Prepared<'a> {
    pub fn new(ix: &Index, filters: &'a [Filter]) -> Self {
        let path_masks = filters
            .iter()
            .map(|f| match &f.kind {
                // A term without '/' is inside the path iff it is inside one component.
                Kind::Path { term, ignore_case } if !term.contains('/') => {
                    Some(ancestor_mask(ix, term, *ignore_case))
                }
                _ => None,
            })
            .collect();
        Prepared {
            filters,
            path_masks,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }

    /// Does entry `i` pass every filter? `buf` is scratch space for full paths.
    pub fn accepts(&self, ix: &Index, i: u32, e: &Entry, buf: &mut Vec<u8>) -> bool {
        self.filters.iter().zip(&self.path_masks).all(|(f, mask)| {
            let hit = match &f.kind {
                Kind::Folder => e.is_dir(),
                Kind::File => !e.is_dir(),
                Kind::Cloud => e.is_dataless(),
                Kind::Size { min, max } => !e.is_dir() && (*min..=*max).contains(&e.size),
                Kind::Modified { since, until } => (*since..*until).contains(&(e.mtime as i64)),
                Kind::Ext(exts) => !e.is_dir() && has_ext(ix.name(i), exts),
                Kind::Path { term, ignore_case } => match mask {
                    Some(m) => m[i as usize],
                    None => {
                        ix.full_path_into(i, buf);
                        contains(buf, term, *ignore_case)
                    }
                },
            };
            hit != f.negate
        })
    }
}

fn has_ext(name: &[u8], exts: &[String]) -> bool {
    let Some(dot) = name.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let ext = &name[dot + 1..];
    dot > 0 && exts.iter().any(|x| ext.eq_ignore_ascii_case(x.as_bytes()))
}

/// mask[i] = name(i) or the name of any ancestor contains `term`. Roots count their
/// full path.
fn ancestor_mask(ix: &Index, term: &str, ignore_case: bool) -> Vec<bool> {
    use rayon::prelude::*;
    let n = ix.len();
    let own: Vec<bool> = (0..n as u32)
        .into_par_iter()
        .with_min_len(8192)
        .map(|i| {
            let e = ix.entry(i);
            if e.parent == NONE {
                let p = ix.full_path(i);
                contains(p.as_bytes(), term, ignore_case)
            } else {
                contains(ix.name(i), term, ignore_case)
            }
        })
        .collect();
    // Parents almost always precede children (append-only index); a moved entry can
    // sit before its new parent, so resolve those by walking up.
    const UNKNOWN: u8 = 0;
    let mut state = vec![UNKNOWN; n]; // 1 = false, 2 = true
    let mut chain = Vec::new();
    for i in 0..n {
        if state[i] != UNKNOWN {
            continue;
        }
        let mut cur = i as u32;
        let base = loop {
            let c = cur as usize;
            if state[c] != UNKNOWN {
                break state[c] == 2;
            }
            if own[c] {
                state[c] = 2;
                break true;
            }
            let p = ix.entry(cur).parent;
            if p == NONE {
                state[c] = 1;
                break false;
            }
            chain.push(cur);
            cur = p;
        };
        for c in chain.drain(..) {
            state[c as usize] = if base { 2 } else { 1 };
        }
    }
    state.into_iter().map(|s| s == 2).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Meta;
    use std::path::Path;

    const NOW: i64 = 1_766_050_000; // 2025-12-18

    fn f(kind: Kind) -> Filter {
        Filter {
            kind,
            negate: false,
        }
    }

    #[test]
    fn plain_terms_stay_fuzzy() {
        let q = parse("spert 'exact ^pre suf$ !not", NOW);
        assert_eq!(q.fuzzy, "spert 'exact ^pre suf$ !not");
        assert!(q.filters.is_empty() && q.errors.is_empty());
    }

    #[test]
    fn ext_and_type() {
        let q = parse("ext:PDF spert", NOW);
        assert_eq!(q.filters, vec![f(Kind::Ext(vec!["pdf".into()]))]);
        assert_eq!(q.fuzzy, "spert");
        assert_eq!(
            parse("ext:py;.ipynb", NOW).filters,
            vec![f(Kind::Ext(vec!["py".into(), "ipynb".into()]))]
        );
        assert_eq!(parse("folder:", NOW).filters, vec![f(Kind::Folder)]);
        assert_eq!(parse("dir:", NOW).filters, vec![f(Kind::Folder)]);
        let q = parse("folder:spert", NOW);
        assert_eq!(
            (q.filters, q.fuzzy.as_str()),
            (vec![f(Kind::Folder)], "spert")
        );
        assert_eq!(
            parse("file: cloud:", NOW).filters,
            vec![f(Kind::File), f(Kind::Cloud)]
        );
        assert_eq!(
            parse("!ext:pdf", NOW).filters,
            vec![Filter {
                kind: Kind::Ext(vec!["pdf".into()]),
                negate: true
            }]
        );
        // Incomplete while typing: ignored, no error.
        let q = parse("ext: x", NOW);
        assert!(q.filters.is_empty() && q.errors.is_empty());
    }

    #[test]
    fn path_smart_case() {
        assert_eq!(
            parse("path:Spert", NOW).filters,
            vec![f(Kind::Path {
                term: "Spert".into(),
                ignore_case: false
            })]
        );
        assert_eq!(
            parse("path:spert/fig", NOW).filters,
            vec![f(Kind::Path {
                term: "spert/fig".into(),
                ignore_case: true
            })]
        );
    }

    #[test]
    fn sizes() {
        let s = |v: &str| parse(&format!("size:{v}"), NOW).filters[0].kind.clone();
        assert_eq!(
            s(">100mb"),
            Kind::Size {
                min: 100 * (1 << 20) + 1,
                max: u64::MAX
            }
        );
        assert_eq!(
            s(">=1k"),
            Kind::Size {
                min: 1024,
                max: u64::MAX
            }
        );
        assert_eq!(s("<=2KB"), Kind::Size { min: 0, max: 2048 });
        assert_eq!(
            s("1.5g"),
            Kind::Size {
                min: 1_610_612_736,
                max: u64::MAX
            }
        );
        assert_eq!(
            s("1mb..1gb"),
            Kind::Size {
                min: 1 << 20,
                max: 1 << 30
            }
        );
        assert_eq!(s("..10"), Kind::Size { min: 0, max: 10 });
        assert_eq!(s("=0"), Kind::Size { min: 0, max: 0 });
        let q = parse("size:>12parsecs", NOW);
        assert!(q.filters.is_empty() && q.errors[0].contains("unit"));
        assert!(parse("size:>", NOW).errors.is_empty());
    }

    #[test]
    fn dates() {
        let m = |v: &str| match &parse(&format!("dm:{v}"), NOW).filters[0].kind {
            Kind::Modified { since, until } => (*since, *until),
            k => panic!("{k:?}"),
        };
        let (s, u) = m("today");
        assert!(s <= NOW && NOW - s < 86400 && u == i64::MAX);
        let (ys, yu) = m("yesterday");
        assert_eq!(yu, s);
        assert!((s - ys - 86400).abs() <= 3600, "DST-tolerant day length");
        assert_eq!(m("7d").0, NOW - 7 * 86400);
        assert_eq!(m("12h").0, NOW - 12 * 3600);
        assert_eq!(m("2w").0, NOW - 14 * 86400);
        let (s24, u24) = m("2024");
        assert!(u24 - s24 >= 365 * 86400 - 3600 && u24 - s24 <= 366 * 86400 + 3600);
        let (sm, um) = m("2024-02");
        assert!((um - sm - 29 * 86400).abs() <= 3600, "leap February");
        let (sd, ud) = m("2024-05-13");
        assert!((ud - sd - 86400).abs() <= 3600);
        assert!(!parse("dm:soon", NOW).errors.is_empty());
        assert!(!parse("dm:5q", NOW).errors.is_empty());
    }

    fn sample() -> Index {
        let mut ix = Index::new();
        let d = Meta {
            is_dir: true,
            ..Default::default()
        };
        ix.add_root(Path::new("/Users/me"), &d, false);
        let file = |size, mtime, dataless| Meta {
            size,
            mtime,
            dataless,
            ..Default::default()
        };
        for (p, m) in [
            ("Projects/", d),
            ("Projects/SPERT/", d),
            (
                "Projects/SPERT/report.pdf",
                file(5 << 20, NOW as u32 - 3600, false),
            ),
            ("Projects/SPERT/fig/", d),
            (
                "Projects/SPERT/fig/plot.png",
                file(200 << 10, NOW as u32 - 10 * 86400, true),
            ),
            (
                "Projects/other.pdf",
                file(10, NOW as u32 - 400 * 86400, false),
            ),
            ("notes.PDF.txt", file(1, NOW as u32, false)),
        ] {
            ix.upsert_path(&Path::new("/Users/me").join(p.trim_end_matches('/')), &m)
                .unwrap();
        }
        ix
    }

    fn hits(ix: &Index, q: &str) -> Vec<String> {
        let q = parse(q, NOW);
        let p = Prepared::new(ix, &q.filters);
        let mut buf = Vec::new();
        let mut v: Vec<String> = (0..ix.len() as u32)
            .filter(|&i| p.accepts(ix, i, ix.entry(i), &mut buf))
            .map(|i| ix.full_path(i).trim_start_matches("/Users/me/").to_string())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn filters_select_entries() {
        let ix = sample();
        assert_eq!(
            hits(&ix, "ext:pdf"),
            vec!["Projects/SPERT/report.pdf", "Projects/other.pdf"]
        );
        assert_eq!(hits(&ix, "ext:png;txt").len(), 2);
        assert_eq!(
            hits(&ix, "path:spert ext:pdf"),
            vec!["Projects/SPERT/report.pdf"]
        );
        assert_eq!(
            hits(&ix, "path:spert/fig file:"),
            vec!["Projects/SPERT/fig/plot.png"]
        );
        assert_eq!(
            hits(&ix, "path:SPERT folder:"),
            vec!["Projects/SPERT", "Projects/SPERT/fig"]
        );
        assert!(
            hits(&ix, "path:Spert").is_empty(),
            "uppercase term is case-sensitive"
        );
        assert_eq!(hits(&ix, "path:users file:").len(), 4, "root path counts");
        assert_eq!(hits(&ix, "size:>1mb"), vec!["Projects/SPERT/report.pdf"]);
        assert_eq!(
            hits(&ix, "dm:7d file:"),
            vec!["Projects/SPERT/report.pdf", "notes.PDF.txt"]
        );
        assert_eq!(
            hits(&ix, "dm:1y file: !dm:7d"),
            vec!["Projects/SPERT/fig/plot.png"]
        );
        assert_eq!(hits(&ix, "cloud:"), vec!["Projects/SPERT/fig/plot.png"]);
        assert_eq!(hits(&ix, "!path:projects").len(), 2, "root + notes");
    }

    #[test]
    fn ancestor_mask_handles_moved_entries() {
        let mut ix = sample();
        // Move SPERT under a folder created after it (child index < new parent index).
        ix.upsert_path(
            Path::new("/Users/me/Archive"),
            &Meta {
                is_dir: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ix.rename_path(
            Path::new("/Users/me/Projects/SPERT"),
            Path::new("/Users/me/Archive/SPERT")
        ));
        assert_eq!(
            hits(&ix, "path:archive ext:pdf"),
            vec!["Archive/SPERT/report.pdf"]
        );
        assert_eq!(
            hits(&ix, "path:projects ext:pdf"),
            vec!["Projects/other.pdf"]
        );
    }
}
