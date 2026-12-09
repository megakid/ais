use std::io::{self, Stdout};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};

use crate::config::{Config, HerdrMode};
use crate::discovery::SessionTarget;
use crate::harness::Harness;
use crate::launch::{
    HerdrEnv, describe_resume_action, format_shell_oneliner, resolve_effective_mode,
};
use crate::matcher::{CaseMode, CompiledQuery, TermMatcher, parse_live_query};
use crate::metadata::{
    SessionMetadata, TurnRole, format_absolute_time, format_bytes, format_relative_time,
    shorten_path, truncate_chars,
};
use crate::search::{
    CancelCheck, SearchFilter, SearchOutcome, SearchResult, execute_search, populate_preview,
    populate_snippets,
};

const LIST_ITEM_HEIGHT: usize = 3;
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(450);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabTarget {
    All,
    Harness(Harness),
    Here,
}

pub enum TuiAction {
    Resume(SearchResult),
    ResumeInPlace(SearchResult),
    PrintCommand(SearchResult),
    Quit,
}

pub struct TuiInitialState {
    pub query: String,
    pub harnesses: Vec<Harness>,
    pub cli_cwd_substrings: Vec<String>,
    pub here_mode: bool,
    pub current_dir: PathBuf,
    pub case_mode: CaseMode,
    pub use_regex: bool,
    pub print_cmd_on_enter: bool,
    pub herdr_mode: HerdrMode,
    pub herdr_env: HerdrEnv,
}

pub fn run_tui(
    targets: Arc<Vec<SessionTarget>>,
    config: &Config,
    initial: TuiInitialState,
) -> Result<TuiAction> {
    let latest_generation = Arc::new(AtomicU64::new(0));
    let (req_tx, req_rx) = mpsc::channel::<SearchRequest>();
    let (resp_tx, resp_rx) = mpsc::channel::<SearchResponse>();

    let case_mode = initial.case_mode;
    let use_regex = initial.use_regex;
    let worker_targets = Arc::clone(&targets);
    let worker_gen = Arc::clone(&latest_generation);
    let worker = thread::spawn(move || {
        search_worker(
            worker_targets,
            worker_gen,
            case_mode,
            use_regex,
            req_rx,
            resp_tx,
        )
    });

    let mut guard = TerminalGuard::enter()?;
    let mut app = App::new(config, initial, latest_generation, req_tx, resp_rx);
    app.dispatch_search_now();

    let result = event_loop(&mut guard.terminal, &mut app);

    // Restore terminal and cancel any in-flight search before joining the worker.
    drop(guard);
    drop(app);
    let _ = worker.join();
    result
}

struct SearchRequest {
    generation: u64,
    query: String,
    filter: SearchFilter,
}

struct SearchResponse {
    generation: u64,
    outcome: Result<SearchOutcome, String>,
    highlight_matchers: Vec<TermMatcher>,
}

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
            let _ = disable_raw_mode();
            return Err(err.into());
        }
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                let _ = execute!(io::stdout(), DisableMouseCapture, LeaveAlternateScreen);
                return Err(err.into());
            }
        };
        if let Err(err) = terminal.clear() {
            let _ = disable_raw_mode();
            let _ = execute!(
                terminal.backend_mut(),
                DisableMouseCapture,
                LeaveAlternateScreen
            );
            return Err(err.into());
        }
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            DisableMouseCapture,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

fn search_worker(
    targets: Arc<Vec<SessionTarget>>,
    latest_generation: Arc<AtomicU64>,
    case_mode: CaseMode,
    use_regex: bool,
    req_rx: Receiver<SearchRequest>,
    resp_tx: Sender<SearchResponse>,
) {
    // Session-scoped metadata cache bounded to `targets.len()`, dropped when the TUI exits.
    let metadata_cache: Vec<OnceLock<SessionMetadata>> =
        (0..targets.len()).map(|_| OnceLock::new()).collect();

    while let Ok(mut req) = req_rx.recv() {
        // Coalesce any queued requests and only run the latest one.
        while let Ok(newer) = req_rx.try_recv() {
            req = newer;
        }
        if latest_generation.load(Ordering::Relaxed) != req.generation {
            continue;
        }

        let parsed = parse_live_query(&req.query);
        let mut filter = req.filter;
        if !parsed.harnesses.is_empty() {
            filter.harnesses = parsed.harnesses;
        }
        filter.extend_cwd_substrings(parsed.cwd_substrings);

        match CompiledQuery::compile(&parsed.terms, case_mode, use_regex) {
            Ok(compiled) => {
                let outcome = execute_search(
                    &targets,
                    &compiled,
                    &filter,
                    Some(CancelCheck {
                        latest: &latest_generation,
                        expected: req.generation,
                    }),
                    Some(&metadata_cache),
                    None,
                );
                if outcome.cancelled {
                    continue;
                }
                let _ = resp_tx.send(SearchResponse {
                    generation: req.generation,
                    outcome: Ok(outcome),
                    highlight_matchers: compiled.matchers,
                });
            }
            Err(err) => {
                let _ = resp_tx.send(SearchResponse {
                    generation: req.generation,
                    outcome: Err(err.to_string()),
                    highlight_matchers: Vec::new(),
                });
            }
        }
    }
}

struct App<'a> {
    config: &'a Config,
    query: String,
    cursor: usize,
    harnesses: Vec<Harness>,
    cli_cwd_substrings: Vec<String>,
    here_mode: bool,
    current_dir: PathBuf,
    print_cmd_on_enter: bool,
    herdr_mode: HerdrMode,
    herdr_env: HerdrEnv,

    results: Vec<SearchResult>,
    selected: Option<usize>,
    scroll_offset: usize,
    preview_scroll: u16,
    list_area: Rect,
    preview_area: Rect,
    tab_targets: Vec<(Rect, TabTarget)>,
    last_click: Option<(usize, Instant)>,
    highlight_matchers: Vec<TermMatcher>,
    scanned_sessions: usize,
    scanned_bytes: u64,
    last_elapsed: Duration,
    searching: bool,
    error_msg: Option<String>,

    pending_search_at: Option<Instant>,
    latest_generation: Arc<AtomicU64>,
    req_tx: Sender<SearchRequest>,
    resp_rx: Receiver<SearchResponse>,
}

impl Drop for App<'_> {
    fn drop(&mut self) {
        // Cancel any in-flight search so the worker exits promptly instead of finishing a full scan.
        self.latest_generation.fetch_add(1, Ordering::Relaxed);
    }
}

impl<'a> App<'a> {
    fn new(
        config: &'a Config,
        initial: TuiInitialState,
        latest_generation: Arc<AtomicU64>,
        req_tx: Sender<SearchRequest>,
        resp_rx: Receiver<SearchResponse>,
    ) -> Self {
        let cursor = initial.query.len();
        Self {
            config,
            query: initial.query,
            cursor,
            harnesses: initial.harnesses,
            cli_cwd_substrings: initial.cli_cwd_substrings,
            here_mode: initial.here_mode,
            current_dir: initial.current_dir,
            print_cmd_on_enter: initial.print_cmd_on_enter,
            herdr_mode: initial.herdr_mode,
            herdr_env: initial.herdr_env,
            results: Vec::new(),
            selected: None,
            scroll_offset: 0,
            preview_scroll: 0,
            list_area: Rect::default(),
            preview_area: Rect::default(),
            tab_targets: Vec::new(),
            last_click: None,
            highlight_matchers: Vec::new(),
            scanned_sessions: 0,
            scanned_bytes: 0,
            last_elapsed: Duration::ZERO,
            searching: true,
            error_msg: None,
            pending_search_at: None,
            latest_generation,
            req_tx,
            resp_rx,
        }
    }

    fn effective_filter(&self) -> SearchFilter {
        let cwd_prefix = self.here_mode.then(|| self.current_dir.clone());
        SearchFilter::new(
            self.harnesses.clone(),
            self.cli_cwd_substrings.clone(),
            cwd_prefix,
        )
    }

    fn schedule_debounced_search(&mut self) {
        // Bump generation immediately so any in-flight scan aborts and stale results are ignored.
        self.latest_generation.fetch_add(1, Ordering::Relaxed);
        self.pending_search_at = Some(Instant::now() + Duration::from_millis(45));
        self.searching = true;
    }

    fn dispatch_search_now(&mut self) {
        self.pending_search_at = None;
        self.searching = true;
        let generation = self.latest_generation.fetch_add(1, Ordering::Relaxed) + 1;
        let _ = self.req_tx.send(SearchRequest {
            generation,
            query: self.query.clone(),
            filter: self.effective_filter(),
        });
    }

    fn poll_responses(&mut self) -> bool {
        let current_gen = self.latest_generation.load(Ordering::Relaxed);
        let mut changed = false;
        while let Ok(resp) = self.resp_rx.try_recv() {
            if resp.generation != current_gen {
                continue;
            }
            changed = true;
            self.searching = false;
            match resp.outcome {
                Ok(outcome) => {
                    self.error_msg = None;
                    self.results = outcome.results;
                    self.scanned_sessions = outcome.scanned_sessions;
                    self.scanned_bytes = outcome.scanned_bytes;
                    self.last_elapsed = outcome.elapsed;
                    self.highlight_matchers = resp.highlight_matchers;
                    self.scroll_offset = 0;
                    self.preview_scroll = 0;
                    self.last_click = None;
                    if self.results.is_empty() {
                        self.selected = None;
                    } else {
                        self.selected = Some(0);
                        self.ensure_selected_details();
                    }
                }
                Err(msg) => {
                    self.error_msg = Some(msg);
                }
            }
        }
        changed
    }

    fn selected_index(&self) -> Option<usize> {
        self.selected.filter(|&i| i < self.results.len())
    }

    fn ensure_selected_details(&mut self) {
        if let Some(idx) = self.selected_index() {
            populate_snippets(&mut self.results[idx]);
            populate_preview(&mut self.results[idx]);
        }
    }

    fn select_index(&mut self, idx: usize) -> bool {
        if idx >= self.results.len() {
            return false;
        }
        if self.selected == Some(idx) {
            return false;
        }
        self.selected = Some(idx);
        self.preview_scroll = 0;
        self.ensure_selected_details();
        true
    }

    fn enter_action(&self) -> Option<TuiAction> {
        let idx = self.selected_index()?;
        let selected = self.results[idx].clone();
        Some(if self.print_cmd_on_enter {
            TuiAction::PrintCommand(selected)
        } else {
            TuiAction::Resume(selected)
        })
    }

    fn move_selection(&mut self, delta: isize) -> bool {
        if self.results.is_empty() {
            return self.selected.take().is_some();
        }
        let len = self.results.len() as isize;
        let current = self.selected_index().unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, len - 1) as usize;
        self.select_index(next)
    }

    fn scroll_preview(&mut self, delta: i32) -> bool {
        let next = if delta >= 0 {
            self.preview_scroll.saturating_add(delta as u16)
        } else {
            self.preview_scroll
                .saturating_sub(delta.unsigned_abs() as u16)
        };
        let changed = next != self.preview_scroll;
        self.preview_scroll = next;
        changed
    }

    fn cycle_harness_filter(&mut self) {
        self.harnesses = cycle_harnesses(&self.harnesses);
        self.dispatch_search_now();
    }

    fn poll_timeout(&self) -> Duration {
        if let Some(deadline) = self.pending_search_at {
            return deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(25));
        }
        if self.searching {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(200)
        }
    }
}

fn cycle_harnesses(current: &[Harness]) -> Vec<Harness> {
    match current {
        [single] => {
            let pos = Harness::ALL.iter().position(|&h| h == *single).unwrap_or(0);
            if let Some(&next) = Harness::ALL.get(pos + 1) {
                vec![next]
            } else {
                Vec::new()
            }
        }
        _ => vec![Harness::ALL[0]],
    }
}

fn compute_viewport(
    total: usize,
    selected: Option<usize>,
    current_offset: usize,
    visible_rows: usize,
) -> (usize, usize) {
    if total == 0 || visible_rows == 0 {
        return (0, 0);
    }
    let max_offset = total.saturating_sub(visible_rows);
    let mut offset = current_offset.min(max_offset);
    if let Some(sel) = selected {
        if sel < offset {
            offset = sel;
        } else if sel >= offset + visible_rows {
            offset = sel + 1 - visible_rows;
        }
    }
    let end = (offset + visible_rows).min(total);
    (offset, end)
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App<'_>,
) -> Result<TuiAction> {
    let mut dirty = true;

    loop {
        if let Some(deadline) = app.pending_search_at
            && Instant::now() >= deadline
        {
            app.dispatch_search_now();
            dirty = true;
        }
        if app.poll_responses() {
            dirty = true;
        }

        if dirty {
            terminal.draw(|frame| draw_ui(frame, app))?;
            dirty = false;
        }

        if event::poll(app.poll_timeout())? {
            loop {
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        let (action, changed) = handle_key(app, key);
                        if let Some(action) = action {
                            return Ok(action);
                        }
                        if changed {
                            dirty = true;
                        }
                    }
                    Event::Mouse(mouse) => {
                        let (action, changed) = handle_mouse(app, mouse, Instant::now());
                        if let Some(action) = action {
                            return Ok(action);
                        }
                        if changed {
                            dirty = true;
                        }
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    _ => {}
                }
                // Coalesce burst keystrokes/pastes into a single redraw.
                if !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
    }
}

fn handle_key(app: &mut App<'_>, key: KeyEvent) -> (Option<TuiAction>, bool) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    match key.code {
        KeyCode::Esc => return (Some(TuiAction::Quit), false),
        KeyCode::Char('c') if ctrl => return (Some(TuiAction::Quit), false),
        KeyCode::Enter => return (app.enter_action(), false),
        KeyCode::Char('o') if ctrl => {
            if let Some(idx) = app.selected_index() {
                return (
                    Some(TuiAction::ResumeInPlace(app.results[idx].clone())),
                    false,
                );
            }
            return (None, false);
        }
        KeyCode::Char('y') if ctrl => {
            if let Some(idx) = app.selected_index() {
                return (
                    Some(TuiAction::PrintCommand(app.results[idx].clone())),
                    false,
                );
            }
            return (None, false);
        }
        KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
            return (None, app.scroll_preview(3));
        }
        KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
            return (None, app.scroll_preview(-3));
        }
        KeyCode::Char('d') if ctrl => return (None, app.scroll_preview(5)),
        KeyCode::Char('b') if ctrl => return (None, app.scroll_preview(-5)),
        KeyCode::Down => return (None, app.move_selection(1)),
        KeyCode::Up => return (None, app.move_selection(-1)),
        KeyCode::Char('n') | KeyCode::Char('j') if ctrl => return (None, app.move_selection(1)),
        KeyCode::Char('p') | KeyCode::Char('k') if ctrl => return (None, app.move_selection(-1)),
        KeyCode::PageDown => return (None, app.move_selection(10)),
        KeyCode::PageUp => return (None, app.move_selection(-10)),
        KeyCode::Tab => {
            app.cycle_harness_filter();
            return (None, true);
        }
        KeyCode::Char('h') if ctrl => {
            app.here_mode = !app.here_mode;
            app.dispatch_search_now();
            return (None, true);
        }
        KeyCode::Char('u') if ctrl => {
            if app.query.is_empty() {
                return (None, false);
            }
            app.query.clear();
            app.cursor = 0;
            app.schedule_debounced_search();
            return (None, true);
        }
        KeyCode::Left => {
            let next = app.query.floor_char_boundary(app.cursor.saturating_sub(1));
            let changed = next != app.cursor;
            app.cursor = next;
            return (None, changed);
        }
        KeyCode::Right => {
            let next = app
                .query
                .ceil_char_boundary((app.cursor + 1).min(app.query.len()));
            let changed = next != app.cursor;
            app.cursor = next;
            return (None, changed);
        }
        KeyCode::Home => {
            let changed = app.cursor != 0;
            app.cursor = 0;
            return (None, changed);
        }
        KeyCode::End => {
            let changed = app.cursor != app.query.len();
            app.cursor = app.query.len();
            return (None, changed);
        }
        KeyCode::Backspace => {
            if app.cursor == 0 {
                return (None, false);
            }
            let prev = app.query.floor_char_boundary(app.cursor - 1);
            app.query.drain(prev..app.cursor);
            app.cursor = prev;
            app.schedule_debounced_search();
            return (None, true);
        }
        KeyCode::Delete => {
            if app.cursor >= app.query.len() {
                return (None, false);
            }
            let next = app
                .query
                .ceil_char_boundary((app.cursor + 1).min(app.query.len()));
            app.query.drain(app.cursor..next);
            app.schedule_debounced_search();
            return (None, true);
        }
        KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            app.query.insert(app.cursor, ch);
            app.cursor += ch.len_utf8();
            app.schedule_debounced_search();
            return (None, true);
        }
        _ => {}
    }

    (None, false)
}

fn handle_mouse(app: &mut App<'_>, mouse: MouseEvent, now: Instant) -> (Option<TuiAction>, bool) {
    let pos = Position::new(mouse.column, mouse.row);
    match mouse.kind {
        MouseEventKind::ScrollUp => {
            if app.preview_area.contains(pos) {
                (None, app.scroll_preview(-3))
            } else {
                (None, app.move_selection(-1))
            }
        }
        MouseEventKind::ScrollDown => {
            if app.preview_area.contains(pos) {
                (None, app.scroll_preview(3))
            } else {
                (None, app.move_selection(1))
            }
        }
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(&(_, target)) = app.tab_targets.iter().find(|(rect, _)| rect.contains(pos))
            {
                app.last_click = None;
                let multi = mouse
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL);
                return (None, apply_tab_click(app, target, multi));
            }

            let inner = inner_rect(app.list_area);
            if !inner.contains(pos) {
                app.last_click = None;
                return (None, false);
            }
            let row_in_view = (mouse.row - inner.y) as usize / LIST_ITEM_HEIGHT;
            let idx = app.scroll_offset + row_in_view;
            if idx >= app.results.len() {
                app.last_click = None;
                return (None, false);
            }

            if let Some((prev_idx, prev_at)) = app.last_click
                && prev_idx == idx
                && now.duration_since(prev_at) <= DOUBLE_CLICK_WINDOW
            {
                app.select_index(idx);
                app.last_click = None;
                return (app.enter_action(), false);
            }

            let changed = app.select_index(idx);
            app.last_click = Some((idx, now));
            (None, changed)
        }
        _ => (None, false),
    }
}

fn apply_tab_click(app: &mut App<'_>, target: TabTarget, multi: bool) -> bool {
    match target {
        TabTarget::All => {
            if app.harnesses.is_empty() {
                return false;
            }
            app.harnesses.clear();
            app.dispatch_search_now();
            true
        }
        TabTarget::Harness(h) => {
            if multi {
                if let Some(pos) = app.harnesses.iter().position(|&x| x == h) {
                    app.harnesses.remove(pos);
                } else {
                    app.harnesses.push(h);
                }
            } else {
                if app.harnesses.as_slice() == [h] {
                    return false;
                }
                app.harnesses = vec![h];
            }
            app.dispatch_search_now();
            true
        }
        TabTarget::Here => {
            app.here_mode = !app.here_mode;
            app.dispatch_search_now();
            true
        }
    }
}

fn inner_rect(area: Rect) -> Rect {
    Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    }
}

fn draw_ui(frame: &mut ratatui::Frame<'_>, app: &mut App<'_>) {
    let area = frame.area();
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(1),
        ])
        .split(area);

    draw_search_bar(frame, root[0], app);

    let wide = area.width >= 115;
    let body = Layout::default()
        .direction(if wide {
            Direction::Horizontal
        } else {
            Direction::Vertical
        })
        .constraints([Constraint::Percentage(56), Constraint::Percentage(44)])
        .split(root[1]);

    app.list_area = body[0];
    app.preview_area = body[1];

    draw_results_list(frame, body[0], app);
    draw_preview(frame, body[1], app);
    draw_help_bar(frame, root[2], app);
}

fn draw_search_bar(frame: &mut ratatui::Frame<'_>, area: Rect, app: &mut App<'_>) {
    let status = if let Some(err) = &app.error_msg {
        format!(" error: {err} ")
    } else if app.searching {
        " searching… ".to_owned()
    } else {
        let mb = app.scanned_bytes as f64 / (1024.0 * 1024.0);
        let size_str = if mb >= 1024.0 {
            format!("{:.2} GB", mb / 1024.0)
        } else {
            format!("{:.0} MB", mb)
        };
        format!(
            " {} matches · {} sessions ({}) in {} ms ",
            app.results.len(),
            app.scanned_sessions,
            size_str,
            app.last_elapsed.as_millis()
        )
    };

    app.tab_targets.clear();
    let max_x = area.x.saturating_add(area.width.saturating_sub(1));
    let mut col = area.x.saturating_add(1);

    let mut title_spans = vec![
        Span::styled(
            " ais ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];
    col = col.saturating_add(6);

    let mut push_tab = |label: String, style: Style, target: TabTarget| {
        let width = label.chars().count() as u16;
        if col < max_x {
            let clipped = width.min(max_x - col);
            app.tab_targets
                .push((Rect::new(col, area.y, clipped, 1), target));
        }
        col = col.saturating_add(width + 1);
        title_spans.push(Span::styled(label, style));
        title_spans.push(Span::raw(" "));
    };

    let all_style = if app.harnesses.is_empty() {
        Style::default()
            .fg(Color::Black)
            .bg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    push_tab(" All ".to_owned(), all_style, TabTarget::All);

    for h in Harness::ALL {
        let active = app.harnesses.contains(&h);
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(harness_color(h))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        push_tab(format!(" {} ", h.tab_label()), style, TabTarget::Harness(h));
    }

    let here_style = if app.here_mode {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    push_tab(" Here ".to_owned(), here_style, TabTarget::Here);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Line::from(title_spans))
        .title_bottom(Line::from(Span::styled(
            status,
            Style::default().fg(if app.error_msg.is_some() {
                Color::Red
            } else {
                Color::DarkGray
            }),
        )));

    let input_line = Line::from(vec![
        Span::styled(
            "> ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(&app.query),
    ]);
    let paragraph = Paragraph::new(input_line).block(block);
    frame.render_widget(paragraph, area);

    let cursor_col = app.query[..app.cursor].chars().count() as u16;
    let x = (area.x + 3 + cursor_col).min(area.x + area.width.saturating_sub(2));
    let y = area.y + 1;
    frame.set_cursor_position((x, y));
}

fn draw_results_list(frame: &mut ratatui::Frame<'_>, area: Rect, app: &mut App<'_>) {
    let inner_width = area.width.saturating_sub(4) as usize;
    let visible_rows = (area.height.saturating_sub(2) as usize / LIST_ITEM_HEIGHT).max(1);
    let (start, end) = compute_viewport(
        app.results.len(),
        app.selected_index(),
        app.scroll_offset,
        visible_rows,
    );
    app.scroll_offset = start;

    let items: Vec<ListItem<'_>> = app.results[start..end]
        .iter()
        .map(|res| {
            let rel = format_relative_time(res.mtime);
            let short_cwd = shorten_path(&res.cwd);
            let size_tag = format_bytes(res.total_bytes);

            let mut header_spans = vec![
                Span::styled(
                    format!(" {} ", res.harness.badge()),
                    Style::default()
                        .fg(Color::Black)
                        .bg(harness_color(res.harness))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(format!("{rel:>7}"), Style::default().fg(Color::DarkGray)),
                Span::raw(" "),
                Span::styled(short_cwd, Style::default().fg(Color::Blue)),
            ];
            if let Some(branch) = &res.branch {
                header_spans.push(Span::raw(" "));
                header_spans.push(Span::styled(
                    format!("({})", truncate_chars(branch, 24)),
                    Style::default().fg(Color::Green),
                ));
            }
            header_spans.push(Span::raw(" "));
            header_spans.push(Span::styled(size_tag, Style::default().fg(Color::DarkGray)));
            if res.matched_in_subagent {
                header_spans.push(Span::styled(
                    " [sub match]",
                    Style::default().fg(Color::Yellow),
                ));
            } else if res.subagent_count > 0 {
                header_spans.push(Span::styled(
                    format!(" +{}sub", res.subagent_count),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            let header = Line::from(header_spans);

            let title_preview = truncate_chars(&res.title, inner_width.saturating_sub(2));
            let title_line = Line::from(vec![
                Span::raw("  "),
                Span::styled(title_preview, Style::default().fg(Color::White)),
            ]);

            let context_line = if let Some(activity) = &res.last_activity {
                let text = truncate_chars(activity, inner_width.saturating_sub(4));
                Line::from(vec![
                    Span::styled("  ↳ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(text, Style::default().fg(Color::Gray)),
                ])
            } else {
                let short_id = truncate_chars(&res.session_id, 16);
                Line::from(vec![
                    Span::styled("  ↳ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(short_id, Style::default().fg(Color::DarkGray)),
                ])
            };

            ListItem::new(vec![header, title_line, context_line])
        })
        .collect();

    let mut view_state = ListState::default();
    if let Some(sel) = app.selected_index()
        && sel >= start
        && sel < end
    {
        view_state.select(Some(sel - start));
    }

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(" Sessions "),
        )
        .highlight_style(
            Style::default()
                .bg(Color::Rgb(42, 48, 66))
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸");

    frame.render_stateful_widget(list, area, &mut view_state);
}

fn draw_preview(frame: &mut ratatui::Frame<'_>, area: Rect, app: &App<'_>) {
    let preview_title = if app.preview_scroll > 0 {
        format!(" Preview (line +{}) ", app.preview_scroll)
    } else {
        " Preview ".to_owned()
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(preview_title);

    let Some(idx) = app.selected_index() else {
        let msg = if app.searching {
            "Searching transcripts…"
        } else {
            "No matching sessions. Try fewer terms or press Tab to change harness."
        };
        let empty = Paragraph::new(msg)
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(empty, area);
        return;
    };

    let res = &app.results[idx];
    let mut lines: Vec<Line<'_>> = Vec::new();

    let mut top_meta = vec![
        Span::styled("Harness:  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            res.harness.name(),
            Style::default()
                .fg(harness_color(res.harness))
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::styled("Updated: ", Style::default().fg(Color::DarkGray)),
        Span::raw(format_absolute_time(res.mtime)),
        Span::raw("   "),
        Span::styled("Size: ", Style::default().fg(Color::DarkGray)),
        Span::raw(format_bytes(res.total_bytes)),
    ];
    if res.subagent_count > 0 {
        top_meta.push(Span::styled(
            format!(" (+{} sub)", res.subagent_count),
            Style::default().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(top_meta));

    lines.push(Line::from(vec![
        Span::styled("Checkout: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            shorten_path(&res.cwd),
            Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
    ]));

    if let Some(branch) = &res.branch {
        lines.push(Line::from(vec![
            Span::styled("Branch:   ", Style::default().fg(Color::DarkGray)),
            Span::styled(branch.as_str(), Style::default().fg(Color::Green)),
        ]));
    }

    lines.push(Line::from(vec![
        Span::styled("Session:  ", Style::default().fg(Color::DarkGray)),
        Span::styled(res.session_id.as_str(), Style::default().fg(Color::Gray)),
    ]));

    let cmd_preview = format_shell_oneliner(app.config, res.harness, &res.session_id, &res.cwd);
    lines.push(Line::from(vec![
        Span::styled("Resume:   ", Style::default().fg(Color::DarkGray)),
        Span::styled(cmd_preview, Style::default().fg(Color::Cyan)),
    ]));

    let section_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);

    if !res.snippets.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled("Matches", section_style)));

        for snip in &res.snippets {
            let source_tag = if snip.is_subagent {
                "[subagent]"
            } else {
                "[main]"
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("• \"{}\" ", snip.term),
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(source_tag, Style::default().fg(Color::DarkGray)),
            ]));
            lines.push(highlight_line(&snip.text, &app.highlight_matchers));
            lines.push(Line::raw(""));
        }
    }

    lines.push(Line::raw(""));
    if let Some(preview) = &res.preview {
        if let Some(initial) = &preview.initial_prompt {
            lines.push(Line::from(Span::styled("Initial Prompt", section_style)));
            lines.push(highlight_line(initial, &app.highlight_matchers));
        } else {
            lines.push(Line::from(Span::styled("Title", section_style)));
            lines.push(highlight_line(&res.title, &app.highlight_matchers));
        }

        if !preview.recent_turns.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "Recent Conversation",
                section_style,
            )));
            for turn in &preview.recent_turns {
                let (label, label_style) = match turn.role {
                    TurnRole::User => (
                        "You:",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    TurnRole::Assistant => (
                        "Assistant:",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                };
                lines.push(Line::from(Span::styled(label, label_style)));
                lines.push(highlight_line(&turn.text, &app.highlight_matchers));
                lines.push(Line::raw(""));
            }
        }
    } else {
        lines.push(Line::from(Span::styled("Title", section_style)));
        lines.push(highlight_line(&res.title, &app.highlight_matchers));
    }

    let preview = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((app.preview_scroll, 0));
    frame.render_widget(preview, area);
}

fn draw_help_bar(frame: &mut ratatui::Frame<'_>, area: Rect, app: &App<'_>) {
    let enter_label = if app.print_cmd_on_enter {
        "print cmd"
    } else {
        describe_resume_action(app.herdr_mode, &app.herdr_env)
    };
    let in_herdr = matches!(
        resolve_effective_mode(app.herdr_mode, &app.herdr_env),
        HerdrMode::Tab | HerdrMode::Split
    );

    let key_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let mut pairs: Vec<(&str, &str)> = vec![("↑/↓", "select"), ("Enter", enter_label)];
    if in_herdr && !app.print_cmd_on_enter {
        pairs.push(("^O", "in-place"));
    }
    pairs.extend([
        ("Tab", "harness"),
        ("^H", "here"),
        ("^D/^B", "scroll"),
        ("^Y", "print cmd"),
        ("^U", "clear"),
        ("Esc", "quit"),
    ]);

    let mut spans = Vec::with_capacity(pairs.len() * 2 + 1);
    spans.push(Span::raw(" "));
    for (key, desc) in pairs {
        spans.push(Span::styled(key, key_style));
        spans.push(Span::raw(format!(" {desc}  ")));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().fg(Color::Gray)),
        area,
    );
}

fn highlight_line<'a>(text: &'a str, matchers: &[TermMatcher]) -> Line<'a> {
    let mut intervals: Vec<(usize, usize)> = Vec::new();
    for matcher in matchers {
        intervals.extend(matcher.find_all_in_str(text));
    }
    if intervals.is_empty() {
        return Line::from(Span::raw(text));
    }

    intervals.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }

    let hl = Style::default()
        .fg(Color::Black)
        .bg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut cursor = 0;
    for (s, e) in merged {
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) || s < cursor {
            continue;
        }
        if s > cursor {
            spans.push(Span::raw(&text[cursor..s]));
        }
        spans.push(Span::styled(&text[s..e], hl));
        cursor = e;
    }
    if cursor < text.len() {
        spans.push(Span::raw(&text[cursor..]));
    }
    Line::from(spans)
}

fn harness_color(harness: Harness) -> Color {
    match harness {
        Harness::Claude => Color::Rgb(217, 119, 87),
        Harness::Codex => Color::Rgb(80, 200, 120),
        Harness::Grok => Color::Rgb(90, 200, 250),
        Harness::Antigravity => Color::Rgb(178, 132, 255),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_harness_tabs_from_all_single_and_multi() {
        assert_eq!(cycle_harnesses(&[]), vec![Harness::Claude]);
        assert_eq!(cycle_harnesses(&[Harness::Claude]), vec![Harness::Codex]);
        assert_eq!(cycle_harnesses(&[Harness::Codex]), vec![Harness::Grok]);
        assert_eq!(
            cycle_harnesses(&[Harness::Grok]),
            vec![Harness::Antigravity]
        );
        assert_eq!(
            cycle_harnesses(&[Harness::Antigravity]),
            Vec::<Harness>::new()
        );
        assert_eq!(
            cycle_harnesses(&[Harness::Claude, Harness::Antigravity]),
            vec![Harness::Claude]
        );
    }

    #[test]
    fn viewport_keeps_selection_within_window() {
        assert_eq!(compute_viewport(0, None, 0, 5), (0, 0));
        assert_eq!(compute_viewport(20, Some(0), 0, 5), (0, 5));
        assert_eq!(compute_viewport(20, Some(7), 0, 5), (3, 8));
        assert_eq!(compute_viewport(20, Some(1), 5, 5), (1, 6));
        assert_eq!(compute_viewport(3, Some(2), 5, 10), (0, 3));
    }

    #[test]
    fn debounce_and_drop_bump_generation_to_cancel_stale_searches() {
        let cfg = Config {
            shell: None,
            herdr: HerdrMode::Auto,
            commands: Default::default(),
        };
        let latest_gen = Arc::new(AtomicU64::new(0));
        let (req_tx, _req_rx) = mpsc::channel();
        let (_resp_tx, resp_rx) = mpsc::channel();
        let initial = TuiInitialState {
            query: "aé".into(),
            harnesses: vec![],
            cli_cwd_substrings: vec![],
            here_mode: false,
            current_dir: PathBuf::from("/tmp"),
            case_mode: CaseMode::Smart,
            use_regex: false,
            print_cmd_on_enter: false,
            herdr_mode: HerdrMode::Auto,
            herdr_env: HerdrEnv {
                terminal_id: None,
                in_herdr_app: false,
            },
        };
        let mut app = App::new(&cfg, initial, Arc::clone(&latest_gen), req_tx, resp_rx);
        app.dispatch_search_now();
        let g1 = latest_gen.load(Ordering::Relaxed);
        app.schedule_debounced_search();
        let g2 = latest_gen.load(Ordering::Relaxed);
        assert!(g2 > g1);

        // No-op Left/Right boundary checks and multi-byte cursor step
        let (_, changed) = handle_key(&mut app, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(!changed);
        let (_, changed) = handle_key(&mut app, KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(changed);
        assert_eq!(app.cursor, 1);

        drop(app);
        assert!(latest_gen.load(Ordering::Relaxed) > g2);
    }

    #[test]
    fn mouse_click_selects_double_click_launches_and_wheel_scrolls_panes() {
        let cfg = Config {
            shell: None,
            herdr: HerdrMode::Auto,
            commands: Default::default(),
        };
        let latest_gen = Arc::new(AtomicU64::new(0));
        let (req_tx, _req_rx) = mpsc::channel();
        let (_resp_tx, resp_rx) = mpsc::channel();
        let initial = TuiInitialState {
            query: String::new(),
            harnesses: vec![],
            cli_cwd_substrings: vec![],
            here_mode: false,
            current_dir: PathBuf::from("/tmp"),
            case_mode: CaseMode::Smart,
            use_regex: false,
            print_cmd_on_enter: false,
            herdr_mode: HerdrMode::Auto,
            herdr_env: HerdrEnv {
                terminal_id: None,
                in_herdr_app: false,
            },
        };
        let mut app = App::new(&cfg, initial, latest_gen, req_tx, resp_rx);
        app.list_area = Rect::new(0, 3, 60, 12); // inner y = 4..14
        app.preview_area = Rect::new(60, 3, 50, 12);
        app.results = (0..4)
            .map(|i| SearchResult {
                harness: Harness::Claude,
                session_id: format!("s{i}"),
                cwd: PathBuf::from("/tmp"),
                title: format!("title {i}"),
                branch: None,
                last_activity: None,
                primary_path: PathBuf::from("/nonexistent"),
                mtime: std::time::UNIX_EPOCH,
                total_bytes: 100,
                subagent_count: 0,
                matched_in_subagent: false,
                snippets: Vec::new(),
                snippets_loaded: true,
                preview: Some(Default::default()),
                hits: Vec::new(),
            })
            .collect();
        app.selected = Some(0);
        app.scroll_offset = 1; // row 0 in viewport is index 1, row 1 is index 2

        let t0 = Instant::now();
        let click_row_1 = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 7, // inner y=4 -> offset 3 -> row_in_view 1 -> index 2
            modifiers: KeyModifiers::NONE,
        };
        let (action, changed) = handle_mouse(&mut app, click_row_1, t0);
        assert!(action.is_none());
        assert!(changed);
        assert_eq!(app.selected, Some(2));

        // Second click within double-click window launches index 2
        let (action, _) = handle_mouse(&mut app, click_row_1, t0 + Duration::from_millis(150));
        assert!(matches!(action, Some(TuiAction::Resume(ref r)) if r.session_id == "s2"));

        // Wheel over preview pane scrolls preview rather than list selection
        let wheel_preview = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 70,
            row: 6,
            modifiers: KeyModifiers::NONE,
        };
        let (_, changed) = handle_mouse(&mut app, wheel_preview, t0 + Duration::from_secs(1));
        assert!(changed);
        assert_eq!(app.preview_scroll, 3);
        assert_eq!(app.selected, Some(2));

        // Clicking harness tabs and Here pill updates filters and dispatches searches
        app.tab_targets = vec![
            (Rect::new(7, 0, 5, 1), TabTarget::All),
            (Rect::new(13, 0, 8, 1), TabTarget::Harness(Harness::Claude)),
            (Rect::new(22, 0, 7, 1), TabTarget::Harness(Harness::Codex)),
            (Rect::new(40, 0, 6, 1), TabTarget::Here),
        ];
        let click_claude = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 15,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let (_, changed) = handle_mouse(&mut app, click_claude, t0);
        assert!(changed);
        assert_eq!(app.harnesses, vec![Harness::Claude]);

        // Shift-click adds Codex alongside Claude
        let shift_click_codex = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 24,
            row: 0,
            modifiers: KeyModifiers::SHIFT,
        };
        let (_, changed) = handle_mouse(&mut app, shift_click_codex, t0);
        assert!(changed);
        assert_eq!(app.harnesses, vec![Harness::Claude, Harness::Codex]);

        // Clicking All clears harness filters
        let click_all = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 8,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let (_, changed) = handle_mouse(&mut app, click_all, t0);
        assert!(changed);
        assert!(app.harnesses.is_empty());

        // Clicking Here toggles here_mode
        let click_here = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 42,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        let (_, changed) = handle_mouse(&mut app, click_here, t0);
        assert!(changed);
        assert!(app.here_mode);
    }
}
