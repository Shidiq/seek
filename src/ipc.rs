//! Daemon protocol: frames of a little-endian `u32` length and a JSON body, over a
//! Unix socket. A client sends [`Request`]s; the daemon answers each with a
//! [`Response`], and also pushes a fresh [`Response::Page`] when the index changes
//! under the page a client is showing.
//!
//! `Print` is answered with [`Response::Paths`] followed by raw frames of
//! NUL-separated paths and an empty frame.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::fuzzy::Sort;
use crate::source::{Page, PageReq, Source};

/// Bumped on any incompatible change to the messages below.
pub const PROTOCOL: u32 = 1;
const MAX_FRAME: usize = 64 << 20;

/// Where the daemon listens: `$SEEK_SOCKET`, else `daemon.sock` in the cache folder.
pub fn socket_path() -> PathBuf {
    match std::env::var_os("SEEK_SOCKET") {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => crate::config::cache_dir().join("daemon.sock"),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Hello {
        protocol: u32,
    },
    Search(PageReq),
    /// Every match (up to `limit`), sorted, as paths.
    Print {
        query: String,
        sort: Sort,
        limit: Option<u64>,
    },
    Status,
    /// Crawl everything again and swap the new index in.
    Rebuild,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Hello {
        protocol: u32,
        pid: u32,
        version: String,
        /// `Config::index_hash` of the daemon's configuration.
        index_hash: u64,
    },
    Page(Page),
    Paths {
        count: u64,
        matched: u64,
        errors: Vec<String>,
    },
    Status(Status),
    Rebuilt {
        entries: u64,
        skipped: u64,
        secs: f64,
    },
    Ok,
    Error(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub pid: u32,
    pub version: String,
    pub socket: String,
    pub uptime_secs: u64,
    pub rss_bytes: u64,
    pub entries: u64,
    pub folders: u64,
    pub files: u64,
    pub cloud: u64,
    pub skipped: u64,
    pub building: bool,
    pub generation: u64,
    pub event_id: u64,
    pub events: u64,
    pub rescans: u64,
    pub saves: u64,
    pub clients: u64,
    pub last_error: Option<String>,
}

pub fn write_frame(w: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len()).map_err(|_| io::Error::other("frame too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(body)
}

/// `None` on a clean end of stream before a frame starts.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Some(body))
}

pub fn send<T: Serialize>(w: &mut impl Write, msg: &T) -> io::Result<()> {
    let body = serde_json::to_vec(msg).map_err(io::Error::other)?;
    write_frame(w, &body)
}

pub fn recv<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<Option<T>> {
    match read_frame(r)? {
        None => Ok(None),
        Some(body) => serde_json::from_slice(&body)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
    }
}

/// A connection to the daemon.
pub struct Client {
    stream: UnixStream,
    pub pid: u32,
    pub version: String,
    pub index_hash: u64,
}

impl Client {
    /// Connect and greet. Fails fast when no daemon listens.
    pub fn connect(path: &Path) -> Result<Client> {
        let mut stream = UnixStream::connect(path)
            .with_context(|| format!("connecting to {}", path.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        send(&mut stream, &Request::Hello { protocol: PROTOCOL })?;
        match recv(&mut stream)? {
            Some(Response::Hello {
                protocol,
                pid,
                version,
                index_hash,
            }) => {
                if protocol != PROTOCOL {
                    bail!(
                        "daemon speaks protocol {protocol}, this seek speaks {PROTOCOL}: restart it"
                    );
                }
                stream.set_read_timeout(None)?;
                Ok(Client {
                    stream,
                    pid,
                    version,
                    index_hash,
                })
            }
            Some(Response::Error(e)) => bail!("daemon: {e}"),
            other => bail!("unexpected greeting from daemon: {other:?}"),
        }
    }

    /// One request, one answer.
    pub fn call(&mut self, req: &Request) -> Result<Response> {
        send(&mut self.stream, req)?;
        loop {
            match recv(&mut self.stream)? {
                // A page pushed for an earlier search: not the answer.
                Some(Response::Page(_)) if !matches!(req, Request::Search(_)) => continue,
                Some(Response::Error(e)) => bail!("daemon: {e}"),
                Some(r) => return Ok(r),
                None => bail!("daemon closed the connection"),
            }
        }
    }

    /// Stream the paths matching `query` into `out`, each followed by `sep`.
    /// Returns (paths written, matches).
    pub fn print(
        &mut self,
        query: &str,
        sort: Sort,
        limit: Option<u64>,
        sep: u8,
        out: &mut impl Write,
    ) -> Result<(u64, u64, Vec<String>)> {
        let req = Request::Print {
            query: query.to_string(),
            sort,
            limit,
        };
        let (count, matched, errors) = match self.call(&req)? {
            Response::Paths {
                count,
                matched,
                errors,
            } => (count, matched, errors),
            other => bail!("unexpected answer to Print: {other:?}"),
        };
        let mut broken = false;
        while let Some(mut chunk) = read_frame(&mut self.stream)? {
            if chunk.is_empty() {
                break;
            }
            if broken {
                continue; // drain, so the connection stays usable
            }
            if sep != 0 {
                for b in &mut chunk {
                    if *b == 0 {
                        *b = sep;
                    }
                }
            }
            if let Err(e) = out.write_all(&chunk) {
                if e.kind() != io::ErrorKind::BrokenPipe {
                    return Err(e.into());
                }
                broken = true;
            }
        }
        Ok((count, matched, errors))
    }

    pub fn into_source(self, notify: Arc<dyn Fn() + Send + Sync>) -> Result<RemoteSource> {
        RemoteSource::new(self, notify)
    }
}

#[derive(Default)]
struct Inbox {
    page: Option<Page>,
    /// Newest page received, kept to tell whether the newest request is answered.
    answered: Option<(String, Sort, u32)>,
    closed: Option<String>,
}

/// Pages from the daemon. Requests are written straight to the socket; a reader
/// thread keeps the newest page that arrived.
pub struct RemoteSource {
    writer: UnixStream,
    inbox: Arc<(Mutex<Inbox>, Condvar)>,
    last: Option<(String, Sort, u32)>,
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl RemoteSource {
    fn new(client: Client, notify: Arc<dyn Fn() + Send + Sync>) -> Result<RemoteSource> {
        let writer = client.stream;
        let mut reader_stream = writer.try_clone()?;
        let inbox: Arc<(Mutex<Inbox>, Condvar)> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (inbox, stop) = (Arc::clone(&inbox), Arc::clone(&stop));
            std::thread::Builder::new()
                .name("seek-remote".into())
                .spawn(move || {
                    let why = loop {
                        match recv::<Response>(&mut reader_stream) {
                            Ok(Some(Response::Page(p))) => {
                                let mut g = inbox.0.lock().expect("inbox lock");
                                g.answered = Some((p.query.clone(), p.sort, p.offset));
                                g.page = Some(p);
                                drop(g);
                                inbox.1.notify_all();
                                notify();
                            }
                            Ok(Some(Response::Error(e))) => break e,
                            Ok(Some(_)) => {}
                            Ok(None) => break "daemon closed the connection".to_string(),
                            Err(e) => break e.to_string(),
                        }
                    };
                    if !stop.load(Ordering::Relaxed) {
                        inbox.0.lock().expect("inbox lock").closed = Some(why);
                        inbox.1.notify_all();
                        notify();
                    }
                })?
        };
        Ok(RemoteSource {
            writer,
            inbox,
            last: None,
            stop,
            reader: Some(reader),
        })
    }

    /// Why the connection ended, if it did.
    pub fn closed(&self) -> Option<String> {
        self.inbox.0.lock().expect("inbox lock").closed.clone()
    }
}

impl Source for RemoteSource {
    fn request(&mut self, req: PageReq) {
        self.last = Some((req.query.clone(), req.sort, req.offset));
        if let Err(e) = send(&mut self.writer, &Request::Search(req)) {
            self.inbox.0.lock().expect("inbox lock").closed = Some(e.to_string());
        }
    }

    fn poll(&mut self) -> Option<Page> {
        self.inbox.0.lock().expect("inbox lock").page.take()
    }

    fn pending(&self) -> bool {
        let g = self.inbox.0.lock().expect("inbox lock");
        g.closed.is_none() && self.last.is_some() && g.answered != self.last
    }

    fn settle(&mut self, timeout: Duration) -> Option<Page> {
        let (lock, cv) = &*self.inbox;
        let g = lock.lock().expect("inbox lock");
        let last = self.last.clone();
        let (mut g, _) = cv
            .wait_timeout_while(g, timeout, |g| {
                g.closed.is_none() && last.is_some() && g.answered != last
            })
            .expect("inbox lock");
        g.page.take()
    }

    fn kind(&self) -> &'static str {
        "daemon"
    }

    fn problem(&self) -> Option<String> {
        self.closed().map(|why| format!("daemon: {why}"))
    }
}

impl Drop for RemoteSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        let req = Request::Search(PageReq {
            query: "ext:rs main".into(),
            sort: Sort::Modified,
            offset: 40,
            count: 20,
        });
        send(&mut buf, &req).unwrap();
        write_frame(&mut buf, b"").unwrap();
        let mut r = io::Cursor::new(buf);
        assert_eq!(recv::<Request>(&mut r).unwrap(), Some(req));
        assert_eq!(read_frame(&mut r).unwrap(), Some(Vec::new()));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn oversized_and_truncated_frames_are_errors() {
        let mut r = io::Cursor::new(u32::MAX.to_le_bytes().to_vec());
        assert!(read_frame(&mut r).is_err());
        let mut r = io::Cursor::new([5u8, 0, 0, 0, b'a'].to_vec());
        assert!(read_frame(&mut r).is_err());
    }
}
