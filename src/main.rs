use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};

use seek::config::Config;
use seek::crawl::{self, build_index};
use seek::fuzzy::{self, Sort};
use seek::index::Index;
use seek::watch::{self, Engine, Options, Origin};
use seek::{daemon, ipc, snapshot};

#[derive(Parser)]
#[command(name = "seek", version, about = "Instant file-name search for macOS")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Print matching paths and exit (no UI)
    #[arg(long)]
    print: bool,
    /// Separate printed paths with NUL instead of newline
    #[arg(short = '0', long)]
    null: bool,
    /// Stop after N results
    #[arg(short = 'n', long)]
    limit: Option<usize>,
    /// Order of results: score, modified, size, name
    #[arg(long, default_value = "score", value_parser = parse_sort)]
    sort: Sort,
    /// Report load / search timings on stderr
    #[arg(long)]
    timings: bool,
    /// Search the snapshot as saved, without replaying changes since then
    #[arg(long)]
    no_update: bool,
    /// Config file (default ~/.config/seek/config.toml)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Snapshot file (default ~/Library/Caches/seek/index.rkyv)
    #[arg(long, global = true, hide = true)]
    snapshot: Option<PathBuf>,
    /// Daemon socket (default $SEEK_SOCKET, else ~/Library/Caches/seek/daemon.sock)
    #[arg(long, global = true, hide = true)]
    socket: Option<PathBuf>,
    /// Search in this process even when the daemon runs (also: SEEK_NO_DAEMON=1)
    #[arg(long, global = true)]
    no_daemon: bool,
    /// Search terms and filters, e.g. `ext:pdf dm:7d spert` (see README)
    query: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build or inspect the index
    Index {
        /// Crawl all roots from scratch and save a new snapshot
        #[arg(long)]
        rebuild: bool,
        /// Show index statistics
        #[arg(long)]
        stats: bool,
    },
    /// Keep the index live in the foreground and log every change (Ctrl-C saves and exits)
    Watch,
    /// Background index server: `seek` and `seek --print` use it when it runs
    Daemon {
        #[arg(value_enum, default_value = "run")]
        action: DaemonAction,
    },
    /// Print shell integration (the `s` function: Ctrl-D cds into the folder)
    Shell {
        /// Shell name (fish)
        shell: String,
    },
    /// Measure keystroke-to-render latency headlessly
    #[command(hide = true)]
    Bench {
        /// Search through the running daemon
        #[arg(long)]
        daemon: bool,
        #[arg(long, default_value_t = 160)]
        width: u16,
        #[arg(long, default_value_t = 50)]
        height: u16,
        /// Queries to type, one character at a time
        queries: Vec<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum DaemonAction {
    /// Serve in the foreground (what the LaunchAgent runs)
    Run,
    /// Install and start a LaunchAgent that runs the daemon at login
    Install,
    /// Stop the LaunchAgent and remove it
    Uninstall,
    /// Show whether it runs, and its index
    Status,
    /// Ask a running daemon to save and exit
    Stop,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("seek: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(cli.config.as_deref())?;
    let snap = cli.snapshot.clone().unwrap_or_else(snapshot::default_path);
    let socket = cli.socket.clone().unwrap_or_else(ipc::socket_path);

    match cli.cmd {
        Some(Cmd::Index { rebuild, stats }) => {
            if rebuild || !stats {
                match daemon_client(&cli, &config, &socket) {
                    Some(c) => rebuild_via_daemon(c)?,
                    None => drop(rebuild_index(&config, &snap)?),
                }
            }
            if stats {
                print_stats(&snap)?;
            }
            Ok(())
        }
        Some(Cmd::Watch) => watch_mode(&config, &snap),
        Some(Cmd::Daemon { action }) => daemon_mode(&cli, action, &config, &snap, &socket),
        Some(Cmd::Shell { ref shell }) => match shell.as_str() {
            "fish" => {
                print!("{}", include_str!("../shell/s.fish"));
                Ok(())
            }
            other => anyhow::bail!("no integration for {other:?} yet (supported: fish)"),
        },
        Some(Cmd::Bench {
            daemon,
            width,
            height,
            ref queries,
        }) => {
            let client = if daemon {
                Some(ipc::Client::connect(&socket)?)
            } else {
                None
            };
            bench_mode(&config, &snap, client, queries, width, height)
        }
        None if cli.print => match daemon_client(&cli, &config, &socket) {
            Some(c) => print_via_daemon(&cli, c),
            None => print_mode(&cli, &config, &snap),
        },
        None => {
            let client = daemon_client(&cli, &config, &socket);
            ui_mode(&cli, &config, &snap, client)
        }
    }
}

fn rebuild_index(config: &Config, snap: &Path) -> Result<Index> {
    let crawler = crawl::make(config, None);
    eprintln!("seek: indexing ({} crawler)…", config.crawler);
    let (index, report) = build_index(config, crawler.as_ref(), |root| {
        eprintln!("  {}", root.display())
    });
    let t = Instant::now();
    let bytes = snapshot::save(&index, snap)?;
    eprintln!(
        "seek: {} entries in {:.2}s, snapshot {} written in {:.0} ms",
        group(report.entries),
        report.elapsed.as_secs_f64(),
        mb(bytes),
        t.elapsed().as_secs_f64() * 1e3
    );
    if !report.skipped.is_empty() {
        eprintln!(
            "seek: {} folders skipped — grant Full Disk Access to Ghostty",
            report.skipped.len()
        );
    }
    Ok(index)
}

fn load_or_build(config: &Config, snap: &Path) -> Result<Index> {
    let (index, origin) = watch::load_or_build(config, snap, |root| {
        eprintln!("  indexing {}", root.display())
    })?;
    if let Origin::Built(why) = origin {
        eprintln!(
            "seek: built a new index ({why}): {} entries",
            group(index.len() as u64)
        );
    }
    Ok(index)
}

fn print_mode(cli: &Cli, config: &Config, snap: &Path) -> Result<()> {
    let t0 = Instant::now();
    let index = load_or_build(config, snap)?;
    let t_load = t0.elapsed();

    // Replay FSEvents since the snapshot so results reflect the disk right now.
    let t1 = Instant::now();
    let mut owned = None;
    let engine = if cli.no_update {
        owned = Some(index);
        None
    } else {
        let mut opts = Options::from_config(config, Some(snap.to_path_buf()));
        opts.save_every = None;
        opts.cloud_rescan_every = None;
        let e = Engine::start(config, index, opts)?;
        if !e.wait_replay(Duration::from_secs(5)) {
            eprintln!("seek: FSEvents replay is taking long; results may be stale");
        }
        Some(e)
    };
    let t_replay = t1.elapsed();

    let (hits, entries, t_search) = {
        let guard = engine
            .as_ref()
            .map(|e| e.shared.index.read().expect("index lock"));
        let index: &Index = match &guard {
            Some(g) => g,
            None => owned.as_ref().expect("snapshot index"),
        };
        let t2 = Instant::now();
        let query = cli.query.join(" ");
        let mut results = fuzzy::search(index, 0, &query, cli.sort, 1, &mut None, &|| false)
            .expect("an uncancelled search returns results");
        for e in &results.errors {
            eprintln!("seek: {e} (ignored)");
        }
        let n = results.len().min(cli.limit.unwrap_or(usize::MAX));
        results.ensure_sorted(n, index);
        let t_search = t2.elapsed();
        let hits: Vec<u32> = results.items[..n].iter().map(|m| m.idx).collect();
        write_paths(cli, index, &hits)?;
        (results.len(), index.len(), t_search)
    };

    if let Some(e) = engine {
        // Persist what the replay applied, so the next start replays less.
        let stale = std::fs::metadata(snap)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().unwrap_or_default() > Duration::from_secs(3600));
        if e.generation() > 0 || stale {
            e.save()?;
        }
        e.shutdown(false)?;
    }
    if cli.timings {
        eprintln!(
            "load {:.1} ms · replay {:.1} ms · search {:.1} ms · {} hits / {} entries · total {:.1} ms",
            t_load.as_secs_f64() * 1e3,
            t_replay.as_secs_f64() * 1e3,
            t_search.as_secs_f64() * 1e3,
            group(hits as u64),
            group(entries as u64),
            t0.elapsed().as_secs_f64() * 1e3
        );
    }
    Ok(())
}

fn write_paths(cli: &Cli, index: &Index, hits: &[u32]) -> Result<()> {
    let stdout = io::stdout();
    let mut out = BufWriter::with_capacity(1 << 16, stdout.lock());
    let sep = if cli.null { b'\0' } else { b'\n' };
    let mut buf = Vec::with_capacity(256);
    for &idx in hits {
        index.full_path_into(idx, &mut buf);
        buf.push(sep);
        if let Err(e) = out.write_all(&buf) {
            return if e.kind() == io::ErrorKind::BrokenPipe {
                Ok(())
            } else {
                Err(e.into())
            };
        }
    }
    match out.flush() {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

fn ui_mode(cli: &Cli, config: &Config, snap: &Path, client: Option<ipc::Client>) -> Result<()> {
    let session = seek::tui::run(config, snap, &cli.query.join(" "), client)?;
    let action = seek::tui::perform(&session.exit);
    // Save what the watcher learned while the UI was open.
    if let Some(engine) = session.engine.lock().expect("engine lock").take() {
        engine.shutdown(true)?;
    }
    if !session.latencies.is_empty() {
        if std::env::var("SEEK_TRACE").is_ok_and(|v| v == "v") {
            let each: Vec<String> = session
                .latencies
                .iter()
                .map(|l| format!("{l:.1}"))
                .collect();
            eprintln!("seek: per keystroke ms: {}", each.join(" "));
        }
        let mut v = session.latencies.clone();
        v.sort_by(f64::total_cmp);
        let pct = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        eprintln!(
            "seek: {} keystrokes, render latency p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
            v.len(),
            pct(0.5),
            pct(0.95),
            v[v.len() - 1]
        );
    }
    action
}

fn bench_mode(
    config: &Config,
    snap: &Path,
    client: Option<ipc::Client>,
    queries: &[String],
    width: u16,
    height: u16,
) -> Result<()> {
    let source: Box<dyn seek::source::Source> = match client {
        Some(c) => Box::new(c.into_source(Arc::new(|| {}))?),
        None => {
            let index = load_or_build(config, snap)?;
            let shared = Arc::new(seek::watch::Shared::new(index));
            Box::new(seek::source::LocalSource::new(
                shared,
                Arc::new(|| {}),
                Arc::new(AtomicBool::new(false)),
            ))
        }
    };
    let mut v = seek::tui::bench(source, queries, width, height)?;
    if std::env::var_os("SEEK_TRACE").is_some() {
        eprintln!("bench: peak RSS {}", mb(peak_rss()));
    }
    anyhow::ensure!(!v.is_empty(), "no keystrokes");
    v.sort_by(f64::total_cmp);
    let pct = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    println!(
        "{} keystrokes: p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
        v.len(),
        pct(0.5),
        pct(0.95),
        v[v.len() - 1]
    );
    Ok(())
}

fn watch_mode(config: &Config, snap: &Path) -> Result<()> {
    let t0 = Instant::now();
    let index = load_or_build(config, snap)?;
    let mut opts = Options::from_config(config, Some(snap.to_path_buf()));
    opts.log_changes = true;
    let engine = Engine::start(config, index, opts)?;
    let replayed = engine.wait_replay(Duration::from_secs(30));
    {
        let st = engine.shared.status.lock().expect("status lock");
        eprintln!(
            "seek: watching ({} entries); replay {} in {:.0} ms: {} events, +{} -{} ~{}, {} rescans",
            group(
                engine
                    .shared
                    .index
                    .read()
                    .expect("index lock")
                    .counts()
                    .live as u64
            ),
            if replayed { "done" } else { "still running" },
            t0.elapsed().as_secs_f64() * 1e3,
            st.events,
            st.added,
            st.removed,
            st.updated,
            st.rescans
        );
        if let Some(err) = &st.last_error {
            eprintln!("seek: {err}");
        }
    }
    let quit = Arc::new(AtomicBool::new(false));
    let q = Arc::clone(&quit);
    ctrlc::set_handler(move || q.store(true, Ordering::Relaxed))?;
    while !quit.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
    }
    eprintln!("seek: saving snapshot…");
    let bytes = engine.save()?;
    engine.shutdown(false)?;
    eprintln!("seek: saved {}", mb(bytes));
    Ok(())
}

fn print_stats(snap: &Path) -> Result<()> {
    let t = Instant::now();
    let index = snapshot::load(snap)?;
    let load_ms = t.elapsed().as_secs_f64() * 1e3;
    let c = index.counts();
    let snap_bytes = std::fs::metadata(snap).map_or(0, |m| m.len());
    let entries_b = index.entries.capacity() * std::mem::size_of::<seek::index::Entry>();
    println!(
        "entries        {} live ({} deleted)",
        group(c.live as u64),
        group(c.deleted as u64)
    );
    println!("  folders      {}", group(c.dirs as u64));
    println!("  files        {}", group(c.files as u64));
    println!(
        "  cloud ☁      {} placeholders (dataless)",
        group(c.dataless as u64)
    );
    println!("names          {} unique", group(index.names.len() as u64));
    println!(
        "index RAM      {} (entries {}, names {})",
        mb(index.heap_bytes() as u64),
        mb(entries_b as u64),
        mb(index.names.heap_bytes() as u64)
    );
    println!(
        "peak RSS       {} (this process, after loading)",
        mb(peak_rss())
    );
    println!(
        "snapshot       {} at {} (loaded in {load_ms:.0} ms)",
        mb(snap_bytes),
        snap.display()
    );
    println!(
        "built          {} ago, crawl took {:.2}s",
        ago(seek::now_unix().saturating_sub(index.built_unix)),
        index.crawl_ms as f64 / 1e3
    );
    println!("last event ID  {}", index.event_id);
    println!("roots");
    for r in &index.roots {
        println!("  {}{}", r.path, if r.cloud { "  (cloud)" } else { "" });
    }
    if index.skipped.is_empty() {
        println!("skipped        none");
    } else {
        println!(
            "skipped        {} folders — grant Full Disk Access to Ghostty",
            index.skipped.len()
        );
        for p in index.skipped.iter().take(20) {
            println!("  {p}");
        }
        if index.skipped.len() > 20 {
            println!("  … {} more", index.skipped.len() - 20);
        }
    }
    Ok(())
}

fn peak_rss() -> u64 {
    let mut ru = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: valid pointer to a zeroed rusage; RUSAGE_SELF is always allowed.
    let ru = unsafe {
        libc::getrusage(libc::RUSAGE_SELF, ru.as_mut_ptr());
        ru.assume_init()
    };
    ru.ru_maxrss as u64 // bytes on macOS
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_048_576.0)
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn ago(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        3600..86400 => format!("{}h", secs / 3600),
        _ => format!("{}d", secs / 86400),
    }
}

fn parse_sort(s: &str) -> Result<Sort, String> {
    Sort::parse(s).ok_or_else(|| format!("unknown sort {s:?} (score, modified, size, name)"))
}

/// The running daemon, when this invocation may use it: same configuration, no
/// `--snapshot` of its own (unless `--socket` names the daemon too), and not turned off with `--no-daemon` / `SEEK_NO_DAEMON`.
fn daemon_client(cli: &Cli, config: &Config, socket: &Path) -> Option<ipc::Client> {
    if cli.no_daemon
        || std::env::var_os("SEEK_NO_DAEMON").is_some_and(|v| !v.is_empty() && v != "0")
        || (cli.snapshot.is_some() && cli.socket.is_none())
        || !socket.exists()
    {
        return None;
    }
    match ipc::Client::connect(socket) {
        Ok(c) if c.index_hash == config.index_hash() => Some(c),
        Ok(c) => {
            eprintln!(
                "seek: the daemon (pid {}) indexes another configuration; searching here instead \
                 (restart it with `seek daemon stop`)",
                c.pid
            );
            None
        }
        Err(e) => {
            if std::env::var_os("SEEK_TRACE").is_some() {
                eprintln!("seek: daemon unavailable: {e:#}");
            }
            None
        }
    }
}

fn print_via_daemon(cli: &Cli, mut client: ipc::Client) -> Result<()> {
    let t = Instant::now();
    let stdout = io::stdout();
    let mut out = BufWriter::with_capacity(1 << 16, stdout.lock());
    let (count, matched, errors) = client.print(
        &cli.query.join(" "),
        cli.sort,
        cli.limit.map(|n| n as u64),
        if cli.null { 0 } else { b'\n' },
        &mut out,
    )?;
    match out.flush() {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => return Err(e.into()),
        _ => {}
    }
    for e in &errors {
        eprintln!("seek: {e} (ignored)");
    }
    if cli.timings {
        eprintln!(
            "daemon (pid {}) · {} of {} hits · total {:.1} ms",
            client.pid,
            count,
            matched,
            t.elapsed().as_secs_f64() * 1e3
        );
    }
    Ok(())
}

fn rebuild_via_daemon(mut client: ipc::Client) -> Result<()> {
    eprintln!("seek: rebuilding in the daemon (pid {})…", client.pid);
    match client.call(&ipc::Request::Rebuild)? {
        ipc::Response::Rebuilt {
            entries,
            skipped,
            secs,
        } => {
            eprintln!("seek: {} entries in {secs:.2}s", group(entries));
            if skipped > 0 {
                eprintln!(
                    "seek: {skipped} folders skipped — grant Full Disk Access to {}",
                    exe_path().display()
                );
            }
            Ok(())
        }
        other => anyhow::bail!("unexpected answer: {other:?}"),
    }
}

fn exe_path() -> PathBuf {
    std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .unwrap_or_else(|_| PathBuf::from("seek"))
}

fn daemon_mode(
    cli: &Cli,
    action: DaemonAction,
    config: &Config,
    snap: &Path,
    socket: &Path,
) -> Result<()> {
    match action {
        DaemonAction::Run => daemon::run(config, snap, socket),
        DaemonAction::Install => {
            let exe = exe_path();
            if exe.components().any(|c| c.as_os_str() == "target") {
                eprintln!(
                    "seek: note: {} looks like a build folder; the LaunchAgent will run that file",
                    exe.display()
                );
            }
            let plist = daemon::launchd::install(&exe, cli.config.as_deref())?;
            eprintln!("seek: installed {} and started it", plist.display());
            eprintln!(
                "seek: grant Full Disk Access to {} (System Settings → Privacy & Security), \
                 then `seek index --rebuild`",
                exe.display()
            );
            Ok(())
        }
        DaemonAction::Uninstall => {
            match daemon::launchd::uninstall()? {
                Some(p) => eprintln!("seek: stopped and removed {}", p.display()),
                None => eprintln!("seek: no LaunchAgent installed"),
            }
            Ok(())
        }
        DaemonAction::Stop => match ipc::Client::connect(socket) {
            Ok(mut c) => {
                c.call(&ipc::Request::Shutdown)?;
                // Wait for the socket to go away (it saves first).
                let t = Instant::now();
                while socket.exists() && t.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                eprintln!("seek: daemon (pid {}) stopped", c.pid);
                Ok(())
            }
            Err(_) => {
                eprintln!("seek: no daemon is running");
                Ok(())
            }
        },
        DaemonAction::Status => {
            let agent = daemon::launchd::plist_path();
            println!(
                "LaunchAgent    {}",
                if agent.exists() {
                    agent.display().to_string()
                } else {
                    "not installed".into()
                }
            );
            match ipc::Client::connect(socket) {
                Ok(mut c) => {
                    let ipc::Response::Status(st) = c.call(&ipc::Request::Status)? else {
                        anyhow::bail!("unexpected answer to Status");
                    };
                    println!("running        pid {}, up {}", st.pid, ago(st.uptime_secs));
                    println!("socket         {}", st.socket);
                    println!(
                        "config         {}",
                        if c.index_hash == config.index_hash() {
                            "same as this seek"
                        } else {
                            "DIFFERENT from this seek (it will not be used)"
                        }
                    );
                    println!("memory         {}", mb(st.rss_bytes));
                    println!(
                        "entries        {} ({} folders, {} files, {} cloud placeholders){}",
                        group(st.entries),
                        group(st.folders),
                        group(st.files),
                        group(st.cloud),
                        if st.building { ", indexing…" } else { "" }
                    );
                    println!(
                        "skipped        {} folders{}",
                        st.skipped,
                        if st.skipped > 0 {
                            format!(" (grant Full Disk Access to {})", exe_path().display())
                        } else {
                            String::new()
                        }
                    );
                    println!(
                        "activity       {} events, {} rescans, {} saves, {} clients",
                        st.events, st.rescans, st.saves, st.clients
                    );
                    if let Some(e) = st.last_error {
                        println!("last error     {e}");
                    }
                }
                Err(_) => println!("running        no ({})", socket.display()),
            }
            Ok(())
        }
    }
}
