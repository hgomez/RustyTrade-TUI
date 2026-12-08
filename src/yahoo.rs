use reqwest::blocking::Client;
use serde_json::Value;

pub const DEFAULT_TICKERS: [&str; 4] = ["AAPL", "MSFT", "GOOGL", "TSLA"];
pub const USER_AGENT: &str = "RustyTrade-TUI/1.0 (Rust + Ratatui)";

/// A stock quote for a given ticker.
#[derive(Debug, Clone)]
pub struct Quote {
    pub symbol: String,
    pub price: f64,
    pub previous_close: f64,
    pub currency: String,
    /// Day open (optional: not always available).
    pub open: Option<f64>,
    /// Day high (regularMarketDayHigh).
    pub day_high: Option<f64>,
    /// Day low (regularMarketDayLow).
    pub day_low: Option<f64>,
    /// Volume (regularMarketVolume).
    pub volume: Option<f64>,
    /// 52-week high / low.
    pub fifty_two_high: Option<f64>,
    pub fifty_two_low: Option<f64>,
}

impl Quote {
    /// Price change relative to the previous close.
    pub fn delta(&self) -> f64 {
        self.price - self.previous_close
    }

    /// Percentage change.
    pub fn pct(&self) -> f64 {
        if self.previous_close == 0.0 {
            0.0
        } else {
            (self.delta() / self.previous_close) * 100.0
        }
    }
}

/// Result of a multi-ticker fetch: successful quotes plus the symbols that failed.
pub struct FetchResult {
    pub quotes: Vec<Quote>,
    /// Symbols whose fetch failed (network error, unknown ticker, ...).
    pub failed: Vec<String>,
    /// `true` if the fetch was stopped early by `should_stop` (remaining
    /// tickers were not fetched at all, hence neither quoted nor failed).
    pub aborted: bool,
}

/// A news item about a ticker (from the Yahoo search endpoint).
#[derive(Debug, Clone)]
pub struct NewsItem {
    pub title: String,
    pub publisher: Option<String>,
    pub link: Option<String>,
    /// Unix timestamp (seconds) of publication (`providerPublishTime`).
    pub publish_time: Option<i64>,
    /// Short summary of the article, merged from the Yahoo RSS feed (matched
    /// on the search endpoint's `uuid` == the RSS item's `guid`).
    pub summary: Option<String>,
}

/// Fetches the per-ticker RSS headline feed and returns a map
/// `guid -> description`, used to attach article summaries to news items.
fn fetch_rss_summaries(client: &Client, ticker: &str) -> std::collections::HashMap<String, String> {
    let url = format!(
        "https://feeds.finance.yahoo.com/rss/2.0/headline?s={}&region=US&lang=en-US",
        encode_query(ticker)
    );
    let body = client
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .ok()
        .and_then(|r| r.text().ok());
    let body = match body {
        Some(b) => b,
        None => return std::collections::HashMap::new(),
    };
    let channel = match rss::Channel::read_from(body.as_bytes()) {
        Ok(c) => c,
        Err(_) => return std::collections::HashMap::new(),
    };
    channel
        .items
        .iter()
        .filter_map(|item| {
            let guid = item.guid.as_ref()?.value.clone();
            let desc = item.description.clone()?;
            Some((guid, desc))
        })
        .collect()
}

/// Fetches quotes for a list of tickers from Yahoo Finance.
/// Failing tickers are reported in `failed` instead of being silently dropped
/// (see docs/DECISIONS.md sections 3 and 11). Before each ticker,
/// `should_stop()` is consulted: when it returns `true`, the fetch stops early
/// so the app can exit quickly on quit (see DECISIONS.md section 15).
pub fn fetch(client: &Client, tickers: &[String], should_stop: impl Fn() -> bool) -> FetchResult {
    let mut quotes = Vec::new();
    let mut failed = Vec::new();
    for t in tickers {
        if should_stop() {
            return FetchResult {
                quotes,
                failed,
                aborted: true,
            };
        }
        match fetch_one(client, t) {
            Some(q) => quotes.push(q),
            None => failed.push(t.clone()),
        }
    }
    FetchResult {
        quotes,
        failed,
        aborted: false,
    }
}

/// Fetches a single quote from the `v8/finance/chart` endpoint.
fn fetch_one(client: &Client, symbol: &str) -> Option<Quote> {
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{}?interval=1d&range=1d",
        symbol
    );

    let resp = client
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok());

    let value = resp?;
    // The structure is chart.result[0].meta — JSON Pointer is used for access.
    let meta_path = "/chart/result/0/meta";
    let meta = value.pointer(meta_path)?;

    let price = meta.get("regularMarketPrice")?.as_f64()?;
    let previous_close = meta.get("chartPreviousClose")?.as_f64()?;
    let currency = meta.get("currency")?.as_str()?;

    let open = value
        .pointer("/chart/result/0/indicators/quote/0/open/0")
        .and_then(|v| v.as_f64());
    let day_high = meta.get("regularMarketDayHigh").and_then(|v| v.as_f64());
    let day_low = meta.get("regularMarketDayLow").and_then(|v| v.as_f64());
    let volume = meta.get("regularMarketVolume").and_then(|v| v.as_f64());
    let fifty_two_high = meta.get("fiftyTwoWeekHigh").and_then(|v| v.as_f64());
    let fifty_two_low = meta.get("fiftyTwoWeekLow").and_then(|v| v.as_f64());

    Some(Quote {
        symbol: symbol.to_string(),
        price,
        previous_close,
        currency: currency.to_string(),
        open,
        day_high,
        day_low,
        volume,
        fifty_two_high,
        fifty_two_low,
    })
}

/// One candle of a chart (Unix timestamp in seconds + OHLC + volume).
/// `open`/`high`/`low` mirror the close when the API serves a null sample
/// (thin series then degrade to dojis instead of skewing the scale); a
/// missing volume reads `0.0`.
#[derive(Debug, Clone, Copy)]
pub struct ChartPoint {
    pub timestamp: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

/// Parameters of the requested chart window (sent to the chart endpoint).
pub enum ChartSpec {
    /// Relative window: `interval` + `range` (e.g. `("5m", "1d")`).
    Range {
        interval: &'static str,
        range: &'static str,
    },
    /// Explicit window in Unix seconds (custom start/end dates).
    Custom { period1: i64, period2: i64 },
}

/// Extracts a numeric series from the chart endpoint's `indicators.quote[0]`
/// subtree, accepting both the documented nested (`[[values]]`) shape and the
/// flat (`[values]`) shape the live API currently returns.
fn series_at(value: &Value, path: &str) -> Option<Vec<Value>> {
    let v = value.pointer(path)?;
    match v.as_array() {
        Some(array) if array.first().map(|v| v.is_array()).unwrap_or(false) => {
            array.first()?.as_array().cloned()
        }
        Some(flat) => Some(flat.clone()),
        None => None,
    }
}

/// Fetches a price history series for one ticker from the `v8/finance/chart`
/// endpoint. Returns `None` on network/parse failure; the series pairs each
/// non-null timestamp with the candle at the same index (null closes skipped,
/// null open/high/low mirrored onto the close — see DECISIONS.md section 18).
pub fn fetch_chart(client: &Client, symbol: &str, spec: &ChartSpec) -> Option<Vec<ChartPoint>> {
    let window = match spec {
        ChartSpec::Range { interval, range } => format!("interval={}&range={}", interval, range),
        ChartSpec::Custom { period1, period2 } => {
            format!("period1={}&period2={}&interval=1d", period1, period2)
        }
    };
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/chart/{}?{}",
        symbol, window
    );
    let resp = client
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok());
    let value = resp?;
    let timestamps = value
        .pointer("/chart/result/0/timestamp")?
        .as_array()?
        .clone();
    let base = "/chart/result/0/indicators/quote/0";
    let closes: Vec<Value> = series_at(&value, &format!("{}/close", base))?;
    // The other series are optional: a missing one simply mirrors the close.
    let opens = series_at(&value, &format!("{}/open", base)).unwrap_or_default();
    let highs = series_at(&value, &format!("{}/high", base)).unwrap_or_default();
    let lows = series_at(&value, &format!("{}/low", base)).unwrap_or_default();
    let volumes = series_at(&value, &format!("{}/volume", base)).unwrap_or_default();
    let mut points = Vec::new();
    for (i, ts) in timestamps.iter().enumerate() {
        let Some(ts) = ts.as_i64() else { continue };
        // Null closes keep index alignment with the timestamps array.
        let Some(close) = closes.get(i).and_then(|v| v.as_f64()) else {
            continue;
        };
        // A null/missing open/high/low mirrors the close (D-020 port).
        let mirror = |series: &Vec<Value>| series.get(i).and_then(|v| v.as_f64()).unwrap_or(close);
        points.push(ChartPoint {
            timestamp: ts,
            open: mirror(&opens),
            high: mirror(&highs),
            low: mirror(&lows),
            close,
            volume: volumes.get(i).and_then(|v| v.as_f64()).unwrap_or(0.0),
        });
    }
    Some(points)
}

/// Percent-encodes a query string (RFC 3986 unreserved + %XX escapes).
fn encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Searches Yahoo Finance by name and returns candidate tickers + names.
pub fn search_by_name(client: &Client, query: &str) -> Option<Vec<(String, String)>> {
    let url = format!(
        "https://query1.finance.yahoo.com/v1/finance/search?q={}&quotesCount=10&newsCount=0",
        encode_query(query)
    );
    let resp = client
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok());
    let value = resp?;
    // The structure is quotes — JSON Pointer is used for access.
    let quotes = value.pointer("/quotes")?;
    let array = quotes.as_array()?;
    let candidates: Vec<(String, String)> = array
        .iter()
        .filter_map(|q| {
            let symbol = q.get("symbol")?.as_str()?;
            let name = q
                .get("shortname")?
                .as_str()
                .or_else(|| q.get("longname")?.as_str())?;
            Some((symbol.to_string(), name.to_string()))
        })
        .collect();
    Some(candidates)
}

/// Fetches the latest news for a ticker via the Yahoo search endpoint.
/// Returns `None` if the request or the parsing fails.
pub fn fetch_news(client: &Client, ticker: &str) -> Option<Vec<NewsItem>> {
    let url = format!(
        "https://query1.finance.yahoo.com/v1/finance/search?q={}&newsCount=10&quotesCount=0",
        encode_query(ticker)
    );
    let resp = client
        .get(&url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .send()
        .ok()
        .and_then(|r| r.json::<Value>().ok());
    let value = resp?;
    // The structure is `news` at the JSON root (same endpoint as search_by_name).
    let news = value.pointer("/news")?.as_array()?.clone();
    // Summaries come from the RSS feed (graceful: empty map if it fails).
    let summaries = fetch_rss_summaries(client, ticker);
    let items: Vec<NewsItem> = news
        .iter()
        .filter_map(|n| {
            let title = n.get("title")?.as_str()?.to_string();
            let uuid = n.get("uuid").and_then(|v| v.as_str()).map(String::from);
            let summary = uuid.as_ref().and_then(|u| summaries.get(u)).cloned();
            Some(NewsItem {
                title,
                publisher: n
                    .get("publisher")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                link: n.get("link").and_then(|v| v.as_str()).map(String::from),
                publish_time: n.get("providerPublishTime").and_then(|v| v.as_i64()),
                summary,
            })
        })
        .collect();
    Some(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Live network tests: #[ignore]-marked so `cargo test` stays offline and
    // CI never depends on Yahoo's availability. Run them locally with
    // `cargo test -- --include-ignored`.
    #[test]
    #[ignore]
    fn fetch_aapl() {
        let client = Client::builder().user_agent(USER_AGENT).build().unwrap();
        let tickers = vec!["AAPL".to_string()];
        let result = fetch(&client, &tickers, || false);
        assert!(
            result.failed.is_empty(),
            "AAPL fetch should not fail: {:?}",
            result.failed
        );
        let quotes = &result.quotes;
        assert_eq!(quotes.len(), 1, "should fetch exactly one quote");
        let q = &quotes[0];
        assert!(q.price > 0.0, "price should be positive");
        println!(
            "AAPL: {:.2} {} (prev {:.2})",
            q.price, q.currency, q.previous_close
        );
    }

    #[test]
    #[ignore]
    fn search_cisco() {
        let client = Client::builder().user_agent(USER_AGENT).build().unwrap();
        let candidates = search_by_name(&client, "Cisco");
        assert!(candidates.is_some(), "search should return candidates");
        let list = candidates.unwrap();
        println!("Candidates for 'Cisco': {:?}", list);
    }

    #[test]
    #[ignore]
    fn fetch_news_aapl() {
        let client = Client::builder().user_agent(USER_AGENT).build().unwrap();
        let news = fetch_news(&client, "AAPL");
        assert!(news.is_some(), "news fetch should succeed");
        let items = news.unwrap();
        assert!(!items.is_empty(), "AAPL should have news");
        let with_summary = items.iter().filter(|i| i.summary.is_some()).count();
        assert!(
            with_summary > 0,
            "at least one news item should have an RSS summary"
        );
        println!(
            "Latest AAPL news: {} ({}/{with_summary} with summary)",
            items[0].title,
            items.len()
        );
    }

    #[test]
    #[ignore]
    fn fetch_chart_aapl_1mo() {
        let client = Client::builder().user_agent(USER_AGENT).build().unwrap();
        let points = fetch_chart(
            &client,
            "AAPL",
            &ChartSpec::Range {
                interval: "1d",
                range: "1mo",
            },
        );
        let points = points.expect("chart fetch should succeed");
        assert!(
            points.len() >= 15,
            "one month of trading days expected, got {}",
            points.len()
        );
        for w in points.windows(2) {
            let (a, b) = (&w[0], &w[1]);
            assert!(b.timestamp >= a.timestamp, "timestamps must be sorted");
            assert!(b.close > 0.0, "close must be positive");
        }
        // OHLC sanity: the wick extremes must bracket the bodies.
        for p in &points {
            assert!(p.high >= p.low, "high must be >= low on {:?}", p);
            assert!(
                p.high >= p.close && p.high >= p.open,
                "high must bracket the close/open"
            );
            assert!(
                p.low <= p.close && p.low <= p.open,
                "low must bracket the close/open"
            );
        }
        println!(
            "AAPL 1mo chart: {} points, last close {:.2}",
            points.len(),
            points[points.len() - 1].close
        );
    }

    #[test]
    #[ignore]
    fn fetch_chart_aapl_intraday() {
        let client = Client::builder().user_agent(USER_AGENT).build().unwrap();
        let points = fetch_chart(
            &client,
            "AAPL",
            &ChartSpec::Range {
                interval: "5m",
                range: "1d",
            },
        );
        let points = points.expect("intraday chart fetch should succeed");
        assert!(
            points.len() >= 2,
            "intraday series should have points, got {}",
            points.len()
        );
        println!("AAPL 1d intraday chart: {} points", points.len());
    }

    #[test]
    fn encode_query_percent_escapes() {
        assert_eq!(encode_query("hello world"), "hello%20world");
        assert_eq!(encode_query("ACME & CO+"), "ACME%20%26%20CO%2B");
    }
}
