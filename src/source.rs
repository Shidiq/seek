//! Where the UI gets its rows from: the in-process index ([`LocalSource`]) or the
//! daemon over its socket (`ipc::RemoteSource`). The UI asks for one window of the
//! results of a query and gets a [`Page`] of rows ready to draw.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::fuzzy::{Results, Searcher, Sort};
use crate::index::{Index, NONE};
use crate::watch::Shared;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageReq {
    pub query: String,
    pub sort: Sort,
    /// First result position wanted.
    pub offset: u32,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Row {
    /// Position in the sorted results.
    pub pos: u32,
    pub name: String,
    /// Absolute path of the folder holding the entry.
    pub folder: String,
    pub size: u64,
    pub mtime: u32,
    /// `index::flag` bits.
    pub flags: u32,
}

impl Row {
    pub fn path(&self) -> std::path::PathBuf {
        Path::new(&self.folder).join(&self.name)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    /// Echo of the request this page answers.
    pub query: String,
    pub sort: Sort,
    pub offset: u32,
    pub rows: Vec<Row>,
    pub matched: u64,
    /// Entries searched (or found so far while the first crawl runs).
    pub total: u64,
    pub errors: Vec<String>,
    pub skipped: u64,
    pub building: bool,
    /// Index state the page was built from (generation, length).
    pub version: (u64, u64),
    /// Time the search behind this page took.
    pub search_us: u64,
}

pub trait Source: Send {
    /// Ask for a page; the newest request wins. The answer arrives through `poll`.
    fn request(&mut self, req: PageReq);
    /// The newest finished page, if a new one is ready.
    fn poll(&mut self) -> Option<Page>;
    /// A request is still being answered.
    fn pending(&self) -> bool;
    /// Called on every UI loop: refresh when the index changed under the page.
    fn maintain(&mut self) {}
    /// Wait (tests, bench) until the newest request is answered.
    fn settle(&mut self, timeout: Duration) -> Option<Page>;
    /// "local" or "daemon", for diagnostics.
    fn kind(&self) -> &'static str;
    /// Why no more pages will come (e.g. the daemon went away).
    fn problem(&self) -> Option<String> {
        None
    }
}

/// Build the rows `offset..offset+count` of `results`, skipping entries deleted since.
pub fn build_page(results: &mut Results, ix: &Index, req: &PageReq, generation: u64) -> Page {
    let mut rows = Vec::with_capacity(req.count as usize);
    let mut pos = req.offset as usize;
    let mut buf = Vec::with_capacity(256);
    while rows.len() < req.count as usize && pos < results.len() {
        let Some(m) = results.get(pos, ix) else { break };
        if (m.idx as usize) < ix.len() && ix.entry(m.idx).is_live() {
            let e = *ix.entry(m.idx);
            let folder = if e.parent == NONE {
                let full = ix.full_path(m.idx);
                Path::new(&full)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                ix.full_path_into(e.parent, &mut buf);
                String::from_utf8_lossy(&buf).into_owned()
            };
            rows.push(Row {
                pos: pos as u32,
                name: String::from_utf8_lossy(ix.name(m.idx)).into_owned(),
                folder,
                size: e.size,
                mtime: e.mtime,
                flags: e.flags,
            });
        }
        pos += 1;
    }
    Page {
        query: results.query.clone(),
        sort: results.sort,
        offset: req.offset,
        rows,
        matched: results.len() as u64,
        total: results.live as u64,
        errors: results.errors.clone(),
        skipped: ix.skipped.len() as u64,
        building: false,
        version: (generation, ix.len() as u64),
        search_us: results.elapsed.as_micros() as u64,
    }
}

/// Searches the in-process index on the search thread; pages are cut on the UI
/// thread (only the visible rows, so it is cheap).
pub struct LocalSource {
    shared: Arc<Shared>,
    searcher: Searcher,
    results: Results,
    /// Sequence number of the newest search submitted.
    wanted: u64,
    want: Option<PageReq>,
    ready: Option<Page>,
    building: Arc<AtomicBool>,
    refreshed_at: Instant,
    /// `Shared::epoch` when the newest search was submitted.
    epoch: u64,
}

impl LocalSource {
    pub fn new(
        shared: Arc<Shared>,
        notify: Arc<dyn Fn() + Send + Sync>,
        building: Arc<AtomicBool>,
    ) -> Self {
        let searcher = Searcher::new(Arc::clone(&shared), notify);
        LocalSource {
            shared,
            searcher,
            results: Results::empty(),
            wanted: 0,
            want: None,
            ready: None,
            building,
            refreshed_at: Instant::now(),
            epoch: 0,
        }
    }

    fn submit(&mut self, req: &PageReq) {
        self.epoch = self.shared.epoch.load(Ordering::Acquire);
        self.wanted = self.searcher.submit(&req.query, req.sort);
        self.refreshed_at = Instant::now();
    }

    fn take(&mut self, r: Results) {
        let old = std::mem::replace(&mut self.results, r);
        self.searcher.recycle(old);
    }

    fn cut(&mut self) {
        let Some(req) = self.want.clone() else { return };
        let ix = self.shared.index.read().expect("index lock");
        if self.shared.epoch.load(Ordering::Acquire) != self.epoch {
            // The index was replaced: these results name entries of the old one.
            drop(ix);
            self.submit(&req);
            return;
        }
        self.results.set_sort(req.sort);
        let generation = self.shared.generation.load(Ordering::Acquire);
        let mut page = build_page(&mut self.results, &ix, &req, generation);
        page.sort = req.sort;
        if self.building.load(Ordering::Relaxed) {
            page.building = true;
            page.total = ix.len() as u64;
        }
        self.ready = Some(page);
    }
}

impl Source for LocalSource {
    fn request(&mut self, req: PageReq) {
        let same_query = req.query == self.results.query && self.results.seq != 0;
        let searching = self.pending() && self.want.as_ref().is_some_and(|w| w.query == req.query);
        self.want = Some(req.clone());
        if same_query && !self.pending() {
            // Paging or re-sorting the current results: no new search.
            self.cut();
        } else if !searching {
            self.submit(&req);
        }
    }

    fn poll(&mut self) -> Option<Page> {
        if let Some(r) = self.searcher.poll()
            && r.seq > self.results.seq
        {
            self.take(r);
            if !self.pending() {
                self.cut();
            }
        }
        self.ready.take()
    }

    fn pending(&self) -> bool {
        self.results.seq < self.wanted
    }

    fn maintain(&mut self) {
        let every = Duration::from_millis(if self.building.load(Ordering::Relaxed) {
            200
        } else {
            300
        });
        if self.pending() || self.refreshed_at.elapsed() < every {
            return;
        }
        let Some(req) = self.want.clone() else { return };
        let generation = self.shared.generation.load(Ordering::Acquire);
        let len = self.shared.index.read().expect("index lock").len();
        if generation != self.results.generation || len != self.results.index_len {
            self.submit(&req);
        }
    }

    fn settle(&mut self, timeout: Duration) -> Option<Page> {
        let deadline = Instant::now() + timeout;
        while self.pending() {
            let left = deadline.checked_duration_since(Instant::now())?;
            if let Some(r) = self
                .searcher
                .wait(self.wanted, left.min(Duration::from_millis(50)))
            {
                self.take(r);
            }
        }
        self.cut();
        self.ready.take()
    }

    fn kind(&self) -> &'static str {
        "local"
    }
}
