//! candlestick indicators.
//!
//! Output convention (TA-Lib style): `100.0` bullish, `-100.0` bearish, `0.0`
//! no pattern. Bars that cannot be evaluated (not enough history, NaN in the
//! inspected bars or in the average-body window) are `0.0`, never NaN.
//!
//! "Bar 1" in the comments is always the oldest bar of the pattern; the signal
//! is emitted on the pattern's last bar.

#![allow(unused_imports)]
use crate::core::*;
use crate::{IndicatorDef, ind};

/// Bars used to assess the prior trend.
const TREND_LOOKBACK: usize = 5;
/// Bars used for the recent average body size.
const AVG_BODY_PERIOD: usize = 14;
/// A candle is a doji if body <= ratio * range.
const DOJI_BODY_RATIO: f64 = 0.1;
/// A body is "short" if <= ratio * average body.
const SHORT_BODY_RATIO: f64 = 0.5;
/// A body is "long" if >= ratio * average body.
const LONG_BODY_RATIO: f64 = 1.5;

const BULL: f64 = 100.0;
const BEAR: f64 = -100.0;
const NONE: f64 = 0.0;

/// `max` that propagates NaN (unlike `f64::max`), so NaN bars never match.
fn nmax(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        NAN
    } else {
        a.max(b)
    }
}

/// `min` that propagates NaN (unlike `f64::min`).
fn nmin(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        NAN
    } else {
        a.min(b)
    }
}

/// OHLC view with the per-candle measurements shared by all detectors.
/// Every comparison on a NaN field is false, so NaN bars yield no signal.
struct Candles<'a> {
    o: &'a [f64],
    h: &'a [f64],
    l: &'a [f64],
    c: &'a [f64],
    /// Bars present in all four series.
    n: usize,
}

impl<'a> Candles<'a> {
    fn new(i: &[&'a [f64]]) -> Self {
        let get = |k: usize| i.get(k).copied().unwrap_or(&[]);
        let (o, h, l, c) = (get(0), get(1), get(2), get(3));
        let n = o.len().min(h.len()).min(l.len()).min(c.len());
        Candles { o, h, l, c, n }
    }

    /// (open, close) of bar `i`.
    fn oc(&self, i: usize) -> (f64, f64) {
        (self.o[i], self.c[i])
    }
    /// Real body size.
    fn body(&self, i: usize) -> f64 {
        (self.c[i] - self.o[i]).abs()
    }
    /// High-low range.
    fn range(&self, i: usize) -> f64 {
        self.h[i] - self.l[i]
    }
    /// Top of the real body.
    fn top(&self, i: usize) -> f64 {
        nmax(self.o[i], self.c[i])
    }
    /// Bottom of the real body.
    fn bottom(&self, i: usize) -> f64 {
        nmin(self.o[i], self.c[i])
    }
    fn upper(&self, i: usize) -> f64 {
        self.h[i] - self.top(i)
    }
    fn lower(&self, i: usize) -> f64 {
        self.bottom(i) - self.l[i]
    }
    /// Midpoint of the real body.
    fn mid(&self, i: usize) -> f64 {
        (self.o[i] + self.c[i]) / 2.0
    }
    fn bull(&self, i: usize) -> bool {
        self.c[i] > self.o[i]
    }
    fn bear(&self, i: usize) -> bool {
        self.c[i] < self.o[i]
    }
    /// +100 for a bullish body, -100 for a bearish one, 0 for flat / NaN.
    fn colour(&self, i: usize) -> f64 {
        if self.bull(i) {
            BULL
        } else if self.bear(i) {
            BEAR
        } else {
            NONE
        }
    }
    fn doji(&self, i: usize) -> bool {
        let rng = self.range(i);
        rng > 0.0 && self.body(i) <= DOJI_BODY_RATIO * rng
    }
    /// Prior trend going into bar `i`: close[i-1] vs close[i-TREND_LOOKBACK].
    fn downtrend(&self, i: usize) -> bool {
        i >= TREND_LOOKBACK && self.c[i - 1] < self.c[i - TREND_LOOKBACK]
    }
    fn uptrend(&self, i: usize) -> bool {
        i >= TREND_LOOKBACK && self.c[i - 1] > self.c[i - TREND_LOOKBACK]
    }
    /// Hammer / hanging-man shape: small body, long lower shadow, little upper shadow.
    fn umbrella(&self, i: usize) -> bool {
        let (rng, b) = (self.range(i), self.body(i));
        rng > 0.0 && b <= rng * 0.3 && self.lower(i) >= 2.0 * b && self.upper(i) <= b
    }
    /// Inverted-hammer / shooting-star shape.
    fn inverted_umbrella(&self, i: usize) -> bool {
        let (rng, b) = (self.range(i), self.body(i));
        rng > 0.0 && b <= rng * 0.3 && self.upper(i) >= 2.0 * b && self.lower(i) <= b
    }

    /// `out[k]` = mean body of bars `[k - AVG_BODY_PERIOD, k - 1]`; 0 ("unknown")
    /// without enough history or with a NaN in the window. Each window is summed
    /// afresh (fixed 14 terms, so still O(n)) to avoid drift from a running sum.
    fn avg_bodies(&self) -> Vec<f64> {
        let body: Vec<f64> = (0..self.n).map(|i| self.body(i)).collect();
        (0..self.n)
            .map(|k| {
                if k < AVG_BODY_PERIOD {
                    return 0.0;
                }
                let s: f64 = body[k - AVG_BODY_PERIOD..k].iter().sum();
                if s.is_nan() {
                    0.0
                } else {
                    s / AVG_BODY_PERIOD as f64
                }
            })
            .collect()
    }

    // ---- sub-patterns reused by several detectors -------------------------

    /// Marubozu on bar `i` given its average body `ab`.
    fn marubozu(&self, i: usize, ab: f64) -> f64 {
        let (rng, b) = (self.range(i), self.body(i));
        if rng > 0.0 && ab > 0.0 && b >= LONG_BODY_RATIO * ab && b >= 0.95 * rng {
            self.colour(i)
        } else {
            NONE
        }
    }

    /// Engulfing completed on bar `i` (needs `i >= 1`).
    fn engulfing(&self, i: usize) -> f64 {
        let ((o1, c1), (o2, c2)) = (self.oc(i - 1), self.oc(i));
        if self.bear(i - 1) && self.bull(i) && c2 >= o1 && o2 <= c1 {
            BULL
        } else if self.bull(i - 1) && self.bear(i) && o2 >= c1 && c2 <= o1 {
            BEAR
        } else {
            NONE
        }
    }

    /// Harami completed on bar `i` (needs `i >= 1`).
    fn harami(&self, i: usize) -> f64 {
        if self.top(i) > self.top(i - 1) || self.bottom(i) < self.bottom(i - 1) {
            return NONE;
        }
        if self.bear(i - 1) && self.bull(i) {
            BULL
        } else if self.bull(i - 1) && self.bear(i) {
            BEAR
        } else {
            NONE
        }
    }

    /// Morning star completed on bar `i` (needs `i >= 2`); `ab` = average body at bar 1.
    fn morning_star(&self, i: usize, ab: f64) -> bool {
        ab > 0.0
            && self.bear(i - 2)
            && self.body(i - 2) >= LONG_BODY_RATIO * ab
            && self.body(i - 1) <= SHORT_BODY_RATIO * ab
            && self.top(i - 1) < self.c[i - 2]
            && self.bull(i)
            && self.body(i) >= LONG_BODY_RATIO * ab
            && self.c[i] > self.mid(i - 2)
    }

    /// Evening star completed on bar `i` (needs `i >= 2`); `ab` = average body at bar 1.
    fn evening_star(&self, i: usize, ab: f64) -> bool {
        ab > 0.0
            && self.bull(i - 2)
            && self.body(i - 2) >= LONG_BODY_RATIO * ab
            && self.body(i - 1) <= SHORT_BODY_RATIO * ab
            && self.bottom(i - 1) > self.c[i - 2]
            && self.bear(i)
            && self.body(i) >= LONG_BODY_RATIO * ab
            && self.c[i] < self.mid(i - 2)
    }

    /// Hikkake completed on bar `i` (needs `i >= 4`).
    fn hikkake(&self, i: usize) -> f64 {
        let (h1, l1) = (self.h[i - 3], self.l[i - 3]);
        let (h2, l2) = (self.h[i - 2], self.l[i - 2]);
        // Bar 2 is inside bar 1.
        if !(h2 < h1 && l2 > l1) {
            return NONE;
        }
        let (c3, c4) = (self.c[i - 1], self.c[i]);
        if self.l[i - 1] < l2 && (c3 >= h2 || c4 >= h2) {
            // False break below, reclaimed above the inside bar's high.
            BULL
        } else if self.h[i - 1] > h2 && (c3 <= l2 || c4 <= l2) {
            BEAR
        } else {
            NONE
        }
    }

    /// Opposite marubozus separated by a gap, completed on bar `i` (needs `i >= 1`).
    fn kicking(&self, i: usize, ab: &[f64]) -> f64 {
        let (m1, m2) = (self.marubozu(i - 1, ab[i - 1]), self.marubozu(i, ab[i]));
        if m1 == BEAR && m2 == BULL && self.l[i] > self.h[i - 1] {
            BULL
        } else if m1 == BULL && m2 == BEAR && self.h[i] < self.l[i - 1] {
            BEAR
        } else {
            NONE
        }
    }
}

/// Evaluate `f` on every bar from `lookback` on; earlier bars are 0.
fn scan(i: &[&[f64]], lookback: usize, f: impl Fn(&Candles, usize) -> f64) -> Vec<f64> {
    let k = Candles::new(i);
    let mut out = vec![NONE; i.first().map_or(0, |s| s.len())];
    for (t, slot) in out.iter_mut().enumerate().take(k.n).skip(lookback) {
        *slot = f(&k, t);
    }
    out
}

/// Like [`scan`], with the average-body series (computed once) passed to `f`.
fn scan_avg(i: &[&[f64]], lookback: usize, f: impl Fn(&Candles, &[f64], usize) -> f64) -> Vec<f64> {
    let k = Candles::new(i);
    let ab = k.avg_bodies();
    let mut out = vec![NONE; i.first().map_or(0, |s| s.len())];
    for (t, slot) in out.iter_mut().enumerate().take(k.n).skip(lookback) {
        *slot = f(&k, &ab, t);
    }
    out
}

fn when(cond: bool, signal: f64) -> f64 {
    if cond { signal } else { NONE }
}

// ---- single-bar patterns ---------------------------------------------------

/// Doji: body very small relative to the range.
fn cdldoji(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| when(k.doji(t), BULL))
}

/// Doji with long upper and lower shadows.
fn cdllongleggeddoji(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        let rng = k.range(t);
        when(
            k.doji(t) && k.upper(t) > rng * 0.3 && k.lower(t) > rng * 0.3,
            BULL,
        )
    })
}

/// Doji with a long lower shadow and (almost) no upper shadow.
fn cdldragonflydoji(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        let rng = k.range(t);
        when(
            k.doji(t) && k.upper(t) <= rng * 0.1 && k.lower(t) >= rng * 0.6,
            BULL,
        )
    })
}

/// Doji with a long upper shadow and (almost) no lower shadow (bearish).
fn cdlgravestonedoji(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        let rng = k.range(t);
        when(
            k.doji(t) && k.lower(t) <= rng * 0.1 && k.upper(t) >= rng * 0.6,
            BEAR,
        )
    })
}

/// Long-legged doji with the body near the middle of the range.
fn cdlrickshawman(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        let centre = (k.h[t] + k.l[t]) / 2.0;
        when(
            k.doji(t) && (k.mid(t) - centre).abs() <= 0.1 * k.range(t),
            BULL,
        )
    })
}

/// Dragonfly doji with an unusually long lower shadow.
fn cdltakuri(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        let rng = k.range(t);
        when(
            k.doji(t) && k.upper(t) <= 0.05 * rng && k.lower(t) >= 0.7 * rng,
            BULL,
        )
    })
}

/// Umbrella candle in a downtrend (bullish).
fn cdlhammer(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| when(k.umbrella(t) && k.downtrend(t), BULL))
}

/// Umbrella candle in an uptrend (bearish).
fn cdlhangingman(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| when(k.umbrella(t) && k.uptrend(t), BEAR))
}

/// Inverted umbrella in a downtrend (bullish).
fn cdlinvertedhammer(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        when(k.inverted_umbrella(t) && k.downtrend(t), BULL)
    })
}

/// Inverted umbrella in an uptrend (bearish).
fn cdlshootingstar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        when(k.inverted_umbrella(t) && k.uptrend(t), BEAR)
    })
}

/// Long body with very small or no shadows; sign = body direction.
fn cdlmarubozu(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 0, |k, ab, t| k.marubozu(t, ab[t]))
}

/// Body at least `LONG_BODY_RATIO` x average; sign = body direction.
fn cdllongline(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 0, |k, ab, t| {
        when(
            ab[t] > 0.0 && k.body(t) >= LONG_BODY_RATIO * ab[t],
            k.colour(t),
        )
    })
}

/// Body at most `SHORT_BODY_RATIO` x average; sign = body direction.
fn cdlshortline(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 0, |k, ab, t| {
        when(
            ab[t] > 0.0 && k.body(t) <= SHORT_BODY_RATIO * ab[t],
            k.colour(t),
        )
    })
}

/// Small body with shadows longer than the body on both sides.
fn cdlspinningtop(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 0, |k, t| {
        let (rng, b) = (k.range(t), k.body(t));
        when(
            rng > 0.0 && b <= rng * 0.4 && k.upper(t) > b && k.lower(t) > b,
            k.colour(t),
        )
    })
}

/// Long body opening at one extreme: bull with no lower shadow / bear with no upper shadow.
fn cdlbelthold(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 0, |k, ab, t| {
        let rng = k.range(t);
        if !(ab[t] > 0.0 && rng > 0.0 && k.body(t) >= LONG_BODY_RATIO * ab[t]) {
            return NONE;
        }
        if k.bull(t) && k.lower(t) <= 0.1 * rng {
            BULL
        } else if k.bear(t) && k.upper(t) <= 0.1 * rng {
            BEAR
        } else {
            NONE
        }
    })
}

/// Long body closing at one extreme: bull closing at the high / bear closing at the low.
fn cdlclosingmarubozu(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 0, |k, ab, t| {
        let rng = k.range(t);
        if !(ab[t] > 0.0 && rng > 0.0 && k.body(t) >= LONG_BODY_RATIO * ab[t]) {
            return NONE;
        }
        if k.bull(t) && k.upper(t) <= 0.1 * rng {
            BULL
        } else if k.bear(t) && k.lower(t) <= 0.1 * rng {
            BEAR
        } else {
            NONE
        }
    })
}

/// Small body with very long upper and lower shadows.
fn cdlhighwave(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 0, |k, ab, t| {
        let (rng, b, ab) = (k.range(t), k.body(t), ab[t]);
        let shape = ab > 0.0 && rng > 0.0 && b <= SHORT_BODY_RATIO * ab;
        when(
            shape && k.upper(t) > 2.0 * b && k.lower(t) > 2.0 * b && rng > 2.0 * ab,
            k.colour(t),
        )
    })
}

// ---- two-bar patterns ------------------------------------------------------

/// Bar 2's body engulfs bar 1's opposite-colour body.
fn cdlengulfing(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 1, |k, t| k.engulfing(t))
}

/// Bar 2's body lies inside bar 1's opposite-colour body.
fn cdlharami(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 1, |k, t| k.harami(t))
}

/// Harami whose second bar is a doji.
fn cdlharamicross(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 1, |k, t| when(k.doji(t), k.harami(t)))
}

/// Long bear, then a bull opening below bar 1's low and closing above its body midpoint.
fn cdlpiercing(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        let ((o1, _), (o2, c2)) = (k.oc(t - 1), k.oc(t));
        let long_bear =
            ab[t - 1] > 0.0 && k.bear(t - 1) && k.body(t - 1) >= LONG_BODY_RATIO * ab[t - 1];
        when(
            long_bear && k.bull(t) && o2 < k.l[t - 1] && c2 > k.mid(t - 1) && c2 < o1,
            BULL,
        )
    })
}

/// Long bull, then a bear opening above bar 1's high and closing below its body midpoint.
fn cdldarkcloudcover(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        let ((o1, _), (o2, c2)) = (k.oc(t - 1), k.oc(t));
        let long_bull =
            ab[t - 1] > 0.0 && k.bull(t - 1) && k.body(t - 1) >= LONG_BODY_RATIO * ab[t - 1];
        when(
            long_bull && k.bear(t) && o2 > k.h[t - 1] && c2 < k.mid(t - 1) && c2 > o1,
            BEAR,
        )
    })
}

/// Long body followed by a doji gapping in the direction of that body.
fn cdldojistar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        let ab = ab[t - 1];
        if !(ab > 0.0 && k.body(t - 1) >= LONG_BODY_RATIO * ab && k.doji(t)) {
            return NONE;
        }
        let c1 = k.c[t - 1];
        if k.bear(t - 1) && k.top(t) < c1 {
            BULL
        } else if k.bull(t - 1) && k.bottom(t) > c1 {
            BEAR
        } else {
            NONE
        }
    })
}

/// Two bears, the second body inside the first (bullish).
fn cdlhomingpigeon(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 1, |k, t| {
        let ((o1, c1), (o2, c2)) = (k.oc(t - 1), k.oc(t));
        when(k.bear(t - 1) && k.bear(t) && o2 < o1 && c2 > c1, BULL)
    })
}

/// Bar 1 is a long bear followed by a bull that opens below its close
/// (shared setup of in-neck, on-neck and thrusting).
fn neck_setup(k: &Candles, ab: &[f64], t: usize) -> bool {
    let ab = ab[t - 1];
    ab > 0.0
        && k.body(t - 1) >= LONG_BODY_RATIO * ab
        && k.bear(t - 1)
        && k.bull(t)
        && k.o[t] < k.c[t - 1]
}

/// Long bear, then a bull closing barely into the prior body (bearish continuation).
fn cdlinneck(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        let (c1, c2) = (k.c[t - 1], k.c[t]);
        when(
            neck_setup(k, ab, t) && c2 >= c1 && c2 < c1 + 0.05 * k.body(t - 1),
            BEAR,
        )
    })
}

/// Long bear, then a bull closing at the prior low (bearish continuation).
fn cdlonneck(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        when(
            neck_setup(k, ab, t) && (k.c[t] - k.l[t - 1]).abs() <= 0.02 * k.c[t - 1],
            BEAR,
        )
    })
}

/// Long bear, then a bull closing into the lower half of the prior body (bearish continuation).
fn cdlthrusting(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        let (c1, c2) = (k.c[t - 1], k.c[t]);
        when(neck_setup(k, ab, t) && c2 > c1 && c2 < k.mid(t - 1), BEAR)
    })
}

/// Two bears with (nearly) the same close (bullish).
fn cdlmatchinglow(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 1, |k, t| {
        let (c1, c2) = (k.c[t - 1], k.c[t]);
        when(
            k.bear(t - 1) && k.bear(t) && (c1 - c2).abs() <= 0.005 * c1,
            BULL,
        )
    })
}

/// Opposite-colour bars opening at (nearly) the same price; sign = bar 2's colour.
fn cdlseparatinglines(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 1, |k, t| {
        let (o1, o2) = (k.o[t - 1], k.o[t]);
        if (o1 - o2).abs() > 0.005 * o1 {
            return NONE;
        }
        if k.bear(t - 1) && k.bull(t) {
            BULL
        } else if k.bull(t - 1) && k.bear(t) {
            BEAR
        } else {
            NONE
        }
    })
}

/// Two long opposite-colour bars closing at (nearly) the same level; sign = bar 2's colour.
fn cdlcounterattack(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        let (c1, c2, ab) = (k.c[t - 1], k.c[t], ab[t - 1]);
        if (c1 - c2).abs() > 0.005 * c1 {
            return NONE;
        }
        if !(ab > 0.0 && k.body(t - 1) >= LONG_BODY_RATIO * ab && k.body(t) >= LONG_BODY_RATIO * ab)
        {
            return NONE;
        }
        if k.bear(t - 1) && k.bull(t) {
            BULL
        } else if k.bull(t - 1) && k.bear(t) {
            BEAR
        } else {
            NONE
        }
    })
}

/// Two opposite marubozus separated by a gap; sign = bar 2's colour.
fn cdlkicking(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| k.kicking(t, ab))
}

/// Kicking where the longer marubozu sets the direction.
fn cdlkickingbylength(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 1, |k, ab, t| {
        if k.kicking(t, ab) == NONE {
            return NONE;
        }
        let longer = if k.body(t) >= k.body(t - 1) { t } else { t - 1 };
        if k.bull(longer) { BULL } else { BEAR }
    })
}

// ---- three-bar patterns ----------------------------------------------------

/// Long bear, small body gapping below its close, long bull closing above bar 1's midpoint.
fn cdlmorningstar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| when(k.morning_star(t, ab[t - 2]), BULL))
}

/// Bearish mirror of the morning star.
fn cdleveningstar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| when(k.evening_star(t, ab[t - 2]), BEAR))
}

/// Morning star whose middle bar is a doji.
fn cdlmorningdojistar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        when(k.doji(t - 1) && k.morning_star(t, ab[t - 2]), BULL)
    })
}

/// Evening star whose middle bar is a doji.
fn cdleveningdojistar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        when(k.doji(t - 1) && k.evening_star(t, ab[t - 2]), BEAR)
    })
}

/// Three bulls, each opening inside the prior body and closing higher.
fn cdl3whitesoldiers(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        let ((o1, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let bulls = k.bull(t - 2) && k.bull(t - 1) && k.bull(t);
        let stairs = c2 > c1 && c3 > c2 && o2 > o1 && o2 < c1 && o3 > o2 && o3 < c2;
        when(bulls && stairs, BULL)
    })
}

/// Three bears, each opening inside the prior body and closing lower.
fn cdl3blackcrows(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        let ((o1, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let bears = k.bear(t - 2) && k.bear(t - 1) && k.bear(t);
        let stairs = c2 < c1 && c3 < c2 && o2 < o1 && o2 > c1 && o3 < o2 && o3 > c2;
        when(bears && stairs, BEAR)
    })
}

/// Three black crows where each opens at (nearly) the prior close.
fn cdlidentical3crows(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        let ((_, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let bears = k.bear(t - 2) && k.bear(t - 1) && k.bear(t);
        let opens_at_close = (o2 - c1).abs() <= 0.005 * c1 && (o3 - c2).abs() <= 0.005 * c2;
        when(bears && c2 < c1 && c3 < c2 && opens_at_close, BEAR)
    })
}

/// Long bull, bear gapping above it, bear closing back inside bar 1's body (bearish).
fn cdl2crows(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        let ((o1, c1), (_, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let ab = ab[t - 2];
        let colours = k.bull(t - 2) && k.bear(t - 1) && k.bear(t);
        let long1 = ab > 0.0 && k.body(t - 2) >= LONG_BODY_RATIO * ab;
        when(
            long1 && colours && k.bottom(t - 1) > c1 && o3 > c2 && c3 < c1 && c3 > o1,
            BEAR,
        )
    })
}

/// Harami followed by a confirming bar in the harami's direction.
fn cdl3inside(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| confirmed(k, t, k.harami(t - 1)))
}

/// Engulfing followed by a confirming bar in the engulfing's direction.
fn cdl3outside(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| confirmed(k, t, k.engulfing(t - 1)))
}

/// `signal` (from bar `t-1`) if bar `t` has the same colour and closes beyond bar `t-1`.
fn confirmed(k: &Candles, t: usize, signal: f64) -> f64 {
    if signal == BULL && k.bull(t) && k.c[t] > k.c[t - 1] {
        BULL
    } else if signal == BEAR && k.bear(t) && k.c[t] < k.c[t - 1] {
        BEAR
    } else {
        NONE
    }
}

/// Doji isolated by gaps on both sides between two opposite-colour bars.
fn cdlabandonedbaby(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        if !k.doji(t - 1) {
            return NONE;
        }
        if k.bear(t - 2) && k.h[t - 1] < k.l[t - 2] && k.bull(t) && k.l[t] > k.h[t - 1] {
            BULL
        } else if k.bull(t - 2) && k.l[t - 1] > k.h[t - 2] && k.bear(t) && k.h[t] < k.l[t - 1] {
            BEAR
        } else {
            NONE
        }
    })
}

/// Two long rising bulls followed by a short third bull (bearish).
fn cdlstalledpattern(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        let ((o1, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let ab = ab[t - 2];
        let bulls = k.bull(t - 2) && k.bull(t - 1) && k.bull(t);
        let rising = c2 > c1 && c3 > c2 && o2 > o1 && o3 > o2;
        let sizes = ab > 0.0
            && k.body(t - 2) >= LONG_BODY_RATIO * ab
            && k.body(t - 1) >= LONG_BODY_RATIO * ab
            && k.body(t) <= SHORT_BODY_RATIO * ab;
        when(bulls && rising && sizes, BEAR)
    })
}

/// Bear, bull trading above bar 1's close, bear closing at bar 1's close (bullish).
fn cdlsticksandwich(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        let (c1, c3) = (k.c[t - 2], k.c[t]);
        let colours = k.bear(t - 2) && k.bull(t - 1) && k.bear(t);
        when(
            colours && (c1 - c3).abs() <= 0.005 * c1 && k.l[t - 1] > c1,
            BULL,
        )
    })
}

/// Three dojis; bullish if the middle one sits below both neighbours, bearish if above.
fn cdltristar(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        if !(k.doji(t - 2) && k.doji(t - 1) && k.doji(t)) {
            return NONE;
        }
        let (left, mid, right) = (k.mid(t - 2), k.mid(t - 1), k.mid(t));
        if mid < left && mid < right {
            BULL
        } else if mid > left && mid > right {
            BEAR
        } else {
            NONE
        }
    })
}

/// Long bear, hammer-like bear making a new low, small bull closing below bar 2's close.
fn cdlunique3river(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        let ab = ab[t - 2];
        let bar1 = ab > 0.0 && k.bear(t - 2) && k.body(t - 2) >= LONG_BODY_RATIO * ab;
        let b2 = k.body(t - 1);
        let bar2 = k.bear(t - 1)
            && k.l[t - 1] < k.l[t - 2]
            && k.lower(t - 1) > 2.0 * b2
            && k.upper(t - 1) <= b2;
        let bar3 = k.bull(t) && k.body(t) <= SHORT_BODY_RATIO * ab && k.c[t] < k.c[t - 1];
        when(bar1 && bar2 && bar3, BULL)
    })
}

/// Long bull, bear gapping above it, larger bear engulfing bar 2 but holding the gap (bearish).
fn cdlupsidegap2crows(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        let ((_, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let ab = ab[t - 2];
        let bar1 = ab > 0.0 && k.bull(t - 2) && k.body(t - 2) >= LONG_BODY_RATIO * ab;
        let bar2 = k.bear(t - 1) && k.bottom(t - 1) > c1;
        let bar3 = k.bear(t) && o3 > o2 && c3 < c2 && c3 > c1;
        when(bar1 && bar2 && bar3, BEAR)
    })
}

/// Two same-colour bars with a gap, then an opposite bar opening in bar 2's body
/// and closing inside the gap. Sign = trend direction.
fn cdltasukigap(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        let ((_, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let up = k.bull(t - 2) && k.bull(t - 1) && k.l[t - 1] > k.h[t - 2];
        let down = k.bear(t - 2) && k.bear(t - 1) && k.h[t - 1] < k.l[t - 2];
        if up && k.bear(t) && o3 > o2 && o3 < c2 && c3 < o2 && c3 > c1 {
            BULL
        } else if down && k.bull(t) && o3 < o2 && o3 > c2 && c3 > o2 && c3 < c1 {
            BEAR
        } else {
            NONE
        }
    })
}

/// After a gap, two similar bulls opening at (nearly) the same price. Sign = gap direction.
fn cdlgapsidesidewhite(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 2, |k, t| {
        let (o2, o3) = (k.o[t - 1], k.o[t]);
        let (b2, b3) = (k.body(t - 1), k.body(t));
        let side_by_side = k.bull(t) && (o3 - o2).abs() <= 0.01 * o2 && (b2 - b3).abs() <= 0.3 * b2;
        if !side_by_side {
            return NONE;
        }
        if k.bull(t - 2) && k.bull(t - 1) && k.l[t - 1] > k.h[t - 2] {
            BULL
        } else if k.bear(t - 2) && k.bear(t - 1) && k.h[t - 1] < k.l[t - 2] {
            BEAR
        } else {
            NONE
        }
    })
}

/// Three bulls losing momentum: shrinking bodies with a notable upper shadow (bearish).
fn cdladvanceblock(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        let ((o1, c1), (o2, c2), (o3, c3)) = (k.oc(t - 2), k.oc(t - 1), k.oc(t));
        let ab = ab[t - 2];
        let bulls = k.bull(t - 2) && k.bull(t - 1) && k.bull(t);
        let stairs = o2 > o1 && o2 < c1 && c2 > c1 && o3 > o2 && o3 < c2 && c3 > c2;
        let (b1, b2, b3) = (k.body(t - 2), k.body(t - 1), k.body(t));
        let shrinking = b2 < b1 && b3 < b2 && ab > 0.0 && b1 >= LONG_BODY_RATIO * ab;
        let exhausted = k.upper(t) > b3 * 0.3 || k.upper(t - 1) > b2 * 0.3;
        when(bulls && stairs && shrinking && exhausted, BEAR)
    })
}

/// Three bears: long with a long lower shadow, a smaller one inside it, then a
/// short shadowless one inside bar 2's range (bullish).
fn cdl3starsinsouth(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 2, |k, ab, t| {
        let ab = ab[t - 2];
        let (b1, b2, b3) = (k.body(t - 2), k.body(t - 1), k.body(t));
        let bears = k.bear(t - 2) && k.bear(t - 1) && k.bear(t);
        let bar1 = ab > 0.0 && b1 >= LONG_BODY_RATIO * ab && k.lower(t - 2) > b1 * 0.3;
        let bar2 = b2 < b1 && k.l[t - 1] > k.l[t - 2] && k.h[t - 1] < k.o[t - 2];
        let bar3 = b3 <= SHORT_BODY_RATIO * ab
            && k.upper(t) <= 0.05 * b3
            && k.lower(t) <= 0.05 * b3
            && k.h[t] < k.h[t - 1]
            && k.l[t] > k.l[t - 1];
        when(bears && bar1 && bar2 && bar3, BULL)
    })
}

// ---- four- and five-bar patterns -------------------------------------------

/// Three bars closing progressively one way, then an opposite bar engulfing all three.
fn cdl3linestrike(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 3, |k, t| {
        let ((o1, c1), c2, c3, (o4, c4)) = (k.oc(t - 3), k.c[t - 2], k.c[t - 1], k.oc(t));
        let bears = k.bear(t - 3) && k.bear(t - 2) && k.bear(t - 1) && c2 < c1 && c3 < c2;
        let bulls = k.bull(t - 3) && k.bull(t - 2) && k.bull(t - 1) && c2 > c1 && c3 > c2;
        if bears && k.bull(t) && o4 < c3 && c4 > o1 {
            BULL
        } else if bulls && k.bear(t) && o4 > c3 && c4 < o1 {
            BEAR
        } else {
            NONE
        }
    })
}

/// Two black marubozus, a bear whose upper shadow pokes above bar 2's high, then
/// a bear engulfing bar 3's whole range (bullish).
fn cdlconcealbabyswall(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 3, |k, ab, t| {
        let marubozus =
            k.marubozu(t - 3, ab[t - 3]) == BEAR && k.marubozu(t - 2, ab[t - 2]) == BEAR;
        let bar3 = k.bear(t - 1) && k.upper(t - 1) > 0.0 && k.h[t - 1] > k.h[t - 2];
        let bar4 = k.bear(t) && k.o[t] > k.h[t - 1] && k.c[t] < k.l[t - 1];
        when(marubozus && bar3 && bar4, BULL)
    })
}

/// Inside bar followed by a false breakout that reverses.
fn cdlhikkake(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 4, |k, t| k.hikkake(t))
}

/// Hikkake confirmed by the close five bars back (prior move against the signal).
fn cdlhikkakemod(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 5, |k, t| {
        let (hk, before, c1) = (k.hikkake(t), k.c[t - 5], k.c[t - 3]);
        when(
            (hk == BULL && before > c1) || (hk == BEAR && before < c1),
            hk,
        )
    })
}

/// Long bar, gap, three bars continuing the move, then an opposite bar closing
/// back inside bar 2's body. Sign = reversal direction.
fn cdlbreakaway(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 4, |k, ab, t| {
        let ab = ab[t - 4];
        if !(ab > 0.0 && k.body(t - 4) >= LONG_BODY_RATIO * ab) {
            return NONE;
        }
        let ((o2, c2), c3, c4, c5) = (k.oc(t - 3), k.c[t - 2], k.c[t - 1], k.c[t]);
        let bears = k.bear(t - 4) && k.bear(t - 3) && k.bear(t - 2) && k.bear(t - 1);
        let bulls = k.bull(t - 4) && k.bull(t - 3) && k.bull(t - 2) && k.bull(t - 1);
        if bears && k.h[t - 3] < k.l[t - 4] && c4 < c3 && c3 < c2 && k.bull(t) && c5 > c2 && c5 < o2
        {
            BULL
        } else if bulls
            && k.l[t - 3] > k.h[t - 4]
            && c4 > c3
            && c3 > c2
            && k.bear(t)
            && c5 < c2
            && c5 > o2
        {
            BEAR
        } else {
            NONE
        }
    })
}

/// Four bears with falling closes (first three with falling opens), the fourth
/// with an upper shadow, then a bull opening above bar 4's body.
fn cdlladderbottom(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 4, |k, t| {
        let ((o1, c1), (o2, c2), (o3, c3), c4) =
            (k.oc(t - 4), k.oc(t - 3), k.oc(t - 2), k.c[t - 1]);
        let bears = k.bear(t - 4) && k.bear(t - 3) && k.bear(t - 2) && k.bear(t - 1);
        let ladder = o2 < o1 && o3 < o2 && c2 < c1 && c3 < c2 && c4 < c3;
        when(
            bears && ladder && k.upper(t - 1) > 0.0 && k.bull(t) && k.o[t] > k.top(t - 1),
            BULL,
        )
    })
}

/// Long bull, three bears holding above bar 1's open, long bull closing above bar 1's close.
fn cdlmathold(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 4, |k, ab, t| {
        let ab = ab[t - 4];
        let floor = k.o[t - 4];
        let long_bulls = ab > 0.0
            && k.bull(t - 4)
            && k.body(t - 4) >= LONG_BODY_RATIO * ab
            && k.bull(t)
            && k.body(t) >= LONG_BODY_RATIO * ab;
        let bears = k.bear(t - 3) && k.bear(t - 2) && k.bear(t - 1);
        let held = k.l[t - 3] > floor && k.l[t - 2] > floor && k.l[t - 1] > floor;
        when(long_bulls && bears && held && k.c[t] > k.c[t - 4], BULL)
    })
}

/// Long bar, three opposite bars drifting against it inside its range, then a
/// long bar resuming the move beyond bar 1's close.
fn cdlrisefall3methods(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan_avg(i, 4, |k, ab, t| {
        let ab = ab[t - 4];
        if !(ab > 0.0 && k.body(t - 4) >= LONG_BODY_RATIO * ab && k.body(t) >= LONG_BODY_RATIO * ab)
        {
            return NONE;
        }
        let (h1, l1) = (k.h[t - 4], k.l[t - 4]);
        if !(t - 3..t).all(|j| k.h[j] < h1 && k.l[j] > l1) {
            return NONE;
        }
        let (c1, c2, c3, c4, c5) = (k.c[t - 4], k.c[t - 3], k.c[t - 2], k.c[t - 1], k.c[t]);
        let rise = k.bull(t - 4)
            && k.bull(t)
            && c5 > c1
            && (t - 3..t).all(|j| k.bear(j))
            && c2 > c3
            && c3 > c4;
        let fall = k.bear(t - 4)
            && k.bear(t)
            && c5 < c1
            && (t - 3..t).all(|j| k.bull(j))
            && c2 < c3
            && c3 < c4;
        if rise {
            BULL
        } else if fall {
            BEAR
        } else {
            NONE
        }
    })
}

/// Three same-colour bars with a gap before the third, an opposite bar closing
/// into the gap, then a bar resuming the trend beyond bar 3's extreme.
fn cdlxsidegap3methods(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    scan(i, 4, |k, t| {
        let (c2, (o3, c3), (o4, c4), c5) = (k.c[t - 3], k.oc(t - 2), k.oc(t - 1), k.c[t]);
        let bulls = k.bull(t - 4) && k.bull(t - 3) && k.bull(t - 2) && k.l[t - 2] > k.h[t - 3];
        let bears = k.bear(t - 4) && k.bear(t - 3) && k.bear(t - 2) && k.h[t - 2] < k.l[t - 3];
        if bulls && k.bear(t - 1) && o4 > c3 && c4 < o3 && c4 > c2 && k.bull(t) && c5 > k.h[t - 2] {
            BULL
        } else if bears
            && k.bull(t - 1)
            && o4 < c3
            && c4 > o3
            && c4 < c2
            && k.bear(t)
            && c5 < k.l[t - 2]
        {
            BEAR
        } else {
            NONE
        }
    })
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        cdl2crows,
        "candlestick",
        "Two Crows",
        [open, high, low, close],
        []
    ),
    ind!(
        cdl3blackcrows,
        "candlestick",
        "Three Black Crows",
        [open, high, low, close],
        []
    ),
    ind!(
        cdl3inside,
        "candlestick",
        "Three Inside Up/Down",
        [open, high, low, close],
        []
    ),
    ind!(
        cdl3linestrike,
        "candlestick",
        "Three Line Strike",
        [open, high, low, close],
        []
    ),
    ind!(
        cdl3outside,
        "candlestick",
        "Three Outside Up/Down",
        [open, high, low, close],
        []
    ),
    ind!(
        cdl3starsinsouth,
        "candlestick",
        "Three Stars in the South",
        [open, high, low, close],
        []
    ),
    ind!(
        cdl3whitesoldiers,
        "candlestick",
        "Three White Soldiers",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlabandonedbaby,
        "candlestick",
        "Abandoned Baby",
        [open, high, low, close],
        []
    ),
    ind!(
        cdladvanceblock,
        "candlestick",
        "Advance Block",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlbelthold,
        "candlestick",
        "Belt-hold",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlbreakaway,
        "candlestick",
        "Breakaway",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlclosingmarubozu,
        "candlestick",
        "Closing Marubozu",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlconcealbabyswall,
        "candlestick",
        "Concealing Baby Swallow",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlcounterattack,
        "candlestick",
        "Counterattack",
        [open, high, low, close],
        []
    ),
    ind!(
        cdldarkcloudcover,
        "candlestick",
        "Dark Cloud Cover",
        [open, high, low, close],
        []
    ),
    ind!(cdldoji, "candlestick", "Doji", [open, high, low, close], []),
    ind!(
        cdldojistar,
        "candlestick",
        "Doji Star",
        [open, high, low, close],
        []
    ),
    ind!(
        cdldragonflydoji,
        "candlestick",
        "Dragonfly Doji",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlengulfing,
        "candlestick",
        "Engulfing",
        [open, high, low, close],
        []
    ),
    ind!(
        cdleveningdojistar,
        "candlestick",
        "Evening Doji Star",
        [open, high, low, close],
        []
    ),
    ind!(
        cdleveningstar,
        "candlestick",
        "Evening Star",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlgapsidesidewhite,
        "candlestick",
        "Gap Side-by-Side White",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlgravestonedoji,
        "candlestick",
        "Gravestone Doji",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlhammer,
        "candlestick",
        "Hammer",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlhangingman,
        "candlestick",
        "Hanging Man",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlharami,
        "candlestick",
        "Harami",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlharamicross,
        "candlestick",
        "Harami Cross",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlhighwave,
        "candlestick",
        "High-Wave",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlhikkake,
        "candlestick",
        "Hikkake",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlhikkakemod,
        "candlestick",
        "Hikkake Modified",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlhomingpigeon,
        "candlestick",
        "Homing Pigeon",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlidentical3crows,
        "candlestick",
        "Identical Three Crows",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlinneck,
        "candlestick",
        "In-Neck",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlinvertedhammer,
        "candlestick",
        "Inverted Hammer",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlkicking,
        "candlestick",
        "Kicking",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlkickingbylength,
        "candlestick",
        "Kicking by Length",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlladderbottom,
        "candlestick",
        "Ladder Bottom",
        [open, high, low, close],
        []
    ),
    ind!(
        cdllongleggeddoji,
        "candlestick",
        "Long-Legged Doji",
        [open, high, low, close],
        []
    ),
    ind!(
        cdllongline,
        "candlestick",
        "Long Line",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlmarubozu,
        "candlestick",
        "Marubozu",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlmatchinglow,
        "candlestick",
        "Matching Low",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlmathold,
        "candlestick",
        "Mat Hold",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlmorningdojistar,
        "candlestick",
        "Morning Doji Star",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlmorningstar,
        "candlestick",
        "Morning Star",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlonneck,
        "candlestick",
        "On-Neck",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlpiercing,
        "candlestick",
        "Piercing",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlrickshawman,
        "candlestick",
        "Rickshaw Man",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlrisefall3methods,
        "candlestick",
        "Rising/Falling Three Methods",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlseparatinglines,
        "candlestick",
        "Separating Lines",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlshootingstar,
        "candlestick",
        "Shooting Star",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlshortline,
        "candlestick",
        "Short Line",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlspinningtop,
        "candlestick",
        "Spinning Top",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlstalledpattern,
        "candlestick",
        "Stalled Pattern",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlsticksandwich,
        "candlestick",
        "Stick Sandwich",
        [open, high, low, close],
        []
    ),
    ind!(
        cdltakuri,
        "candlestick",
        "Takuri",
        [open, high, low, close],
        []
    ),
    ind!(
        cdltasukigap,
        "candlestick",
        "Tasuki Gap",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlthrusting,
        "candlestick",
        "Thrusting",
        [open, high, low, close],
        []
    ),
    ind!(
        cdltristar,
        "candlestick",
        "Tristar",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlunique3river,
        "candlestick",
        "Unique Three River",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlupsidegap2crows,
        "candlestick",
        "Upside Gap Two Crows",
        [open, high, low, close],
        []
    ),
    ind!(
        cdlxsidegap3methods,
        "candlestick",
        "Up/Down-side Gap Three Methods",
        [open, high, low, close],
        []
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    type Bar = [f64; 4]; // open, high, low, close
    type Pattern = fn(&[&[f64]], &[f64]) -> Vec<f64>;

    fn run(f: Pattern, bars: &[Bar]) -> Vec<f64> {
        let col = |k: usize| bars.iter().map(|b| b[k]).collect::<Vec<f64>>();
        let (o, h, l, c) = (col(0), col(1), col(2), col(3));
        let out = f(&[&o, &h, &l, &c], &[]);
        assert_eq!(out.len(), bars.len());
        out
    }

    /// Signal on the last bar.
    fn last(f: Pattern, bars: &[Bar]) -> f64 {
        *run(f, bars).last().expect("bars")
    }

    /// 14 alternating bars with body 1 (so the average body is 1), then `tail`.
    fn after_history(tail: &[Bar]) -> Vec<Bar> {
        let mut bars: Vec<Bar> = (0..AVG_BODY_PERIOD)
            .map(|k| {
                if k % 2 == 0 {
                    [100.0, 101.5, 99.5, 101.0]
                } else {
                    [101.0, 101.5, 99.5, 100.0]
                }
            })
            .collect();
        bars.extend_from_slice(tail);
        bars
    }

    /// Five falling (or rising) bars so the next bar sees a down (up) trend, then `bar`.
    fn after_trend(up: bool, bar: Bar) -> Vec<Bar> {
        let mut bars: Vec<Bar> = (0..5)
            .map(|k| {
                let k = k as f64;
                if up {
                    [100.0 + k, 101.2 + k, 99.8 + k, 101.0 + k]
                } else {
                    [110.0 - k, 110.2 - k, 108.8 - k, 109.0 - k]
                }
            })
            .collect();
        bars.push(bar);
        bars
    }

    #[test]
    fn doji_family() {
        assert_eq!(last(cdldoji, &[[100.0, 101.0, 99.0, 100.05]]), 100.0);
        assert_eq!(last(cdldoji, &[[100.0, 101.0, 99.0, 100.5]]), 0.0); // body too big
        assert_eq!(last(cdldoji, &[[100.0, 100.0, 100.0, 100.0]]), 0.0); // no range

        let dragonfly = [[100.0, 100.05, 98.0, 100.0]];
        assert_eq!(last(cdldragonflydoji, &dragonfly), 100.0);
        assert_eq!(last(cdltakuri, &dragonfly), 100.0);
        assert_eq!(last(cdlgravestonedoji, &dragonfly), 0.0);
        assert_eq!(last(cdllongleggeddoji, &dragonfly), 0.0);

        let gravestone = [[100.0, 102.0, 99.95, 100.0]];
        assert_eq!(last(cdlgravestonedoji, &gravestone), -100.0);
        assert_eq!(last(cdldragonflydoji, &gravestone), 0.0);

        let long_legged = [[100.0, 101.0, 99.0, 100.05]];
        assert_eq!(last(cdllongleggeddoji, &long_legged), 100.0);
        assert_eq!(last(cdlrickshawman, &long_legged), 100.0);
        assert_eq!(last(cdlrickshawman, &dragonfly), 0.0); // body far from the middle
    }

    #[test]
    fn hammer_and_hanging_man() {
        let umbrella = [104.8, 105.0, 102.0, 105.0];
        let down = after_trend(false, umbrella);
        assert_eq!(last(cdlhammer, &down), 100.0);
        assert_eq!(last(cdlhangingman, &down), 0.0);
        assert_eq!(last(cdlinvertedhammer, &down), 0.0);

        let up = after_trend(true, umbrella);
        assert_eq!(last(cdlhammer, &up), 0.0); // right shape, wrong trend
        assert_eq!(last(cdlhangingman, &up), -100.0);

        // big body: not an umbrella
        assert_eq!(
            last(cdlhammer, &after_trend(false, [103.0, 105.0, 102.0, 105.0])),
            0.0
        );
        // no trend history yet
        assert_eq!(last(cdlhammer, &[umbrella]), 0.0);
    }

    #[test]
    fn shooting_star_and_inverted_hammer() {
        let star = [105.2, 108.0, 105.0, 105.0];
        let up = after_trend(true, star);
        assert_eq!(last(cdlshootingstar, &up), -100.0);
        assert_eq!(last(cdlinvertedhammer, &up), 0.0);
        assert_eq!(last(cdlhangingman, &up), 0.0);

        let down = after_trend(false, star);
        assert_eq!(last(cdlshootingstar, &down), 0.0); // wrong trend
        assert_eq!(last(cdlinvertedhammer, &down), 100.0);

        // long lower shadow as well: not a shooting star
        assert_eq!(
            last(
                cdlshootingstar,
                &after_trend(true, [105.2, 108.0, 102.0, 105.0])
            ),
            0.0
        );
    }

    #[test]
    fn engulfing_bull_and_bear() {
        let bull = [[101.0, 101.5, 99.5, 100.0], [99.5, 102.0, 99.0, 101.5]];
        assert_eq!(run(cdlengulfing, &bull), vec![0.0, 100.0]);
        let bear = [[100.0, 101.5, 99.5, 101.0], [101.5, 102.0, 99.0, 99.5]];
        assert_eq!(run(cdlengulfing, &bear), vec![0.0, -100.0]);
        // second body does not reach below the first close
        assert_eq!(
            last(
                cdlengulfing,
                &[[101.0, 101.5, 99.5, 100.0], [100.5, 102.0, 99.0, 101.5]]
            ),
            0.0
        );
        // same colour
        assert_eq!(
            last(
                cdlengulfing,
                &[[100.0, 101.5, 99.5, 101.0], [99.5, 102.0, 99.0, 101.5]]
            ),
            0.0
        );
    }

    #[test]
    fn harami_and_cross() {
        let bull = [[103.0, 103.5, 99.5, 100.0], [101.0, 102.2, 100.8, 102.0]];
        assert_eq!(last(cdlharami, &bull), 100.0);
        assert_eq!(last(cdlharamicross, &bull), 0.0); // second bar is not a doji
        let bear = [[100.0, 103.5, 99.5, 103.0], [102.0, 102.2, 100.8, 101.0]];
        assert_eq!(last(cdlharami, &bear), -100.0);
        // second body pokes out of the first
        assert_eq!(
            last(
                cdlharami,
                &[[103.0, 103.5, 99.5, 100.0], [101.0, 103.7, 100.8, 103.5]]
            ),
            0.0
        );

        let cross = [[103.0, 103.5, 99.5, 100.0], [101.5, 102.5, 100.5, 101.55]];
        assert_eq!(last(cdlharamicross, &cross), 100.0);
    }

    #[test]
    fn three_inside_and_outside() {
        let inside_up = [
            [103.0, 103.5, 99.5, 100.0],
            [101.0, 102.2, 100.8, 102.0],
            [102.0, 104.0, 101.9, 103.8],
        ];
        assert_eq!(last(cdl3inside, &inside_up), 100.0);
        let unconfirmed = [
            [103.0, 103.5, 99.5, 100.0],
            [101.0, 102.2, 100.8, 102.0],
            [101.5, 102.0, 101.0, 101.9],
        ];
        assert_eq!(last(cdl3inside, &unconfirmed), 0.0);

        let outside_down = [
            [100.0, 101.5, 99.5, 101.0],
            [101.5, 102.0, 99.0, 99.5],
            [99.4, 99.6, 98.0, 98.2],
        ];
        assert_eq!(last(cdl3outside, &outside_down), -100.0);
        assert_eq!(last(cdl3inside, &outside_down), 0.0);
    }

    #[test]
    fn morning_star() {
        let star = [
            [105.0, 105.2, 100.8, 101.0],
            [100.5, 100.7, 100.0, 100.3],
            [100.6, 104.7, 100.5, 104.5],
        ];
        let bars = after_history(&star);
        assert_eq!(last(cdlmorningstar, &bars), 100.0);
        assert_eq!(
            run(cdlmorningstar, &bars)
                .iter()
                .filter(|v| **v != 0.0)
                .count(),
            1
        );
        assert_eq!(last(cdlmorningdojistar, &bars), 0.0); // middle bar is not a doji
        assert_eq!(last(cdleveningstar, &bars), 0.0);

        // third bar fails to close above the midpoint of the first
        let weak = [star[0], star[1], [100.6, 102.7, 100.5, 102.5]];
        assert_eq!(last(cdlmorningstar, &after_history(&weak)), 0.0);
        // middle bar does not gap below the first close
        let no_gap = [star[0], [101.2, 101.4, 100.9, 101.0], star[2]];
        assert_eq!(last(cdlmorningstar, &after_history(&no_gap)), 0.0);
        // without 14 bars of history the body lengths cannot be judged
        assert_eq!(last(cdlmorningstar, &star), 0.0);

        let doji_star = [star[0], [100.5, 100.9, 100.1, 100.52], star[2]];
        assert_eq!(last(cdlmorningdojistar, &after_history(&doji_star)), 100.0);
    }

    #[test]
    fn evening_star() {
        let star = [
            [101.0, 105.2, 100.8, 105.0],
            [105.5, 106.0, 105.3, 105.7],
            [105.4, 105.5, 101.3, 101.5],
        ];
        let bars = after_history(&star);
        assert_eq!(last(cdleveningstar, &bars), -100.0);
        assert_eq!(last(cdleveningdojistar, &bars), 0.0);
        assert_eq!(last(cdlmorningstar, &bars), 0.0);

        // third bar closes above the midpoint of the first
        let weak = [star[0], star[1], [105.4, 105.5, 103.3, 103.5]];
        assert_eq!(last(cdleveningstar, &after_history(&weak)), 0.0);

        let doji_star = [star[0], [105.5, 105.9, 105.1, 105.52], star[2]];
        assert_eq!(last(cdleveningdojistar, &after_history(&doji_star)), -100.0);
    }

    #[test]
    fn three_white_soldiers() {
        let soldiers = [
            [100.0, 102.1, 99.9, 102.0],
            [101.0, 104.1, 100.9, 104.0],
            [103.0, 106.1, 102.9, 106.0],
        ];
        assert_eq!(run(cdl3whitesoldiers, &soldiers), vec![0.0, 0.0, 100.0]);
        assert_eq!(last(cdl3blackcrows, &soldiers), 0.0);
        // third bar opens above the second body instead of inside it
        let gap = [soldiers[0], soldiers[1], [104.5, 106.1, 104.4, 106.0]];
        assert_eq!(last(cdl3whitesoldiers, &gap), 0.0);
        // third bar closes lower
        let fade = [soldiers[0], soldiers[1], [103.0, 104.0, 102.9, 103.5]];
        assert_eq!(last(cdl3whitesoldiers, &fade), 0.0);
    }

    #[test]
    fn three_black_crows() {
        let crows = [
            [106.0, 106.1, 103.9, 104.0],
            [105.0, 105.1, 101.9, 102.0],
            [103.0, 103.1, 99.9, 100.0],
        ];
        assert_eq!(run(cdl3blackcrows, &crows), vec![0.0, 0.0, -100.0]);
        assert_eq!(last(cdl3whitesoldiers, &crows), 0.0);
        // third bar opens below the second body
        let gap = [crows[0], crows[1], [101.5, 101.6, 99.9, 100.0]];
        assert_eq!(last(cdl3blackcrows, &gap), 0.0);

        // identical crows open at the prior close instead
        let identical = [
            [106.0, 106.1, 103.9, 104.0],
            [104.0, 104.1, 101.9, 102.0],
            [102.0, 102.1, 99.9, 100.0],
        ];
        assert_eq!(last(cdlidentical3crows, &identical), -100.0);
        assert_eq!(last(cdl3blackcrows, &identical), 0.0);
        assert_eq!(last(cdlidentical3crows, &crows), 0.0);
    }

    #[test]
    fn piercing() {
        let bars = after_history(&[[105.0, 105.2, 100.8, 101.0], [100.5, 104.0, 100.4, 103.5]]);
        assert_eq!(last(cdlpiercing, &bars), 100.0);
        // closes below the midpoint of the first body
        let shallow = after_history(&[[105.0, 105.2, 100.8, 101.0], [100.5, 103.0, 100.4, 102.5]]);
        assert_eq!(last(cdlpiercing, &shallow), 0.0);
        // opens inside the first bar's range
        let no_gap = after_history(&[[105.0, 105.2, 100.8, 101.0], [100.9, 104.0, 100.4, 103.5]]);
        assert_eq!(last(cdlpiercing, &no_gap), 0.0);
    }

    #[test]
    fn dark_cloud_cover() {
        let bars = after_history(&[[101.0, 105.2, 100.8, 105.0], [105.5, 105.6, 102.0, 102.5]]);
        assert_eq!(last(cdldarkcloudcover, &bars), -100.0);
        assert_eq!(last(cdlpiercing, &bars), 0.0);
        // closes above the midpoint of the first body
        let shallow = after_history(&[[101.0, 105.2, 100.8, 105.0], [105.5, 105.6, 103.0, 103.5]]);
        assert_eq!(last(cdldarkcloudcover, &shallow), 0.0);
        // first bar is not long
        let short = after_history(&[[101.0, 102.2, 100.8, 102.0], [102.5, 102.6, 101.1, 101.3]]);
        assert_eq!(last(cdldarkcloudcover, &short), 0.0);
    }

    #[test]
    fn marubozu_family() {
        let white = after_history(&[[100.0, 103.0, 100.0, 103.0]]);
        assert_eq!(last(cdlmarubozu, &white), 100.0);
        assert_eq!(last(cdlclosingmarubozu, &white), 100.0);
        assert_eq!(last(cdlbelthold, &white), 100.0);
        assert_eq!(last(cdllongline, &white), 100.0);
        assert_eq!(last(cdlshortline, &white), 0.0);

        let black = after_history(&[[103.0, 103.0, 100.0, 100.0]]);
        assert_eq!(last(cdlmarubozu, &black), -100.0);

        // long body but with shadows on both ends
        let shadows = after_history(&[[100.0, 104.0, 99.0, 103.0]]);
        assert_eq!(last(cdlmarubozu, &shadows), 0.0);
        assert_eq!(last(cdllongline, &shadows), 100.0);
        // shadowless but not long
        let small = after_history(&[[100.0, 100.4, 100.0, 100.4]]);
        assert_eq!(last(cdlmarubozu, &small), 0.0);
        assert_eq!(last(cdlshortline, &small), 100.0);
        // no history: length cannot be judged
        assert_eq!(last(cdlmarubozu, &[[100.0, 103.0, 100.0, 103.0]]), 0.0);

        // opens at the low, long upper shadow: belt hold only
        let belt = after_history(&[[100.0, 104.0, 100.0, 103.0]]);
        assert_eq!(last(cdlbelthold, &belt), 100.0);
        assert_eq!(last(cdlclosingmarubozu, &belt), 0.0);
    }

    #[test]
    fn kicking() {
        let up = after_history(&[[103.0, 103.0, 100.0, 100.0], [104.0, 107.0, 104.0, 107.0]]);
        assert_eq!(last(cdlkicking, &up), 100.0);
        assert_eq!(last(cdlkickingbylength, &up), 100.0);
        // the longer (first, bearish) marubozu decides "by length"
        let long_first =
            after_history(&[[105.0, 105.0, 100.0, 100.0], [106.0, 109.0, 106.0, 109.0]]);
        assert_eq!(last(cdlkicking, &long_first), 100.0);
        assert_eq!(last(cdlkickingbylength, &long_first), -100.0);
        // no gap between the two
        let no_gap = after_history(&[[103.0, 103.0, 100.0, 100.0], [102.0, 105.0, 102.0, 105.0]]);
        assert_eq!(last(cdlkicking, &no_gap), 0.0);
    }

    #[test]
    fn spinning_top_and_high_wave() {
        assert_eq!(last(cdlspinningtop, &[[100.0, 101.0, 99.0, 100.3]]), 100.0);
        assert_eq!(last(cdlspinningtop, &[[100.3, 101.0, 99.0, 100.0]]), -100.0);
        assert_eq!(last(cdlspinningtop, &[[100.0, 101.0, 99.9, 100.9]]), 0.0);

        let wave = after_history(&[[100.0, 101.5, 98.9, 100.3]]);
        assert_eq!(last(cdlhighwave, &wave), 100.0);
        let narrow = after_history(&[[100.0, 100.9, 99.4, 100.3]]);
        assert_eq!(last(cdlhighwave, &narrow), 0.0); // range not above 2x average body
    }

    #[test]
    fn hikkake() {
        let pad = [100.0, 101.0, 99.0, 100.0];
        let bars = [
            pad,
            [100.0, 105.0, 95.0, 101.0],
            [100.0, 103.0, 97.0, 100.5], // inside bar
            [98.0, 99.0, 96.0, 97.5],    // false break below
            [98.0, 104.0, 97.8, 103.5],  // reclaim above the inside bar's high
        ];
        assert_eq!(last(cdlhikkake, &bars), 100.0);
        let mut failed = bars;
        failed[4] = [98.0, 102.0, 97.8, 101.5];
        assert_eq!(last(cdlhikkake, &failed), 0.0);
        let mut not_inside = bars;
        not_inside[2] = [100.0, 106.0, 97.0, 100.5];
        assert_eq!(last(cdlhikkake, &not_inside), 0.0);

        // modified: needs the close five bars back above bar 1's close (101)
        let with_prior = |c: f64| {
            let mut v = vec![[c, c + 1.0, c - 1.0, c]];
            v.extend_from_slice(&bars);
            v
        };
        assert_eq!(last(cdlhikkakemod, &with_prior(104.0)), 100.0);
        assert_eq!(last(cdlhikkakemod, &with_prior(99.0)), 0.0);
    }

    #[test]
    fn tristar_and_abandoned_baby() {
        let doji = |m: f64| [m, m + 1.0, m - 1.0, m + 0.05];
        assert_eq!(
            last(cdltristar, &[doji(100.0), doji(98.0), doji(100.5)]),
            100.0
        );
        assert_eq!(
            last(cdltristar, &[doji(100.0), doji(102.0), doji(100.5)]),
            -100.0
        );
        assert_eq!(
            last(cdltristar, &[doji(100.0), doji(101.0), doji(102.0)]),
            0.0
        );

        let baby = [
            [105.0, 105.2, 101.8, 102.0],
            [100.0, 100.5, 99.5, 100.02],
            [101.0, 104.0, 100.9, 103.8],
        ];
        assert_eq!(last(cdlabandonedbaby, &baby), 100.0);
        // doji's high overlaps the first bar's low
        let overlap = [baby[0], [100.0, 101.9, 99.5, 100.02], baby[2]];
        assert_eq!(last(cdlabandonedbaby, &overlap), 0.0);
    }

    #[test]
    fn rising_three_methods_and_three_line_strike() {
        let rise = after_history(&[
            [100.0, 104.2, 99.8, 104.0],
            [103.5, 103.7, 102.8, 103.0],
            [103.0, 103.2, 102.3, 102.5],
            [102.5, 102.7, 101.8, 102.0],
            [102.2, 105.7, 102.0, 105.5],
        ]);
        assert_eq!(last(cdlrisefall3methods, &rise), 100.0);
        assert_eq!(last(cdlmathold, &rise), 100.0);
        let mut broken = rise.clone();
        broken[16][1] = 104.5; // a middle bar pokes above bar 1's high
        assert_eq!(last(cdlrisefall3methods, &broken), 0.0);

        let strike = [
            [106.0, 106.1, 103.9, 104.0],
            [105.0, 105.1, 101.9, 102.0],
            [103.0, 103.1, 99.9, 100.0],
            [99.5, 106.6, 99.4, 106.5],
        ];
        assert_eq!(last(cdl3linestrike, &strike), 100.0);
        let mut weak = strike;
        weak[3] = [99.5, 105.6, 99.4, 105.5]; // does not clear bar 1's open
        assert_eq!(last(cdl3linestrike, &weak), 0.0);
    }

    #[test]
    fn nan_and_degenerate_input_yield_zero() {
        let nan = vec![NAN; 40];
        let flat = vec![100.0; 40];
        for d in ALL {
            let out = d.run(&[&nan, &nan, &nan, &nan], &[]);
            assert!(
                out[0].iter().all(|v| *v == 0.0),
                "{}: all-NaN input",
                d.name
            );
            let out = d.run(&[&flat, &flat, &flat, &flat], &[]);
            assert!(out[0].iter().all(|v| *v == 0.0), "{}: flat input", d.name);
        }
    }

    #[test]
    fn nan_in_average_window_suppresses_length_based_patterns() {
        let mut bars = after_history(&[[100.0, 103.0, 100.0, 103.0]]);
        assert_eq!(last(cdlmarubozu, &bars), 100.0);
        bars[5] = [NAN; 4];
        assert_eq!(last(cdlmarubozu, &bars), 0.0);
        assert_eq!(last(cdlbelthold, &bars), 0.0);
        assert_eq!(last(cdllongline, &bars), 0.0);
    }

    #[test]
    fn registry_is_complete_and_signals_are_ternary() {
        assert_eq!(ALL.len(), 61);
        let data = crate::testdata::ohlcv(400);
        let mut fired = 0;
        for d in ALL {
            assert_eq!(d.group, "candlestick");
            assert_eq!(d.inputs, ["open", "high", "low", "close"]);
            let out = d.run(&crate::testdata::inputs_for(d, &data), &[]);
            assert!(
                out[0].iter().all(|v| [-100.0, 0.0, 100.0].contains(v)),
                "{}",
                d.name
            );
            fired += usize::from(out[0].iter().any(|v| *v != 0.0));
        }
        assert!(fired >= 20, "only {fired} patterns fired on synthetic data");
    }

    #[test]
    fn mismatched_lengths_do_not_panic() {
        let long = vec![100.0; 30];
        let short = vec![100.0; 7];
        for d in ALL {
            let out = d.run(&[&long, &short, &long, &short], &[]);
            assert_eq!(out[0].len(), 30, "{}", d.name);
        }
    }
}
