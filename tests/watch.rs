//! The live index must follow real filesystem changes within 2 s.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use seek::config::Config;
use seek::crawl::{JwalkCrawler, build_index};
use seek::index::Index;
use seek::watch::{Engine, Options};

const DEADLINE: Duration = Duration::from_secs(2);

fn config_for(root: &Path) -> Config {
    Config {
        roots: vec![root.to_string_lossy().into()],
        cloud_roots: vec![],
        exclude_paths: vec![],
        ..Default::default()
    }
}

fn opts(snapshot: Option<PathBuf>) -> Options {
    Options {
        snapshot,
        log_changes: false,
        save_every: None,
        cloud_rescan_every: None,
        latency: Duration::from_millis(50),
    }
}

/// Wait until `cond` holds; return how long it took. Panics after the deadline.
fn eventually(engine: &Engine, what: &str, cond: impl Fn(&Index) -> bool) -> Duration {
    let start = Instant::now();
    loop {
        if cond(&engine.shared.index.read().unwrap()) {
            return start.elapsed();
        }
        if start.elapsed() > DEADLINE {
            panic!("index did not follow within {DEADLINE:?}: {what}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn has(ix: &Index, p: &Path) -> bool {
    ix.lookup(p).is_some()
}

#[test]
fn index_follows_create_rename_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("docs/old.txt"), b"x").unwrap();
    let cfg = config_for(&root);
    let (ix, _) = build_index(&cfg, &JwalkCrawler::new(2), |_| {});
    let engine = Engine::start(&cfg, ix, opts(None)).unwrap();
    assert!(
        engine.wait_replay(Duration::from_secs(5)),
        "replay finished"
    );
    let mut worst = Duration::ZERO;

    // Create a file.
    let a = root.join("docs/a.txt");
    fs::write(&a, b"hello").unwrap();
    worst = worst.max(eventually(&engine, "create file", |ix| has(ix, &a)));

    // Modify: size follows.
    fs::write(&a, b"hello world").unwrap();
    worst = worst.max(eventually(&engine, "modify file", |ix| {
        ix.lookup(&a).is_some_and(|i| ix.entry(i).size == 11)
    }));

    // Rename.
    let b = root.join("docs/b.txt");
    fs::rename(&a, &b).unwrap();
    worst = worst.max(eventually(&engine, "rename file", |ix| {
        has(ix, &b) && !has(ix, &a)
    }));

    // Case-only rename on a case-insensitive volume.
    let b_upper = root.join("docs/B.TXT");
    fs::rename(&b, &b_upper).unwrap();
    worst = worst.max(eventually(&engine, "case-only rename", |ix| {
        let docs = ix.lookup(&root.join("docs")).unwrap();
        ix.find_child(docs, b"B.TXT").is_some() && ix.find_child(docs, b"b.txt").is_none()
    }));

    // mkdir -p with a file inside.
    let deep = root.join("new/x/y/z.md");
    fs::create_dir_all(deep.parent().unwrap()).unwrap();
    fs::write(&deep, b"z").unwrap();
    worst = worst.max(eventually(&engine, "nested create", |ix| has(ix, &deep)));

    // Move a whole folder; its contents must follow.
    let moved = root.join("docs/moved");
    fs::rename(root.join("new"), &moved).unwrap();
    let moved_file = moved.join("x/y/z.md");
    worst = worst.max(eventually(&engine, "move folder", |ix| {
        has(ix, &moved_file) && !has(ix, &root.join("new")) && !has(ix, &deep)
    }));

    // A folder moved in from outside the watched tree arrives with its contents.
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir_all(outside.path().join("pkg/src")).unwrap();
    fs::write(outside.path().join("pkg/src/lib.rs"), b"").unwrap();
    fs::rename(outside.path().join("pkg"), root.join("pkg")).unwrap();
    let lib = root.join("pkg/src/lib.rs");
    worst = worst.max(eventually(&engine, "move in from outside", |ix| {
        has(ix, &lib)
    }));

    // Delete a file and a folder tree.
    fs::remove_file(&b_upper).unwrap();
    fs::remove_dir_all(&moved).unwrap();
    worst = worst.max(eventually(&engine, "delete", |ix| {
        !has(ix, &b_upper) && !has(ix, &moved) && !has(ix, &moved_file)
    }));

    // Excluded names never show up.
    fs::create_dir_all(root.join("app/node_modules/dep")).unwrap();
    fs::write(root.join("app/node_modules/dep/i.js"), b"").unwrap();
    fs::write(root.join("app/marker"), b"").unwrap();
    worst = worst.max(eventually(&engine, "marker after excluded", |ix| {
        has(ix, &root.join("app/marker"))
    }));
    assert!(!has(
        &engine.shared.index.read().unwrap(),
        &root.join("app/node_modules")
    ));

    eprintln!("slowest change took {worst:?}");
    engine.shutdown(false).unwrap();
}

#[test]
fn resume_replays_changes_made_while_stopped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let snap = tmp.path().join("snap.rkyv");
    let watched = root.join("w");
    fs::create_dir_all(&watched).unwrap();
    fs::write(watched.join("gone.txt"), b"x").unwrap();
    let cfg = config_for(&watched);

    // First session: build, watch, save with the current event id, stop.
    let (ix, _) = build_index(&cfg, &JwalkCrawler::new(2), |_| {});
    let engine = Engine::start(&cfg, ix, opts(Some(snap.clone()))).unwrap();
    assert!(engine.wait_replay(Duration::from_secs(5)));
    engine.save().unwrap();
    let saved_id = seek::snapshot::load(&snap).unwrap().event_id;
    engine.shutdown(false).unwrap();

    // While nobody watches.
    fs::write(watched.join("while-away.txt"), b"x").unwrap();
    fs::remove_file(watched.join("gone.txt")).unwrap();
    std::thread::sleep(Duration::from_millis(300)); // let fseventsd record it

    // Second session: load the snapshot and replay from the saved id.
    let ix = seek::snapshot::load(&snap).unwrap();
    assert_eq!(ix.event_id, saved_id);
    assert!(
        ix.lookup(&watched.join("gone.txt")).is_some(),
        "snapshot predates the changes"
    );
    let engine = Engine::start(&cfg, ix, opts(Some(snap.clone()))).unwrap();
    assert!(
        engine.wait_replay(Duration::from_secs(5)),
        "history replay finished"
    );
    let ix = engine.shared.index.read().unwrap();
    assert!(
        ix.lookup(&watched.join("while-away.txt")).is_some(),
        "replay added the new file"
    );
    assert!(
        ix.lookup(&watched.join("gone.txt")).is_none(),
        "replay removed the deleted file"
    );
    drop(ix);
    engine.shutdown(false).unwrap();
}
