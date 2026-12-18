# seek

Instant file-name search for macOS, inspired by voidtools Everything. Rust, terminal UI.

**Status: phase 1** — index tree, parallel crawler, rkyv snapshot, `--print` mode.
Live updates (FSEvents), the TUI and the query language follow in phases 2–4.

```sh
cargo install --path .
seek index --rebuild        # crawl all roots, write ~/Library/Caches/seek/index.rkyv
seek index --stats          # entry count, RAM, snapshot size, skipped folders, last event ID
seek --print spert pdf      # every term must appear in the file name (smart case)
seek --print -0 report | xargs -0 ls -l
```

Config: `~/.config/seek/config.toml` (all keys optional):

```toml
roots = ["~"]                       # add "/Applications", "/Volumes/External", …
cloud_roots = ["~/Library/CloudStorage", "~/Library/Mobile Documents/com~apple~CloudDocs"]
exclude_names = [".git", "node_modules", ".venv", "__pycache__", "target", ".Trash"]
exclude_paths = ["~/Library", "/System"]
cloud_rescan_minutes = 10
crawl_threads = 0                   # 0 = 2 × cores
```

Folders macOS refuses to list (EPERM) are skipped and counted; grant Full Disk Access to
your terminal (System Settings → Privacy & Security → Full Disk Access) to include them.
