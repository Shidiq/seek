//! Thin, safe wrapper over FSEvents (via `fsevent-sys`).
//!
//! A [`Stream`] watches a set of paths with file-level events, delivers batches on its
//! own serial dispatch queue, and can resume from a saved event id (`sinceWhen`).
//!
//! `fsevent-sys` 5.2 marks itself deprecated in favour of `objc2-core-services`; the
//! bindings are still correct, so the warning is silenced for this module only.
#![allow(deprecated)]

use std::ffi::{CStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use core_foundation::array::CFArray;
use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use fsevent_sys as sys;

/// Event flags (subset of `kFSEventStreamEventFlag*`).
pub mod flag {
    pub const MUST_SCAN_SUBDIRS: u32 = 0x1;
    pub const USER_DROPPED: u32 = 0x2;
    pub const KERNEL_DROPPED: u32 = 0x4;
    pub const EVENT_IDS_WRAPPED: u32 = 0x8;
    pub const HISTORY_DONE: u32 = 0x10;
    pub const ROOT_CHANGED: u32 = 0x20;
    pub const MOUNT: u32 = 0x40;
    pub const UNMOUNT: u32 = 0x80;
    pub const ITEM_CREATED: u32 = 0x100;
    pub const ITEM_REMOVED: u32 = 0x200;
    pub const ITEM_RENAMED: u32 = 0x800;
    pub const ITEM_MODIFIED: u32 = 0x1000;
    pub const ITEM_IS_DIR: u32 = 0x20000;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub path: PathBuf,
    pub flags: u32,
    pub id: u64,
}

type Handler = Box<dyn Fn(Vec<Event>) + Send + Sync>;

pub struct Stream {
    raw: sys::FSEventStreamRef,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: an FSEventStreamRef may be used from any thread; the callback runs on the
// stream's own serial queue and the handler it calls is Send + Sync.
unsafe impl Send for Stream {}
unsafe impl Sync for Stream {}

impl Stream {
    /// Start watching `paths`. `since = None` means "from now"; `Some(id)` replays
    /// history after `id` first and then sends a `HISTORY_DONE` event.
    /// `exclude` (at most 8 paths) are filtered by FSEvents itself.
    pub fn start(
        paths: &[PathBuf],
        exclude: &[PathBuf],
        since: Option<u64>,
        latency_s: f64,
        handler: impl Fn(Vec<Event>) + Send + Sync + 'static,
    ) -> Result<Stream> {
        let cf_paths: Vec<CFString> = paths
            .iter()
            .map(|p| CFString::new(&p.to_string_lossy()))
            .collect();
        let cf_paths = CFArray::from_CFTypes(&cf_paths);
        let handler: Box<Handler> = Box::new(Box::new(handler));
        let ctx = sys::FSEventStreamContext {
            version: 0,
            info: Box::into_raw(handler) as *mut c_void,
            retain: None,
            release: Some(release_handler),
            copy_description: None,
        };
        let flags = sys::kFSEventStreamCreateFlagFileEvents
            | sys::kFSEventStreamCreateFlagNoDefer
            | sys::kFSEventStreamCreateFlagWatchRoot;
        // SAFETY: valid CF array of CFStrings and a context whose `info` is owned by
        // the stream (freed by `release_handler`).
        let raw = unsafe {
            sys::FSEventStreamCreate(
                std::ptr::null_mut(),
                callback,
                &ctx,
                cf_paths.as_concrete_TypeRef(),
                since.unwrap_or(sys::kFSEventStreamEventIdSinceNow),
                latency_s,
                flags,
            )
        };
        if raw.is_null() {
            // The stream never took ownership of the context.
            release_handler(ctx.info);
            bail!("FSEventStreamCreate failed");
        }
        let queue = DispatchQueue::new("seek.fsevents", DispatchQueueAttr::SERIAL);
        // SAFETY: `raw` is a fresh, valid stream; the queue outlives it (dropped after).
        unsafe {
            if !exclude.is_empty() {
                let ex: Vec<CFString> = exclude
                    .iter()
                    .take(8)
                    .map(|p| CFString::new(&p.to_string_lossy()))
                    .collect();
                let ex = CFArray::from_CFTypes(&ex);
                sys::FSEventStreamSetExclusionPaths(raw, ex.as_concrete_TypeRef());
            }
            sys::FSEventStreamSetDispatchQueue(raw, &queue);
            if sys::FSEventStreamStart(raw) == 0 {
                sys::FSEventStreamInvalidate(raw);
                sys::FSEventStreamRelease(raw);
                bail!("FSEventStreamStart failed");
            }
        }
        Ok(Stream { raw, _queue: queue })
    }

    /// Deliver all pending events now; returns after the handler has run for them.
    /// Must not be called from the handler.
    pub fn flush(&self) {
        // SAFETY: the stream is started and valid until drop.
        unsafe { sys::FSEventStreamFlushSync(self.raw) }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: valid stream; Stop/Invalidate/Release is the documented teardown.
        // Invalidate waits for an in-flight callback on the queue to finish.
        unsafe {
            sys::FSEventStreamStop(self.raw);
            sys::FSEventStreamInvalidate(self.raw);
            sys::FSEventStreamRelease(self.raw);
        }
    }
}

extern "C" fn release_handler(info: *mut c_void) {
    // SAFETY: `info` came from Box::into_raw in `Stream::start`; FSEvents calls the
    // release callback exactly once.
    drop(unsafe { Box::from_raw(info as *mut Handler) });
}

extern "C" fn callback(
    _stream: sys::FSEventStreamRef,
    info: *mut c_void,
    n: usize,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const u64,
) {
    // SAFETY: FSEvents passes `n` C-string paths (no UseCFTypes flag), `n` flags and
    // `n` ids, and our context `info`, which lives until `release_handler`.
    let (handler, paths, flags, ids) = unsafe {
        (
            &*(info as *const Handler),
            std::slice::from_raw_parts(paths as *const *const c_char, n),
            std::slice::from_raw_parts(flags, n),
            std::slice::from_raw_parts(ids, n),
        )
    };
    let events = (0..n)
        .map(|i| Event {
            // SAFETY: each entry is a valid NUL-terminated string for the callback's duration.
            path: PathBuf::from(std::ffi::OsStr::from_bytes(
                unsafe { CStr::from_ptr(paths[i]) }.to_bytes(),
            )),
            flags: flags[i],
            id: ids[i],
        })
        .collect();
    handler(events);
}

/// The most recent FSEvents event id system-wide.
pub fn current_event_id() -> u64 {
    // SAFETY: no arguments, no preconditions.
    unsafe { sys::FSEventsGetCurrentEventId() }
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventsCopyUUIDForDevice(dev: libc::dev_t) -> core_foundation_sys::uuid::CFUUIDRef;
}

/// UUID of the FSEvents database for the volume holding `path`. It changes when the
/// event history is reset, which invalidates saved event ids.
pub fn volume_uuid(path: &Path) -> Option<String> {
    let dev = std::fs::metadata(path).ok()?.dev();
    // SAFETY: plain FFI calls; both returned objects follow the Create rule and are
    // released here (the string through its wrapper).
    unsafe {
        let uuid = FSEventsCopyUUIDForDevice(dev as libc::dev_t);
        if uuid.is_null() {
            return None;
        }
        let s = core_foundation_sys::uuid::CFUUIDCreateString(std::ptr::null(), uuid);
        core_foundation_sys::base::CFRelease(uuid as *const c_void);
        if s.is_null() {
            return None;
        }
        Some(CFString::wrap_under_create_rule(s).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn volume_uuid_is_stable() {
        let a = volume_uuid(Path::new("/")).expect("root volume has an FSEvents UUID");
        assert_eq!(Some(a), volume_uuid(Path::new("/")));
    }

    #[test]
    fn stream_delivers_file_events() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (tx, rx) = mpsc::channel();
        let s = Stream::start(std::slice::from_ref(&root), &[], None, 0.05, move |b| {
            let _ = tx.send(b);
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let f = root.join("hello.txt");
        std::fs::write(&f, b"x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(200)) {
                seen = batch
                    .iter()
                    .any(|e| e.path == f && e.flags & flag::ITEM_CREATED != 0);
            }
        }
        drop(s);
        assert!(seen, "no ItemCreated event for {}", f.display());
    }

    #[test]
    fn history_replay_since_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let since = current_event_id();
        let f = root.join("before.txt");
        std::fs::write(&f, b"x").unwrap();
        std::thread::sleep(Duration::from_millis(300)); // let fseventsd record it
        let (tx, rx) = mpsc::channel();
        let _s = Stream::start(
            std::slice::from_ref(&root),
            &[],
            Some(since),
            0.05,
            move |b| {
                let _ = tx.send(b);
            },
        )
        .unwrap();
        let (mut saw_file, mut done) = (false, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done && Instant::now() < deadline {
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(200)) {
                saw_file |= batch.iter().any(|e| e.path == f);
                done |= batch.iter().any(|e| e.flags & flag::HISTORY_DONE != 0);
            }
        }
        assert!(done, "no HistoryDone");
        assert!(saw_file, "replay missed {}", f.display());
    }
}
