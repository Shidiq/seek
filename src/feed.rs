//! Keeps a nucleo matcher in step with the shared index.
//!
//! nucleo items are append-only, so a background thread injects new entries
//! (entries are append-only too: new ones are always at the end) and re-injects
//! renamed ones. Deleted or renamed entries leave stale items behind; the view skips
//! them, and once they pile up the owner restarts the matcher and everything is
//! injected again.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use nucleo::pattern::{CaseMatching, Normalization};
use nucleo::{Injector, Nucleo, Utf32String};

use crate::index::Index;
use crate::watch::Shared;

/// Entries injected per read-lock hold, so writers (crawler, watcher) never wait long.
const CHUNK: usize = 20_000;

enum Cmd {
    Reset(Injector<u32>),
}

pub struct Feed {
    pub nucleo: Nucleo<u32>,
    cmd: Sender<Cmd>,
    need_restart: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    query: String,
}

pub fn matcher_config() -> nucleo::Config {
    let mut c = nucleo::Config::DEFAULT;
    // Names, not paths: favour matches at the start of the name.
    c.prefer_prefix = true;
    c
}

impl Feed {
    /// `notify` is called (from worker threads) whenever results may have changed.
    pub fn new(shared: &Arc<Shared>, notify: Arc<dyn Fn() + Send + Sync>) -> Feed {
        let nucleo = Nucleo::new(matcher_config(), Arc::clone(&notify), matcher_threads(), 1);
        let need_restart = Arc::new(AtomicBool::new(false));
        let (cmd, rx) = mpsc::channel::<Cmd>();
        let injector = nucleo.injector();
        let weak = Arc::downgrade(shared);
        let flag = Arc::clone(&need_restart);
        let thread = std::thread::Builder::new()
            .name("seek-feed".into())
            .spawn(move || run(weak, injector, rx, flag, notify))
            .expect("spawn feed thread");
        Feed { nucleo, cmd, need_restart, thread: Some(thread), query: String::new() }
    }

    pub fn set_query(&mut self, q: &str) {
        let append = q.starts_with(self.query.as_str()) && !self.query.is_empty();
        self.nucleo.pattern.reparse(0, q, CaseMatching::Smart, Normalization::Smart, append);
        self.query = q.to_string();
    }

    /// Restart the matcher when too many stale items accumulated. Call once per frame.
    pub fn maintain(&mut self) {
        if self.need_restart.swap(false, Ordering::AcqRel) {
            self.nucleo.restart(false);
            let _ = self.cmd.send(Cmd::Reset(self.nucleo.injector()));
            let q = self.query.clone();
            self.nucleo.pattern.reparse(0, &q, CaseMatching::Smart, Normalization::Smart, false);
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        // Closing the channel ends the thread.
        let (dead, _) = mpsc::channel();
        self.cmd = dead;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Matching a fresh query is memory-latency bound; on Apple silicon the efficiency
/// cores slow it down (measured: 4 P-core threads 25 ms vs 10 threads 38 ms on 630k
/// names). Use the performance cores only. `SEEK_MATCH_THREADS` overrides.
fn matcher_threads() -> Option<usize> {
    if let Some(n) = std::env::var("SEEK_MATCH_THREADS").ok().and_then(|v| v.parse().ok()) {
        return Some(n);
    }
    let mut n: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: valid NUL-terminated name, output buffer and its size.
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.perflevel0.physicalcpu".as_ptr(),
            (&mut n as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (r == 0 && n > 0).then_some(n as usize)
}

pub fn push_entry(injector: &Injector<u32>, ix: &Index, i: u32) {
    let name = ix.name(i);
    let text: Utf32String = match std::str::from_utf8(name) {
        Ok(s) => s.into(),
        Err(_) => String::from_utf8_lossy(name).as_ref().into(),
    };
    injector.push(i, move |_, cols| cols[0] = text);
}

/// Does the matcher item still describe the entry (alive, same name)?
pub fn item_is_current(ix: &Index, idx: u32, text: &Utf32String) -> bool {
    if (idx as usize) >= ix.len() || !ix.entry(idx).is_live() {
        return false;
    }
    text.slice(..).chars().eq(String::from_utf8_lossy(ix.name(idx)).chars())
}

fn run(
    shared: Weak<Shared>,
    mut injector: Injector<u32>,
    rx: mpsc::Receiver<Cmd>,
    need_restart: Arc<AtomicBool>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    let mut injected = 0usize;
    let mut renamed_seen = 0usize;
    let mut removed_base = 0u64;
    let mut renamed_base = 0usize;
    let mut busy = false;
    let mut restart_asked = false;
    loop {
        match rx.recv_timeout(if busy { Duration::ZERO } else { Duration::from_millis(100) }) {
            Ok(Cmd::Reset(inj)) => {
                injector = inj;
                injected = 0;
                restart_asked = false;
                let Some(sh) = shared.upgrade() else { return };
                let ix = sh.index.read().expect("index lock");
                // A full re-inject covers every rename and removal so far.
                renamed_seen = ix.renamed_log.len();
                renamed_base = renamed_seen;
                removed_base = ix.removed_count;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(sh) = shared.upgrade() else { return };
        let ix = sh.index.read().expect("index lock");
        let len = ix.len();
        let end = len.min(injected + CHUNK);
        for i in injected..end {
            if ix.entry(i as u32).is_live() {
                push_entry(&injector, &ix, i as u32);
            }
        }
        let pushed = end > injected;
        injected = end;
        busy = injected < len;
        for &i in &ix.renamed_log[renamed_seen..] {
            if (i as usize) < injected && ix.entry(i).is_live() {
                push_entry(&injector, &ix, i);
            }
        }
        renamed_seen = ix.renamed_log.len();
        let stale = (ix.removed_count - removed_base) as usize + (renamed_seen - renamed_base);
        drop(ix);
        if !restart_asked && stale > 1000 && stale * 10 > injected {
            restart_asked = true;
            need_restart.store(true, Ordering::Release);
            notify();
        }
        if pushed {
            notify();
        }
    }
}
