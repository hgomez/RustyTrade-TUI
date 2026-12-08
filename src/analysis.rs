//! Pure chart price-action analysis (see DECISIONS.md section 18, the TUI
//! port of the desktop app's D-020 decision).
//!
//! Every heuristic lives here as a pure, unit-tested function over the
//! fetched series; `main.rs` only maps the results onto the chart's cell
//! canvas. The thresholds are starting values, deliberately not configurable
//! until there is a reason to tune them.

use crate::yahoo::ChartPoint;

/// Fractal pivot lookback: a swing needs `lookback` candles on each side.
pub const PIVOT_LOOKBACK: usize = 5;
/// Two pivot prices within this percentage of the cluster mean belong to the
/// same support/resistance level.
pub const LEVEL_TOLERANCE_PCT: f64 = 2.0;
/// A cluster needs at least this many touches to become a level.
pub const MIN_TOUCHES: usize = 2;
/// Wick/body comparisons use this epsilon: floating-point wick lengths on
/// real series are never exactly equal.
pub const EPS: f64 = 1e-9;

/// The side of a swing pivot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PivotKind {
    /// Local maximum of the highs.
    High,
    /// Local minimum of the lows.
    Low,
}

/// One swing pivot: the candle index, its pivot price and its side.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pivot {
    pub index: usize,
    pub price: f64,
    pub kind: PivotKind,
}

/// Detects fractal swing pivots: a candle whose high (low) is strictly
/// greater (lower) than the highs (lows) of the `lookback` candles on each
/// side. Candles too close to either edge of the series are skipped.
pub fn swing_pivots(points: &[ChartPoint], lookback: usize) -> Vec<Pivot> {
    let n = points.len();
    if n <= 2 * lookback {
        return Vec::new();
    }
    let mut pivots = Vec::new();
    for i in lookback..n - lookback {
        let mut window = i - lookback..=i + lookback;
        let is_high = window.all(|j| j == i || points[i].high > points[j].high + EPS);
        let is_low = window.all(|j| j == i || points[i].low < points[j].low - EPS);
        if is_high {
            pivots.push(Pivot {
                index: i,
                price: points[i].high,
                kind: PivotKind::High,
            });
        } else if is_low {
            pivots.push(Pivot {
                index: i,
                price: points[i].low,
                kind: PivotKind::Low,
            });
        }
    }
    pivots
}

/// One horizontal support/resistance level.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Level {
    /// Cluster mean price.
    pub price: f64,
    /// Number of pivot touches in the cluster.
    pub touches: usize,
    /// `true` when the level sits below the last close (support).
    pub support: bool,
}

/// Clusters pivot prices into support/resistance levels: prices within
/// `LEVEL_TOLERANCE_PCT` of the running cluster mean share a cluster, and a
/// cluster of at least `MIN_TOUCHES` pivots becomes a level.
pub fn support_resistance_levels(points: &[ChartPoint], pivots: &[Pivot]) -> Vec<Level> {
    if points.is_empty() || pivots.len() < MIN_TOUCHES {
        return Vec::new();
    }
    let last_close = points[points.len() - 1].close;
    // Sort the pivot prices so clusters form from contiguous groups.
    let mut prices: Vec<f64> = pivots.iter().map(|p| p.price).collect();
    prices.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut levels = Vec::new();
    let mut cluster: Vec<f64> = Vec::new();
    for price in prices {
        if cluster.is_empty() {
            cluster.push(price);
            continue;
        }
        let mean = cluster.iter().sum::<f64>() / cluster.len() as f64;
        if (price - mean).abs() <= mean * (LEVEL_TOLERANCE_PCT / 100.0) {
            cluster.push(price);
        } else {
            levels.push(level_from_cluster(&cluster, last_close));
            cluster = vec![price];
        }
    }
    if !cluster.is_empty() {
        levels.push(level_from_cluster(&cluster, last_close));
    }
    levels.retain(|l| l.touches >= MIN_TOUCHES);
    levels
}

/// Turns one price cluster into a level (mean price + touch count).
fn level_from_cluster(cluster: &[f64], last_close: f64) -> Level {
    let price = cluster.iter().sum::<f64>() / cluster.len() as f64;
    Level {
        price,
        touches: cluster.len(),
        support: price < last_close,
    }
}

/// A linear-regression trend channel: a mid line (least-squares fit of the
/// closes over the candle index) plus rails sitting at the extreme residuals.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrendChannel {
    pub slope: f64,
    pub intercept: f64,
    /// Upper rail offset above the mid line (max residual).
    pub upper_offset: f64,
    /// Lower rail offset below the mid line (min residual).
    pub lower_offset: f64,
}

impl TrendChannel {
    /// Mid line price at candle `index` (fractional indices are valid: the
    /// renderer samples the line once per sub-column).
    pub fn mid(&self, index: f64) -> f64 {
        self.intercept + self.slope * index
    }

    /// Upper rail price at candle `index`.
    pub fn upper(&self, index: f64) -> f64 {
        self.mid(index) + self.upper_offset
    }

    /// Lower rail price at candle `index`.
    pub fn lower(&self, index: f64) -> f64 {
        self.mid(index) + self.lower_offset
    }
}

/// Fits a linear regression to the closes and reports the channel rails from
/// the extreme residuals. Returns `None` on fewer than 2 points or a
/// degenerate (single-x) series.
pub fn trend_channel(points: &[ChartPoint]) -> Option<TrendChannel> {
    let n = points.len();
    if n < 2 {
        return None;
    }
    let sum_x: f64 = (0..n).map(|i| i as f64).sum();
    let sum_y: f64 = points.iter().map(|p| p.close).sum();
    let sum_xy: f64 = (0..n).map(|i| i as f64 * points[i].close).sum();
    let sum_xx: f64 = (0..n).map(|i| (i as f64) * (i as f64)).sum();
    let denom = n as f64 * sum_xx - sum_x * sum_x;
    if denom.abs() < EPS {
        return None;
    }
    let slope = (n as f64 * sum_xy - sum_x * sum_y) / denom;
    let intercept = (sum_y - slope * sum_x) / n as f64;
    let residuals: Vec<f64> = (0..n)
        .map(|i| points[i].close - (intercept + slope * i as f64))
        .collect();
    let upper_offset = residuals
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max)
        .max(0.0);
    let lower_offset = residuals
        .iter()
        .cloned()
        .fold(f64::INFINITY, f64::min)
        .min(0.0);
    Some(TrendChannel {
        slope,
        intercept,
        upper_offset,
        lower_offset,
    })
}

/// A detected Japanese candlestick pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternKind {
    /// Long lower wick after a slide: bullish reversal.
    Hammer,
    /// Long upper wick after a run-up: bearish reversal.
    ShootingStar,
    /// Bullish candle whose body engulfs the previous bearish one.
    BullishEngulfing,
    /// Bearish candle whose body engulfs the previous bullish one.
    BearishEngulfing,
}

impl PatternKind {
    /// `true` for the bullish patterns.
    pub fn bullish(&self) -> bool {
        matches!(self, PatternKind::Hammer | PatternKind::BullishEngulfing)
    }

    /// Short label shown in the chart's pattern strip.
    pub fn label(&self) -> &'static str {
        match self {
            PatternKind::Hammer => "Hammer",
            PatternKind::ShootingStar => "Shooting star",
            PatternKind::BullishEngulfing => "Bullish engulfing",
            PatternKind::BearishEngulfing => "Bearish engulfing",
        }
    }
}

/// One pattern occurrence, anchored on the candle index.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PatternEvent {
    pub index: usize,
    pub kind: PatternKind,
}

/// Scans the series for candlestick patterns (newest last). The heuristics
/// are deliberately simple starting values:
/// - hammer: lower wick >= 2x body and upper wick <= 0.35x body;
/// - shooting star: upper wick >= 2x body and lower wick <= 0.35x body;
/// - engulfing: opposite-coloured bodies, the new one covering the previous.
pub fn detect_patterns(points: &[ChartPoint]) -> Vec<PatternEvent> {
    let mut events = Vec::new();
    if points.len() < 2 {
        return events;
    }
    for i in 1..points.len() {
        let (o, h, l, c) = (
            points[i].open,
            points[i].high,
            points[i].low,
            points[i].close,
        );
        let body = (c - o).abs();
        let upper = h - o.max(c);
        let lower = o.min(c) - l;
        let prev = &points[i - 1];
        let prev_body = (prev.close - prev.open).abs();
        // Wick/body comparisons use EPS: float wick lengths are never exact.
        if lower >= 2.0 * body && upper <= 0.35 * body + EPS && body + lower + upper > EPS {
            events.push(PatternEvent {
                index: i,
                kind: PatternKind::Hammer,
            });
        }
        if upper >= 2.0 * body && lower <= 0.35 * body + EPS && body + upper + lower > EPS {
            events.push(PatternEvent {
                index: i,
                kind: PatternKind::ShootingStar,
            });
        }
        // Bullish engulfing: previous bearish, current bullish, body covered.
        if prev.close < prev.open - EPS
            && c > o + EPS
            && o <= prev.close - EPS
            && c >= prev.open + EPS
            && body >= prev_body
        {
            events.push(PatternEvent {
                index: i,
                kind: PatternKind::BullishEngulfing,
            });
        }
        // Bearish engulfing: previous bullish, current bearish, body covered.
        if prev.close > prev.open + EPS
            && c < o - EPS
            && o >= prev.close + EPS
            && c <= prev.open - EPS
            && body >= prev_body
        {
            events.push(PatternEvent {
                index: i,
                kind: PatternKind::BearishEngulfing,
            });
        }
    }
    events
}

// --- Chart patterns (figures) ------------------------------------------------
// Port of the desktop app's D-021: reversal figures from the swing pivots
// (same fractal swings as the price-action heuristics above) and continuation
// figures from the close path. Overlap is allowed: real charts legitimately
// match several figures at once (a triangle's flat top is also a double
// top), so each detector runs independently.

/// A geometric figure traced by the price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartPattern {
    HeadAndShoulders,
    InverseHeadAndShoulders,
    DoubleTop,
    DoubleBottom,
    AscendingTriangle,
    DescendingTriangle,
    SymmetricalTriangle,
    BullishFlag,
    BearishFlag,
    BullishPennant,
    BearishPennant,
    CupAndHandle,
}

impl ChartPattern {
    /// Short label shown in the chart's pattern strip.
    pub fn label(&self) -> &'static str {
        match self {
            ChartPattern::HeadAndShoulders => "Head and shoulders",
            ChartPattern::InverseHeadAndShoulders => "Inverse head and shoulders",
            ChartPattern::DoubleTop => "Double top",
            ChartPattern::DoubleBottom => "Double bottom",
            ChartPattern::AscendingTriangle => "Ascending triangle",
            ChartPattern::DescendingTriangle => "Descending triangle",
            ChartPattern::SymmetricalTriangle => "Symmetrical triangle",
            ChartPattern::BullishFlag => "Bullish flag",
            ChartPattern::BearishFlag => "Bearish flag",
            ChartPattern::BullishPennant => "Bullish pennant",
            ChartPattern::BearishPennant => "Bearish pennant",
            ChartPattern::CupAndHandle => "Cup and handle",
        }
    }

    /// `true` for the bullish figures (inverse head and shoulders, double
    /// bottom, ascending triangle, bullish flag/pennant, cup and handle).
    pub fn is_bullish(&self) -> bool {
        matches!(
            self,
            ChartPattern::InverseHeadAndShoulders
                | ChartPattern::DoubleBottom
                | ChartPattern::AscendingTriangle
                | ChartPattern::BullishFlag
                | ChartPattern::BullishPennant
                | ChartPattern::CupAndHandle
        )
    }

    /// `true` for the bearish figures. A symmetrical triangle is neither:
    /// it is direction-neutral.
    pub fn is_bearish(&self) -> bool {
        matches!(
            self,
            ChartPattern::HeadAndShoulders
                | ChartPattern::DoubleTop
                | ChartPattern::DescendingTriangle
                | ChartPattern::BearishFlag
                | ChartPattern::BearishPennant
        )
    }
}

/// Two tops/bottoms within this relative tolerance form a double top/bottom.
pub const DOUBLE_EXTREME_TOLERANCE_PCT: f64 = 0.02;
/// The valley between a double top's peaks (the rim between a double
/// bottom's lows) must sit at least this far from the extremes.
pub const DOUBLE_VALLEY_DEPTH_PCT: f64 = 0.03;
/// Head and shoulders: the head must clear the shoulders' mean by this much.
pub const HEAD_DEPTH_PCT: f64 = 0.01;
/// Head and shoulders: the shoulders stay within this tolerance of each other.
pub const SHOULDER_TOLERANCE_PCT: f64 = 0.03;
/// A triangle boundary line whose total change stays within this is "flat".
pub const TRIANGLE_LINE_TOLERANCE_PCT: f64 = 0.03;
/// Flag/pennant: pole length bounds (candles) and minimal move.
pub const POLE_MIN: usize = 5;
pub const POLE_MAX: usize = 20;
pub const POLE_MOVE_PCT: f64 = 0.05;
/// Flag/pennant: consolidation length bounds (candles) and max range as a
/// fraction of the pole's move.
pub const FLAG_MIN: usize = 3;
pub const FLAG_MAX: usize = 15;
pub const FLAG_RANGE_FRACTION: f64 = 0.5;
/// Flag: the consolidation's drift per candle stays within this fraction of
/// the pole's slope, so slow reversals (recoveries) are not read as flags.
pub const FLAG_DRIFT_FRACTION: f64 = 0.25;
/// Pennant: the second half's range must be at least this much smaller than
/// the first half's for the consolidation to converge.
pub const PENNANT_CONVERGENCE: f64 = 1.3;
/// Cup and handle: cup window length bounds and shape thresholds.
pub const CUP_MIN: usize = 12;
pub const CUP_MAX: usize = 80;
pub const CUP_DEPTH_PCT: f64 = 0.05;
pub const CUP_RIM_TOLERANCE_PCT: f64 = 0.02;
pub const CUP_HANDLE_DEPTH_PCT: f64 = 0.01;
pub const CUP_HANDLE_MAX: usize = 10;

/// A detected figure: its outline as `(candle index, price)` points in
/// drawing order, an optional secondary line (neckline, triangle boundary)
/// and the candle span it covers.
#[derive(Debug, Clone, PartialEq)]
pub struct FigureMatch {
    pub kind: ChartPattern,
    pub points: Vec<(usize, f64)>,
    pub secondary: Vec<(usize, f64)>,
    pub start: usize,
    pub end: usize,
}

/// Scans the series for chart patterns (reversal figures from swing pivots,
/// continuation figures from the close path), ordered by start index.
pub fn chart_patterns(points: &[ChartPoint]) -> Vec<FigureMatch> {
    chart_patterns_with_lookback(points, PIVOT_LOOKBACK)
}

/// [`chart_patterns`] with an explicit pivot lookback (tests use small
/// windows).
pub fn chart_patterns_with_lookback(points: &[ChartPoint], lookback: usize) -> Vec<FigureMatch> {
    let swings = swing_pivots(points, lookback);
    let mut out = Vec::new();
    out.extend(double_extremes(&swings, points, PivotKind::High));
    out.extend(double_extremes(&swings, points, PivotKind::Low));
    out.extend(head_and_shoulders(&swings, points, false));
    out.extend(head_and_shoulders(&swings, points, true));
    out.extend(triangles(&swings));
    out.extend(flags_and_pennants(points));
    out.extend(cups_and_handles(points));
    out.sort_by_key(|f| f.start);
    out
}

/// Double tops or double bottoms: two consecutive swing extremes within
/// [`DOUBLE_EXTREME_TOLERANCE_PCT`], with the move between them (valley or
/// rebound) at least [`DOUBLE_VALLEY_DEPTH_PCT`] away.
fn double_extremes(swings: &[Pivot], points: &[ChartPoint], kind: PivotKind) -> Vec<FigureMatch> {
    let pattern = if kind == PivotKind::High {
        ChartPattern::DoubleTop
    } else {
        ChartPattern::DoubleBottom
    };
    let extremes: Vec<&Pivot> = swings.iter().filter(|s| s.kind == kind).collect();
    let mut out = Vec::new();
    for pair in extremes.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let mean = (a.price + b.price) / 2.0;
        if (a.price - b.price).abs() > DOUBLE_EXTREME_TOLERANCE_PCT * mean {
            continue;
        }
        // The move between the extremes: lowest low (tops) or highest high
        // (bottoms) of the span.
        let (mid_index, mid_price) = points[a.index..=b.index]
            .iter()
            .enumerate()
            .map(|(k, c)| {
                let price = if kind == PivotKind::High {
                    c.low
                } else {
                    c.high
                };
                (a.index + k, price)
            })
            .reduce(|a, b| if cmp_extreme(a.1, b.1, kind) { a } else { b })
            .unwrap_or((a.index, a.price));
        let far_enough = if kind == PivotKind::High {
            mid_price <= mean * (1.0 - DOUBLE_VALLEY_DEPTH_PCT)
        } else {
            mid_price >= mean * (1.0 + DOUBLE_VALLEY_DEPTH_PCT)
        };
        if !far_enough {
            continue;
        }
        out.push(FigureMatch {
            kind: pattern,
            points: vec![
                (a.index, a.price),
                (mid_index, mid_price),
                (b.index, b.price),
            ],
            secondary: Vec::new(),
            start: a.index,
            end: b.index,
        });
    }
    out
}

/// `true` when `a` is the more extreme of the two prices for `kind`.
fn cmp_extreme(a: f64, b: f64, kind: PivotKind) -> bool {
    if kind == PivotKind::High {
        a <= b
    } else {
        a >= b
    }
}

/// Head and shoulders (or the inverse): three consecutive swing extremes
/// where the middle one clears the shoulders' mean by [`HEAD_DEPTH_PCT`] and
/// the shoulders stay within [`SHOULDER_TOLERANCE_PCT`]. The secondary line
/// is the neckline through the two opposite extremes between them.
fn head_and_shoulders(swings: &[Pivot], points: &[ChartPoint], inverse: bool) -> Vec<FigureMatch> {
    let want = if inverse {
        PivotKind::Low
    } else {
        PivotKind::High
    };
    let pattern = if inverse {
        ChartPattern::InverseHeadAndShoulders
    } else {
        ChartPattern::HeadAndShoulders
    };
    let extremes: Vec<&Pivot> = swings.iter().filter(|s| s.kind == want).collect();
    let mut out = Vec::new();
    for triple in extremes.windows(3) {
        let (left, head, right) = (triple[0], triple[1], triple[2]);
        let shoulders_mean = (left.price + right.price) / 2.0;
        let head_clears = if inverse {
            head.price <= shoulders_mean * (1.0 - HEAD_DEPTH_PCT)
        } else {
            head.price >= shoulders_mean * (1.0 + HEAD_DEPTH_PCT)
        };
        if !head_clears
            || (left.price - right.price).abs() > SHOULDER_TOLERANCE_PCT * shoulders_mean
        {
            continue;
        }
        // Neckline anchors: the opposite extremes between the shoulders and
        // the head.
        let opposite = |span: (usize, usize)| {
            points[span.0..=span.1]
                .iter()
                .enumerate()
                .map(|(k, c)| {
                    let price = if inverse { c.high } else { c.low };
                    (span.0 + k, price)
                })
                .reduce(|a, b| if cmp_extreme(a.1, b.1, want) { a } else { b })
                .unwrap_or((span.0, head.price))
        };
        let v1 = opposite((left.index, head.index));
        let v2 = opposite((head.index, right.index));
        out.push(FigureMatch {
            kind: pattern,
            points: vec![
                (left.index, left.price),
                (head.index, head.price),
                (right.index, right.price),
            ],
            secondary: vec![v1, v2],
            start: left.index,
            end: right.index,
        });
    }
    out
}

/// Triangles: the boundaries traced by the swing highs and the swing lows
/// (each fitted by its first and last point, needing three swings at least).
/// Flat highs with rising lows make an ascending triangle; falling highs with
/// flat lows a descending one; converging both a symmetrical one.
fn triangles(swings: &[Pivot]) -> Vec<FigureMatch> {
    let highs: Vec<&Pivot> = swings
        .iter()
        .filter(|s| s.kind == PivotKind::High)
        .collect();
    let lows: Vec<&Pivot> = swings.iter().filter(|s| s.kind == PivotKind::Low).collect();
    if highs.len() < 3 || lows.len() < 3 {
        return Vec::new();
    }
    let (h_first, h_last) = (highs[0], highs[highs.len() - 1]);
    let (l_first, l_last) = (lows[0], lows[lows.len() - 1]);
    if h_last.price <= 0.0 || l_last.price <= 0.0 {
        return Vec::new();
    }
    let high_change = (h_last.price - h_first.price) / h_first.price;
    let low_change = (l_last.price - l_first.price) / l_first.price;
    let tol = TRIANGLE_LINE_TOLERANCE_PCT;
    let flat = |change: f64| change.abs() < tol;
    let kind = if high_change <= -tol && low_change >= tol {
        ChartPattern::SymmetricalTriangle
    } else if flat(high_change) && low_change >= tol {
        ChartPattern::AscendingTriangle
    } else if high_change <= -tol && flat(low_change) {
        ChartPattern::DescendingTriangle
    } else {
        return Vec::new();
    };
    vec![FigureMatch {
        kind,
        points: vec![(h_first.index, h_first.price), (h_last.index, h_last.price)],
        secondary: vec![(l_first.index, l_first.price), (l_last.index, l_last.price)],
        start: h_first.index.min(l_first.index),
        end: h_last.index.max(l_last.index),
    }]
}

/// Flags and pennants: a strong move (the pole) followed by a short, narrow
/// consolidation against the pole (flag) or converging (pennant). Scans left
/// to right and resumes after each match so consolidations do not stack.
fn flags_and_pennants(points: &[ChartPoint]) -> Vec<FigureMatch> {
    let closes: Vec<f64> = points.iter().map(|c| c.close).collect();
    let n = closes.len();
    let mut out = Vec::new();
    let mut i = 0;
    while i + POLE_MIN < n {
        match flag_at(&closes, i) {
            Some(m) => {
                i = m.end;
                out.push(m);
            }
            None => i += 1,
        }
    }
    out
}

/// Finds a flag/pennant whose pole starts at candle `i`, if any. The pole is
/// anchored on the local extreme within [`POLE_MAX`] candles (not just the
/// first candle clearing the move threshold), and the consolidation follows
/// that extreme.
fn flag_at(closes: &[f64], i: usize) -> Option<FigureMatch> {
    let n = closes.len();
    for pole_len in POLE_MIN..=POLE_MAX {
        let candidate = i + pole_len;
        if candidate >= n {
            break;
        }
        let base = closes[i];
        if base <= 0.0 {
            continue;
        }
        let motion = (closes[candidate] - base) / base;
        if motion.abs() < POLE_MOVE_PCT {
            continue;
        }
        // Anchor the pole on its extreme (highest close for a rally,
        // lowest for a sell-off) within the scan window.
        let scan_end = (i + POLE_MAX).min(n - 1);
        let (pole_end, extreme) = closes[i..=scan_end]
            .iter()
            .enumerate()
            .map(|(k, &c)| (i + k, c))
            .reduce(|a, b| {
                if (b.1 - a.1).signum() == motion.signum() {
                    b
                } else {
                    a
                }
            })?;
        let motion = (extreme - base) / base;
        if motion.abs() < POLE_MOVE_PCT {
            continue;
        }
        let max_range = FLAG_RANGE_FRACTION * motion.abs() * base;
        let pole_slope = (extreme - base) / (pole_end - i) as f64;
        for end in (pole_end + FLAG_MIN)..=(pole_end + FLAG_MAX).min(n - 1) {
            let window = &closes[pole_end..=end];
            let (wmin, wmax) = window_range(window);
            if wmax - wmin > max_range {
                continue;
            }
            // Pennant when the consolidation converges; a flag when it drifts
            // gently against the pole.
            let mid = window.len() / 2;
            let (first_min, first_max) = window_range(&window[..mid]);
            let (second_min, second_max) = window_range(&window[mid..]);
            let bull = motion > 0.0;
            let kind = if (second_max - second_min) * PENNANT_CONVERGENCE < first_max - first_min {
                if bull {
                    ChartPattern::BullishPennant
                } else {
                    ChartPattern::BearishPennant
                }
            } else {
                let points_xy: Vec<(f64, f64)> = window
                    .iter()
                    .enumerate()
                    .map(|(k, &y)| (k as f64, y))
                    .collect();
                let drift = slope_of(&points_xy);
                if drift == 0.0
                    || drift.signum() != -motion.signum()
                    || drift.abs() > FLAG_DRIFT_FRACTION * pole_slope.abs()
                {
                    continue;
                }
                if bull {
                    ChartPattern::BullishFlag
                } else {
                    ChartPattern::BearishFlag
                }
            };
            return Some(FigureMatch {
                kind,
                points: vec![(i, base), (pole_end, extreme), (end, closes[end])],
                secondary: Vec::new(),
                start: i,
                end,
            });
        }
    }
    None
}

/// Cups and handles: a rounded bottom (close falls at least
/// [`CUP_DEPTH_PCT`], bottoms out in the middle of the window and recovers
/// to near the left rim) followed by a shallow pullback (the handle). Scans
/// left to right and resumes after each match.
fn cups_and_handles(points: &[ChartPoint]) -> Vec<FigureMatch> {
    let closes: Vec<f64> = points.iter().map(|c| c.close).collect();
    let n = closes.len();
    let mut out = Vec::new();
    let mut s = 0;
    while s + CUP_MIN < n {
        match cup_at(&closes, s) {
            Some(m) => {
                s = m.end;
                out.push(m);
            }
            None => s += 1,
        }
    }
    out
}

/// Finds a cup whose left rim sits at candle `s`, if any.
fn cup_at(closes: &[f64], s: usize) -> Option<FigureMatch> {
    let n = closes.len();
    for w in CUP_MIN..=CUP_MAX {
        let e = s + w;
        if e >= n {
            break;
        }
        let start = closes[s];
        if start <= 0.0 {
            continue;
        }
        let end = closes[e];
        if (end - start).abs() > CUP_RIM_TOLERANCE_PCT * start {
            continue;
        }
        // The bottom must sit in the middle half of the window.
        let (mid_lo, mid_hi) = (s + w / 4, s + 3 * w / 4);
        let Some((mi, mval)) = closes[mid_lo..=mid_hi]
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.total_cmp(b.1))
            .map(|(k, v)| (mid_lo + k, *v))
        else {
            continue;
        };
        if (start - mval) / start < CUP_DEPTH_PCT {
            continue;
        }
        // Rounded: fall into the cup, climb out of it.
        let pts = |span: (usize, usize)| {
            closes[span.0..=span.1]
                .iter()
                .enumerate()
                .map(|(k, &y)| (k as f64, y))
                .collect::<Vec<_>>()
        };
        if slope_of(&pts((s, mi))) >= 0.0 || slope_of(&pts((mi, e))) <= 0.0 {
            continue;
        }
        // The handle: a shallow pullback right after the cup.
        let Some(k) = (e + 1..=(e + CUP_HANDLE_MAX).min(n - 1))
            .find(|&k| closes[k] <= end * (1.0 - CUP_HANDLE_DEPTH_PCT))
        else {
            continue;
        };
        return Some(FigureMatch {
            kind: ChartPattern::CupAndHandle,
            points: vec![(s, start), (mi, mval), (e, end), (k, closes[k])],
            secondary: Vec::new(),
            start: s,
            end: k,
        });
    }
    None
}

fn window_range(values: &[f64]) -> (f64, f64) {
    let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    (min, max)
}

/// Least-squares slope of `(x, y)` points.
fn slope_of(points: &[(f64, f64)]) -> f64 {
    let n = points.len();
    if n < 2 {
        return 0.0;
    }
    let mean_x = points.iter().map(|p| p.0).sum::<f64>() / n as f64;
    let mean_y = points.iter().map(|p| p.1).sum::<f64>() / n as f64;
    let mut cov = 0.0;
    let mut var = 0.0;
    for (x, y) in points {
        let dx = x - mean_x;
        cov += dx * (y - mean_y);
        var += dx * dx;
    }
    if var == 0.0 { 0.0 } else { cov / var }
}

// --- Mathematical indicators (DECISIONS.md §20, port of the desktop's D-022) --

/// MACD: the fast/slow EMA difference, its signal line (EMA of the MACD) and
/// the histogram (MACD - signal).
#[derive(Debug, Clone, PartialEq)]
pub struct MacdSeries {
    pub line: Vec<Option<f64>>,
    pub signal: Vec<Option<f64>>,
    pub histogram: Vec<Option<f64>>,
}

/// Bollinger bands: middle SMA, upper and lower envelopes at `deviations`
/// standard deviations (population, as charting packages draw them).
#[derive(Debug, Clone, PartialEq)]
pub struct Bollinger {
    pub middle: Vec<Option<f64>>,
    pub upper: Vec<Option<f64>>,
    pub lower: Vec<Option<f64>>,
}

/// Ichimoku Kinko Hyo. The Senkou spans are stored at the index where they
/// are *drawn* (computed from `ICHIMOKU_KIJUN` candles earlier — the cloud's
/// future projection is not rendered, the plot maps exactly the fetched
/// series); Chikou is the close shifted back by the same displacement.
#[derive(Debug, Clone, PartialEq)]
pub struct Ichimoku {
    pub tenkan: Vec<Option<f64>>,
    pub kijun: Vec<Option<f64>>,
    pub span_a: Vec<Option<f64>>,
    pub span_b: Vec<Option<f64>>,
    pub chikou: Vec<Option<f64>>,
}

/// Ichimoku periods: conversion, base and leading-span lookbacks.
pub const ICHIMOKU_TENKAN: usize = 9;
pub const ICHIMOKU_KIJUN: usize = 26;
pub const ICHIMOKU_SENKOU: usize = 52;

/// Simple moving average over `period` samples.
pub fn sma(values: &[f64], period: usize) -> Vec<Option<f64>> {
    if period == 0 {
        return vec![None; values.len()];
    }
    values
        .iter()
        .enumerate()
        .map(|(i, _)| {
            (i + 1 >= period)
                .then(|| values[i + 1 - period..=i].iter().sum::<f64>() / period as f64)
        })
        .collect()
}

/// Exponential moving average with the standard smoothing `2 / (period + 1)`,
/// seeded with the SMA of the first `period` samples.
pub fn ema(values: &[f64], period: usize) -> Vec<Option<f64>> {
    let mut out = vec![None; values.len()];
    if period == 0 || values.len() < period {
        return out;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut prev = values[..period].iter().sum::<f64>() / period as f64;
    out[period - 1] = Some(prev);
    for (i, &v) in values.iter().enumerate().skip(period) {
        prev = alpha * v + (1.0 - alpha) * prev;
        out[i] = Some(prev);
    }
    out
}

fn rsi_from(gain: f64, loss: f64) -> f64 {
    if loss == 0.0 {
        return if gain == 0.0 { 50.0 } else { 100.0 };
    }
    100.0 - 100.0 / (1.0 + gain / loss)
}

/// Wilder's RSI; `None` until `period` changes exist. A perfectly flat series
/// reads 50, a one-way rally 100 and a one-way slide 0.
pub fn rsi(closes: &[f64], period: usize) -> Vec<Option<f64>> {
    let n = closes.len();
    let mut out = vec![None; n];
    if period == 0 || n <= period {
        return out;
    }
    let mut gain = 0.0;
    let mut loss = 0.0;
    for pair in closes[..=period].windows(2) {
        let change = pair[1] - pair[0];
        if change >= 0.0 {
            gain += change;
        } else {
            loss -= change;
        }
    }
    gain /= period as f64;
    loss /= period as f64;
    out[period] = Some(rsi_from(gain, loss));
    for i in period + 1..n {
        let change = closes[i] - closes[i - 1];
        gain = (gain * (period as f64 - 1.0) + change.max(0.0)) / period as f64;
        loss = (loss * (period as f64 - 1.0) + (-change).max(0.0)) / period as f64;
        out[i] = Some(rsi_from(gain, loss));
    }
    out
}

/// MACD line (fast EMA - slow EMA), signal line (EMA of the MACD over its
/// defined values) and histogram. `None` until both EMAs are seeded.
pub fn macd(closes: &[f64], fast: usize, slow: usize, signal: usize) -> MacdSeries {
    let n = closes.len();
    let fast_ema = ema(closes, fast);
    let slow_ema = ema(closes, slow);
    let line: Vec<Option<f64>> = (0..n)
        .map(|i| match (fast_ema[i], slow_ema[i]) {
            (Some(f), Some(s)) => Some(f - s),
            _ => None,
        })
        .collect();
    // The signal EMA runs over the MACD's defined values only, then maps back
    // onto the candle indices.
    let defined: Vec<f64> = line.iter().filter_map(|v| *v).collect();
    let signal_values = ema(&defined, signal);
    let mut signal = vec![None; n];
    let mut k = 0;
    for (i, value) in line.iter().enumerate() {
        if value.is_some() {
            signal[i] = signal_values[k];
            k += 1;
        }
    }
    let histogram = line
        .iter()
        .zip(&signal)
        .map(|(m, s)| match (m, s) {
            (Some(m), Some(s)) => Some(m - s),
            _ => None,
        })
        .collect();
    MacdSeries {
        line,
        signal,
        histogram,
    }
}

/// Bollinger bands around the `period` SMA at `deviations` standard
/// deviations.
pub fn bollinger(closes: &[f64], period: usize, deviations: f64) -> Bollinger {
    let middle = sma(closes, period);
    let mut upper = vec![None; closes.len()];
    let mut lower = vec![None; closes.len()];
    for i in period.saturating_sub(1)..closes.len() {
        let Some(m) = middle[i] else { continue };
        let window = &closes[i + 1 - period..=i];
        let variance = window.iter().map(|v| (v - m).powi(2)).sum::<f64>() / period as f64;
        let deviation = variance.sqrt() * deviations;
        upper[i] = Some(m + deviation);
        lower[i] = Some(m - deviation);
    }
    Bollinger {
        middle,
        upper,
        lower,
    }
}

/// Ichimoku Kinko Hyo over the candle series. The conversion (Tenkan) and
/// base (Kijun) lines are range midpoints; the spans are those lines pushed
/// `ICHIMOKU_KIJUN` candles forward — stored at their draw index — and
/// Chikou is the close pulled the same distance back.
pub fn ichimoku(candles: &[ChartPoint]) -> Ichimoku {
    let n = candles.len();
    let displacement = ICHIMOKU_KIJUN;
    let midpoint = |period: usize, end: usize| -> Option<f64> {
        (end + 1 >= period).then(|| {
            let window = &candles[end + 1 - period..=end];
            let high = window
                .iter()
                .map(|c| c.high)
                .fold(f64::NEG_INFINITY, f64::max);
            let low = window.iter().map(|c| c.low).fold(f64::INFINITY, f64::min);
            (high + low) / 2.0
        })
    };
    let tenkan: Vec<Option<f64>> = (0..n).map(|i| midpoint(ICHIMOKU_TENKAN, i)).collect();
    let kijun: Vec<Option<f64>> = (0..n).map(|i| midpoint(ICHIMOKU_KIJUN, i)).collect();
    let span_a: Vec<Option<f64>> = (0..n)
        .map(|i| {
            if i < displacement {
                return None;
            }
            match (tenkan[i - displacement], kijun[i - displacement]) {
                (Some(t), Some(k)) => Some((t + k) / 2.0),
                _ => None,
            }
        })
        .collect();
    let span_b: Vec<Option<f64>> = (0..n)
        .map(|i| {
            (i >= displacement)
                .then(|| midpoint(ICHIMOKU_SENKOU, i - displacement))
                .flatten()
        })
        .collect();
    let chikou: Vec<Option<f64>> = (0..n)
        .map(|i| candles.get(i + displacement).map(|c| c.close))
        .collect();
    Ichimoku {
        tenkan,
        kijun,
        span_a,
        span_b,
        chikou,
    }
}

/// A moving-average crossover: `fast` closing above `slow` is a golden
/// cross (bullish regime change), below a death cross.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaCross {
    Golden,
    Death,
}

impl MaCross {
    /// Short label shown in the readout footer.
    pub fn label(&self) -> &'static str {
        match self {
            MaCross::Golden => "Golden cross",
            MaCross::Death => "Death cross",
        }
    }

    pub fn is_bullish(&self) -> bool {
        matches!(self, MaCross::Golden)
    }
}

/// Detects the crossovers of two moving-average series (e.g. the SMA 50 and
/// SMA 200 for the classic golden/death cross), as `(candle index, cross)`.
pub fn ma_crosses(fast: &[Option<f64>], slow: &[Option<f64>]) -> Vec<(usize, MaCross)> {
    let mut out = Vec::new();
    for i in 1..fast.len().min(slow.len()) {
        if let (Some(prev_fast), Some(fast), Some(prev_slow), Some(slow)) =
            (fast[i - 1], fast[i], slow[i - 1], slow[i])
        {
            if prev_fast <= prev_slow && fast > slow {
                out.push((i, MaCross::Golden));
            } else if prev_fast >= prev_slow && fast < slow {
                out.push((i, MaCross::Death));
            }
        }
    }
    out
}

// --- Volume histogram and Fibonacci retracements (DECISIONS.md §21) ----------

/// Fraction of the price plot's rows the volume histogram occupies: the
/// volume is not price-scaled, so it is drawn in a band at the bottom of the
/// price plot (sharing its x alignment) instead of getting its own pane.
pub const VOLUME_BAND_PCT: f64 = 0.20;
/// Bar width as a fraction of the x step between two candles, so the bars
/// read as columns instead of a solid block.
pub const VOLUME_BAR_WIDTH_PCT: f64 = 0.60;
/// The retracement ratios drawn over the dominant swing.
pub const FIB_RATIOS: [f64; 3] = [0.382, 0.5, 0.618];

/// One candle of the volume histogram: its volume (a missing/null sample
/// reads `0.0`) and the direction of its close (`close >= open` is an up
/// close, drawn green).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeBar {
    pub volume: f64,
    pub up: bool,
}

/// The series' volume, ready to be drawn as a histogram: one bar per candle
/// in series order, the maximum used to scale the bars and the mean used by
/// the latest-volume readout.
#[derive(Debug, Clone, PartialEq)]
pub struct VolumeHistogram {
    pub bars: Vec<VolumeBar>,
    /// Largest volume of the series (the histogram's scale).
    pub max: f64,
    /// Mean volume of the series.
    pub mean: f64,
}

impl VolumeHistogram {
    /// `true` when the series carries no volume at all (indices and
    /// currencies do not): no bars are drawn and no readout is shown.
    pub fn is_empty(&self) -> bool {
        self.max <= 0.0
    }

    /// The latest candle's volume relative to the series' mean — the
    /// credibility signal for breakouts. `None` on a volume-less series.
    pub fn latest_ratio(&self) -> Option<f64> {
        if self.is_empty() || self.bars.is_empty() || self.mean <= 0.0 {
            return None;
        }
        Some(self.bars[self.bars.len() - 1].volume / self.mean)
    }
}

/// Collects the series' volumes as a histogram (bars + scale + mean).
pub fn volume_histogram(points: &[ChartPoint]) -> VolumeHistogram {
    let bars: Vec<VolumeBar> = points
        .iter()
        .map(|p| VolumeBar {
            volume: p.volume.max(0.0),
            up: p.close >= p.open,
        })
        .collect();
    let total: f64 = bars.iter().map(|b| b.volume).sum();
    let max = bars.iter().map(|b| b.volume).fold(0.0_f64, f64::max);
    let mean = if bars.is_empty() {
        0.0
    } else {
        total / bars.len() as f64
    };
    VolumeHistogram { bars, max, mean }
}

/// One Fibonacci retracement level of a swing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FibLevel {
    /// Retracement ratio (one of `FIB_RATIOS`).
    pub ratio: f64,
    /// The level's price on the series' price scale.
    pub price: f64,
}

/// The dominant swing of a series: the span between its absolute lowest low
/// and highest high, ordered in time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DominantSwing {
    /// Candle index of the first extreme in time.
    pub start_index: usize,
    /// Candle index of the last extreme in time.
    pub end_index: usize,
    pub low: f64,
    pub high: f64,
    /// `true` when the high came after the low (a rising swing).
    pub up: bool,
}

impl DominantSwing {
    /// The `FIB_RATIOS` retracement levels, measured back from the swing's
    /// end extreme: a rising swing retraces down from its high, a falling
    /// swing up from its low.
    pub fn levels(&self) -> Vec<FibLevel> {
        let range = self.high - self.low;
        FIB_RATIOS
            .iter()
            .map(|&ratio| {
                let price = if self.up {
                    self.high - ratio * range
                } else {
                    self.low + ratio * range
                };
                FibLevel { ratio, price }
            })
            .collect()
    }
}

/// Finds the dominant swing: the absolute lowest low and the highest high of
/// the series, in time order. `None` on an empty series or a flat one (no
/// range to retrace).
pub fn dominant_swing(points: &[ChartPoint]) -> Option<DominantSwing> {
    if points.is_empty() {
        return None;
    }
    let (mut low_index, mut high_index) = (0, 0);
    for (i, p) in points.iter().enumerate() {
        if p.low < points[low_index].low {
            low_index = i;
        }
        if p.high > points[high_index].high {
            high_index = i;
        }
    }
    let (low, high) = (points[low_index].low, points[high_index].high);
    if (high - low).abs() < EPS {
        return None;
    }
    Some(DominantSwing {
        start_index: low_index.min(high_index),
        end_index: low_index.max(high_index),
        low,
        high,
        up: high_index > low_index,
    })
}

/// The `FIB_RATIOS` retracement levels of the dominant swing.
pub fn fibonacci_retracements(points: &[ChartPoint]) -> Option<Vec<FibLevel>> {
    dominant_swing(points).map(|swing| swing.levels())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a candle with open/high/low/close and zero volume.
    fn candle(open: f64, high: f64, low: f64, close: f64) -> ChartPoint {
        ChartPoint {
            timestamp: 0,
            open,
            high,
            low,
            close,
            volume: 0.0,
        }
    }

    /// A flat-ish series with enough candles for the pivots.
    fn series(len: usize) -> Vec<ChartPoint> {
        (0..len)
            .map(|i| {
                let c = 100.0 + (i as f64 * 0.1).sin();
                candle(c, c + 0.5, c - 0.5, c)
            })
            .collect()
    }

    #[test]
    fn swing_pivots_find_fractal_extremes() {
        // A spike high at index 6 and a dip low at index 14 (both inside
        // the lookback-valid range of a 20-candle series).
        let mut pts: Vec<ChartPoint> = (0..20).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        pts[6] = candle(100.0, 120.0, 99.0, 100.0); // spike high
        pts[14] = candle(100.0, 101.0, 80.0, 100.0); // dip low
        let pivots = swing_pivots(&pts, PIVOT_LOOKBACK);
        assert!(
            pivots
                .iter()
                .any(|p| p.index == 6 && p.kind == PivotKind::High && p.price == 120.0)
        );
        assert!(
            pivots
                .iter()
                .any(|p| p.index == 14 && p.kind == PivotKind::Low && p.price == 80.0)
        );
    }

    #[test]
    fn swing_pivots_need_full_lookback() {
        // A series no longer than 2*lookback has no pivot at all.
        let mut pts: Vec<ChartPoint> = (0..10).map(|_| candle(1.0, 2.0, 0.5, 1.0)).collect();
        pts[4] = candle(1.0, 9.0, 0.5, 1.0);
        assert!(swing_pivots(&pts, PIVOT_LOOKBACK).is_empty());
    }

    #[test]
    fn levels_cluster_pivot_prices() {
        // Four pivots around 100 (within 2 %) and one outlier at 150.
        let pts = series(30);
        let pivots = vec![
            Pivot {
                index: 1,
                price: 99.5,
                kind: PivotKind::Low,
            },
            Pivot {
                index: 2,
                price: 100.5,
                kind: PivotKind::Low,
            },
            Pivot {
                index: 3,
                price: 101.0,
                kind: PivotKind::High,
            },
            Pivot {
                index: 4,
                price: 99.0,
                kind: PivotKind::High,
            },
            Pivot {
                index: 5,
                price: 150.0,
                kind: PivotKind::High,
            }, // alone: dropped
        ];
        let levels = support_resistance_levels(&pts, &pivots);
        assert_eq!(
            levels.len(),
            1,
            "only the 4-touch cluster is a level: {:?}",
            levels
        );
        let level = &levels[0];
        assert!((level.price - 100.0).abs() < 0.5);
        assert_eq!(level.touches, 4);
        // The last close (~100.x) is above the mean: support.
        assert!(level.support);
    }

    #[test]
    fn regression_fits_a_straight_line() {
        // Perfect line: y = 2 + 3x — the fit must recover it exactly.
        let pts: Vec<ChartPoint> = (0..10)
            .map(|i| {
                let c = 2.0 + 3.0 * i as f64;
                candle(c, c + 1.0, c - 1.0, c)
            })
            .collect();
        let ch = trend_channel(&pts).expect("channel on 10 points");
        assert!((ch.slope - 3.0).abs() < 1e-9, "slope {}", ch.slope);
        assert!(
            (ch.intercept - 2.0).abs() < 1e-9,
            "intercept {}",
            ch.intercept
        );
        // Residuals are ~0, so the rails hug the mid line (clamped at 0).
        assert!(ch.upper_offset.abs() < 1e-9);
        assert!(ch.lower_offset.abs() < 1e-9);
        assert!((ch.upper(4.0) - ch.mid(4.0)).abs() < 1e-9);
    }

    #[test]
    fn regression_covers_the_extreme_residuals() {
        // Closes hugging 100 with one spike: the upper rail must reach it.
        let mut pts: Vec<ChartPoint> = (0..10).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        pts[5] = candle(100.0, 130.0, 99.0, 130.0);
        let ch = trend_channel(&pts).unwrap();
        assert!(
            ch.upper_offset > 20.0,
            "upper rail must cover the spike: {}",
            ch.upper_offset
        );
        assert!(ch.lower_offset < 0.0);
    }

    #[test]
    fn patterns_detect_hammer_and_shooting_star() {
        let mut pts: Vec<ChartPoint> = (0..6).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        // Hammer: body ~1, lower wick 6, tiny upper wick.
        pts[3] = candle(100.0, 101.0, 94.0, 101.0);
        // Shooting star: body ~1, upper wick 6, tiny lower wick.
        pts[4] = candle(100.0, 107.0, 99.95, 100.9);
        let events = detect_patterns(&pts);
        assert!(
            events.contains(&PatternEvent {
                index: 3,
                kind: PatternKind::Hammer
            }),
            "{:?}",
            events
        );
        assert!(
            events.contains(&PatternEvent {
                index: 4,
                kind: PatternKind::ShootingStar
            }),
            "{:?}",
            events
        );
    }

    #[test]
    fn patterns_detect_engulfing() {
        let mut pts: Vec<ChartPoint> = (0..6).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        // Previous bearish (102 -> 100), current bullish covering it (99 -> 103).
        pts[1] = candle(102.0, 102.5, 99.5, 100.0);
        pts[2] = candle(99.0, 103.5, 98.5, 103.0);
        let events = detect_patterns(&pts);
        assert!(
            events.contains(&PatternEvent {
                index: 2,
                kind: PatternKind::BullishEngulfing
            }),
            "{:?}",
            events
        );

        // Mirror: previous bullish (98 -> 100), current bearish (101 -> 97).
        let mut pts2: Vec<ChartPoint> = (0..6).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        pts2[1] = candle(98.0, 100.5, 97.5, 100.0);
        pts2[2] = candle(101.0, 101.5, 96.5, 97.0);
        let events2 = detect_patterns(&pts2);
        assert!(
            events2.contains(&PatternEvent {
                index: 2,
                kind: PatternKind::BearishEngulfing
            }),
            "{:?}",
            events2
        );
    }

    #[test]
    fn flat_series_has_no_patterns_and_a_flat_channel() {
        let pts: Vec<ChartPoint> = (0..20)
            .map(|_| candle(100.0, 100.0, 100.0, 100.0))
            .collect();
        // Zero-range candles: no wick pattern, no engulfing.
        assert!(detect_patterns(&pts).is_empty());
        let ch = trend_channel(&pts).unwrap();
        assert!(ch.slope.abs() < 1e-9);
        assert!((ch.mid(19.0) - 100.0).abs() < 1e-9);
    }

    // --- Chart patterns (figures) --------------------------------------------

    /// A series from close values; wicks mirror the close (doji candles).
    fn path(closes: &[f64]) -> Vec<ChartPoint> {
        closes.iter().map(|&c| candle(c, c, c, c)).collect()
    }

    fn one(figures: &[FigureMatch], kind: ChartPattern) -> FigureMatch {
        let found: Vec<&FigureMatch> = figures.iter().filter(|f| f.kind == kind).collect();
        assert_eq!(found.len(), 1, "expected one {kind:?}: {figures:?}");
        found[0].clone()
    }

    #[test]
    fn detects_a_double_top_and_a_double_bottom() {
        // M shape: peaks 20 / 20.1, valley 16 (20 % below).
        let figures = chart_patterns_with_lookback(&path(&[15.0, 20.0, 16.0, 20.1, 15.0]), 1);
        let top = one(&figures, ChartPattern::DoubleTop);
        assert_eq!(
            top.points,
            vec![(1, 20.0), (2, 16.0), (3, 20.1)],
            "the outline traces the M"
        );
        assert!(ChartPattern::DoubleTop.is_bearish());

        // W shape: lows 10 / 10.05, rebound 14.
        let figures = chart_patterns_with_lookback(&path(&[15.0, 10.0, 14.0, 10.05, 15.0]), 1);
        let bottom = one(&figures, ChartPattern::DoubleBottom);
        assert_eq!(bottom.points[0], (1, 10.0));
        assert!(ChartPattern::DoubleBottom.is_bullish());
    }

    #[test]
    fn rejects_a_double_top_without_a_deep_enough_valley() {
        // Peaks 20 / 20.1 but the valley only 1 % below: not a double top.
        let figures = chart_patterns_with_lookback(&path(&[19.0, 20.0, 19.8, 20.1, 19.5]), 1);
        assert!(figures.iter().all(|f| f.kind != ChartPattern::DoubleTop));
    }

    #[test]
    fn detects_head_and_shoulders_and_its_inverse() {
        // Shoulders 19 / 19.2, head 21, neckline through 17 / 17.5.
        let figures =
            chart_patterns_with_lookback(&path(&[15.0, 19.0, 17.0, 21.0, 17.5, 19.2, 16.0]), 1);
        let hs = one(&figures, ChartPattern::HeadAndShoulders);
        assert_eq!(
            hs.points,
            vec![(1, 19.0), (3, 21.0), (5, 19.2)],
            "left shoulder, head, right shoulder"
        );
        assert_eq!(hs.secondary, vec![(2, 17.0), (4, 17.5)], "neckline");
        assert!(ChartPattern::HeadAndShoulders.is_bearish());

        // Inverse: lows 17 / 17.05, head at 15.
        let figures =
            chart_patterns_with_lookback(&path(&[18.0, 17.0, 19.0, 15.0, 19.2, 17.05, 17.5]), 1);
        one(&figures, ChartPattern::InverseHeadAndShoulders);
        assert!(ChartPattern::InverseHeadAndShoulders.is_bullish());
    }

    #[test]
    fn detects_the_three_triangles() {
        // Converging highs and lows: symmetrical.
        let figures = chart_patterns_with_lookback(
            &path(&[15.0, 20.0, 10.5, 19.0, 11.3, 18.0, 12.1, 13.0]),
            1,
        );
        let t = one(&figures, ChartPattern::SymmetricalTriangle);
        assert_eq!(t.points, vec![(1, 20.0), (5, 18.0)], "upper boundary");
        assert_eq!(t.secondary, vec![(2, 10.5), (6, 12.1)], "lower boundary");
        assert!(!ChartPattern::SymmetricalTriangle.is_bullish());
        assert!(!ChartPattern::SymmetricalTriangle.is_bearish());

        // Flat highs, rising lows: ascending (a double top also matches here:
        // the two close peaks are within tolerance — overlap is allowed).
        let figures = chart_patterns_with_lookback(
            &path(&[19.0, 20.0, 18.0, 20.1, 18.6, 20.05, 19.2, 19.5]),
            1,
        );
        one(&figures, ChartPattern::AscendingTriangle);
        assert!(ChartPattern::AscendingTriangle.is_bullish());

        // Falling highs, flat lows: descending.
        let figures = chart_patterns_with_lookback(
            &path(&[16.0, 20.0, 12.0, 19.0, 12.05, 18.2, 12.1, 13.0]),
            1,
        );
        one(&figures, ChartPattern::DescendingTriangle);
        assert!(ChartPattern::DescendingTriangle.is_bearish());
    }

    #[test]
    fn detects_flags_and_pennants() {
        // +10 % pole, then a narrow drift against it: bullish flag.
        let figures = chart_patterns(&path(&[
            100.0, 101.0, 102.0, 103.0, 104.0, 110.0, 109.5, 109.8, 109.2, 109.5,
        ]));
        one(&figures, ChartPattern::BullishFlag);
        assert!(ChartPattern::BullishFlag.is_bullish());

        // The mirror image: bearish flag.
        let figures = chart_patterns(&path(&[
            100.0, 99.0, 98.0, 97.0, 96.0, 90.0, 90.5, 90.2, 90.8, 90.5,
        ]));
        one(&figures, ChartPattern::BearishFlag);
        assert!(ChartPattern::BearishFlag.is_bearish());

        // A converging consolidation after the pole: pennant, not flag.
        let figures = chart_patterns(&path(&[
            100.0, 101.0, 102.0, 103.0, 104.0, 110.0, 109.0, 109.8, 109.1, 109.5,
        ]));
        one(&figures, ChartPattern::BullishPennant);
        assert!(ChartPattern::BullishPennant.is_bullish());
    }

    #[test]
    fn a_smooth_trend_is_not_a_consolidation() {
        // A steady 1 %/candle climb keeps moving: no flag, no pennant.
        let trend: Vec<f64> = (0..20).map(|i| 100.0 * (1.0 + 0.01 * i as f64)).collect();
        let figures = chart_patterns(&path(&trend));
        assert!(
            figures.iter().all(|f| !matches!(
                f.kind,
                ChartPattern::BullishFlag | ChartPattern::BullishPennant
            )),
            "{figures:?}"
        );
    }

    #[test]
    fn detects_a_cup_and_handle() {
        // 12-candle slide to 94, 12-candle recovery to 99.6, shallow handle.
        let mut closes: Vec<f64> = (0..=12).map(|i| 100.0 - 0.5 * i as f64).collect();
        closes.extend((1..=12).map(|i| 94.0 + 0.466_7 * i as f64));
        closes.push(98.4); // the handle
        let figures = chart_patterns(&path(&closes));
        let cup = one(&figures, ChartPattern::CupAndHandle);
        assert_eq!(cup.start, 0);
        assert_eq!(cup.end, 25, "the handle ends the pattern");
        assert_eq!(cup.points[1], (12, 94.0), "the cup's bottom");
        assert!(ChartPattern::CupAndHandle.is_bullish());
    }

    #[test]
    fn chart_patterns_are_sorted_by_start() {
        let figures =
            chart_patterns_with_lookback(&path(&[15.0, 20.0, 16.0, 20.1, 15.0, 16.5, 17.0]), 1);
        assert!(
            figures.windows(2).all(|w| w[0].start <= w[1].start),
            "{figures:?}"
        );
    }

    // --- Mathematical indicators ----------------------------------------------

    #[test]
    fn sma_averages_the_last_n_values() {
        let values = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(
            sma(&values, 3),
            vec![None, None, Some(2.0), Some(3.0), Some(4.0)]
        );
        assert_eq!(
            sma(&values, 0),
            vec![None; 5],
            "a zero period is never ready"
        );
        assert_eq!(sma(&values, 5).last(), Some(&Some(3.0)));
    }

    #[test]
    fn ema_seeds_with_the_sma_then_smooths() {
        // alpha = 2 / (3 + 1) = 0.5: seed 2, then 0.5*4 + 0.5*2 = 3, 0.5*5 + 0.5*3 = 4.
        let values = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(
            ema(&values, 3),
            vec![None, None, Some(2.0), Some(3.0), Some(4.0)]
        );
        assert!(ema(&values, 10).iter().all(Option::is_none));
    }

    #[test]
    fn rsi_reads_one_way_moves_as_extremes() {
        let up: Vec<f64> = (0..20).map(|i| 100.0 + i as f64).collect();
        let rsi_up = rsi(&up, 14);
        assert_eq!(rsi_up[..14], vec![None; 14]);
        assert_eq!(rsi_up[14], Some(100.0), "a pure rally is overbought");

        let down: Vec<f64> = (0..20).map(|i| 100.0 - i as f64).collect();
        assert_eq!(rsi(&down, 14)[14], Some(0.0), "a pure slide is oversold");

        let flat = vec![100.0; 20];
        assert_eq!(rsi(&flat, 14)[14], Some(50.0), "no movement: neutral");
    }

    #[test]
    fn rsi_uses_wilder_smoothing() {
        // Hand-computed: period 2 over [10, 11, 10.5, 11.5].
        // Seed: gains 0.5, losses 0.25 -> RSI 66.67; next: gains 0.75,
        // losses 0.125 -> RSI 85.71.
        let values = rsi(&[10.0, 11.0, 10.5, 11.5], 2);
        let (a, b) = (values[2].expect("seed"), values[3].expect("smoothed"));
        assert!((a - 66.666_7).abs() < 1e-3, "{a}");
        assert!((b - 85.714_3).abs() < 1e-3, "{b}");
    }

    #[test]
    fn macd_turns_positive_in_an_uptrend_after_warmup() {
        let up: Vec<f64> = (0..60).map(|i| 100.0 + i as f64).collect();
        let macd = macd(&up, 12, 26, 9);
        assert_eq!(macd.line[..25], vec![None; 25], "defined from the slow EMA");
        assert!(macd.line[25].expect("seeded") > 0.0, "fast above slow");
        assert_eq!(macd.signal[..25 + 8], vec![None; 33], "signal needs 9 more");
        assert!(macd.signal[33].is_some());
        assert_eq!(
            macd.histogram[33],
            Some(macd.line[33].unwrap() - macd.signal[33].unwrap())
        );
    }

    #[test]
    fn bollinger_bands_collapse_on_a_flat_series_and_spread_with_noise() {
        let flat = vec![100.0; 10];
        let bb = bollinger(&flat, 5, 2.0);
        assert_eq!(bb.middle[4], Some(100.0));
        assert_eq!(bb.upper[4], Some(100.0));
        assert_eq!(bb.lower[4], Some(100.0));

        // Mean 100, population variance 50, sd ~7.07: bands at ±14.14.
        let noisy = vec![100.0, 90.0, 110.0, 100.0];
        let bb = bollinger(&noisy, 4, 2.0);
        assert!((bb.upper[3].unwrap() - 114.142).abs() < 1e-2, "{bb:?}");
        assert!((bb.lower[3].unwrap() - 85.858).abs() < 1e-2, "{bb:?}");
    }

    #[test]
    fn ichimoku_lines_are_range_midpoints_displaced() {
        // Rising series: the Tenkan at 8 spans the whole window's range.
        let candles: Vec<ChartPoint> = (0..80)
            .map(|i| {
                let c = 100.0 + i as f64;
                candle(c, 101.0 + i as f64, 99.0 + i as f64, c)
            })
            .collect();
        let ichi = ichimoku(&candles);
        assert_eq!(ichi.tenkan[..8], vec![None; 8]);
        // Tenkan at 8: (max high 109 + min low 99) / 2 = 104.
        assert_eq!(ichi.tenkan[8], Some(104.0));
        // Kijun at 25: (max high 126 + min low 99) / 2 = 112.5.
        assert_eq!(ichi.kijun[25], Some(112.5));
        // The spans are drawn 26 candles later: span A at 51 is
        // (tenkan 25 + kijun 25) / 2.
        assert_eq!(ichi.span_a[50], None, "before the displacement");
        let expected_a = (ichi.tenkan[25].unwrap() + ichi.kijun[25].unwrap()) / 2.0;
        assert_eq!(ichi.span_a[51], Some(expected_a));
        // Span B at 77 is the 52-range midpoint ending at candle 51:
        // (max high 152 + min low 99) / 2 = 125.5.
        assert_eq!(ichi.span_b[76], None, "the 52-range is not seeded earlier");
        assert_eq!(ichi.span_b[77], Some(125.5));
        // Chikou is the close 26 candles ahead.
        assert_eq!(ichi.chikou[0], Some(126.0));
        assert_eq!(ichi.chikou[54], None, "nothing to project at the end");
    }

    #[test]
    fn ma_crosses_detect_golden_and_death() {
        let slow = vec![Some(2.0); 4];
        let fast_up = vec![Some(1.0), Some(1.0), Some(3.0), Some(3.0)];
        assert_eq!(ma_crosses(&fast_up, &slow), vec![(2, MaCross::Golden)]);
        assert!(MaCross::Golden.is_bullish());

        let fast_down = vec![Some(3.0), Some(3.0), Some(1.0), Some(1.0)];
        assert_eq!(ma_crosses(&fast_down, &slow), vec![(2, MaCross::Death)]);
        assert!(!MaCross::Death.is_bullish());

        // Warm-up holes: undefined values never cross.
        let hole = vec![None, Some(1.0), Some(1.0), Some(1.0)];
        assert!(ma_crosses(&hole, &slow).is_empty());
    }

    /// A candle with a volume, close above `open` when `up`.
    fn volume_candle(open: f64, high: f64, low: f64, close: f64, volume: f64) -> ChartPoint {
        ChartPoint {
            timestamp: 0,
            open,
            high,
            low,
            close,
            volume,
        }
    }

    #[test]
    fn volume_histogram_scales_on_the_max_and_averages_the_mean() {
        // Volumes 100, 200, 400: max 400, mean 233.33, latest ratio 400/233.33.
        let pts = vec![
            volume_candle(10.0, 11.0, 9.0, 10.5, 100.0), // up close
            volume_candle(11.0, 12.0, 8.0, 9.0, 200.0),  // down close
            volume_candle(9.0, 10.0, 8.0, 10.0, 400.0),  // up close (doji)
        ];
        let hist = volume_histogram(&pts);
        assert!(!hist.is_empty());
        assert_eq!(hist.bars.len(), 3);
        assert_eq!(hist.max, 400.0);
        assert!((hist.mean - 700.0 / 3.0).abs() < 1e-9, "{hist:?}");
        assert!(hist.bars[0].up && !hist.bars[1].up && hist.bars[2].up);
        assert!((hist.latest_ratio().unwrap() - 400.0 / hist.mean).abs() < 1e-9);
    }

    #[test]
    fn volume_histogram_is_empty_without_any_volume() {
        // Indices and currencies carry no volume: no bars, no readout.
        let pts: Vec<ChartPoint> = (0..5).map(|_| candle(10.0, 11.0, 9.0, 10.0)).collect();
        let hist = volume_histogram(&pts);
        assert!(hist.is_empty());
        assert_eq!(hist.bars.len(), 5);
        assert_eq!(hist.latest_ratio(), None);

        let empty: Vec<ChartPoint> = Vec::new();
        let hist = volume_histogram(&empty);
        assert!(hist.is_empty());
        assert_eq!(hist.latest_ratio(), None);
    }

    #[test]
    fn negative_volumes_read_as_zero() {
        let pts = vec![volume_candle(10.0, 11.0, 9.0, 10.0, -5.0)];
        let hist = volume_histogram(&pts);
        assert_eq!(hist.bars[0].volume, 0.0);
        assert!(hist.is_empty());
    }

    #[test]
    fn dominant_swing_orders_the_extremes_in_time() {
        // Low at index 1, high at index 6: a rising swing.
        let mut pts: Vec<ChartPoint> = (0..8).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        pts[1] = candle(100.0, 101.0, 80.0, 100.0);
        pts[6] = candle(100.0, 130.0, 99.0, 100.0);
        let swing = dominant_swing(&pts).expect("a range to retrace");
        assert_eq!((swing.start_index, swing.end_index), (1, 6));
        assert_eq!((swing.low, swing.high), (80.0, 130.0));
        assert!(swing.up);

        // Mirrored: the high first, the low after — a falling swing.
        let mut pts: Vec<ChartPoint> = (0..8).map(|_| candle(100.0, 101.0, 99.0, 100.0)).collect();
        pts[1] = candle(100.0, 130.0, 99.0, 100.0);
        pts[6] = candle(100.0, 101.0, 80.0, 100.0);
        let swing = dominant_swing(&pts).expect("a range to retrace");
        assert_eq!((swing.start_index, swing.end_index), (1, 6));
        assert!(!swing.up, "the high came first: a falling swing");
    }

    #[test]
    fn dominant_swing_needs_a_range() {
        let flat: Vec<ChartPoint> = (0..5).map(|_| candle(10.0, 10.0, 10.0, 10.0)).collect();
        assert_eq!(dominant_swing(&flat), None, "nothing to retrace");
        assert_eq!(fibonacci_retracements(&flat), None);
        let empty: Vec<ChartPoint> = Vec::new();
        assert_eq!(dominant_swing(&empty), None);
    }

    #[test]
    fn fibonacci_levels_retrace_from_the_end_extreme() {
        // Rising swing 80 -> 130 (range 50): the levels sit back from the
        // high, 80 + (1 - ratio) * range.
        // Exact extremes (high == low) so the range reads 50 on the nose.
        let pts = vec![
            candle(80.0, 80.0, 80.0, 80.0),
            candle(130.0, 130.0, 130.0, 130.0),
            candle(100.0, 100.0, 100.0, 100.0),
        ];
        let levels = fibonacci_retracements(&pts).expect("a range to retrace");
        assert_eq!(levels.len(), FIB_RATIOS.len());
        for (level, &ratio) in levels.iter().zip(FIB_RATIOS.iter()) {
            assert_eq!(level.ratio, ratio);
            let expected = 130.0 - ratio * 50.0;
            assert!((level.price - expected).abs() < 1e-9, "{level:?}");
        }

        // Falling swing 130 -> 80: measured up from the low.
        let pts = vec![
            candle(130.0, 130.0, 130.0, 130.0),
            candle(80.0, 80.0, 80.0, 80.0),
            candle(100.0, 100.0, 100.0, 100.0),
        ];
        let levels = fibonacci_retracements(&pts).expect("a range to retrace");
        assert!(!dominant_swing(&pts).expect("a range").up);
        for (level, &ratio) in levels.iter().zip(FIB_RATIOS.iter()) {
            let expected = 80.0 + ratio * 50.0;
            assert!((level.price - expected).abs() < 1e-9, "{level:?}");
        }
    }
}
