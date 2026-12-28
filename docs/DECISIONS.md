# DECISIONS.md — RustyTrade TUI

Journal of design decisions for the `rustytrade` project. Every new decision
must be appended here, with its context, its alternatives, and its rationale.

## 1. Dependencies and edition

- **Rust edition 2024** — explicit choice in `Cargo.toml`.
- **No async runtime**: `reqwest` with the `blocking` feature. The project is
  small (1 fetch every 15s); an async runtime (`tokio`) would add needless
  complexity. Alternative: async + `tokio`; decision: blocking, for simplicity.
  Consequence: refresh via the `r` key blocks the UI during the fetch (accepted,
  the fetch is short).

## 2. Data sources

- Endpoint: `https://query1.finance.yahoo.com/v8/finance/chart/<ticker>?interval=1d&range=1d`.
- Extraction: `serde_json::Value::pointer` on `/chart/result/0/meta`, with the
  fields `regularMarketPrice`, `chartPreviousClose`, `currency`.
- **`regularMarketChangePercent` not used**: the percentage is computed locally
  in `Quote::pct()` (`delta() / previous_close * 100`). Decision: local
  computation rather than the API field, to avoid depending on a field that
  may be absent or different. The README nevertheless mentions this field as
  present in the structure — to be validated.
- **JSON Pointer `/chart/result/0/meta`**: path of the current code. The real
  API structure (`chart.result[0].meta`) must be validated against the actual
  JSON response from Yahoo before any change in `fetch_one()`.

## 3. Silent error handling

- `fetch()` uses `.ok()` on the request and `.ok()` on the JSON, plus
  `filter_map`: a failing ticker is silently dropped with no message to the
  user. Decision: silent, for robustness of the render loop (an invalid ticker
  does not crash the app). Alternative: display a warning in the footer or in
  the table; decision: kept silent for now, to be revisited if users complain.

## 4. Refreshing and thread

- **Background thread** with `REFRESH_SECS = 15`: the loop checks the
  `AtomicBool` quit flag **before** each `sleep` and each fetch, then locks the
  `Mutex` to update `AppState`.
- **Startup fetch**: the first fetch now also runs synchronously at startup
  (before the main loop, via `fetch_and_update`) so the table is populated
  immediately. If it fails (e.g. no network), the footer shows an error message.
  The background thread still sleeps `REFRESH_SECS` first, so there is no
  double fetch at startup.
- Clean exit via `q`: the `quit` flag stops the thread, then `handle.join()`
  waits for the thread before terminal cleanup (raw mode + alternate screen).

## 5. Rendering and shortcuts

- Layout: table (Ticker / Price / Close / Δ / Δ%) at the top, 1-line footer at
  the bottom (keyboard hints + timestamp of the last update via
  `Instant::elapsed()`).
- Conventional colors: green = up, red = down, `BOLD` on Δ.
- Shortcuts: `q` = quit, `r` = immediate synchronous refresh.
- `render()` locks the `Mutex` and **clones** the `Vec<Quote>` before rendering:
  minimize lock duration so as not to block the refresh thread.

## 6. Default tickers and CLI

- `DEFAULT_TICKERS = ["AAPL", "MSFT", "GOOGL", "TSLA"]` in `yahoo.rs`.
- Tickers are passed as CLI arguments (`std::env::args().skip(1)`); if no
  arguments are provided, the 4 default tickers are used.

## 7. Tests

- `fetch_aapl`: network test on AAPL (`assert price > 0`, `quotes.len() == 1`).
  Decision: a single smoke test for the fetch; no HTTP mock for now (the real
  endpoint is used).
- `config_yaml_roundtrip`: serialize/deserialize roundtrip of the tickers list via `noyalib::compat::serde_yaml`.

## 8. Tickers management and YAML persistence

- **UI keys**: `a` = add mode (collect ticker input), `Enter` = confirm + immediate fetch,
  `Esc` = cancel, `d` = delete the selected ticker (+ refetch), `Up`/`Down` = move selection.
  Selected row highlighted bold in the table; footer shows an input prompt while in add mode.
- **Persistence**: on exit (`q`) save tickers to `tickers.yaml`; at startup load saved list,
  CLI args appended, default tickers used if empty.
- **Dependency migration**: replaced deprecated `serde_yml` (0.0.13 shim) with maintained
  `noyalib` + feature `compat-serde-yaml`, using `noyalib::compat::serde_yaml::{from_str, to_string}`.
  Rationale: avoid unmaintained crate chain; noyalib is pure Rust, `#![forbid(unsafe_code)]`.
- **Borrow fix**: compute index/clone into owned locals *before* mutating fields through the
  `MutexGuard`, to avoid E0502 overlapping immutable/mutable borrows in one expression.


## 9. Ticker search fallback (unknown ticker)

- **Context**: the entered ticker is not found (e.g. `CISCO` instead of `CSCO`). The previous behavior silently dropped it — no message to the user.
- **Decision**: when the entered ticker is not found, the app searches Yahoo Finance by name (`search_by_name`) and shows a popup with the candidates. The user selects with `Up`/`Down` + `Enter` (ticker added) or `Esc` (cancel). If the search returns nothing, the footer displays an error message.
- **Implementation**: `quotes` is read from the JSON root via JSON Pointer `/quotes`; name fields are `shortname`/`longname` (not `shortName`/`longName`). The query is percent-encoded before interpolation into the URL.
- **Alternatives**: no search (status quo ante, silent); search in background without popup. Decision: synchronous search + popup, because the app is small and the user expects an immediate answer.
- **Bonus fix**: the previous `/search/quotes` path never matched (root-level `quotes`), so the search was always empty; test `search_cisco` now validates the path against the real API.


## 10. Quote details (high/low/volume/52w) and bid/ask availability

- **Context**: the user asked to display the day high/low, volume and bid/ask.
- **Decision**: the chart endpoint (`/v8/finance/chart/<ticker>`) provides all of the following in `meta`: `regularMarketDayHigh`, `regularMarketDayLow`, `regularMarketVolume`, `fiftyTwoWeekHigh`, `fiftyTwoWeekLow`. The day open comes from `/chart/result/0/indicators/quote/0/open/0` (note the path is nested under `/chart/result/0`). These are shown in a details box below the table, for the currently selected ticker.
- **Bid/ask not available**: no bid/ask field exists in this endpoint's response. The endpoints that document bid/ask (`/v7/finance/quote`, `/v10/finance/quoteSummary`) return `Unauthorized`/`Invalid Crumb` for anonymous requests. Decision: do not invent a bid/ask value or guess one — those fields are omitted. If a working endpoint becomes available, the same parsing approach can be reused.
- **Volume format**: `format_volume()` renders 17.27M / 842K etc.

## 11. HTTP timeout and failed-ticker reporting (revision of §3)

- **Context**: the reqwest client had no timeout — a hanging Yahoo response could
  block the background fetch thread and, via the `r` key, the UI itself. And a
  failing ticker was silently dropped from the table (decision §3) with no
  indication to the user, even though other parts of the app already show errors.
- **Decision (timeout)**: every client built via `make_client()` now sets
  `.timeout(Duration::from_secs(10))`. 10s is generous for a small JSON payload
  and keeps the worst-case UI freeze acceptable.
- **Decision (error reporting, revisits §3)**: `yahoo::fetch()` now returns a
  `FetchResult { quotes, failed }` instead of silently dropping failures.
  `AppState::failed_tickers` stores the symbols that failed on the last fetch;
  when non-empty, the footer shows `⚠ No data for: X, Y` in place of the
  "Last update" timestamp. The ticker is still dropped from the table (no crash,
  §3's robustness rationale is preserved), but the user is now informed.
- **Alternative**: keep `fetch()` returning `Vec<Quote>` and re-derive failures by
  diffing tickers vs quotes; rejected — explicit `failed` list is clearer and
  preserves the original error information.

## 12. News panel (`n` key) and side-panel layout

- **Context**: the user asked to display the latest news for a ticker in a panel
  next to the quotes table, opened with `n`.
- **Data source**: the same search endpoint as the ticker search
  (`/v1/finance/search?q=<ticker>&newsCount=10&quotesCount=0`), reading the
  `news` array at the JSON root: `title`, `publisher`, `link`,
  `providerPublishTime` (Unix seconds). No extra dependency; the dedicated
  `/v1/finance/news` endpoint would add nothing.
- **Decision (interaction)**: `n` on a selected ticker fetches its news
  synchronously (consistent with decision §1: blocking fetches, accepted freeze)
  and opens a side panel to the right of the table. `n` again on another ticker
  replaces the panel; `Esc` or `n` closes it. Deleting the ticker closes the panel.
  If the fetch fails or returns nothing, the footer shows the error and no panel opens.
- **Decision (layout)**: the panel only appears when the terminal is at least
  100 columns wide; it takes one third of the width (min 30). Below that, the
  table keeps the full width (news still fetched, but not shown).
- **Bonus fix**: the `a` / `r` / `d` key arms used to swallow those letters while
  in add mode (they could not be typed into the ticker input). They now use
  match guards (`KeyCode::Char('a') if !guard.adding`) so characters fall through
  to the input; same pattern for the new `n`.
- **Tests**: `fetch_news_aapl` validates the endpoint and the `news` path against
  the real API (network required, like `fetch_aapl`).

## 13. News article summaries (RSS enrichment)

- **Context**: the news panel only showed titles. The search endpoint
  (`/v1/finance/search`) does not return article summaries — only
  `title`/`publisher`/`link`/`providerPublishTime`/`uuid`.
- **Decision**: summaries are fetched from the Yahoo RSS feed
  (`https://feeds.finance.yahoo.com/rss/2.0/headline?s=<ticker>&region=US&lang=en-US`)
  and merged by matching the search item's `uuid` against the RSS item's `guid`
  (they are the same identifier). New dependency: `rss` 2 (pure Rust, on top of
  `quick-xml`) to parse the feed. `NewsItem` gains `summary: Option<String>`.
- **Graceful degradation**: if the RSS request or parsing fails, the map is
  empty and the panel simply shows titles without summaries — news are never
  lost because of the feed.
- **Rendering**: the news paragraph uses `.wrap(Wrap { trim: true })` so titles
  and summaries wrap inside the panel instead of being clipped.
- **Alternatives**: scraping the article HTML page for full text (fragile,
  heavy); a news API with summaries (none anonymous). Decision: RSS, because it
  is free, anonymous, and the guid/uuid match is exact.

## 14. News navigation: Tab focus + bottom article detail

- **Context**: the user asked for a two-level news interaction instead of
  summaries inline in the side panel: `n` opens the title list, `Tab` moves the
  keyboard focus into the panel, `Up`/`Down` navigate the news, `Space` opens
  the article detail in a bottom panel, `Esc` exits.
- **Decision (state)**: `AppState` gains `news_focus: bool` (toggled by `Tab`,
  only when the panel is open), `news_selected: usize` (news cursor) and
  `news_detail: Option<usize>` (article shown in the bottom panel). All three
  are reset when a fresh fetch replaces the panel (`n`) or the ticker is
  deleted (`d`).
- **Decision (keys)**: when `news_focus` is true, `Up`/`Down` move the news
  cursor instead of the ticker table (match guards placed before the table
  arms); `Space` opens the detail of the cursor's article. `Esc` closes one
  layer at a time: article detail → news focus → news panel → add mode.
- **Decision (rendering)**: the news list shows titles + meta only (no inline
  summaries anymore); the focused panel gets a yellow border and a `>` marker
  + inverted colors on the selected row. The bottom article panel (9 lines,
  only when the terminal is tall enough) shows the bold title, publisher +
  age, the RSS summary and the (underlined, cyan) article link.
- **Alternatives**: mouse clicks (crossterm mouse support, rejected for now —
  keyboard-only app); a modal popup for the detail (rejected: the user asked
  for a bottom panel, keeping the list visible).

## 15. Fast quit: interruptible sleep and abortable fetch

- **Context**: pressing `q` froze the app for a few seconds before the shell
  prompt came back. Two causes: the background thread only checks the quit flag
  **after** its `thread::sleep(REFRESH_SECS)` (exit could wait up to 15s), and an
  in-flight fetch walked through **all** tickers sequentially before the flag
  was re-checked.
- **Decision**: the `AtomicBool` quit flag is replaced by a `QuitSignal`
  (`Mutex<bool>` + `Condvar`) with three methods: `notify()` (set + wake),
  `is_set()` and `wait(dur)` — `wait` uses `wait_timeout_while(|f| !*f)`, so the
  refresh sleep is **interruptible**: `q` wakes the thread immediately.
- **Decision (abortable fetch)**: `yahoo::fetch()` now takes a
  `should_stop: impl Fn() -> bool` predicate consulted before each ticker. The
  background thread passes `|| quit.is_set()`; UI-thread callers (`r`, add,
  search probe) pass `|| false` — a user-initiated refresh must complete.
  `FetchResult` gains `aborted: bool`; an aborted fetch does not overwrite the
  shared state with partial data.
- **Remaining delay**: a single in-flight HTTP request still has to finish
  (bounded by the 10s timeout of section 11); in practice it is a fraction of
  a second. Alternative considered: `reqwest` cancellation via channels —
  rejected as unnecessary complexity for a sub-second gain.

## 16. Chart panel (`g` key): braille line chart with period switching

- **Context**: the user asked for a financial chart in a dedicated panel,
  opened with `g`, defaulting to the day view, with a toggle between 1D, 5D,
  1M, 6M, YTD, 1Y, 5Y, MAX and a custom start/end range.
- **Decision (rendering)**: the chart is drawn with **braille characters**
  (U+2800 block): each cell is a 2×4 grid of dots, giving 2×width × 4×height
  resolution without any new dependency (the `ratatui` `Chart`/canvas widget
  was rejected: heavier API, and the braille renderer is ~60 self-contained
  lines). The series is downsampled by bucket-averaging to 2×width points,
  scaled between min/max, and rasterized segment by segment (straight-line
  fill). Green when the last close ≥ the first close, red otherwise; the block
  title shows min/max, and a bottom axis line shows the first/last dates plus
  the last price.
- **Decision (data)**: `yahoo::fetch_chart()` reuses the `v8/finance/chart`
  endpoint with a `ChartSpec` enum: `Range { interval, range }` for the fixed
  periods (1D = `5m/1d`, 5D = `30m/5d`, 1M/6M/1Y/5Y = `1d`, MAX = `1mo/max`)
  and `Custom { period1, period2 }` (Unix seconds, `interval=1d`) for YTD and
  the custom range. YTD is computed locally from the current date (no dedicated
  Yahoo range). **Gotcha**: the live API currently returns a *flat* close array
  (`indicators.quote[0].close = [prices]`) instead of the documented nested
  `[[prices]]` — `fetch_chart` accepts both shapes.
- **Decision (dates)**: custom dates are typed as `YYYY-MM-DD` (start, then
  end, each validated with `Enter`). Date ↔ day-count conversion uses Howard
  Hinnant's civil-calendar algorithms (`days_from_civil` / `civil_from_days`),
  avoiding a `chrono` dependency for two functions.
- **Decision (axis ticks)**: the bottom axis shows more than the two endpoints:
  up to 6 intermediate ticks (≈ one per 18 columns), each snapped to the
  **nearest real data point** (true trading times, not linear interpolation).
  The tick format adapts to the series span (`axis_tick_label()`): `HH:MM`
  intraday, `MM-DD` up to ~4 months, `YYYY-MM` beyond. Labels are written into
  a space buffer with overlap guards (cursor from the left label, 2-cell gap
  before the right label) instead of concatenated spans.
- **Decision (height)**: the panel takes **all the leftover rows**: the table
  keeps exactly borders (2) + header (1) + `min(n, 8)` ticker rows, and the
  chart gets everything above it (so up to 8 tickers stay visible). The chart
  is only rendered when at least 4 rows remain for it; otherwise `g` opens the
  panel state but the chart stays hidden on very short terminals.
- **Decision (interaction)**: `g` toggles the panel (opening fetches the
  selected ticker with the 1D default); `1`–`8` switch the period; `c` starts
  the custom-range edition (all keys consumed until validated or `Esc`
  cancels); the chart **follows the selection** (`Up`/`Down` repoint the panel
  to the new ticker via `chart_follows_selection()` and refetch, **keeping the
  current period/date settings**) and `r` refreshes it. Fetches are synchronous like `r`/`n`
  (sections 1 and 12): a single-ticker chart fetch takes a fraction of a
  second. Deleting the chart's ticker (`d`) closes the panel; `Esc` closes it
  as one more layer (detail → news focus → news → chart → add mode).
- **Alternatives**: an async fetch thread for the chart (rejected for now to
  stay consistent with the blocking style, see §1); `ratatui::widgets::Chart`
  with axes (rejected: less crisp in a plain terminal, more code).

## 17. Quote details moved into the table (details box removed)

- **Context**: the bottom "Details — X" box showed Open / Prev Close / High /
  Low / Volume / 52w high-low for the selected ticker only. The user asked to
  put **all** the quote information in the ticker window (the table) instead.
- **Decision**: the details box is removed; the table now carries the details
  as columns. The four base columns (Ticker 12, Price/Δ/Δ% 10 each + borders)
  are always rendered; the optional columns (Close, Open, High, Low, Volume,
  52wH, 52wL — 10 cells each) are appended **in that priority order** while the
  table width allows (`fit_optional_columns()`), so the table degrades
  gracefully on narrow terminals instead of clipping or wrapping. The column
  fit uses `table_area.width`, hence the news side panel shrinking the table
  also drops the lowest-priority columns.
- **Trade-off accepted**: on narrow terminals only some details are visible;
  a horizontal-scroll mode was rejected for now (would need a new key binding
  and scroll state per panel).
- **Layout side effect**: freeing the 6-row details box gives more room to the
  table rows and to the chart panel (§16); the vertical stack is now
  table/news → chart (`g`) → article detail (`Space`) → footer.

## 18. Chart price-action analysis: pure `analysis` module + per-analysis toggles

- **Context**: port of the desktop app's D-020 decision
  (RustyTrade `docs/DECISIONS.md`): the chart panel should offer independently
  toggleable price-action overlays computed from the fetched series. The
  desktop app drives them from an *Analysis* pull-down menu; a plain TUI has no
  menu widget worth the dependency, so the toggles become single keys.
- **Decision (data)**: `yahoo::ChartPoint` grows `open`/`high`/`low`/`volume`,
  read from the chart endpoint's `indicators.quote[0]` series (the same
  flat-or-nested shape handling as the closes, factored into `series_at()`).
  Rows missing a close are still dropped; a null/missing `open`/`high`/`low`
  mirrors the close, so thin series degrade to dojis (no pattern) instead of
  skewing the scale; a missing volume reads `0.0`.
- **Decision (module)**: all heuristics live in a new pure module,
  `src/analysis.rs` — fractal swing pivots (5-candle lookback on each side),
  pivot-price clustering into support/resistance levels (cluster mean within
  2 %, at least two touches), a linear-regression trend channel (least-squares
  mid line, rails at the extreme residuals clamped to include the mid line),
  and a candlestick pattern scan (hammer: lower wick ≥ 2× body and upper wick
  ≤ 0.35× body; shooting star: mirrored; bullish/bearish engulfing: opposite
  bodies, the new one covering the previous). Wick/body comparisons use a
  `1e-9` epsilon: floating-point wick lengths are never exactly equal. The
  thresholds are starting values, deliberately not configurable until there is
  a reason. Unit tested in isolation; `main.rs` only maps results onto the
  plot.
- **Decision (interaction)**: three keys while the chart is open — `s`
  (support/resistance levels), `t` (trend channel), `p` (candlestick
  patterns). All off by default; the toggles are **ephemeral view state** on
  the `ChartPanel` (kept when the period or the followed selection changes,
  never written to `tickers.yaml` — same rationale as the desktop app: the
  overlays are a pure view of the same series, nothing else is fetched).
- **Decision (rendering)**: the chart's braille renderer is refactored into
  composable helpers (`dot_grid` / `raster_segment` / a small `ChartCanvas` of
  `(char, Style)` cells) so the overlays can carry their own colours on top of
  the monochrome price line: levels are dim horizontal rules (light green
  support / light red resistance, classified against the last close), the
  channel is a magenta mid line plus dark-gray rails sampled once per
  sub-column, patterns are bold `▲`/`▼` markers on the closes. The pattern
  detections also feed a one-row strip above the axis listing the three most
  recent, newest first, colour-coded. When the levels or the channel are
  enabled, the price scale widens to the wick extremes (they can sit outside
  the close range); the plain view keeps the close-only scale.
- **Alternatives**: a popup analysis menu mirroring the desktop app's
  (rejected: three keys are cheaper to use than a popup + navigation, and the
  footer already documents them); per-cell ANSI colouring via `ratatui`
  canvas (rejected: the braille `ChartCanvas` stays dependency-free and
  self-contained, §16). The desktop app's later overlays (chart figures
  D-021, indicators D-022, volume/Fibonacci D-023) were not ported yet at that
  point — the `analysis` module and the toggle fields are the extension points
  (ported in §19, §20 and §21).

## 19. Chart figures (geometric patterns) on the chart

- **Context**: port of the desktop app's D-021 — reversal and continuation
  figures traced on the braille chart. Same split as §18: the heuristics live
  in `src/analysis.rs`, pure and unit tested; `main.rs` only maps results onto
  the plot.
- **Decision (detection)**: `analysis::chart_patterns` runs every detector
  independently and overlaps are allowed — a real chart legitimately matches
  several figures at once (the flat top of a triangle is also a double top).
  Two families:
  - *Reversal figures, from the same fractal swings as §18*: **double top /
    bottom** (two consecutive swing extremes within 2 % of each other with a
    valley/rebound at least 3 % away between them); **head and shoulders** and
    its inverse (three consecutive swings where the middle clears the
    shoulders' mean by 1 %, the shoulders within 3 % of each other; the
    neckline runs through the two opposite extremes between them).
  - *Continuation figures, from the close path*: **triangles** (swing-high and
    swing-low lines fitted first-to-last, at least three swings each; a line
    moving less than 3 % is "flat"; converging both = symmetrical, flat highs
    + rising lows = ascending, falling highs + flat lows = descending);
    **flags / pennants** (a pole of 5–20 candles moving at least 5 %, anchored
    on its local extreme, followed by a narrow consolidation of 3–15 candles
    within half the pole's move; converging = pennant, drifting against the
    pole by less than a quarter of its slope = flag); **cup and handle** (a
    rounded slide and recovery of at least 5 % over 12–80 candles, rims within
    2 %, the bottom in the middle half, falling then rising, followed by a
    pullback of at least 1 % within 10 candles).
  Each figure is a `FigureMatch`: the outline `points` (drawing order), an
  optional secondary line (`secondary`: neckline, lower triangle boundary) and
  a `start..end` span; results are ordered by `start`.
- **Decision (interaction)**: one more key while the chart is open — `f`
  (figures) — next to `s`/`t`/`p`; `ChartPanel::show_figures`, off by default,
  ephemeral like the §18 toggles (never written to `tickers.yaml`).
- **Decision (rendering)**: each outline is rasterized as a dotted polyline
  (segment rasterization, the same machinery as the price line) in the
  figure's direction colour — light green bullish, light red bearish, light
  yellow direction-neutral (the symmetrical triangle) — and the secondary line
  in dark gray. The price scale widens to the wick extremes while figures are
  on, since their anchors can sit outside the close range. The "Patterns:"
  strip now merges the latest candlestick patterns and figures, newest first,
  colour-coded bullish/bearish/neutral.
- **Alternatives**: detecting a single figure per series (rejected, same as §18
  for candlestick patterns); drawing the figure over a re-traced price line
  (rejected: the outline keeps its own colour and trace so it stays readable on
  top of the price line).

## 20. Mathematical indicators on the chart

- **Context**: port of the desktop app's D-022 — a Price indicators group
  (moving averages, Bollinger bands, Ichimoku cloud) and an Oscillators group
  (RSI 14, MACD 12/26/9). Same split as §18/§19: the computations live in
  `src/analysis.rs` as pure, unit-tested functions; `main.rs` only maps
  results onto the view.
- **Decision (computation)**: all indicators are pure functions over the
  fetched closes — `sma`, `ema` (seeded with the SMA of the first `period`
  samples, smoothed with `2 / (period + 1)`), Wilder's `rsi` (a flat series
  reads 50, `loss == 0` reads 100, a one-way slide 0 — unit tested by hand),
  `macd` (fast/slow EMA difference, signal EMA over the defined values only,
  histogram), `bollinger` (20-period SMA ± 2 population standard deviations),
  `ichimoku` (Tenkan 9 / Kijun 26 range midpoints, Senkou spans A/B, Chikou
  displaced by 26) and `ma_crosses` (golden/death crosses of the SMA 50 ×
  SMA 200). Simplification inherited from the desktop app: the Senkou spans
  are drawn at the index they are computed for minus the 26-candle
  displacement — the cloud's future projection beyond the last candle is not
  rendered, since the plot maps exactly the fetched series. No memoization:
  the series are short (≤ a few thousand closes) and a recomputation per
  render costs less than tracking series identity.
- **Decision (interaction)**: five more keys while the chart is open — `m`
  (moving averages), `b` (Bollinger bands), `i` (Ichimoku), `r` (RSI pane;
  `r` still refreshes when the chart is closed — the chart-guarded arm
  shadows it first), `x` (MACD pane). Same ephemeral rules as §18: off by
  default, kept across period/ticker changes, never persisted.
- **Decision (rendering)**: the price overlays share the price canvas — SMAs
  blue/cyan/light-blue (longer period = more opaque), EMAs gray/dark-gray
  (fainter than the SMAs), golden/death crosses as bold marker dots; the
  Bollinger envelope is filled faintly (dark-gray dots) with the three lines
  stroked; the Ichimoku cloud is filled per column (light green when span A
  leads, light red otherwise) with the spans, Tenkan, Kijun and Chikou
  stroked. RSI and MACD are **not** price-scaled, so each gets its own small
  canvas below the price plot (a muted title row + 3 rows, same width and x
  alignment): RSI on a fixed 0–100 scale with dim 30/70 zone lines (the title
  tints the latest value red ≥ 70 / green ≤ 30), MACD on a symmetric scale
  around a zero line with a green/red histogram plus the MACD (cyan) and
  signal (light yellow) lines. A muted readout row lists the latest value of
  every enabled indicator (SMA 20 …, RSI …, MACD … / …) and joins the latest
  cross as Golden/Death cross, truncated to the panel width.
- **Alternatives**: the desktop app's checkbox Analysis menu (rejected, same
  as §18 — single keys are cheaper); memoizing the indicator computation per
  toggle + series identity (rejected: needless state for a sub-millisecond
  computation on these series lengths).

## 21. Volume histogram and Fibonacci retracements on the chart

- **Context**: port of the desktop app's D-023 — the last two overlays of the
  price-action family. Same split as §18–20: the computation lives in
  `src/analysis.rs`, pure and unit tested; `main.rs` only maps the results
  onto the view box.
- **Decision (data)**: `yahoo::ChartPoint` already carries `volume: f64`, read
  from the chart endpoint's `indicators.quote[0].volume` series (§18); a
  missing or null sample reads `0.0`. Indices and currencies carry no volume,
  so a volume-less series simply draws no bars and no readout —
  `analysis::VolumeHistogram::is_empty()` is the single guard (its `max` is
  `0.0`). `analysis::volume_histogram()` maps the points to one `VolumeBar`
  per candle (the volume, clamped to non-negative, plus `up` — `close >= open`,
  a doji reading as an up close) together with the series' `max` (the bars'
  scale) and `mean` (the readout's denominator); `latest_ratio()` is the latest
  volume over the mean.
- **Decision (histogram placement)**: the volume is not price-scaled, so the
  histogram is drawn in the bottom `VOLUME_BAND_PCT` (20 %) of the price plot's
  view box instead of a separate pane. It shares the price plot's x alignment
  exactly, and reserving an oscillator pane (RSI/MACD, §20) for it would cost
  vertical space for a signal that only needs to be compared, not read
  precisely. Drawing: one bar per candle, `VOLUME_BAR_WIDTH_PCT` (60 %) of the
  x step and at least one sub-column wide, green on an up close / red on a down
  close, scaled to the series' maximum with a one-sub-row minimum height so a
  tiny volume still reads as a bar.
- **Decision (Fibonacci)**: the dominant swing is the span between the
  absolute lowest low and the highest high of the fetched series, ordered in
  time (`analysis::dominant_swing()`; `up` when the high came after the low).
  The `FIB_RATIOS` levels (38.2 % / 50 % / 61.8 %) are measured *back from the
  swing's end extreme*: a rising swing retraces down from its high, a falling
  swing up from its low. A flat series (no range) reports no swing at all.
- **Decision (interaction)**: two more keys while the chart is open — `v`
  (volume histogram) and `F` (Fibonacci retracements; `F` = shift+`f`, since
  `f` is already the chart figures). Both join the Price action group of the
  desktop app's Analysis menu, and both are plain ephemeral toggles like the
  others: `ChartPanel::show_volume` / `show_fib`, off by default, kept across
  period/ticker changes, never written to `tickers.yaml`.
- **Decision (rendering)**: the bars go into the braille canvas *before* the
  price line, so the line keeps its glyph on top of them (the canvas' layering
  rule of §16: a later layer never loses a glyph to a blank dot). The braille
  `Style` has no alpha channel, so the desktop app's 35 % bar alpha is
  approximated with `Modifier::DIM` on the green/red hue — the bars stay a
  background layer, visually below the line. The retracement grid is drawn like
  the support/resistance rules: full-width `─` cells in the channel hue
  (magenta), the 50 % level slightly stronger (undimmed). The grid rides the
  **widened** price scale, since its anchors are wick extremes. The readout row
  gains `Vol ×2.3` (latest volume over the series' mean — the credibility
  signal for breakouts) and `Fib 38.2 % … / 50 % … / 61.8 % …`.
- **Alternatives**: a dedicated volume pane below the price plot (rejected:
  vertical space for a comparison-only signal, and the x alignment would need
  re-deriving per pane); drawing the retracements as a polyline over the swing
  (rejected: they are horizontal price levels, so horizontal rules read exactly
  like the §18 support/resistance ones); a lowercase key for Fibonacci (none
  free in the price-action group — `s`/`t`/`p`/`f` are taken, so the shift
  variant keeps the mnemonic).

## 22. Chart focus (Tab) and the candle cursor (←/→)

- **Context**: the chart panel was read-only — the analysis toggles could be
  switched but no single candle could be inspected. The news panel already had
  a focus model (§12/§14: `Tab` moves the focus into it, arrow keys navigate
  it, `Esc` steps out one layer at a time); the chart gets the same treatment,
  plus a cursor over the series and a small OHLCV readout.
- **Decision (focus)**: `Tab` stops being a news-only toggle and becomes a
  **focus ring** over the open panels: table → news → chart → table. Closed
  panels are skipped, so with only the news open the old behaviour is unchanged
  (table ↔ news) and with only the chart open it is table ↔ chart. Leaving a
  panel always returns to the table, so the ring never dead-ends (an earlier
  chart → news step made the ring oscillate between the two panels). State:
  `AppState::chart_focus`, next to `news_focus`; the focused panel marks itself
  with a yellow border and its hints in the border title (the chart already did
  that for the news panel).
- **Decision (cursor)**: while the chart is focused, `←`/`→` move a candle
  cursor along the fetched series (`AppState::chart_cursor`), clamped at both
  ends. `↑`/`↓` are inert while the chart is focused: moving the table
  selection would silently swap the chart's ticker and reset the cursor, which
  is exactly what the focus is meant to prevent (`Tab` goes back to the table
  for that). The cursor parks on the **latest** candle when the chart gains
  focus — the most recent candle is the one worth reading first.
- **Decision (cursor state)**: the index is stored, not derived, and clamped on
  every use (`chart_cursor_index()`) instead of being repaired at each mutation:
  a period switch, a custom range or a ticker change replaces the series under
  the cursor, and a clamped read is correct by construction. It is reset when
  the chart closes or becomes stale (`d` deleting its ticker).
- **Decision (rendering)**: two additions. On the plot, a crosshair on the
  cursor candle — a dim vertical `│` rule down the canvas plus a bold `●` on
  its close, drawn last so it survives every overlay (§18–21). Under the plot,
  a three-row bordered strip (`render_candle_detail`): `Candle i/n — TICKER —
  <date> — O … H … L … C … Vol … Δ` with the close colour-coded against its own
  open and `Δ` the move against the previous candle. The strip's rows are taken
  out of the chart's height (the table keeps exactly the space it needs, §17) and
  only when the terminal has room for them — a cramped terminal keeps the chart
  instead of the readout. A series without volume (indices, currencies, §21)
  hides the `Vol` field rather than printing a meaningless `0`.
- **Decision (layering)**: `Esc` inserts the chart focus between the news panel
  and the chart panel (detail → news focus → news → chart focus → chart → add
  mode), so leaving a panel and closing it stay two distinct steps.
- **Alternatives**: a separate key to focus the chart (rejected: `Tab` is the
  established focus key and the ring keeps one mental model for both panels);
  the OHLCV readout as a line inside the chart's canvas (rejected: the user
  asked for a panel, and a bordered strip keeps the readout readable while the
  cursor keeps moving — it is re-drawn at a fixed place, not woven into the
  braille cells); the cursor as a `Option<usize>` recomputed from the mouse or
  the selection (rejected: no mouse support in crossterm's event loop here, and
  the selection already addresses the ticker, not the candle);
  `Home`/`End` or a paged jump (deferred: single-candle steps are enough for a
  first pass, and no key was free for the extra bindings).

## 23. GitHub Actions CI/CD (ported from the desktop RustyTrade repo)

**Context.** The repository now carries the same four workflows as the
desktop RustyTrade project (`hgomez/RustyTrade`), adapted to the TUI:

- `ci.yml` — build, tests, `cargo fmt --check`, `cargo clippy --all-targets
  -- -D warnings` and a `cargo audit` job, on every push/PR. Toolchain pinned
  to Rust 1.100 (matches the local toolchain; edition 2024 needs >= 1.85).
- `docker.yml` + `Dockerfile` — multi-arch (amd64/arm64, native runners, no
  QEMU) image published to GHCR: `edge` on main, `X.Y.Z` + `latest` on tags.
- `release.yml` — six release targets on `vX.Y.Z` tags; Linux builds inside a
  digest-pinned `debian:12` container (glibc 2.36 baseline) and are packaged
  as `.tar.gz`/`.deb`/`.rpm`; macOS x86_64 cross-compiled from the arm64 host.
- `plumber.yml` + `.plumber.yaml` — workflow security scan gated at 90 points.

**Adaptations vs the desktop repo.**
1. *No GUI libraries*: the TUI links nothing beyond libc/libgcc; the
   wayland/xkbcommon dev packages and the `.deb`/`.rpm` GUI runtime
   dependencies were dropped.
2. *OpenSSL*: `reqwest` here uses its default TLS backend (native-tls), so
   the Linux build needs `libssl-dev`/`pkg-config` and the `.deb` Depends on
   `libssl3` (the desktop repo locks to rustls and has neither). The runtime
   Docker image installs the `openssl` package to pull the right shared
   libraries on any Debian version.
3. *Network tests*: the live Yahoo tests in `yahoo.rs` are `#[ignore]`-marked
   (same convention as the desktop repo) so `cargo test` in CI is fully
   offline; run them locally with `cargo test -- --include-ignored`.
4. *Formatting/lints*: the codebase was reformatted with `cargo fmt` and made
   clippy-clean (`-D warnings`); the pixel-grid drawing loops carry
   `#[allow(clippy::needless_range_loop)]` and `draw_moving_averages`
   `#[allow(clippy::too_many_arguments)]` — indexed grid writes and a single
   pass over the six MA series are the natural shape there.
5. *Container state*: `tickers.yaml` is read/written in the working directory,
   so the image uses `WORKDIR /data`; run with a volume on `/data` to persist
   the tickers list.

All third-party actions stay SHA-pinned (Swatinem/rust-cache,
getplumber/plumber, official actions/*), per the `.plumber.yaml` allowlist.

---

## 24. Security audit: noyalib bumped to 0.0.65 (RUSTSEC-2026-0333)

`cargo audit` (CI job `security_audit`) flagged noyalib 0.0.5 with
RUSTSEC-2026-0333 — *resource budgets not enforced on the typed
deserialization path* — the only hard vulnerability blocking CI. The
patched range starts at 0.0.53.

**Decision**: bump to **0.0.65** (latest stable at the time) rather than
the minimal 0.0.53, since the crate exposes the same API across the
0.0.x line and a newer patch level is strictly safer.

- The surface we use is tiny: `noyalib::compat::serde_yaml::{from_str,
  to_string}` only (`src/main.rs`), and the `compat-serde-yaml` feature
  still exists on 0.0.65 (verified against the crates.io index), so the
  upgrade is API-compatible; the YAML roundtrip test
  (`config_yaml_roundtrip`) passes unchanged.
- Remaining audit findings are **warnings** only (non-blocking, `cargo
  audit` exits 0): `lru` 0.12 (unsound, transitive via ratatui 0.29 —
  resolved by the planned ratatui 0.30 bump), `paste` (unmaintained,
  also via ratatui) and `chrono` (unmaintained, transitive via
  `rss` → `atom_syndication`, no fix available upstream).

---

## 25. ratatui 0.30 + crossterm 0.29 upgrade (clears the lru/paste advisories)

After the noyalib bump (§24), the remaining `cargo audit` warnings were
`lru` 0.12 (two *unsound* advisories, RUSTSEC-2026-0002 / RUSTSEC-2026-0253)
and `paste` (unmaintained, RUSTSEC-2024-0436) — both transitive via ratatui
0.29.

**Decision**: bump ratatui to **0.30.2** and align the direct `crossterm`
dependency to **0.29** (ratatui 0.30 splits into `ratatui-core` /
`ratatui-widgets` / `ratatui-crossterm` and consumes crossterm 0.29; keeping
crossterm 0.28 direct would have left two crossterm versions in the lock
file).

- `lru` resolves to 0.18.5 (both advisories patched) and `paste` is gone
  from the tree entirely — `cargo audit` now exits 0 with a single allowed
  warning left (`chrono` unmaintained, transitive via `rss` →
  `atom_syndication`, no upstream fix).
- The 0.29 → 0.30 upgrade required **no source changes**: the public API
  used by `src/main.rs` (Table, chart, paragraph, etc.) is unchanged; the
  crate split is transparent through the `ratatui` re-exports. `cargo test`
  (43 passed), `cargo fmt --check` and `cargo clippy -D warnings` all pass.
- `reqwest` 0.13 exists but was deliberately left at 0.12: the blocking API
  we rely on is stable there and 0.13 is a major bump to evaluate separately.

---

## 26. Formal audit ignore: `.cargo/audit.toml` (chrono)

The last remaining advisory (`chrono` unmaintained, RUSTSEC-2026-0543,
transitive via `rss` → `atom_syndication`, no upstream fix) is now
explicitly ignored in `.cargo/audit.toml` so `cargo audit` exits clean
without any warning noise. Note: cargo-audit 0.23 only picks up the config
from `.cargo/audit.toml` — a root-level `audit.toml` is **not** loaded —
hence the location. Any future ignore must be added here with a comment
justifying why the advisory cannot be fixed upstream.

---

## 27. Dev build profile: reduced debug info (`cargo crush analyze`)

`cargo crush analyze` flagged that dev/test builds carried `full` debug
info: most of the size of every binary and of each link, paid on every
rebuild. `[profile.dev]` now sets `debug = "line-tables-only"` (backtraces
keep file:line for our own code) and `[profile.dev.package."*"]` sets
`debug = false` (dependencies are rarely stepped into, but their debug
info was copied into every executable we link). Release profiles are
untouched. Follow-up: run `cargo crush gc` after the change so the old
full-debug artifacts cargo leaves behind are deleted.

---

## 28. Named ticker lists: `.rtt` files (`S` save / `l` load keys)

Beyond the working list auto-saved to `tickers.yaml` on quit, users can keep
several named ticker lists and switch between them at runtime.

- **Keys**: `S` opens a save mode (type a name, `Enter` confirms, `Esc`
  cancels — the `.rtt` extension is appended automatically); `l` opens a
  popup browser over the saved lists (`Up`/`Down` to move, `Enter` loads,
  `Esc` cancels), reusing the search-popup pattern. `S` is uppercase because
  lowercase `s` already toggles the support/resistance levels while the chart
  is open.
- **Storage**: `$XDG_CONFIG_HOME/rustytrade/lists/`, falling back to
  `~/.config/rustytrade/lists/`; the directory is created on the first save.
  Alternative: a `lists/` folder in the working directory — rejected to avoid
  cluttering the CWD.
- **Format**: the same YAML shape as `tickers.yaml` (`tickers: [...]`), so
  lists stay readable and editable with any YAML tool, and the existing
  `Config` struct is reused — no new dependency. On load, tickers are
  trimmed, uppercased, empty entries dropped and duplicates removed
  (case-insensitive).
- **Load semantics**: loading replaces the current list (`selected = 0`),
  closes the news/chart panels when their ticker is no longer in the list,
  then refetches. The working list still saves to `tickers.yaml` on `q`.
- **Feedback**: a transient green footer message (`message` field in
  `AppState`, cleared on the next key) reports success; failures reuse the
  existing red footer error.

---

## 29. Dependabot: automated dependency bumps (cargo + github-actions)

**Context.** `.github/dependabot.yml` was added (PR #17, commit `4bbac75`) to
keep third-party dependencies current between manual releases:

- **cargo** ecosystem at the repo root: weekly schedule, capped at 5 open PRs,
  with minor and patch bumps grouped into a single PR (`cargo-minor-patch`)
  to keep reviews small.
- **github-actions** ecosystem: weekly schedule for the actions used by the
  four workflows (`ci.yml`, `docker.yml`, `release.yml`, `plumber.yml`), also
  capped at 5 open PRs.

**Rationale.** The project already has two complementary safety nets: the
`cargo audit` job in `ci.yml` (advisories flagged after the fact, with the
`.cargo/audit.toml` ignore list documented in §26) and the manual convention
of checking crate versions before any bump (AGENTS.md, *Project
conventions*). Dependabot closes the loop by proposing updates automatically,
without relying on human discipline to remember to run `cargo search`.

**Choices and alternatives.**
- *Weekly, not daily*: a small TUI project gains little from daily bumps, and
  daily checks generate PR noise; weekly matches the release cadence.
- *Minor/patch grouped, majors separate*: major bumps often need changelog
  review and migration work, so they stay as individual PRs rather than being
  swallowed by the grouped update.
- *`open-pull-requests-limit: 5`*: prevents an update-PR backlog from piling
  up while CI is red elsewhere.
- *GitHub Actions coverage*: the workflows pin third-party actions by SHA
  (see §23); Dependabot's `github-actions` ecosystem keeps those pins current
  alongside the `.plumber.yaml` allowlist.
- *Alternative rejected*: manual `cargo update` + `cargo audit` only — it
  covers neither GitHub Actions nor the proactive "newest stable version"
  convention.

**Follow-up.** Dependabot bumps edit `Cargo.toml`/`Cargo.lock`, so after
merging a Dependabot PR run `cargo crush gc` locally (AGENTS.md convention:
any dependency change triggers a cleanup of stale build artifacts).

---

## 30. docker.yml: GHCR login through a `pass` credential helper

**Context.** `docker.yml` logged in to GHCR with
`echo "$GH_TOKEN" | docker login ghcr.io ...`, which stores the token in a
plaintext `~/.docker/config.json` — exactly what the Docker CLI warns about
("WARNING! Your password will be stored unencrypted"). While the token is
job-scoped and ephemeral, the plaintext-at-rest state is avoidable.

**Change.** The login steps (build and publish jobs) now mirror the desktop
RustyTrade repo (`hgomez/RustyTrade`, `.github/workflows/docker.yml`):

1. install `gnupg2`, `pass` and `golang-docker-credential-helpers`;
2. generate a passphrase-less GPG key inside the runner's home (never leaves
   the ephemeral job VM);
3. `pass init` with that key and register `pass` as the Docker credential
   helper **for `ghcr.io` only** (`credHelpers`, not the global
   `credsStore`);
4. `docker login` as before (token over stdin, never in the process list);
5. an `if: always()` **Log out of GHCR** step erases the credential after
   the job (`|| true` because `docker logout` fails when nothing is stored).

**Rationale.** The token is encrypted at rest with a key that exists only in
the job VM, the plaintext-config warning disappears, and the pattern is the
one already reviewed and running in the desktop repo — no divergence between
the two projects. The `ghcr.io`-only scoping keeps `docker.io` lookups from
going through the helper.

**Alternatives rejected.** `docker/login-action` (third-party action, outside
the Plumber allowlist of official actions); a longer-lived PAT in a repo
secret (broader blast radius than the workflow token); leaving it as-is (the
warning is real and the fix is cheap).

## 31. Toolchain and plumber pins bumped (Rust 1.101, plumber 0.7.40)

**Context.** The local toolchain is rustc 1.101.0 (the current stable
release), but §23 pinned CI, `release.yml` and the Dockerfile to Rust 1.100
("matches the local toolchain" — no longer true after the local bump). On
the plumber side, `plumber.yml` ran v0.7.39 while `mise.toml` still pinned
0.7.38; the latest release is v0.7.40.

**Change.** Rust pin 1.100 → 1.101 in `ci.yml` (install + default),
`release.yml` (both toolchain steps, including the container job's
`rustup-init --default-toolchain`) and the Dockerfile; `getplumber/plumber`
0.7.39/0.7.38 → 0.7.40 in `plumber.yml` (SHA-pinned `f2818a49…`, `version:`
input) and `mise.toml`, bringing the two plumber pins back in sync.

**Rationale.** Edition 2024 only requires >= 1.85, so 1.101 is safe; the
`rustup-init` SHA-256 checksums are unchanged (re-verified against
`static.rust-lang.org`: `dd881cd2…` x86_64, `62688ed6…` aarch64) because the
checksum covers the rustup-init binary, not the toolchain it installs. The
plumber bump keeps the CI scanner and the mise-pinned local binary on the
same release.

**Alternatives rejected.** Moving CI to an unpinned/`stable` toolchain (the
pinned version exists precisely so CI and local builds agree); bumping only
one of the two plumber pins (they would drift apart again).

---

*For any new decision: add a numbered section here, with context / alternatives
/ rationale, and update `README.md` and `AGENTS.md` if behavior changes.*