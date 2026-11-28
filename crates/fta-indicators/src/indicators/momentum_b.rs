//! momentum indicators (minusdm .. wt).
//!
//! Ported from the tamcp Go reference. Warm-up / undefined positions are
//! `NaN` (the Go code emits 0 there), and chained smoothers start on the first
//! valid value of their input instead of consuming warm-up zeros.

#![allow(unused_imports)]
use crate::core::*;
use crate::{IndicatorDef, ind};

// ---------------------------------------------------------------- helpers

/// `a / b`, NaN when the result is undefined or infinite (b == 0, NaN input).
fn div(a: f64, b: f64) -> f64 {
    let r = a / b;
    if r.is_finite() { r } else { NAN }
}

/// `100 * a / b` with the same guards as [`div`].
fn pct(a: f64, b: f64) -> f64 {
    div(100.0 * a, b)
}

fn sub(a: &[f64], b: &[f64]) -> Vec<f64> {
    zip2(a, b, |x, y| x - y)
}

fn dema_v(x: &[f64], n: usize) -> Vec<f64> {
    let e1 = ema(x, n);
    let e2 = ema(&e1, n);
    zip2(&e1, &e2, |a, b| 2.0 * a - b)
}

fn tema_v(x: &[f64], n: usize) -> Vec<f64> {
    let e1 = ema(x, n);
    let e2 = ema(&e1, n);
    let e3 = ema(&e2, n);
    zip3(&e1, &e2, &e3, |a, b, c| 3.0 * a - 3.0 * b + c)
}

fn trima_v(x: &[f64], n: usize) -> Vec<f64> {
    // even n: (n/2 + 1, n/2); odd n: both (n + 1) / 2
    let (w1, w2) = (n / 2 + 1, n.div_ceil(2));
    crate::core::sma(&crate::core::sma(x, w1), w2)
}

/// Kaufman adaptive MA (fast = 2, slow = 30), seeded with the previous value.
fn kama_v(x: &[f64], n: usize) -> Vec<f64> {
    let vol = rolling_sum(&map(&diff(x, 1), f64::abs), n);
    let (fast, slow) = (2.0 / 3.0, 2.0 / 31.0);
    let mut out = nan_vec(x.len());
    let mut prev: Option<f64> = None;
    for i in n..x.len() {
        if vol[i].is_nan() {
            continue;
        }
        let p = prev.unwrap_or(x[i - 1]);
        let er = if vol[i] > 0.0 {
            (x[i] - x[i - n]).abs() / vol[i]
        } else {
            0.0
        };
        let sc = (er * (fast - slow) + slow).powi(2);
        let v = p + sc * (x[i] - p);
        out[i] = v;
        prev = Some(v);
    }
    out
}

/// Tillson T3 with volume factor 0.7.
fn t3_v(x: &[f64], n: usize) -> Vec<f64> {
    let e1 = ema(x, n);
    let e2 = ema(&e1, n);
    let e3 = ema(&e2, n);
    let e4 = ema(&e3, n);
    let e5 = ema(&e4, n);
    let e6 = ema(&e5, n);
    let v: f64 = 0.7;
    let c1 = -v * v * v;
    let c2 = 3.0 * v * v + 3.0 * v * v * v;
    let c3 = -6.0 * v * v - 3.0 * v - 3.0 * v * v * v;
    let c4 = 1.0 + 3.0 * v + v * v * v + 3.0 * v * v;
    (0..x.len())
        .map(|i| c1 * e6[i] + c2 * e5[i] + c3 * e4[i] + c4 * e3[i])
        .collect()
}

/// Moving average by TA-Lib code: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA
/// 6=KAMA 7=MAMA 8=T3. Like the Go reference, MAMA (and unknown codes) fall
/// back to SMA and a period <= 1 returns the input unchanged.
fn ma(x: &[f64], n: usize, kind: f64) -> Vec<f64> {
    if n <= 1 {
        return x.to_vec();
    }
    match kind as i64 {
        1 => ema(x, n),
        2 => wma(x, n),
        3 => dema_v(x, n),
        4 => tema_v(x, n),
        5 => trima_v(x, n),
        6 => kama_v(x, n),
        8 => t3_v(x, n),
        _ => crate::core::sma(x, n),
    }
}

fn rsi_v(x: &[f64], n: usize) -> Vec<f64> {
    let d = diff(x, 1);
    let gain = map(&d, |v| if v.is_nan() { NAN } else { v.max(0.0) });
    let loss = map(&d, |v| if v.is_nan() { NAN } else { (-v).max(0.0) });
    zip2(&rma(&gain, n), &rma(&loss, n), |g, l| {
        if g.is_nan() || l.is_nan() {
            NAN
        } else if l == 0.0 {
            if g == 0.0 { 50.0 } else { 100.0 }
        } else {
            100.0 - 100.0 / (1.0 + g / l)
        }
    })
}

fn mom_v(x: &[f64], n: usize) -> Vec<f64> {
    diff(x, n)
}

/// `f(x[t], x[t-n])` with NaN for the first `n` bars.
fn lagged(x: &[f64], n: usize, f: impl Fn(f64, f64) -> f64) -> Vec<f64> {
    (0..x.len())
        .map(|i| if i >= n { f(x[i], x[i - n]) } else { NAN })
        .collect()
}

fn roc_v(x: &[f64], n: usize) -> Vec<f64> {
    lagged(x, n, |c, p| div((c / p - 1.0) * 100.0, 1.0))
}

fn willr_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    zip3(&highest(h, n), &lowest(l, n), c, |hh, ll, c| {
        div(-100.0 * (hh - c), hh - ll)
    })
}

/// Raw stochastic %K: 100 * (close - LL) / (HH - LL).
fn fast_k(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    zip3(&highest(h, n), &lowest(l, n), c, |hh, ll, c| {
        pct(c - ll, hh - ll)
    })
}

/// Slow stochastic; `sk` / `sd` are (period, matype) of the %K and %D smoothers.
fn stoch_v(
    h: &[f64],
    l: &[f64],
    c: &[f64],
    fk: usize,
    sk: (usize, f64),
    sd: (usize, f64),
) -> [Vec<f64>; 2] {
    let k = ma(&fast_k(h, l, c, fk), sk.0, sk.1);
    let d = ma(&k, sd.0, sd.1);
    [k, d]
}

fn ppo_v(x: &[f64], fast: usize, slow: usize, kind: f64) -> Vec<f64> {
    let (fast, slow) = if fast > slow {
        (slow, fast)
    } else {
        (fast, slow)
    };
    zip2(&ma(x, fast, kind), &ma(x, slow, kind), |f, s| pct(f - s, s))
}

/// Raw (+DM, -DM); bar 0 is NaN.
fn dm_raw(h: &[f64], l: &[f64]) -> (Vec<f64>, Vec<f64>) {
    let n = h.len();
    let (mut plus, mut minus) = (nan_vec(n), nan_vec(n));
    for i in 1..n {
        let up = h[i] - h[i - 1];
        let dn = l[i - 1] - l[i];
        if up.is_nan() || dn.is_nan() {
            continue;
        }
        plus[i] = if up > dn && up > 0.0 { up } else { 0.0 };
        minus[i] = if dn > up && dn > 0.0 { dn } else { 0.0 };
    }
    (plus, minus)
}

/// Wilder running sum: seeded with the plain sum of the first `n` values,
/// then `s - s/n + x` (equals `n * rma`).
fn wilder_sum(x: &[f64], n: usize) -> Vec<f64> {
    let k = n as f64;
    rma(x, n).into_iter().map(|v| v * k).collect()
}

/// True range with bar 0 undefined (needs a previous close).
fn tr_from_1(h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    let mut tr = true_range(h, l, c);
    if let Some(first) = tr.first_mut() {
        *first = NAN;
    }
    tr
}

fn trix_v(x: &[f64], n: usize) -> Vec<f64> {
    let e3 = ema(&ema(&ema(x, n), n), n);
    lagged(&e3, 1, |c, p| pct(c - p, p))
}

fn vortex_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> [Vec<f64>; 2] {
    let len = h.len();
    let vmp: Vec<f64> = (0..len)
        .map(|i| if i > 0 { (h[i] - l[i - 1]).abs() } else { NAN })
        .collect();
    let vmm: Vec<f64> = (0..len)
        .map(|i| if i > 0 { (l[i] - h[i - 1]).abs() } else { NAN })
        .collect();
    let st = rolling_sum(&tr_from_1(h, l, c), n);
    [
        zip2(&rolling_sum(&vmp, n), &st, div),
        zip2(&rolling_sum(&vmm, n), &st, div),
    ]
}

/// Ehlers 2-pole super smoother. The first two valid bars pass through; a NaN
/// input restarts the filter.
fn ssf(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    if n < 2 {
        return out;
    }
    let a1 = (-std::f64::consts::PI * std::f64::consts::SQRT_2 / n as f64).exp();
    let c2 = 2.0 * a1 * (std::f64::consts::SQRT_2 * std::f64::consts::PI / n as f64).cos();
    let c3 = -a1 * a1;
    let c1 = 1.0 - c2 - c3;
    let mut run = 0usize;
    for i in 0..x.len() {
        if x[i].is_nan() {
            run = 0;
            continue;
        }
        run += 1;
        out[i] = if run <= 2 {
            x[i]
        } else {
            c1 * (x[i] + x[i - 1]) / 2.0 + c2 * out[i - 1] + c3 * out[i - 2]
        };
    }
    out
}

/// Shared body of TrendFlex / Reflex (O(n) via a rolling sum of the filter).
fn flex(x: &[f64], n: usize, reflex: bool) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let filt = ssf(x, n);
    let sums = rolling_sum(&filt, n);
    let k = n as f64;
    let mut ms = 0.0;
    for i in n..x.len() {
        // mean over j=1..n of (filt[i] - filt[i-j])
        let mut v = filt[i] - sums[i - 1] / k;
        if reflex {
            // Ehlers: slope = (filt[i-n] - filt[i]) / n
            v += (filt[i - n] - filt[i]) / k * (k + 1.0) / 2.0;
        }
        if v.is_nan() {
            continue;
        }
        ms = 0.04 * v * v + 0.96 * ms;
        if ms > 0.0 {
            out[i] = div(v, ms.sqrt());
        }
    }
    out
}

/// Symmetric [1,2,2,1]/6 weighted average of the last four bars.
fn swma4(s: &[f64]) -> Vec<f64> {
    (0..s.len())
        .map(|i| {
            if i >= 3 {
                (s[i - 3] + 2.0 * s[i - 2] + 2.0 * s[i - 1] + s[i]) / 6.0
            } else {
                NAN
            }
        })
        .collect()
}

struct SqueezeParts {
    bb_up: Vec<f64>,
    bb_lo: Vec<f64>,
    kc_mid: Vec<f64>,
    kc_rng: Vec<f64>,
    momentum: Vec<f64>,
}

fn squeeze_parts(
    h: &[f64],
    l: &[f64],
    c: &[f64],
    bb_len: usize,
    bb_mult: f64,
    kc_len: usize,
    mom_len: usize,
) -> SqueezeParts {
    let mid = crate::core::sma(c, bb_len);
    let sd = stddev(c, bb_len);
    let hh = highest(h, mom_len);
    let ll = lowest(l, mom_len);
    let sma_m = crate::core::sma(c, mom_len);
    let src: Vec<f64> = (0..c.len())
        .map(|i| c[i] - ((hh[i] + ll[i]) / 2.0 + sma_m[i]) / 2.0)
        .collect();
    let (slope, icpt) = linreg(&src, mom_len);
    let last = mom_len as f64 - 1.0;
    SqueezeParts {
        bb_up: zip2(&mid, &sd, |m, s| m + bb_mult * s),
        bb_lo: zip2(&mid, &sd, |m, s| m - bb_mult * s),
        kc_mid: crate::core::sma(c, kc_len),
        kc_rng: crate::core::sma(&true_range(h, l, c), kc_len),
        momentum: zip2(&slope, &icpt, |s, b| b + s * last),
    }
}

impl SqueezeParts {
    /// 1 when the Bollinger band sits inside the Keltner channel of width `mult`.
    fn flag(&self, mult: f64) -> Vec<f64> {
        (0..self.bb_up.len())
            .map(|i| {
                let (up, lo) = (
                    self.kc_mid[i] + mult * self.kc_rng[i],
                    self.kc_mid[i] - mult * self.kc_rng[i],
                );
                if up.is_nan() || lo.is_nan() || self.bb_up[i].is_nan() || self.bb_lo[i].is_nan() {
                    NAN
                } else if self.bb_lo[i] > lo && self.bb_up[i] < up {
                    1.0
                } else {
                    0.0
                }
            })
            .collect()
    }
}

/// One Schaff stage: stochastic of `src` over `cycle` bars, then recursive
/// smoothing with `factor` (seeded with the first defined value).
fn stc_stage(src: &[f64], cycle: usize, factor: f64) -> Vec<f64> {
    let k = zip3(
        &highest(src, cycle),
        &lowest(src, cycle),
        src,
        |hh, ll, v| pct(v - ll, hh - ll),
    );
    let mut out = nan_vec(src.len());
    let mut state: Option<f64> = None;
    for i in 0..src.len() {
        if k[i].is_nan() {
            continue;
        }
        let s = match state {
            None => k[i],
            Some(p) => p + factor * (k[i] - p),
        };
        if s.is_finite() {
            out[i] = s;
            state = Some(s);
        }
    }
    out
}

// ------------------------------------------------------------- indicators

fn minusdm(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    wilder_sum(&dm_raw(i[0], i[1]).1, period(p[0]))
}

fn plusdm(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    wilder_sum(&dm_raw(i[0], i[1]).0, period(p[0]))
}

fn plusdi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let pdm = rma(&dm_raw(i[0], i[1]).0, n);
    let tr = rma(&tr_from_1(i[0], i[1], i[2]), n);
    zip2(&pdm, &tr, pct)
}

fn mom(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    mom_v(i[0], period(p[0]))
}

/// Outputs: mom, signal.
fn momsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let m = mom_v(i[0], period(p[0]));
    let sig = ema(&m, period(p[1]));
    vec![m, sig]
}

fn pgo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let mean = crate::core::sma(i[2], n);
    let tr = ema(&true_range(i[0], i[1], i[2]), n);
    zip3(i[2], &mean, &tr, |c, m, t| div(c - m, t))
}

fn ppo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ppo_v(i[0], period(p[0]), period(p[1]), p[2])
}

/// Outputs: ppo, signal.
fn pposignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let v = ppo_v(i[0], period(p[0]), period(p[1]), p[3]);
    let sig = ema(&v, period(p[2]));
    vec![v, sig]
}

fn psl(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let up = lagged(i[0], 1, |c, prev| {
        if c.is_nan() || prev.is_nan() {
            NAN
        } else if c > prev {
            1.0
        } else {
            0.0
        }
    });
    rolling_sum(&up, n)
        .into_iter()
        .map(|s| 100.0 * s / n as f64)
        .collect()
}

fn pwo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(
        &wma(i[0], period(p[0])),
        &wma(i[0], period(p[1])),
        |f, s| pct(f - s, s),
    )
}

/// Outputs: rsi_ma, dar.
fn qqe(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    let rsi_ma = ema(&rsi_v(i[0], n), period(p[1]));
    let tr = map(&diff(&rsi_ma, 1), f64::abs);
    let w = 2 * n - 1;
    let dar = map(&ema(&ema(&tr, w), w), |v| v * p[2]);
    vec![rsi_ma, dar]
}

fn reflex(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    flex(i[0], period(p[0]), true)
}

fn trendflex(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    flex(i[0], period(p[0]), false)
}

fn rmi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let d = diff(i[0], period(p[1]));
    let up = rma(&map(&d, |v| if v.is_nan() { NAN } else { v.max(0.0) }), n);
    let dn = rma(
        &map(&d, |v| if v.is_nan() { NAN } else { (-v).max(0.0) }),
        n,
    );
    zip2(&up, &dn, |u, d| pct(u, u + d))
}

fn roc(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    roc_v(i[0], period(p[0]))
}

fn rocp(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    lagged(i[0], period(p[0]), |c, prev| div(c - prev, prev))
}

fn rocr(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    lagged(i[0], period(p[0]), div)
}

fn rocr100(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    lagged(i[0], period(p[0]), |c, prev| div(c, prev) * 100.0)
}

fn rocs(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    crate::core::sma(&roc_v(i[0], period(p[0])), period(p[1]))
}

/// Outputs: roc, signal.
fn rocsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let r = roc_v(i[0], period(p[0]));
    let sig = ema(&r, period(p[1]));
    vec![r, sig]
}

fn rsi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    rsi_v(i[0], period(p[0]))
}

fn rsismooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&rsi_v(i[0], period(p[0])), period(p[1]))
}

/// Outputs: rvi, signal.
fn rvi(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    let num = swma4(&sub(i[3], i[0]));
    let den = swma4(&sub(i[1], i[2]));
    let r = zip2(&rolling_sum(&num, n), &rolling_sum(&den, n), div);
    let sig = swma4(&r);
    vec![r, sig]
}

/// Outputs: smi, signal.
fn smi(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (len, sm) = (period(p[0]), period(p[1]));
    let hh = highest(i[0], len);
    let ll = lowest(i[1], len);
    let d = zip3(i[2], &hh, &ll, |c, hh, ll| c - (hh + ll) / 2.0);
    let rng = zip2(&hh, &ll, |hh, ll| (hh - ll) / 2.0);
    let m1 = ema(&ema(&d, sm), sm);
    let m2 = ema(&ema(&rng, sm), sm);
    let s = zip2(&m1, &m2, pct);
    let sig = ema(&s, period(p[2]));
    vec![s, sig]
}

/// Outputs: squeeze, momentum.
fn squeeze(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let parts = squeeze_parts(
        i[0],
        i[1],
        i[2],
        period(p[0]),
        p[1],
        period(p[2]),
        period(p[4]),
    );
    vec![parts.flag(p[3]), parts.momentum]
}

/// Outputs: squeeze_low, squeeze_mid, squeeze_high, momentum.
fn squeezepro(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let parts = squeeze_parts(
        i[0],
        i[1],
        i[2],
        period(p[0]),
        p[1],
        period(p[2]),
        period(p[6]),
    );
    vec![
        parts.flag(p[3]),
        parts.flag(p[4]),
        parts.flag(p[5]),
        parts.momentum,
    ]
}

fn stc(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let macd = sub(&ema(i[0], period(p[0])), &ema(i[0], period(p[1])));
    let cycle = period(p[2]);
    stc_stage(&stc_stage(&macd, cycle, p[3]), cycle, p[3])
}

/// Outputs: k, d.
fn stoch(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    stoch_v(
        i[0],
        i[1],
        i[2],
        period(p[0]),
        (period(p[1]), p[2]),
        (period(p[3]), p[4]),
    )
    .into()
}

fn stochdiff(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let [k, d] = stoch_v(
        i[0],
        i[1],
        i[2],
        period(p[0]),
        (period(p[1]), 0.0),
        (period(p[2]), 0.0),
    );
    sub(&k, &d)
}

/// Outputs: k, d.
fn stochf(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let k = fast_k(i[0], i[1], i[2], period(p[0]));
    let d = ma(&k, period(p[1]), p[2]);
    vec![k, d]
}

/// Outputs: k, d.
fn stochrsi(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let r = rsi_v(i[0], period(p[0]));
    let k = fast_k(&r, &r, &r, period(p[1]));
    let d = ma(&k, period(p[2]), p[3]);
    vec![k, d]
}

fn swingindex(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let (o, h, l, c) = (i[0], i[1], i[2], i[3]);
    (0..c.len())
        .map(|t| {
            if t == 0 {
                return NAN;
            }
            let pc = c[t - 1];
            let r = (h[t] - pc).abs().max((l[t] - pc).abs());
            if (h[t] + l[t]).is_nan() {
                return NAN;
            }
            div(
                50.0 * ((c[t] - pc) + 0.5 * (c[t] - o[t]) + 0.25 * (pc - o[t - 1])),
                r,
            )
        })
        .collect()
}

/// Outputs: rsi, mab, mbl, upper, middle, lower.
fn tdi(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let r = rsi_v(i[0], period(p[0]));
    let mab = crate::core::sma(&r, period(p[1]));
    let mbl = crate::core::sma(&r, period(p[2]));
    let band = period(p[3]);
    let mid = crate::core::sma(&r, band);
    let sd = stddev(&r, band);
    let upper = zip2(&mid, &sd, |m, s| m + p[4] * s);
    let lower = zip2(&mid, &sd, |m, s| m - p[4] * s);
    vec![r, mab, mbl, upper, mid, lower]
}

fn tii(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (n, m) = (period(p[0]), period(p[1]));
    let d = sub(i[0], &crate::core::sma(i[0], n));
    let pos = rolling_sum(&map(&d, |v| if v.is_nan() { NAN } else { v.max(0.0) }), m);
    let neg = rolling_sum(
        &map(&d, |v| if v.is_nan() { NAN } else { (-v).max(0.0) }),
        m,
    );
    zip2(&pos, &neg, |a, b| pct(a, a + b))
}

fn trix(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    trix_v(i[0], period(p[0]))
}

/// Outputs: trix, signal.
fn trixsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let t = trix_v(i[0], period(p[0]));
    let sig = crate::core::sma(&t, period(p[1]));
    vec![t, sig]
}

/// Outputs: tsi, signal.
fn tsi(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (r, s) = (period(p[0]), period(p[1]));
    let m = diff(i[0], 1);
    let num = ema(&ema(&m, r), s);
    let den = ema(&ema(&map(&m, f64::abs), r), s);
    let t = zip2(&num, &den, pct);
    let sig = ema(&t, period(p[2]));
    vec![t, sig]
}

fn ultosc(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (h, l, c) = (i[0], i[1], i[2]);
    let len = c.len();
    let (mut bp, mut tr) = (nan_vec(len), nan_vec(len));
    for t in 1..len {
        let pc = c[t - 1];
        if pc.is_nan() || h[t].is_nan() || l[t].is_nan() {
            continue;
        }
        let tl = l[t].min(pc);
        bp[t] = c[t] - tl;
        tr[t] = h[t].max(pc) - tl;
    }
    let avg = |n: usize| zip2(&rolling_sum(&bp, n), &rolling_sum(&tr, n), div);
    // TA-Lib sorts the periods: the shortest always gets weight 4.
    let mut ps = [period(p[0]), period(p[1]), period(p[2])];
    ps.sort_unstable();
    zip3(&avg(ps[0]), &avg(ps[1]), &avg(ps[2]), |a, b, c| {
        100.0 * (4.0 * a + 2.0 * b + c) / 7.0
    })
}

/// Outputs: vi_plus, vi_minus.
fn vortex(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    vortex_v(i[0], i[1], i[2], period(p[0])).into()
}

fn vortexdiff(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let [vp, vm] = vortex_v(i[0], i[1], i[2], period(p[0]));
    sub(&vp, &vm)
}

fn willr(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    willr_v(i[0], i[1], i[2], period(p[0]))
}

/// Outputs: willr, signal.
fn willrsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let w = willr_v(i[0], i[1], i[2], period(p[0]));
    let sig = ema(&w, period(p[1]));
    vec![w, sig]
}

fn wmadiff(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    sub(&wma(i[0], period(p[0])), &wma(i[0], period(p[1])))
}

/// Outputs: wt1, wt2.
fn wt(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (n1, n2) = (period(p[0]), period(p[1]));
    let ap = typical_price(i[0], i[1], i[2]);
    let esa = ema(&ap, n1);
    let dev = sub(&ap, &esa);
    let d = ema(&map(&dev, f64::abs), n1);
    let ci = zip2(&dev, &d, |x, d| div(x, 0.015 * d));
    let wt1 = ema(&ci, n2);
    let wt2 = crate::core::sma(&wt1, 4);
    vec![wt1, wt2]
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        minusdm,
        "momentum",
        "Minus Directional Movement (Wilder-smoothed sum)",
        [high, low],
        [(period, 14)]
    ),
    ind!(mom, "momentum", "Momentum", [values], [(period, 10)]),
    ind!(momsignal, "momentum", "Momentum with an EMA-smoothed signal line.", [values],
        [(period, 10), (signal_period, 9)] => [mom, signal]),
    ind!(
        pgo,
        "momentum",
        "Pretty Good Oscillator: (close - SMA(close,p)) / EMA(TR, p).",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        plusdi,
        "momentum",
        "Plus Directional Indicator",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        plusdm,
        "momentum",
        "Plus Directional Movement (Wilder-smoothed sum)",
        [high, low],
        [(period, 14)]
    ),
    ind!(
        ppo,
        "momentum",
        "Percentage Price Oscillator. matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3 (MAMA falls back to SMA).",
        [values],
        [(fast_period, 12), (slow_period, 26), (matype, 0)]
    ),
    ind!(pposignal, "momentum",
        "Percentage Price Oscillator with an EMA-smoothed signal line. matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3 (MAMA falls back to SMA).",
        [values], [(fast_period, 12), (slow_period, 26), (signal_period, 9), (matype, 1)] => [ppo, signal]),
    ind!(
        psl,
        "momentum",
        "Psychological Line: 100 * (count of up bars over the last p bars) / p.",
        [values],
        [(period, 12)]
    ),
    ind!(
        pwo,
        "momentum",
        "Percent Williams Oscillator: 100 * (WMA(real, fast) - WMA(real, slow)) / WMA(real, slow).",
        [values],
        [(fast_period, 13), (slow_period, 34)]
    ),
    ind!(qqe, "momentum",
        "Quantitative Qualitative Estimation (simplified). Returns rsi_ma (EMA of RSI) and dar (dynamic ATR-of-RSI band).",
        [values], [(period, 14), (smooth, 5), (factor, 4.236)] => [rsi_ma, dar]),
    ind!(
        reflex,
        "momentum",
        "Ehlers Reflex: SSF-prefiltered mean-reversion oscillator. Sign-of-momentum companion to TrendFlex.",
        [values],
        [(period, 20)]
    ),
    ind!(
        rmi,
        "momentum",
        "Relative Momentum Index: RSI variant comparing close to close[t-momentum] with Wilder smoothing.",
        [values],
        [(period, 14), (momentum, 4)]
    ),
    ind!(roc, "momentum", "Rate of change", [values], [(period, 10)]),
    ind!(
        rocp,
        "momentum",
        "Rate of change Percentage",
        [values],
        [(period, 10)]
    ),
    ind!(
        rocr,
        "momentum",
        "Rate of change Ratio",
        [values],
        [(period, 10)]
    ),
    ind!(
        rocr100,
        "momentum",
        "Rate of change Ratio (x100)",
        [values],
        [(period, 10)]
    ),
    ind!(
        rocs,
        "momentum",
        "Smoothed ROC: SMA(ROC(real, period), smooth).",
        [values],
        [(period, 10), (smooth, 10)]
    ),
    ind!(rocsignal, "momentum", "Rate of Change with an EMA-smoothed signal line. Returns roc and signal.", [values],
        [(period, 10), (signal_period, 9)] => [roc, signal]),
    ind!(
        rsi,
        "momentum",
        "Relative Strength Index",
        [values],
        [(period, 14)]
    ),
    ind!(
        rsismooth,
        "momentum",
        "EMA-smoothed RSI: EMA(RSI(close, rsi_period), smooth_period).",
        [values],
        [(rsi_period, 14), (smooth_period, 5)]
    ),
    ind!(rvi, "momentum", "Relative Vigor Index. Returns rvi and a 4-bar SWMA signal.", [open, high, low, close],
        [(period, 10)] => [rvi, signal]),
    ind!(smi, "momentum", "Stochastic Momentum Index. Returns smi and an EMA-smoothed signal.", [high, low, close],
        [(length, 10), (smooth_period, 3), (signal_period, 3)] => [smi, signal]),
    ind!(squeeze, "momentum",
        "LazyBear Squeeze Momentum. Returns squeeze (1 when Bollinger inside Keltner) and momentum (LINEARREG of detrended price).",
        [high, low, close],
        [(bb_length, 20), (bb_mult, 2.0), (kc_length, 20), (kc_mult, 1.5), (mom_length, 12)] => [squeeze, momentum]),
    ind!(squeezepro, "momentum",
        "TTM Squeeze Pro. Tracks Bollinger-inside-Keltner compression at 3 KC widths plus the LINEARREG momentum series.",
        [high, low, close],
        [(bb_length, 20), (bb_mult, 2.0), (kc_length, 20), (kc_mult_low, 2.0), (kc_mult_mid, 1.5), (kc_mult_high, 1.0), (mom_length, 12)]
        => [squeeze_low, squeeze_mid, squeeze_high, momentum]),
    ind!(
        stc,
        "momentum",
        "Schaff Trend Cycle: double-stochastic of MACD. Defaults fast=23, slow=50, cycle=10, factor=0.5.",
        [values],
        [
            (fast_period, 23),
            (slow_period, 50),
            (cycle, 10),
            (factor, 0.5)
        ]
    ),
    ind!(stoch, "momentum",
        "Stochastic Oscillator (slow). Returns k, d. matypes: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3 (MAMA falls back to SMA).",
        [high, low, close],
        [(fast_k_period, 5), (slow_k_period, 3), (slow_k_matype, 0), (slow_d_period, 3), (slow_d_matype, 0)] => [k, d]),
    ind!(
        stochdiff,
        "momentum",
        "Stochastic spread: slow K - slow D (SMA-smoothed) over the configured periods.",
        [high, low, close],
        [(fastk_period, 14), (slowk_period, 3), (slowd_period, 3)]
    ),
    ind!(stochf, "momentum",
        "Stochastic Fast. Returns k, d. fast_d_matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3 (MAMA falls back to SMA).",
        [high, low, close], [(fast_k_period, 5), (fast_d_period, 3), (fast_d_matype, 0)] => [k, d]),
    ind!(stochrsi, "momentum",
        "Stochastic RSI. Returns k, d. fast_d_matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3 (MAMA falls back to SMA).",
        [values], [(period, 14), (fast_k_period, 5), (fast_d_period, 3), (fast_d_matype, 0)] => [k, d]),
    ind!(
        swingindex,
        "momentum",
        "Wilder Swing Index (simplified, no limit-move scaling): 50 * delta-close-style numerator / max(|h - c[-1]|, |l - c[-1]|).",
        [open, high, low, close],
        []
    ),
    ind!(tdi, "momentum", "Trader's Dynamic Index. Returns rsi (raw), mab, mbl, upper, middle, lower bands of RSI.", [values],
        [(rsi_period, 13), (mab_period, 2), (mbl_period, 7), (band_period, 34), (dev_mult, 1.6185)]
        => [rsi, mab, mbl, upper, middle, lower]),
    ind!(
        tii,
        "momentum",
        "Trend Intensity Index: 100 * SUM(positive deviations) / (SUM(positive) + SUM(negative)) over (sma_period, sum_period).",
        [values],
        [(sma_period, 60), (sum_period, 30)]
    ),
    ind!(
        trendflex,
        "momentum",
        "Ehlers TrendFlex: SSF-prefiltered slope normalised by its rolling RMS.",
        [values],
        [(period, 20)]
    ),
    ind!(
        trix,
        "momentum",
        "1-day ROC of triple-smoothed EMA",
        [values],
        [(period, 30)]
    ),
    ind!(trixsignal, "momentum", "TRIX with an SMA signal line. Returns trix and signal.", [values],
        [(period, 30), (signal_period, 9)] => [trix, signal]),
    ind!(tsi, "momentum", "True Strength Index. Returns tsi and an EMA-smoothed signal.", [values],
        [(long_period, 25), (short_period, 13), (signal_period, 13)] => [tsi, signal]),
    ind!(
        ultosc,
        "momentum",
        "Ultimate Oscillator",
        [high, low, close],
        [(period1, 7), (period2, 14), (period3, 28)]
    ),
    ind!(vortex, "momentum", "Vortex Indicator: VI+ and VI- over the look-back period.", [high, low, close],
        [(period, 14)] => [vi_plus, vi_minus]),
    ind!(
        vortexdiff,
        "momentum",
        "Vortex spread: VI+ - VI- over `period` bars.",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        willr,
        "momentum",
        "Williams' %R",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(willrsignal, "momentum", "Williams %R with an EMA-smoothed signal line.", [high, low, close],
        [(period, 14), (signal_period, 9)] => [willr, signal]),
    ind!(
        wmadiff,
        "momentum",
        "WMA(real, fast) - WMA(real, slow). WMA-based MACD-line analogue.",
        [values],
        [(fast_period, 12), (slow_period, 26)]
    ),
    ind!(wt, "momentum", "LazyBear Wave Trend Oscillator. Returns wt1 and wt2 (SMA(wt1, 4)).", [high, low, close],
        [(n1, 10), (n2, 21)] => [wt1, wt2]),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// Compare with expected values; `NAN` in `want` means "must be NaN".
    fn assert_series(got: &[f64], want: &[f64]) {
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (k, (g, w)) in got.iter().zip(want).enumerate() {
            assert!(
                (g.is_nan() && w.is_nan()) || close(*g, *w),
                "index {k}: got {got:?}, want {want:?}"
            );
        }
    }

    fn linear(n: usize) -> Vec<f64> {
        (0..n).map(|k| k as f64).collect()
    }

    #[test]
    fn rsi_monotonic_up_is_100() {
        let x: Vec<f64> = (0..30).map(|k| k as f64).collect();
        let r = rsi_v(&x, 14);
        assert!(r[13].is_nan());
        assert!((r[14] - 100.0).abs() < 1e-9);
    }

    #[test]
    fn rsi_hand_checked_wilder() {
        // changes +1,-1,+1,-1: seed avg gain = avg loss = 0.5, then Wilder smoothing.
        let r = rsi(&[&[1.0, 2.0, 1.0, 2.0, 1.0]], &[2.0]);
        assert_series(&r, &[NAN, NAN, 50.0, 75.0, 37.5]);
        assert_series(
            &rsismooth(&[&[1.0, 2.0, 1.0, 2.0, 1.0]], &[2.0, 2.0]),
            &[NAN, NAN, NAN, 62.5, 45.833333333333336],
        );
    }

    #[test]
    fn roc_family() {
        let x = [2.0, 4.0, 8.0, 16.0];
        assert_series(&mom(&[&x], &[1.0]), &[NAN, 2.0, 4.0, 8.0]);
        assert_series(&roc(&[&x], &[1.0]), &[NAN, 100.0, 100.0, 100.0]);
        assert_series(&rocp(&[&x], &[2.0]), &[NAN, NAN, 3.0, 3.0]);
        assert_series(&rocr(&[&x], &[1.0]), &[NAN, 2.0, 2.0, 2.0]);
        assert_series(&rocr100(&[&x], &[1.0]), &[NAN, 200.0, 200.0, 200.0]);
        assert_series(&rocs(&[&x], &[1.0, 2.0]), &[NAN, NAN, 100.0, 100.0]);
        // zero base -> NaN, never infinity
        let z = [0.0, 5.0];
        for f in [roc, rocp, rocr, rocr100] {
            assert!(f(&[&z], &[1.0])[1].is_nan());
        }
    }

    #[test]
    fn signal_variants() {
        let x = [1.0, 2.0, 4.0, 7.0, 11.0];
        let out = momsignal(&[&x], &[1.0, 2.0]);
        assert_series(&out[0], &[NAN, 1.0, 2.0, 3.0, 4.0]);
        // EMA(2): seed mean(1,2)=1.5, then alpha 2/3
        assert_series(&out[1], &[NAN, NAN, 1.5, 2.5, 3.5]);
        let out = rocsignal(&[&[1.0, 2.0, 4.0, 8.0]], &[1.0, 2.0]);
        assert_series(&out[1], &[NAN, NAN, 100.0, 100.0]);
    }

    #[test]
    fn willr_and_stochf() {
        let (h, l, c) = ([10.0, 12.0, 14.0], [8.0, 9.0, 10.0], [9.0, 11.0, 11.0]);
        assert_series(&willr(&[&h, &l, &c], &[3.0]), &[NAN, NAN, -50.0]);
        let out = stochf(&[&h, &l, &c], &[3.0, 1.0, 0.0]);
        assert_series(&out[0], &[NAN, NAN, 50.0]);
        assert_series(&out[1], &[NAN, NAN, 50.0]);
        let out = willrsignal(&[&h, &l, &c], &[1.0, 2.0]);
        // period 1: -100*(h-c)/(h-l) = -50, -33.33, -75
        assert_series(&out[0], &[-50.0, -100.0 / 3.0, -75.0]);
        assert!(out[1][0].is_nan() && close(out[1][1], (-50.0 - 100.0 / 3.0) / 2.0));
        // flat window -> NaN instead of a division by zero
        let f = [5.0, 5.0, 5.0];
        assert!(willr(&[&f, &f, &f], &[2.0])[2].is_nan());
    }

    #[test]
    fn stoch_slow_and_diff() {
        let (h, l) = ([10.0; 5], [0.0; 5]);
        let c = [2.0, 4.0, 6.0, 8.0, 10.0];
        let f = stochf(&[&h, &l, &c], &[1.0, 3.0, 0.0]);
        assert_series(&f[0], &[20.0, 40.0, 60.0, 80.0, 100.0]);
        assert_series(&f[1], &[NAN, NAN, 40.0, 60.0, 80.0]);
        let s = stoch(&[&h, &l, &c], &[1.0, 3.0, 0.0, 3.0, 0.0]);
        assert_series(&s[0], &[NAN, NAN, 40.0, 60.0, 80.0]);
        assert_series(&s[1], &[NAN, NAN, NAN, NAN, 60.0]);
        assert_series(
            &stochdiff(&[&h, &l, &c], &[1.0, 3.0, 3.0]),
            &[NAN, NAN, NAN, NAN, 20.0],
        );
    }

    #[test]
    fn stochrsi_hand_checked() {
        // RSI(2) = [_, _, 50, 75, 37.5, 68.75]
        let x = [1.0, 2.0, 1.0, 2.0, 1.0, 2.0];
        let out = stochrsi(&[&x], &[2.0, 3.0, 2.0, 0.0]);
        assert_series(
            &out[0],
            &[NAN, NAN, NAN, NAN, 0.0, 100.0 * (68.75 - 37.5) / 37.5],
        );
        assert!(out[1][4].is_nan() && close(out[1][5], 50.0 * (68.75 - 37.5) / 37.5));
    }

    #[test]
    fn trix_on_linear_series() {
        // EMA(2) of a line lags by 0.5 per pass: e3[i] = i - 1.5 from index 3.
        let x = linear(6);
        let t = trix(&[&x], &[2.0]);
        assert_series(&t, &[NAN, NAN, NAN, NAN, 100.0 / 1.5, 100.0 / 2.5]);
        let out = trixsignal(&[&x], &[2.0, 2.0]);
        assert_series(
            &out[1],
            &[NAN, NAN, NAN, NAN, NAN, (100.0 / 1.5 + 100.0 / 2.5) / 2.0],
        );
        assert_series(&trix(&[&[1.0, 2.0, 4.0]], &[1.0]), &[NAN, 100.0, 100.0]);
    }

    #[test]
    fn tsi_saturates_on_trends() {
        let up = linear(12);
        let out = tsi(&[&up], &[3.0, 2.0, 2.0]);
        // diff valid from 1, EMA(3) from 3, EMA(2) from 4, signal from 5
        assert!(out[0][3].is_nan() && close(out[0][4], 100.0));
        assert!(out[1][4].is_nan() && close(out[1][5], 100.0));
        let down: Vec<f64> = up.iter().map(|v| 50.0 - v).collect();
        assert!(close(tsi(&[&down], &[3.0, 2.0, 2.0])[0][11], -100.0));
    }

    #[test]
    fn ultosc_hand_checked() {
        // close always mid-range around an unchanged close: BP/TR = 1/2 everywhere.
        let (h, l, c) = ([11.0; 6], [9.0; 6], [10.0; 6]);
        assert_series(
            &ultosc(&[&h, &l, &c], &[1.0, 2.0, 3.0]),
            &[NAN, NAN, NAN, 50.0, 50.0, 50.0],
        );
        // close at the high of every bar: BP == TR -> 100
        let c2 = [11.0; 6];
        assert!(close(ultosc(&[&h, &l, &c2], &[1.0, 2.0, 3.0])[5], 100.0));
        // zero true range -> NaN
        let f = [5.0; 6];
        assert!(ultosc(&[&f, &f, &f], &[1.0, 2.0, 3.0])[5].is_nan());
    }

    #[test]
    fn ppo_and_wma_oscillators() {
        let x = [1.0, 2.0, 3.0, 4.0];
        // SMA: fast(1)=x, slow(3)=x-1
        assert_series(
            &ppo(&[&x], &[1.0, 3.0, 0.0]),
            &[NAN, NAN, 50.0, 100.0 / 3.0],
        );
        // periods are swapped when fast > slow
        assert_series(
            &ppo(&[&x], &[3.0, 1.0, 0.0]),
            &[NAN, NAN, 50.0, 100.0 / 3.0],
        );
        // EMA(2) of a line = x - 0.5; EMA(1) = x
        let out = pposignal(&[&x], &[1.0, 2.0, 1.0, 1.0]);
        assert_series(&out[0], &[NAN, 50.0 / 1.5, 50.0 / 2.5, 50.0 / 3.5]);
        assert_series(&out[1], &out[0]);
        // WMA(3) at the last bar = (2 + 6 + 12) / 6
        let w = 20.0 / 6.0;
        assert_series(
            &wmadiff(&[&x], &[1.0, 3.0]),
            &[NAN, NAN, 3.0 - 14.0 / 6.0, 4.0 - w],
        );
        assert!(close(pwo(&[&x], &[1.0, 3.0])[3], 100.0 * (4.0 - w) / w));
    }

    #[test]
    fn directional_movement_and_vortex() {
        let h = [2.0, 3.0, 4.0, 5.0];
        let l = [1.0, 2.0, 3.0, 4.0];
        let c = [1.5, 2.5, 3.5, 4.5];
        // +DM = 1 per bar; Wilder sum seeded with the plain sum of 2 bars
        assert_series(&plusdm(&[&h, &l], &[2.0]), &[NAN, NAN, 2.0, 2.0]);
        assert_series(&minusdm(&[&h, &l], &[2.0]), &[NAN, NAN, 0.0, 0.0]);
        // TR = 1.5 per bar
        assert_series(
            &plusdi(&[&h, &l, &c], &[2.0]),
            &[NAN, NAN, 200.0 / 3.0, 200.0 / 3.0],
        );
        // VM+ = 2, VM- = 0, TR = 1.5
        let v = vortex(&[&h, &l, &c], &[2.0]);
        assert_series(&v[0], &[NAN, NAN, 4.0 / 3.0, 4.0 / 3.0]);
        assert_series(&v[1], &[NAN, NAN, 0.0, 0.0]);
        assert_series(
            &vortexdiff(&[&h, &l, &c], &[2.0]),
            &[NAN, NAN, 4.0 / 3.0, 4.0 / 3.0],
        );
    }

    #[test]
    fn psl_tii_rmi() {
        assert_series(
            &psl(&[&[1.0, 2.0, 3.0, 2.0, 3.0]], &[2.0]),
            &[NAN, NAN, 100.0, 50.0, 50.0],
        );
        // rising line: every deviation from the SMA is positive
        let x = linear(6);
        assert_series(
            &tii(&[&x], &[2.0, 2.0]),
            &[NAN, NAN, 100.0, 100.0, 100.0, 100.0],
        );
        // momentum 2 on a rising line: only up moves
        assert_series(
            &rmi(&[&x], &[2.0, 2.0]),
            &[NAN, NAN, NAN, 100.0, 100.0, 100.0],
        );
    }

    #[test]
    fn swingindex_and_pgo() {
        let (o, h, l, c) = ([1.0, 2.0], [2.0, 4.0], [0.5, 1.5], [1.5, 3.0]);
        // R = 2.5, numerator = 1.5 + 0.5*1 + 0.25*0.5
        assert_series(&swingindex(&[&o, &h, &l, &c], &[]), &[NAN, 42.5]);
        // TR = [1.5, 2.5] -> EMA(2) seed 2.0; SMA(close,2) = 2.25
        assert_series(&pgo(&[&h, &l, &c], &[2.0]), &[NAN, 0.75 / 2.0]);
    }

    #[test]
    fn rvi_constant_vigor() {
        // close - open = 1 and high - low = 2 on every bar -> RVI = 0.5
        let n = 12;
        let (o, h, l, c) = (vec![10.0; n], vec![12.0; n], vec![10.0; n], vec![11.0; n]);
        let out = rvi(&[&o, &h, &l, &c], &[3.0]);
        assert!(out[0][4].is_nan() && close(out[0][5], 0.5));
        assert!(out[1][7].is_nan() && close(out[1][8], 0.5));
    }

    #[test]
    fn ma_kinds_on_linear_series() {
        let x = linear(40);
        // DEMA / TEMA remove the lag of a straight line; T3(v=0.7) lags 3*(1-v)*(n-1)/2.
        assert!(ma(&x, 2, 3.0)[1].is_nan() && close(ma(&x, 2, 3.0)[2], 2.0));
        assert!(ma(&x, 2, 4.0)[2].is_nan() && close(ma(&x, 2, 4.0)[3], 3.0));
        assert!(ma(&x, 3, 8.0)[11].is_nan() && close(ma(&x, 3, 8.0)[12], 12.0 - 0.9));
        // TRIMA(3) = SMA2(SMA2) lags by 1
        assert!(ma(&x, 3, 5.0)[1].is_nan() && close(ma(&x, 3, 5.0)[2], 1.0));
        // KAMA(2): ER = 1 -> sc = (2/3)^2, seeded with x[1]
        assert!(ma(&x, 2, 6.0)[1].is_nan() && close(ma(&x, 2, 6.0)[2], 1.0 + 4.0 / 9.0));
        assert!(close(ma(&x, 2, 1.0)[5], 4.5) && close(ma(&x, 3, 2.0)[5], 13.0 / 3.0));
        // MAMA and unknown codes fall back to SMA; period 1 is the identity
        assert_eq!(ma(&x, 4, 7.0)[10], crate::core::sma(&x, 4)[10]);
        assert_eq!(ma(&x, 1, 1.0), x);
    }

    #[test]
    fn flex_matches_direct_definition() {
        let d = crate::testdata::ohlcv(120);
        let (x, n) = (&d[3], 20usize);
        let filt = ssf(x, n);
        for reflex_mode in [false, true] {
            let got = flex(x, n, reflex_mode);
            let mut ms = 0.0;
            for i in n..x.len() {
                let slope = if reflex_mode {
                    (filt[i - n] - filt[i]) / n as f64
                } else {
                    0.0
                };
                let sum: f64 = (1..=n)
                    .map(|j| filt[i] + j as f64 * slope - filt[i - j])
                    .sum::<f64>()
                    / n as f64;
                ms = 0.04 * sum * sum + 0.96 * ms;
                assert!((got[i] - sum / ms.sqrt()).abs() < 1e-6, "{reflex_mode} {i}");
            }
            assert!(got[n - 1].is_nan());
        }
    }

    #[test]
    fn bounded_oscillators_stay_in_range() {
        let d = crate::testdata::ohlcv(400);
        let (h, l, c) = (d[1].as_slice(), d[2].as_slice(), d[3].as_slice());
        let in_range = |s: &[f64], lo: f64, hi: f64| {
            s.iter()
                .all(|v| v.is_nan() || (*v >= lo - 1e-9 && *v <= hi + 1e-9))
        };
        assert!(in_range(&stc(&[c], &[23.0, 50.0, 10.0, 0.5]), 0.0, 100.0));
        assert!(in_range(
            &ultosc(&[h, l, c], &[7.0, 14.0, 28.0]),
            0.0,
            100.0
        ));
        assert!(in_range(&tsi(&[c], &[25.0, 13.0, 13.0])[0], -100.0, 100.0));
        assert!(in_range(
            &stoch(&[h, l, c], &[5.0, 3.0, 0.0, 3.0, 0.0])[0],
            0.0,
            100.0
        ));
        assert!(in_range(
            &smi(&[h, l, c], &[10.0, 3.0, 3.0])[0],
            -100.0,
            100.0
        ));
        let sq = squeezepro(&[h, l, c], &[20.0, 2.0, 20.0, 2.0, 1.5, 1.0, 12.0]);
        // a wider Keltner channel contains the bands at least as often
        assert!((19..400).all(|k| sq[0][k] >= sq[1][k] && sq[1][k] >= sq[2][k]));
        assert!(sq[0][18].is_nan());
        let s = squeeze(&[h, l, c], &[20.0, 2.0, 20.0, 1.5, 12.0]);
        assert_series(&sq[1], &s[0]);
        assert_series(&sq[3], &s[1]);
    }

    #[test]
    fn squeeze_momentum_of_linear_trend_is_zero_slope_residual() {
        // h = l = c = line: src = c - (midrange + sma)/2 is constant, so the
        // regression value equals that constant: (m-1)/2 for a unit-slope line.
        let x = linear(30);
        let out = squeeze(&[&x, &x, &x], &[5.0, 2.0, 5.0, 1.5, 4.0]);
        assert!(out[1][5].is_nan() && close(out[1][6], 1.5));
        // BB half-width 2*sqrt(2) > KC half-width 1.5 -> no squeeze
        assert_eq!(out[0][10], 0.0);
    }

    #[test]
    fn tdi_qqe_wt_shapes() {
        let d = crate::testdata::ohlcv(200);
        let (h, l, c) = (d[1].as_slice(), d[2].as_slice(), d[3].as_slice());
        let t = tdi(&[c], &[13.0, 2.0, 7.0, 34.0, 1.6185]);
        assert_eq!(t.len(), 6);
        assert_series(&t[0], &rsi(&[c], &[13.0]));
        assert!(t[4][45].is_nan() && !t[4][46].is_nan());
        assert!(t[3][100] >= t[4][100] && t[4][100] >= t[5][100]);
        let q = qqe(&[c], &[14.0, 5.0, 4.236]);
        assert_series(&q[0], &rsismooth(&[c], &[14.0, 5.0]));
        assert!(q[1][70].is_nan() && q[1][71] >= 0.0);
        let w = wt(&[h, l, c], &[10.0, 21.0]);
        assert!(close(
            w[1][150],
            (w[0][147] + w[0][148] + w[0][149] + w[0][150]) / 4.0
        ));
    }
}
