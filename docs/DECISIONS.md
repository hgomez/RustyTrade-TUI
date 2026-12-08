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

---

*For any new decision: add a numbered section here, with context / alternatives
/ rationale, and update `README.md` and `AGENTS.md` if behavior changes.*