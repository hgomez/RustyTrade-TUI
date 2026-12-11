# RustyTrade TUI

[![Rust CI](https://github.com/hgomez/RustyTrade-TUI/actions/workflows/ci.yml/badge.svg)](https://github.com/hgomez/RustyTrade-TUI/actions/workflows/ci.yml)
[![Plumber Score](https://score.getplumber.io/github.com/hgomez/RustyTrade-TUI.svg)](https://score.getplumber.io/github.com/hgomez/RustyTrade-TUI)

![RustyTrade](docs/RustyTrade.webp)

![RustyTrade TUI](docs/RustyTrade-TUI.png)

A terminal application (TUI) written in Rust that displays **stock prices** from **Yahoo Finance**, using [Ratatui](https://ratatui.rs/).

## Dependencies

- `ratatui` — TUI rendering
- `crossterm` — keyboard / terminal events
- `reqwest` (blocking) — HTTP requests to Yahoo
- `serde_json` — JSON parsing
- `serde` + `noyalib` (`compat-serde-yaml`) — YAML persistence of the tickers list
- `rss` — parsing of the Yahoo Finance news feeds shown in the news panel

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
| `g` | Chart: open (or close) a price chart panel for the selected ticker, default view: the day (1D) |
| `1`–`8` | While the chart is open: switch the period — 1D, 5D, 1M, 6M, YTD, 1Y, 5Y, MAX |
| `c` | While the chart is open: custom range — type a start date `YYYY-MM-DD` + `Enter`, then an end date + `Enter` (`Esc` cancels) |
| `s` | While the chart is open: toggle the support/resistance levels (horizontal rules, green = support, red = resistance) |
| `t` | While the chart is open: toggle the trend channel (linear-regression mid line + rails at the extreme residuals) |
| `p` | While the chart is open: toggle the candlestick patterns (▲ bullish / ▼ bearish markers + a strip listing the latest ones) |
| `f` | While the chart is open: toggle the chart figures (double top/bottom, head and shoulders, triangles, flags/pennants, cup and handle — outlined polylines) |
| `m` | While the chart is open: toggle the moving averages (SMA 20/50/200, EMA 12/26, golden/death cross markers) |
| `b` | While the chart is open: toggle the Bollinger bands (SMA 20 ± 2σ, envelope filled faintly) |
| `i` | While the chart is open: toggle the Ichimoku cloud (Tenkan/Kijun, spans A/B, Chikou) |
| `r` | While the chart is open: toggle the RSI pane (Wilder RSI 14, 30/70 zones); refreshes the quotes otherwise |
| `x` | While the chart is open: toggle the MACD pane (histogram + MACD/signal lines) |
| `v` | While the chart is open: toggle the volume histogram (one bar per candle in the bottom of the price plot, green up / red down) |
| `F` | While the chart is open: toggle the Fibonacci retracements (38.2 % / 50 % / 61.8 % of the dominant swing — `F` = shift+`f`, `f` being the figures) |
| `Tab` | Cycle the keyboard focus between the open panels: ticker table → news panel → chart panel → table (closed panels are skipped; the focused panel gets a yellow border) |
| `←`/`→` | While the chart is focused: move the candle cursor along the series — a crosshair marks it on the plot and the strip below shows its date, open, high, low, close and volume |
| `Space` | Open the article detail (title, summary, link) in a bottom panel, for the selected news |
| `Esc` | Close one layer at a time: article detail → news focus → news panel → chart focus → chart panel → cancel add/save mode |
| `a` | Add mode: type a ticker, then `Enter` to confirm / `Esc` to cancel |
| `S` | Save mode: type the name of a list, `Enter` saves it as `<name>.rtt` / `Esc` cancels (`.rtt` appended automatically) |
| `l` | Load mode: popup over the saved `.rtt` lists — `Up`/`Down` to move, `Enter` loads the selected list (replaces the current one), `Esc` cancels |
| (search mode) | If the entered ticker is not found, a candidate popup opens: `Up`/`Down` to move, `Enter` to select, `Esc` to cancel |
| `d` | Delete the selected ticker (+ refetch) |
| `Up`/`Down` | Move selection through tickers |
| `Backspace` | Edit input while in add or save mode |

## Named ticker lists (`.rtt` files)

Beyond the working list auto-saved to `tickers.yaml`, several named lists can
be kept and switched between at runtime:

- `S` saves the current list under a typed name (`Enter` confirms, `Esc`
  cancels); the `.rtt` extension is appended automatically.
- `l` opens a popup listing every saved `.rtt` file; `Enter` loads the
  selected list — it replaces the current one (tickers are uppercased and
  deduplicated), the news/chart panels close if their ticker is gone, and a
  refresh runs. `Esc` cancels.

Lists are stored as YAML (same format as `tickers.yaml`) in
`$XDG_CONFIG_HOME/rustytrade/lists/`, falling back to
`~/.config/rustytrade/lists/`; the directory is created on the first save.
See `docs/DECISIONS.md` §28.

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

The chart panel uses the same endpoint with a time series window:
- fixed periods send `interval` + `range` (e.g. `interval=5m&range=1d` for the day view, `interval=1d&range=1mo` for one month)
- YTD and the custom range send `period1` / `period2` (Unix seconds) with `interval=1d`
- the series is read from `chart.result[0].timestamp` + `chart.result[0].indicators.quote[0].{open,high,low,close,volume}` (null closes are skipped, index-aligned with the timestamps; a null/missing open/high/low mirrors the close, a missing volume reads 0); both the flat (`[prices]`) and nested (`[[prices]]`) shapes are accepted

The percentage change is computed locally (`delta() / previous_close * 100`), not read from the API.

Quotes are extracted via `serde_json::Value::pointer` (JSON Pointer RFC 6902).
If a ticker fails to fetch (network error, unknown symbol), it is dropped from
the table and listed in the footer (`⚠ No data for: ...`).

## Rendering

- **Table**: base columns Ticker / Price / Δ / Δ% (selected row highlighted with a `>` marker), then the quote details are appended as columns — Close / Open / High / Low / Volume / 52wH / 52wL — as long as the terminal width allows (each optional column needs 10 cells)
- **News panel** (opened with `n`): a side panel to the right of the table listing the latest news titles (title, publisher, age); `Tab` focuses it and `Space` opens the article detail (summary + link) in a bottom panel; only shown when the terminal is at least 100 columns wide
- **Chart panel** (opened with `g`): a full-width braille line chart between the table and the details box, following the selected ticker; `Tab` focuses it (yellow border) and `←`/`→` then walk a candle cursor, shown as a dim vertical rule plus a bold dot on the close, with a three-row strip below the plot reading `Candle i/n — TICKER — <date> — O … H … L … C … Vol … Δ`; the title shows the ticker, the period (`1D`/`5D`/`1M`/`6M`/`YTD`/`1Y`/`5Y`/`MAX`/`CUSTOM`) and the min/max; a bottom axis shows the first/last dates and the last price, plus evenly spaced intermediate time ticks (`HH:MM` intraday, `MM-DD` for spans up to ~4 months, `YYYY-MM` otherwise); green when the period is up, red when down
- **Chart analyses** (port of the desktop app's D-020/D-021/D-022/D-023, see `docs/DECISIONS.md` §18–21): while the chart is open, `s` toggles the support/resistance levels (pivot clusters, drawn as dim horizontal rules), `t` toggles the linear-regression trend channel (magenta mid line + dark-gray rails), `p` toggles the candlestick patterns (hammer, shooting star, bullish/bearish engulfing — `▲`/`▼` markers on the closes), `f` toggles the chart figures (double top/bottom, head and shoulders, triangles, flags/pennants, cup and handle — dotted outline polylines, green bullish / red bearish / yellow neutral, with the neckline or lower boundary in dark gray), `m` toggles the moving averages (SMA 20/50/200 + EMA 12/26, golden/death cross marker dots), `b` the Bollinger bands (20-period SMA ± 2σ), `i` the Ichimoku cloud, `r` the RSI pane, `x` the MACD pane, `v` the volume histogram and `F` the Fibonacci retracements (38.2 % / 50 % / 61.8 % of the dominant swing — the span between the series' lowest low and highest high — drawn as dim magenta rules, the 50 % level stronger). RSI and MACD each get their own small pane below the price plot (RSI on a 0–100 scale with 30/70 zones; MACD histogram + signal around a zero line); the volume is **not** price-scaled, so its histogram is drawn in the bottom 20 % of the price plot, under the close line (a series without volume — indices, currencies — draws no bars and no readout). A muted readout row lists the latest value of every enabled indicator, plus `Vol ×n` (the latest volume over the series' mean) and the three Fibonacci prices. The strip above the axis lists the latest three detections (patterns + figures merged, newest first, colour-coded). Enabling the levels, the channel, the figures, the moving averages, the Bollinger bands, the Ichimoku or the Fibonacci grid widens the price scale to the wick extremes. The toggles are ephemeral view state (kept when the period or ticker changes, never saved)
- Colors: green (up), red (down), bold for Δ
- **Footer**: keyboard hints + timestamp of the last update, or a warning listing tickers with no data

## Build & Test

```bash
cargo build          # debug build
cargo test           # unit tests (offline; live Yahoo tests are #[ignore]-marked)
cargo test -- --include-ignored   # unit tests + live network tests (needs network)
cargo run            # launch the TUI
```

## Continuous integration

GitHub Actions (see `.github/workflows/`):

- **ci.yml** — build, `cargo test`, `cargo fmt --check` and
  `cargo clippy --all-targets -- -D warnings` on every push/PR, plus a
  `cargo audit` security job. Toolchain pinned to Rust 1.100.
- **docker.yml** — multi-arch (linux/amd64 + linux/arm64) container image
  published to GHCR: `edge` on pushes to `main`, `X.Y.Z` + `latest` on
  `vX.Y.Z` tags.
- **release.yml** — release binaries for six targets (Linux x86_64/aarch64,
  Windows x86_64/aarch64, macOS x86_64/aarch64) attached to the GitHub
  Release matching a pushed `vX.Y.Z` tag; Linux binaries are packaged as
  `.tar.gz`, `.deb` and `.rpm` inside a `debian:12` container.
- **plumber.yml** — CI/CD security scan of the workflows (see
  `.plumber.yaml`), gated at 90 points with a published score badge.

The container image can be run with a volume so the tickers list survives
restarts:

```bash
docker run -it --rm -v rustytrade-data:/data ghcr.io/hgomez/rustytrade-tui:latest
```

## Built with

This project was built with [Pi](https://pi.dev) (a minimal, extensible coding
agent harness), powered by [Strata](https://github.com/Niko1221/Strata/)
0.2.29 running the [Qwen4-35B-A3B](https://huggingface.co/strata-engine/Qwen4-35B-A3B-Strata/tree/main)
GSQ-RCO-IQ3_XXS variant, on an Intel Core i5, 32 GB RAM and an NVIDIA RTX 3060 (12 GB).

## License

GPL-3.0-only — see [LICENSE](LICENSE).