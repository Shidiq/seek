//! `seek daemon`: keeps the index in memory and up to date, and answers searches
//! over a Unix socket (see [`crate::ipc`]). One thread per client; each client gets
//! its own search thread with its own refinement state, sharing the index.

use std::io::{BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::crawl::{self, build_index, build_shared};
use crate::fuzzy;
use crate::index::Index;
use crate::ipc::{self, PROTOCOL, Request, Response};
use crate::source::{LocalSource, Source};
use crate::watch::{self, Engine, Options, Shared};

pub struct Daemon {
    config: Config,
    snap: PathBuf,
    socket: PathBuf,
    shared: Arc<Shared>,
    engine: Mutex<Option<Engine>>,
    building: Arc<AtomicBool>,
    rebuilding: Mutex<()>,
    started: Instant,
    stop: AtomicBool,
    clients: AtomicU64,
}

/// Log a line with a timestamp (stderr goes to `~/Library/Logs/seek.log` under launchd).
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("{} seek: {}", crate::view::stamp(crate::now_unix() as i64), format_args!($($arg)*))
    };
}

impl Daemon {
    /// Bind the socket, load (or start building) the index and start watching.
    pub fn start(
        config: &Config,
        snap: &Path,
        socket: &Path,
    ) -> Result<(Arc<Daemon>, UnixListener)> {
        let listener = bind(socket)?;
        let building = Arc::new(AtomicBool::new(false));
        let opts = Options::from_config(config, Some(snap.to_path_buf()));
        let (shared, engine) = match watch::load_valid(config, snap) {
            Ok(index) => {
                log!("loaded {} entries from {}", index.len(), snap.display());
                let shared = Arc::new(Shared::new(index));
                let engine = Engine::start_shared(config, Arc::clone(&shared), opts)?;
                (shared, Some(engine))
            }
            Err(why) => {
                log!("building a new index ({why})");
                building.store(true, Ordering::Relaxed);
                (Arc::new(Shared::new(Index::new())), None)
            }
        };
        let daemon = Arc::new(Daemon {
            config: config.clone(),
            snap: snap.to_path_buf(),
            socket: socket.to_path_buf(),
            shared,
            engine: Mutex::new(engine),
            building,
            rebuilding: Mutex::new(()),
            started: Instant::now(),
            stop: AtomicBool::new(false),
            clients: AtomicU64::new(0),
        });
        if daemon.building.load(Ordering::Relaxed) {
            let d = Arc::clone(&daemon);
            std::thread::Builder::new()
                .name("seek-build".into())
                .spawn(move || d.first_build())?;
        }
        Ok((daemon, listener))
    }

    /// The first crawl, streamed into the shared index so clients see it grow.
    fn first_build(&self) {
        let _guard = self.rebuilding.lock().expect("rebuild lock");
        let t = Instant::now();
        let crawler = crawl::make(&self.config, None);
        build_shared(&self.config, crawler.as_ref(), &self.shared.index, |_| {});
        let n = self.shared.index.read().expect("index lock").len();
        log!("indexed {n} entries in {:.2}s", t.elapsed().as_secs_f64());
        if let Err(e) =
            crate::snapshot::save(&self.shared.index.read().expect("index lock"), &self.snap)
        {
            log!("saving snapshot: {e:#}");
        }
        self.restart_engine();
        self.building.store(false, Ordering::Relaxed);
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn restart_engine(&self) {
        let opts = Options::from_config(&self.config, Some(self.snap.clone()));
        let mut engine = self.engine.lock().expect("engine lock");
        if let Some(old) = engine.take()
            && let Err(e) = old.shutdown(false)
        {
            log!("stopping watcher: {e:#}");
        }
        match Engine::start_shared(&self.config, Arc::clone(&self.shared), opts) {
            Ok(e) => *engine = Some(e),
            Err(e) => log!("starting watcher: {e:#}"),
        }
    }

    /// Crawl everything into a new index while the old one keeps serving, then swap.
    /// The watcher restarts from the event id taken before the crawl, so changes made
    /// during it are replayed onto the new index.
    pub fn rebuild(&self) -> Result<(u64, u64, f64)> {
        let _guard = self.rebuilding.lock().expect("rebuild lock");
        let crawler = crawl::make(&self.config, None);
        let (index, report) = build_index(&self.config, crawler.as_ref(), |_| {});
        crate::snapshot::save(&index, &self.snap)?;
        if let Some(old) = self.engine.lock().expect("engine lock").take() {
            old.shutdown(false)?;
        }
        drop(self.shared.replace(index));
        self.restart_engine();
        log!(
            "rebuilt: {} entries in {:.2}s",
            report.entries,
            report.elapsed.as_secs_f64()
        );
        Ok((
            report.entries,
            report.skipped.len() as u64,
            report.elapsed.as_secs_f64(),
        ))
    }

    pub fn status(&self) -> ipc::Status {
        let ix = self.shared.index.read().expect("index lock");
        let c = ix.counts();
        let st = self.shared.status.lock().expect("status lock").clone();
        ipc::Status {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").into(),
            socket: self.socket.to_string_lossy().into_owned(),
            uptime_secs: self.started.elapsed().as_secs(),
            rss_bytes: resident_bytes(),
            entries: c.live as u64,
            folders: c.dirs as u64,
            files: c.files as u64,
            cloud: c.dataless as u64,
            skipped: ix.skipped.len() as u64,
            building: self.building.load(Ordering::Relaxed),
            generation: self.shared.generation.load(Ordering::Acquire),
            event_id: ix.event_id,
            events: st.events,
            rescans: st.rescans,
            saves: st.saves,
            clients: self.clients.load(Ordering::Relaxed),
            last_error: st.last_error,
        }
    }

    /// Ask the accept loop to end (signal handler, `Shutdown` request).
    pub fn request_stop(&self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            // Wake the blocking accept.
            let _ = UnixStream::connect(&self.socket);
        }
    }

    /// Accept clients until asked to stop, then save and clean up.
    pub fn serve(self: &Arc<Self>, listener: UnixListener) -> Result<()> {
        log!(
            "listening on {} (pid {})",
            self.socket.display(),
            std::process::id()
        );
        for conn in listener.incoming() {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            match conn {
                Ok(stream) => {
                    let d = Arc::clone(self);
                    let spawned = std::thread::Builder::new()
                        .name("seek-client".into())
                        .spawn(move || {
                            d.clients.fetch_add(1, Ordering::Relaxed);
                            if let Err(e) = d.client(stream) {
                                log!("client: {e:#}");
                            }
                            d.clients.fetch_sub(1, Ordering::Relaxed);
                        });
                    if let Err(e) = spawned {
                        log!("spawning client thread: {e}");
                    }
                }
                Err(e) => log!("accept: {e}"),
            }
        }
        drop(listener);
        let _ = std::fs::remove_file(&self.socket);
        // A build in progress owns the engine slot; let it finish its crawl first.
        if let Some(engine) = self.engine.lock().expect("engine lock").take() {
            log!("saving snapshot…");
            engine.shutdown(true)?;
        }
        log!("stopped");
        Ok(())
    }

    fn client(&self, stream: UnixStream) -> Result<()> {
        enum Ev {
            Req(Request),
            Wake,
            Closed,
        }
        let (tx, rx) = mpsc::channel::<Ev>();
        let mut reader = stream.try_clone()?;
        let reader = {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name("seek-client-rx".into())
                .spawn(move || {
                    while let Ok(Some(r)) = ipc::recv::<Request>(&mut reader) {
                        if tx.send(Ev::Req(r)).is_err() {
                            break;
                        }
                    }
                    let _ = tx.send(Ev::Closed);
                })?
        };
        let woken = Arc::new(AtomicBool::new(false));
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let (tx, woken) = (Mutex::new(tx), Arc::clone(&woken));
            Arc::new(move || {
                if !woken.swap(true, Ordering::AcqRel) {
                    let _ = tx.lock().expect("notify lock").send(Ev::Wake);
                }
            })
        };
        let mut out = BufWriter::with_capacity(1 << 16, stream.try_clone()?);
        let mut source: Option<LocalSource> = None;
        let result = (|| -> Result<()> {
            loop {
                let ev = match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(ev) => Some(ev),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                match ev {
                    Some(Ev::Closed) => break,
                    Some(Ev::Wake) => woken.store(false, Ordering::Release),
                    Some(Ev::Req(req)) => match req {
                        Request::Hello { .. } => ipc::send(
                            &mut out,
                            &Response::Hello {
                                protocol: PROTOCOL,
                                pid: std::process::id(),
                                version: env!("CARGO_PKG_VERSION").into(),
                                index_hash: self.config.index_hash(),
                            },
                        )?,
                        Request::Search(req) => source
                            .get_or_insert_with(|| {
                                LocalSource::new(
                                    Arc::clone(&self.shared),
                                    Arc::clone(&notify),
                                    Arc::clone(&self.building),
                                )
                            })
                            .request(req),
                        Request::Print { query, sort, limit } => {
                            self.print(&query, sort, limit, &mut out)?
                        }
                        Request::Status => ipc::send(&mut out, &Response::Status(self.status()))?,
                        Request::Rebuild => {
                            let r = match self.rebuild() {
                                Ok((entries, skipped, secs)) => Response::Rebuilt {
                                    entries,
                                    skipped,
                                    secs,
                                },
                                Err(e) => Response::Error(format!("rebuild: {e:#}")),
                            };
                            ipc::send(&mut out, &r)?;
                        }
                        Request::Shutdown => {
                            ipc::send(&mut out, &Response::Ok)?;
                            out.flush()?;
                            self.request_stop();
                        }
                    },
                    None => {}
                }
                if let Some(s) = source.as_mut() {
                    s.maintain();
                    if let Some(page) = s.poll() {
                        ipc::send(&mut out, &Response::Page(page))?;
                    }
                }
                out.flush()?;
            }
            Ok(())
        })();
        let _ = stream.shutdown(std::net::Shutdown::Both);
        let _ = reader.join();
        // Broken pipes are how clients usually leave.
        match result {
            Err(e)
                if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                    matches!(
                        e.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    )
                }) =>
            {
                Ok(())
            }
            r => r,
        }
    }

    fn print(
        &self,
        query: &str,
        sort: fuzzy::Sort,
        limit: Option<u64>,
        out: &mut impl Write,
    ) -> Result<()> {
        let ix = self.shared.index.read().expect("index lock");
        let generation = self.shared.generation.load(Ordering::Acquire);
        let mut results = fuzzy::search(&ix, generation, query, sort, 1, &mut None, &|| false)
            .expect("an uncancelled search returns results");
        let n = results.len().min(limit.map_or(usize::MAX, |l| l as usize));
        results.ensure_sorted(n, &ix);
        ipc::send(
            out,
            &Response::Paths {
                count: n as u64,
                matched: results.len() as u64,
                errors: results.errors.clone(),
            },
        )?;
        let mut chunk = Vec::with_capacity(256 << 10);
        let mut buf = Vec::with_capacity(256);
        for m in &results.items[..n] {
            ix.full_path_into(m.idx, &mut buf);
            chunk.extend_from_slice(&buf);
            chunk.push(0);
            if chunk.len() >= 240 << 10 {
                ipc::write_frame(out, &chunk)?;
                chunk.clear();
            }
        }
        if !chunk.is_empty() {
            ipc::write_frame(out, &chunk)?;
        }
        ipc::write_frame(out, b"")?;
        Ok(())
    }
}

/// Listen on `path`, refusing when another daemon answers there and clearing a
/// socket file left by one that died.
fn bind(path: &Path) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    if path.exists() {
        match ipc::Client::connect(path) {
            Ok(c) => bail!(
                "a seek daemon (pid {}) already listens on {}",
                c.pid,
                path.display()
            ),
            Err(_) => {
                std::fs::remove_file(path)
                    .with_context(|| format!("removing stale socket {}", path.display()))?;
            }
        }
    }
    // Create it owner-only from the start: the umask applies to bind().
    // SAFETY: umask only changes this process's file-creation mask.
    let old = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(path);
    // SAFETY: as above, restoring the previous mask.
    unsafe { libc::umask(old) };
    let listener = listener.with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Current resident memory of this process.
pub fn resident_bytes() -> u64 {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: `info` is a valid buffer of `size` bytes for PROC_PIDTASKINFO.
    let n = unsafe {
        libc::proc_pidinfo(
            std::process::id() as i32,
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if n != size {
        return 0;
    }
    // SAFETY: fully written by the successful call above.
    unsafe { info.assume_init() }.pti_resident_size
}

/// Run the daemon in the foreground until SIGINT / SIGTERM / `Shutdown`.
pub fn run(config: &Config, snap: &Path, socket: &Path) -> Result<()> {
    let (daemon, listener) = Daemon::start(config, snap, socket)?;
    let d = Arc::clone(&daemon);
    ctrlc::set_handler(move || d.request_stop()).context("installing signal handler")?;
    daemon.serve(listener)
}

/// The LaunchAgent that keeps the daemon running in the user's session.
pub mod launchd {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use anyhow::{Context, Result, bail};

    pub const LABEL: &str = "local.seek.daemon";

    pub fn plist_path() -> PathBuf {
        crate::config::home()
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    pub fn log_path() -> PathBuf {
        crate::config::home().join("Library/Logs/seek.log")
    }

    fn escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    /// The plist: run `exe daemon` at login, restart it if it crashes (not after a
    /// clean `seek daemon stop`), log to `~/Library/Logs/seek.log`.
    pub fn plist(exe: &Path, config: Option<&Path>, log: &Path) -> String {
        let mut args = vec![exe.to_string_lossy().into_owned(), "daemon".into()];
        if let Some(c) = config {
            args.push("--config".into());
            args.push(c.to_string_lossy().into_owned());
        }
        let args: String = args
            .iter()
            .map(|a| format!("        <string>{}</string>\n", escape(a)))
            .collect();
        let log = escape(&log.to_string_lossy());
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
{args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
        )
    }

    fn domain() -> String {
        // SAFETY: getuid cannot fail.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    fn launchctl(args: &[&str]) -> Result<std::process::Output> {
        Command::new("/bin/launchctl")
            .args(args)
            .output()
            .context("running launchctl")
    }

    /// Write the plist and (re)start the agent. Returns the plist path.
    pub fn install(exe: &Path, config: Option<&Path>) -> Result<PathBuf> {
        let path = plist_path();
        let config = config.map(|c| c.canonicalize().unwrap_or_else(|_| c.to_path_buf()));
        std::fs::create_dir_all(path.parent().expect("has parent"))?;
        std::fs::create_dir_all(log_path().parent().expect("has parent"))?;
        let target = format!("{}/{LABEL}", domain());
        // Replace a running instance (e.g. after updating the binary).
        let _ = launchctl(&["bootout", &target]);
        std::fs::write(&path, plist(exe, config.as_deref(), &log_path()))
            .with_context(|| format!("writing {}", path.display()))?;
        let out = launchctl(&["bootstrap", &domain(), &path.to_string_lossy()])?;
        if !out.status.success() {
            bail!(
                "launchctl bootstrap failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(path)
    }

    /// Stop the agent and remove its plist. `None` when none was installed.
    pub fn uninstall() -> Result<Option<PathBuf>> {
        let path = plist_path();
        let _ = launchctl(&["bootout", &format!("{}/{LABEL}", domain())]);
        if !path.exists() {
            return Ok(None);
        }
        std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        Ok(Some(path))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn plist_escapes_and_lists_arguments() {
            let p = plist(
                Path::new("/opt/bin/seek"),
                Some(Path::new("/Users/a/R&D/seek.toml")),
                Path::new("/Users/a/Library/Logs/seek.log"),
            );
            assert!(p.contains("<string>/opt/bin/seek</string>"));
            assert!(p.contains("<string>daemon</string>"));
            assert!(p.contains("<string>/Users/a/R&amp;D/seek.toml</string>"));
            assert!(p.contains("<key>SuccessfulExit</key>\n        <false/>"));
            assert!(p.contains(LABEL));
            // launchd's own parser accepts it.
            let f = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(f.path(), &p).unwrap();
            let lint = Command::new("/usr/bin/plutil")
                .arg("-lint")
                .arg(f.path())
                .output()
                .unwrap();
            assert!(
                lint.status.success(),
                "{}",
                String::from_utf8_lossy(&lint.stdout)
            );
        }
    }
}
