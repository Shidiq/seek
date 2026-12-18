//! User configuration, read from `~/.config/seek/config.toml`.

use std::collections::HashSet;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Main roots to index. `~` expands to `$HOME`.
    pub roots: Vec<String>,
    /// Cloud-synced roots. Indexed like normal roots, but rescanned on an interval
    /// because FSEvents misses remote-side changes.
    pub cloud_roots: Vec<String>,
    /// Entry names that are skipped wherever they appear (file or folder).
    pub exclude_names: Vec<String>,
    /// Absolute paths that are skipped (with everything below them).
    pub exclude_paths: Vec<String>,
    /// Minutes between background rescans of cloud roots.
    pub cloud_rescan_minutes: u64,
    /// Crawler threads. 0 = automatic.
    pub crawl_threads: usize,
    /// Crawl backend: "bulk" (getattrlistbulk, default) or "jwalk" (readdir + lstat).
    pub crawler: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: vec!["~".into()],
            cloud_roots: vec![
                "~/Library/CloudStorage".into(),
                "~/Library/Mobile Documents/com~apple~CloudDocs".into(),
            ],
            // `.Encrypted` and `.tmp` are Google Drive for desktop internals: staging
            // files and duplicates of folders already under "My Drive".
            exclude_names: [
                ".git",
                "node_modules",
                ".venv",
                "__pycache__",
                "target",
                ".Trash",
                ".Encrypted",
                ".tmp",
            ]
            .map(String::from)
            .to_vec(),
            exclude_paths: vec!["~/Library".into(), "/System".into()],
            cloud_rescan_minutes: 10,
            crawl_threads: 0,
            crawler: "bulk".into(),
        }
    }
}

impl Config {
    pub fn default_path() -> PathBuf {
        home().join(".config/seek/config.toml")
    }

    /// Load from `path` (or the default path). A missing file gives the defaults.
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let path = path
            .map(Path::to_path_buf)
            .unwrap_or_else(Self::default_path);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn rules(&self) -> Rules {
        Rules {
            exclude_names: self.exclude_names.iter().map(OsString::from).collect(),
            exclude_paths: self.exclude_paths.iter().map(|p| expand(p)).collect(),
        }
    }

    /// Roots to crawl, in order, with nested or missing ones removed.
    /// A root that lies inside another root is kept only when an exclusion keeps the
    /// outer crawl from reaching it (e.g. `~/Library/CloudStorage` under `~`).
    pub fn resolved_roots(&self) -> Vec<RootSpec> {
        let rules = self.rules();
        let mut out: Vec<RootSpec> = Vec::new();
        let all = self
            .roots
            .iter()
            .map(|r| (r, false))
            .chain(self.cloud_roots.iter().map(|r| (r, true)));
        for (raw, cloud) in all {
            let path = expand(raw);
            if !path.is_dir() || out.iter().any(|r| r.path == path) {
                continue;
            }
            let reachable = out
                .iter()
                .any(|r| path.starts_with(&r.path) && !rules.blocks(&r.path, &path));
            if !reachable {
                out.push(RootSpec { path, cloud });
            }
        }
        out
    }

    /// Hash of everything that changes what the index contains. A snapshot built with a
    /// different hash is rebuilt.
    pub fn index_hash(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for r in self.resolved_roots() {
            r.path.hash(&mut h);
            r.cloud.hash(&mut h);
        }
        self.exclude_names.hash(&mut h);
        self.exclude_paths.hash(&mut h);
        h.finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootSpec {
    pub path: PathBuf,
    pub cloud: bool,
}

/// Exclusion rules applied while crawling.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub exclude_names: HashSet<OsString>,
    pub exclude_paths: HashSet<PathBuf>,
}

impl Rules {
    /// Is a child named `name` at `path` excluded?
    pub fn excludes(&self, name: &std::ffi::OsStr, path: &Path) -> bool {
        self.exclude_names.contains(name) || self.exclude_paths.contains(path)
    }

    /// Would a crawl starting at `from` be stopped before reaching `to`?
    pub fn blocks(&self, from: &Path, to: &Path) -> bool {
        let Ok(rel) = to.strip_prefix(from) else {
            return true;
        };
        let mut cur = from.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            if self.excludes(comp.as_os_str(), &cur) {
                return true;
            }
        }
        false
    }
}

pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// Expand a leading `~` to the home directory.
pub fn expand(p: &str) -> PathBuf {
    if p == "~" {
        home()
    } else if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else {
        PathBuf::from(p)
    }
}

pub fn cache_dir() -> PathBuf {
    home().join("Library/Caches/seek")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_blocks_cloud_root() {
        let c = Config::default();
        let r = c.rules();
        let h = home();
        assert!(r.blocks(&h, &h.join("Library/CloudStorage")));
        assert!(!r.blocks(&h, &h.join("Documents/x")));
        assert!(r.blocks(&h, &h.join("code/node_modules/x")));
    }

    #[test]
    fn parses_partial_toml() {
        let c: Config =
            toml::from_str("roots = [\"~\", \"/Applications\"]\ncloud_rescan_minutes = 5").unwrap();
        assert_eq!(c.roots.len(), 2);
        assert_eq!(c.cloud_rescan_minutes, 5);
        assert!(c.exclude_names.contains(&".git".to_string()));
    }
}
