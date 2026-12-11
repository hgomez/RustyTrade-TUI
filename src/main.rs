mod analysis;
mod yahoo;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use noyalib::compat::serde_yaml::{from_str, to_string};
use serde::{Deserialize, Serialize};

use crossterm::event::{self, Event, KeyCode};
use crossterm::terminal::{
    Clear, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Cell, Clear as TuiClear, Paragraph, Row, Table},
};
use ratatui::{Terminal, backend::CrosstermBackend};
use yahoo::{NewsItem, Quote};

const REFRESH_SECS: u64 = 15;
const CONFIG_FILE: &str = "tickers.yaml";

/// The saved list of tickers, serialized to YAML.
#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    pub tickers: Vec<String>,
}

/// Period displayed by the chart panel (opened with `g`, switched with `1`–`8`
/// and `c` for a custom start/end range).
#[derive(Debug, Clone, PartialEq)]
pub enum ChartPeriod {
    D1,
    D5,
    M1,
    M6,
    Ytd,
    Y1,
    Y5,
    Max,
    /// Custom range, dates stored as "YYYY-MM-DD" strings.
    Custom {
        start: String,
        end: String,
    },
}

impl ChartPeriod {
    /// Short label shown in the chart panel title.
    pub fn label(&self) -> &'static str {
        match self {
            ChartPeriod::D1 => "1D",
            ChartPeriod::D5 => "5D",
            ChartPeriod::M1 => "1M",
            ChartPeriod::M6 => "6M",
            ChartPeriod::Ytd => "YTD",
            ChartPeriod::Y1 => "1Y",
            ChartPeriod::Y5 => "5Y",
            ChartPeriod::Max => "MAX",
            ChartPeriod::Custom { .. } => "CUSTOM",
        }
    }

    /// `true` when the period shows intraday data (timestamps carry a time).
    pub fn is_intraday(&self) -> bool {
        matches!(self, ChartPeriod::D1 | ChartPeriod::D5)
    }

    /// Maps the period to a Yahoo chart window. `Custom` dates are expected
    /// to be valid "YYYY-MM-DD" strings (validated on input); `None` means
    /// the dates could not be parsed.
    pub fn spec(&self) -> Option<yahoo::ChartSpec> {
        let spec = match self {
            ChartPeriod::D1 => yahoo::ChartSpec::Range {
                interval: "5m",
                range: "1d",
            },
            ChartPeriod::D5 => yahoo::ChartSpec::Range {
                interval: "30m",
                range: "5d",
            },
            ChartPeriod::M1 => yahoo::ChartSpec::Range {
                interval: "1d",
                range: "1mo",
            },
            ChartPeriod::M6 => yahoo::ChartSpec::Range {
                interval: "1d",
                range: "6mo",
            },
            ChartPeriod::Ytd => {
                // Year-to-date: from Jan 1st of the current year to now.
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let (year, _, _) = civil_from_days(now.div_euclid(86400));
                let jan1 = days_from_civil(year, 1, 1) * 86400;
                yahoo::ChartSpec::Custom {
                    period1: jan1,
                    period2: now,
                }
            }
            ChartPeriod::Y1 => yahoo::ChartSpec::Range {
                interval: "1d",
                range: "1y",
            },
            ChartPeriod::Y5 => yahoo::ChartSpec::Range {
                interval: "1d",
                range: "5y",
            },
            // Monthly bars keep the MAX series small enough to downsample.
            ChartPeriod::Max => yahoo::ChartSpec::Range {
                interval: "1mo",
                range: "max",
            },
            ChartPeriod::Custom { start, end } => {
                let (Some(p1), Some(p2)) = (parse_ymd(start), parse_ymd(end)) else {
                    return None;
                };
                yahoo::ChartSpec::Custom {
                    period1: p1 * 86400,
                    period2: (p2 + 1) * 86400,
                }
            }
        };
        Some(spec)
    }
}

/// The chart side panel for one ticker, opened with `g`.
#[derive(Debug)]
pub struct ChartPanel {
    pub ticker: String,
    pub period: ChartPeriod,
    /// Price history points (empty until the fetch completes or fails).
    pub points: Vec<yahoo::ChartPoint>,
    /// Ephemeral analysis toggles (DECISIONS.md §18-21): support/resistance
    /// levels (`s`), trend channel (`t`), candlestick patterns (`p`),
    /// chart-pattern figures (`f`), moving averages (`m`), Bollinger bands
    /// (`b`), Ichimoku (`i`), RSI pane (`r`), MACD pane (`x`), volume
    /// histogram (`v`), Fibonacci retracements (`F`). All off by
    /// default, kept when the period or ticker changes, never persisted.
    pub show_levels: bool,
    pub show_channel: bool,
    pub show_patterns: bool,
    pub show_figures: bool,
    pub show_ma: bool,
    pub show_bollinger: bool,
    pub show_ichimoku: bool,
    pub show_rsi: bool,
    pub show_macd: bool,
    pub show_volume: bool,
    pub show_fib: bool,
}

/// Stage of the custom date-range edition (`c` key while the chart is open).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ChartCustomStage {
    /// Typing the start date.
    Start,
    /// Typing the end date.
    End,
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
    /// `true` while typing the name of a list to save (`S` key); the typed
    /// name is stored in `input`.
    pub saving: bool,
    /// Saved `.rtt` list names while the file browser is open (`l` key):
    /// `None` = browser closed.
    pub file_browser: Option<Vec<String>>,
    /// Index of the selected file in the browser popup.
    pub file_browser_selected: usize,
    /// Transient success message shown in the footer.
    pub message: Option<String>,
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
    /// `true` when the news panel has the keyboard focus (cycled with Tab):
    /// Up/Down then move the news selection instead of the ticker table.
    pub news_focus: bool,
    /// `true` when the chart panel has the keyboard focus (cycled with Tab,
    /// DECISIONS.md §22): Left/Right then move the candle cursor instead of
    /// the ticker table selection.
    pub chart_focus: bool,
    /// Candle index under the chart cursor (clamped to the fetched series).
    pub chart_cursor: usize,
    /// Index of the selected news item while the panel is focused.
    pub news_selected: usize,
    /// Index of the news item shown in the bottom detail panel (`Space`).
    pub news_detail: Option<usize>,
    /// Chart panel for one ticker (`None` = panel closed, toggled with `g`).
    pub chart: Option<ChartPanel>,
    /// `Some(..)` while the custom chart range is being typed (`c` key).
    pub chart_custom_stage: Option<ChartCustomStage>,
    /// Start date being typed for the custom range ("YYYY-MM-DD").
    pub chart_custom_start: String,
    /// End date being typed for the custom range ("YYYY-MM-DD").
    pub chart_custom_end: String,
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
            saving: false,
            file_browser: None,
            file_browser_selected: 0,
            message: None,
            search: None,
            search_selected: 0,
            search_query: String::new(),
            error: None,
            failed_tickers: Vec::new(),
            news: None,
            news_focus: false,
            chart_focus: false,
            chart_cursor: 0,
            news_selected: 0,
            news_detail: None,
            chart: None,
            chart_custom_stage: None,
            chart_custom_start: String::new(),
            chart_custom_end: String::new(),
        }
    }
}

/// Load the saved tickers from the YAML file (if it exists).
fn load_config() -> Vec<String> {
    match fs::read_to_string(CONFIG_FILE) {
        Ok(content) => from_str::<Config>(&content)
            .ok()
            .map(|c| c.tickers)
            .unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Save the tickers list to the YAML file.
fn save_config(tickers: &[String]) {
    let config = Config {
        tickers: tickers.to_vec(),
    };
    match to_string(&config) {
        Ok(yaml) => {
            if let Err(e) = fs::write(CONFIG_FILE, &yaml) {
                eprintln!("Error writing {}: {}", CONFIG_FILE, e);
            }
        }
        Err(e) => eprintln!("Error serializing {}: {}", CONFIG_FILE, e),
    }
}

/// Directory holding the named ticker lists (`.rtt` files):
/// `$XDG_CONFIG_HOME/rustytrade/lists`, falling back to
/// `~/.config/rustytrade/lists`. Created on demand when the first list is
/// saved.
fn lists_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("rustytrade").join("lists")
}

/// Names of the saved `.rtt` lists (extension included), sorted
/// alphabetically. Empty when the directory does not exist yet.
fn list_rtt_files(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.to_lowercase().ends_with(".rtt"))
        .collect();
    names.sort();
    names
}

/// Normalizes a typed list name: trims it, rejects empty names and path
/// separators, and appends the `.rtt` extension when missing. `None` when
/// the name is invalid.
fn sanitize_list_name(input: &str) -> Option<String> {
    let name = input.trim();
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return None;
    }
    if name.to_lowercase().ends_with(".rtt") {
        Some(name.to_string())
    } else {
        Some(format!("{name}.rtt"))
    }
}

/// Loads a named ticker list from a `.rtt` YAML file. Tickers are trimmed and
/// uppercased, empty entries dropped, duplicates removed (case-insensitive).
fn load_list_file(path: &Path) -> Result<Vec<String>, String> {
    let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let config: Config = from_str(&content).map_err(|e| e.to_string())?;
    let tickers: Vec<String> = config
        .tickers
        .into_iter()
        .map(|t| t.trim().to_uppercase())
        .filter(|t| !t.is_empty())
        .collect();
    Ok(dedupe_tickers(tickers))
}

/// Saves a ticker list to a `.rtt` YAML file, creating the parent directory
/// if needed.
fn save_list_file(path: &Path, tickers: &[String]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let config = Config {
        tickers: tickers.to_vec(),
    };
    let yaml = to_string(&config).map_err(|e| e.to_string())?;
    fs::write(path, yaml).map_err(|e| e.to_string())?;
    Ok(())
}

/// Deduplicates the tickers list (case-insensitive), preserving order.
fn dedupe_tickers(tickers: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tickers
        .into_iter()
        .filter(|t| seen.insert(t.to_uppercase()))
        .collect()
}

/// Base table width: Ticker (12) + Price / Δ / Δ% (10 each) + borders (2).
const TABLE_BASE_WIDTH: u16 = 12 + 10 * 3 + 2;

/// Number of optional detail columns (10 cells each) that fit in a table of
/// `width` columns, out of `total` available.
fn fit_optional_columns(width: u16, total: usize) -> usize {
    ((width.saturating_sub(TABLE_BASE_WIDTH)) / 10).min(total as u16) as usize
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

/// Days since the Unix epoch for a proleptic Gregorian date
/// (Howard Hinnant's `days_from_civil` algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (m + 9) % 12; // [0, 11], March = 0
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

/// Inverse of [`days_from_civil`]: (year, month, day) for a day count.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153; // [0, 11], March = 0
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// Parses a "YYYY-MM-DD" date into days since the Unix epoch.
/// Returns `None` if the format is invalid or the date out of range.
fn parse_ymd(s: &str) -> Option<i64> {
    let mut parts = s.split('-');
    let year: i64 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .filter(|p: &i64| *p >= 1900)?;
    let month: i64 = parts.next().and_then(|p| p.parse().ok())?;
    let day: i64 = parts.next().and_then(|p| p.parse().ok())?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(year, month, day))
}

/// Short label for an intermediate tick of the chart axis, adapted to the
/// series span: "HH:MM" for intraday data, "MM-DD" for spans up to ~4 months,
/// "YYYY-MM" for longer spans.
fn axis_tick_label(ts: i64, intraday: bool, span_secs: i64) -> String {
    if intraday {
        let rem = ts.rem_euclid(86400);
        return format!("{:02}:{:02}", rem / 3600, (rem % 3600) / 60);
    }
    let (y, m, d) = civil_from_days(ts.div_euclid(86400));
    if span_secs <= 120 * 86400 {
        format!("{:02}-{:02}", m, d)
    } else {
        format!("{:04}-{:02}", y, m)
    }
}

/// Formats a Unix timestamp as "YYYY-MM-DD" (or "YYYY-MM-DD HH:MM" when
/// `intraday`). Used for the chart date axis.
fn format_ts(ts: i64, intraday: bool) -> String {
    let days = ts.div_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    if !intraday {
        return format!("{:04}-{:02}-{:02}", y, m, d);
    }
    let rem = ts.rem_euclid(86400);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m,
        d,
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// Reduces a series to at most `target` points by averaging consecutive
/// buckets, so a long history (e.g. MAX) still fits the terminal width.
fn downsample(values: &[f64], target: usize) -> Vec<f64> {
    if values.len() <= target || target == 0 {
        return values.to_vec();
    }
    let bucket = values.len() as f64 / target as f64;
    (0..target)
        .map(|i| {
            let start = (i as f64 * bucket) as usize;
            let end = (((i + 1) as f64 * bucket) as usize)
                .max(start + 1)
                .min(values.len());
            values[start..end].iter().sum::<f64>() / (end - start) as f64
        })
        .collect()
}

/// Rasterizes `values` (spread evenly across the grid width, scaled between
/// `lo` and `hi`) into a dot grid of `gw` x `gh` sub-cells with straight-line
/// segment fill.
fn dot_grid(values: &[f64], gw: usize, gh: usize, lo: f64, hi: f64) -> Vec<Vec<bool>> {
    let n = values.len();
    let mut grid = vec![vec![false; gw]; gh];
    let mut prev: Option<(f64, f64)> = None;
    for (i, v) in values.iter().enumerate() {
        // Spread the points across the full grid width.
        let x = if n > 1 {
            i as f64 * (gw - 1) as f64 / (n - 1) as f64
        } else {
            0.0
        };
        let y = if hi > lo {
            (gh - 1) as f64 * (1.0 - (v - lo) / (hi - lo))
        } else {
            (gh - 1) as f64 / 2.0 // flat series: draw in the middle
        };
        raster_segment(&mut grid, prev, (x, y));
        prev = Some((x, y));
    }
    grid
}

/// Fills the straight-line segment from `prev` to `next` into the dot grid.
fn raster_segment(grid: &mut [Vec<bool>], prev: Option<(f64, f64)>, next: (f64, f64)) {
    let Some((px, py)) = prev else { return };
    let (gw, gh) = (grid[0].len(), grid.len());
    let (dx, dy) = (next.0 - px, next.1 - py);
    let steps = dx.abs().max(dy.abs()).ceil() as usize;
    for s in 0..=steps.max(1) {
        let t = s as f64 / steps.max(1) as f64;
        let cx = (px + dx * t).round().clamp(0.0, (gw - 1) as f64) as usize;
        let cy = (py + dy * t).round().clamp(0.0, (gh - 1) as f64) as usize;
        grid[cy][cx] = true;
    }
}

/// Packs a dot grid into braille characters (0x2800 base): `width` x `height`
/// cells, each holding a 2x4 grid of dots.
#[cfg(test)]
fn pack_braille(grid: &[Vec<bool>], width: usize, height: usize) -> Vec<String> {
    // Left column dots (top to bottom): 1,2,3,7 -> 0x01,0x02,0x04,0x40.
    // Right column dots (top to bottom): 4,5,6,8 -> 0x08,0x10,0x20,0x80.
    const LEFT_BITS: [u32; 4] = [0x01, 0x02, 0x04, 0x40];
    const RIGHT_BITS: [u32; 4] = [0x08, 0x10, 0x20, 0x80];
    let mut out = Vec::with_capacity(height);
    for cy in 0..height {
        let mut line = String::with_capacity(width);
        for cx in 0..width {
            let mut bits = 0u32;
            for r in 0..4 {
                if grid[cy * 4 + r][cx * 2] {
                    bits |= LEFT_BITS[r];
                }
                if grid[cy * 4 + r][cx * 2 + 1] {
                    bits |= RIGHT_BITS[r];
                }
            }
            line.push(char::from_u32(0x2800 + bits).unwrap_or(' '));
        }
        out.push(line);
    }
    out
}

/// Renders `values` as a braille line chart of `width` x `height` cells
/// (each cell holds a 2x4 grid of dots, giving 2*width x 4*height samples).
/// Points are spread across the full width; the series is scaled between its
/// min and max. Returns one string per cell row. Kept for the unit tests —
/// the chart panel itself draws through `ChartCanvas`.
#[cfg(test)]
fn braille_chart(values: &[f64], width: u16, height: u16) -> Vec<String> {
    let (width, height) = (width as usize, height as usize);
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let values = downsample(values, width * 2);
    if values.len() < 2 {
        return Vec::new();
    }
    let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    pack_braille(
        &dot_grid(&values, width * 2, height * 4, min, max),
        width,
        height,
    )
}

/// A cell grid of (char, style) pairs: the price line is drawn as braille in
/// a single colour, while the analysis overlays (levels, channel, patterns —
/// DECISIONS.md §18) carry their own colours on top of it.
struct ChartCanvas {
    w: usize,
    h: usize,
    cells: Vec<(char, Style)>,
}

impl ChartCanvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            cells: vec![(char::from_u32(0x2800).unwrap(), Style::default()); w * h],
        }
    }

    /// Writes `ch` with `style` at cell (x, y) when in bounds.
    fn put(&mut self, x: usize, y: usize, ch: char, style: Style) {
        if x < self.w && y < self.h {
            self.cells[y * self.w + x] = (ch, style);
        }
    }

    /// The raw cells (row-major), for the rendering tests.
    #[cfg(test)]
    fn cells(&self) -> &[(char, Style)] {
        &self.cells
    }

    /// Packs a dot grid into braille characters; blank dots never overwrite
    /// cells already set (later layers keep their glyphs).
    fn put_grid(&mut self, grid: &[Vec<bool>], style: Style) {
        const LEFT_BITS: [u32; 4] = [0x01, 0x02, 0x04, 0x40];
        const RIGHT_BITS: [u32; 4] = [0x08, 0x10, 0x20, 0x80];
        for cy in 0..self.h {
            for cx in 0..self.w {
                let mut bits = 0u32;
                for r in 0..4 {
                    let row = &grid[cy * 4 + r];
                    if row[cx * 2] {
                        bits |= LEFT_BITS[r];
                    }
                    if row[cx * 2 + 1] {
                        bits |= RIGHT_BITS[r];
                    }
                }
                if bits != 0 {
                    self.put(
                        cx,
                        cy,
                        char::from_u32(0x2800 + bits).unwrap_or('\u{2800}'),
                        style,
                    );
                }
            }
        }
    }

    /// The canvas as one `Line` per cell row (runs of equal style merged).
    fn lines(&self) -> Vec<Line<'_>> {
        (0..self.h)
            .map(|y| {
                let mut line = Line::default();
                let mut run = String::new();
                let mut style = self.cells[y * self.w].1;
                for x in 0..self.w {
                    let (ch, s) = self.cells[y * self.w + x];
                    if s != style && !run.is_empty() {
                        line.spans
                            .push(Span::styled(std::mem::take(&mut run), style));
                        style = s;
                    }
                    run.push(ch);
                }
                if !run.is_empty() {
                    line.spans.push(Span::styled(run, style));
                }
                line
            })
            .collect()
    }
}

/// Maps a price to its sub-row in a `gh`-row dot grid (top = `hi`, bottom =
/// `lo`; a flat scale draws in the middle).
fn price_to_subrow(price: f64, gh: usize, lo: f64, hi: f64) -> usize {
    if gh == 0 {
        return 0;
    }
    if hi > lo {
        ((gh - 1) as f64 * (1.0 - (price - lo) / (hi - lo)))
            .round()
            .clamp(0.0, (gh - 1) as f64) as usize
    } else {
        (gh - 1) / 2
    }
}

/// Draws the downsampled close line into the canvas.
fn draw_price_line(canvas: &mut ChartCanvas, values: &[f64], lo: f64, hi: f64, style: Style) {
    let ds = downsample(values, canvas.w * 2);
    if ds.len() < 2 {
        return;
    }
    canvas.put_grid(&dot_grid(&ds, canvas.w * 2, canvas.h * 4, lo, hi), style);
}

/// Draws the support/resistance levels as full-width horizontal rules
/// (DECISIONS.md §18): one `─` cell per column in the level's colour.
fn draw_levels(canvas: &mut ChartCanvas, levels: &[analysis::Level], lo: f64, hi: f64) {
    let gh = canvas.h * 4;
    for level in levels {
        let y = price_to_subrow(level.price, gh, lo, hi) / 4;
        if y >= canvas.h {
            continue;
        }
        let color = if level.support {
            Color::LightGreen
        } else {
            Color::LightRed
        };
        let style = Style::default().fg(color).add_modifier(Modifier::DIM);
        for x in 0..canvas.w {
            canvas.put(x, y, '\u{2500}', style);
        }
    }
}

/// Draws the trend channel: the mid line (magenta) plus the rails at the
/// extreme residuals (dark gray), sampled once per sub-column.
fn draw_channel(
    canvas: &mut ChartCanvas,
    channel: &analysis::TrendChannel,
    n: usize,
    lo: f64,
    hi: f64,
) {
    if n == 0 || canvas.w == 0 {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    // The three channel lines, sampled once per sub-column (index
    // interpolated so long series stay smooth).
    let index_at = |x: usize| -> f64 {
        if gw > 1 {
            x as f64 * (n - 1) as f64 / (gw - 1) as f64
        } else {
            0.0
        }
    };
    for (line, style) in [
        (
            analysis::TrendChannel::upper as fn(&analysis::TrendChannel, f64) -> f64,
            Style::default().fg(Color::DarkGray),
        ),
        (
            analysis::TrendChannel::mid,
            Style::default().fg(Color::Magenta),
        ),
        (
            analysis::TrendChannel::lower,
            Style::default().fg(Color::DarkGray),
        ),
    ] {
        let values: Vec<f64> = (0..gw).map(|x| line(channel, index_at(x))).collect();
        canvas.put_grid(&dot_grid(&values, gw, gh, lo, hi), style);
    }
}

/// Draws the candlestick pattern markers (DECISIONS.md §18): `▲` on the
/// close for a bullish pattern, `▼` for a bearish one.
fn draw_patterns(
    canvas: &mut ChartCanvas,
    events: &[analysis::PatternEvent],
    points: &[yahoo::ChartPoint],
    lo: f64,
    hi: f64,
) {
    let n = points.len();
    if n == 0 || canvas.w == 0 {
        return;
    }
    let gw = canvas.w * 2;
    let gh = canvas.h * 4;
    for ev in events {
        let x = ev.index as f64 * (gw - 1) as f64 / (n - 1).max(1) as f64;
        let y = price_to_subrow(points[ev.index].close, gh, lo, hi);
        let (ch, style) = if ev.kind.bullish() {
            (
                '\u{25B2}',
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                '\u{25BC}',
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            )
        };
        canvas.put((x / 2.0) as usize, y / 4, ch, style);
    }
}

/// Rasterizes an (index, price) polyline into the canvas as a dotted line
/// (straight segments between the vertices).
fn draw_polyline(
    canvas: &mut ChartCanvas,
    pts: &[(usize, f64)],
    n: usize,
    lo: f64,
    hi: f64,
    style: Style,
) {
    if pts.len() < 2 || canvas.w == 0 {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    let grid = polyline_grid(pts, n, gw, gh, lo, hi);
    canvas.put_grid(&grid, style);
}

/// Rasterizes an (index, price) polyline (straight segments between the
/// vertices) into a standalone `gh`-row dot grid, mapping indices onto the
/// `gw` sub-columns and prices onto the [lo, hi] scale.
fn polyline_grid(
    pts: &[(usize, f64)],
    n: usize,
    gw: usize,
    gh: usize,
    lo: f64,
    hi: f64,
) -> Vec<Vec<bool>> {
    let mut grid = vec![vec![false; gw]; gh];
    if gw == 0 || gh == 0 {
        return grid;
    }
    let mut prev: Option<(f64, f64)> = None;
    for &(index, price) in pts {
        let x = index as f64 * (gw - 1) as f64 / (n - 1).max(1) as f64;
        let y = price_to_subrow(price, gh, lo, hi) as f64;
        raster_segment(&mut grid, prev, (x, y));
        prev = Some((x, y));
    }
    grid
}

/// The defined values of an `Option<f64>` series as (index, value) points.
fn option_points(values: &[Option<f64>]) -> Vec<(usize, f64)> {
    values
        .iter()
        .enumerate()
        .filter_map(|(i, v)| v.map(|v| (i, v)))
        .collect()
}

/// Strokes one `Option<f64>` series (indicator lines) as a dotted polyline.
fn draw_option_line(
    canvas: &mut ChartCanvas,
    values: &[Option<f64>],
    n: usize,
    lo: f64,
    hi: f64,
    style: Style,
) {
    let pts = option_points(values);
    if pts.len() < 2 || canvas.w == 0 {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    let grid = polyline_grid(&pts, n, gw, gh, lo, hi);
    canvas.put_grid(&grid, style);
}

/// A faint dotted horizontal rule at `value` on the [lo, hi] scale (RSI
/// 30/70 zone lines, MACD zero line).
#[allow(clippy::needless_range_loop)] // pixel-grid drawing: indexed writes
fn draw_hline(canvas: &mut ChartCanvas, value: f64, lo: f64, hi: f64, style: Style) {
    if canvas.w == 0 || canvas.h == 0 {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    let y = price_to_subrow(value, gh, lo, hi);
    let mut grid = vec![vec![false; gw]; gh];
    for x in 0..gw {
        grid[y][x] = true;
    }
    canvas.put_grid(&grid, style);
}

/// Faintly fills the cells between two `Option<f64>` series (Bollinger
/// envelope, Ichimoku cloud), one sub-column per screen column so the fill
/// stays continuous even on long series.
#[allow(clippy::needless_range_loop)] // pixel-grid drawing: indexed writes
fn fill_between(
    canvas: &mut ChartCanvas,
    first: &[Option<f64>],
    second: &[Option<f64>],
    n: usize,
    lo: f64,
    hi: f64,
    style: Style,
) {
    if canvas.w == 0 || canvas.h == 0 {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    let mut grid = vec![vec![false; gw]; gh];
    for cx in 0..gw {
        let i = (cx as f64 * (n - 1) as f64 / (gw - 1).max(1) as f64).round() as usize;
        let (Some(a), Some(b)) = (
            first.get(i).copied().flatten(),
            second.get(i).copied().flatten(),
        ) else {
            continue;
        };
        let y_a = price_to_subrow(a, gh, lo, hi);
        let y_b = price_to_subrow(b, gh, lo, hi);
        for y in y_a.min(y_b)..=y_a.max(y_b) {
            grid[y][cx] = true;
        }
    }
    canvas.put_grid(&grid, style);
}

/// Draws the moving averages (DECISIONS.md §20): SMA 20 (blue), SMA 50
/// (cyan), SMA 200 (light blue — longer period = more opaque), EMA 12/26 in
/// gray (fainter than the SMAs), plus a bold marker dot on every golden
/// (light green) / death (light red) SMA 50 × SMA 200 cross.
#[allow(clippy::too_many_arguments)] // one pass over the six MA series + crosses
fn draw_moving_averages(
    canvas: &mut ChartCanvas,
    sma20: &[Option<f64>],
    sma50: &[Option<f64>],
    sma200: &[Option<f64>],
    ema12: &[Option<f64>],
    ema26: &[Option<f64>],
    crosses: &[(usize, analysis::MaCross)],
    points: &[yahoo::ChartPoint],
    n: usize,
    lo: f64,
    hi: f64,
) {
    draw_option_line(
        canvas,
        sma200,
        n,
        lo,
        hi,
        Style::default().fg(Color::LightBlue),
    );
    draw_option_line(canvas, sma50, n, lo, hi, Style::default().fg(Color::Cyan));
    draw_option_line(canvas, sma20, n, lo, hi, Style::default().fg(Color::Blue));
    draw_option_line(
        canvas,
        ema26,
        n,
        lo,
        hi,
        Style::default().fg(Color::DarkGray),
    );
    draw_option_line(canvas, ema12, n, lo, hi, Style::default().fg(Color::Gray));
    for (index, cross) in crosses {
        let (ch, style) = if cross.is_bullish() {
            (
                '\u{25CF}',
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            (
                '\u{25CF}',
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            )
        };
        let x = (*index as f64 * (canvas.w * 2 - 1) as f64 / (n - 1).max(1) as f64 / 2.0).round()
            as usize;
        let y = price_to_subrow(points[*index].close, canvas.h * 4, lo, hi) / 4;
        canvas.put(x, y, ch, style);
    }
}

/// Draws the Bollinger bands (DECISIONS.md §20): the envelope filled faintly
/// with dark-gray dots, the three lines stroked (upper/lower yellow, middle
/// cyan — it is the 20-period SMA).
fn draw_bollinger(canvas: &mut ChartCanvas, bb: &analysis::Bollinger, n: usize, lo: f64, hi: f64) {
    fill_between(
        canvas,
        &bb.upper,
        &bb.lower,
        n,
        lo,
        hi,
        Style::default().fg(Color::DarkGray),
    );
    draw_option_line(
        canvas,
        &bb.upper,
        n,
        lo,
        hi,
        Style::default().fg(Color::Yellow),
    );
    draw_option_line(
        canvas,
        &bb.middle,
        n,
        lo,
        hi,
        Style::default().fg(Color::Cyan),
    );
    draw_option_line(
        canvas,
        &bb.lower,
        n,
        lo,
        hi,
        Style::default().fg(Color::Yellow),
    );
}

/// Draws the Ichimoku cloud (DECISIONS.md §20): the area between spans A and
/// B filled faintly (light green when A is above B, light red otherwise),
/// spans stroked, plus the Tenkan (light cyan), Kijun (light magenta) and
/// Chikou (gray) lines.
#[allow(clippy::needless_range_loop)] // pixel-grid drawing: indexed writes
fn draw_ichimoku(canvas: &mut ChartCanvas, ichi: &analysis::Ichimoku, n: usize, lo: f64, hi: f64) {
    // Cloud fill: pick the fill colour per column from which span leads.
    if canvas.w > 0 && canvas.h > 0 {
        let (gw, gh) = (canvas.w * 2, canvas.h * 4);
        let mut grid_up = vec![vec![false; gw]; gh];
        let mut grid_down = vec![vec![false; gw]; gh];
        for cx in 0..gw {
            let i = (cx as f64 * (n - 1) as f64 / (gw - 1).max(1) as f64).round() as usize;
            let (Some(a), Some(b)) = (
                ichi.span_a.get(i).copied().flatten(),
                ichi.span_b.get(i).copied().flatten(),
            ) else {
                continue;
            };
            let y_a = price_to_subrow(a, gh, lo, hi);
            let y_b = price_to_subrow(b, gh, lo, hi);
            let grid = if a >= b { &mut grid_up } else { &mut grid_down };
            for y in y_a.min(y_b)..=y_a.max(y_b) {
                grid[y][cx] = true;
            }
        }
        canvas.put_grid(&grid_up, Style::default().fg(Color::LightGreen));
        canvas.put_grid(&grid_down, Style::default().fg(Color::LightRed));
    }
    draw_option_line(
        canvas,
        &ichi.span_b,
        n,
        lo,
        hi,
        Style::default().fg(Color::LightRed),
    );
    draw_option_line(
        canvas,
        &ichi.span_a,
        n,
        lo,
        hi,
        Style::default().fg(Color::LightGreen),
    );
    draw_option_line(
        canvas,
        &ichi.chikou,
        n,
        lo,
        hi,
        Style::default().fg(Color::Gray),
    );
    draw_option_line(
        canvas,
        &ichi.kijun,
        n,
        lo,
        hi,
        Style::default().fg(Color::LightMagenta),
    );
    draw_option_line(
        canvas,
        &ichi.tenkan,
        n,
        lo,
        hi,
        Style::default().fg(Color::LightCyan),
    );
}

/// Draws the RSI pane (DECISIONS.md §20): the Wilder RSI on its own 0–100
/// scale with dim 30/70 zone lines.
fn draw_rsi_pane(canvas: &mut ChartCanvas, rsi: &[Option<f64>], n: usize) {
    draw_hline(
        canvas,
        30.0,
        0.0,
        100.0,
        Style::default().fg(Color::DarkGray),
    );
    draw_hline(
        canvas,
        70.0,
        0.0,
        100.0,
        Style::default().fg(Color::DarkGray),
    );
    draw_option_line(canvas, rsi, n, 0.0, 100.0, Style::default().fg(Color::Cyan));
}

/// Draws the MACD pane (DECISIONS.md §20): the histogram around a dim zero
/// line (green positive, red negative) on a symmetric scale, plus the MACD
/// line (cyan) and the signal line (light yellow).
#[allow(clippy::needless_range_loop)] // pixel-grid drawing: indexed writes
fn draw_macd_pane(canvas: &mut ChartCanvas, series: &analysis::MacdSeries, n: usize) {
    if canvas.w == 0 || canvas.h == 0 {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    // Symmetric scale over every defined value.
    let mut bound = 0.0_f64;
    for v in series
        .line
        .iter()
        .chain(series.signal.iter())
        .chain(series.histogram.iter())
        .flatten()
    {
        bound = bound.max(v.abs());
    }
    let bound = if bound > 0.0 { bound } else { 1.0 };
    draw_hline(
        canvas,
        0.0,
        -bound,
        bound,
        Style::default().fg(Color::DarkGray),
    );
    // Histogram bars from the zero line to the value.
    let zero = price_to_subrow(0.0, gh, -bound, bound);
    let mut up = vec![vec![false; gw]; gh];
    let mut down = vec![vec![false; gw]; gh];
    for i in 0..n.min(series.histogram.len()) {
        let Some(v) = series.histogram[i] else {
            continue;
        };
        let x = (i as f64 * (gw - 1) as f64 / (n - 1).max(1) as f64).round() as usize;
        let y = price_to_subrow(v, gh, -bound, bound);
        let grid = if v >= 0.0 { &mut up } else { &mut down };
        for row in zero.min(y)..=zero.max(y) {
            grid[row][x] = true;
        }
    }
    canvas.put_grid(&up, Style::default().fg(Color::Green));
    canvas.put_grid(&down, Style::default().fg(Color::Red));
    draw_option_line(
        canvas,
        &series.line,
        n,
        -bound,
        bound,
        Style::default().fg(Color::Cyan),
    );
    draw_option_line(
        canvas,
        &series.signal,
        n,
        -bound,
        bound,
        Style::default().fg(Color::LightYellow),
    );
}

/// Draws the chart-pattern figures (DECISIONS.md §19): each outline polyline
/// is traced with dots in its direction colour (light green bullish, light
/// red bearish, light yellow direction-neutral) and the secondary line
/// (neckline, triangle boundary) in dark gray.
fn draw_figures(
    canvas: &mut ChartCanvas,
    figures: &[analysis::FigureMatch],
    n: usize,
    lo: f64,
    hi: f64,
) {
    for fig in figures {
        let color = if fig.kind.is_bullish() {
            Color::LightGreen
        } else if fig.kind.is_bearish() {
            Color::LightRed
        } else {
            Color::LightYellow
        };
        draw_polyline(canvas, &fig.points, n, lo, hi, Style::default().fg(color));
        if !fig.secondary.is_empty() {
            draw_polyline(
                canvas,
                &fig.secondary,
                n,
                lo,
                hi,
                Style::default().fg(Color::DarkGray),
            );
        }
    }
}

/// Draws the volume histogram (DECISIONS.md §21): one bar per candle in the
/// bottom `VOLUME_BAND_PCT` of the price plot — the volume is not price-
/// scaled, so it shares the plot's x alignment instead of getting its own
/// pane. Green on an up close, red on a down close, dimmed (the braille
/// canvas has no alpha channel, `DIM` is the closest equivalent) and scaled
/// to the series' maximum. Must be drawn *before* the price line so the line
/// keeps its glyph on top.
#[allow(clippy::needless_range_loop)] // pixel-grid drawing: indexed writes
fn draw_volume_histogram(canvas: &mut ChartCanvas, hist: &analysis::VolumeHistogram) {
    if canvas.w == 0 || canvas.h == 0 || hist.is_empty() {
        return;
    }
    let (gw, gh) = (canvas.w * 2, canvas.h * 4);
    // The band sits at the bottom of the plot's sub-rows.
    let band = (gh as f64 * analysis::VOLUME_BAND_PCT).round() as usize;
    let band = band.clamp(1, gh);
    let base = gh - 1;
    let top = base - (band - 1).max(1);
    // One bar per candle, 60 % of the x step between two candles and at
    // least one sub-column wide, so a long series still draws columns.
    let n = hist.bars.len().max(1);
    let step = gw as f64 / n as f64;
    let width = ((step * analysis::VOLUME_BAR_WIDTH_PCT).round() as usize).max(1);
    let mut up = vec![vec![false; gw]; gh];
    let mut down = vec![vec![false; gw]; gh];
    for (i, bar) in hist.bars.iter().enumerate() {
        if bar.volume <= 0.0 {
            continue;
        }
        let x = ((i as f64 + 0.5) * step).round() as usize;
        let x0 = x.saturating_sub(width / 2).min(gw.saturating_sub(width));
        let x1 = (x0 + width).min(gw);
        // Height proportional to the volume over the series' maximum, at
        // least one sub-row so a tiny volume still reads as a bar.
        let max_h = (base - top).max(1);
        let height = ((bar.volume / hist.max) * max_h as f64).round() as usize;
        let height = height.clamp(1, max_h);
        let grid = if bar.up { &mut up } else { &mut down };
        for row in (base - height + 1)..=base {
            for col in x0..x1 {
                grid[row][col] = true;
            }
        }
    }
    canvas.put_grid(
        &up,
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::DIM),
    );
    canvas.put_grid(
        &down,
        Style::default().fg(Color::Red).add_modifier(Modifier::DIM),
    );
}

/// Draws the Fibonacci retracements (DECISIONS.md §21): full-width horizontal
/// rules in the channel hue (magenta), the 50 % level slightly stronger (the
/// other two dimmed) — same machinery as the support/resistance levels.
fn draw_fib_levels(canvas: &mut ChartCanvas, levels: &[analysis::FibLevel], lo: f64, hi: f64) {
    let gh = canvas.h * 4;
    for level in levels {
        let y = price_to_subrow(level.price, gh, lo, hi) / 4;
        if y >= canvas.h {
            continue;
        }
        let style = if (level.ratio - 0.5).abs() < 1e-9 {
            Style::default().fg(Color::Magenta)
        } else {
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::DIM)
        };
        for x in 0..canvas.w {
            canvas.put(x, y, '\u{2500}', style);
        }
    }
}

/// The candle index shown by the chart cursor, clamped to the fetched series
/// (`None` on an empty series). The cursor survives period and ticker changes,
/// which replace the series, so it is clamped on every use instead of being
/// tracked at each mutation.
fn chart_cursor_index(points: &[yahoo::ChartPoint], cursor: usize) -> Option<usize> {
    if points.is_empty() {
        None
    } else {
        Some(cursor.min(points.len() - 1))
    }
}

/// Repoints the open chart panel to the currently selected ticker, keeping
/// its period (date settings) intact. Returns `true` when the panel switched
/// ticker (the caller should then `refresh_chart`).
fn chart_follows_selection(guard: &mut MutexGuard<AppState>) -> bool {
    // Compute the target symbol under an immutable borrow first, then mutate
    // (avoids E0502 overlapping borrows, see AGENTS.md §6).
    let target = guard
        .chart
        .as_ref()
        .zip(guard.tickers.get(guard.selected))
        .filter(|(panel, sym)| panel.ticker != **sym)
        .map(|(_, sym)| sym.clone());
    let Some(target) = target else { return false };
    if let Some(panel) = &mut guard.chart {
        panel.ticker = target;
        panel.points.clear();
    }
    true
}

/// Fetches the chart series for the open chart panel (ticker + period) and
/// stores the points. Called after opening the panel, switching period,
/// changing the selected ticker, or a manual refresh (`r`).
fn refresh_chart(state: &Arc<Mutex<AppState>>) {
    // Snapshot the panel identity under a short lock, fetch outside it.
    let (ticker, spec) = {
        let guard = state.lock().unwrap();
        match guard.chart.as_ref() {
            Some(panel) if guard.chart_custom_stage.is_none() => {
                (panel.ticker.clone(), panel.period.spec())
            }
            _ => return,
        }
    };
    let Some(spec) = spec else {
        let mut guard = state.lock().unwrap();
        guard.error = Some("Invalid custom dates (expected YYYY-MM-DD)".to_string());
        return;
    };
    let client = make_client();
    let points = yahoo::fetch_chart(&client, &ticker, &spec);
    let mut guard = state.lock().unwrap();
    if let Some(panel) = &mut guard.chart {
        match points {
            Some(pts) if pts.len() >= 2 => {
                panel.points = pts;
                guard.error = None;
            }
            Some(_) => {
                panel.points.clear();
                guard.error = Some(format!("No chart data for {}", ticker));
            }
            None => {
                panel.points.clear();
                guard.error = Some(format!("Failed to fetch chart for {}", ticker));
            }
        }
    }
}

/// Renders the chart panel: a braille line chart, the enabled analysis
/// overlays (levels `s`, channel `t`, patterns `p` — DECISIONS.md §18), an
/// optional pattern strip and a date axis line. When the chart has the
/// keyboard focus, its border turns yellow and a crosshair marks the cursor
/// candle (`cursor`: `None` = no crosshair, e.g. no data yet).
fn render_chart(
    frame: &mut Frame,
    area: Rect,
    panel: &ChartPanel,
    cursor: Option<usize>,
    focused: bool,
) {
    let mut title = format!(
        " Chart \u{2014} {} [{}] ",
        panel.ticker,
        panel.period.label()
    );
    if panel.points.len() >= 2 {
        let min = panel
            .points
            .iter()
            .map(|p| p.close)
            .fold(f64::INFINITY, f64::min);
        let max = panel
            .points
            .iter()
            .map(|p| p.close)
            .fold(f64::NEG_INFINITY, f64::max);
        title.push_str(&format!("min {:.2} / max {:.2}", min, max));
    }
    if focused {
        // Focused (Tab): the candle cursor is live, so the hints move into the
        // border like the news panel's.
        title.push_str(" [\u{2190}/\u{2192}: move] ");
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .title_style(Style::default().fg(Color::LightBlue))
        .border_style(if focused {
            Style::default().fg(Color::LightYellow)
        } else {
            Style::default()
        })
        .style(Style::default().bg(Color::Black));

    if panel.points.len() < 2 || area.height < 4 || area.width < 12 {
        let msg = if area.height < 4 || area.width < 12 {
            "Chart too small".to_string()
        } else if panel.points.is_empty() {
            "No chart data".to_string()
        } else {
            "Not enough data points".to_string()
        };
        frame.render_widget(
            Paragraph::new(msg)
                .style(Style::default().fg(Color::Gray))
                .block(block),
            area,
        );
        return;
    }

    let values: Vec<f64> = panel.points.iter().map(|p| p.close).collect();
    let n = values.len();

    // Mathematical indicators (DECISIONS.md §20): computed once per render
    // when their toggle is on (the series are short — a recomputation costs
    // less than a memo). Oscillators get their own panes below the plot.
    let sma20 = panel.show_ma.then(|| analysis::sma(&values, 20));
    let sma50 = panel.show_ma.then(|| analysis::sma(&values, 50));
    let sma200 = panel.show_ma.then(|| analysis::sma(&values, 200));
    let ema12 = panel.show_ma.then(|| analysis::ema(&values, 12));
    let ema26 = panel.show_ma.then(|| analysis::ema(&values, 26));
    let crosses = match (&sma50, &sma200) {
        (Some(fast), Some(slow)) => analysis::ma_crosses(fast, slow),
        _ => Vec::new(),
    };
    let bollinger = panel
        .show_bollinger
        .then(|| analysis::bollinger(&values, 20, 2.0));
    let ichimoku = panel
        .show_ichimoku
        .then(|| analysis::ichimoku(&panel.points));
    let rsi = panel.show_rsi.then(|| analysis::rsi(&values, 14));
    let macd = panel.show_macd.then(|| analysis::macd(&values, 12, 26, 9));
    // Volume histogram and Fibonacci retracements (DECISIONS.md §21): the
    // histogram rides the price plot's bottom band (it is not price-scaled),
    // the retracement grid rides the price scale.
    let volume = panel
        .show_volume
        .then(|| analysis::volume_histogram(&panel.points));
    let fib = panel
        .show_fib
        .then(|| analysis::fibonacci_retracements(&panel.points))
        .flatten();

    // Price scale: closes only by default; widened to the wick extremes when
    // an analysis anchored on them is on (levels, channel, figures — their
    // anchors can sit outside the close range). Pattern markers ride the same
    // scale on the closes.
    let mut lo = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let mut hi = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    if panel.show_levels
        || panel.show_channel
        || panel.show_figures
        || panel.show_ma
        || panel.show_bollinger
        || panel.show_ichimoku
        || panel.show_fib
    {
        for p in &panel.points {
            lo = lo.min(p.low);
            hi = hi.max(p.high);
        }
    }

    // Analyses (DECISIONS.md §18-19): detected once per render. The strip
    // merges the latest candlestick patterns and figures, newest first
    // (DECISIONS.md §19), and reserves one extra row above the axis.
    let pattern_events = if panel.show_patterns {
        analysis::detect_patterns(&panel.points)
    } else {
        Vec::new()
    };
    let figures = if panel.show_figures {
        analysis::chart_patterns(&panel.points)
    } else {
        Vec::new()
    };
    // (anchor index, label, direction: Some(true) bullish, Some(false)
    // bearish, None neutral), newest first.
    let mut strip_items: Vec<(usize, String, Option<bool>)> = pattern_events
        .iter()
        .map(|ev| {
            (
                ev.index,
                ev.kind.label().to_string(),
                Some(ev.kind.bullish()),
            )
        })
        .collect();
    for fig in &figures {
        let dir = if fig.kind.is_bullish() {
            Some(true)
        } else if fig.kind.is_bearish() {
            Some(false)
        } else {
            None
        };
        strip_items.push((fig.end, fig.kind.label().to_string(), dir));
    }
    strip_items.sort_by_key(|(index, _, _)| std::cmp::Reverse(*index));
    strip_items.truncate(3);
    let strip_rows = u16::from(!strip_items.is_empty());
    // Oscillator panes (DECISIONS.md §20): a muted title row + 3 canvas rows
    // each; the readout row lists the latest value of every enabled
    // indicator. Both are reserved inside the bordered box.
    const PANE_ROWS: u16 = 4;
    let pane_rows = PANE_ROWS * u16::from(panel.show_rsi) + PANE_ROWS * u16::from(panel.show_macd);
    let readout_rows = u16::from(
        panel.show_ma
            || panel.show_bollinger
            || panel.show_ichimoku
            || panel.show_rsi
            || panel.show_macd
            || panel.show_volume
            || panel.show_fib,
    );
    let chart_height = (area.height - 2).saturating_sub(1 + strip_rows + pane_rows + readout_rows);
    let chart_width = area.width.saturating_sub(2);

    // Build the cell canvas: the price line first, then the overlays on top.
    let color = if values.last().unwrap() >= values.first().unwrap() {
        Color::Green
    } else {
        Color::Red
    };
    let mut canvas = ChartCanvas::new(chart_width as usize, chart_height as usize);
    // Oscillator panes: separate canvases, declared here so their `Line`s
    // (which borrow the cells) outlive the drawing blocks below.
    let mut rsi_pane = ChartCanvas::new(chart_width as usize, PANE_ROWS as usize - 1);
    let mut macd_pane = ChartCanvas::new(chart_width as usize, PANE_ROWS as usize - 1);
    // The volume histogram goes first (DECISIONS.md §21): drawn under the
    // close line, whose dots keep their glyph on top of it.
    if let Some(hist) = &volume {
        draw_volume_histogram(&mut canvas, hist);
    }
    draw_price_line(&mut canvas, &values, lo, hi, Style::default().fg(color));
    if let Some(bb) = &bollinger {
        draw_bollinger(&mut canvas, bb, n, lo, hi);
    }
    if let Some(ichi) = &ichimoku {
        draw_ichimoku(&mut canvas, ichi, n, lo, hi);
    }
    if panel.show_ma {
        let empty: Vec<Option<f64>> = Vec::new();
        draw_moving_averages(
            &mut canvas,
            sma20.as_deref().unwrap_or(&empty),
            sma50.as_deref().unwrap_or(&empty),
            sma200.as_deref().unwrap_or(&empty),
            ema12.as_deref().unwrap_or(&empty),
            ema26.as_deref().unwrap_or(&empty),
            &crosses,
            &panel.points,
            n,
            lo,
            hi,
        );
    }
    if panel.show_levels {
        let pivots = analysis::swing_pivots(&panel.points, analysis::PIVOT_LOOKBACK);
        let levels = analysis::support_resistance_levels(&panel.points, &pivots);
        draw_levels(&mut canvas, &levels, lo, hi);
    }
    if panel.show_channel
        && let Some(channel) = analysis::trend_channel(&panel.points)
    {
        draw_channel(&mut canvas, &channel, panel.points.len(), lo, hi);
    }
    if panel.show_figures {
        draw_figures(&mut canvas, &figures, panel.points.len(), lo, hi);
    }
    if panel.show_patterns {
        draw_patterns(&mut canvas, &pattern_events, &panel.points, lo, hi);
    }
    if let Some(levels) = &fib {
        draw_fib_levels(&mut canvas, levels, lo, hi);
    }
    // Chart cursor (DECISIONS.md §22): a dim vertical rule on the cursor
    // candle plus a bold marker on its close, drawn last so it stays visible
    // over every overlay.
    if let Some(index) = cursor {
        // Same x mapping as the pattern markers (§18): the index spans the
        // sub-columns, then halves into a cell column.
        let x = (index as f64 * (canvas.w as f64 * 2.0 - 1.0) / (n - 1).max(1) as f64 / 2.0)
            .round()
            .clamp(0.0, (canvas.w.saturating_sub(1)) as f64) as usize;
        let rule = Style::default().fg(Color::DarkGray);
        for y in 0..canvas.h {
            canvas.put(x, y, '\u{2502}', rule);
        }
        let y = price_to_subrow(panel.points[index].close, canvas.h * 4, lo, hi) / 4;
        canvas.put(
            x,
            y,
            '\u{25CF}',
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        );
    }
    let mut lines: Vec<Line> = canvas.lines();

    // Oscillator panes (DECISIONS.md §20): each on its own canvas below the
    // price plot, same width and x alignment.
    if let Some(rsi) = &rsi {
        let latest = rsi.iter().rev().find_map(|v| *v);
        let zone = match latest {
            Some(v) if v >= 70.0 => Color::LightRed,
            Some(v) if v <= 30.0 => Color::LightGreen,
            _ => Color::Gray,
        };
        let mut title = vec![Span::styled(" RSI (14)", Style::default().fg(Color::Gray))];
        if let Some(v) = latest {
            title.push(Span::styled(format!(" {v:.1}"), Style::default().fg(zone)));
        }
        lines.push(Line::from(title));
        draw_rsi_pane(&mut rsi_pane, rsi, n);
        lines.extend(rsi_pane.lines());
    }
    if let Some(macd) = &macd {
        let latest = macd.line.iter().rev().find_map(|v| *v);
        let signal = macd.signal.iter().rev().find_map(|v| *v);
        let mut title = vec![Span::styled(
            " MACD (12,26,9)",
            Style::default().fg(Color::Gray),
        )];
        if let (Some(m), Some(s)) = (latest, signal) {
            title.push(Span::styled(
                format!(" {m:.2} / {s:.2}"),
                Style::default().fg(Color::Gray),
            ));
        }
        lines.push(Line::from(title));
        draw_macd_pane(&mut macd_pane, macd, n);
        lines.extend(macd_pane.lines());
    }

    // Pattern strip: the latest detections (candlestick patterns + figures),
    // newest first, colour-coded bullish/bearish/neutral (DECISIONS.md §19).
    if strip_rows > 0 {
        let intraday = panel.period.is_intraday();
        let span = panel.points[panel.points.len() - 1].timestamp - panel.points[0].timestamp;
        let mut spans = vec![Span::styled("Patterns: ", Style::default().fg(Color::Gray))];
        for (i, (index, label, dir)) in strip_items.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" \u{00b7} ", Style::default().fg(Color::Gray)));
            }
            let fg = match dir {
                Some(true) => Color::Green,
                Some(false) => Color::Red,
                None => Color::Gray,
            };
            spans.push(Span::styled(
                format!(
                    "{} {}",
                    label,
                    axis_tick_label(panel.points[*index].timestamp, intraday, span)
                ),
                Style::default().fg(fg),
            ));
        }
        lines.push(Line::from(spans));
    }

    // Date axis: start label on the left, end label + last price on the
    // right, plus evenly spaced intermediate ticks (real data points) when
    // the width allows — roughly one label per 18 columns, up to 6.
    let intraday = panel.period.is_intraday();
    let first_ts = panel.points[0].timestamp;
    let last_ts = panel.points[panel.points.len() - 1].timestamp;
    let left = format_ts(first_ts, intraday);
    let right = format!(
        "{}  {:>8.2}",
        format_ts(last_ts, intraday),
        values[values.len() - 1]
    );
    let width = chart_width as usize;
    let mut buf = vec![' '; width];
    // Writes `text` into the buffer starting at `pos` (clamped), returns the
    // end cursor so intermediate labels never overlap the previous ones.
    let put = |buf: &mut Vec<char>, text: &str, pos: usize| -> usize {
        let len = text.chars().count();
        let start = pos.min(width.saturating_sub(len));
        for (i, c) in text.chars().enumerate() {
            if start + i < width {
                buf[start + i] = c;
            }
        }
        start + len
    };
    let mut cursor = put(&mut buf, &left, 0);
    // The end label (+ last price) owns the right edge: keep a 2-cell gap so
    // intermediate ticks never run into it.
    let right_start = width.saturating_sub(right.chars().count());
    let n_ticks = (width / 18).saturating_sub(2).min(6);
    let n_points = panel.points.len();
    for i in 1..=n_ticks {
        // Snap each tick to the nearest real data point (true trading times).
        let frac = i as f64 / (n_ticks + 1) as f64;
        let idx = (frac * (n_points - 1) as f64).round() as usize;
        let ts = panel.points[idx.min(n_points - 1)].timestamp;
        let label = axis_tick_label(ts, intraday, last_ts - first_ts);
        let len = label.chars().count();
        let start = (width as f64 * frac) as usize;
        let start = start.saturating_sub(len / 2);
        if start >= cursor && start + len + 2 <= right_start {
            cursor = put(&mut buf, &label, start);
        }
    }
    put(&mut buf, &right, right_start);
    let axis: String = buf.into_iter().collect();
    lines.push(Line::from(Span::styled(
        axis,
        Style::default().fg(Color::Gray),
    )));

    // Readout strip (DECISIONS.md §20): the latest value of every enabled
    // indicator (muted), truncated to the panel width; the latest moving-
    // average cross joins it, colour-coded.
    if readout_rows > 0 {
        let last = |s: &Option<Vec<Option<f64>>>| -> Option<f64> {
            s.as_ref().and_then(|v| v.last().copied()).flatten()
        };
        let mut items: Vec<(String, Style)> = Vec::new();
        if let Some(v) = last(&sma20) {
            items.push((format!("SMA 20 {v:.2}"), Style::default().fg(Color::Blue)));
        }
        if let Some(v) = last(&sma50) {
            items.push((format!("SMA 50 {v:.2}"), Style::default().fg(Color::Cyan)));
        }
        if let Some(v) = last(&sma200) {
            items.push((
                format!("SMA 200 {v:.2}"),
                Style::default().fg(Color::LightBlue),
            ));
        }
        if let Some(v) = last(&ema12) {
            items.push((format!("EMA 12 {v:.2}"), Style::default().fg(Color::Gray)));
        }
        if let Some(v) = last(&ema26) {
            items.push((
                format!("EMA 26 {v:.2}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if let Some(bb) = &bollinger
            && let (Some(u), Some(m), Some(l)) = (
                bb.upper.last().copied().flatten(),
                bb.middle.last().copied().flatten(),
                bb.lower.last().copied().flatten(),
            )
        {
            items.push((
                format!("BB {u:.2}/{m:.2}/{l:.2}"),
                Style::default().fg(Color::Yellow),
            ));
        }
        if let Some(ichi) = &ichimoku
            && let (Some(t), Some(k)) = (
                ichi.tenkan.last().copied().flatten(),
                ichi.kijun.last().copied().flatten(),
            )
        {
            items.push((
                format!("Ichimoku T {t:.2} / K {k:.2}"),
                Style::default().fg(Color::LightCyan),
            ));
        }
        if let Some(v) = last(&rsi) {
            items.push((format!("RSI {v:.1}"), Style::default().fg(Color::Cyan)));
        }
        if let Some(macd) = &macd
            && let (Some(m), Some(s)) = (
                macd.line.last().copied().flatten(),
                macd.signal.last().copied().flatten(),
            )
        {
            items.push((
                format!("MACD {m:.2} / {s:.2}"),
                Style::default().fg(Color::LightYellow),
            ));
        }
        if let Some((_, cross)) = crosses.last() {
            items.push((
                cross.label().to_string(),
                Style::default()
                    .fg(if cross.is_bullish() {
                        Color::Green
                    } else {
                        Color::Red
                    })
                    .add_modifier(Modifier::BOLD),
            ));
        }
        // Volume (DECISIONS.md §21): the latest candle's volume relative to
        // the series' mean — the credibility signal for breakouts. Nothing is
        // shown on a volume-less series (indices, currencies).
        if let Some(hist) = &volume
            && let Some(ratio) = hist.latest_ratio()
        {
            items.push((
                format!("Vol \u{d7}{ratio:.1}"),
                Style::default().fg(Color::Gray),
            ));
        }
        // Fibonacci retracements (DECISIONS.md §21): the three level prices.
        if let Some(levels) = &fib {
            let levels = levels
                .iter()
                .map(|l| format!("{:.1} % {:.2}", l.ratio * 100.0, l.price))
                .collect::<Vec<_>>()
                .join(" / ");
            items.push((format!("Fib {levels}"), Style::default().fg(Color::Magenta)));
        }
        // Truncate to the panel width so the row never wraps.
        let mut spans: Vec<Span> = Vec::new();
        let mut used = 0;
        for (i, (text, style)) in items.iter().enumerate() {
            let sep = if i > 0 { " · " } else { " " };
            if used + sep.chars().count() + text.chars().count() > chart_width as usize {
                break;
            }
            if i > 0 {
                spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
                used += sep.chars().count();
            }
            spans.push(Span::styled(text.clone(), *style));
            used += text.chars().count();
        }
        lines.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
}

/// Renders the small candle detail panel shown under the chart while the chart
/// has the keyboard focus (DECISIONS.md §22): the cursor candle's date, its
/// open/high/low/close and its volume, plus the move against the previous
/// candle. One bordered row, three lines tall.
fn render_candle_detail(frame: &mut Frame, area: Rect, panel: &ChartPanel, index: usize) {
    let Some(point) = panel.points.get(index) else {
        return;
    };
    let intraday = panel.period.is_intraday();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(
            " Candle {}/{} \u{2014} {} \u{2014} {} ",
            index + 1,
            panel.points.len(),
            panel.ticker,
            format_ts(point.timestamp, intraday)
        ))
        .title_style(Style::default().fg(Color::LightYellow))
        .border_style(Style::default().fg(Color::LightYellow))
        .style(Style::default().bg(Color::Black));

    // The move against the previous candle of the series (the first candle
    // has none).
    let move_ = index
        .checked_sub(1)
        .and_then(|i| panel.points.get(i))
        .map(|prev| point.close - prev.close);
    let up = point.close >= point.open;
    let close_color = if up { Color::Green } else { Color::Red };
    let label = Style::default().fg(Color::Gray);
    let mut spans = vec![
        Span::styled("O ", label),
        Span::styled(
            format!("{:.2}", point.open),
            Style::default().fg(Color::White),
        ),
        Span::raw("  "),
        Span::styled("H ", label),
        Span::styled(
            format!("{:.2}", point.high),
            Style::default().fg(Color::White),
        ),
        Span::raw("  "),
        Span::styled("L ", label),
        Span::styled(
            format!("{:.2}", point.low),
            Style::default().fg(Color::White),
        ),
        Span::raw("  "),
        Span::styled("C ", label),
        Span::styled(
            format!("{:.2}", point.close),
            Style::default().fg(close_color),
        ),
        Span::raw("  "),
        Span::styled("Vol ", label),
        Span::styled(
            format_volume(point.volume),
            Style::default().fg(Color::White),
        ),
    ];
    if let Some(delta) = move_ {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            format!("{delta:+.2}"),
            Style::default()
                .fg(if delta >= 0.0 {
                    Color::Green
                } else {
                    Color::Red
                })
                .add_modifier(Modifier::BOLD),
        ));
    }
    // The volume of index/currency series reads 0: hide the field then.
    if point.volume <= 0.0 {
        spans.truncate(11);
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans))
            .style(Style::default().bg(Color::Black))
            .block(block),
        area,
    );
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
                let chosen = guard.search.as_ref().unwrap()[guard.search_selected]
                    .0
                    .clone();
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

    // File browser (load mode, `l` key) takes precedence while open.
    if guard.file_browser.is_some() {
        match code {
            KeyCode::Up => {
                if guard.file_browser_selected > 0 {
                    guard.file_browser_selected -= 1;
                }
            }
            KeyCode::Down => {
                if let Some(files) = &guard.file_browser {
                    let n = files.len();
                    if guard.file_browser_selected + 1 < n {
                        guard.file_browser_selected += 1;
                    }
                }
            }
            KeyCode::Enter => {
                let name =
                    guard.file_browser.as_ref().unwrap()[guard.file_browser_selected].clone();
                guard.file_browser = None;
                let path = lists_dir().join(&name);
                match load_list_file(&path) {
                    Ok(list) if list.is_empty() => {
                        guard.error = Some(format!("{} is an empty list", name));
                    }
                    Ok(list) => {
                        let count = list.len();
                        guard.tickers = list;
                        guard.selected = 0;
                        // Close panels tied to a ticker no longer in the list.
                        let stale_news = guard
                            .news
                            .as_ref()
                            .map(|p| !guard.tickers.contains(&p.ticker))
                            .unwrap_or(false);
                        if stale_news {
                            guard.news = None;
                            guard.news_focus = false;
                            guard.news_detail = None;
                        }
                        let stale_chart = guard
                            .chart
                            .as_ref()
                            .map(|p| !guard.tickers.contains(&p.ticker))
                            .unwrap_or(false);
                        if stale_chart {
                            guard.chart = None;
                            guard.chart_focus = false;
                            guard.chart_cursor = 0;
                            guard.chart_custom_stage = None;
                        }
                        guard.message = Some(format!("Loaded {} ({} tickers)", name, count));
                        drop(guard);
                        fetch_and_update(state);
                        refresh_chart(state);
                    }
                    Err(e) => {
                        guard.error = Some(format!("Failed to load {}: {}", name, e));
                    }
                }
            }
            KeyCode::Esc => {
                guard.file_browser = None;
            }
            _ => {}
        }
        return false;
    }

    // Save-list mode (`S` key): every key is consumed here until the name is
    // confirmed (Enter) or cancelled (Esc).
    if guard.saving {
        match code {
            KeyCode::Char(c) => guard.input.push(c),
            KeyCode::Backspace => {
                guard.input.pop();
            }
            KeyCode::Enter => {
                guard.saving = false;
                let name = guard.input.clone();
                guard.input.clear();
                match sanitize_list_name(&name) {
                    None => guard.error = Some("Invalid list name".to_string()),
                    Some(file) => {
                        let tickers = guard.tickers.clone();
                        let path = lists_dir().join(&file);
                        match save_list_file(&path, &tickers) {
                            Ok(()) => {
                                guard.message =
                                    Some(format!("Saved {} ({} tickers)", file, tickers.len()));
                            }
                            Err(e) => {
                                guard.error = Some(format!("Failed to save {}: {}", file, e));
                            }
                        }
                    }
                }
            }
            KeyCode::Esc => {
                guard.saving = false;
                guard.input.clear();
            }
            _ => {}
        }
        return false;
    }

    guard.error = None;
    guard.message = None;

    // Custom chart range edition (`c` key): every key is consumed here until
    // the stage is cancelled (Esc) or both dates are validated (Enter x2).
    if let Some(stage) = guard.chart_custom_stage {
        match code {
            KeyCode::Char(c) if c.is_ascii_digit() || c == '-' => match stage {
                ChartCustomStage::Start => guard.chart_custom_start.push(c),
                ChartCustomStage::End => guard.chart_custom_end.push(c),
            },
            KeyCode::Backspace => match stage {
                ChartCustomStage::Start => {
                    guard.chart_custom_start.pop();
                }
                ChartCustomStage::End => {
                    guard.chart_custom_end.pop();
                }
            },
            KeyCode::Enter => match stage {
                ChartCustomStage::Start => {
                    if parse_ymd(&guard.chart_custom_start).is_some() {
                        guard.chart_custom_stage = Some(ChartCustomStage::End);
                    } else {
                        guard.error = Some("Invalid start date (expected YYYY-MM-DD)".to_string());
                    }
                }
                ChartCustomStage::End => {
                    let (start, end) = (
                        guard.chart_custom_start.clone(),
                        guard.chart_custom_end.clone(),
                    );
                    let valid = parse_ymd(&end).is_some()
                        && parse_ymd(&start)
                            .map(|s| s <= parse_ymd(&end).unwrap())
                            .unwrap_or(false);
                    if !valid {
                        guard.error = Some(
                            "Invalid end date (must be YYYY-MM-DD, after the start)".to_string(),
                        );
                    } else {
                        guard.chart_custom_stage = None;
                        if let Some(panel) = &mut guard.chart {
                            panel.period = ChartPeriod::Custom { start, end };
                            panel.points.clear();
                        }
                        drop(guard);
                        refresh_chart(state);
                    }
                }
            },
            KeyCode::Esc => {
                // Cancel the custom edition, keep the previous period.
                guard.chart_custom_stage = None;
                guard.chart_custom_start.clear();
                guard.chart_custom_end.clear();
            }
            _ => {}
        }
        return false;
    }

    match code {
        KeyCode::Char('q') => {
            // Save the tickers to the YAML file before exiting.
            save_config(&guard.tickers);
            quit.notify();
            return true;
        }
        // `r` toggles the RSI pane while the chart is open (it refreshes
        // otherwise — the chart-guarded arm below shadows it first).
        KeyCode::Char('r') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_rsi = !panel.show_rsi;
            }
        }
        KeyCode::Char('r') if !guard.adding => {
            drop(guard);
            fetch_and_update(state);
            refresh_chart(state);
        }
        KeyCode::Char('a') if !guard.adding => {
            guard.adding = true;
            guard.input.clear();
        }
        KeyCode::Char('l') if !guard.adding && !guard.saving => {
            // Open the file browser over the saved `.rtt` lists.
            let files = list_rtt_files(&lists_dir());
            if files.is_empty() {
                guard.error = Some(format!("No saved lists in {}", lists_dir().display()));
            } else {
                guard.file_browser = Some(files);
                guard.file_browser_selected = 0;
            }
        }
        KeyCode::Char('S') if !guard.adding && !guard.saving => {
            // Type the name of the list to save (`.rtt` appended on Enter).
            guard.saving = true;
            guard.input.clear();
        }
        KeyCode::Char('g') if !guard.adding => {
            // Toggle the chart panel. Opening it fetches the selected
            // ticker's day view; pressing `g` again closes the panel.
            if guard.chart.take().is_some() {
                guard.chart_focus = false;
                guard.chart_cursor = 0;
                guard.chart_custom_stage = None;
                guard.chart_custom_start.clear();
                guard.chart_custom_end.clear();
            } else if let Some(sym) = guard.tickers.get(guard.selected).cloned() {
                guard.chart = Some(ChartPanel {
                    ticker: sym,
                    period: ChartPeriod::D1,
                    points: Vec::new(),
                    show_levels: false,
                    show_channel: false,
                    show_patterns: false,
                    show_figures: false,
                    show_ma: false,
                    show_bollinger: false,
                    show_ichimoku: false,
                    show_rsi: false,
                    show_macd: false,
                    show_volume: false,
                    show_fib: false,
                });
                drop(guard);
                refresh_chart(state);
            }
        }
        // Period switching while the chart is open: 1=1D 2=5D 3=1M 4=6M
        // 5=YTD 6=1Y 7=5Y 8=MAX.
        KeyCode::Char(c @ '1'..='8') if !guard.adding && guard.chart.is_some() => {
            let period = match c {
                '1' => ChartPeriod::D1,
                '2' => ChartPeriod::D5,
                '3' => ChartPeriod::M1,
                '4' => ChartPeriod::M6,
                '5' => ChartPeriod::Ytd,
                '6' => ChartPeriod::Y1,
                '7' => ChartPeriod::Y5,
                _ => ChartPeriod::Max,
            };
            if let Some(panel) = &mut guard.chart {
                panel.period = period;
                panel.points.clear();
            }
            drop(guard);
            refresh_chart(state);
        }
        // `c` starts the custom start/end date edition.
        KeyCode::Char('c') if !guard.adding && guard.chart.is_some() => {
            guard.chart_custom_stage = Some(ChartCustomStage::Start);
            guard.chart_custom_start.clear();
            guard.chart_custom_end.clear();
        }
        // Chart analyses (DECISIONS.md §18-19): s = support/resistance levels,
        // t = trend channel, p = candlestick patterns, f = chart-pattern
        // figures. Ephemeral view toggles, kept when the period or ticker
        // changes, never persisted.
        KeyCode::Char('s') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_levels = !panel.show_levels;
            }
        }
        KeyCode::Char('t') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_channel = !panel.show_channel;
            }
        }
        KeyCode::Char('p') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_patterns = !panel.show_patterns;
            }
        }
        KeyCode::Char('f') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_figures = !panel.show_figures;
            }
        }
        // Mathematical indicators (DECISIONS.md §20): m = moving averages
        // (SMA 20/50/200, EMA 12/26, golden/death crosses), b = Bollinger
        // bands, i = Ichimoku, x = MACD pane. Same ephemeral rules as above.
        KeyCode::Char('m') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_ma = !panel.show_ma;
            }
        }
        KeyCode::Char('b') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_bollinger = !panel.show_bollinger;
            }
        }
        KeyCode::Char('i') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_ichimoku = !panel.show_ichimoku;
            }
        }
        KeyCode::Char('x') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_macd = !panel.show_macd;
            }
        }
        // Volume and Fibonacci retracements (DECISIONS.md §21): v = volume
        // histogram in the price plot's bottom band, F = Fibonacci
        // retracements of the dominant swing (`F` = shift+f, `f` is taken by
        // the chart figures). Same ephemeral rules as above.
        KeyCode::Char('v') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_volume = !panel.show_volume;
            }
        }
        KeyCode::Char('F') if !guard.adding && guard.chart.is_some() => {
            if let Some(panel) = &mut guard.chart {
                panel.show_fib = !panel.show_fib;
            }
        }
        KeyCode::Char('n') if !guard.adding => {
            // Fetch the selected ticker's news and open (or replace) the side panel.
            // Synchronous fetch, like `r` (see DECISIONS.md sections 1 and 12).
            let sym = guard.tickers.get(guard.selected).cloned();
            if let Some(sym) = sym {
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
        }
        // While the chart is focused (Tab), Left/Right move the candle cursor
        // along the series instead of the ticker table (DECISIONS.md §22),
        // and Up/Down are inert: the focus is on the chart.
        // (the cursor index is computed into a local first: reading
        // `guard.chart` and writing `guard.chart_cursor` in one expression
        // would overlap two borrows through the `MutexGuard`, AGENTS.md §6)
        KeyCode::Left if guard.chart_focus && guard.chart.is_some() => {
            let next = guard
                .chart
                .as_ref()
                .and_then(|p| chart_cursor_index(&p.points, guard.chart_cursor))
                .map(|i| i.saturating_sub(1))
                .unwrap_or(guard.chart_cursor);
            guard.chart_cursor = next;
        }
        KeyCode::Right if guard.chart_focus && guard.chart.is_some() => {
            let next = guard
                .chart
                .as_ref()
                .and_then(|p| chart_cursor_index(&p.points, guard.chart_cursor.saturating_add(1)))
                .unwrap_or(guard.chart_cursor);
            guard.chart_cursor = next;
        }
        KeyCode::Up | KeyCode::Down if guard.chart_focus => {}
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
                if chart_follows_selection(&mut guard) {
                    drop(guard);
                    refresh_chart(state);
                    return false;
                }
            }
        }
        KeyCode::Up => {
            if !guard.adding && guard.selected > 0 {
                guard.selected -= 1;
                if chart_follows_selection(&mut guard) {
                    drop(guard);
                    refresh_chart(state);
                    return false;
                }
            }
        }
        KeyCode::Tab => {
            // Cycle the keyboard focus between the open panels: table ->
            // news -> chart -> table (closed panels are skipped, DECISIONS.md
            // §22). Gaining the chart focus parks the candle cursor on the
            // latest candle; leaving it (or the news) always returns to the
            // table, so the cycle is a ring and never dead-ends.
            let has_news = guard.news.is_some();
            let has_chart = guard.chart.is_some();
            // Where the cursor parks when the chart gains focus: the latest
            // candle (computed into locals before any mutation, AGENTS.md §6).
            let last = guard
                .chart
                .as_ref()
                .and_then(|p| chart_cursor_index(&p.points, usize::MAX))
                .unwrap_or(0);
            let keep = guard.chart_cursor;
            let (news_focus, chart_focus, cursor) = if guard.news_focus {
                (false, has_chart, last)
            } else if guard.chart_focus {
                (false, false, keep)
            } else if has_news {
                (true, false, keep)
            } else {
                (false, has_chart, last)
            };
            guard.news_focus = news_focus;
            guard.chart_focus = chart_focus;
            guard.chart_cursor = cursor;
        }
        KeyCode::Char(' ') => {
            // Open the bottom detail panel for the selected news item
            // (only while the news panel is focused).
            if guard.news_focus
                && let Some(panel) = &guard.news
            {
                let idx = guard.news_selected.min(panel.items.len().saturating_sub(1));
                guard.news_detail = Some(idx);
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
                // Same for the chart panel.
                let chart_stale = guard
                    .chart
                    .as_ref()
                    .map(|p| !guard.tickers.contains(&p.ticker))
                    .unwrap_or(false);
                if chart_stale {
                    guard.chart = None;
                    guard.chart_focus = false;
                    guard.chart_cursor = 0;
                    guard.chart_custom_stage = None;
                }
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
                        guard.error =
                            Some(format!("Unknown ticker '{}' — no candidates found", ticker));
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
            // news panel -> chart focus -> chart panel -> add mode.
            if guard.chart_focus {
                guard.chart_focus = false;
            } else if guard.news_detail.take().is_some() {
                // close the bottom article detail
            } else if guard.news_focus {
                guard.news_focus = false;
            } else if guard.news.take().is_some() {
                // close the news side panel
            } else if guard.chart.take().is_some() {
                // close the chart panel
                guard.chart_focus = false;
                guard.chart_cursor = 0;
                guard.chart_custom_stage = None;
                guard.chart_custom_start.clear();
                guard.chart_custom_end.clear();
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
        KeyCode::Backspace if guard.adding => {
            guard.input.pop();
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
        tickers = yahoo::DEFAULT_TICKERS
            .iter()
            .map(|s| s.to_string())
            .collect();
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
    crossterm::execute!(
        std::io::stdout(),
        EnterAlternateScreen,
        Clear(crossterm::terminal::ClearType::All)
    )
    .unwrap();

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

        if event::poll(Duration::from_millis(100)).unwrap()
            && let Event::Key(key) = event::read().unwrap()
            && handle_key(&state, &quit, key.code)
        {
            break;
        }
    }

    // Terminal cleanup: re-create a stdout handle for cleanup commands.
    disable_raw_mode().unwrap();
    crossterm::execute!(
        std::io::stdout(),
        LeaveAlternateScreen,
        Clear(crossterm::terminal::ClearType::All)
    )
    .unwrap();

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

    // Layout: table at the top (quote details are columns of the table itself,
    // see DECISIONS.md §17), optional chart panel (`g`), optional article
    // detail panel (Space), footer at the bottom.
    let size = frame.area();
    let footer_height: u16 = 1;
    let article_open = guard.news_detail.is_some() && size.height >= 12;
    let article_height: u16 = if article_open {
        9.min(size.height.saturating_sub(footer_height + 3))
    } else {
        0
    };
    let footer_area = Rect::new(
        0,
        size.height.saturating_sub(footer_height),
        size.width,
        footer_height,
    );
    let article_area = Rect::new(
        0,
        footer_area.y.saturating_sub(article_height),
        size.width,
        article_height,
    );
    // Chart panel (opened with `g`): sits just above the article area and
    // takes **all** the leftover rows, so the table keeps exactly the space
    // it needs: borders (2) + header (1) + up to 8 ticker rows (fewer if the
    // list is shorter). The chart is only shown when at least 4 rows remain
    // for it.
    // Candle detail panel (DECISIONS.md §22): a three-row strip between the
    // chart and the article area, shown while the chart has the keyboard
    // focus and carries data. It takes its rows out of the chart's height, but
    // only when the terminal has room for it — a cramped terminal keeps the
    // chart instead of the readout.
    let table_min_height = (quotes.len() as u16).min(8) + 3;
    let chart_min_height = table_min_height + 4;
    let has_candles = guard.chart.as_ref().is_some_and(|p| !p.points.is_empty());
    let detail_height: u16 =
        if guard.chart_focus && has_candles && article_area.y >= chart_min_height + 3 {
            3
        } else {
            0
        };
    let chart_height: u16 = if guard.chart.is_some() && article_area.y >= chart_min_height {
        article_area.y - table_min_height - detail_height
    } else {
        0
    };
    // The chart starts right under the table and gives up its last rows to the
    // strip, so the two bands never overlap (the table area ends where the
    // chart starts).
    let chart_area = Rect::new(0, table_min_height, size.width, chart_height);
    let detail_area = if chart_height > 0 && detail_height > 0 {
        Rect::new(
            0,
            table_min_height + chart_height,
            size.width,
            detail_height,
        )
    } else {
        Rect::default()
    };
    let table_area = Rect::new(0, 0, size.width, table_min_height);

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

    // Widget for the quotes table: the four base columns are always shown,
    // then the quote details (close/open/high/low/volume/52w) are appended as
    // columns while the width allows (they replaced the old bottom details
    // box, see DECISIONS.md §17). Each optional column is 10 cells wide.
    type CellFn = fn(&Quote) -> (String, Style);
    let optional: [(&str, CellFn); 7] = [
        ("Close", |q| {
            (
                format!("{:.2}", q.previous_close),
                Style::default().fg(Color::Gray),
            )
        }),
        ("Open", |q| {
            (format_opt(q.open, 2), Style::default().fg(Color::White))
        }),
        ("High", |q| {
            (format_opt(q.day_high, 2), Style::default().fg(Color::White))
        }),
        ("Low", |q| {
            (format_opt(q.day_low, 2), Style::default().fg(Color::White))
        }),
        ("Volume", |q| {
            (
                format_volume(q.volume.unwrap_or(0.0)),
                Style::default().fg(Color::White),
            )
        }),
        ("52wH", |q| {
            (
                format_opt(q.fifty_two_high, 2),
                Style::default().fg(Color::Gray),
            )
        }),
        ("52wL", |q| {
            (
                format_opt(q.fifty_two_low, 2),
                Style::default().fg(Color::Gray),
            )
        }),
    ];
    let n_optional = fit_optional_columns(table_area.width, optional.len());

    let table = Table::new(
        quotes
            .iter()
            .map(|q| {
                let is_selected = selected_ticker.as_deref() == Some(q.symbol.as_str());
                let ticker_text = if is_selected {
                    format!("> {}", q.symbol)
                } else {
                    q.symbol.clone()
                };
                let mut cells = vec![
                    Cell::new(ticker_text).style(if is_selected {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::LightBlue)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Cyan)
                    }),
                    Cell::new(format!("{:.2}", q.price)).style(Style::default().fg(Color::White)),
                    Cell::new(format!("{:+.2}", q.delta())).style(if q.delta() >= 0.0 {
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    }),
                    Cell::new(format!("{:+.2}%", q.pct())).style(if q.pct() >= 0.0 {
                        Style::default().fg(Color::Green)
                    } else {
                        Style::default().fg(Color::Red)
                    }),
                ];
                for (_, cell_fn) in optional.iter().take(n_optional) {
                    let (text, style) = cell_fn(q);
                    cells.push(Cell::new(text).style(style));
                }
                Row::new(cells)
            })
            .collect::<Vec<_>>(),
        std::iter::once(12u16)
            .chain(std::iter::repeat_n(10, 3 + n_optional))
            .collect::<Vec<_>>(),
    )
    .header(Row::new(
        ["Ticker", "Price", "Δ", "Δ%"]
            .into_iter()
            .chain(optional.iter().take(n_optional).map(|(label, _)| *label))
            .map(|h| Cell::new(h).style(Style::default().fg(Color::LightBlue)))
            .collect::<Vec<_>>(),
    ))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title("Stock prices — Yahoo Finance"),
    );

    frame.render_widget(table, table_area);

    // Chart panel (toggled with `g`): braille line chart + date axis, plus the
    // candle detail strip while the chart has the focus (Tab).
    if chart_height > 0
        && let Some(panel) = &guard.chart
    {
        let cursor = if guard.chart_focus {
            chart_cursor_index(&panel.points, guard.chart_cursor)
        } else {
            None
        };
        render_chart(frame, chart_area, panel, cursor, guard.chart_focus);
        if detail_area.height > 0
            && let Some(index) = cursor
        {
            render_candle_detail(frame, detail_area, panel, index);
        }
    }

    // News side panel (opened with `n`): a list of titles, rendered to the
    // right of the table. Tab focuses it (yellow border), Up/Down move the
    // selection (highlighted row), Space opens the bottom article detail.
    if news_width > 0
        && let Some(panel) = &guard.news
    {
        let focused = guard.news_focus;
        let block = Block::default()
            .borders(Borders::ALL)
            .title(if focused {
                format!(
                    "News \u{2014} {} [\u{2191}/\u{2193}: move, Space: detail]",
                    panel.ticker
                )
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
                    Style::default()
                        .fg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(truncate(&item.title, inner.saturating_sub(5))).style(if selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                }),
            ]));
            let meta = match (&item.publisher, item.publish_time) {
                (Some(p), Some(ts)) => format!("{} \u{2014} {}", p, format_age(ts)),
                (Some(p), None) => p.clone(),
                (None, Some(ts)) => format_age(ts),
                (None, None) => String::new(),
            };
            lines.push(
                Line::from(Span::raw(format!("    {}", meta)))
                    .style(Style::default().fg(Color::Gray)),
            );
        }
        if lines.is_empty() {
            lines.push(
                Line::from(Span::raw("No news found")).style(Style::default().fg(Color::Gray)),
            );
        }

        // `.wrap()` wraps long titles inside the panel instead of clipping.
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .wrap(ratatui::widgets::Wrap { trim: true })
                .block(block),
            news_area,
        );
    }

    // Bottom article detail panel (Space while the news panel is focused).
    if article_height > 0
        && let (Some(idx), Some(panel)) = (guard.news_detail, &guard.news)
        && let Some(item) = panel.items.get(idx)
    {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(
                "Article {}+1/{} (Esc: close)",
                idx + 1,
                panel.items.len()
            ))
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
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::raw(meta)).style(Style::default().fg(Color::Gray)));
        if let Some(summary) = &item.summary {
            lines.push(
                Line::from(Span::raw(summary.clone())).style(Style::default().fg(Color::White)),
            );
        }
        if let Some(link) = &item.link {
            lines.push(Line::from(Span::styled(
                link.clone(),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::UNDERLINED),
            )));
        }

        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .wrap(ratatui::widgets::Wrap { trim: true })
                .block(block),
            article_area,
        );
    }

    // Footer: error message, input prompt (add mode), search hints or key hints.
    if let Some(err) = &guard.error {
        frame.render_widget(
            Text::from(format!("  ⚠ {}", err)).style(Style::default().fg(Color::Red)),
            footer_area,
        );
    } else if let Some(msg) = &guard.message {
        frame.render_widget(
            Text::from(format!("  ✓ {}", msg)).style(Style::default().fg(Color::Green)),
            footer_area,
        );
    } else if guard.saving {
        frame.render_widget(
            Paragraph::new(format!(
                "List name to save: {} (Enter: confirm, Esc: cancel)",
                guard.input
            ))
            .style(Style::default().fg(Color::LightYellow)),
            footer_area,
        );
    } else if guard.adding {
        frame.render_widget(
            Paragraph::new(format!(
                "Ticker to add: {} (Enter: confirm, Esc: cancel)",
                guard.input
            ))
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
        text.push_str("q: quit | r: refresh | a: add | S: save | l: load | n: news | g: chart | d: delete | \u{2191}/\u{2193}: move | ");
        if guard.chart.is_some() {
            // Chart-specific hints: period switching and custom range.
            if guard.chart_custom_stage.is_some() {
                let stage = if guard.chart_custom_stage == Some(ChartCustomStage::Start) {
                    format!("start date: {}", guard.chart_custom_start)
                } else {
                    format!("end date: {}", guard.chart_custom_end)
                };
                text.push_str(&format!("{} (Enter: confirm, Esc: cancel) | ", stage));
            } else {
                text.push_str("1-8: period (1D/5D/1M/6M/YTD/1Y/5Y/MAX) | c: custom range | s: levels | t: channel | p: patterns | f: figures | m: MAs | b: Bollinger | i: Ichimoku | r: RSI | x: MACD | v: volume | F: Fibonacci | ");
            }
        }
        if guard.news.is_some() {
            text.push_str("Space: news detail | ");
        }
        if guard.chart.is_some() || guard.news.is_some() {
            // Tab cycles the focus between the open panels (DECISIONS.md §22).
            text.push_str("Tab: focus panel | ");
        }
        if guard.chart_focus {
            text.push_str("\u{2190}/\u{2192}: move the cursor | ");
        }
        if !guard.failed_tickers.is_empty() {
            // Some tickers failed during the last fetch: show them instead of the timestamp.
            text.push_str(&format!(
                "⚠ No data for: {}",
                guard.failed_tickers.join(", ")
            ));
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

        let lines: Vec<Line> = candidates
            .iter()
            .enumerate()
            .map(|(i, (sym, name))| {
                let style = if i == guard.search_selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                Line::from(vec![
                    Span::raw(format!(" {}  {:<12}{}", i + 1, sym, name)).style(style),
                ])
            })
            .collect();

        let paragraph = Paragraph::new(Text::from(lines)).block(block);
        frame.render_widget(paragraph, area);
    }

    // File browser popup: saved ticker lists (`l` key).
    if let Some(files) = &guard.file_browser {
        let height = (files.len() as u16 + 2).min(size.height);
        let width = 60.min(size.width);
        let area = centered_rect(width, height, size);

        frame.render_widget(TuiClear, area);

        let block = Block::default()
            .title("Load ticker list (.rtt)")
            .borders(Borders::ALL)
            .style(Style::default().bg(Color::Black));

        let lines: Vec<Line> = files
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let style = if i == guard.file_browser_selected {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                Line::from(Span::raw(format!(" {}", name)).style(style))
            })
            .collect();

        frame.render_widget(Paragraph::new(Text::from(lines)).block(block), area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use noyalib::compat::serde_yaml::{from_str, to_string};

    #[test]
    fn config_yaml_roundtrip() {
        let config = Config {
            tickers: vec!["AAPL".to_string(), "MSFT".to_string()],
        };
        let yaml = to_string(&config).unwrap();
        let parsed: Config = from_str(&yaml).unwrap();
        assert_eq!(parsed.tickers, config.tickers);
    }

    #[test]
    fn sanitize_list_name_appends_extension_and_rejects_separators() {
        assert_eq!(
            sanitize_list_name("portfolio"),
            Some("portfolio.rtt".to_string())
        );
        assert_eq!(
            sanitize_list_name(" portfolio "),
            Some("portfolio.rtt".to_string())
        );
        assert_eq!(sanitize_list_name("my.RTT"), Some("my.RTT".to_string()));
        assert_eq!(sanitize_list_name(""), None);
        assert_eq!(sanitize_list_name("   "), None);
        assert_eq!(sanitize_list_name("a/b"), None);
        assert_eq!(sanitize_list_name("a\\b"), None);
    }

    #[test]
    fn rtt_list_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("rustytrade-test-roundtrip-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.rtt");
        let tickers = vec!["AAPL".to_string(), "MSFT".to_string()];
        save_list_file(&path, &tickers).unwrap();
        let loaded = load_list_file(&path).unwrap();
        assert_eq!(loaded, tickers);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_list_file_normalizes_case_and_duplicates() {
        let dir =
            std::env::temp_dir().join(format!("rustytrade-test-normalize-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("norm.rtt");
        fs::write(
            &path,
            "tickers:\n  - aapl\n  - MSFT\n  - aapl\n  - \"\"\n  - \" GOOG \"\n",
        )
        .unwrap();
        let loaded = load_list_file(&path).unwrap();
        assert_eq!(
            loaded,
            vec!["AAPL".to_string(), "MSFT".to_string(), "GOOG".to_string()]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_list_file_missing_errors() {
        let path = std::env::temp_dir().join("rustytrade-test-missing.rtt");
        assert!(load_list_file(&path).is_err());
    }

    #[test]
    fn list_rtt_files_filters_and_sorts() {
        let dir =
            std::env::temp_dir().join(format!("rustytrade-test-listfiles-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("b.rtt"), "tickers: []\n").unwrap();
        fs::write(dir.join("a.rtt"), "tickers: []\n").unwrap();
        fs::write(dir.join("notes.txt"), "ignored").unwrap();
        let files = list_rtt_files(&dir);
        assert_eq!(files, vec!["a.rtt".to_string(), "b.rtt".to_string()]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn civil_days_roundtrip() {
        // Known anchors: 1970-01-01 = day 0, 2000-01-01 = day 10957.
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10957);
        for days in [0, 10957, 19000, 20000]
            .into_iter()
            .chain(std::iter::once(-1))
        {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m as i64, d as i64), days);
        }
    }

    #[test]
    fn parse_ymd_dates() {
        assert_eq!(parse_ymd("1970-01-01"), Some(0));
        assert_eq!(parse_ymd("2024-02-29"), Some(days_from_civil(2024, 2, 29)));
        assert_eq!(parse_ymd("2024-13-01"), None);
        assert_eq!(parse_ymd("2024-01-32"), None);
        assert_eq!(parse_ymd("2024-01"), None);
        assert_eq!(parse_ymd("nope"), None);
        assert_eq!(format_ts(0, false), "1970-01-01");
        assert_eq!(format_ts(86400 + 3660, true), "1970-01-02 01:01");
    }

    #[test]
    fn downsample_preserves_length_and_shape() {
        let values: Vec<f64> = (0..100).map(|i| i as f64).collect();
        let small = downsample(&values, 200);
        assert_eq!(small, values, "no downsampling when under target");
        let big = downsample(&values, 10);
        assert_eq!(big.len(), 10);
        // Averaging buckets of a monotonic series keeps it monotonic.
        for w in big.windows(2) {
            assert!(w[1] >= w[0]);
        }
    }

    #[test]
    fn axis_tick_labels_adapt_to_span() {
        // Intraday: time only.
        assert_eq!(axis_tick_label(3660, true, 86400), "01:01");
        // Short span (months): month-day.
        let d = days_from_civil(2024, 7, 15);
        assert_eq!(axis_tick_label(d * 86400, false, 90 * 86400), "07-15");
        // Long span (years): year-month.
        assert_eq!(
            axis_tick_label(d * 86400, false, 5 * 365 * 86400),
            "2024-07"
        );
    }

    #[test]
    fn optional_columns_fit() {
        // 54-col terminal: 44 base + one 10-cell column.
        assert_eq!(fit_optional_columns(54, 7), 1);
        // 80: (80 - 44) / 10 = three optional columns.
        assert_eq!(fit_optional_columns(80, 7), 3);
        // Very wide: all seven, never more.
        assert_eq!(fit_optional_columns(500, 7), 7);
        // Too narrow for even one.
        assert_eq!(fit_optional_columns(44, 7), 0);
        assert_eq!(fit_optional_columns(10, 7), 0);
    }

    #[test]
    fn braille_chart_renders_rows() {
        let values: Vec<f64> = (0..200).map(|i| (i as f64 * 0.1).sin() * 10.0).collect();
        let rows = braille_chart(&values, 20, 5);
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|r| r.chars().count() == 20));
        // A varying series must draw at least one non-blank cell.
        assert!(rows.iter().any(|r| r.chars().any(|c| c != '\u{2800}')));
        // Degenerate inputs must not panic.
        assert!(braille_chart(&[1.0], 10, 3).is_empty());
        assert!(braille_chart(&[], 0, 0).is_empty());
        assert!(
            braille_chart(&[5.0; 10], 10, 3)
                .iter()
                .all(|r| r.contains('\u{2880}') || !r.is_empty())
        );
    }

    /// Builds a candle with open/high/low/close for the canvas tests.
    fn chart_candle(close: f64) -> yahoo::ChartPoint {
        yahoo::ChartPoint {
            timestamp: 0,
            open: close,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 0.0,
        }
    }

    #[test]
    fn canvas_price_line_and_overlays() {
        let values: Vec<f64> = (0..120)
            .map(|i| 100.0 + (i as f64 * 0.2).sin() * 5.0)
            .collect();
        let points: Vec<yahoo::ChartPoint> = (0..120).map(|i| chart_candle(values[i])).collect();
        let mut canvas = ChartCanvas::new(30, 6);
        draw_price_line(
            &mut canvas,
            &values,
            94.0,
            106.0,
            Style::default().fg(Color::Green),
        );
        let pivots = analysis::swing_pivots(&points, analysis::PIVOT_LOOKBACK);
        let levels = analysis::support_resistance_levels(&points, &pivots);
        draw_levels(&mut canvas, &levels, 94.0, 106.0);
        if let Some(channel) = analysis::trend_channel(&points) {
            draw_channel(&mut canvas, &channel, points.len(), 94.0, 106.0);
        }
        let events = analysis::detect_patterns(&points);
        draw_patterns(&mut canvas, &events, &points, 94.0, 106.0);
        let figures = analysis::chart_patterns(&points);
        draw_figures(&mut canvas, &figures, points.len(), 94.0, 106.0);
        // Indicator overlays (DECISIONS.md §20): nothing panics, glyphs drawn.
        let bb = analysis::bollinger(&values, 20, 2.0);
        draw_bollinger(&mut canvas, &bb, points.len(), 94.0, 106.0);
        let ichi = analysis::ichimoku(&points);
        draw_ichimoku(&mut canvas, &ichi, points.len(), 94.0, 106.0);
        let sma20 = analysis::sma(&values, 20);
        let sma50 = analysis::sma(&values, 50);
        let sma200 = analysis::sma(&values, 200);
        let ema12 = analysis::ema(&values, 12);
        let ema26 = analysis::ema(&values, 26);
        let crosses = analysis::ma_crosses(&sma50, &sma200);
        draw_moving_averages(
            &mut canvas,
            &sma20,
            &sma50,
            &sma200,
            &ema12,
            &ema26,
            &crosses,
            &points,
            points.len(),
            94.0,
            106.0,
        );
        let rsi_vals = analysis::rsi(&values, 14);
        let mut rsi_pane = ChartCanvas::new(30, 3);
        draw_rsi_pane(&mut rsi_pane, &rsi_vals, points.len());
        let macd_vals = analysis::macd(&values, 12, 26, 9);
        let mut macd_pane = ChartCanvas::new(30, 3);
        draw_macd_pane(&mut macd_pane, &macd_vals, points.len());
        // One line per cell row, full width.
        let lines = canvas.lines();
        assert_eq!(lines.len(), 6);
        assert!(lines.iter().all(|l| {
            l.spans
                .iter()
                .map(|s| s.content.chars().count())
                .sum::<usize>()
                == 30
        }));
        // The price line must have drawn something.
        let glyphs: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().flat_map(|s| s.content.chars()))
            .collect();
        assert!(glyphs.chars().any(|c| c != '\u{2800}'));
        // Degenerate canvas: nothing panics, nothing drawn.
        let mut empty = ChartCanvas::new(0, 0);
        draw_price_line(&mut empty, &[1.0], 0.0, 2.0, Style::default());
        draw_levels(&mut empty, &levels, 0.0, 2.0);
        draw_patterns(&mut empty, &events, &points, 0.0, 2.0);
        draw_figures(&mut empty, &figures, points.len(), 0.0, 2.0);
        draw_bollinger(&mut empty, &bb, points.len(), 0.0, 2.0);
        draw_ichimoku(&mut empty, &ichi, points.len(), 0.0, 2.0);
        draw_moving_averages(
            &mut empty,
            &sma20,
            &sma50,
            &sma200,
            &ema12,
            &ema26,
            &crosses,
            &points,
            points.len(),
            0.0,
            2.0,
        );
        draw_rsi_pane(&mut empty, &rsi_vals, points.len());
        draw_macd_pane(&mut empty, &macd_vals, points.len());
        assert!(empty.lines().is_empty());
    }

    /// A chart panel with the given candles and every analysis off.
    fn test_chart_panel(ticker: &str, points: Vec<yahoo::ChartPoint>) -> ChartPanel {
        ChartPanel {
            ticker: ticker.to_string(),
            period: ChartPeriod::D1,
            points,
            show_levels: false,
            show_channel: false,
            show_patterns: false,
            show_figures: false,
            show_ma: false,
            show_bollinger: false,
            show_ichimoku: false,
            show_rsi: false,
            show_macd: false,
            show_volume: false,
            show_fib: false,
        }
    }

    /// Renders the whole app into an in-memory buffer (no terminal needed) and
    /// returns it as one string per row.
    fn render_rows(state: &Mutex<AppState>, width: u16, height: u16) -> Vec<String> {
        use ratatui::{Terminal, backend::TestBackend};
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, state)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|c| c.symbol()).collect())
            .collect()
    }

    /// The focused chart shows its crosshair and the candle detail strip under
    /// the plot (DECISIONS.md §22); unfocused it shows neither.
    #[test]
    fn focused_chart_renders_the_candle_detail() {
        let state = AppState::new(vec!["AAPL".to_string()]);
        let state = Mutex::new(state);
        let points: Vec<yahoo::ChartPoint> =
            (0..5).map(|i| chart_candle(100.0 + i as f64)).collect();
        state.lock().unwrap().chart = Some(test_chart_panel("AAPL", points));

        // Unfocused: no crosshair, no detail strip.
        let rows = render_rows(&state, 80, 20);
        assert!(!rows.iter().any(|r| r.contains("Candle")));

        // Focused with the cursor on the last candle: the strip carries the
        // date, the OHLC and the volume of that candle.
        state.lock().unwrap().chart_focus = true;
        state.lock().unwrap().chart_cursor = 4;
        let rows = render_rows(&state, 80, 20);
        // The strip's title row carries the position and the candle's date.
        let at = rows
            .iter()
            .position(|r| r.contains("Candle 5/5"))
            .expect("the detail title");
        let title = &rows[at];
        assert!(title.contains("1970-01-01"), "{title}");
        // The strip sits *below* the chart, which keeps its own bottom border
        // and its axis row (the two bands must not overlap).
        assert!(rows[at - 1].starts_with('\u{2514}'), "{}", rows[at - 1]);
        assert!(rows[at - 2].contains("1970-01-01"), "{}", rows[at - 2]);
        // Its content row carries the cursor candle's OHLC.
        let detail = rows
            .iter()
            .find(|r| r.contains("O ") && r.contains("H "))
            .expect("the OHLC row");
        assert!(detail.contains("104.00"), "{detail}");
        // The cursor candle has no volume in this fixture: the field is hidden.
        assert!(!detail.contains("Vol"), "{detail}");
        // The chart keeps its title while focused.
        assert!(rows.iter().any(|r| r.contains("Chart \u{2014} AAPL")));

        // Moving the cursor left shows the previous candle's close.
        state.lock().unwrap().chart_cursor = 2;
        let rows = render_rows(&state, 80, 20);
        assert!(rows.iter().any(|r| r.contains("Candle 3/5")));
        let detail = rows
            .iter()
            .find(|r| r.contains("O ") && r.contains("H "))
            .expect("the OHLC row");
        assert!(detail.contains("102.00"), "{detail}");

        // A series carrying volume shows the volume field (and the move
        // against the previous candle).
        let points: Vec<yahoo::ChartPoint> = (0..5)
            .map(|i| volume_chart_candle(100.0, 101.0 + i as f64, 1_500_000.0))
            .collect();
        state.lock().unwrap().chart = Some(test_chart_panel("AAPL", points));
        state.lock().unwrap().chart_cursor = 3;
        let rows = render_rows(&state, 80, 20);
        let detail = rows
            .iter()
            .find(|r| r.contains("O ") && r.contains("H "))
            .expect("the OHLC row");
        assert!(detail.contains("Vol 1.50M"), "{detail}");
        assert!(detail.contains("+1.00"), "{detail}");
    }

    /// Tab cycles the focus between the open panels and the arrow keys walk
    /// the chart cursor (DECISIONS.md §22).
    #[test]
    fn tab_cycles_the_focus_and_arrows_move_the_chart_cursor() {
        let state = Arc::new(Mutex::new(AppState::new(vec!["AAPL".to_string()])));
        let quit = Arc::new(QuitSignal::default());
        let points: Vec<yahoo::ChartPoint> =
            (0..5).map(|i| chart_candle(100.0 + i as f64)).collect();
        state.lock().unwrap().chart = Some(test_chart_panel("AAPL", points.clone()));

        // Table -> chart (the news panel is closed): the cursor parks on the
        // latest candle.
        handle_key(&state, &quit, KeyCode::Tab);
        assert!(state.lock().unwrap().chart_focus);
        assert_eq!(state.lock().unwrap().chart_cursor, 4);

        // Left/Right walk the series, clamped at both ends.
        handle_key(&state, &quit, KeyCode::Left);
        assert_eq!(state.lock().unwrap().chart_cursor, 3);
        for _ in 0..10 {
            handle_key(&state, &quit, KeyCode::Left);
        }
        assert_eq!(
            state.lock().unwrap().chart_cursor,
            0,
            "clamped at the first candle"
        );
        handle_key(&state, &quit, KeyCode::Right);
        assert_eq!(state.lock().unwrap().chart_cursor, 1);
        for _ in 0..10 {
            handle_key(&state, &quit, KeyCode::Right);
        }
        assert_eq!(
            state.lock().unwrap().chart_cursor,
            4,
            "clamped at the last candle"
        );

        // Tab leaves the chart, then closes it on the next Esc.
        handle_key(&state, &quit, KeyCode::Tab);
        assert!(!state.lock().unwrap().chart_focus);
        assert!(!handle_key(&state, &quit, KeyCode::Esc));
        assert!(state.lock().unwrap().chart.is_none());

        // With the news panel open as well, Tab cycles table -> news -> chart.
        {
            let mut guard = state.lock().unwrap();
            guard.news = Some(NewsPanel {
                ticker: "AAPL".to_string(),
                items: Vec::new(),
            });
            guard.chart = Some(test_chart_panel("AAPL", points));
        }
        handle_key(&state, &quit, KeyCode::Tab);
        assert!(state.lock().unwrap().news_focus);
        handle_key(&state, &quit, KeyCode::Tab);
        assert!(!state.lock().unwrap().news_focus);
        assert!(state.lock().unwrap().chart_focus);
        assert_eq!(state.lock().unwrap().chart_cursor, 4);
        handle_key(&state, &quit, KeyCode::Tab);
        assert!(!state.lock().unwrap().news_focus && !state.lock().unwrap().chart_focus);
    }

    #[test]
    fn chart_cursor_clamps_to_the_series() {
        let points: Vec<yahoo::ChartPoint> =
            (0..3).map(|i| chart_candle(100.0 + i as f64)).collect();
        // An out-of-range cursor (a period or ticker change replaced the
        // series) clamps to the last candle instead of panicking.
        assert_eq!(chart_cursor_index(&points, 99), Some(2));
        assert_eq!(chart_cursor_index(&points, 1), Some(1));
        assert_eq!(chart_cursor_index(&points, 0), Some(0));
        // No series: no cursor.
        let empty: Vec<yahoo::ChartPoint> = Vec::new();
        assert_eq!(chart_cursor_index(&empty, 5), None);
    }

    /// Builds a candle with a volume for the histogram test.
    fn volume_chart_candle(open: f64, close: f64, volume: f64) -> yahoo::ChartPoint {
        yahoo::ChartPoint {
            timestamp: 0,
            open,
            high: open.max(close) + 1.0,
            low: open.min(close) - 1.0,
            close,
            volume,
        }
    }

    /// The volume histogram and the Fibonacci grid share the price plot
    /// (DECISIONS.md §21): the bars stay in its bottom band and the close
    /// line keeps its glyph on top of them.
    #[test]
    fn volume_histogram_and_fib_grid_render() {
        let points: Vec<yahoo::ChartPoint> = (0..40)
            .map(|i| volume_chart_candle(100.0, 100.0 + (i as f64 % 3.0), 100.0 * (i as f64 + 1.0)))
            .collect();
        let hist = analysis::volume_histogram(&points);
        assert!(!hist.is_empty());
        assert_eq!(hist.bars.len(), 40);

        // 12 rows: the histogram band is the bottom 20 % (2 rows) — the rows
        // above it stay blank and the last row is coloured.
        let mut bars_only = ChartCanvas::new(20, 12);
        draw_volume_histogram(&mut bars_only, &hist);
        let lines = bars_only.lines();
        assert_eq!(lines.len(), 12);
        assert!(lines.iter().all(|l| {
            l.spans
                .iter()
                .map(|s| s.content.chars().count())
                .sum::<usize>()
                == 20
        }));
        // The band is the bottom 20 % of the sub-rows: 48 sub-rows -> 10,
        // starting at sub-row 38, i.e. cell row 9.
        let gh = 12 * 4;
        let band = (gh as f64 * analysis::VOLUME_BAND_PCT).round() as usize;
        let first_band_row = (gh - band) / 4;
        assert!(
            lines[..first_band_row].iter().all(|l| l
                .spans
                .iter()
                .flat_map(|s| s.content.chars())
                .all(|c| c == '\u{2800}')),
            "the histogram stays in its bottom band"
        );
        let bar_cells = lines[gh / 4 - 1]
            .spans
            .iter()
            .filter(|s| s.style.fg.is_some())
            .count();
        assert!(bar_cells > 0, "the bars carry a colour");

        // The Fibonacci grid rides the price scale: three full-width rules.
        let levels = analysis::fibonacci_retracements(&points).expect("a range to retrace");
        let lo = points.iter().map(|p| p.low).fold(f64::INFINITY, f64::min);
        let hi = points
            .iter()
            .map(|p| p.high)
            .fold(f64::NEG_INFINITY, f64::max);
        let mut canvas = ChartCanvas::new(20, 12);
        draw_fib_levels(&mut canvas, &levels, lo, hi);
        let rules = canvas
            .cells()
            .iter()
            .filter(|&&(c, _)| c == '\u{2500}')
            .count();
        assert!(rules > 0, "the levels are drawn as horizontal rules");

        // Volume-less series: no bars, no readout.
        let quiet: Vec<yahoo::ChartPoint> = (0..10).map(|_| chart_candle(100.0)).collect();
        let quiet_hist = analysis::volume_histogram(&quiet);
        let mut blank = ChartCanvas::new(20, 12);
        draw_volume_histogram(&mut blank, &quiet_hist);
        assert!(blank.cells().iter().all(|&(c, _)| c == '\u{2800}'));
        assert_eq!(quiet_hist.latest_ratio(), None);

        // Degenerate canvas: nothing panics.
        let mut empty = ChartCanvas::new(0, 0);
        draw_volume_histogram(&mut empty, &hist);
        draw_fib_levels(&mut empty, &levels, lo, hi);
        assert!(empty.cells().is_empty());
    }
}
