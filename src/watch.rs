//! Live index: FSEvents streams feed an applier thread that keeps the [`Index`] in
//! step with the disk. Also runs periodic cloud-root rescans and snapshot saves.
//!
//! Events are not trusted for *what* happened, only for *where*: each event path is
//! re-checked with `lstat`, so coalesced, reordered or replayed events converge on the
//! current disk state.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::config::{Config, Rules};
use crate::crawl::{self, Crawler, build_index};
use crate::fsevents::{self, Event, Stream, flag as ev};
use crate::index::{Index, Meta, flag};
use crate::snapshot;

/// Why an index was (re)built instead of loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Snapshot,
    Built(String),
}

/// Load the snapshot if it can be used as is. `Err` says why it cannot: missing,
/// corrupt, built with another config, or the volume's FSEvents history was reset.
pub fn load_valid(config: &Config, snap: &Path) -> std::result::Result<Index, String> {
    let ix = match snapshot::load(snap) {
        Ok(ix) => ix,
        Err(_) if !snap.exists() => return Err("no snapshot".into()),
        Err(e) => return Err(format!("{e:#}")),
    };
    if ix.config_hash != config.index_hash() {
        return Err("config changed".into());
    }
    if ix.event_id == 0 {
        return Err("no event id".into());
    }
    if let Some(r) = ix.roots.iter().find(|r| {
        r.volume_uuid.is_some() && r.volume_uuid != fsevents::volume_uuid(Path::new(&r.path))
    }) {
        return Err(format!("FSEvents history reset for {}", r.path));
    }
    Ok(ix)
}

/// [`load_valid`], or crawl everything and save a fresh snapshot.
pub fn load_or_build(
    config: &Config,
    snap: &Path,
    progress: impl FnMut(&Path),
) -> Result<(Index, Origin)> {
    let reason = match load_valid(config, snap) {
        Ok(ix) => return Ok((ix, Origin::Snapshot)),
        Err(why) => why,
    };
    let crawler = crawl::make(config, None);
    let (index, _) = build_index(config, crawler.as_ref(), progress);
    snapshot::save(&index, snap)?;
    Ok((index, Origin::Built(reason)))
}

pub struct Shared {
    pub index: RwLock<Index>,
    /// Bumped after every batch that changed the index.
    pub generation: AtomicU64,
    /// Bumped when the index is replaced by another one (entry ids change meaning).
    pub epoch: AtomicU64,
    pub status: Mutex<Status>,
}

impl Shared {
    pub fn new(index: Index) -> Self {
        Shared {
            index: RwLock::new(index),
            generation: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            status: Mutex::new(Status::default()),
        }
    }

    /// Swap in another index (a rebuild). Results computed on the old one are void.
    pub fn replace(&self, index: Index) -> Index {
        let mut guard = self.index.write().expect("index lock");
        let old = std::mem::replace(&mut *guard, index);
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.generation.fetch_add(1, Ordering::AcqRel);
        old
    }
}

#[derive(Debug, Default, Clone)]
pub struct Status {
    pub events: u64,
    pub added: u64,
    pub removed: u64,
    pub updated: u64,
    pub rescans: u64,
    pub saves: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Where to save snapshots. `None` disables saving.
    pub snapshot: Option<PathBuf>,
    /// Print every change to stderr.
    pub log_changes: bool,
    /// Save at this interval when something changed.
    pub save_every: Option<Duration>,
    pub cloud_rescan_every: Option<Duration>,
    /// FSEvents coalescing latency.
    pub latency: Duration,
}

impl Options {
    pub fn from_config(config: &Config, snapshot: Option<PathBuf>) -> Self {
        Options {
            snapshot,
            log_changes: false,
            save_every: Some(Duration::from_secs(300)),
            cloud_rescan_every: (config.cloud_rescan_minutes > 0)
                .then(|| Duration::from_secs(config.cloud_rescan_minutes * 60)),
            latency: Duration::from_millis(100),
        }
    }
}

enum Msg {
    Events(Vec<Event>),
    Rescan(PathBuf),
    Save {
        event_id: Option<u64>,
        reply: Sender<Result<u64>>,
    },
    Stop,
}

/// Pending history replays (one per stream started with a saved event id).
type Replay = Arc<(Mutex<usize>, Condvar)>;

pub struct Engine {
    pub shared: Arc<Shared>,
    tx: Sender<Msg>,
    streams: Option<Arc<Vec<Stream>>>,
    replay: Replay,
    stop: Arc<AtomicBool>,
    applier: Option<JoinHandle<()>>,
    timer: Option<JoinHandle<()>>,
    has_snapshot: bool,
}

impl Engine {
    /// Start watching every root of `index`, replaying FSEvents history after
    /// `index.event_id`.
    pub fn start(config: &Config, index: Index, opts: Options) -> Result<Engine> {
        Self::start_shared(config, Arc::new(Shared::new(index)), opts)
    }

    /// Like [`Engine::start`], for an index that others already share.
    pub fn start_shared(config: &Config, shared: Arc<Shared>, opts: Options) -> Result<Engine> {
        let rules = Arc::new(config.rules());
        let (since, roots) = {
            let index = shared.index.read().expect("index lock");
            let since = (index.event_id > 0).then_some(index.event_id);
            let roots: Vec<(PathBuf, bool)> = index
                .roots
                .iter()
                .filter(|r| index.entry(r.idx).is_live())
                .map(|r| (PathBuf::from(&r.path), r.cloud))
                .collect();
            (since, roots)
        };
        let (tx, rx) = mpsc::channel();
        let replay: Replay = Arc::new((Mutex::new(0), Condvar::new()));

        let mut streams = Vec::new();
        for (root, _) in &roots {
            // Let FSEvents drop excluded subtrees (e.g. ~/Library) before they reach us.
            let exclude: Vec<PathBuf> = rules
                .exclude_paths
                .iter()
                .filter(|p| p.starts_with(root) && *p != root)
                .cloned()
                .collect();
            let txc = tx.clone();
            match Stream::start(
                std::slice::from_ref(root),
                &exclude,
                since,
                opts.latency.as_secs_f64(),
                move |b| {
                    let _ = txc.send(Msg::Events(b));
                },
            ) {
                Ok(s) => {
                    if since.is_some() {
                        *replay.0.lock().expect("replay lock") += 1;
                    }
                    streams.push(s);
                }
                Err(e) => {
                    shared.status.lock().expect("status lock").last_error =
                        Some(format!("watching {}: {e:#}", root.display()));
                }
            }
        }
        let streams = Arc::new(streams);

        let applier = Applier {
            shared: Arc::clone(&shared),
            rules,
            roots: roots.iter().map(|(p, _)| p.clone()).collect(),
            snapshot: opts.snapshot.clone(),
            replay: Arc::clone(&replay),
            log: opts.log_changes,
            serial: crawl::make(config, Some(1)),
            parallel: crawl::make(config, None),
        };
        let applier = std::thread::Builder::new()
            .name("seek-applier".into())
            .spawn(move || applier.run(rx))?;

        let stop = Arc::new(AtomicBool::new(false));
        let timer = {
            let (stop, shared, tx, streams, replay) = (
                Arc::clone(&stop),
                Arc::clone(&shared),
                tx.clone(),
                Arc::clone(&streams),
                Arc::clone(&replay),
            );
            let cloud: Vec<PathBuf> = roots
                .iter()
                .filter(|(_, c)| *c)
                .map(|(p, _)| p.clone())
                .collect();
            let saving = opts.snapshot.is_some();
            std::thread::Builder::new()
                .name("seek-timer".into())
                .spawn(move || {
                    let mut next_cloud = opts.cloud_rescan_every.map(|d| Instant::now() + d);
                    let mut next_save = opts
                        .save_every
                        .filter(|_| saving)
                        .map(|d| Instant::now() + d);
                    let mut saved_gen = 0;
                    while !stop.load(Ordering::Relaxed) {
                        // Woken early by `stop_threads` via unpark.
                        std::thread::park_timeout(Duration::from_millis(500));
                        let now = Instant::now();
                        if let (Some(t), Some(every)) = (next_cloud, opts.cloud_rescan_every)
                            && now >= t
                        {
                            for p in &cloud {
                                let _ = tx.send(Msg::Rescan(p.clone()));
                            }
                            next_cloud = Some(now + every);
                        }
                        if let (Some(t), Some(every)) = (next_save, opts.save_every)
                            && now >= t
                        {
                            let g = shared.generation.load(Ordering::Acquire);
                            if g != saved_gen && save_via(&tx, &streams, &replay).is_ok() {
                                saved_gen = g;
                            }
                            next_save = Some(now + every);
                        }
                    }
                })?
        };

        Ok(Engine {
            shared,
            tx,
            streams: Some(streams),
            replay,
            stop,
            applier: Some(applier),
            timer: Some(timer),
            has_snapshot: opts.snapshot.is_some(),
        })
    }

    /// Wait until every stream finished replaying history. False on timeout.
    pub fn wait_replay(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.replay;
        let guard = lock.lock().expect("replay lock");
        let (guard, _) = cv
            .wait_timeout_while(guard, timeout, |n| *n > 0)
            .expect("replay lock");
        *guard == 0
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation.load(Ordering::Acquire)
    }

    /// Flush pending events and write a snapshot. Returns its size in bytes.
    pub fn save(&self) -> Result<u64> {
        anyhow::ensure!(self.has_snapshot, "no snapshot path configured");
        save_via(
            &self.tx,
            self.streams.as_ref().expect("running"),
            &self.replay,
        )
    }

    /// Stop watching; save first when `save` is set and something changed.
    pub fn shutdown(mut self, save: bool) -> Result<()> {
        let result = if save && self.has_snapshot && self.generation() > 0 {
            self.save().map(|_| ())
        } else {
            Ok(())
        };
        self.stop_threads();
        result
    }

    fn stop_threads(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.timer.take() {
            t.thread().unpark();
            let _ = t.join();
        }
        // Dropping the streams stops FSEvents before the applier goes away.
        self.streams.take();
        let _ = self.tx.send(Msg::Stop);
        if let Some(a) = self.applier.take() {
            let _ = a.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

/// Flush every stream so all events up to "now" are queued, then ask the applier
/// (which handles messages in order) to apply them and save with that event id.
fn save_via(tx: &Sender<Msg>, streams: &[Stream], replay: &Replay) -> Result<u64> {
    let replay_done = *replay.0.lock().expect("replay lock") == 0;
    // During history replay the event id is not settled yet: keep the old one.
    let event_id = replay_done.then(|| {
        let id = fsevents::current_event_id();
        for s in streams {
            s.flush();
        }
        id
    });
    let (reply, rx) = mpsc::channel();
    tx.send(Msg::Save { event_id, reply })
        .context("applier stopped")?;
    rx.recv().context("applier stopped")?
}

struct Applier {
    shared: Arc<Shared>,
    rules: Arc<Rules>,
    roots: Vec<PathBuf>,
    snapshot: Option<PathBuf>,
    replay: Replay,
    log: bool,
    serial: Box<dyn Crawler>,
    parallel: Box<dyn Crawler>,
}

/// What reconciling one event path did.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Nothing,
    Added,
    Removed,
    Updated,
    /// A folder appeared or moved here: crawl it.
    Crawl(PathBuf),
}

impl Applier {
    fn run(self, rx: Receiver<Msg>) {
        for msg in rx {
            match msg {
                Msg::Events(batch) => self.apply_batch(batch),
                Msg::Rescan(p) => {
                    if self.rescan(&p, true) {
                        self.shared.generation.fetch_add(1, Ordering::AcqRel);
                    }
                }
                Msg::Save { event_id, reply } => {
                    let _ = reply.send(self.save(event_id));
                }
                Msg::Stop => break,
            }
        }
    }

    fn apply_batch(&self, batch: Vec<Event>) {
        let mut crawl: Vec<(PathBuf, bool)> = Vec::new();
        let mut history_done = 0;
        let mut changed = false;
        let mut counts = [0u64; 3];
        {
            let mut ix = self.shared.index.write().expect("index lock");
            for e in &batch {
                if e.flags & ev::HISTORY_DONE != 0 {
                    history_done += 1;
                    continue;
                }
                if e.flags & ev::EVENT_IDS_WRAPPED != 0 {
                    crawl.extend(self.roots.iter().map(|r| (r.clone(), true)));
                    continue;
                }
                if e.flags
                    & (ev::MUST_SCAN_SUBDIRS
                        | ev::USER_DROPPED
                        | ev::KERNEL_DROPPED
                        | ev::ROOT_CHANGED)
                    != 0
                {
                    crawl.push((e.path.clone(), true));
                    continue;
                }
                let out = reconcile(&mut ix, &self.rules, &e.path, e.flags);
                let sym = match &out {
                    Outcome::Nothing => continue,
                    Outcome::Added => {
                        counts[0] += 1;
                        '+'
                    }
                    Outcome::Removed => {
                        counts[1] += 1;
                        '-'
                    }
                    Outcome::Updated => {
                        counts[2] += 1;
                        '~'
                    }
                    Outcome::Crawl(p) => {
                        crawl.push((p.clone(), false));
                        continue;
                    }
                };
                changed = true;
                if self.log {
                    eprintln!("{sym} {}", e.path.display());
                }
            }
        }
        for (p, big) in prune_nested(crawl) {
            changed |= self.rescan(&p, big);
        }
        {
            let mut st = self.shared.status.lock().expect("status lock");
            st.events += batch.len() as u64;
            st.added += counts[0];
            st.removed += counts[1];
            st.updated += counts[2];
        }
        if changed {
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
        }
        if history_done > 0 {
            let (lock, cv) = &*self.replay;
            let mut n = lock.lock().expect("replay lock");
            *n = n.saturating_sub(history_done);
            cv.notify_all();
        }
    }

    /// Crawl `path` from disk and merge it into the index. `big` picks the parallel
    /// crawler (overflow rescans, cloud roots) over the serial one (a new folder).
    /// Returns whether anything changed.
    fn rescan(&self, path: &Path, big: bool) -> bool {
        let start = Instant::now();
        let path = {
            let ix = self.shared.index.read().expect("index lock");
            match ix.root_for(path) {
                Some((root, _)) if self.rules.blocks(Path::new(&root.path), path) => return false,
                Some(_) => topmost_missing(&ix, path),
                None => return false,
            }
        };
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => Meta::from_metadata(&m),
            Err(_) => {
                let mut ix = self.shared.index.write().expect("index lock");
                return reconcile(&mut ix, &self.rules, &path, 0) != Outcome::Nothing;
            }
        };
        if !meta.is_dir {
            let mut ix = self.shared.index.write().expect("index lock");
            return reconcile(&mut ix, &self.rules, &path, 0) != Outcome::Nothing;
        }
        // Crawl without holding the lock; readers keep working meanwhile.
        let mut fresh = Index::new();
        let froot = fresh.add_root(&path, &meta, false);
        let crawler: &dyn Crawler = if big {
            self.parallel.as_ref()
        } else {
            self.serial.as_ref()
        };
        let report = crawler.crawl(&path, froot, &self.rules, &mut fresh);

        let mut ix = self.shared.index.write().expect("index lock");
        let target = match ix.lookup(&path) {
            Some(t) => t,
            None => {
                let (Some(parent), Some(name)) =
                    (path.parent().and_then(|p| ix.lookup(p)), path.file_name())
                else {
                    return false;
                };
                use std::os::unix::ffi::OsStrExt;
                ix.add_child(parent, name.as_bytes(), &meta)
            }
        };
        let keep = ix.entry(target).flags & flag::UNREADABLE;
        ix.set_meta(target, &meta, keep);
        let stats = ix.merge_subtree(target, &fresh, froot);
        let prefix = path.to_string_lossy().into_owned();
        ix.skipped.retain(|s| !Path::new(s).starts_with(&prefix));
        ix.skipped.extend(
            report
                .skipped
                .iter()
                .map(|p| p.to_string_lossy().into_owned()),
        );
        drop(ix);

        let mut st = self.shared.status.lock().expect("status lock");
        st.rescans += 1;
        st.added += stats.added;
        st.removed += stats.removed;
        st.updated += stats.updated;
        if self.log {
            eprintln!(
                "⟳ {} (+{} -{} ~{}, {} entries crawled in {:.0} ms)",
                path.display(),
                stats.added,
                stats.removed,
                stats.updated,
                report.entries,
                start.elapsed().as_secs_f64() * 1e3
            );
        }
        stats.changed()
    }

    fn save(&self, event_id: Option<u64>) -> Result<u64> {
        let snap = self.snapshot.as_ref().context("no snapshot path")?;
        if let Some(id) = event_id {
            self.shared.index.write().expect("index lock").event_id = id;
        }
        let ix = self.shared.index.read().expect("index lock");
        let c = ix.counts();
        let bytes = if c.deleted * 10 > ix.len() {
            snapshot::save(&ix.compacted(), snap)?
        } else {
            snapshot::save(&ix, snap)?
        };
        drop(ix);
        self.shared.status.lock().expect("status lock").saves += 1;
        Ok(bytes)
    }
}

/// Bring the index entry for `path` in line with the disk.
fn reconcile(ix: &mut Index, rules: &Rules, path: &Path, flags: u32) -> Outcome {
    let Some((root, rest)) = ix.root_for(path) else {
        return Outcome::Nothing;
    };
    if rest.as_os_str().is_empty() || rules.blocks(Path::new(&root.path), path) {
        return Outcome::Nothing;
    }
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => Meta::from_metadata(&m),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            return match ix.lookup(path) {
                Some(i) => {
                    ix.remove(i);
                    Outcome::Removed
                }
                None => Outcome::Nothing,
            };
        }
        Err(_) => return Outcome::Nothing,
    };
    let (Some(parent_path), Some(given)) = (path.parent(), path.file_name()) else {
        return Outcome::Nothing;
    };
    let Some(parent) = ix.lookup(parent_path).filter(|&p| ix.entry(p).is_dir()) else {
        return Outcome::Crawl(topmost_missing(ix, path));
    };
    use std::os::unix::ffi::OsStrExt;
    let given = given.as_bytes();
    let exact = ix.find_child(parent, given);
    // The event path may use a different case than the name on disk (case-only
    // renames, case-insensitive APFS): ask the filesystem for the stored name.
    let real = if exact.is_none() || flags & ev::ITEM_RENAMED != 0 {
        real_name(path).unwrap_or_else(|| given.to_vec())
    } else {
        given.to_vec()
    };
    let real_path = parent_path.join(std::ffi::OsStr::from_bytes(&real));
    match ix.find_child_ci(parent, &real) {
        Some(i) => {
            let old = *ix.entry(i);
            let renamed = ix.name(i) != real.as_slice();
            if renamed {
                ix.rename(i, parent, &real);
            }
            ix.upsert_child(parent, &real, &meta);
            if meta.is_dir && (!old.is_dir() || flags & ev::ITEM_RENAMED != 0) {
                Outcome::Crawl(real_path)
            } else if renamed || old.meta() != meta {
                Outcome::Updated
            } else {
                Outcome::Nothing
            }
        }
        None => {
            ix.add_child(parent, &real, &meta);
            if meta.is_dir {
                Outcome::Crawl(real_path)
            } else {
                Outcome::Added
            }
        }
    }
}

/// The highest ancestor of `path` (or `path` itself) that is not indexed yet, whose
/// parent is.
fn topmost_missing(ix: &Index, path: &Path) -> PathBuf {
    if ix.lookup(path).is_some() {
        return path.to_path_buf();
    }
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if ix.lookup(parent).is_some() {
            return cur.to_path_buf();
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// Drop duplicates and paths inside another path of the list.
fn prune_nested(mut v: Vec<(PathBuf, bool)>) -> Vec<(PathBuf, bool)> {
    v.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out: Vec<(PathBuf, bool)> = Vec::new();
    for (p, big) in v {
        match out.last_mut() {
            Some((last, lbig)) if p.starts_with(&*last) => *lbig |= big,
            _ => out.push((p, big)),
        }
    }
    out
}

/// Name of `path` exactly as stored on disk, via `getattrlist(ATTR_CMN_NAME)`.
/// Does not open the file, so no cloud download is triggered.
fn real_name(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // u32 length, attrreference_t, then up to NAME_MAX*3 bytes of UTF-8 + NUL.
    let mut buf = [0u32; 256];
    // SAFETY: valid C path, attrlist and a writable buffer of the given size.
    let r = unsafe {
        libc::getattrlist(
            c.as_ptr(),
            (&mut attrs as *mut libc::attrlist).cast(),
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf),
            libc::FSOPT_NOFOLLOW,
        )
    };
    if r != 0 {
        return None;
    }
    let bytes: &[u8] =
        // SAFETY: reinterpreting the u32 buffer as bytes; same memory, alignment 1.
        unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), std::mem::size_of_val(&buf)) };
    let ref_at = 4usize;
    let off = i32::from_ne_bytes(bytes[ref_at..ref_at + 4].try_into().ok()?);
    let len = u32::from_ne_bytes(bytes[ref_at + 4..ref_at + 8].try_into().ok()?) as usize;
    let start = (ref_at as i64 + off as i64) as usize;
    let name = bytes.get(start..start + len)?;
    Some(name.strip_suffix(b"\0").unwrap_or(name).to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_name_returns_stored_case() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("MixedCase.TXT");
        std::fs::write(&p, b"x").unwrap();
        assert_eq!(real_name(&p).as_deref(), Some(&b"MixedCase.TXT"[..]));
        // On a case-insensitive volume a differently-cased path still resolves.
        if tmp.path().join("mixedcase.txt").exists() {
            assert_eq!(
                real_name(&tmp.path().join("mixedcase.txt")).as_deref(),
                Some(&b"MixedCase.TXT"[..])
            );
        }
        assert!(real_name(&tmp.path().join("missing")).is_none());
    }

    #[test]
    fn prune_keeps_outermost() {
        let v = vec![
            (PathBuf::from("/a/b"), false),
            (PathBuf::from("/a"), false),
            (PathBuf::from("/a/b/c"), true),
            (PathBuf::from("/ab"), false),
        ];
        assert_eq!(
            prune_nested(v),
            vec![(PathBuf::from("/a"), true), (PathBuf::from("/ab"), false)]
        );
    }
}
