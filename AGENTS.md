# AGENTS.md — RustyTrade TUI

Guidance for agents (AI) working on this repository.

## The project

`rustytrade` is a TUI application written in Rust that displays stock prices from **Yahoo Finance**, using **Ratatui** and **crossterm**.

- Git repository: `rustytrade/` (root of the git repo, not `RustyTrade-TUI-2/`)
- Rust edition: **2024**
- Dependencies: `ratatui` 0.29, `crossterm` 0.28, `reqwest` 0.12 (features `json` + `blocking`), `serde` 1, `serde_json` 1, `noyalib` 0.0.5 (feature `compat-serde-yaml`) for YAML persistence

## Structure

```
rustytrade/
├── Cargo.toml
├── README.md
├── AGENTS.md
├── src/
│   ├── main.rs   # Terminal, event loop, fetch thread, rendering, tickers management
│   └── yahoo.rs  # fetch(), Quote, DEFAULT_TICKERS, USER_AGENT, tests
└── docs/
    └── DECISIONS.md
└── tickers.yaml   # persisted list of tickers (saved on exit via `q`)

`src/main.rs`: `AppState` (quotes + last_update + tickers + selected + adding + input + search/error fields) behind a `Mutex`, background refresh thread (`REFRESH_SECS = 15`), `AtomicBool` quit flag, rendering (Table + details box for the selected ticker (open/high/low/volume/52w) + footer), shortcuts `q` (quit + save to `tickers.yaml`), `r` (synchronous refresh), `a` (add mode), `n` (news side panel), `Tab` (focus the news panel; `Up`/`Down` navigate the news, `Space` opens the bottom article detail, `Esc` closes one layer at a time), `d` (delete selected), `Up`/`Down` (move selection), `Enter`/`Esc`/`Backspace` (input handling).

`src/yahoo.rs`: `fetch()` iterates over tickers and calls `fetch_one()` against the endpoint `https://query1.finance.yahoo.com/v8/finance/chart/<ticker>?interval=1d&range=1d`, extraction via JSON Pointer `/chart/result/0/meta`; it returns `FetchResult { quotes, failed }`. `search_by_name()` and `fetch_news()` use `/v1/finance/search` (root-level `quotes` / `news`). `Quote` exposes `delta()` and `pct()`.

## Commands

```bash
cargo build              # debug build
cargo test               # fetch test (AAPL) + config_yaml_roundtrip — network required for fetch_aapl
cargo run                # default tickers: AAPL, MSFT, GOOGL, TSLA
cargo run -- AAPL MSFT GOOGL TSLA NVDA AMD   # custom tickers
```

Never commit `target/`: `.gitignore` contains `/target`.

## Project conventions

- **Language: English.** README, comments, and docstrings are in English.
  Any new documentation and comments must be in English.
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