# seek

Instant file-name search for macOS, inspired by voidtools Everything. Rust, terminal UI.

**Status: phase 2** — index tree, parallel crawler, rkyv snapshot, `--print` mode, live
updates via FSEvents with event-id resume, periodic cloud rescans.
The TUI and the query language follow in phases 3–4.

How it stays current: the snapshot stores the FSEvents event id it covers. On start,
seek loads the snapshot and asks FSEvents to replay everything after that id, so nothing
is rescanned. A subtree is rescanned only when FSEvents says it must (`MustScanSubDirs`,
dropped events, wrapped ids); everything is rebuilt when the snapshot is missing or
corrupt, the config changed, or the volume's FSEvents history was reset. Cloud roots are
also rescanned every `cloud_rescan_minutes`, because FSEvents misses remote-side changes.

```sh
cargo install --path .
seek index --rebuild        # crawl all roots, write ~/Library/Caches/seek/index.rkyv
seek index --stats          # entry count, RAM, snapshot size, skipped folders, last event ID
seek --print spert pdf      # every term must appear in the file name (smart case)
seek --print -0 report | xargs -0 ls -l
seek --print --no-update spert   # search the snapshot as saved, skip the FSEvents replay
seek watch                  # keep the index live in the foreground, log changes; Ctrl-C saves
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
