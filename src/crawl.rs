//! Filesystem crawling.
//!
//! [`Crawler`] is the seam: [`JwalkCrawler`] is the parallel MVP backend; a
//! `getattrlistbulk(2)` backend can implement the same trait later.

use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use jwalk::{ClientState, Parallelism, WalkDirGeneric};

use crate::config::{Config, Rules};
use crate::index::{Index, Meta, flag};

/// Receives crawled entries, parents before children.
pub trait CrawlSink {
    /// Add `name` under `parent`; return the new entry's index.
    fn entry(&mut self, parent: u32, name: &[u8], meta: &Meta) -> u32;
    /// A folder could not be read.
    fn unreadable(&mut self, _idx: Option<u32>, _path: &Path) {}
}

impl CrawlSink for Index {
    fn entry(&mut self, parent: u32, name: &[u8], meta: &Meta) -> u32 {
        self.add_child(parent, name, meta)
    }
    fn unreadable(&mut self, idx: Option<u32>, _path: &Path) {
        if let Some(i) = idx {
            self.entries[i as usize].flags |= flag::UNREADABLE;
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct CrawlReport {
    pub entries: u64,
    /// Folders that returned EPERM / EACCES (usually macOS privacy protection).
    pub skipped: Vec<PathBuf>,
    /// Other errors (vanished files, I/O errors).
    pub errors: u64,
}

pub trait Crawler: Send + Sync {
    /// Crawl everything below `dir` and attach it under `attach_to`, which must be the
    /// index entry for `dir` itself.
    fn crawl(
        &self,
        dir: &Path,
        attach_to: u32,
        rules: &Arc<Rules>,
        sink: &mut dyn CrawlSink,
    ) -> CrawlReport;
}

/// The crawler chosen in the config, with `threads` overriding `crawl_threads`
/// (1 = serial, for small rescans).
pub fn make(config: &Config, threads: Option<usize>) -> Box<dyn Crawler> {
    let threads = threads.unwrap_or(config.crawl_threads);
    match config.crawler.as_str() {
        "jwalk" => Box::new(JwalkCrawler::new(threads)),
        _ => Box::new(crate::bulk::BulkCrawler::new(threads)),
    }
}

pub struct JwalkCrawler {
    pub threads: usize,
}

impl JwalkCrawler {
    pub fn new(threads: usize) -> Self {
        let threads = if threads == 0 {
            // Crawling is syscall-bound (getdirentries + lstat); oversubscribing the
            // cores keeps the kernel busy while threads block.
            std::thread::available_parallelism().map_or(8, |n| n.get() * 2)
        } else {
            threads
        };
        Self { threads }
    }
}

#[derive(Debug, Default)]
struct State;

impl ClientState for State {
    type ReadDirState = ();
    type DirEntryState = Option<Meta>;
}

impl Crawler for JwalkCrawler {
    fn crawl(
        &self,
        dir: &Path,
        attach_to: u32,
        rules: &Arc<Rules>,
        sink: &mut dyn CrawlSink,
    ) -> CrawlReport {
        let rules = Arc::clone(rules);
        let walk = WalkDirGeneric::<State>::new(dir)
            .skip_hidden(false)
            .follow_links(false)
            .sort(false)
            .parallelism(if self.threads <= 1 {
                Parallelism::Serial
            } else {
                Parallelism::RayonNewPool(self.threads)
            })
            .process_read_dir(move |_depth, parent, _state, children| {
                // Runs on worker threads: filter and lstat here so it happens in parallel.
                children.retain_mut(|res| {
                    let Ok(e) = res else { return true };
                    let path = parent.join(&e.file_name);
                    if rules.excludes(&e.file_name, &path) {
                        return false;
                    }
                    match std::fs::symlink_metadata(&path) {
                        Ok(m) => {
                            let meta = Meta::from_metadata(&m);
                            if !meta.is_dir {
                                e.read_children = None;
                            }
                            e.client_state = Some(meta);
                            true
                        }
                        // Vanished between readdir and lstat.
                        Err(_) => false,
                    }
                });
            });

        let mut report = CrawlReport::default();
        // stack[d] = index entry of the folder at depth d on the current branch.
        let mut stack: Vec<u32> = vec![attach_to];
        for res in walk {
            match res {
                Ok(e) => {
                    if e.depth == 0 {
                        continue;
                    }
                    let Some(meta) = e.client_state else { continue };
                    stack.truncate(e.depth);
                    let parent = stack[e.depth - 1];
                    let idx = sink.entry(parent, e.file_name.as_bytes(), &meta);
                    report.entries += 1;
                    if meta.is_dir {
                        stack.push(idx);
                    }
                    // jwalk attaches a failed read_dir to the folder's own entry.
                    if let Some(err) = e.read_children.as_ref().and_then(|rc| rc.error()) {
                        if is_denied(err) {
                            let path = e.parent_path.join(&e.file_name);
                            sink.unreadable(Some(idx), &path);
                            report.skipped.push(path);
                        } else {
                            report.errors += 1;
                        }
                    }
                }
                Err(err) => match err.path() {
                    Some(p) if is_denied(&err) => {
                        sink.unreadable(None, p);
                        report.skipped.push(p.to_path_buf());
                    }
                    _ => report.errors += 1,
                },
            }
        }
        report
    }
}

fn is_denied(err: &jwalk::Error) -> bool {
    err.io_error()
        .is_some_and(|io| io.kind() == io::ErrorKind::PermissionDenied)
}

/// Result of a full index build.
pub struct BuildReport {
    pub entries: u64,
    pub skipped: Vec<PathBuf>,
    pub errors: u64,
    pub elapsed: Duration,
}

/// Build a fresh index of every configured root.
pub fn build_index(
    config: &Config,
    crawler: &dyn Crawler,
    progress: impl FnMut(&Path),
) -> (Index, BuildReport) {
    let lock = RwLock::new(Index::new());
    let report = build_shared(config, crawler, &lock, progress);
    (lock.into_inner().expect("index lock"), report)
}

/// Build into a shared index, taking the write lock per entry so readers (the UI
/// and its matcher) see results while the crawl is still running.
pub fn build_shared(
    config: &Config,
    crawler: &dyn Crawler,
    index: &RwLock<Index>,
    mut progress: impl FnMut(&Path),
) -> BuildReport {
    let start = Instant::now();
    // Record the event id *before* crawling, so a later FSEvents replay also covers
    // changes that happened during the crawl.
    let event_id = crate::fsevents::current_event_id();
    let rules = Arc::new(config.rules());
    *index.write().expect("index lock") = Index::new();
    let mut report = BuildReport {
        entries: 0,
        skipped: vec![],
        errors: 0,
        elapsed: Duration::ZERO,
    };
    for root in config.resolved_roots() {
        progress(&root.path);
        let Ok(m) = std::fs::symlink_metadata(&root.path) else {
            continue;
        };
        let ridx = {
            let mut ix = index.write().expect("index lock");
            let ridx = ix.add_root(&root.path, &Meta::from_metadata(&m), root.cloud);
            if let Some(r) = ix.roots.last_mut() {
                r.volume_uuid = crate::fsevents::volume_uuid(&root.path);
            }
            ridx
        };
        let r = crawler.crawl(&root.path, ridx, &rules, &mut LockedSink(index));
        report.entries += r.entries + 1;
        report.errors += r.errors;
        report.skipped.extend(r.skipped);
    }
    report.elapsed = start.elapsed();
    let mut ix = index.write().expect("index lock");
    ix.event_id = event_id;
    ix.built_unix = crate::now_unix();
    ix.crawl_ms = report.elapsed.as_millis() as u64;
    ix.config_hash = config.index_hash();
    ix.skipped = report
        .skipped
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    ix.names.drop_table();
    report
}

/// A [`CrawlSink`] writing into a locked, shared index.
struct LockedSink<'a>(&'a RwLock<Index>);

impl CrawlSink for LockedSink<'_> {
    fn entry(&mut self, parent: u32, name: &[u8], meta: &Meta) -> u32 {
        self.0
            .write()
            .expect("index lock")
            .add_child(parent, name, meta)
    }
    fn unreadable(&mut self, idx: Option<u32>, path: &Path) {
        self.0.write().expect("index lock").unreadable(idx, path);
    }
}
