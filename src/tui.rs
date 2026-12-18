//! Interactive UI: ratatui on stderr (stdout stays free for `Ctrl-D`). Rows come from a
//! [`Source`]: the daemon over its socket, or an in-process index searched on its own
//! thread and pool. The UI thread only handles keys, picks up finished pages and renders.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::{self, Event as CEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use nucleo_matcher::pattern::Pattern;
use nucleo_matcher::{Matcher, Utf32Str};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config::Config;
use crate::crawl::{self, build_shared};
use crate::fuzzy::{self, Sort};
use crate::index::{Index, flag};
use crate::source::{LocalSource, Page, PageReq, Row, Source};
use crate::view;
use crate::watch::{self, Engine, Options, Shared};

/// What to do after the UI is torn down.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit {
    Quit,
    Open(PathBuf),
    Reveal(PathBuf),
    Edit(PathBuf),
    /// Print this folder on stdout (for `cd`).
    Cd(PathBuf),
}

enum Ev {
    Key(KeyEvent),
    Redraw,
    Wake,
}

pub struct App {
    source: Box<dyn Source>,
    /// Newest page shown.
    pub page: Page,
    /// Last window asked of the source.
    asked: Option<PageReq>,
    sort: Sort,
    /// For highlighting matched characters of visible rows: the fuzzy pattern of
    /// `page.query`.
    matcher: Matcher,
    pattern: (String, Pattern),
    char_buf: Vec<char>,
    query: String,
    /// Cursor position in chars.
    cursor: usize,
    /// Position in the result list of the selected row.
    selected: u32,
    /// Position of the first row asked for.
    offset: u32,
    list_height: u32,
    message: Option<(String, Instant, bool)>,
    preview: Option<Child>,
    home: String,
    now: i64,
}

impl App {
    pub fn new(source: Box<dyn Source>) -> App {
        App {
            source,
            page: Page::default(),
            asked: None,
            sort: Sort::Score,
            matcher: Matcher::new(fuzzy::matcher_config()),
            pattern: (String::new(), fuzzy::parse("")),
            char_buf: Vec::new(),
            query: String::new(),
            cursor: 0,
            selected: 0,
            offset: 0,
            list_height: 20,
            message: None,
            preview: None,
            home: crate::config::home().to_string_lossy().into_owned(),
            now: crate::now_unix() as i64,
        }
    }

    pub fn source_kind(&self) -> &'static str {
        self.source.kind()
    }

    pub fn set_query(&mut self, q: &str) {
        self.query = q.to_string();
        self.cursor = self.query.chars().count();
        self.query_changed();
    }

    fn query_changed(&mut self) {
        self.selected = 0;
        self.offset = 0;
        self.sync();
    }

    /// Ask the source for the window the UI shows now, unless it already has.
    pub fn sync(&mut self) {
        let req = PageReq {
            query: self.query.clone(),
            sort: self.sort,
            offset: self.offset,
            count: self.list_height.max(1),
        };
        if self.asked.as_ref() != Some(&req) {
            self.asked = Some(req.clone());
            self.source.request(req);
        }
    }

    /// Take a finished page. True when the shown rows changed.
    pub fn poll(&mut self) -> bool {
        self.source.maintain();
        match self.source.poll() {
            Some(p) => {
                self.show(p);
                true
            }
            None => false,
        }
    }

    fn show(&mut self, page: Page) {
        let current = page.query == self.query && page.sort == self.sort;
        self.page = page;
        if current {
            self.normalize();
        }
    }

    /// Put the selection on a row that exists, after deletions or a shrinking list.
    fn normalize(&mut self) {
        let matched = self.page.matched.min(u32::MAX as u64) as u32;
        if matched == 0 {
            self.selected = 0;
            self.offset = 0;
            self.sync();
            return;
        }
        if self.page.rows.is_empty() {
            // Scrolled past the end (the list shrank): show its tail.
            if self.offset > 0 {
                self.offset = matched.saturating_sub(self.list_height.max(1));
                self.selected = self.selected.min(matched - 1);
                self.sync();
            }
            return;
        }
        let rows = &self.page.rows;
        if !rows.iter().any(|r| r.pos == self.selected) {
            self.selected = rows
                .iter()
                .find(|r| r.pos >= self.selected)
                .unwrap_or(rows.last().expect("rows"))
                .pos;
        }
    }

    /// A newer request than the page shown is still being answered.
    pub fn matching(&self) -> bool {
        self.source.pending()
    }

    /// Wait (tests, bench) until the newest request is answered and shown.
    pub fn settle(&mut self, timeout: Duration) -> bool {
        self.sync();
        match self.source.settle(timeout) {
            Some(p) => {
                self.show(p);
                true
            }
            None => !self.source.pending(),
        }
    }

    fn byte_at(&self, char_pos: usize) -> usize {
        self.query
            .char_indices()
            .nth(char_pos)
            .map_or(self.query.len(), |(b, _)| b)
    }

    pub fn insert(&mut self, c: char) {
        let b = self.byte_at(self.cursor);
        self.query.insert(b, c);
        self.cursor += 1;
        self.query_changed();
    }

    fn delete_back(&mut self, words: bool) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_at(self.cursor);
        let mut start_char = self.cursor - 1;
        if words {
            let chars: Vec<char> = self.query.chars().collect();
            while start_char > 0 && chars[start_char].is_whitespace() {
                start_char -= 1;
            }
            while start_char > 0 && !chars[start_char - 1].is_whitespace() {
                start_char -= 1;
            }
        }
        let start = self.byte_at(start_char);
        self.query.replace_range(start..end, "");
        self.cursor = start_char;
        self.query_changed();
    }

    fn flash(&mut self, msg: impl Into<String>, error: bool) {
        self.message = Some((msg.into(), Instant::now(), error));
    }

    /// The selected row, when the page shown answers the current query.
    fn selected_row(&self) -> Option<&Row> {
        if self.page.query != self.query {
            return None;
        }
        self.page.rows.iter().find(|r| r.pos == self.selected)
    }

    fn move_by(&mut self, delta: i64) {
        let matched = self.page.matched.min(u32::MAX as u64) as i64;
        if matched == 0 {
            return;
        }
        let rows = &self.page.rows;
        let at = rows.iter().position(|r| r.pos == self.selected);
        // Within the page, step over rows (deleted entries leave gaps in positions).
        let target = match at {
            Some(i) => {
                let t = i as i64 + delta;
                if (0..rows.len() as i64).contains(&t) {
                    Some(rows[t as usize].pos)
                } else {
                    None
                }
            }
            None => None,
        };
        self.selected =
            target.unwrap_or_else(|| (self.selected as i64 + delta).clamp(0, matched - 1) as u32);
        let h = self.list_height.max(1);
        let visible = rows.iter().take(h as usize).any(|r| r.pos == self.selected);
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if !visible && self.selected >= self.offset + h {
            self.offset = self.selected + 1 - h;
        }
        self.sync();
    }

    /// Handle a key. `Some(exit)` ends the UI.
    pub fn on_key(&mut self, k: KeyEvent) -> Option<Exit> {
        if k.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match (k.code, ctrl) {
            (KeyCode::Esc, _) | (KeyCode::Char('c'), true) => return Some(Exit::Quit),
            (KeyCode::Enter, _) => return self.selected_row().map(|r| Exit::Open(r.path())),
            (KeyCode::Char('o'), true) => {
                return self.selected_row().map(|r| Exit::Reveal(r.path()));
            }
            (KeyCode::Char('e'), true) => {
                return self.selected_row().map(|r| Exit::Edit(r.path()));
            }
            (KeyCode::Char('d'), true) => {
                return self.selected_row().map(|r| {
                    Exit::Cd(if r.flags & flag::DIR != 0 {
                        r.path()
                    } else {
                        PathBuf::from(&r.folder)
                    })
                });
            }
            (KeyCode::Char('y'), true) => self.copy_selected(),
            (KeyCode::Char('s'), true) => {
                self.sort = self.sort.next();
                self.query_changed();
            }
            (KeyCode::Char('p'), true) => self.quick_look(),
            (KeyCode::Char(' '), false) if self.query.is_empty() => self.quick_look(),
            (KeyCode::Up, _) | (KeyCode::Char('k'), true) | (KeyCode::BackTab, _) => {
                self.move_by(-1)
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), true) | (KeyCode::Tab, _) => self.move_by(1),
            (KeyCode::PageUp, _) => self.move_by(-(self.list_height.max(2) as i64 - 1)),
            (KeyCode::PageDown, _) => self.move_by(self.list_height.max(2) as i64 - 1),
            (KeyCode::Left, _) => self.cursor = self.cursor.saturating_sub(1),
            (KeyCode::Right, _) => self.cursor = (self.cursor + 1).min(self.query.chars().count()),
            (KeyCode::Home, _) | (KeyCode::Char('a'), true) => self.cursor = 0,
            (KeyCode::End, _) => self.cursor = self.query.chars().count(),
            (KeyCode::Backspace, _) if alt => self.delete_back(true),
            (KeyCode::Char('w'), true) => self.delete_back(true),
            (KeyCode::Backspace, _) | (KeyCode::Char('h'), true) => self.delete_back(false),
            (KeyCode::Char('u'), true) => {
                self.query.clear();
                self.cursor = 0;
                self.query_changed();
            }
            (KeyCode::Char(c), false) => self.insert(c),
            _ => {}
        }
        None
    }

    fn copy_selected(&mut self) {
        let Some(path) = self.selected_row().map(Row::path) else {
            return;
        };
        let res = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                c.stdin
                    .take()
                    .expect("piped")
                    .write_all(path.to_string_lossy().as_bytes())?;
                c.wait()
            });
        match res {
            Ok(s) if s.success() => self.flash(format!("Copied {}", path.display()), false),
            Ok(s) => self.flash(format!("pbcopy failed: {s}"), true),
            Err(e) => self.flash(format!("pbcopy: {e}"), true),
        }
    }

    fn quick_look(&mut self) {
        let Some((path, cloud)) = self
            .selected_row()
            .map(|r| (r.path(), r.flags & flag::DATALESS != 0))
        else {
            return;
        };
        if let Some(mut c) = self.preview.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        match Command::new("qlmanage")
            .arg("-p")
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => {
                self.preview = Some(c);
                if cloud {
                    self.flash("Quick Look downloads this cloud file", false);
                }
            }
            Err(e) => self.flash(format!("qlmanage: {e}"), true),
        }
    }

    pub fn close_preview(&mut self) {
        if let Some(mut c) = self.preview.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        let [top, list, bottom] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(area);
        self.list_height = list.height as u32;
        self.now = crate::now_unix() as i64;

        if self.pattern.0 != self.page.query {
            let q = crate::query::parse(&self.page.query, self.now);
            self.pattern = (self.page.query.clone(), fuzzy::parse(&q.fuzzy));
        }
        let page = &self.page;
        let matched = page.matched;
        let total = page.total;

        // Prompt and counter.
        let counter = if self.sort == Sort::Score {
            format!(" {}/{} ", group(matched), group(total))
        } else {
            format!(
                " {}/{} · {} ",
                group(matched),
                group(total),
                self.sort.label()
            )
        };
        let prompt = Line::from(vec![
            Span::styled(
                "❯ ",
                Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            Span::raw(self.query.clone()),
        ]);
        f.render_widget(Paragraph::new(prompt), top);
        let cw = counter.width() as u16;
        if top.width > cw + 10 {
            let r = Rect {
                x: top.x + top.width - cw,
                width: cw,
                ..top
            };
            f.render_widget(
                Paragraph::new(Span::styled(counter, Style::new().fg(Color::DarkGray))),
                r,
            );
        }
        let before: String = self.query.chars().take(self.cursor).collect();
        f.set_cursor_position(Position {
            x: top.x + 2 + before.width() as u16,
            y: top.y,
        });

        // Rows.
        let mut indices = Vec::new();
        for (i, row) in page.rows.iter().take(list.height as usize).enumerate() {
            indices.clear();
            self.pattern.1.indices(
                Utf32Str::new(&row.name, &mut self.char_buf),
                &mut self.matcher,
                &mut indices,
            );
            indices.sort_unstable();
            indices.dedup();
            let parent = view::folder(&row.folder, &self.home);
            let is_dir = row.flags & flag::DIR != 0;
            let line = row_line(&RowSpec {
                width: list.width as usize,
                name: &row.name,
                highlights: &indices,
                parent: &parent,
                is_dir,
                dataless: row.flags & flag::DATALESS != 0,
                symlink: row.flags & flag::SYMLINK != 0,
                size: view::size(row.size, is_dir),
                date: view::date(row.mtime, self.now),
                selected: row.pos == self.selected,
            });
            let r = Rect {
                y: list.y + i as u16,
                height: 1,
                ..list
            };
            f.render_widget(Paragraph::new(line), r);
        }

        // Status bar.
        let mut left: Vec<Span> = Vec::new();
        if let Some((m, at, err)) = &self.message
            && at.elapsed() < Duration::from_secs(4)
        {
            left.push(Span::styled(
                m.clone(),
                Style::new().fg(if *err { Color::Red } else { Color::Green }),
            ));
        }
        if left.is_empty()
            && let Some(p) = self.source.problem()
        {
            left.push(Span::styled(p, Style::new().fg(Color::Red)));
        }
        if left.is_empty() && !page.errors.is_empty() {
            left.push(Span::styled(
                page.errors.join("; "),
                Style::new().fg(Color::Red),
            ));
        }
        if left.is_empty() {
            if page.building {
                left.push(Span::styled(
                    format!("indexing… {} entries", group(total)),
                    Style::new().fg(Color::Yellow),
                ));
            } else if page.skipped > 0 {
                let who = if self.source.kind() == "daemon" {
                    "the seek binary (daemon)"
                } else {
                    "Ghostty"
                };
                left.push(Span::styled(
                    format!(
                        "{} folders skipped — grant Full Disk Access to {who}",
                        page.skipped
                    ),
                    Style::new().fg(Color::Yellow),
                ));
            }
        }
        f.render_widget(Paragraph::new(Line::from(left)), bottom);
        let hints = " ⏎ open  ^O reveal  ^Y copy  ^E edit  ^P look  ^D cd  ^S sort  esc ";
        let hw = hints.width() as u16;
        if bottom.width > hw + 50 {
            let r = Rect {
                x: bottom.x + bottom.width - hw,
                width: hw,
                ..bottom
            };
            f.render_widget(
                Paragraph::new(Span::styled(hints, Style::new().fg(Color::DarkGray))),
                r,
            );
        }
    }
}

struct RowSpec<'a> {
    width: usize,
    name: &'a str,
    highlights: &'a [u32],
    parent: &'a str,
    is_dir: bool,
    dataless: bool,
    symlink: bool,
    size: String,
    date: String,
    selected: bool,
}

fn row_line(r: &RowSpec) -> Line<'static> {
    let base = if r.selected {
        Style::new().bg(Color::Rgb(45, 50, 62))
    } else {
        Style::new()
    };
    let marker = if r.dataless {
        "☁ "
    } else if r.symlink {
        "↪ "
    } else if r.is_dir {
        "▸ "
    } else {
        "  "
    };
    let right = if r.width >= 70 {
        format!(" {:>7}  {:>10}", r.size, r.date)
    } else {
        String::new()
    };
    let left_w = r.width.saturating_sub(right.width() + 2);

    let mut spans = vec![Span::styled(
        marker,
        base.fg(if r.dataless {
            Color::LightBlue
        } else {
            Color::DarkGray
        }),
    )];
    let name_style = if r.is_dir {
        base.fg(Color::Blue).add_modifier(Modifier::BOLD)
    } else {
        base
    };
    let hl = base.fg(Color::Yellow).add_modifier(Modifier::BOLD);
    let mut used = 0;
    let mut chunk = String::new();
    let mut chunk_hl = false;
    for (ci, c) in r.name.chars().enumerate() {
        let cw = c.width().unwrap_or(0);
        if used + cw > left_w.saturating_sub(1) && used + cw > left_w {
            break;
        }
        let is_hl = r.highlights.binary_search(&(ci as u32)).is_ok();
        if is_hl != chunk_hl && !chunk.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut chunk),
                if chunk_hl { hl } else { name_style },
            ));
        }
        chunk_hl = is_hl;
        chunk.push(c);
        used += cw;
    }
    if !chunk.is_empty() {
        spans.push(Span::styled(chunk, if chunk_hl { hl } else { name_style }));
    }
    let room = left_w.saturating_sub(used + 2);
    if room >= 4 && !r.parent.is_empty() {
        let p = view::truncate_left(r.parent, room);
        used += 2 + p.width();
        spans.push(Span::styled(format!("  {p}"), base.fg(Color::DarkGray)));
    }
    let pad = left_w.saturating_sub(used);
    spans.push(Span::styled(" ".repeat(pad), base));
    spans.push(Span::styled(right, base.fg(Color::DarkGray)));
    Line::from(spans)
}

fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Restores the terminal even when the UI panics or returns early.
struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = crossterm::execute!(io::stderr(), LeaveAlternateScreen, crossterm::cursor::Show);
    }
}

/// Load the snapshot and watch it, or crawl in the background and stream the results
/// into the UI as they are found (first run, or an unusable snapshot).
fn local_source(
    config: &Config,
    snap: &Path,
    engine: &Arc<Mutex<Option<Engine>>>,
    notify: Arc<dyn Fn() + Send + Sync>,
) -> Result<LocalSource> {
    let building = Arc::new(AtomicBool::new(false));
    let opts = Options::from_config(config, Some(snap.to_path_buf()));
    let shared = match watch::load_valid(config, snap) {
        Ok(index) => {
            let shared = Arc::new(Shared::new(index));
            *engine.lock().expect("engine lock") =
                Some(Engine::start_shared(config, Arc::clone(&shared), opts)?);
            shared
        }
        Err(_) => {
            let shared = Arc::new(Shared::new(Index::new()));
            building.store(true, Ordering::Relaxed);
            let (cfg, sh, eng, b, snap) = (
                config.clone(),
                Arc::clone(&shared),
                Arc::clone(engine),
                Arc::clone(&building),
                snap.to_path_buf(),
            );
            std::thread::Builder::new()
                .name("seek-build".into())
                .spawn(move || {
                    let crawler = crawl::make(&cfg, None);
                    build_shared(&cfg, crawler.as_ref(), &sh.index, |_| {});
                    let _ = crate::snapshot::save(&sh.index.read().expect("index lock"), &snap);
                    if let Ok(e) = Engine::start_shared(&cfg, sh, opts) {
                        *eng.lock().expect("engine lock") = Some(e);
                    }
                    b.store(false, Ordering::Relaxed);
                })?;
            shared
        }
    };
    Ok(LocalSource::new(shared, notify, building))
}

pub struct Session {
    pub exit: Exit,
    pub engine: Arc<Mutex<Option<Engine>>>,
    /// Keystroke-to-render latencies (ms) when tracing.
    pub latencies: Vec<f64>,
}

/// Run the interactive UI until the user picks an action or quits. With `daemon`, rows
/// come from it; otherwise the index is loaded (or built) and watched in-process.
pub fn run(
    config: &Config,
    snap: &Path,
    initial_query: &str,
    daemon: Option<crate::ipc::Client>,
) -> Result<Session> {
    let engine: Arc<Mutex<Option<Engine>>> = Arc::new(Mutex::new(None));
    let (tx, rx) = mpsc::channel::<Ev>();
    let pending = Arc::new(AtomicBool::new(false));
    let notify: Arc<dyn Fn() + Send + Sync> = {
        let (tx, pending) = (Mutex::new(tx.clone()), Arc::clone(&pending));
        Arc::new(move || {
            if !pending.swap(true, Ordering::AcqRel) {
                let _ = tx.lock().expect("notify lock").send(Ev::Wake);
            }
        })
    };
    let source: Box<dyn Source> = match daemon {
        Some(client) => Box::new(client.into_source(Arc::clone(&notify))?),
        None => Box::new(local_source(config, snap, &engine, Arc::clone(&notify))?),
    };
    let mut app = App::new(source);
    app.set_query(initial_query);

    terminal::enable_raw_mode().context("raw mode")?;
    let _guard = TermGuard;
    crossterm::execute!(io::stderr(), EnterAlternateScreen)?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stderr()))?;

    let stop_input = Arc::new(AtomicBool::new(false));
    let input = {
        let (tx, stop) = (tx.clone(), Arc::clone(&stop_input));
        std::thread::Builder::new()
            .name("seek-input".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(true) = event::poll(Duration::from_millis(50)) {
                        match event::read() {
                            Ok(CEvent::Key(k)) => {
                                let _ = tx.send(Ev::Key(k));
                            }
                            Ok(CEvent::Resize(..)) => {
                                let _ = tx.send(Ev::Redraw);
                            }
                            _ => {}
                        }
                    }
                }
            })?
    };

    let trace = std::env::var_os("SEEK_TRACE").is_some();
    let mut latencies = Vec::new();
    let mut key_at: Option<Instant> = None;
    // (matcher ms, draw ms) spent on the pending keystroke.
    let mut spent = (0.0f64, 0.0f64);
    let mut breakdown = Vec::new();
    let mut busy = true;
    let mut dirty = true;
    let exit = 'ui: loop {
        // Finished searches send a wake-up, so waiting here costs no latency.
        let wait = if busy {
            Duration::from_millis(16)
        } else {
            Duration::from_millis(500)
        };
        let first = match rx.recv_timeout(wait) {
            Ok(ev) => Some(ev),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break Exit::Quit,
        };
        // Apply every queued event before rendering, so fast typing renders once.
        for ev in first
            .into_iter()
            .chain(std::iter::from_fn(|| rx.try_recv().ok()))
        {
            dirty = true;
            match ev {
                Ev::Key(k) => {
                    key_at.get_or_insert_with(Instant::now);
                    if let Some(exit) = app.on_key(k) {
                        break 'ui exit;
                    }
                }
                Ev::Wake => pending.store(false, Ordering::Release),
                Ev::Redraw => {}
            }
        }
        let t_poll = Instant::now();
        let changed = app.poll();
        let t_draw = Instant::now();
        if dirty || changed || app.page.building {
            draw(&mut term, &mut app)?;
            dirty = false;
            // The draw may have learned a new list height: fetch that window.
            app.sync();
            if app.poll() {
                draw(&mut term, &mut app)?;
            }
        }
        let matching = app.matching();
        if key_at.is_some() {
            spent.0 += (t_draw - t_poll).as_secs_f64() * 1e3;
            spent.1 += t_draw.elapsed().as_secs_f64() * 1e3;
        }
        if let Some(t) = key_at
            && !matching
        {
            if trace {
                latencies.push(t.elapsed().as_secs_f64() * 1e3);
                breakdown.push(spent);
            }
            spent = (0.0, 0.0);
            key_at = None;
        }
        busy = matching || key_at.is_some() || app.page.building || app.message.is_some();
        if app
            .message
            .as_ref()
            .is_some_and(|(_, at, _)| at.elapsed() > Duration::from_secs(5))
        {
            app.message = None;
        }
    };

    stop_input.store(true, Ordering::Relaxed);
    let _ = input.join();
    app.close_preview();
    drop(term);
    drop(_guard);
    if std::env::var("SEEK_TRACE").is_ok_and(|v| v == "v") {
        let b: Vec<String> = breakdown
            .iter()
            .map(|(m, d)| format!("{m:.0}+{d:.0}"))
            .collect();
        eprintln!("seek: poll+draw ms: {}", b.join(" "));
    }
    Ok(Session {
        exit,
        engine,
        latencies,
    })
}

fn draw<B: Backend>(term: &mut Terminal<B>, app: &mut App) -> Result<()>
where
    B::Error: Send + Sync + 'static,
{
    term.draw(|f| app.draw(f))?;
    Ok(())
}

/// Carry out the action chosen in the UI (terminal already restored).
pub fn perform(exit: &Exit) -> Result<()> {
    match exit {
        Exit::Quit => Ok(()),
        Exit::Open(p) => run_quiet(Command::new("open").arg(p)),
        Exit::Reveal(p) => run_quiet(Command::new("open").arg("-R").arg(p)),
        Exit::Cd(p) => {
            let mut out = io::stdout().lock();
            out.write_all(p.as_os_str().as_encoded_bytes())?;
            out.write_all(b"\n")?;
            out.flush()?;
            Ok(())
        }
        Exit::Edit(p) => {
            let editor = std::env::var("VISUAL")
                .or_else(|_| std::env::var("EDITOR"))
                .unwrap_or_else(|_| "hx".into());
            let mut parts = editor.split_whitespace();
            let prog = parts.next().unwrap_or("hx");
            // stdout may be captured (e.g. `cd (seek)`): give the editor the terminal.
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")?;
            let status = Command::new(prog)
                .args(parts)
                .arg(p)
                .stdin(tty.try_clone()?)
                .stdout(tty.try_clone()?)
                .stderr(tty)
                .status()
                .with_context(|| format!("running {editor}"))?;
            anyhow::ensure!(status.success(), "{editor} exited with {status}");
            Ok(())
        }
    }
}

fn run_quiet(cmd: &mut Command) -> Result<()> {
    let out = cmd.stdin(Stdio::null()).output()?;
    anyhow::ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// Headless keystroke benchmark: type each query one character at a time, wait for
/// the search, render into an off-screen buffer. Returns per-keystroke ms.
pub fn bench(
    source: Box<dyn Source>,
    queries: &[String],
    width: u16,
    height: u16,
) -> Result<Vec<f64>> {
    let mut app = App::new(source);
    let mut term = Terminal::new(ratatui::backend::TestBackend::new(width, height))?;
    let mut out = Vec::new();
    for q in queries {
        app.set_query("");
        app.settle(Duration::from_secs(10));
        for c in q.chars() {
            let t0 = Instant::now();
            app.insert(c);
            app.settle(Duration::from_secs(10));
            term.draw(|f| app.draw(f))?;
            out.push(t0.elapsed().as_secs_f64() * 1e3);
        }
        eprintln!(
            "bench: {q:?} → {} matches ({:.1} ms search)",
            app.page.matched,
            app.page.search_us as f64 / 1e3
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Meta;
    use ratatui::backend::TestBackend;

    fn key(c: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(c, m)
    }

    fn app_with(paths: &[&str]) -> (App, Arc<Shared>) {
        let mut ix = Index::new();
        let dir = Meta {
            is_dir: true,
            ..Default::default()
        };
        ix.add_root(Path::new("/r"), &dir, false);
        for p in paths {
            let m = if p.ends_with('/') {
                dir
            } else {
                Meta {
                    size: 10,
                    mtime: 1_700_000_000,
                    ..Default::default()
                }
            };
            ix.upsert_path(&Path::new("/r").join(p.trim_end_matches('/')), &m)
                .unwrap();
        }
        let shared = Arc::new(Shared::new(ix));
        let mut app = App::new(Box::new(LocalSource::new(
            Arc::clone(&shared),
            Arc::new(|| {}),
            Arc::new(AtomicBool::new(false)),
        )));
        app.set_query("");
        assert!(app.settle(Duration::from_secs(5)));
        (app, shared)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            assert!(
                app.on_key(key(KeyCode::Char(c), KeyModifiers::NONE))
                    .is_none()
            );
        }
        assert!(app.settle(Duration::from_secs(5)));
    }

    fn screen(app: &mut App) -> String {
        let mut term = Terminal::new(TestBackend::new(100, 8)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn typing_filters_and_actions_target_selection() {
        let (mut app, _sh) = app_with(&[
            "docs/",
            "docs/report.pdf",
            "code/",
            "code/main.rs",
            "code/notes.md",
        ]);
        type_str(&mut app, "report");
        let s = screen(&mut app);
        assert!(s.contains("❯ report"), "{s}");
        assert!(s.contains("report.pdf") && s.contains("/r/docs"), "{s}");
        assert!(!s.contains("main.rs"), "{s}");
        assert_eq!(
            app.on_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(Exit::Cd(PathBuf::from("/r/docs")))
        );
        assert_eq!(
            app.on_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Exit::Open(PathBuf::from("/r/docs/report.pdf")))
        );

        // Ctrl-U clears, Ctrl-W deletes a word, Esc quits.
        app.on_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_str(&mut app, "code main");
        app.on_key(key(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.query, "code ");
        assert_eq!(
            app.on_key(key(KeyCode::Esc, KeyModifiers::NONE)),
            Some(Exit::Quit)
        );
    }

    #[test]
    fn deleted_entries_disappear_from_results() {
        let (mut app, sh) = app_with(&["a/", "a/keep.txt", "a/drop.txt"]);
        type_str(&mut app, "txt");
        assert!(screen(&mut app).contains("drop.txt"));
        sh.index
            .write()
            .unwrap()
            .remove_path(Path::new("/r/a/drop.txt"));
        sh.generation.fetch_add(1, Ordering::AcqRel);
        // The source notices the new generation and searches again.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app.poll() {
            assert!(Instant::now() < deadline, "no refresh");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(app.settle(Duration::from_secs(5)));
        let s = screen(&mut app);
        assert!(!s.contains("drop.txt") && s.contains("keep.txt"), "{s}");
        // Ctrl-D on a folder gives the folder itself.
        app.on_key(key(KeyCode::Char('u'), KeyModifiers::CONTROL));
        type_str(&mut app, "a");
        assert!(app.settle(Duration::from_secs(5)));
        let _ = screen(&mut app);
        let first = app.selected_row().unwrap();
        let want = if first.flags & flag::DIR != 0 {
            first.path()
        } else {
            first.path().parent().unwrap().to_path_buf()
        };
        assert_eq!(
            app.on_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
            Some(Exit::Cd(want))
        );
    }

    #[test]
    fn scrolling_keeps_the_selection_visible() {
        let names: Vec<String> = (0..40).map(|i| format!("f{i:02}.txt")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let (mut app, _sh) = app_with(&refs);
        app.on_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)); // modified
        app.on_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)); // size
        app.on_key(key(KeyCode::Char('s'), KeyModifiers::CONTROL)); // name
        type_str(&mut app, "txt");
        let _ = screen(&mut app); // learns the list height (6)
        assert!(app.settle(Duration::from_secs(5)));
        for _ in 0..10 {
            app.on_key(key(KeyCode::Down, KeyModifiers::NONE));
            assert!(app.settle(Duration::from_secs(5)));
        }
        let s = screen(&mut app);
        assert!(s.contains("f10.txt") && !s.contains("f04.txt"), "{s}");
        assert_eq!(
            app.on_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Exit::Open(PathBuf::from("/r/f10.txt")))
        );
        app.on_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        app.on_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        assert!(app.settle(Duration::from_secs(5)));
        assert!(screen(&mut app).contains("f20.txt"));
        for _ in 0..10 {
            app.on_key(key(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert!(app.settle(Duration::from_secs(5)));
        let s = screen(&mut app);
        assert!(s.contains("f39.txt"), "{s}");
        assert_eq!(
            app.on_key(key(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Exit::Open(PathBuf::from("/r/f39.txt")))
        );
    }
}
