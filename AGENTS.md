# AGENTS.md — RustyTrade TUI

Guidance for agents (AI) working on this repository.

## The project

`rustytrade` is a TUI application written in Rust that displays stock prices from **Yahoo Finance**, using **Ratatui** and **crossterm**.

- The project lives at the **root of the git repository** (no subdirectory)
- Rust edition: **2024**
- Dependencies: `ratatui` 0.30, `crossterm` 0.29, `reqwest` 0.13 (features `json` + `blocking`), `serde` 1, `serde_json` 1, `rss` 2, `noyalib` 0.0.65 (feature `compat-serde-yaml`) for YAML persistence

## Structure

```
.
├── Cargo.toml
├── Cargo.lock
├── README.md
├── AGENTS.md
├── LICENSE
├── Dockerfile
├── .cargo/
│   └── audit.toml   # cargo-audit config (advisory ignores, DECISIONS.md §26)
├── .github/workflows/   # ci.yml, docker.yml, release.yml, plumber.yml
├── src/
│   ├── main.rs      # Terminal, event loop, fetch thread, rendering, tickers management
│   ├── yahoo.rs     # fetch(), Quote, DEFAULT_TICKERS, USER_AGENT, tests
│   └── analysis.rs  # pure chart heuristics & indicators, unit-tested
├── docs/
│   └── DECISIONS.md
└── tickers.yaml     # persisted list of tickers (saved on exit via `q`)

`src/main.rs`: `AppState` (quotes + last_update + tickers + selected + adding + input + saving + file_browser + search/error/message fields) behind a `Mutex`, background refresh thread (`REFRESH_SECS = 15`), `AtomicBool` quit flag, rendering (Table with adaptive quote columns: Ticker/Price/Δ/Δ% always, then Close/Open/High/Low/Volume/52wH/52wL while the width allows + chart panel + footer; the old bottom details box was removed, see DECISIONS.md §17), shortcuts `q` (quit + save to `tickers.yaml`), `r` (synchronous refresh), `a` (add mode), `S` (save mode: type a list name, `Enter` saves `<name>.rtt` under `$XDG_CONFIG_HOME/rustytrade/lists/`, fallback `~/.config/rustytrade/lists/`), `l` (load mode: popup over the saved `.rtt` lists — `Enter` replaces the current list, DECISIONS.md §28), `n` (news side panel), `g` (chart panel: braille line chart following the selection; `1`–`8` switch the period 1D/5D/1M/6M/YTD/1Y/5Y/MAX, `c` types a custom start/end range `YYYY-MM-DD`, `s`/`t`/`p`/`f`/`m`/`b`/`i`/`r`/`x`/`v`/`F` toggle the ephemeral chart analyses — support/resistance levels, trend channel, candlestick patterns, chart figures, moving averages, Bollinger bands, Ichimoku, RSI pane, MACD pane, volume histogram (`v`), Fibonacci retracements (`F`, shift+`f`) — computed by the pure `src/analysis.rs` module, see DECISIONS.md §18–21; `r` refreshes the quotes when the chart is closed), `Tab` (focus ring over the open panels: table → news → chart → table; `Up`/`Down` navigate the news, `Space` opens the bottom article detail, `Esc` closes one layer at a time: detail → news focus → news → chart focus → chart → add/save mode), `←`/`→` while the chart is focused (move the candle cursor: a crosshair on the plot + a three-row `Candle i/n — date — OHLC + Vol + Δ` strip below it, DECISIONS.md §22), `d` (delete selected), `Up`/`Down` (move selection), `Enter`/`Esc`/`Backspace` (input handling).

`src/yahoo.rs`: `fetch()` iterates over tickers and calls `fetch_one()` against the endpoint `https://query1.finance.yahoo.com/v8/finance/chart/<ticker>?interval=1d&range=1d`, extraction via JSON Pointer `/chart/result/0/meta`; it returns `FetchResult { quotes, failed }`. `fetch_chart()` uses the same endpoint with `interval`+`range` or `period1`+`period2` (`ChartSpec`) and reads `timestamp` + `indicators.quote[0]` (`open`/`high`/`low`/`close`/`volume`, flat or nested shapes; null OHL mirrors the close). `search_by_name()` and `fetch_news()` use `/v1/finance/search` (root-level `quotes` / `news`). `Quote` exposes `delta()` and `pct()`.

`src/analysis.rs`: pure, unit-tested chart price-action heuristics over `yahoo::ChartPoint` (swing pivots, support/resistance clustering, linear-regression trend channel, candlestick patterns), chart figures (double top/bottom, head and shoulders, triangles, flags/pennants, cup and handle), mathematical indicators (SMA, EMA, Wilder RSI, MACD, Bollinger, Ichimoku, moving-average crosses) and the volume/Fibonacci overlays (`volume_histogram()`, `dominant_swing()` + `fibonacci_retracements()` over `FIB_RATIOS`); `main.rs` only maps the results onto the chart canvas (DECISIONS.md §18–21).

## Commands

```bash
cargo build              # debug build
cargo test               # offline unit tests; the live Yahoo network tests
                         # (fetch_aapl, search_cisco, fetch_news_aapl,
                         # fetch_chart_aapl_*) are #[ignore]-marked so CI never
                         # depends on the network — run them locally with
                         # `cargo test -- --include-ignored`
cargo run                # default tickers: AAPL, MSFT, GOOGL, TSLA
cargo run -- AAPL MSFT GOOGL TSLA NVDA AMD   # custom tickers
cargo fmt --all          # CI enforces `cargo fmt --all -- --check`
cargo clippy --all-targets -- -D warnings   # CI enforces clippy clean
cargo audit                  # cargo-audit advisory scan (config: .cargo/audit.toml)
mise exec -- osv-scanner scan --lockfile Cargo.lock
                         # OSV dependency vulnerability scan (osv-scanner
                         # pinned in mise.toml; complements cargo-audit)
cargo crush gc           # delete stale build artifacts cargo left in target/
                         # (run locally after any dependency change; see
                         # Project conventions)
cargo crush analyze      # diagnose what makes the build slow or big
```

GitHub Actions live in `.github/workflows/` (ci.yml: build/test/fmt/clippy +
cargo-audit; docker.yml: multi-arch GHCR image; release.yml: six-target
release binaries + deb/rpm packaging; plumber.yml: workflow security scan,
see `.plumber.yaml`); `.github/dependabot.yml` keeps cargo dependencies and
github-actions up to date (DECISIONS.md §29).

Never commit `target/`: `.gitignore` contains `/target`.

## Project conventions

- **Every change goes through a Pull Request.** Never commit directly to
  `main`. Workflow:
  1. `git checkout -b <type>/<short-description>` (e.g. `feat/news-panel`,
     `fix/yahoo-pointer`, `docs/readme`) from an up-to-date `main`.
  2. Make the change, then `cargo build` + `cargo test` (see *After every
     change* below).
  3. `git push -u origin <branch>`.
  4. `gh pr create --fill` (or with an explicit title/body); the PR must have
     green CI before being merged.
- **Language: English.** README, comments, and docstrings are in English.
  Any new documentation and comments must be in English.
- **Always check the latest versions of packages before using or bumping
  them**: run `cargo search <crate>` (or consult the crates.io index) to
  find the newest stable release, check `cargo audit` for advisories and
  the crate's changelog/breaking changes, and keep the version pinned in
  `Cargo.toml` up to date. Never add a dependency at a stale version when
  a newer one is available.
- **Run `cargo crush` after any dependency change** (`Cargo.toml` /
  `Cargo.lock` edits, additions, removals, `cargo update`): `cargo crush gc`
  deletes the build artifacts cargo made obsolete in `target/` (use
  `cargo crush --dry-run gc` to preview, `cargo crush test` / `cargo crush build`
  to combine a build with automatic cleanup). Install it with
  `cargo install cargo-crush` if missing.
- Style: explicit comments for each section (terminal initialization, main
  loop, cleanup, etc.).
- TUI: raw mode + alternate screen + `Clear` at startup and at cleanup; always
  run `disable_raw_mode()` + `LeaveAlternateScreen` before leaving the loop,
  then `handle.join()`.
- Colors follow the README convention: green = up, red = down, `Modifier::BOLD`
  on the Δ column.
- Required `User-Agent` for Yahoo: `yahoo::USER_AGENT`. Every HTTP request to
  Yahoo must carry this header.

## Constraints / pitfalls

1. **Blocking requests**: `reqwest::blocking` is used everywhere (no async
   runtime). A fetch inside the render loop (`r`) blocks the UI. Do not
   introduce `tokio`/async without discussion — decisions are documented in
   `docs/DECISIONS.md`.

2. **Silent error handling**: `fetch()` uses `.ok()` + `filter_map`, so a
   failing ticker is silently dropped with no message to the user. Any new
   fetch function must at minimum log or display failing tickers (or document
   the choice in DECISIONS.md).

3. **JSON Pointer**: the path `/chart/result/0/meta` is the current code's
   path. Verify it matches the real API structure before modifying
   `fetch_one()` — the `chart.result[0].meta` structure in the README must be
   validated against the actual JSON response from Yahoo.

4. **Fetch thread**: an initial synchronous fetch runs at startup (before
   the main loop, via `fetch_and_update`) so the table is populated immediately;
   the background thread waits `REFRESH_SECS` on the `QuitSignal` condvar
   (interruptible — never `thread::sleep`, or `q` would hang up to 15s), then
   fetches with `should_stop = || quit.is_set()` checked between tickers. Do not
   break the clean-exit mechanism: the quit check must always happen before each
   fetch, and an aborted fetch (`FetchResult.aborted`) must not overwrite the
   shared state.

5. **Mutex in rendering**: `render()` locks the `Mutex` and clones the
   `Vec<Quote>`. Minimize lock duration so as not to block the refresh thread.

6. **YAML persistence**: `tickers.yaml` is saved on exit (`q`) and loaded at startup.
   The list is serialized/deserialized via `noyalib::compat::serde_yaml::{from_str, to_string}`
   (the deprecated `serde_yml` shim has been replaced). CLI arguments are appended to the
   saved list; default tickers used if the list is empty. When mutating fields through the
   `MutexGuard`, compute indices/clones into owned locals *before* the mutation to avoid
   E0502 overlapping immutable/mutable borrows.

## After every change

- `cargo build` then `cargo test` (the `fetch_aapl` test requires the network).
- Update `README.md` if behavior changes.
- Document any design decision in `docs/DECISIONS.md`.