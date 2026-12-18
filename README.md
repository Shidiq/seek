# seek

Instant file-name search for macOS, inspired by voidtools Everything. Rust, terminal UI.

**Status: phase 3** — fuzzy-search TUI (ratatui + nucleo-matcher), live index (FSEvents with
event-id resume), periodic cloud rescans, `--print` mode.
The query language, sorting and shell integration follow in phase 4.

How it stays current: the snapshot stores the FSEvents event id it covers. On start,
seek loads the snapshot and asks FSEvents to replay everything after that id, so nothing
is rescanned. A subtree is rescanned only when FSEvents says it must (`MustScanSubDirs`,
dropped events, wrapped ids); everything is rebuilt when the snapshot is missing or
corrupt, the config changed, or the volume's FSEvents history was reset. Cloud roots are
also rescanned every `cloud_rescan_minutes`, because FSEvents misses remote-side changes.

```sh
cargo install --path .
seek                        # interactive search (fuzzy on file names)
seek spert                  # start with a query
seek index --rebuild        # crawl all roots, write ~/Library/Caches/seek/index.rkyv
seek index --stats          # entry count, RAM, snapshot size, skipped folders, last event ID
seek --print spert pdf      # every term must appear in the file name (smart case)
seek --print -0 report | xargs -0 ls -l
seek --print --no-update spert   # search the snapshot as saved, skip the FSEvents replay
seek watch                  # keep the index live in the foreground, log changes; Ctrl-C saves
```

Keys in the UI:

| Key | Action |
|---|---|
| `Enter` | open with the default app (`open`) and exit |
| `Ctrl-O` | reveal in Finder (`open -R`) and exit |
| `Ctrl-Y` | copy the full path (`pbcopy`) |
| `Ctrl-E` | open in `$VISUAL` / `$EDITOR` (default `hx`) |
| `Ctrl-P`, or `Space` with an empty query | Quick Look (`qlmanage -p`) |
| `Ctrl-D` | print the folder on stdout and exit (for `cd`) |
| `↑` `↓` / `Ctrl-K` `Ctrl-J` / `Tab`, `PgUp` `PgDn` | move |
| `Ctrl-U`, `Ctrl-W`, `Alt-Backspace` | clear query, delete word |
| `Esc` / `Ctrl-C` | quit |

Rows show ▸ folder, ☁ cloud placeholder (not downloaded), ↪ symlink. The UI draws on
stderr, so stdout carries only the `Ctrl-D` folder. Opening or previewing a ☁ file makes
the cloud provider download it.

Config: `~/.config/seek/config.toml` (all keys optional):

```toml
roots = ["~"]                       # add "/Applications", "/Volumes/External", …
cloud_roots = ["~/Library/CloudStorage", "~/Library/Mobile Documents/com~apple~CloudDocs"]
exclude_names = [".git", "node_modules", ".venv", "__pycache__", "target", ".Trash", ".Encrypted", ".tmp"]
exclude_paths = ["~/Library", "/System"]
cloud_rescan_minutes = 10
crawl_threads = 0                   # 0 = 2 × cores
```

Folders macOS refuses to list (EPERM) are skipped and counted; grant Full Disk Access to
your terminal (System Settings → Privacy & Security → Full Disk Access) to include them.
