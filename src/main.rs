mod yahoo;

use std::fs;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use noyalib::compat::serde_yaml::{from_str, to_string};

use yahoo::{NewsItem, Quote};
use crossterm::event::{self, Event, KeyCode};
use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen, disable_raw_mode, LeaveAlternateScreen, Clear};
use ratatui::{backend::CrosstermBackend, Terminal};
use ratatui::{layout::Rect, style::{Color, Modifier, Style}, text::{Text, Line, Span}, widgets::{Block, Borders, Table, Row, Cell, Paragraph, Clear as TuiClear}, Frame};

const REFRESH_SECS: u64 = 15;
const CONFIG_FILE: &str = "tickers.yaml";

/// The saved list of tickers, serialized to YAML.
#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    pub tickers: Vec<String>,
}

/// Quit signal shared with the background fetch thread. Unlike an `AtomicBool`,
/// it is backed by a `Condvar` so the thread's refresh sleep is interruptible:
/// pressing `q` wakes the thread immediately instead of waiting up to
/// `REFRESH_SECS` (see DECISIONS.md section 15).
#[derive(Debug, Default)]
pub struct QuitSignal {
    flag: Mutex<bool>,
    cvar: Condvar,
}

impl QuitSignal {
    /// Sets the quit flag and wakes the fetch thread.
    fn notify(&self) {
        *self.flag.lock().unwrap() = true;
        self.cvar.notify_all();
    }

    /// `true` once `notify()` has been called.
    fn is_set(&self) -> bool {
        *self.flag.lock().unwrap()
    }

    /// Waits up to `dur`; returns `false` if the quit signal fired first
    /// (the caller should then stop its loop).
    fn wait(&self, dur: Duration) -> bool {
        let guard = self.flag.lock().unwrap();
        let (guard, _) = self.cvar.wait_timeout_while(guard, dur, |f| !*f).unwrap();
        !*guard
    }
}

/// The news side panel: news items for one ticker, opened with `n`.
#[derive(Debug)]
pub struct NewsPanel {
    pub ticker: String,
    pub items: Vec<NewsItem>,
}

/// State shared between the fetch thread and the render loop.
#[derive(Debug)]
pub struct AppState {
    pub quotes: Vec<Quote>,
    pub last_update: Option<Instant>,
    pub tickers: Vec<String>,
    pub selected: usize,
    pub adding: bool,
    pub input: String,
    /// Candidates proposed when the entered ticker is not found.
    /// `None` = not in search mode.
    pub search: Option<Vec<(String, String)>>,
    pub search_selected: usize,
    pub search_query: String,
    /// Transient error shown in the footer.
    pub error: Option<String>,
    /// Symbols whose last fetch failed (shown as a warning in the footer).
    pub failed_tickers: Vec<String>,
    /// News side panel for the selected ticker (`None` = panel closed).
    pub news: Option<NewsPanel>,
    /// `true` when the news panel has the keyboard focus (toggled with Tab):
    /// Up/Down then move the news selection instead of the ticker table.
    pub news_focus: bool,
    /// Index of the selected news item while the panel is focused.
    pub news_selected: usize,
    /// Index of the news item shown in the bottom detail panel (`Space`).
    pub news_detail: Option<usize>,
}

impl AppState {
    pub fn new(tickers: Vec<String>) -> Self {
        Self {
            quotes: Vec::new(),
            last_update: None,
            tickers,
            selected: 0,
            adding: false,
            input: String::new(),
            search: None,
            search_selected: 0,
            search_query: String::new(),
            error: None,
            failed_tickers: Vec::new(),
            news: None,
            news_focus: false,
            news_selected: 0,
            news_detail: None,
        }
    }
}

/// Load the saved tickers from the YAML file (if it exists).
fn load_config() -> Vec<String> {
    match fs::read_to_string(CONFIG_FILE) {
        Ok(content) => from_str::<Config>(&content).ok().map(|c| c.tickers).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Save the tickers list to the YAML file.
fn save_config(tickers: &[String]) {
    let config = Config { tickers: tickers.to_vec() };
    match to_string(&config) {
        Ok(yaml) => {
            if let Err(e) = fs::write(CONFIG_FILE, &yaml) {
                eprintln!("Error writing {}: {}", CONFIG_FILE, e);
            }
        }
        Err(e) => eprintln!("Error serializing {}: {}", CONFIG_FILE, e),
    }
}

/// Deduplicates the tickers list (case-insensitive), preserving order.
fn dedupe_tickers(tickers: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tickers
        .into_iter()
        .filter(|t| seen.insert(t.to_uppercase()))
        .collect()
}

/// Formats a volume as e.g. "16.6M" / "1.2B" / "842K".
fn format_volume(v: f64) -> String {
    if v >= 1e9 {
        format!("{:.2}B", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.2}M", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.1}K", v / 1e3)
    } else {
        format!("{:.0}", v)
    }
}

/// Formats an optional price with fixed decimals, "—" if absent.
fn format_opt(v: Option<f64>, digits: usize) -> String {
    match v {
        Some(x) => format!("{:.prec$}", x, prec = digits),
        None => "—".to_string(),
    }
}

/// Truncates a string to at most `max` characters, appending an ellipsis when cut.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{}\u{2026}", cut)
    }
}

/// Formats a Unix timestamp as an age, e.g. "2h ago" / "3d ago".
fn format_age(ts: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = (now - ts).max(0);
    if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86400)
    }
}

/// Build a reqwest blocking client with the required User-Agent and a request
/// timeout, so a hanging Yahoo response cannot freeze the app (see DECISIONS.md §11).
fn make_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(yahoo::USER_AGENT)
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

/// Fetches quotes for the current tickers and updates the shared state.
/// The lock is released while the network request runs. Never aborted
/// (called from the UI thread and from key handlers).
fn fetch_and_update(state: &Arc<Mutex<AppState>>) {
    let tickers = {
        let guard = state.lock().unwrap();
        guard.tickers.clone()
    };
    let client = make_client();
    let result = yahoo::fetch(&client, &tickers, || false);
    let mut guard = state.lock().unwrap();
    guard.quotes = result.quotes;
    guard.failed_tickers = result.failed;
    guard.last_update = Some(Instant::now());
}

/// Handles a key event. Returns `true` if the application should quit.
fn handle_key(state: &Arc<Mutex<AppState>>, quit: &Arc<QuitSignal>, code: KeyCode) -> bool {
    let mut guard = state.lock().unwrap();

    // Search mode (ticker not found -> candidate selection) takes precedence.
    if guard.search.is_some() {
        match code {
            KeyCode::Up => {
                if guard.search_selected > 0 {
                    guard.search_selected -= 1;
                }
            }
            KeyCode::Down => {
                if let Some(cands) = &guard.search {
                    let n = cands.len();
                    if guard.search_selected + 1 < n {
                        guard.search_selected += 1;
                    }
                }
            }
            KeyCode::Enter => {
                let chosen = guard.search.as_ref().unwrap()[guard.search_selected].0.clone();
                guard.search = None;
                guard.error = None;
                guard.adding = false;
                guard.input.clear();
                if !guard.tickers.contains(&chosen) {
                    guard.tickers.push(chosen);
                }
                guard.selected = guard.tickers.len() - 1;
                drop(guard);
                fetch_and_update(state);
            }
            KeyCode::Esc => {
                guard.search = None;
            }
            _ => {}
        }
        return false;
    }

    guard.error = None;

    match code {
        KeyCode::Char('q') => {
            // Save the tickers to the YAML file before exiting.
            save_config(&guard.tickers);
            quit.notify();
            return true;
        }
        KeyCode::Char('r') if !guard.adding => {
            drop(guard);
            fetch_and_update(state);
        }
        KeyCode::Char('a') if !guard.adding => {
            guard.adding = true;
            guard.input.clear();
        }
        KeyCode::Char('n') if !guard.adding => {
            // Fetch the selected ticker's news and open (or replace) the side panel.
            // Synchronous fetch, like `r` (see DECISIONS.md sections 1 and 12).
            let sym = guard.tickers.get(guard.selected).cloned();
            match sym {
                Some(sym) => {
                    drop(guard);
                    let client = make_client();
                    match yahoo::fetch_news(&client, &sym) {
                        Some(items) => {
                            let mut guard = state.lock().unwrap();
                            if items.is_empty() {
                                guard.news = None;
                                guard.error = Some(format!("No news found for {}", sym));
                            } else {
                                guard.news = Some(NewsPanel { ticker: sym, items });
                                guard.error = None;
                            }
                            // Reset the panel navigation state on a fresh fetch.
                            guard.news_focus = false;
                            guard.news_selected = 0;
                            guard.news_detail = None;
                        }
                        None => {
                            let mut guard = state.lock().unwrap();
                            guard.news = None;
                            guard.error = Some(format!("Failed to fetch news for {}", sym));
                        }
                    }
                }
                None => {}
            }
        }
        // When the news panel is focused (Tab), Up/Down move the news list
        // instead of the ticker table.
        KeyCode::Down if guard.news_focus => {
            if let Some(panel) = &guard.news {
                let n = panel.items.len();
                if guard.news_selected + 1 < n {
                    guard.news_selected += 1;
                }
            }
        }
        KeyCode::Up if guard.news_focus => {
            if guard.news_selected > 0 {
                guard.news_selected -= 1;
            }
        }
        KeyCode::Down => {
            if !guard.adding && !guard.tickers.is_empty() {
                guard.selected = (guard.selected + 1).min(guard.tickers.len() - 1);
            }
        }
        KeyCode::Up => {
            if !guard.adding && guard.selected > 0 {
                guard.selected -= 1;
            }
        }
        KeyCode::Tab => {
            // Toggle the keyboard focus between the ticker table and the news panel.
            if guard.news.is_some() {
                guard.news_focus = !guard.news_focus;
            }
        }
        KeyCode::Char(' ') => {
            // Open the bottom detail panel for the selected news item
            // (only while the news panel is focused).
            if guard.news_focus {
                if let Some(panel) = &guard.news {
                    let idx = guard.news_selected.min(panel.items.len().saturating_sub(1));
                    guard.news_detail = Some(idx);
                }
            }
        }
        KeyCode::Char('d') if !guard.adding => {
            if !guard.tickers.is_empty() {
                let idx = guard.selected.min(guard.tickers.len().saturating_sub(1));
                guard.tickers.remove(idx);
                guard.selected = guard.selected.min(guard.tickers.len().saturating_sub(1));
                // The news panel may reference the deleted ticker: close it.
                guard.news = None;
                guard.news_focus = false;
                guard.news_selected = 0;
                guard.news_detail = None;
                drop(guard);
                fetch_and_update(state);
            }
        }
        KeyCode::Enter => {
            if guard.adding && !guard.input.trim().is_empty() {
                let ticker = guard.input.trim().to_uppercase();
                guard.adding = false;
                guard.input.clear();
                drop(guard);

                // Probe the entered ticker.
                let client = make_client();
                let probe = yahoo::fetch(&client, std::slice::from_ref(&ticker), || false);
                if !probe.quotes.is_empty() {
                    let mut guard = state.lock().unwrap();
                    if !guard.tickers.contains(&ticker) {
                        guard.tickers.push(ticker);
                    }
                    guard.selected = guard.tickers.len() - 1;
                    drop(guard);
                    fetch_and_update(state);
                } else {
                    // Ticker not found: propose candidates based on the input.
                    let candidates = yahoo::search_by_name(&client, &ticker).unwrap_or_default();
                    let mut guard = state.lock().unwrap();
                    let mut seen = std::collections::HashSet::new();
                    let deduped: Vec<(String, String)> = candidates
                        .into_iter()
                        .filter(|(sym, _)| seen.insert(sym.clone()))
                        .collect();
                    if deduped.is_empty() {
                        guard.error = Some(format!("Unknown ticker '{}' — no candidates found", ticker));
                    } else {
                        guard.search = Some(deduped);
                        guard.search_selected = 0;
                        guard.search_query = ticker;
                    }
                }
            }
        }
        KeyCode::Esc => {
            // Esc closes one layer at a time: news detail -> news focus ->
            // news panel -> add mode.
            if guard.news_detail.take().is_some() {
                // close the bottom article detail
            } else if guard.news_focus {
                guard.news_focus = false;
            } else if guard.news.take().is_some() {
                // close the news side panel
            } else {
                guard.adding = false;
                guard.input.clear();
            }
        }
        KeyCode::Char(c) => {
            if guard.adding {
                guard.input.push(c);
            }
        }
        KeyCode::Backspace => {
            if guard.adding {
                guard.input.pop();
            }
        }
        _ => {}
    }

    false
}

fn main() {
    // Load the saved tickers from the YAML file (if it exists).
    let mut tickers = load_config();
    // CLI arguments are appended to the saved list.
    tickers.extend(std::env::args().skip(1));
    // If the list is empty, use the default tickers.
    if tickers.is_empty() {
        tickers = yahoo::DEFAULT_TICKERS.iter().map(|s| s.to_string()).collect();
    }
    // Remove duplicate tickers (case-insensitive), preserving order.
    tickers = dedupe_tickers(tickers);

    let state = Arc::new(Mutex::new(AppState::new(tickers.clone())));
    let quit = Arc::new(QuitSignal::default());

    // Background fetch thread: refreshes quotes every REFRESH_SECS.
    let state_clone = Arc::clone(&state);
    let quit_clone = Arc::clone(&quit);
    let handle = thread::spawn(move || {
        let client = make_client();
        loop {
            // Interruptible sleep: `q` wakes the thread immediately instead of
            // waiting for the full REFRESH_SECS (clean, fast exit).
            if !quit_clone.wait(Duration::from_secs(REFRESH_SECS)) {
                break;
            }
            // Clone tickers from the shared state (short lock).
            let tickers = {
                let guard = state_clone.lock().unwrap();
                guard.tickers.clone()
            };
            // The quit flag is also checked between two tickers, so an exit
            // never waits for the whole sequential fetch to complete.
            let result = yahoo::fetch(&client, &tickers, || quit_clone.is_set());
            // A fetch aborted by the quit signal must not overwrite the state
            // with partial data (we are exiting anyway).
            if !result.aborted {
                let mut guard = state_clone.lock().unwrap();
                guard.quotes = result.quotes;
                guard.failed_tickers = result.failed;
                guard.last_update = Some(Instant::now());
            }
        }
    });

    // Terminal initialization.
    enable_raw_mode().unwrap();
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout())).unwrap();
    crossterm::execute!(std::io::stdout(), EnterAlternateScreen, Clear(crossterm::terminal::ClearType::All)).unwrap();

    // Initial synchronous fetch so the table is populated immediately.
    fetch_and_update(&state);
    {
        let mut guard = state.lock().unwrap();
        if guard.quotes.is_empty() && !guard.tickers.is_empty() {
            guard.error = Some("Failed to fetch quotes (network?)".to_string());
        }
    }

    // Main loop: rendering + keyboard events.
    loop {
        terminal.draw(|f| render(f, &state)).unwrap();

        if event::poll(Duration::from_millis(100)).unwrap() {
            if let Event::Key(key) = event::read().unwrap() {
                if handle_key(&state, &quit, key.code) {
                    break;
                }
            }
        }
    }

    // Terminal cleanup: re-create a stdout handle for cleanup commands.
    disable_raw_mode().unwrap();
    crossterm::execute!(std::io::stdout(), LeaveAlternateScreen, Clear(crossterm::terminal::ClearType::All)).unwrap();

    handle.join().unwrap();
}

/// Centered rectangle of `w` x `h` cells within `area`.
fn centered_rect(w: u16, h: u16, area: Rect) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn render(frame: &mut Frame, state: &Mutex<AppState>) {
    let guard = state.lock().unwrap();
    let quotes = guard.quotes.clone();
    let selected_ticker = guard.tickers.get(guard.selected).cloned();

    // Layout: table at the top, ticker details box, optional article detail
    // panel (Space), footer at the bottom.
    let size = frame.area();
    let footer_height: u16 = 1;
    let article_open = guard.news_detail.is_some() && size.height >= 12;
    let article_height: u16 = if article_open {
        9.min(size.height.saturating_sub(footer_height + 7))
    } else {
        0
    };
    let details_height: u16 = 6.min(size.height.saturating_sub(footer_height + 1 + article_height));
    let footer_area = Rect::new(0, size.height.saturating_sub(footer_height), size.width, footer_height);
    let article_area = Rect::new(0, footer_area.y.saturating_sub(article_height), size.width, article_height);
    let details_area = Rect::new(0, article_area.y.saturating_sub(details_height), size.width, details_height);
    let table_area = Rect::new(0, 0, size.width, details_area.y);

    // When the news panel is open and the terminal is wide enough, split the
    // top area: table on the left, news panel on the right.
    let news_width: u16 = if guard.news.is_some() && size.width >= 100 {
        (size.width / 3).max(30)
    } else {
        0
    };
    let (table_area, news_area) = if news_width > 0 {
        (
            Rect::new(0, 0, size.width - news_width, table_area.height),
            Rect::new(size.width - news_width, 0, news_width, table_area.height),
        )
    } else {
        (table_area, Rect::default())
    };

    // Widget for the quotes table.
    let table = Table::new(
        quotes.iter().map(|q| {
            let is_selected = selected_ticker.as_deref() == Some(q.symbol.as_str());
            let ticker_text = if is_selected {
                format!("> {}", q.symbol)
            } else {
                q.symbol.clone()
            };
            Row::new([
                Cell::new(ticker_text).style(
                    if is_selected {
                        Style::default().fg(Color::Black).bg(Color::LightBlue).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Cyan)
                    }
                ),
                Cell::new(format!("{:.2}", q.price)).style(Style::default().fg(Color::White)),
                Cell::new(format!("{:.2}", q.previous_close)).style(Style::default().fg(Color::Gray)),
                Cell::new(format!("{:+.2}", q.delta())).style(
                    if q.delta() >= 0.0 {
                        Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    }
                ),
                Cell::new(format!("{:+.2}%", q.pct())).style(
                    if q.pct() >= 0.0 {
                        Style::default().fg(Color::Green)
                    } else {
                        Style::default().fg(Color::Red)
                    }
                ),
            ])
        }).collect::<Vec<_>>(),
        [12, 12, 12, 12, 12],
    )
    .header(Row::new([
        Cell::new("Ticker").style(Style::default().fg(Color::LightBlue)),
        Cell::new("Price").style(Style::default().fg(Color::LightBlue)),
        Cell::new("Close").style(Style::default().fg(Color::LightBlue)),
        Cell::new("Δ").style(Style::default().fg(Color::LightBlue)),
        Cell::new("Δ%").style(Style::default().fg(Color::LightBlue)),
    ]))
    .block(Block::default().borders(Borders::ALL).title("Stock prices — Yahoo Finance"));

    frame.render_widget(table, table_area);

    // News side panel (opened with `n`): a list of titles, rendered to the
    // right of the table. Tab focuses it (yellow border), Up/Down move the
    // selection (highlighted row), Space opens the bottom article detail.
    if news_width > 0 {
        if let Some(panel) = &guard.news {
            let focused = guard.news_focus;
            let block = Block::default()
                .borders(Borders::ALL)
                .title(if focused {
                    format!("News \u{2014} {} [\u{2191}/\u{2193}: move, Space: detail]", panel.ticker)
                } else {
                    format!("News \u{2014} {} (Tab: focus)", panel.ticker)
                })
                .border_style(if focused {
                    Style::default().fg(Color::LightYellow)
                } else {
                    Style::default()
                })
                .style(Style::default().bg(Color::Black));

            let inner = news_width.saturating_sub(2) as usize;
            let mut lines: Vec<Line> = Vec::new();
            for (i, item) in panel.items.iter().enumerate() {
                let selected = focused && i == guard.news_selected;
                let marker = if selected { ">" } else { " " };
                lines.push(Line::from(vec![
                    Span::raw(format!("{}{:>2}. ", marker, i + 1)).style(
                        Style::default().fg(Color::LightBlue).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(truncate(&item.title, inner.saturating_sub(5))).style(
                        if selected {
                            Style::default().fg(Color::Black).bg(Color::LightBlue).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(Color::White)
                        },
                    ),
                ]));
                let meta = match (&item.publisher, item.publish_time) {
                    (Some(p), Some(ts)) => format!("{} \u{2014} {}", p, format_age(ts)),
                    (Some(p), None) => p.clone(),
                    (None, Some(ts)) => format_age(ts),
                    (None, None) => String::new(),
                };
                lines.push(Line::from(Span::raw(format!("    {}", meta))).style(Style::default().fg(Color::Gray)));
            }
            if lines.is_empty() {
                lines.push(Line::from(Span::raw("No news found")).style(Style::default().fg(Color::Gray)));
            }

            // `.wrap()` wraps long titles inside the panel instead of clipping.
            frame.render_widget(Paragraph::new(Text::from(lines)).wrap(ratatui::widgets::Wrap { trim: true }).block(block), news_area);
        }
    }

    // Bottom article detail panel (Space while the news panel is focused).
    if article_height > 0 {
        if let (Some(idx), Some(panel)) = (guard.news_detail, &guard.news) {
            if let Some(item) = panel.items.get(idx) {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!("Article {}+1/{} (Esc: close)", idx + 1, panel.items.len()))
                    .style(Style::default().bg(Color::Black));

                let meta = match (&item.publisher, item.publish_time) {
                    (Some(p), Some(ts)) => format!("{} \u{2014} {}", p, format_age(ts)),
                    (Some(p), None) => p.clone(),
                    (None, Some(ts)) => format_age(ts),
                    (None, None) => String::new(),
                };
                let mut lines: Vec<Line> = Vec::new();
                lines.push(Line::from(Span::styled(
                    item.title.clone(),
                    Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(Span::raw(meta)).style(Style::default().fg(Color::Gray)));
                if let Some(summary) = &item.summary {
                    lines.push(Line::from(Span::raw(summary.clone())).style(Style::default().fg(Color::White)));
                }
                if let Some(link) = &item.link {
                    lines.push(Line::from(Span::styled(
                        link.clone(),
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
                    )));
                }

                frame.render_widget(
                    Paragraph::new(Text::from(lines)).wrap(ratatui::widgets::Wrap { trim: true }).block(block),
                    article_area,
                );
            }
        }
    }

    // Details box for the selected ticker.
    if details_height >= 3 {
        let quote = selected_ticker
            .as_ref()
            .and_then(|sym| quotes.iter().find(|q| q.symbol == *sym));
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!("Details — {}", selected_ticker.as_deref().unwrap_or("—")))
            .style(Style::default().bg(Color::Black));

        let lines: Vec<Line> = match quote {
            Some(q) => vec![
                Line::from(vec![
                    Span::raw(format!("Open {:>10}  |  Prev Close {:>10}", format_opt(q.open, 2), format!("{:.2}", q.previous_close))).style(Style::default().fg(Color::Gray)),
                ]),
                Line::from(vec![
                    Span::raw(format!("High {:>10}  |  Low {:>10}", format_opt(q.day_high, 2), format_opt(q.day_low, 2))).style(Style::default().fg(Color::Gray)),
                ]),
                Line::from(vec![
                    Span::raw(format!("Volume {:>10}", format_volume(q.volume.unwrap_or(0.0)))).style(Style::default().fg(Color::Gray)),
                ]),
                Line::from(vec![
                    Span::raw(format!("52w High {:>10}  |  52w Low {:>10}", format_opt(q.fifty_two_high, 2), format_opt(q.fifty_two_low, 2))).style(Style::default().fg(Color::Gray)),
                ]),
            ],
            None => vec![Line::from(Span::raw("No data (fetch failed or ticker not found)").style(Style::default().fg(Color::Red)))],
        };

        frame.render_widget(Paragraph::new(Text::from(lines)).block(block), details_area);
    }

    // Footer: error message, input prompt (add mode), search hints or key hints.
    if let Some(err) = &guard.error {
        frame.render_widget(
            Text::from(format!("  ⚠ {}", err)).style(Style::default().fg(Color::Red)),
            footer_area,
        );
    } else if guard.adding {
        frame.render_widget(
            Paragraph::new(format!("Ticker to add: {} (Enter: confirm, Esc: cancel)", guard.input))
                .style(Style::default().fg(Color::LightYellow)),
            footer_area,
        );
    } else if guard.search.is_some() {
        frame.render_widget(
            Text::from("↑/↓: move | Enter: select | Esc: cancel")
                .style(Style::default().fg(Color::LightYellow)),
            footer_area,
        );
    } else {
        let mut text = String::new();
        text.push_str("q: quit | r: refresh | a: add | n: news | d: delete | \u{2191}/\u{2193}: move | ");
        if guard.news.is_some() {
            text.push_str("Tab: focus news | Space: detail | ");
        }
        if !guard.failed_tickers.is_empty() {
            // Some tickers failed during the last fetch: show them instead of the timestamp.
            text.push_str(&format!("⚠ No data for: {}", guard.failed_tickers.join(", ")));
        } else {
            match guard.last_update {
                Some(t) => {
                    let elapsed = t.elapsed().as_secs();
                    text.push_str(&format!("Last update {}s ago", elapsed));
                }
                None => text.push_str("No update (loading...)"),
            }
        }
        frame.render_widget(
            Text::from(text).style(Style::default().fg(Color::LightYellow)),
            footer_area,
        );
    }

    // Search popup: candidate selection overlay.
    if let Some(candidates) = &guard.search {
        let height = (candidates.len() as u16 + 2).min(size.height);
        let width = 80.min(size.width);
        let area = centered_rect(width, height, size);

        frame.render_widget(TuiClear, area);

        let title = format!("Select ticker for '{}'", guard.search_query);
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .style(Style::default().bg(Color::Black));

        let lines: Vec<Line> = candidates.iter().enumerate().map(|(i, (sym, name))| {
            let style = if i == guard.search_selected {
                Style::default().fg(Color::Black).bg(Color::LightBlue).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            Line::from(vec![Span::raw(format!(" {}  {:<12}{}", i + 1, sym, name)).style(style)])
        }).collect();

        let paragraph = Paragraph::new(Text::from(lines)).block(block);
        frame.render_widget(paragraph, area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noyalib::compat::serde_yaml::{from_str, to_string};

    #[test]
    fn config_yaml_roundtrip() {
        let config = Config { tickers: vec!["AAPL".to_string(), "MSFT".to_string()] };
        let yaml = to_string(&config).unwrap();
        let parsed: Config = from_str(&yaml).unwrap();
        assert_eq!(parsed.tickers, config.tickers);
    }
}
