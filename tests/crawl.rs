use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

use seek::bulk::BulkCrawler;
use seek::config::{Config, Rules};
use seek::crawl::{Crawler, JwalkCrawler, build_index};
use seek::index::{Index, Meta, flag};

fn tree(root: &Path) {
    for d in [
        "a/b/c",
        "proj/.git/objects",
        "proj/node_modules/x",
        "proj/src",
        "excluded/deep",
        ".hidden",
    ] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    for f in [
        "a/one.txt",
        "a/b/two.pdf",
        "a/b/c/three.md",
        "proj/src/main.rs",
        "proj/.git/HEAD",
        "proj/node_modules/x/i.js",
        "excluded/deep/no.txt",
        ".hidden/yes.txt",
    ] {
        fs::write(root.join(f), b"hello").unwrap();
    }
    std::os::unix::fs::symlink(root.join("a"), root.join("link-to-a")).unwrap();
}

fn crawlers() -> Vec<(&'static str, Box<dyn Crawler>)> {
    vec![
        ("jwalk", Box::new(JwalkCrawler::new(4))),
        ("bulk", Box::new(BulkCrawler::new(4))),
        ("bulk-1", Box::new(BulkCrawler::new(1))),
    ]
}

fn crawl_with(c: &dyn Crawler, root: &Path, rules: Rules) -> (Index, seek::crawl::CrawlReport) {
    let mut ix = Index::new();
    let r = ix.add_root(
        root,
        &Meta {
            is_dir: true,
            ..Default::default()
        },
        false,
    );
    let rep = c.crawl(root, r, &Arc::new(rules), &mut ix);
    (ix, rep)
}

/// Every live entry as (path, is_dir, symlink, size, mtime), sorted.
fn summary(ix: &Index) -> Vec<(String, u32, u64, u32)> {
    let mut v: Vec<_> = (0..ix.len() as u32)
        .filter(|&i| ix.entry(i).is_live())
        .map(|i| {
            let e = ix.entry(i);
            let size = if e.flags & flag::SYMLINK != 0 {
                0
            } else {
                e.size
            };
            (ix.full_path(i), e.flags, size, e.mtime)
        })
        .collect();
    v.sort();
    v
}

#[test]
fn crawlers_agree() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    tree(&root);
    let mut out = crawlers().into_iter().map(|(n, c)| {
        (
            n,
            summary(&crawl_with(c.as_ref(), &root, Config::default().rules()).0),
        )
    });
    let (_, first) = out.next().unwrap();
    for (name, other) in out {
        assert_eq!(first, other, "{name} differs from jwalk");
    }
}

#[test]
fn crawl_builds_tree_with_exclusions() {
    for (cname, c) in crawlers() {
        let crawl = |root: &Path, rules| crawl_with(c.as_ref(), root, rules);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        tree(&root);
        let mut rules = Config::default().rules();
        rules.exclude_paths.insert(root.join("excluded"));
        let (ix, rep) = crawl(&root, rules);

        assert!(ix.lookup(&root.join("a/b/c/three.md")).is_some());
        assert!(
            ix.lookup(&root.join(".hidden/yes.txt")).is_some(),
            "hidden files are indexed"
        );
        assert!(ix.lookup(&root.join("proj/src/main.rs")).is_some());
        assert!(ix.lookup(&root.join("proj/.git")).is_none());
        assert!(ix.lookup(&root.join("proj/node_modules")).is_none());
        assert!(ix.lookup(&root.join("excluded")).is_none());

        // Symlinks are recorded but not followed.
        let l = ix.lookup(&root.join("link-to-a")).unwrap();
        assert!(ix.entry(l).flags & flag::SYMLINK != 0);
        assert!(ix.lookup(&root.join("link-to-a/one.txt")).is_none());

        let f = ix.lookup(&root.join("a/one.txt")).unwrap();
        assert_eq!(ix.entry(f).size, 5);
        assert!(ix.entry(f).mtime > 1_600_000_000);
        assert_eq!(ix.full_path(f), root.join("a/one.txt").to_str().unwrap());
        assert_eq!(rep.entries as usize, ix.counts().live - 1, "{cname}");
        assert!(rep.skipped.is_empty());
    }
}

#[test]
fn unreadable_folder_is_skipped_not_fatal() {
    for (cname, c) in crawlers() {
        let crawl = |root: &Path, rules| crawl_with(c.as_ref(), root, rules);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        tree(&root);
        let locked = root.join("a/b");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let (ix, rep) = crawl(&root, Rules::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(rep.skipped, vec![locked.clone()], "{cname}");
        assert!(
            ix.lookup(&locked).is_some(),
            "the folder itself is still listed"
        );
        assert!(
            ix.entry(ix.lookup(&locked).unwrap()).flags & flag::UNREADABLE != 0,
            "{cname}"
        );
        assert!(ix.lookup(&root.join("a/one.txt")).is_some());
    }
}

#[test]
fn build_index_uses_config_roots() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    tree(&root);
    let cloud = root.join("a/b");
    // The cloud root is nested and reachable: it must not be indexed twice.
    let mut cfg = Config {
        roots: vec![root.to_string_lossy().into()],
        cloud_roots: vec![cloud.to_string_lossy().into()],
        exclude_paths: vec![],
        ..Default::default()
    };
    let (ix, rep) = build_index(&cfg, &JwalkCrawler::new(2), |_| {});
    assert_eq!(ix.roots.len(), 1);
    assert_eq!(rep.entries as usize, ix.counts().live);
    assert!(ix.event_id > 0, "FSEvents id recorded");

    // Once excluded from the main root, it becomes its own (cloud) root.
    cfg.exclude_paths = vec![root.join("a").to_string_lossy().into()];
    let (ix, _) = build_index(&cfg, &JwalkCrawler::new(2), |_| {});
    assert_eq!(ix.roots.len(), 2);
    assert!(ix.roots[1].cloud);
    let t = ix.lookup(&root.join("a/b/two.pdf")).unwrap();
    assert_eq!(ix.full_path(t), root.join("a/b/two.pdf").to_str().unwrap());
    assert!(ix.lookup(&root.join("a/one.txt")).is_none());
}
