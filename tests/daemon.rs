//! The daemon answers searches over its socket and pushes pages that follow
//! filesystem changes.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use seek::config::Config;
use seek::daemon::Daemon;
use seek::fuzzy::Sort;
use seek::ipc::{Client, Request, Response};
use seek::source::{Page, PageReq, Source};

fn config_for(root: &Path) -> Config {
    Config {
        roots: vec![root.to_string_lossy().into()],
        cloud_roots: vec![],
        exclude_paths: vec![],
        ..Default::default()
    }
}

fn req(query: &str) -> PageReq {
    PageReq {
        query: query.into(),
        sort: Sort::Name,
        offset: 0,
        count: 50,
    }
}

fn names(p: &Page) -> Vec<&str> {
    p.rows.iter().map(|r| r.name.as_str()).collect()
}

/// Poll `source` until a page satisfies `cond`.
fn wait_page(source: &mut dyn Source, what: &str, cond: impl Fn(&Page) -> bool) -> Duration {
    let start = Instant::now();
    loop {
        if let Some(p) = source.poll()
            && cond(&p)
        {
            return start.elapsed();
        }
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "no page with {what} within 3 s"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn daemon_serves_and_follows_changes() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("files")).unwrap();
    let root = tmp.path().join("files").canonicalize().unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join("code")).unwrap();
    fs::write(root.join("docs/report.pdf"), b"x").unwrap();
    fs::write(root.join("code/main.rs"), b"fn main() {}").unwrap();
    let state = tmp.path().join("state");
    let snap = state.join("index.rkyv");
    let socket = state.join("d.sock");
    let cfg = config_for(&root);

    let (daemon, listener) = Daemon::start(&cfg, &snap, &socket).unwrap();
    let server = {
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || d.serve(listener))
    };

    // A second daemon on the same socket refuses to start.
    let err = Daemon::start(&cfg, &snap, &socket)
        .err()
        .expect("second daemon");
    assert!(format!("{err:#}").contains("already listens"), "{err:#}");

    // Wait for the first crawl.
    let mut ctl = Client::connect(&socket).unwrap();
    assert_eq!(ctl.index_hash, cfg.index_hash());
    let start = Instant::now();
    loop {
        let Response::Status(st) = ctl.call(&Request::Status).unwrap() else {
            panic!("status")
        };
        if !st.building {
            assert_eq!(st.entries, 5, "{st:?}"); // the root, 2 folders, 2 files
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "first crawl");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Search through a RemoteSource, as the UI does.
    let mut ui = Client::connect(&socket)
        .unwrap()
        .into_source(Arc::new(|| {}))
        .unwrap();
    ui.request(req("report"));
    let page = ui.settle(Duration::from_secs(5)).expect("page");
    assert_eq!(names(&page), ["report.pdf"]);
    assert_eq!(page.rows[0].path(), root.join("docs/report.pdf"));
    assert!(!ui.pending());

    // A new file shows up in a page the daemon pushes on its own.
    fs::write(root.join("code/report_draft.txt"), b"y").unwrap();
    let took = wait_page(&mut ui, "report_draft.txt", |p| {
        names(p).contains(&"report_draft.txt")
    });
    assert!(took < Duration::from_secs(2), "took {took:?}");

    // Print streams every match.
    let mut out = Vec::new();
    let (count, matched, errors) = ctl
        .print("report", Sort::Name, None, b'\n', &mut out)
        .unwrap();
    assert_eq!((count, matched), (2, 2));
    assert!(errors.is_empty());
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("/docs/report.pdf\n") && text.contains("/code/report_draft.txt\n"));

    // Rebuild swaps in a new index; pages still name the right files.
    fs::write(root.join("docs/report_final.pdf"), b"z").unwrap();
    let Response::Rebuilt { entries, .. } = ctl.call(&Request::Rebuild).unwrap() else {
        panic!("rebuild")
    };
    assert_eq!(entries, 7);
    ui.request(req("report"));
    wait_page(&mut ui, "three reports after the rebuild", |p| {
        names(p) == ["report.pdf", "report_draft.txt", "report_final.pdf"]
    });

    // Paging past the end of a list gives no rows, not stale ones.
    ui.request(PageReq {
        offset: 10,
        ..req("report")
    });
    let page = ui.settle(Duration::from_secs(5)).expect("page");
    assert!(page.rows.is_empty() && page.matched == 3, "{page:?}");

    drop(ui);
    assert_eq!(ctl.call(&Request::Shutdown).unwrap(), Response::Ok);
    server.join().unwrap().unwrap();
    assert!(!socket.exists(), "socket removed on exit");
    assert!(snap.exists(), "snapshot saved");
}
