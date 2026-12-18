//! Compact in-memory file tree.
//!
//! Every entry is 32 bytes: parent / first-child / next-sibling links, an interned
//! name id, mtime, flags and size. Full paths are rebuilt on demand by walking parents.

use std::hash::BuildHasher;
use std::os::macos::fs::MetadataExt;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use hashbrown::{DefaultHashBuilder, HashTable};
use rkyv::{Archive, Deserialize, Serialize};

/// "No entry" marker for links.
pub const NONE: u32 = u32::MAX;

/// Bumped whenever the on-disk layout changes.
pub const FORMAT_VERSION: u32 = 2;

/// `SF_DATALESS` from `<sys/stat.h>`: file content lives in the cloud only.
pub const SF_DATALESS: u32 = 0x4000_0000;

pub mod flag {
    pub const DIR: u32 = 1 << 0;
    pub const SYMLINK: u32 = 1 << 1;
    /// Cloud placeholder (`SF_DATALESS`), content not on disk.
    pub const DATALESS: u32 = 1 << 2;
    pub const DELETED: u32 = 1 << 3;
    /// Folder could not be read (EPERM / EACCES).
    pub const UNREADABLE: u32 = 1 << 4;
}

#[derive(Archive, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub parent: u32,
    pub name: u32,
    pub first_child: u32,
    pub next_sibling: u32,
    /// Seconds since the Unix epoch (clamped to u32).
    pub mtime: u32,
    pub flags: u32,
    /// Bytes for files; 0 for folders.
    pub size: u64,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.flags & flag::DIR != 0
    }
    pub fn is_live(&self) -> bool {
        self.flags & flag::DELETED == 0
    }
    pub fn is_dataless(&self) -> bool {
        self.flags & flag::DATALESS != 0
    }
    pub fn meta(&self) -> Meta {
        Meta {
            is_dir: self.is_dir(),
            is_symlink: self.flags & flag::SYMLINK != 0,
            dataless: self.is_dataless(),
            size: self.size,
            mtime: self.mtime,
        }
    }
}

/// Metadata the crawler and the watcher hand to the index.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub is_dir: bool,
    pub is_symlink: bool,
    pub dataless: bool,
    pub size: u64,
    pub mtime: u32,
}

impl Meta {
    /// From `lstat` metadata. Never reads file contents, so no cloud download happens.
    pub fn from_metadata(m: &std::fs::Metadata) -> Self {
        let ft = m.file_type();
        let is_dir = ft.is_dir();
        Meta {
            is_dir,
            is_symlink: ft.is_symlink(),
            dataless: m.st_flags() & SF_DATALESS != 0,
            size: if is_dir { 0 } else { m.st_size() },
            mtime: m.st_mtime().clamp(0, u32::MAX as i64) as u32,
        }
    }

    fn flags(&self) -> u32 {
        let mut f = 0;
        if self.is_dir {
            f |= flag::DIR;
        }
        if self.is_symlink {
            f |= flag::SYMLINK;
        }
        if self.dataless {
            f |= flag::DATALESS;
        }
        f
    }
}

/// Append-only, de-duplicated name arena.
#[derive(Archive, Serialize, Deserialize, Default)]
pub struct Names {
    bytes: Vec<u8>,
    /// `offsets[id]..offsets[id + 1]` is the name; always starts with `[0]`.
    offsets: Vec<u32>,
    /// Interning table, built lazily (it is not stored in the snapshot).
    #[rkyv(with = rkyv::with::Skip)]
    table: Option<HashTable<u32>>,
    #[rkyv(with = rkyv::with::Skip)]
    hasher: DefaultHashBuilder,
}

impl Names {
    pub fn get(&self, id: u32) -> &[u8] {
        let i = id as usize;
        &self.bytes[self.offsets[i] as usize..self.offsets[i + 1] as usize]
    }

    pub fn len(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn heap_bytes(&self) -> usize {
        self.bytes.capacity()
            + self.offsets.capacity() * 4
            + self.table.as_ref().map_or(0, |t| t.capacity() * 5)
    }

    pub fn intern(&mut self, name: &[u8]) -> u32 {
        if self.offsets.is_empty() {
            self.offsets.push(0);
        }
        if self.table.is_none() {
            self.rebuild_table();
        }
        let hash = self.hasher.hash_one(name);
        let Names {
            bytes,
            offsets,
            table,
            hasher,
        } = self;
        let get = |id: u32| {
            let i = id as usize;
            &bytes[offsets[i] as usize..offsets[i + 1] as usize]
        };
        let table = table.as_mut().expect("table built above");
        if let Some(&id) = table.find(hash, |&id| get(id) == name) {
            return id;
        }
        let id = (offsets.len() - 1) as u32;
        bytes.extend_from_slice(name);
        offsets.push(bytes.len() as u32);
        let (bytes, offsets) = (&*bytes, &*offsets);
        table.insert_unique(hash, id, |&id| {
            let i = id as usize;
            hasher.hash_one(&bytes[offsets[i] as usize..offsets[i + 1] as usize])
        });
        id
    }

    fn rebuild_table(&mut self) {
        let mut table = HashTable::with_capacity(self.len());
        for id in 0..self.len() as u32 {
            let hash = self.hasher.hash_one(self.get(id));
            table.insert_unique(hash, id, |&other| self.hasher.hash_one(self.get(other)));
        }
        self.table = Some(table);
    }

    /// Free the interning table (e.g. after a full crawl, before a long idle).
    pub fn drop_table(&mut self) {
        self.table = None;
    }
}

#[derive(Archive, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RootInfo {
    pub idx: u32,
    /// Absolute path of the root folder.
    pub path: String,
    pub cloud: bool,
    /// FSEvents database UUID of the root's volume when the index was built.
    pub volume_uuid: Option<String>,
}

#[derive(Archive, Serialize, Deserialize, Default)]
pub struct Index {
    pub version: u32,
    pub entries: Vec<Entry>,
    pub names: Names,
    pub roots: Vec<RootInfo>,
    /// Last FSEvents event id covered by this index.
    pub event_id: u64,
    /// Unix seconds when the last full crawl finished.
    pub built_unix: u64,
    pub crawl_ms: u64,
    /// `Config::index_hash` the index was built with.
    pub config_hash: u64,
    /// Folders that could not be read (TCC / permissions).
    pub skipped: Vec<String>,
    /// Entries renamed since load, in order (lets a matcher re-read their names).
    #[rkyv(with = rkyv::with::Skip)]
    pub renamed_log: Vec<u32>,
    /// Entries tombstoned since load.
    #[rkyv(with = rkyv::with::Skip)]
    pub removed_count: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MergeStats {
    pub added: u64,
    pub removed: u64,
    pub updated: u64,
}

impl MergeStats {
    pub fn changed(&self) -> bool {
        self.added + self.removed + self.updated > 0
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Counts {
    pub live: usize,
    pub deleted: usize,
    pub dirs: usize,
    pub files: usize,
    pub dataless: usize,
}

impl Index {
    pub fn new() -> Self {
        Index {
            version: FORMAT_VERSION,
            ..Default::default()
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entry(&self, idx: u32) -> &Entry {
        &self.entries[idx as usize]
    }

    pub fn name(&self, idx: u32) -> &[u8] {
        self.names.get(self.entries[idx as usize].name)
    }

    pub fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>() + self.names.heap_bytes()
    }

    pub fn counts(&self) -> Counts {
        let mut c = Counts::default();
        for e in &self.entries {
            if !e.is_live() {
                c.deleted += 1;
                continue;
            }
            c.live += 1;
            if e.is_dir() {
                c.dirs += 1;
            } else {
                c.files += 1;
            }
            if e.is_dataless() {
                c.dataless += 1;
            }
        }
        c
    }

    /// Add a root folder. Its entry name is the folder's base name; the full path is
    /// kept in `roots`.
    pub fn add_root(&mut self, path: &Path, meta: &Meta, cloud: bool) -> u32 {
        let base = path.file_name().map_or(b"/" as &[u8], |n| n.as_bytes());
        let name = self.names.intern(base);
        let idx = self.push(Entry {
            parent: NONE,
            name,
            first_child: NONE,
            next_sibling: NONE,
            mtime: meta.mtime,
            flags: meta.flags() | flag::DIR,
            size: 0,
        });
        self.roots.push(RootInfo {
            idx,
            path: path.to_string_lossy().into_owned(),
            cloud,
            volume_uuid: None,
        });
        idx
    }

    /// Append a child under `parent`. Does not check for an existing child of the
    /// same name: use [`Index::upsert_child`] for that.
    pub fn add_child(&mut self, parent: u32, name: &[u8], meta: &Meta) -> u32 {
        let name = self.names.intern(name);
        let idx = self.push(Entry {
            parent,
            name,
            first_child: NONE,
            next_sibling: NONE,
            mtime: meta.mtime,
            flags: meta.flags(),
            size: meta.size,
        });
        self.link(parent, idx);
        idx
    }

    fn push(&mut self, e: Entry) -> u32 {
        assert!(self.entries.len() < NONE as usize, "index full");
        self.entries.push(e);
        (self.entries.len() - 1) as u32
    }

    fn link(&mut self, parent: u32, idx: u32) {
        let p = &mut self.entries[parent as usize];
        let old = p.first_child;
        p.first_child = idx;
        let e = &mut self.entries[idx as usize];
        e.parent = parent;
        e.next_sibling = old;
    }

    fn unlink(&mut self, idx: u32) {
        let e = self.entries[idx as usize];
        if e.parent == NONE {
            return;
        }
        let p = e.parent as usize;
        if self.entries[p].first_child == idx {
            self.entries[p].first_child = e.next_sibling;
        } else {
            let mut cur = self.entries[p].first_child;
            while cur != NONE {
                let next = self.entries[cur as usize].next_sibling;
                if next == idx {
                    self.entries[cur as usize].next_sibling = e.next_sibling;
                    break;
                }
                cur = next;
            }
        }
        self.entries[idx as usize].next_sibling = NONE;
    }

    /// Live children of `parent`.
    pub fn children(&self, parent: u32) -> impl Iterator<Item = u32> + '_ {
        let mut cur = self.entries[parent as usize].first_child;
        std::iter::from_fn(move || {
            while cur != NONE {
                let idx = cur;
                cur = self.entries[idx as usize].next_sibling;
                if self.entries[idx as usize].is_live() {
                    return Some(idx);
                }
            }
            None
        })
    }

    pub fn find_child(&self, parent: u32, name: &[u8]) -> Option<u32> {
        self.children(parent).find(|&c| self.name(c) == name)
    }

    /// Like [`Index::find_child`], but ignoring case (APFS volumes are usually
    /// case-insensitive, and FSEvents reports a path in whatever case it was used).
    pub fn find_child_ci(&self, parent: u32, name: &[u8]) -> Option<u32> {
        self.find_child(parent, name).or_else(|| {
            if name.is_ascii() {
                self.children(parent)
                    .find(|&c| self.name(c).eq_ignore_ascii_case(name))
            } else {
                let want = String::from_utf8_lossy(name).to_lowercase();
                self.children(parent)
                    .find(|&c| String::from_utf8_lossy(self.name(c)).to_lowercase() == want)
            }
        })
    }

    /// Overwrite an entry's metadata and flags (keeps its links and name).
    pub fn set_meta(&mut self, idx: u32, meta: &Meta, extra_flags: u32) {
        let e = &mut self.entries[idx as usize];
        e.mtime = meta.mtime;
        e.size = meta.size;
        e.flags = meta.flags() | extra_flags;
    }

    /// Make the subtree under `idx` equal to the subtree under `src_idx` in `src` (a
    /// fresh crawl of the same folder). Entries that still exist keep their index;
    /// new ones are appended, missing ones are tombstoned.
    pub fn merge_subtree(&mut self, idx: u32, src: &Index, src_idx: u32) -> MergeStats {
        let mut stats = MergeStats::default();
        let mut stack = vec![(idx, src_idx)];
        while let Some((mi, si)) = stack.pop() {
            let mut existing: std::collections::HashMap<Vec<u8>, u32> = self
                .children(mi)
                .map(|c| (self.name(c).to_vec(), c))
                .collect();
            let mut child = src.entries[si as usize].first_child;
            while child != NONE {
                let ci = child;
                let se = src.entries[ci as usize];
                let name = src.name(ci);
                child = se.next_sibling;
                if !se.is_live() {
                    continue;
                }
                let keep_flags = se.flags & flag::UNREADABLE;
                let target = match existing.remove(name) {
                    Some(mc) if self.entries[mc as usize].is_dir() == se.is_dir() => {
                        if self.entries[mc as usize].meta() != se.meta() {
                            stats.updated += 1;
                        }
                        self.set_meta(mc, &se.meta(), keep_flags);
                        mc
                    }
                    other => {
                        if let Some(mc) = other {
                            self.remove(mc);
                            stats.removed += 1;
                        }
                        stats.added += 1;
                        let n = self.add_child(mi, name, &se.meta());
                        self.entries[n as usize].flags |= keep_flags;
                        n
                    }
                };
                if se.is_dir() {
                    stack.push((target, ci));
                }
            }
            for (_, mc) in existing {
                self.remove(mc);
                stats.removed += 1;
            }
        }
        stats
    }

    /// A copy with tombstones and unused names dropped. Entry indices change.
    pub fn compacted(&self) -> Index {
        let mut out = Index {
            version: self.version,
            event_id: self.event_id,
            built_unix: self.built_unix,
            crawl_ms: self.crawl_ms,
            config_hash: self.config_hash,
            skipped: self.skipped.clone(),
            ..Index::default()
        };
        out.entries.reserve(self.entries.len());
        for r in &self.roots {
            if !self.entries[r.idx as usize].is_live() {
                continue;
            }
            let e = self.entries[r.idx as usize];
            let nr = out.add_root(Path::new(&r.path), &e.meta(), r.cloud);
            out.entries[nr as usize].flags = e.flags;
            out.roots.last_mut().expect("just pushed").volume_uuid = r.volume_uuid.clone();
            // Preorder copy, so a fresh load iterates in crawl-like order.
            let mut stack = vec![(r.idx, nr)];
            while let Some((oi, ni)) = stack.pop() {
                let kids: Vec<u32> = self.children(oi).collect();
                for &k in kids.iter().rev() {
                    let ke = self.entries[k as usize];
                    let nk = out.add_child(ni, self.name(k), &ke.meta());
                    out.entries[nk as usize].flags = ke.flags;
                    if ke.is_dir() {
                        stack.push((k, nk));
                    }
                }
            }
        }
        out.names.drop_table();
        out
    }

    /// Root whose path is the longest prefix of `path`, plus the rest of `path`.
    pub fn root_for<'p>(&self, path: &'p Path) -> Option<(&RootInfo, &'p Path)> {
        self.roots
            .iter()
            .filter(|r| self.entries[r.idx as usize].is_live())
            .filter_map(|r| path.strip_prefix(&r.path).ok().map(|rest| (r, rest)))
            .max_by_key(|(r, _)| r.path.len())
    }

    /// Find the live entry for an absolute path.
    pub fn lookup(&self, path: &Path) -> Option<u32> {
        let (root, rest) = self.root_for(path)?;
        let mut cur = root.idx;
        for comp in rest.components() {
            match comp {
                Component::Normal(name) => cur = self.find_child(cur, name.as_bytes())?,
                Component::CurDir => {}
                _ => return None,
            }
        }
        Some(cur)
    }

    /// Insert or update the entry at `path`. The parent folder must already be
    /// indexed. Returns the entry, or `None` when the parent is unknown.
    pub fn upsert_path(&mut self, path: &Path, meta: &Meta) -> Option<u32> {
        let parent = self.lookup(path.parent()?)?;
        let name = path.file_name()?.as_bytes();
        Some(self.upsert_child(parent, name, meta))
    }

    pub fn upsert_child(&mut self, parent: u32, name: &[u8], meta: &Meta) -> u32 {
        match self.find_child(parent, name) {
            Some(idx) => {
                let e = &mut self.entries[idx as usize];
                let was_dir = e.is_dir();
                e.mtime = meta.mtime;
                e.size = meta.size;
                e.flags = meta.flags() | (e.flags & flag::UNREADABLE);
                if was_dir && !meta.is_dir {
                    // A folder was replaced by a file: drop the old subtree.
                    let kids: Vec<u32> = self.children(idx).collect();
                    for k in kids {
                        self.remove(k);
                    }
                }
                idx
            }
            None => self.add_child(parent, name, meta),
        }
    }

    /// Mark `idx` and its whole subtree deleted and unlink it from its parent.
    pub fn remove(&mut self, idx: u32) {
        self.unlink(idx);
        let mut stack = vec![idx];
        while let Some(i) = stack.pop() {
            let mut c = self.entries[i as usize].first_child;
            while c != NONE {
                stack.push(c);
                c = self.entries[c as usize].next_sibling;
            }
            let e = &mut self.entries[i as usize];
            if e.is_live() {
                self.removed_count += 1;
            }
            e.flags |= flag::DELETED;
            e.first_child = NONE;
        }
    }

    pub fn remove_path(&mut self, path: &Path) -> bool {
        match self.lookup(path) {
            Some(idx) => {
                self.remove(idx);
                true
            }
            None => false,
        }
    }

    /// Move / rename `idx` under `new_parent` with `new_name`. An existing live entry
    /// with that name is replaced.
    pub fn rename(&mut self, idx: u32, new_parent: u32, new_name: &[u8]) {
        if let Some(old) = self.find_child(new_parent, new_name)
            && old != idx
        {
            self.remove(old);
        }
        self.unlink(idx);
        let name = self.names.intern(new_name);
        if self.entries[idx as usize].name != name {
            self.renamed_log.push(idx);
        }
        self.entries[idx as usize].name = name;
        self.link(new_parent, idx);
    }

    /// Rename by path. Returns false when `from` or the parent of `to` is not indexed.
    pub fn rename_path(&mut self, from: &Path, to: &Path) -> bool {
        let (Some(idx), Some(parent), Some(name)) = (
            self.lookup(from),
            to.parent().and_then(|p| self.lookup(p)),
            to.file_name(),
        ) else {
            return false;
        };
        self.rename(idx, parent, name.as_bytes());
        true
    }

    /// Write the absolute path of `idx` into `out` (cleared first).
    pub fn full_path_into(&self, idx: u32, out: &mut Vec<u8>) {
        out.clear();
        let mut chain = [0u32; 256];
        let mut n = 0;
        let mut cur = idx;
        let mut extra = Vec::new();
        loop {
            let e = &self.entries[cur as usize];
            if e.parent == NONE {
                break;
            }
            if n < chain.len() {
                chain[n] = cur;
                n += 1;
            } else {
                extra.push(cur);
            }
            cur = e.parent;
        }
        match self.roots.iter().find(|r| r.idx == cur) {
            Some(r) => out.extend_from_slice(r.path.as_bytes()),
            None => out.extend_from_slice(self.name(cur)),
        }
        for &i in extra.iter().rev().chain(chain[..n].iter().rev()) {
            if out.last() != Some(&b'/') {
                out.push(b'/');
            }
            out.extend_from_slice(self.name(i));
        }
    }

    pub fn full_path(&self, idx: u32) -> String {
        let mut buf = Vec::with_capacity(128);
        self.full_path_into(idx, &mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> Meta {
        Meta {
            is_dir: true,
            ..Default::default()
        }
    }
    fn file(size: u64) -> Meta {
        Meta {
            size,
            mtime: 1_700_000_000,
            ..Default::default()
        }
    }

    fn sample() -> (Index, u32) {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/Users/me"), &dir(), false);
        let docs = ix.add_child(root, b"Documents", &dir());
        ix.add_child(docs, b"report.pdf", &file(10));
        let code = ix.add_child(root, b"code", &dir());
        let proj = ix.add_child(code, b"spert", &dir());
        ix.add_child(proj, b"main.py", &file(5));
        (ix, root)
    }

    #[test]
    fn entry_is_32_bytes() {
        assert_eq!(std::mem::size_of::<Entry>(), 32);
    }

    #[test]
    fn lookup_and_full_path() {
        let (ix, _) = sample();
        let p = ix
            .lookup(Path::new("/Users/me/code/spert/main.py"))
            .unwrap();
        assert_eq!(ix.full_path(p), "/Users/me/code/spert/main.py");
        assert_eq!(ix.entry(p).size, 5);
        assert!(ix.lookup(Path::new("/Users/me/code/nope")).is_none());
        assert!(ix.lookup(Path::new("/elsewhere")).is_none());
        let root = ix.lookup(Path::new("/Users/me")).unwrap();
        assert_eq!(ix.full_path(root), "/Users/me");
    }

    #[test]
    fn names_are_interned() {
        let mut ix = Index::new();
        let r = ix.add_root(Path::new("/r"), &dir(), false);
        let a = ix.add_child(r, b"a", &dir());
        let b = ix.add_child(r, b"b", &dir());
        let x = ix.add_child(a, b"index.js", &file(1));
        let y = ix.add_child(b, b"index.js", &file(1));
        assert_eq!(ix.entry(x).name, ix.entry(y).name);
        assert_eq!(ix.names.len(), 4); // r, a, b, index.js
    }

    #[test]
    fn insert_via_path() {
        let (mut ix, _) = sample();
        let m = file(42);
        let idx = ix
            .upsert_path(Path::new("/Users/me/Documents/new.txt"), &m)
            .unwrap();
        assert_eq!(
            ix.lookup(Path::new("/Users/me/Documents/new.txt")),
            Some(idx)
        );
        // Upsert again updates instead of duplicating.
        let m2 = file(99);
        assert_eq!(
            ix.upsert_path(Path::new("/Users/me/Documents/new.txt"), &m2),
            Some(idx)
        );
        assert_eq!(ix.entry(idx).size, 99);
        let docs = ix.lookup(Path::new("/Users/me/Documents")).unwrap();
        assert_eq!(ix.children(docs).count(), 2);
        // Unknown parent: refused.
        assert!(
            ix.upsert_path(Path::new("/Users/me/missing/x"), &m)
                .is_none()
        );
    }

    #[test]
    fn delete_removes_subtree() {
        let (mut ix, _) = sample();
        let before = ix.counts().live;
        assert!(ix.remove_path(Path::new("/Users/me/code")));
        assert!(ix.lookup(Path::new("/Users/me/code")).is_none());
        assert!(
            ix.lookup(Path::new("/Users/me/code/spert/main.py"))
                .is_none()
        );
        assert_eq!(ix.counts().live, before - 3);
        assert_eq!(ix.counts().deleted, 3);
        // Sibling untouched.
        assert!(
            ix.lookup(Path::new("/Users/me/Documents/report.pdf"))
                .is_some()
        );
        // Re-create after delete.
        assert!(
            ix.upsert_path(Path::new("/Users/me/code"), &dir())
                .is_some()
        );
        assert!(ix.lookup(Path::new("/Users/me/code/spert")).is_none());
    }

    #[test]
    fn rename_and_move() {
        let (mut ix, _) = sample();
        let id = ix.lookup(Path::new("/Users/me/code/spert")).unwrap();
        assert!(ix.rename_path(
            Path::new("/Users/me/code/spert"),
            Path::new("/Users/me/Documents/spert-v2")
        ));
        assert_eq!(
            ix.lookup(Path::new("/Users/me/Documents/spert-v2")),
            Some(id)
        );
        assert!(ix.lookup(Path::new("/Users/me/code/spert")).is_none());
        // Children follow the move.
        let main = ix
            .lookup(Path::new("/Users/me/Documents/spert-v2/main.py"))
            .unwrap();
        assert_eq!(ix.full_path(main), "/Users/me/Documents/spert-v2/main.py");
        let code = ix.lookup(Path::new("/Users/me/code")).unwrap();
        assert_eq!(ix.children(code).count(), 0);
    }

    #[test]
    fn rename_over_existing_replaces_it() {
        let (mut ix, _) = sample();
        ix.upsert_path(Path::new("/Users/me/Documents/a.txt"), &file(1))
            .unwrap();
        ix.upsert_path(Path::new("/Users/me/Documents/b.txt"), &file(2))
            .unwrap();
        assert!(ix.rename_path(
            Path::new("/Users/me/Documents/a.txt"),
            Path::new("/Users/me/Documents/b.txt")
        ));
        let b = ix.lookup(Path::new("/Users/me/Documents/b.txt")).unwrap();
        assert_eq!(ix.entry(b).size, 1);
        let docs = ix.lookup(Path::new("/Users/me/Documents")).unwrap();
        assert_eq!(ix.children(docs).count(), 2); // report.pdf + b.txt
    }

    #[test]
    fn dir_replaced_by_file_drops_children() {
        let (mut ix, _) = sample();
        let id = ix
            .upsert_path(Path::new("/Users/me/code"), &file(7))
            .unwrap();
        assert!(!ix.entry(id).is_dir());
        assert!(ix.lookup(Path::new("/Users/me/code/spert")).is_none());
    }

    #[test]
    fn nested_root_wins_longest_prefix() {
        let mut ix = Index::new();
        let home = ix.add_root(Path::new("/Users/me"), &dir(), false);
        ix.add_child(home, b"Documents", &dir());
        let cloud = ix.add_root(Path::new("/Users/me/Library/CloudStorage"), &dir(), true);
        let g = ix.add_child(cloud, b"GoogleDrive", &dir());
        let f = ix.add_child(
            g,
            b"x.pdf",
            &Meta {
                dataless: true,
                ..file(3)
            },
        );
        assert_eq!(
            ix.lookup(Path::new(
                "/Users/me/Library/CloudStorage/GoogleDrive/x.pdf"
            )),
            Some(f)
        );
        assert_eq!(
            ix.full_path(f),
            "/Users/me/Library/CloudStorage/GoogleDrive/x.pdf"
        );
        assert!(ix.entry(f).is_dataless());
        assert_eq!(ix.counts().dataless, 1);
    }

    fn build(spec: &[&str]) -> (Index, u32) {
        // "d/" = folder, otherwise file; parents listed before children.
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"), &dir(), false);
        for p in spec {
            let is_dir = p.ends_with('/');
            let path = Path::new("/r").join(p.trim_end_matches('/'));
            let m = if is_dir { dir() } else { file(p.len() as u64) };
            ix.upsert_path(&path, &m).unwrap();
        }
        (ix, root)
    }

    fn live_paths(ix: &Index) -> Vec<String> {
        let mut v: Vec<String> = (0..ix.len() as u32)
            .filter(|&i| ix.entry(i).is_live())
            .map(|i| ix.full_path(i))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn merge_makes_trees_equal_and_keeps_ids() {
        let (mut main, root) = build(&[
            "a/",
            "a/keep.txt",
            "a/gone.txt",
            "b/",
            "b/x/",
            "b/x/y.txt",
            "swap",
        ]);
        let keep = main.lookup(Path::new("/r/a/keep.txt")).unwrap();
        let (fresh, froot) = build(&[
            "a/",
            "a/keep.txt",
            "a/new.txt",
            "b/",
            "swap/",
            "swap/in.txt",
            "c/",
            "c/d.txt",
        ]);
        let st = main.merge_subtree(root, &fresh, froot);
        assert_eq!(live_paths(&main), live_paths(&fresh));
        assert_eq!(
            main.lookup(Path::new("/r/a/keep.txt")),
            Some(keep),
            "unchanged entry keeps its id"
        );
        // removed: a/gone.txt, b/x (whole subtree counts once), file "swap" replaced by a folder.
        assert_eq!((st.added, st.removed), (5, 3), "{st:?}");
        // Merging again is a no-op.
        let st2 = main.merge_subtree(root, &fresh, froot);
        assert!(!st2.changed(), "{st2:?}");
    }

    #[test]
    fn compacted_drops_tombstones() {
        let (mut ix, _) = sample();
        ix.remove_path(Path::new("/Users/me/code"));
        let c = ix.compacted();
        assert_eq!(c.counts().deleted, 0);
        assert_eq!(c.len(), ix.counts().live);
        assert_eq!(live_paths(&c), live_paths(&ix));
        assert!(c.names.len() < ix.names.len());
    }

    #[test]
    fn case_insensitive_child() {
        let (ix, _) = sample();
        let docs = ix.lookup(Path::new("/Users/me/Documents")).unwrap();
        assert!(ix.find_child(docs, b"REPORT.PDF").is_none());
        assert!(ix.find_child_ci(docs, b"REPORT.PDF").is_some());
    }
}
