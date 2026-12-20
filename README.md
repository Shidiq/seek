# seek

Instant file-name search for macOS, in the terminal. Inspired by voidtools Everything,
with an fzf-like UI: type a few letters, see matches from your whole home folder
(cloud folders included) as you type, open or reveal the one you want.

- Keeps a compact index of every file name (about 36 bytes per entry) and stays current
  through FSEvents, so it never rescans on startup.
- Fuzzy matching on file names, plus Everything-style filters: `ext:`, `path:`, `dm:`,
  `size:`, `folder:`, `file:`, `cloud:`.
- Cloud-synced folders (iCloud Drive, Google Drive, Dropbox, OneDrive under
  `~/Library/CloudStorage`) are indexed without downloading anything; files that are
  only in the cloud show a ☁.

## Install

```sh
cargo install --path .
seek index --rebuild     # first full index (a few seconds); later starts load the snapshot
seek                     # search
```

Then add the `s` shell function (below) and, optionally, a Ghostty hotkey and the
background daemon (below).

### Full Disk Access

macOS hides some folders from terminal apps (Photos library, Mail, Safari data,
other apps' containers). seek skips them, counts them and says so in the status bar:
`N folders skipped — grant Full Disk Access to Ghostty`. `seek index --stats` lists them.

To include them: **System Settings → Privacy & Security → Full Disk Access → +**, add
Ghostty (or your terminal), quit and reopen it, then run `seek index --rebuild`.

Full Disk Access applies to every program you run in that terminal, not only seek.
Without it, macOS may still ask once per protected folder (Desktop, Documents,
Downloads) the first time seek reads it.

## Using it

```sh
seek                       # interactive
seek spert                 # start with a query
s                          # same, via the shell function: Ctrl-D cds into the folder
seek --print ext:pdf spert # print matches (best first) for scripts and pipes
seek --print -0 dm:today | xargs -0 ls -l
seek --print --sort size -n 10 'size:>1gb'
```

On the command line, quote queries that contain `>`, `<`, `$`, `!` or `*`: fish and zsh
read `size:>1gb` as a redirection to a file named `1gb`, and `.tex$` as a variable.
Inside the UI, type them as they are.

### Keys

| Key | Action |
|---|---|
| `Enter` | open with the default app (`open`) and exit |
| `Ctrl-O` | reveal in Finder (`open -R`) and exit |
| `Ctrl-Y` | copy the full path (`pbcopy`) |
| `Ctrl-E` | open in `$VISUAL` / `$EDITOR` (default `hx`) and exit |
| `Ctrl-P`, or `Space` while the query is empty | Quick Look (`qlmanage -p`) |
| `Ctrl-D` | print the folder on stdout and exit (for `cd`) |
| `Ctrl-S` | sort: best match → newest → largest → name |
| `↑` `↓`, `Ctrl-K` `Ctrl-J`, `Tab`, `PgUp` `PgDn` | move |
| `Ctrl-U` clear · `Ctrl-W` / `Alt-Backspace` delete word · `Ctrl-A` / `End` | edit |
| `Esc` / `Ctrl-C` | quit |

Rows show `▸` folder, `☁` cloud placeholder, `↪` symlink, then the name with matched
letters highlighted, its folder (dimmed, `~` for home, `iCloud:` and `GoogleDrive:`
for cloud roots), size and modification date. Opening or previewing a ☁ file makes
the cloud provider download it.

### Query syntax

Words are matched fuzzily against file names (`spt` finds `spert.pdf`), all of them
must match, and lowercase ignores case. Filters can be mixed in anywhere:

| Query | Meaning |
|---|---|
| `spert report` | name matches both, fuzzily |
| `'spert` | exact substring |
| `^draft` / `.tex$` | name starts / ends with |
| `!backup` | name does not match |
| `ext:pdf` · `ext:py;ipynb` | extension (files) |
| `path:spert` · `path:review/fig` | full path contains (uppercase = case-sensitive) |
| `folder:` · `file:` | only folders / only files (`folder:spert` = `folder: spert`) |
| `dm:today` · `dm:yesterday` | modified today / yesterday |
| `dm:30min` · `dm:12h` · `dm:7d` · `dm:2w` · `dm:3m` · `dm:1y` | modified within (m = months) |
| `dm:2024` · `dm:2024-05` · `dm:2024-05-13` | modified in that year / month / day |
| `size:>100mb` · `size:<=2k` · `size:1mb..1gb` · `size:10mb` | size (bare value = at least) |
| `cloud:` | only cloud placeholders (not downloaded) |
| `!ext:png` · `!path:archive` | any filter can be negated |

Units: `b`, `kb`/`k`, `mb`/`m`, `gb`/`g`, `tb` (powers of 1024). A filter that can't be
parsed is shown in red in the status bar and ignored.

## Shell integration (fish)

```sh
seek shell fish > ~/.config/fish/functions/s.fish
```

`s [query]` opens seek; `Ctrl-D` puts you in the selected file's folder (or the selected
folder). `Enter`, `Ctrl-O` and `Ctrl-E` work as in plain `seek`. The function is in
[shell/s.fish](shell/s.fish).

To open it with a key as well, add to `~/.config/fish/config.fish`:

```fish
bind \cf 's; commandline -f repaint'
```

## Ghostty quick terminal

Ghostty's quick terminal drops down from the top of the screen on a global hotkey, which
makes seek feel like Spotlight. In `~/.config/ghostty/config`:

```
keybind = global:cmd+shift+space=toggle_quick_terminal
quick-terminal-position = top
quick-terminal-autohide = true
```

Global hotkeys need Accessibility permission for Ghostty: if `⌘⇧Space` does nothing,
enable Ghostty in System Settings → Privacy & Security → Accessibility. Reload the
config, press `⌘⇧Space`, type `s` (or press `Ctrl-F` with the binding above).

## Configuration

`~/.config/seek/config.toml`; every key is optional:

```toml
# Folders to index. "~" is your home folder. Add "/Applications" or "/Volumes/External".
roots = ["~"]

# Cloud-synced folders: indexed like roots, but also rescanned every
# cloud_rescan_minutes, because FSEvents does not see changes made on the server side.
cloud_roots = ["~/Library/CloudStorage", "~/Library/Mobile Documents/com~apple~CloudDocs"]
cloud_rescan_minutes = 10     # 0 turns rescans off

# Names skipped wherever they appear (files or folders). .Encrypted and .tmp are
# Google Drive for desktop internals (staging files, duplicates of My Drive).
exclude_names = [".git", "node_modules", ".venv", "__pycache__", "target", ".Trash", ".Encrypted", ".tmp"]

# Paths skipped with everything below them. ~/Library is skipped, but the cloud roots
# inside it are indexed because they are listed above.
exclude_paths = ["~/Library", "/System"]

crawler = "bulk"              # "bulk" (getattrlistbulk) or "jwalk" (readdir + lstat)
crawl_threads = 0             # 0 = automatic (bulk: performance cores; jwalk: 2 × cores)
```

Changing `roots`, `cloud_roots` or the exclusions rebuilds the index on the next start.
iCloud app folders next to `com~apple~CloudDocs` (e.g. `iCloud~md~obsidian`) are not
indexed unless you add `"~/Library/Mobile Documents"` to `cloud_roots`.

## Background daemon (optional)

Without a daemon, every `seek` loads the snapshot (~10–25 ms at 590k entries) and
replays the FSEvents changes since it was saved. The daemon keeps the index in memory
and up to date all the time; `seek`, `seek --print` and `seek index --rebuild` use it
automatically when it runs, and fall back to working alone when it does not.

```sh
seek daemon install     # LaunchAgent: start now and at every login, restart if it crashes
seek daemon status      # running?, memory, entries, skipped folders, activity
seek daemon stop        # save and exit (stays stopped until the next login)
seek daemon uninstall   # stop it and remove the LaunchAgent
seek daemon             # run it in the foreground instead (Ctrl-C saves and exits)
```

- The LaunchAgent is `~/Library/LaunchAgents/local.seek.daemon.plist`; it runs the
  `seek` binary you installed it with (run `seek daemon install` again after moving or
  updating it). Its log is `~/Library/Logs/seek.log`.
- It listens on `~/Library/Caches/seek/daemon.sock` (owner-only, `0600`).
  `SEEK_SOCKET` overrides the path; `--no-daemon` or `SEEK_NO_DAEMON=1` searches in
  the calling process instead.
- **Full Disk Access.** Started by launchd, the daemon is not a child of your
  terminal, so the terminal's Full Disk Access does not cover it: add the `seek`
  binary itself (`seek daemon status` prints its path), then `seek index --rebuild`.
  A rebuilt binary may need to be added again.
- A `seek` with a different config (`--config`) does not use a daemon that indexes
  another one; it says so and searches alone.

## Menu-bar app (Spotlight style)

`gui/` is a small native app (Swift, AppKit) that searches through the daemon: a
hotkey opens a floating search panel, and the results come from the same index and
query language as the terminal UI. It needs the daemon (`seek daemon install`); it
reads no files itself, so it needs no Full Disk Access.

```sh
gui/bundle.sh             # builds gui/build/Seek.app (Xcode command line tools are enough)
gui/bundle.sh --install   # also copies it to /Applications and starts it
```

| Key | Action |
|-----|--------|
| `Hyper+Space` (⌘⌃⌥⇧Space) | Show / hide the panel |
| `↑` `↓`, `PgUp` `PgDn` | Move the selection |
| `↵` / `⌘O` | Open |
| `⌘↵` | Reveal in Finder |
| `⌘Y` | Quick Look |
| `⌘C` | Copy the selected files (paste into Finder) and their paths (paste as text) |
| `⇥` / `⇧⇥`, `⌘1`–`⌘4` | Sort: relevance, date modified, size, name |
| `Esc` | Clear the query, then close |

Rows can be dragged into other apps. The menu-bar icon shows how many items are
indexed and has *Open at Login* (works once the app is in /Applications).

Change the hotkey (modifiers `cmd`, `opt`, `ctrl`, `shift`, or `hyper` for all four,
plus a letter, digit or `space`), then quit and reopen Seek:

```sh
defaults write local.seek.app hotkey "opt+space"
```

`Seek.app/Contents/MacOS/Seek --selftest QUERY` runs one search through the daemon
and prints it, to check the protocol without the UI.

## Commands

```sh
seek index --rebuild   # crawl everything again and save a new snapshot
seek index --stats     # entries, RAM, snapshot size, skipped folders, last FSEvents id
seek watch             # keep the index live in the foreground and log changes (Ctrl-C saves)
seek --print --no-update QUERY   # search the snapshot as saved, without replaying changes
```

The snapshot lives in `~/Library/Caches/seek/index.rkyv`. Deleting it forces a rebuild.

## How it works

- **Index.** One 32-byte record per file or folder (parent, first child, next sibling,
  name id, size, mtime, flags) and one de-duplicated buffer of names. Full paths are
  rebuilt on demand.
- **Crawl.** `getattrlistbulk(2)` on worker threads: each call returns a batch of
  entries with name, type, mtime, flags and size, so there is no `lstat` per file. Only
  folders are opened, never files. Placeholders are recognised by the `SF_DATALESS`
  flag. Folders that return `EPERM` are skipped and counted. `crawler = "jwalk"`
  switches to a readdir + `lstat` walk, which gives the same index more slowly.
- **Snapshot.** The index is saved with rkyv and loaded through mmap, together with the
  FSEvents event id it covers.
- **Live updates.** On start, FSEvents replays every change after the saved event id
  (`sinceWhen`), so nothing is rescanned. Each changed path is re-checked with `lstat`.
  New or moved folders are crawled. A subtree is rescanned only when FSEvents reports
  dropped events (`MustScanSubDirs`, `UserDropped`, `KernelDropped`) or wrapped ids.
  Everything is rebuilt when the snapshot is missing or corrupt, the config changed, or
  the volume's FSEvents history was reset.
- **Search.** Scoring is nucleo-matcher's (the matcher Helix uses), run in parallel
  straight over the name buffer. Only the rows on screen are sorted. Typing more
  letters re-checks only the previous matches. Filters run before scoring.
- **Daemon.** Length-prefixed JSON over a Unix socket. The UI asks for one window of
  rows (query, sort, offset, count) and gets them ready to draw; each client gets its
  own search thread and refinement state over the shared index, and the daemon pushes
  a fresh window when the index changes under it. `--print` streams the paths.
  `index --rebuild` crawls a new index while the old one keeps answering, swaps it in
  and replays the FSEvents changes made during the crawl.
- The UI draws on stderr, so stdout carries only the `Ctrl-D` folder.

## Performance

MacBook Pro M5 (10 cores), APFS, measured with the release build.

| | Result |
|---|---|
| First index of `$HOME` (590k entries) | 0.9 s (`fd . ~`: 1.5 s; `fd -HI` over the same folders, names only: 0.55 s) |
| Start to first result (load snapshot, replay FSEvents, search) | ~16 ms |
| Keystroke to rendered results, real terminal, p95 | 14 ms at 590k entries · 24 ms at 1.69M |
| New file visible in the index | ~100 ms after it is written |
| Idle CPU (UI open, `seek watch` or the daemon) | 0% |
| Memory with the UI open | 45–66 MB at 590k entries · ~165 MB at 1.69M |
| With the daemon: `seek --print -n 1` (whole process) | 11 ms (alone: 29 ms) at 1.64M entries |
| With the daemon: keystroke p95 (headless bench) | 14.6 ms (in-process: 14.7 ms) at 1.64M |
| With the daemon: memory | daemon 30–100 MB at 590k (a rebuild leaves its crawl buffers cached) · 170–190 MB at 1.64M; each `seek` ~6 MB |
| Snapshot size | ~40 bytes per entry (23 MB for 590k) |

`fd` reads only names; seek also gets size, date and the cloud flag for every entry.
The readdir + `lstat` crawler (`crawler = "jwalk"`) takes 1.7–1.9 s for the same index.

`seek bench [--daemon] QUERY…` (hidden) replays typing headlessly and prints latency
percentiles;
`SEEK_TRACE=1 seek` prints the real keystroke-to-render latencies on exit.

## Development

```sh
cargo test                    # unit + integration tests (includes live FSEvents tests)
cargo clippy --all-targets -- -D warnings
```

## License

MIT. See [LICENSE](LICENSE).
