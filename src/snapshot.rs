//! On-disk snapshot: the whole [`Index`] archived with rkyv, loaded through mmap.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use memmap2::Mmap;
use rkyv::rancor;

use crate::index::{ArchivedIndex, FORMAT_VERSION, Index};

pub fn default_path() -> PathBuf {
    crate::config::cache_dir().join("index.rkyv")
}

/// Write atomically: temp file in the same folder, fsync, rename.
pub fn save(index: &Index, path: &Path) -> Result<u64> {
    let bytes = rkyv::to_bytes::<rancor::Error>(index).context("serializing index")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_extension("rkyv.tmp");
    let mut f = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(bytes.len() as u64)
}

/// mmap the snapshot, validate it, and copy it into an owned, mutable [`Index`].
pub fn load(path: &Path) -> Result<Index> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    // SAFETY: the file is only written by `save`, which replaces it with an atomic
    // rename, so the mapped inode is never modified while mapped.
    let map = unsafe { Mmap::map(&file) }.context("mmap")?;
    let archived = rkyv::access::<ArchivedIndex, rancor::Error>(&map[..])
        .map_err(|e| anyhow::anyhow!("snapshot is corrupt: {e}"))?;
    if archived.version != FORMAT_VERSION {
        bail!("snapshot format {} != {}", archived.version, FORMAT_VERSION);
    }
    let index = rkyv::deserialize::<Index, rancor::Error>(archived)
        .map_err(|e| anyhow::anyhow!("snapshot decode: {e}"))?;
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Meta;

    #[test]
    fn roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let mut ix = Index::new();
        let r = ix.add_root(
            Path::new("/r"),
            &Meta {
                is_dir: true,
                ..Default::default()
            },
            false,
        );
        let a = ix.add_child(
            r,
            b"a",
            &Meta {
                is_dir: true,
                ..Default::default()
            },
        );
        ix.add_child(
            a,
            b"f.txt",
            &Meta {
                size: 9,
                dataless: true,
                ..Default::default()
            },
        );
        ix.event_id = 1234;
        ix.skipped = vec!["/r/private".into()];
        let p = dir.path().join("i.rkyv");
        save(&ix, &p).unwrap();
        let mut back = load(&p).unwrap();
        assert_eq!(back.event_id, 1234);
        assert_eq!(back.entries, ix.entries);
        assert_eq!(back.roots, ix.roots);
        assert_eq!(back.skipped, ix.skipped);
        let f = back.lookup(Path::new("/r/a/f.txt")).unwrap();
        assert!(back.entry(f).is_dataless());
        // Interning still works after load (table rebuilt lazily).
        let g = back.add_child(a, b"f.txt", &Meta::default());
        assert_eq!(back.entry(g).name, back.entry(f).name);
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bad.rkyv");
        std::fs::write(&p, b"definitely not an index").unwrap();
        assert!(load(&p).is_err());
    }
}
