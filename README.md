# RustyTrade TUI

A terminal application (TUI) written in Rust that displays **stock prices** from **Yahoo Finance**, using [Ratatui](https://ratatui.rs/).

## Dependencies

- `ratatui` — TUI rendering
- `crossterm` — keyboard / terminal events
- `reqwest` (blocking) — HTTP requests to Yahoo
- `serde_json` — JSON parsing
- `serde` + `noyalib` (`compat-serde-yaml`) — YAML persistence of the tickers list

## Usage

```bash
# Run with default tickers (AAPL, MSFT, GOOGL, TSLA)
cargo run

# Run with custom tickers
cargo run -- AAPL MSFT GOOGL TSLA NVDA AMD
```

Tickers are passed as CLI arguments and appended to the saved list (`tickers.yaml`, loaded at startup and saved on quit with `q`). If no arguments are provided and no saved list exists, the 4 default tickers are used. Duplicates are removed (case-insensitive).

## Keyboard shortcuts

| Key | Action |
|--------|--------|
| `q` | Quit (clean exit + save tickers to `tickers.yaml`) |
| `r` | Immediate refresh (synchronous fetch) |
| `n` | News: fetch the latest news titles for the selected ticker and open a side panel next to the table |
| `Tab` | Move the keyboard focus into the news panel (yellow border); `Up`/`Down` then navigate the news |
| `Space` | Open the article detail (title, summary, link) in a bottom panel, for the selected news |
| `Esc` | Close one layer at a time: article detail → news focus → news panel → cancel add mode |
| `a` | Add mode: type a ticker, then `Enter` to confirm / `Esc` to cancel |
| (search mode) | If the entered ticker is not found, a candidate popup opens: `Up`/`Down` to move, `Enter` to select, `Esc` to cancel |
| `d` | Delete the selected ticker (+ refetch) |
| `Up`/`Down` | Move selection through tickers |
| `Backspace` | Edit input while in add mode |

## Refreshing

A background thread refreshes quotes every **15 seconds** (`REFRESH_SECS`). The quit signal (`q`) is backed by a condvar: it interrupts the refresh sleep and stops an in-flight fetch between two tickers, so the app exits immediately. An initial synchronous fetch also runs at startup (before the main loop) so the table is populated immediately.

## Data source

Yahoo endpoint: `https://query1.finance.yahoo.com/v8/finance/chart/<ticker>?interval=1d&range=1d`

The search endpoint (`v1/finance/search`) is used twice:
- ticker search (`?q=<query>&quotesCount=10&newsCount=0`) returns `quotes` at the root: `[{ symbol, shortname, longname, ... }]` (fields are `shortname`/`longname`, not `shortName`/`longName`)
- news (`?q=<ticker>&newsCount=10&quotesCount=0`) returns `news` at the root: `[{ title, publisher, link, providerPublishTime, uuid, ... }]`

Article summaries are merged from the Yahoo RSS feed
(`https://feeds.finance.yahoo.com/rss/2.0/headline?s=<ticker>`), matching the
search item's `uuid` with the RSS item's `guid` (same identifier). If the RSS
feed fails, the panel shows titles without summaries.

The chart endpoint JSON structure is `chart.result[0].meta` with the fields:
- `regularMarketPrice` — current price
- `chartPreviousClose` — previous close
- `currency` — currency (USD, EUR, etc.)

The percentage change is computed locally (`delta() / previous_close * 100`), not read from the API.

Quotes are extracted via `serde_json::Value::pointer` (JSON Pointer RFC 6902).
If a ticker fails to fetch (network error, unknown symbol), it is dropped from
the table and listed in the footer (`⚠ No data for: ...`).

## Rendering

- **Table**: columns Ticker / Price / Close / Δ / Δ% (selected row highlighted with a `>` marker)
- **News panel** (opened with `n`): a side panel to the right of the table listing the latest news titles (title, publisher, age); `Tab` focuses it and `Space` opens the article detail (summary + link) in a bottom panel; only shown when the terminal is at least 100 columns wide
- **Details box** (below the table): Open / Prev Close / Day High / Day Low / Volume / 52w High / 52w Low for the selected ticker
- Colors: green (up), red (down), bold for Δ
- **Footer**: keyboard hints + timestamp of the last update, or a warning listing tickers with no data

## Build & Test

```bash
cargo build          # debug build
cargo test           # fetch test (AAPL)
cargo run            # launch the TUI
```