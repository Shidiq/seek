//! Crawler built on `getattrlistbulk(2)`: one call returns a whole batch of
//! directory entries with their name, type, mtime, flags and size, so there is no
//! `lstat` per file. Never opens files, only directories, so no cloud download is
//! triggered.
//!
//! Worker threads read directories; the calling thread adds entries to the sink and
//! hands every new folder back to the workers with its index, so parents are always
//! added before their children.

use std::ffi::{CString, OsStr};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::Rules;
use crate::crawl::{CrawlReport, CrawlSink, Crawler};
use crate::index::{Meta, SF_DATALESS};

/// `ATTR_CMN_ERROR` (missing from the libc crate).
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
/// `fsobj_type_t` values from `<sys/vnode.h>`.
const VDIR: u32 = 2;
const VLNK: u32 = 5;

const BUF_SIZE: usize = 256 * 1024;

/// Entries of one directory: names packed in one buffer.
#[derive(Default, Debug)]
pub struct Listing {
    names: Vec<u8>,
    ends: Vec<u32>,
    metas: Vec<Meta>,
    /// Entries the kernel reported an error for.
    pub errors: u64,
}

impl Listing {
    pub fn len(&self) -> usize {
        self.metas.len()
    }

    pub fn is_empty(&self) -> bool {
        self.metas.is_empty()
    }

    pub fn get(&self, i: usize) -> (&[u8], &Meta) {
        let start = if i == 0 { 0 } else { self.ends[i - 1] as usize };
        (&self.names[start..self.ends[i] as usize], &self.metas[i])
    }
}

fn read<T: Copy>(buf: &[u8], at: usize) -> Option<T> {
    let end = at.checked_add(std::mem::size_of::<T>())?;
    let bytes = buf.get(at..end)?;
    // SAFETY: bounds checked above; T is a plain integer/struct read unaligned.
    Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<T>()) })
}

struct Fd(libc::c_int);

impl Drop for Fd {
    fn drop(&mut self) {
        // SAFETY: we own this descriptor.
        unsafe { libc::close(self.0) };
    }
}

/// List one directory with `getattrlistbulk`. `buf` is scratch space.
pub fn read_dir(path: &Path, buf: &mut [u8]) -> io::Result<Listing> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: valid C string; flags make this a directory-only, no-follow open.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = Fd(fd);
    let mut attrs = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_NAME
            | ATTR_CMN_ERROR
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_FLAGS,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };
    let mut out = Listing::default();
    loop {
        // SAFETY: valid directory fd, attrlist and writable buffer of the given size.
        let n = unsafe {
            libc::getattrlistbulk(
                fd.0,
                (&mut attrs as *mut libc::attrlist).cast(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        if n == 0 {
            break;
        }
        parse_batch(&buf[..], n as usize, &mut out);
    }
    Ok(out)
}

/// Parse `n` packed entries. Layout per entry: u32 length, the returned
/// `attribute_set_t`, then (if returned) the error code, and the common attributes in
/// bit order (name ref, object type, mtime, flags), then file attributes (data
/// length). Everything is 4-byte aligned and read unaligned.
fn parse_batch(buf: &[u8], n: usize, out: &mut Listing) {
    let mut at = 0usize;
    for _ in 0..n {
        let Some(len) = read::<u32>(buf, at) else {
            return;
        };
        let entry = at;
        at += len.max(4) as usize;
        let mut cur = entry + 4;
        let Some(ret) = read::<libc::attribute_set_t>(buf, cur) else {
            return;
        };
        cur += std::mem::size_of::<libc::attribute_set_t>();
        if ret.commonattr & ATTR_CMN_ERROR != 0 {
            let err = read::<u32>(buf, cur).unwrap_or(1);
            cur += 4;
            if err != 0 {
                out.errors += 1;
                continue;
            }
        }
        let mut name: &[u8] = &[];
        if ret.commonattr & libc::ATTR_CMN_NAME != 0 {
            let (Some(off), Some(nlen)) = (read::<i32>(buf, cur), read::<u32>(buf, cur + 4)) else {
                return;
            };
            let start = (cur as i64 + off as i64) as usize;
            name = buf.get(start..start + nlen as usize).unwrap_or(&[]);
            name = name.strip_suffix(b"\0").unwrap_or(name);
            cur += 8;
        }
        let mut objtype = 0u32;
        if ret.commonattr & libc::ATTR_CMN_OBJTYPE != 0 {
            objtype = read::<u32>(buf, cur).unwrap_or(0);
            cur += 4;
        }
        let mut mtime = 0i64;
        if ret.commonattr & libc::ATTR_CMN_MODTIME != 0 {
            mtime = read::<i64>(buf, cur).unwrap_or(0); // timespec.tv_sec
            cur += 16;
        }
        let mut st_flags = 0u32;
        if ret.commonattr & libc::ATTR_CMN_FLAGS != 0 {
            st_flags = read::<u32>(buf, cur).unwrap_or(0);
            cur += 4;
        }
        let mut size = 0u64;
        if ret.fileattr & libc::ATTR_FILE_DATALENGTH != 0 {
            size = read::<i64>(buf, cur).unwrap_or(0).max(0) as u64;
        }
        if name.is_empty() {
            out.errors += 1;
            continue;
        }
        let is_dir = objtype == VDIR;
        out.names.extend_from_slice(name);
        out.ends.push(out.names.len() as u32);
        out.metas.push(Meta {
            is_dir,
            is_symlink: objtype == VLNK,
            dataless: st_flags & SF_DATALESS != 0,
            size: if is_dir { 0 } else { size },
            mtime: mtime.clamp(0, u32::MAX as i64) as u32,
        });
    }
}

pub struct BulkCrawler {
    pub threads: usize,
}

impl BulkCrawler {
    pub fn new(threads: usize) -> Self {
        BulkCrawler {
            threads: if threads == 0 {
                default_threads()
            } else {
                threads
            },
        }
    }
}

/// The crawl is bound by kernel locks, not CPU: on an M5 with 590k entries, 4
/// threads take 0.90 s (3.4 s system time), 10 threads 1.02 s (8.5 s system time).
/// Default to the performance-core count.
fn default_threads() -> usize {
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
    if r == 0 && n > 0 { n as usize } else { 4 }
}

type Done = (PathBuf, u32, io::Result<Listing>);

impl Crawler for BulkCrawler {
    fn crawl(
        &self,
        dir: &Path,
        attach_to: u32,
        rules: &Arc<Rules>,
        sink: &mut dyn CrawlSink,
    ) -> CrawlReport {
        let mut report = CrawlReport::default();
        let (job_tx, job_rx) = crossbeam_channel::unbounded::<(PathBuf, u32)>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Done>();
        std::thread::scope(|s| {
            for _ in 0..self.threads.max(1) {
                let (jobs, done) = (job_rx.clone(), done_tx.clone());
                s.spawn(move || {
                    let mut buf = vec![0u8; BUF_SIZE];
                    for (path, idx) in jobs {
                        let res = read_dir(&path, &mut buf);
                        if done.send((path, idx, res)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(done_tx);
            let _ = job_tx.send((dir.to_path_buf(), attach_to));
            let mut pending = 1usize;
            while pending > 0 {
                let Ok((path, parent, res)) = done_rx.recv() else {
                    break;
                };
                pending -= 1;
                let listing = match res {
                    Ok(l) => l,
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                        sink.unreadable(Some(parent), &path);
                        report.skipped.push(path);
                        continue;
                    }
                    Err(_) => {
                        report.errors += 1;
                        continue;
                    }
                };
                report.errors += listing.errors;
                for i in 0..listing.len() {
                    let (name, meta) = listing.get(i);
                    let os = OsStr::from_bytes(name);
                    if rules.exclude_names.contains(os) {
                        continue;
                    }
                    let child = meta.is_dir.then(|| path.join(os));
                    if let Some(c) = &child
                        && rules.exclude_paths.contains(c)
                    {
                        continue;
                    }
                    let idx = sink.entry(parent, name, meta);
                    report.entries += 1;
                    if let Some(c) = child {
                        let _ = job_tx.send((c, idx));
                        pending += 1;
                    }
                }
            }
            // Closing the job queue lets the workers finish.
            drop(job_tx);
        });
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_dir_matches_lstat() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        std::fs::write(d.join("a.txt"), b"hello").unwrap();
        std::fs::write(d.join("ünïcödé name.md"), vec![0u8; 70_000]).unwrap();
        std::fs::create_dir(d.join("sub")).unwrap();
        std::os::unix::fs::symlink("a.txt", d.join("link")).unwrap();
        let mut buf = vec![0u8; BUF_SIZE];
        let l = read_dir(d, &mut buf).unwrap();
        assert_eq!(l.len(), 4);
        assert_eq!(l.errors, 0);
        for i in 0..l.len() {
            let (name, meta) = l.get(i);
            let m = std::fs::symlink_metadata(d.join(OsStr::from_bytes(name))).unwrap();
            let want = Meta::from_metadata(&m);
            assert_eq!(
                (meta.is_dir, meta.is_symlink, meta.mtime),
                (want.is_dir, want.is_symlink, want.mtime),
                "{name:?}"
            );
            if !want.is_symlink {
                assert_eq!(meta.size, want.size, "{name:?}");
            }
        }
    }

    #[test]
    fn many_entries_span_several_batches() {
        let tmp = tempfile::tempdir().unwrap();
        for i in 0..5000 {
            std::fs::write(
                tmp.path()
                    .join(format!("file-with-a-longish-name-{i:05}.dat")),
                b"",
            )
            .unwrap();
        }
        let mut buf = vec![0u8; 16 * 1024]; // force multiple getattrlistbulk calls
        let l = read_dir(tmp.path(), &mut buf).unwrap();
        assert_eq!(l.len(), 5000);
    }

    #[test]
    fn unreadable_and_missing() {
        let mut buf = vec![0u8; 4096];
        assert_eq!(
            read_dir(Path::new("/nonexistent/x"), &mut buf)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("f");
        std::fs::write(&f, b"").unwrap();
        assert!(read_dir(&f, &mut buf).is_err(), "a file is not a directory");
    }
}
