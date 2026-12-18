//! Fuzzy search over the index's own name arena.
//!
//! Scores with `nucleo-matcher` (the matcher Helix and nucleo use), but scans the
//! index directly instead of keeping a copy of every name: names sit back to back in
//! one buffer, so the scan streams through memory. Only the rows that are shown get
//! sorted. A query that extends the previous one only re-checks the previous matches
//! (plus entries added since). A newer query cancels a running scan. Filters from
//! the query language (`ext:`, `dm:`, …) run before scoring.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Matcher, Utf32Str};
use rayon::prelude::*;

use crate::index::Index;
use crate::query::{self, Filter, Prepared};
use crate::watch::Shared;

/// Entries per parallel work unit (and per cancellation check).
const CHUNK: usize = 16 * 1024;
/// Rows sorted eagerly; more are sorted on demand when scrolling.
const TOP: usize = 512;

pub fn matcher_config() -> nucleo_matcher::Config {
    let mut c = nucleo_matcher::Config::DEFAULT;
    // Names, not paths: favour matches at the start of the name.
    c.prefer_prefix = true;
    c
}

pub fn parse(query: &str) -> Pattern {
    Pattern::parse(query, CaseMatching::Smart, Normalization::Smart)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub score: u32,
    /// Name length in bytes: shorter names win ties.
    pub len: u32,
    pub idx: u32,
}

/// Result order. `Ctrl-S` cycles through them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Sort {
    #[default]
    Score,
    /// Newest first.
    Modified,
    /// Largest first.
    Size,
    /// A → Z, ignoring case.
    Name,
}

impl Sort {
    pub fn next(self) -> Sort {
        match self {
            Sort::Score => Sort::Modified,
            Sort::Modified => Sort::Size,
            Sort::Size => Sort::Name,
            Sort::Name => Sort::Score,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Sort::Score => "best match",
            Sort::Modified => "newest",
            Sort::Size => "largest",
            Sort::Name => "name",
        }
    }

    pub fn parse(s: &str) -> Option<Sort> {
        match s {
            "score" | "match" => Some(Sort::Score),
            "modified" | "date" | "dm" | "newest" => Some(Sort::Modified),
            "size" | "largest" => Some(Sort::Size),
            "name" => Some(Sort::Name),
            _ => None,
        }
    }
}

fn by_score(a: &Match, b: &Match) -> std::cmp::Ordering {
    b.score
        .cmp(&a.score)
        .then(a.len.cmp(&b.len))
        .then(a.idx.cmp(&b.idx))
}

fn compare(sort: Sort, ix: &Index, a: &Match, b: &Match) -> std::cmp::Ordering {
    let (ea, eb) = (ix.entry(a.idx), ix.entry(b.idx));
    match sort {
        Sort::Score => by_score(a, b),
        Sort::Modified => eb.mtime.cmp(&ea.mtime).then_with(|| by_score(a, b)),
        Sort::Size => eb.size.cmp(&ea.size).then_with(|| by_score(a, b)),
        Sort::Name => {
            let lower = |n: &[u8]| n.iter().map(u8::to_ascii_lowercase).collect::<Vec<u8>>();
            lower(ix.name(a.idx))
                .cmp(&lower(ix.name(b.idx)))
                .then(a.idx.cmp(&b.idx))
        }
    }
}

/// Matches for one query against one state of the index.
#[derive(Debug, Clone)]
pub struct Results {
    pub seq: u64,
    pub query: String,
    /// Fuzzy part of the query (for highlighting).
    pub pattern: Pattern,
    pub sort: Sort,
    /// Filters in the query that could not be understood.
    pub errors: Vec<String>,
    pub items: Vec<Match>,
    /// `items[..sorted]` is in final order.
    sorted: usize,
    /// Index state the results were computed against.
    pub index_len: usize,
    pub generation: u64,
    pub live: usize,
    pub elapsed: Duration,
}

impl Results {
    pub fn empty() -> Self {
        Results {
            seq: 0,
            query: String::new(),
            pattern: parse(""),
            sort: Sort::Score,
            errors: Vec::new(),
            items: Vec::new(),
            sorted: 0,
            index_len: 0,
            generation: 0,
            live: 0,
            elapsed: Duration::ZERO,
        }
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Make sure the first `n` items are in final order (partial selection sort, so
    /// only what is shown gets sorted).
    pub fn ensure_sorted(&mut self, n: usize, ix: &Index) {
        let n = n.min(self.items.len());
        if n <= self.sorted {
            return;
        }
        let sort = self.sort;
        let cmp = |a: &Match, b: &Match| compare(sort, ix, a, b);
        let rest = &mut self.items[self.sorted..];
        let k = n - self.sorted;
        if k < rest.len() {
            rest.select_nth_unstable_by(k - 1, cmp);
        }
        rest[..k].sort_unstable_by(cmp);
        self.sorted = n;
    }

    pub fn get(&mut self, pos: usize, ix: &Index) -> Option<Match> {
        if pos >= self.sorted {
            self.ensure_sorted((pos + 1).max(self.sorted + TOP), ix);
        }
        self.items.get(pos).copied()
    }

    /// Re-order for another sort mode (lazily: only what gets shown is sorted).
    pub fn set_sort(&mut self, sort: Sort) {
        if sort == self.sort {
            return;
        }
        self.sort = sort;
        self.sorted = if self.keeps_index_order() {
            self.items.len()
        } else {
            0
        };
    }

    /// Without fuzzy terms, "best match" means index order (folder by folder).
    fn keeps_index_order(&self) -> bool {
        self.sort == Sort::Score && self.pattern.atoms.is_empty()
    }
}

/// Can results for `old` be refined (searched within) for a longer query?
fn refinable(old: &str) -> bool {
    if old.is_empty() {
        // Searching within "everything that passed the same filters".
        return true;
    }
    if old.ends_with('\\') {
        return false;
    }
    // Typing after `!x` loosens a negation; after `x$` it turns a suffix atom into a
    // fuzzy one. Neither is a subset of the old matches.
    let p = parse(old);
    match p.atoms.last() {
        Some(a) => !a.negative && !matches!(a.kind, AtomKind::Postfix | AtomKind::Exact),
        None => false,
    }
}

/// Score entries `ids` (or all entries in `range` when `ids` is None). Returns None
/// when cancelled.
fn scan(
    ix: &Index,
    pattern: &Pattern,
    filters: &Prepared,
    range: std::ops::Range<usize>,
    ids: Option<&[u32]>,
    cancel: &(dyn Fn() -> bool + Sync),
    items: &mut Vec<Match>,
) -> Option<usize> {
    let cfg = matcher_config();
    let n = ids.map_or(range.len(), <[u32]>::len);
    let chunks = n.div_ceil(CHUNK);
    let empty = pattern.atoms.is_empty();
    let parts: Vec<Option<(Vec<Match>, usize)>> = (0..chunks)
        .into_par_iter()
        .map_init(
            || {
                (
                    Matcher::new(cfg.clone()),
                    Vec::<char>::new(),
                    Vec::<u8>::new(),
                )
            },
            |(matcher, buf, path_buf), c| {
                if cancel() {
                    return None;
                }
                let lo = c * CHUNK;
                let hi = (lo + CHUNK).min(n);
                let mut out = Vec::new();
                let mut live = 0;
                for k in lo..hi {
                    let i = match ids {
                        Some(ids) => ids[k],
                        None => (range.start + k) as u32,
                    };
                    let e = ix.entry(i);
                    if !e.is_live() {
                        continue;
                    }
                    live += 1;
                    if !filters.is_empty() && !filters.accepts(ix, i, e, path_buf) {
                        continue;
                    }
                    let name = ix.name(i);
                    if empty {
                        out.push(Match {
                            score: 0,
                            len: name.len() as u32,
                            idx: i,
                        });
                        continue;
                    }
                    let lossy;
                    let s = match std::str::from_utf8(name) {
                        Ok(s) => s,
                        Err(_) => {
                            lossy = String::from_utf8_lossy(name).into_owned();
                            &lossy
                        }
                    };
                    if let Some(score) = pattern.score(Utf32Str::new(s, buf), matcher) {
                        out.push(Match {
                            score,
                            len: name.len() as u32,
                            idx: i,
                        });
                    }
                }
                Some((out, live))
            },
        )
        .collect();
    let mut live = 0;
    let total: usize = parts
        .iter()
        .map(|p| p.as_ref().map_or(0, |(v, _)| v.len()))
        .sum();
    items.reserve(total);
    for p in parts {
        let (v, l) = p?;
        items.extend(v);
        live += l;
    }
    Some(live)
}

/// What a later, longer query can search within.
#[derive(Debug, Clone, Default)]
pub struct Prev {
    /// Fuzzy part and filters of the query these ids answer.
    pub fuzzy: String,
    pub filters: Vec<Filter>,
    pub generation: u64,
    pub index_len: usize,
    pub live: usize,
    /// Matched entries in index order (sequential memory access when re-checked).
    pub ids: Vec<u32>,
}

/// One search, synchronously. `prev` enables refinement when it applies; it is
/// replaced with the state for the next refinement.
pub fn search(
    ix: &Index,
    generation: u64,
    query: &str,
    sort: Sort,
    seq: u64,
    prev: &mut Option<Prev>,
    cancel: &(dyn Fn() -> bool + Sync),
) -> Option<Results> {
    search_into(ix, generation, query, sort, seq, prev, cancel, Vec::new())
}

/// [`search`] reusing `buf` (e.g. the items of results no longer shown).
#[allow(clippy::too_many_arguments)]
pub fn search_into(
    ix: &Index,
    generation: u64,
    query: &str,
    sort: Sort,
    seq: u64,
    prev: &mut Option<Prev>,
    cancel: &(dyn Fn() -> bool + Sync),
    mut items: Vec<Match>,
) -> Option<Results> {
    items.clear();
    let start = Instant::now();
    let q = query::parse(query, crate::now_unix() as i64);
    let pattern = parse(&q.fuzzy);
    let filters = Prepared::new(ix, &q.filters);
    let len = ix.len();
    let refine = prev.as_ref().filter(|p| {
        p.generation == generation
            && p.index_len <= len
            && p.filters == q.filters
            && q.fuzzy.starts_with(p.fuzzy.as_str())
            && refinable(&p.fuzzy)
    });
    let live = match refine {
        Some(p) => {
            scan(
                ix,
                &pattern,
                &filters,
                0..0,
                Some(&p.ids),
                cancel,
                &mut items,
            )?;
            // Entries appended since (e.g. while the first crawl streams in).
            p.live
                + scan(
                    ix,
                    &pattern,
                    &filters,
                    p.index_len..len,
                    None,
                    cancel,
                    &mut items,
                )?
        }
        None => scan(ix, &pattern, &filters, 0..len, None, cancel, &mut items)?,
    };
    // Scan output is in index order: keep that order for the next refinement,
    // reusing the old id buffer.
    let mut p = prev.take().unwrap_or_default();
    p.fuzzy.clone_from(&q.fuzzy);
    p.filters.clone_from(&q.filters);
    p.generation = generation;
    p.index_len = len;
    p.live = live;
    p.ids.clear();
    p.ids.extend(items.iter().map(|m| m.idx));
    *prev = Some(p);
    let mut results = Results {
        seq,
        query: query.to_string(),
        pattern,
        sort,
        errors: q.errors,
        items,
        sorted: 0,
        index_len: len,
        generation,
        live,
        elapsed: Duration::ZERO,
    };
    if results.keeps_index_order() {
        results.sorted = results.items.len();
    } else {
        results.ensure_sorted(TOP, ix);
    }
    results.elapsed = start.elapsed();
    Some(results)
}

struct Req {
    seq: u64,
    query: String,
    sort: Sort,
}

/// Runs searches on a background thread (and its own rayon pool), newest query wins.
pub struct Searcher {
    tx: Option<Sender<Req>>,
    spare: Sender<Vec<Match>>,
    results: Receiver<Results>,
    latest: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Searcher {
    /// `notify` is called after each finished search.
    pub fn new(shared: Arc<Shared>, notify: Arc<dyn Fn() + Send + Sync>) -> Searcher {
        let (tx, rx) = mpsc::channel::<Req>();
        let (rtx, results) = mpsc::channel::<Results>();
        let (spare, spare_rx) = mpsc::channel::<Vec<Match>>();
        let latest = Arc::new(AtomicU64::new(0));
        let lat = Arc::clone(&latest);
        let thread = std::thread::Builder::new()
            .name("seek-search".into())
            .spawn(move || {
                let pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(search_threads())
                    .thread_name(|i| format!("seek-match-{i}"))
                    .build()
                    .expect("search pool");
                let mut prev: Option<Prev> = None;
                while let Ok(mut req) = rx.recv() {
                    // Skip to the newest request.
                    while let Ok(r) = rx.try_recv() {
                        req = r;
                    }
                    let cancel = || lat.load(Ordering::Acquire) != req.seq;
                    // Reuse the largest returned buffer; drop the rest.
                    let buf = spare_rx
                        .try_iter()
                        .max_by_key(Vec::capacity)
                        .unwrap_or_default();
                    let out = pool.install(|| {
                        let ix = shared.index.read().expect("index lock");
                        let generation = shared.generation.load(Ordering::Acquire);
                        search_into(
                            &ix, generation, &req.query, req.sort, req.seq, &mut prev, &cancel, buf,
                        )
                    });
                    if let Some(r) = out {
                        if rtx.send(r).is_err() {
                            return;
                        }
                        notify();
                    }
                }
            })
            .expect("spawn search thread");
        Searcher {
            tx: Some(tx),
            spare,
            results,
            latest,
            thread: Some(thread),
        }
    }

    /// Start a search; returns its sequence number.
    pub fn submit(&self, query: &str, sort: Sort) -> u64 {
        let seq = self.latest.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(tx) = &self.tx {
            let _ = tx.send(Req {
                seq,
                query: query.to_string(),
                sort,
            });
        }
        seq
    }

    pub fn latest_seq(&self) -> u64 {
        self.latest.load(Ordering::Acquire)
    }

    /// Hand back results that are no longer shown, so their buffer is reused.
    pub fn recycle(&self, old: Results) {
        if old.items.capacity() > 0 {
            let _ = self.spare.send(old.items);
        }
    }

    /// The newest finished results, if any arrived.
    pub fn poll(&self) -> Option<Results> {
        self.results.try_iter().last()
    }

    /// Block until results for `seq` (or newer) arrive.
    pub fn wait(&self, seq: u64, timeout: Duration) -> Option<Results> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let r = self.results.recv_timeout(left).ok()?;
            if r.seq >= seq {
                return Some(r);
            }
        }
    }
}

impl Drop for Searcher {
    fn drop(&mut self) {
        self.latest.fetch_add(1, Ordering::AcqRel); // cancel a running scan
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Threads for the search pool. The scan reads names sequentially from one buffer,
/// so every core helps (measured on M5, 1.69M names, real terminal: p95 35 ms with
/// the 4 performance cores, 24 ms with all 10). `SEEK_MATCH_THREADS` overrides.
fn search_threads() -> usize {
    std::env::var("SEEK_MATCH_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(8, |n| n.get()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Meta;
    use std::path::Path;

    fn index(names: &[&str]) -> Index {
        let mut ix = Index::new();
        let r = ix.add_root(
            Path::new("/r"),
            &Meta {
                is_dir: true,
                ..Default::default()
            },
            false,
        );
        for n in names {
            ix.add_child(r, n.as_bytes(), &Meta::default());
        }
        ix
    }

    fn names(ix: &Index, r: &mut Results) -> Vec<String> {
        (0..r.len())
            .map(|i| String::from_utf8_lossy(ix.name(r.get(i, ix).unwrap().idx)).into_owned())
            .collect()
    }

    const NO: &(dyn Fn() -> bool + Sync) = &|| false;

    #[test]
    fn ranks_prefix_and_short_names_first() {
        let ix = index(&[
            "notes-report.md",
            "report.pdf",
            "my_report_final_v2.pdf",
            "unrelated.txt",
            "rpt.doc",
        ]);
        let mut r = search(&ix, 0, "report", Sort::Score, 1, &mut None, NO).unwrap();
        let n = names(&ix, &mut r);
        assert_eq!(n[0], "report.pdf");
        assert!(!n.contains(&"unrelated.txt".to_string()));
        assert_eq!(r.live, 6); // root + 5
    }

    #[test]
    fn refinement_equals_full_search() {
        let words: Vec<String> = (0..50_000)
            .map(|i| format!("file_{i}_{}.txt", ["ab", "cd", "abc"][i % 3]))
            .collect();
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let ix = index(&refs);
        let mut prev = None;
        search(&ix, 0, "ab", Sort::Score, 1, &mut prev, NO).unwrap();
        let mut refined = search(&ix, 0, "abc 1", Sort::Score, 2, &mut prev, NO).unwrap();
        let mut full = search(&ix, 0, "abc 1", Sort::Score, 3, &mut None, NO).unwrap();
        assert_eq!(names(&ix, &mut refined), names(&ix, &mut full));
        // Not refinable: negation and suffix atoms.
        assert!(!refinable("!ab"));
        assert!(!refinable("pdf$"));
        assert!(refinable("^rep"));
    }

    #[test]
    fn refinement_sees_appended_entries_and_skips_deleted() {
        let mut ix = index(&["alpha.txt", "beta.txt"]);
        let mut prev = None;
        search(&ix, 0, "a", Sort::Score, 1, &mut prev, NO).unwrap();
        let r = ix.roots[0].idx;
        // Appended without a generation bump (the first crawl streaming in): refined.
        ix.add_child(r, b"alphabet.md", &Meta::default());
        let mut second = search(&ix, 0, "al", Sort::Score, 2, &mut prev, NO).unwrap();
        assert_eq!(names(&ix, &mut second), vec!["alpha.txt", "alphabet.md"]);
        // Removed: never returned, refined or not.
        let gone = ix.lookup(Path::new("/r/alpha.txt")).unwrap();
        ix.remove(gone);
        let mut res = search(&ix, 0, "alp", Sort::Score, 3, &mut prev, NO).unwrap();
        assert_eq!(names(&ix, &mut res), vec!["alphabet.md"]);
    }

    #[test]
    fn empty_query_lists_everything_in_index_order() {
        let ix = index(&["b", "a", "c"]);
        let mut r = search(&ix, 0, "", Sort::Score, 1, &mut None, NO).unwrap();
        assert_eq!(names(&ix, &mut r), vec!["r", "b", "a", "c"]);
    }

    #[test]
    fn cancel_returns_none() {
        let ix = index(&["a"; 100]);
        assert!(search(&ix, 0, "a", Sort::Score, 1, &mut None, &|| true).is_none());
    }

    #[test]
    fn lazy_sort_matches_full_sort() {
        let words: Vec<String> = (0..5_000)
            .map(|i| format!("{}x{}", "a".repeat(i % 7), i))
            .collect();
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        let ix = index(&refs);
        let mut r = search(&ix, 0, "ax", Sort::Score, 1, &mut None, NO).unwrap();
        let lazy: Vec<Match> = (0..r.len()).map(|i| r.get(i, &ix).unwrap()).collect();
        let mut all = lazy.clone();
        all.sort_unstable_by(by_score);
        assert_eq!(lazy, all);
    }

    #[test]
    fn searcher_newest_wins() {
        let shared = Arc::new(Shared::new(index(&["one.txt", "two.txt", "three.md"])));
        let s = Searcher::new(shared, Arc::new(|| {}));
        s.submit("o", Sort::Score);
        let seq = s.submit("md", Sort::Score);
        let r = s.wait(seq, Duration::from_secs(5)).unwrap();
        assert_eq!(r.query, "md");
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn filters_narrow_and_refine() {
        let mut ix = Index::new();
        let r = ix.add_root(
            Path::new("/r"),
            &Meta {
                is_dir: true,
                ..Default::default()
            },
            false,
        );
        for (n, size) in [
            ("a.pdf", 10),
            ("b.pdf", 5_000_000),
            ("ab.txt", 1),
            ("abc.pdf", 7),
        ] {
            ix.add_child(
                r,
                n.as_bytes(),
                &Meta {
                    size,
                    ..Default::default()
                },
            );
        }
        let mut prev = None;
        let mut r1 = search(&ix, 0, "ext:pdf", Sort::Score, 1, &mut prev, NO).unwrap();
        assert_eq!(
            names(&ix, &mut r1),
            vec!["a.pdf", "b.pdf", "abc.pdf"],
            "index order"
        );
        // Fuzzy text after unchanged filters refines within the filtered set.
        let mut r2 = search(&ix, 0, "ext:pdf ab", Sort::Score, 2, &mut prev, NO).unwrap();
        assert_eq!(names(&ix, &mut r2), vec!["abc.pdf"]);
        let mut r3 = search(&ix, 0, "ext:pdf size:>1mb", Sort::Score, 3, &mut prev, NO).unwrap();
        assert_eq!(names(&ix, &mut r3), vec!["b.pdf"]);
        let r4 = search(&ix, 0, "size:>1zb", Sort::Score, 4, &mut prev, NO).unwrap();
        assert_eq!(r4.errors.len(), 1);
    }

    #[test]
    fn sort_modes() {
        let mut ix = Index::new();
        let r = ix.add_root(
            Path::new("/r"),
            &Meta {
                is_dir: true,
                ..Default::default()
            },
            false,
        );
        for (n, size, mtime) in [
            ("Beta.md", 30, 100),
            ("alpha.md", 10, 300),
            ("gamma.md", 20, 200),
        ] {
            ix.add_child(
                r,
                n.as_bytes(),
                &Meta {
                    size,
                    mtime,
                    ..Default::default()
                },
            );
        }
        let mut res = search(&ix, 0, "md", Sort::Modified, 1, &mut None, NO).unwrap();
        assert_eq!(
            names(&ix, &mut res),
            vec!["alpha.md", "gamma.md", "Beta.md"]
        );
        res.set_sort(Sort::Size);
        assert_eq!(
            names(&ix, &mut res),
            vec!["Beta.md", "gamma.md", "alpha.md"]
        );
        res.set_sort(Sort::Name);
        assert_eq!(
            names(&ix, &mut res),
            vec!["alpha.md", "Beta.md", "gamma.md"]
        );
        assert_eq!(Sort::Name.next(), Sort::Score);
    }
}
