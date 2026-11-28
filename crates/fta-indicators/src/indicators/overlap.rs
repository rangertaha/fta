//! overlap indicators.
//!
//! Ported from the tamcp Go reference. Warm-up positions are `NaN` (the Go
//! reference emits 0 there). Stateful indicators that are written as plain
//! loops run through `dense`, which skips bars with a missing input, so a
//! `NaN` gap yields `NaN` on that bar instead of poisoning the rest of the series.

#![allow(unused_imports)]
use crate::core::*;
use crate::{IndicatorDef, ind};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Run `f` on the bars where every input is finite and scatter the result back
/// (`NaN` on the skipped bars). Non-finite results become `NaN`.
fn dense(i: &[&[f64]], f: impl FnOnce(&[&[f64]]) -> Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    let n = i.first().map_or(0, |s| s.len());
    let ok: Vec<bool> = (0..n)
        .map(|k| i.iter().all(|s| s.get(k).is_some_and(|v| v.is_finite())))
        .collect();
    let mut out = if ok.iter().all(|b| *b) {
        f(i)
    } else {
        let cols: Vec<Vec<f64>> = i
            .iter()
            .map(|s| {
                s.iter()
                    .zip(&ok)
                    .filter(|(_, k)| **k)
                    .map(|(v, _)| *v)
                    .collect()
            })
            .collect();
        let refs: Vec<&[f64]> = cols.iter().map(|c| c.as_slice()).collect();
        f(&refs)
            .into_iter()
            .map(|s| {
                let mut it = s.into_iter();
                ok.iter()
                    .map(|k| if *k { it.next().unwrap_or(NAN) } else { NAN })
                    .collect()
            })
            .collect()
    };
    for v in out.iter_mut().flat_map(|s| s.iter_mut()) {
        if !v.is_finite() {
            *v = NAN;
        }
    }
    out
}

/// Single-output form of [`dense`].
fn dense1(i: &[&[f64]], f: impl FnOnce(&[&[f64]]) -> Vec<f64>) -> Vec<f64> {
    dense(i, |d| vec![f(d)]).pop().unwrap_or_default()
}

/// Linearly weighted moving average in O(n) (newest weight = n). A `NaN`
/// restarts the window.
fn wma_v(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let n = n.max(1);
    let denom = (n * (n + 1)) as f64 / 2.0;
    let (mut run, mut sum, mut num) = (0usize, 0.0, 0.0);
    for i in 0..x.len() {
        let v = x[i];
        if v.is_nan() {
            (run, sum, num) = (0, 0.0, 0.0);
            continue;
        }
        if run < n {
            run += 1;
            num += run as f64 * v;
            sum += v;
        } else {
            num += n as f64 * v - sum;
            sum += v - x[i - n];
        }
        if run >= n {
            out[i] = num / denom;
        }
    }
    out
}

/// Moving average with fixed weights (`w[0]` applies to the oldest bar).
fn weighted(x: &[f64], w: &[f64]) -> Vec<f64> {
    let ws: f64 = w.iter().sum();
    if ws == 0.0 || !ws.is_finite() {
        return nan_vec(x.len());
    }
    rolling(x, w.len(), |win| {
        win.iter().zip(w).map(|(v, k)| v * k).sum::<f64>() / ws
    })
}

fn ema_v(x: &[f64], n: usize) -> Vec<f64> {
    crate::core::ema(x, n)
}

fn dema_v(x: &[f64], n: usize) -> Vec<f64> {
    let e1 = ema_v(x, n);
    let e2 = ema_v(&e1, n);
    zip2(&e1, &e2, |a, b| 2.0 * a - b)
}

fn tema_v(x: &[f64], n: usize) -> Vec<f64> {
    let e1 = ema_v(x, n);
    let e2 = ema_v(&e1, n);
    let e3 = ema_v(&e2, n);
    zip3(&e1, &e2, &e3, |a, b, c| 3.0 * a - 3.0 * b + c)
}

fn trima_v(x: &[f64], n: usize) -> Vec<f64> {
    let (w1, w2) = if n.is_multiple_of(2) {
        (n / 2 + 1, n / 2)
    } else {
        (n.div_ceil(2), n.div_ceil(2))
    };
    crate::core::sma(&crate::core::sma(x, w1), w2.max(1))
}

/// Kaufman AMA (fast 2, slow 30). First value at index `n`, seeded with `x[n-1]`.
fn kama_v(x: &[f64], n: usize) -> Vec<f64> {
    let len = x.len();
    let mut out = nan_vec(len);
    if len <= n {
        return out;
    }
    let (fast, slow) = (2.0 / 3.0, 2.0 / 31.0);
    let vol = rolling_sum(&map(&diff(x, 1), f64::abs), n);
    let mut prev = x[n - 1];
    for i in n..len {
        let change = (x[i] - x[i - n]).abs();
        let er = if vol[i] > 0.0 { change / vol[i] } else { 0.0 };
        let sc = (er * (fast - slow) + slow).powi(2);
        prev += sc * (x[i] - prev);
        out[i] = prev;
    }
    out
}

fn t3_v(x: &[f64], n: usize, v: f64) -> Vec<f64> {
    let e1 = ema_v(x, n);
    let e2 = ema_v(&e1, n);
    let e3 = ema_v(&e2, n);
    let e4 = ema_v(&e3, n);
    let e5 = ema_v(&e4, n);
    let e6 = ema_v(&e5, n);
    let c1 = -v * v * v;
    let c2 = 3.0 * v * v + 3.0 * v * v * v;
    let c3 = -6.0 * v * v - 3.0 * v - 3.0 * v * v * v;
    let c4 = 1.0 + 3.0 * v + v * v * v + 3.0 * v * v;
    (0..x.len())
        .map(|i| c1 * e6[i] + c2 * e5[i] + c3 * e4[i] + c4 * e3[i])
        .collect()
}

/// TA-Lib MA-type dispatch: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA
/// 7=MAMA (not available as a single series; falls back to SMA) 8=T3.
/// A period <= 1 returns the input unchanged, like the Go reference.
fn ma_v(x: &[f64], n: usize, matype: f64) -> Vec<f64> {
    if n <= 1 {
        return x.to_vec();
    }
    let code = if matype.is_finite() {
        matype.round() as i64
    } else {
        0
    };
    match code {
        1 => ema_v(x, n),
        2 => wma_v(x, n),
        3 => dema_v(x, n),
        4 => tema_v(x, n),
        5 => trima_v(x, n),
        6 => dense1(&[x], |d| kama_v(d[0], n)),
        8 => t3_v(x, n, 0.7),
        _ => crate::core::sma(x, n),
    }
}

fn hma_v(x: &[f64], n: usize) -> Vec<f64> {
    if n < 2 {
        return nan_vec(x.len());
    }
    let half = (n / 2).max(1);
    // Hull: final WMA over floor(sqrt(n)) bars
    let sq = ((n as f64).sqrt().floor() as usize).max(1);
    let d = zip2(&wma_v(x, half), &wma_v(x, n), |a, b| 2.0 * a - b);
    wma_v(&d, sq)
}

/// `2*x[i] - x[i-lag]` with `lag = (n-1)/2`; the first `lag` bars pass through.
fn delag(x: &[f64], n: usize) -> Vec<f64> {
    let lag = (n - 1) / 2;
    (0..x.len())
        .map(|i| {
            if i < lag {
                x[i]
            } else {
                2.0 * x[i] - x[i - lag]
            }
        })
        .collect()
}

/// Wilder ATR as in the Go reference: first value at index `n`, seeded with
/// the mean of TR[1..=n] (the first bar's range is not used).
fn atr_go(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let mut tr = true_range(h, l, c);
    if let Some(first) = tr.first_mut() {
        *first = NAN;
    }
    rma(&tr, n)
}

fn hl2(h: &[f64], l: &[f64]) -> Vec<f64> {
    zip2(h, l, |h, l| (h + l) / 2.0)
}

/// Pivot levels for bar `k` computed by `f` from bar `k-1`.
fn pivots<const K: usize>(n: usize, f: impl Fn(usize) -> [f64; K]) -> Vec<Vec<f64>> {
    let mut out = vec![nan_vec(n); K];
    for k in 1..n {
        for (series, v) in out.iter_mut().zip(f(k - 1)) {
            series[k] = if v.is_finite() { v } else { NAN };
        }
    }
    out
}

const HT_WARMUP: usize = 32;

/// Hilbert-transform pipeline of the Go reference. Returns
/// (smooth_period, i1, q1).
fn ht_compute(price: &[f64]) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
    let n = price.len();
    let z = || vec![0.0; n];
    let (mut smooth, mut det, mut i1, mut q1) = (z(), z(), z(), z());
    let (mut ji, mut jq, mut i2, mut q2) = (z(), z(), z(), z());
    let (mut re, mut im, mut per, mut sper) = (z(), z(), z(), z());
    if n < 7 {
        return (sper, i1, q1);
    }
    for i in 3..n {
        smooth[i] =
            (4.0 * price[i] + 3.0 * price[i - 1] + 2.0 * price[i - 2] + price[i - 3]) / 10.0;
    }
    let hilbert = |s: &[f64], i: usize| {
        0.0962 * s[i] + 0.5769 * s[i - 2] - 0.5769 * s[i - 4] - 0.0962 * s[i - 6]
    };
    for i in 6..n {
        let adj = 0.075 * per[i - 1] + 0.54;
        det[i] = hilbert(&smooth, i) * adj;
        q1[i] = hilbert(&det, i) * adj;
        i1[i] = det[i - 3];
        ji[i] = hilbert(&i1, i) * adj;
        jq[i] = hilbert(&q1, i) * adj;
        i2[i] = 0.2 * (i1[i] - jq[i]) + 0.8 * i2[i - 1];
        q2[i] = 0.2 * (q1[i] + ji[i]) + 0.8 * q2[i - 1];
        let re_raw = i2[i] * i2[i - 1] + q2[i] * q2[i - 1];
        let im_raw = i2[i] * q2[i - 1] - q2[i] * i2[i - 1];
        re[i] = 0.2 * re_raw + 0.8 * re[i - 1];
        im[i] = 0.2 * im_raw + 0.8 * im[i - 1];
        let prev = per[i - 1];
        let mut p = prev;
        if im[i] != 0.0 && re[i] != 0.0 {
            p = 2.0 * std::f64::consts::PI / (im[i] / re[i]).atan();
        }
        if p > 1.5 * prev && prev > 0.0 {
            p = 1.5 * prev;
        }
        if prev > 0.0 && p < 0.67 * prev {
            p = 0.67 * prev;
        }
        // written so that a non-finite estimate also lands inside [6, 50]
        p = if p >= 6.0 { p.min(50.0) } else { 6.0 };
        per[i] = 0.2 * p + 0.8 * prev;
        sper[i] = 0.33 * per[i] + 0.67 * sper[i - 1];
    }
    (sper, i1, q1)
}

/// Parabolic SAR state machine shared by `sar` and `sarext`.
/// `long` / `short` are (initial AF, AF step, AF maximum).
fn sar_v(
    h: &[f64],
    l: &[f64],
    start: f64,
    offset: f64,
    long_af: (f64, f64, f64),
    short_af: (f64, f64, f64),
) -> Vec<f64> {
    // Structure follows TA-Lib's TA_SAR / TA_SAREXT: the value output at a bar
    // is the stop computed before it; on a reversal the new stop is the prior
    // extreme point clamped to the current and previous bar's range.
    let n = h.len().min(l.len());
    let mut out = nan_vec(h.len());
    if n < 2 {
        return out;
    }
    let mut long = if start > 0.0 {
        true
    } else if start < 0.0 {
        false
    } else {
        let (diff_p, diff_m) = (h[1] - h[0], l[0] - l[1]);
        !(diff_m > 0.0 && diff_m > diff_p)
    };
    let (mut sar, mut ep, mut af);
    if long {
        ep = h[1];
        sar = if start > 0.0 { start } else { l[0] };
        af = long_af.0;
    } else {
        ep = l[1];
        sar = if start < 0.0 { -start } else { h[0] };
        af = short_af.0;
    }
    let (mut new_high, mut new_low) = (h[1], l[1]);
    for t in 1..n {
        let (prev_high, prev_low) = (new_high, new_low);
        (new_high, new_low) = (h[t], l[t]);
        if long {
            if new_low <= sar {
                long = false;
                sar = ep.max(prev_high).max(new_high);
                if offset != 0.0 {
                    sar += sar * offset;
                }
                out[t] = sar;
                af = short_af.0;
                ep = new_low;
                sar += af * (ep - sar);
                sar = sar.max(prev_high).max(new_high);
            } else {
                out[t] = sar;
                if new_high > ep {
                    ep = new_high;
                    af = (af + long_af.1).min(long_af.2);
                }
                sar += af * (ep - sar);
                sar = sar.min(prev_low).min(new_low);
            }
        } else if new_high >= sar {
            long = true;
            sar = ep.min(prev_low).min(new_low);
            if offset != 0.0 {
                sar -= sar * offset;
            }
            out[t] = sar;
            af = long_af.0;
            ep = new_high;
            sar += af * (ep - sar);
            sar = sar.min(prev_low).min(new_low);
        } else {
            out[t] = sar;
            if new_low < ep {
                ep = new_low;
                af = (af + short_af.1).min(short_af.2);
            }
            sar += af * (ep - sar);
            sar = sar.max(prev_high).max(new_high);
        }
    }
    out
}

/// `v` if positive, else the default (Go: "<= 0 means default").
fn pos_or(v: f64, default: f64) -> f64 {
    if v > 0.0 { v } else { default }
}

// ---------------------------------------------------------------------------
// classic moving averages
// ---------------------------------------------------------------------------

fn sma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    crate::core::sma(i[0], period(p[0]))
}

fn ema(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema_v(i[0], period(p[0]))
}

fn wma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    wma_v(i[0], period(p[0]))
}

fn dema(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    dema_v(i[0], period(p[0]))
}

fn tema(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    tema_v(i[0], period(p[0]))
}

fn trima(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    trima_v(i[0], period(p[0]))
}

fn kama(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    dense1(i, |d| kama_v(d[0], period(p[0])))
}

fn t3(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    t3_v(i[0], period(p[0]), p[1])
}

fn ma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ma_v(i[0], period(p[0]), p[1])
}

/// Inputs: a = values, b = per-bar periods.
fn mavp(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (x, periods) = (i[0], i[1]);
    let lo = period(p[0]).max(2);
    let hi = period(p[1]).max(lo);
    let mut cache: HashMap<usize, Vec<f64>> = HashMap::new();
    (0..x.len())
        .map(|k| match periods.get(k) {
            Some(v) if v.is_finite() => {
                let n = (v.round().max(lo as f64) as usize).min(hi);
                cache.entry(n).or_insert_with(|| ma_v(x, n, p[2]))[k]
            }
            _ => NAN,
        })
        .collect()
}

fn smma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    rma(i[0], period(p[0]))
}

fn hma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    hma_v(i[0], period(p[0]))
}

fn zlema(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    ema_v(&delag(i[0], n), n)
}

fn zlhma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    hma_v(&delag(i[0], n), n)
}

fn gd(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let e1 = ema_v(i[0], n);
    let e2 = ema_v(&e1, n);
    zip2(&e1, &e2, |a, b| (1.0 + p[1]) * a - p[1] * b)
}

fn alma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let sigma = pos_or(p[1], 6.0);
    let m = p[2] * (n as f64 - 1.0);
    let s = n as f64 / sigma;
    let w: Vec<f64> = (0..n)
        .map(|k| (-(k as f64 - m).powi(2) / (2.0 * s * s)).exp())
        .collect();
    weighted(i[0], &w)
}

fn fwma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (mut a, mut b) = (1.0f64, 1.0f64);
    let w: Vec<f64> = (0..period(p[0]))
        .map(|_| {
            let cur = a;
            (a, b) = (b, a + b);
            cur
        })
        .collect();
    weighted(i[0], &w)
}

fn pwma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let mut w = vec![1.0f64; n];
    for k in 1..n {
        w[k] = w[k - 1] * (n - k) as f64 / k as f64;
    }
    weighted(i[0], &w)
}

fn sinwma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let w: Vec<f64> = (0..n)
        .map(|k| ((k + 1) as f64 * std::f64::consts::PI / (n + 1) as f64).sin())
        .collect();
    weighted(i[0], &w)
}

fn swma(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    weighted(i[0], &[1.0, 2.0, 2.0, 1.0])
}

// ---------------------------------------------------------------------------
// adaptive / recursive filters
// ---------------------------------------------------------------------------

fn mcginley(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (n, k) = (period(p[0]) as f64, pos_or(p[1], 0.6));
    dense1(i, |d| {
        let x = d[0];
        let mut out = nan_vec(x.len());
        let mut prev = NAN;
        for (o, &c) in out.iter_mut().zip(x) {
            prev = if prev.is_nan() || prev == 0.0 {
                c
            } else {
                let denom = k * n * (c / prev).powi(4);
                if denom == 0.0 || !denom.is_finite() {
                    prev
                } else {
                    prev + (c - prev) / denom
                }
            };
            *o = prev;
        }
        out
    })
}

fn ssf(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    dense1(i, |d| {
        let x = d[0];
        let mut out = nan_vec(x.len());
        if n < 2 || x.len() < 2 {
            return out;
        }
        let arg = std::f64::consts::SQRT_2 * std::f64::consts::PI / n as f64;
        let a1 = (-arg).exp();
        let c2 = 2.0 * a1 * arg.cos();
        let c3 = -a1 * a1;
        let c1 = 1.0 - c2 - c3;
        out[0] = x[0];
        out[1] = x[1];
        for k in 2..x.len() {
            out[k] = c1 * (x[k] + x[k - 1]) / 2.0 + c2 * out[k - 1] + c3 * out[k - 2];
        }
        out
    })
}

fn gaussian(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    dense1(i, |d| {
        let x = d[0];
        let mut out = nan_vec(x.len());
        if n < 2 || x.len() < 4 {
            return out;
        }
        // Ehlers: beta = (1 - cos(2pi/P)) / (2^(1/poles) - 1), 4 poles here
        let beta = (1.0 - (2.0 * std::f64::consts::PI / n as f64).cos()) / (2f64.powf(0.25) - 1.0);
        let alpha = -beta + (beta * beta + 2.0 * beta).sqrt();
        let one = 1.0 - alpha;
        let (a4, c1, c2, c3, c4) = (
            alpha.powi(4),
            4.0 * one,
            6.0 * one * one,
            4.0 * one.powi(3),
            one.powi(4),
        );
        out[..4].copy_from_slice(&x[..4]);
        for k in 4..x.len() {
            out[k] =
                a4 * x[k] + c1 * out[k - 1] - c2 * out[k - 2] + c3 * out[k - 3] - c4 * out[k - 4];
        }
        out
    })
}

fn hwma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (na, nb, nc) = (p[0], p[1], p[2]);
    dense1(i, |d| {
        let x = d[0];
        let mut out = nan_vec(x.len());
        if x.is_empty() {
            return out;
        }
        out[0] = x[0];
        let (mut lf, mut lv, mut la) = (x[0], 0.0, 0.0);
        for k in 1..x.len() {
            let f = (1.0 - na) * (lf + lv + 0.5 * la) + na * x[k];
            let v = (1.0 - nb) * (lv + la) + nb * (f - lf);
            let a = (1.0 - nc) * la + nc * (v - lv);
            out[k] = f + v + 0.5 * a;
            (lf, lv, la) = (f, v, a);
        }
        out
    })
}

/// CMO as the Go reference computes it (sum-seeded, then Wilder-smoothed).
fn cmo_go(x: &[f64], n: usize) -> Vec<f64> {
    let len = x.len();
    let mut out = nan_vec(len);
    if len <= n {
        return out;
    }
    let ratio = |g: f64, l: f64| {
        if g + l > 0.0 {
            100.0 * (g - l) / (g + l)
        } else {
            0.0
        }
    };
    let (mut gain, mut loss) = (0.0, 0.0);
    for k in 1..=n {
        let ch = x[k] - x[k - 1];
        if ch > 0.0 {
            gain += ch;
        } else {
            loss -= ch;
        }
    }
    out[n] = ratio(gain, loss);
    let pf = n as f64;
    for k in (n + 1)..len {
        let ch = x[k] - x[k - 1];
        let (g, l) = if ch > 0.0 { (ch, 0.0) } else { (0.0, -ch) };
        gain = (gain * (pf - 1.0) + g) / pf;
        loss = (loss * (pf - 1.0) + l) / pf;
        out[k] = ratio(gain, loss);
    }
    out
}

fn vidya(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (n, cn) = (period(p[0]), period(p[1]));
    dense1(i, |d| {
        let x = d[0];
        let mut out = nan_vec(x.len());
        if x.len() <= cn {
            return out;
        }
        let cmo = cmo_go(x, cn);
        let alpha = 2.0 / (n as f64 + 1.0);
        out[cn] = x[cn];
        for k in (cn + 1)..x.len() {
            let a = (alpha * cmo[k].abs() / 100.0).min(1.0);
            out[k] = a * x[k] + (1.0 - a) * out[k - 1];
        }
        out
    })
}

fn frama(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let mut n = if p[0].is_finite() && p[0] >= 2.0 {
        p[0] as usize
    } else {
        16
    };
    n -= n % 2;
    dense1(i, |d| {
        let (h, l, c) = (d[0], d[1], d[2]);
        let len = c.len();
        let mut out = nan_vec(len);
        if len < n {
            return out;
        }
        let half = n / 2;
        let (hh, lh) = (highest(h, half), lowest(l, half));
        let (hf, lf) = (highest(h, n), lowest(l, n));
        out[n - 1] = c[n - 1];
        for k in n..len {
            let n1 = (hh[k - half] - lh[k - half]) / half as f64;
            let n2 = (hh[k] - lh[k]) / half as f64;
            let n3 = (hf[k] - lf[k]) / n as f64;
            let mut alpha = 0.01;
            if n1 + n2 > 0.0 && n3 > 0.0 {
                let dim = ((n1 + n2).ln() - n3.ln()) / std::f64::consts::LN_2;
                alpha = (-4.6 * (dim - 1.0)).exp();
            }
            let alpha = if alpha >= 0.01 { alpha.min(1.0) } else { 0.01 };
            out[k] = alpha * c[k] + (1.0 - alpha) * out[k - 1];
        }
        out
    })
}

fn httrendline(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    dense1(i, |d| {
        let x = d[0];
        let n = x.len();
        let mut out = nan_vec(n);
        if n <= HT_WARMUP {
            return out;
        }
        let (sper, _, _) = ht_compute(x);
        for k in HT_WARMUP..n {
            let dcp = ((sper[k] / 2.0).round() as usize).max(1);
            if k + 1 < dcp {
                continue;
            }
            let denom = (dcp * (dcp + 1)) as f64 / 2.0;
            let num: f64 = (0..dcp).map(|j| x[k - j] * (dcp - j) as f64).sum();
            out[k] = num / denom;
        }
        out
    })
}

/// Outputs: mama, fama.
fn mama(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (fast, slow) = (pos_or(p[0], 0.5), pos_or(p[1], 0.05));
    dense(i, |d| {
        let x = d[0];
        let n = x.len();
        let (mut m, mut f) = (nan_vec(n), nan_vec(n));
        if n <= HT_WARMUP {
            return vec![m, f];
        }
        let (_, i1, q1) = ht_compute(x);
        // The Go reference recurses from its zero-filled warm-up; with NaN
        // warm-up the recursion is seeded with the last warm-up price instead.
        let (mut pm, mut pf) = (x[HT_WARMUP - 1], x[HT_WARMUP - 1]);
        let mut prev_phase = 0.0;
        for k in HT_WARMUP..n {
            let phase = if i1[k] != 0.0 {
                (q1[k] / i1[k]).atan().to_degrees()
            } else {
                0.0
            };
            let delta = (prev_phase - phase).max(1.0);
            let alpha = (fast / delta).max(slow).min(fast);
            pm = alpha * x[k] + (1.0 - alpha) * pm;
            pf = 0.5 * alpha * pm + (1.0 - 0.5 * alpha) * pf;
            m[k] = pm;
            f[k] = pf;
            prev_phase = phase;
        }
        vec![m, f]
    })
}

// ---------------------------------------------------------------------------
// channels, bands, midpoints
// ---------------------------------------------------------------------------

/// Outputs: upper, middle, lower.
fn bbands(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    let mid = ma_v(i[0], n, p[3]);
    let sd = stddev(i[0], n);
    let upper = zip2(&mid, &sd, |m, s| m + p[1] * s);
    let lower = zip2(&mid, &sd, |m, s| m - p[2] * s);
    vec![upper, mid, lower]
}

fn midpoint(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    hl2(&highest(i[0], n), &lowest(i[0], n))
}

fn midprice(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    hl2(&highest(i[0], n), &lowest(i[1], n))
}

/// Outputs: upper, middle, lower.
fn donchian(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    let (up, lo) = (highest(i[0], n), lowest(i[1], n));
    let mid = hl2(&up, &lo);
    vec![up, mid, lo]
}

/// Outputs: tenkan, kijun, senkou_a, senkou_b, chikou.
fn ichimoku(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l, c) = (i[0], i[1], i[2]);
    let mid = |n: usize| hl2(&highest(h, n), &lowest(l, n));
    let disp = if p[3].is_finite() && p[3] > 0.0 {
        p[3] as usize
    } else {
        0
    };
    let tenkan = mid(period(p[0]));
    let kijun = mid(period(p[1]));
    let senkou_a = shift(&hl2(&tenkan, &kijun), disp);
    let senkou_b = shift(&mid(period(p[2])), disp);
    let chikou = (0..c.len())
        .map(|k| c.get(k + disp).copied().unwrap_or(NAN))
        .collect();
    vec![tenkan, kijun, senkou_a, senkou_b, chikou]
}

/// Outputs: jaw, teeth, lips.
fn alligator(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let med = hl2(i[0], i[1]);
    vec![
        shift(&rma(&med, 13), 8),
        shift(&rma(&med, 8), 5),
        shift(&rma(&med, 5), 3),
    ]
}

/// Outputs: upper, lower.
fn fcb(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    dense(i, |d| {
        let (h, l) = (d[0], d[1]);
        let n = h.len();
        let (mut up, mut lo) = (nan_vec(n), nan_vec(n));
        let (mut last_up, mut last_dn) = (NAN, NAN);
        for k in 0..n {
            // Like the Go reference, a fractal centred on bar k is applied at
            // bar k itself (it is only confirmed two bars later).
            if k >= 2 && k + 2 < n {
                if h[k] > h[k - 1] && h[k] > h[k - 2] && h[k] > h[k + 1] && h[k] > h[k + 2] {
                    last_up = h[k];
                }
                if l[k] < l[k - 1] && l[k] < l[k - 2] && l[k] < l[k + 1] && l[k] < l[k + 2] {
                    last_dn = l[k];
                }
            }
            up[k] = last_up;
            lo[k] = last_dn;
        }
        vec![up, lo]
    })
}

// ---------------------------------------------------------------------------
// stops and trend followers
// ---------------------------------------------------------------------------

fn sar(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (acc, max) = (pos_or(p[0], 0.02), pos_or(p[1], 0.2));
    dense1(i, |d| {
        sar_v(d[0], d[1], 0.0, 0.0, (acc, acc, max), (acc, acc, max))
    })
}

fn sarext(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let long = (pos_or(p[2], 0.02), pos_or(p[3], 0.02), pos_or(p[4], 0.2));
    let short = (pos_or(p[5], 0.02), pos_or(p[6], 0.02), pos_or(p[7], 0.2));
    dense1(i, |d| sar_v(d[0], d[1], p[0], p[1], long, short))
}

/// Outputs: trend, direction.
fn supertrend(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (n, mult) = (period(p[0]), pos_or(p[1], 3.0));
    dense(i, |d| {
        let (h, l, c) = (d[0], d[1], d[2]);
        let len = c.len();
        let (mut trend, mut direction) = (nan_vec(len), nan_vec(len));
        let atr = atr_go(h, l, c, n);
        let (mut up, mut lo, mut dir) = (NAN, NAN, 1.0);
        for k in n..len {
            let mid = (h[k] + l[k]) / 2.0;
            let (b_up, b_dn) = (mid + mult * atr[k], mid - mult * atr[k]);
            if k == n {
                (up, lo) = (b_up, b_dn);
            } else {
                let (pu, pl) = (up, lo);
                up = if b_up < pu || c[k - 1] > pu { b_up } else { pu };
                lo = if b_dn > pl || c[k - 1] < pl { b_dn } else { pl };
                if dir > 0.0 && c[k] < pl {
                    dir = -1.0;
                } else if dir < 0.0 && c[k] > pu {
                    dir = 1.0;
                }
            }
            direction[k] = dir;
            trend[k] = if dir > 0.0 { lo } else { up };
        }
        vec![trend, direction]
    })
}

/// Outputs: stop, direction.
fn vstop(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (n, mult) = (period(p[0]), pos_or(p[1], 2.0));
    dense(i, |d| {
        let (h, l, c) = (d[0], d[1], d[2]);
        let len = c.len();
        let (mut stop, mut direction) = (nan_vec(len), nan_vec(len));
        if len <= n {
            return vec![stop, direction];
        }
        let atr = atr_go(h, l, c, n);
        let mut dir = 1.0;
        stop[n] = c[n] - mult * atr[n];
        direction[n] = 1.0;
        for k in (n + 1)..len {
            let off = mult * atr[k];
            let prev = stop[k - 1];
            if dir > 0.0 {
                if c[k] < prev {
                    dir = -1.0;
                    stop[k] = c[k] + off;
                } else {
                    stop[k] = (c[k] - off).max(prev);
                }
            } else if c[k] > prev {
                dir = 1.0;
                stop[k] = c[k] - off;
            } else {
                stop[k] = (c[k] + off).min(prev);
            }
            direction[k] = dir;
        }
        vec![stop, direction]
    })
}

/// Outputs: long_exit, short_exit.
fn chandexit(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (n, mult) = (period(p[0]), pos_or(p[1], 3.0));
    dense(i, |d| {
        let (h, l, c) = (d[0], d[1], d[2]);
        let atr = atr_go(h, l, c, n);
        vec![
            zip2(&highest(h, n), &atr, |x, a| x - mult * a),
            zip2(&lowest(l, n), &atr, |x, a| x + mult * a),
        ]
    })
}

/// Outputs: long_stop, short_stop.
fn cksp(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (an, mult, mn) = (period(p[0]), p[1], period(p[2]));
    dense(i, |d| {
        let (h, l, c) = (d[0], d[1], d[2]);
        let atr = atr_go(h, l, c, an);
        vec![
            highest(&zip2(h, &atr, |x, a| x - mult * a), mn),
            lowest(&zip2(l, &atr, |x, a| x + mult * a), mn),
        ]
    })
}

/// Outputs: hilo, direction.
fn hilo(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (hn, ln) = (period(p[0]), period(p[1]));
    dense(i, |d| {
        let (h, l, c) = (d[0], d[1], d[2]);
        let len = c.len();
        let (mut line, mut direction) = (nan_vec(len), nan_vec(len));
        let (hi, lo) = (crate::core::sma(h, hn), crate::core::sma(l, ln));
        let mut dir = 1.0;
        for k in 0..len {
            if hi[k].is_nan() || lo[k].is_nan() {
                continue;
            }
            if c[k] > hi[k] {
                dir = 1.0;
            } else if c[k] < lo[k] {
                dir = -1.0;
            }
            direction[k] = dir;
            line[k] = if dir > 0.0 { lo[k] } else { hi[k] };
        }
        vec![line, direction]
    })
}

// ---------------------------------------------------------------------------
// pivot points (levels for a bar come from the prior bar)
// ---------------------------------------------------------------------------

/// Outputs: pivot, tc, bc.
fn cpr(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l, c) = (i[0], i[1], i[2]);
    pivots(c.len(), |k| {
        let pivot = (h[k] + l[k] + c[k]) / 3.0;
        let bc = (h[k] + l[k]) / 2.0;
        [pivot, 2.0 * pivot - bc, bc]
    })
}

/// Outputs: pp, r1, r2, r3, r4, s1, s2, s3, s4.
fn camarilla(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l, c) = (i[0], i[1], i[2]);
    pivots(c.len(), |k| {
        let (pc, r) = (c[k], (h[k] - l[k]) * 1.1);
        [
            (h[k] + l[k] + pc) / 3.0,
            pc + r / 12.0,
            pc + r / 6.0,
            pc + r / 4.0,
            pc + r / 2.0,
            pc - r / 12.0,
            pc - r / 6.0,
            pc - r / 4.0,
            pc - r / 2.0,
        ]
    })
}

/// Outputs: pp, r1, r2, s1, s2.
fn woodie(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l, c) = (i[0], i[1], i[2]);
    pivots(c.len(), |k| {
        let pp = (h[k] + l[k] + 2.0 * c[k]) / 4.0;
        let r = h[k] - l[k];
        [pp, 2.0 * pp - l[k], pp + r, 2.0 * pp - h[k], pp - r]
    })
}

/// Outputs: pp, r1, r2, r3, s1, s2, s3.
fn fibpivots(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l, c) = (i[0], i[1], i[2]);
    pivots(c.len(), |k| {
        let pp = (h[k] + l[k] + c[k]) / 3.0;
        let r = h[k] - l[k];
        [
            pp,
            pp + 0.382 * r,
            pp + 0.618 * r,
            pp + r,
            pp - 0.382 * r,
            pp - 0.618 * r,
            pp - r,
        ]
    })
}

/// Outputs: pp, r1, s1.
fn demarkpiv(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (o, h, l, c) = (i[0], i[1], i[2], i[3]);
    pivots(c.len(), |k| {
        let x = if c[k] < o[k] {
            h[k] + 2.0 * l[k] + c[k]
        } else if c[k] > o[k] {
            2.0 * h[k] + l[k] + c[k]
        } else {
            h[k] + l[k] + 2.0 * c[k]
        };
        [x / 4.0, x / 2.0 - l[k], x / 2.0 - h[k]]
    })
}

pub static ALL: &[IndicatorDef] = &[
    ind!(alligator, "overlap", "Bill Williams Alligator: jaw=SMMA(13) lagged 8, teeth=SMMA(8) lagged 5, lips=SMMA(5) lagged 3 of (H+L)/2", [high, low], []
        => [jaw, teeth, lips]),
    ind!(
        alma,
        "overlap",
        "Arnaud Legoux Moving Average: Gaussian-weighted MA with offset (0..1) and sigma shape parameters",
        [values],
        [(window, 9), (sigma, 6.0), (offset, 0.85)]
    ),
    ind!(bbands, "overlap", "Bollinger Bands. matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3", [values], [(period, 5), (nbdevup, 2), (nbdevdn, 2), (matype, 0)]
        => [upper, middle, lower]),
    ind!(camarilla, "overlap", "Camarilla Pivot Points from the prior bar's HLC", [high, low, close], []
        => [pp, r1, r2, r3, r4, s1, s2, s3, s4]),
    ind!(chandexit, "overlap", "Chandelier Exit: ATR-offset trailing stops from the rolling high (long) and rolling low (short)", [high, low, close], [(period, 22), (multiplier, 3.0)]
        => [long_exit, short_exit]),
    ind!(cksp, "overlap", "Chande Kroll Stop: long_stop = highest(high - mult*ATR, max_period), short_stop = lowest(low + mult*ATR, max_period)", [high, low, close], [(atr_period, 10), (multiplier, 1.0), (max_period, 9)]
        => [long_stop, short_stop]),
    ind!(cpr, "overlap", "Central Pivot Range from the prior bar's HLC: pivot, top central (tc), bottom central (bc)", [high, low, close], []
        => [pivot, tc, bc]),
    ind!(
        dema,
        "overlap",
        "Double Exponential Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(demarkpiv, "overlap", "DeMark Pivot Points from the prior bar's OHLC", [open, high, low, close], []
        => [pp, r1, s1]),
    ind!(donchian, "overlap", "Donchian Channels over the look-back period", [high, low], [(period, 20)]
        => [upper, middle, lower]),
    ind!(
        ema,
        "overlap",
        "Exponential Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(fcb, "overlap", "Fractal Chaos Bands: most recent up-fractal high (upper) and down-fractal low (lower), carried forward", [high, low], []
        => [upper, lower]),
    ind!(fibpivots, "overlap", "Fibonacci Pivot Points from the prior bar's HLC", [high, low, close], []
        => [pp, r1, r2, r3, s1, s2, s3]),
    ind!(
        frama,
        "overlap",
        "Fractal Adaptive Moving Average (Ehlers): EMA whose smoothing adapts to the fractal dimension over an even period (odd periods round down)",
        [high, low, close],
        [(period, 16)]
    ),
    ind!(
        fwma,
        "overlap",
        "Fibonacci Weighted Moving Average: weights F_2..F_(p+1), newest weight largest",
        [values],
        [(period, 10)]
    ),
    ind!(
        gaussian,
        "overlap",
        "Ehlers 4-pole Gaussian Filter",
        [values],
        [(period, 20)]
    ),
    ind!(
        gd,
        "overlap",
        "Generalized DEMA: (1+v)*EMA - v*EMA(EMA); v=0 is EMA, v=1 is DEMA",
        [values],
        [(period, 10), (v, 0.7)]
    ),
    ind!(hilo, "overlap", "Gann Hi-Lo Activator: the SMA selected by the trend, and direction (+1/-1)", [high, low, close], [(high_length, 13), (low_length, 21)]
        => [hilo, direction]),
    ind!(
        hma,
        "overlap",
        "Hull Moving Average: WMA(2*WMA(p/2) - WMA(p), sqrt(p))",
        [values],
        [(period, 20)]
    ),
    ind!(
        httrendline,
        "overlap",
        "Hilbert Transform Instantaneous Trendline",
        [values],
        []
    ),
    ind!(
        hwma,
        "overlap",
        "Holt-Winters Moving Average: triple exponential smoothing with level (na), trend (nb) and acceleration (nc) constants",
        [values],
        [(na, 0.2), (nb, 0.1), (nc, 0.1)]
    ),
    ind!(ichimoku, "overlap", "Ichimoku Cloud; each element is what is plotted at that bar (senkou spans shifted forward, chikou = close shifted back by displacement)", [high, low, close], [(tenkan, 9), (kijun, 26), (senkou, 52), (displacement, 26)]
        => [tenkan, kijun, senkou_a, senkou_b, chikou]),
    ind!(
        kama,
        "overlap",
        "Kaufman Adaptive Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(
        ma,
        "overlap",
        "Moving Average; matype selects the kernel: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA (falls back to SMA) 8=T3",
        [values],
        [(period, 30), (matype, 0)]
    ),
    ind!(mama, "overlap", "MESA Adaptive Moving Average", [values], [(fast_limit, 0.5), (slow_limit, 0.05)]
        => [mama, fama]),
    ind!(
        mavp,
        "overlap",
        "Moving Average with Variable Period: a = values, b = per-bar periods (clamped to min_period..max_period). matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA 8=T3",
        [a, b],
        [(min_period, 2), (max_period, 30), (matype, 0)]
    ),
    ind!(
        mcginley,
        "overlap",
        "McGinley Dynamic: MD = MD[-1] + (x - MD[-1]) / (k * period * (x/MD[-1])^4)",
        [values],
        [(period, 10), (k, 0.6)]
    ),
    ind!(
        midpoint,
        "overlap",
        "MidPoint over period: (max + min) / 2",
        [values],
        [(period, 14)]
    ),
    ind!(
        midprice,
        "overlap",
        "MidPoint Price over period: (highest high + lowest low) / 2",
        [high, low],
        [(period, 14)]
    ),
    ind!(
        pwma,
        "overlap",
        "Pascal Weighted Moving Average: binomial-coefficient weights, heaviest in the centre",
        [values],
        [(period, 10)]
    ),
    ind!(
        sar,
        "overlap",
        "Parabolic SAR",
        [high, low],
        [(acceleration, 0.02), (maximum, 0.2)]
    ),
    ind!(
        sarext,
        "overlap",
        "Extended Parabolic SAR with separate long/short acceleration factors",
        [high, low],
        [
            (start_value, 0),
            (offset_on_reverse, 0),
            (acceleration_init_long, 0.02),
            (acceleration_long, 0.02),
            (acceleration_max_long, 0.2),
            (acceleration_init_short, 0.02),
            (acceleration_short, 0.02),
            (acceleration_max_short, 0.2)
        ]
    ),
    ind!(
        sinwma,
        "overlap",
        "Sine Weighted Moving Average: weights sin((k+1)*pi/(p+1))",
        [values],
        [(period, 14)]
    ),
    ind!(
        sma,
        "overlap",
        "Simple Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(
        smma,
        "overlap",
        "Smoothed Moving Average (Wilder's RMA), seeded with the SMA of the first period bars",
        [values],
        [(period, 14)]
    ),
    ind!(
        ssf,
        "overlap",
        "Ehlers Super Smoother Filter (2-pole Butterworth)",
        [values],
        [(period, 10)]
    ),
    ind!(supertrend, "overlap", "SuperTrend: ATR-based trend follower; trend is the active band, direction is +1/-1", [high, low, close], [(period, 10), (multiplier, 3.0)]
        => [trend, direction]),
    ind!(
        swma,
        "overlap",
        "Symmetric Weighted Moving Average: 4-bar [1,2,2,1]/6 filter",
        [values],
        []
    ),
    ind!(
        t3,
        "overlap",
        "Tillson T3",
        [values],
        [(period, 5), (v_factor, 0.7)]
    ),
    ind!(
        tema,
        "overlap",
        "Triple Exponential Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(
        trima,
        "overlap",
        "Triangular Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(
        vidya,
        "overlap",
        "Variable Index Dynamic Average: EMA whose smoothing is scaled by |CMO|/100 over cmo_period",
        [values],
        [(period, 14), (cmo_period, 9)]
    ),
    ind!(vstop, "overlap", "Volatility Stop: ATR-based trailing stop price and direction (+1/-1)", [high, low, close], [(period, 20), (multiplier, 2.0)]
        => [stop, direction]),
    ind!(
        wma,
        "overlap",
        "Weighted Moving Average",
        [values],
        [(period, 30)]
    ),
    ind!(woodie, "overlap", "Woodie Pivot Points from the prior bar's HLC", [high, low, close], []
        => [pp, r1, r2, s1, s2]),
    ind!(
        zlema,
        "overlap",
        "Zero-Lag EMA (Ehlers): EMA of the price de-lagged by (p-1)/2 bars",
        [values],
        [(period, 20)]
    ),
    ind!(
        zlhma,
        "overlap",
        "Zero-Lag Hull Moving Average: HMA of the de-lagged source 2*x - x[(p-1)/2 bars ago]",
        [values],
        [(period, 20)]
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn line(n: usize) -> Vec<f64> {
        (0..n).map(|k| 10.0 + 2.0 * k as f64).collect()
    }

    /// Bars around a close series with a constant true range of 2.
    fn bars(c: &[f64]) -> (Vec<f64>, Vec<f64>) {
        (
            c.iter().map(|v| v + 1.0).collect(),
            c.iter().map(|v| v - 1.0).collect(),
        )
    }

    #[test]
    fn registers_all_47() {
        assert_eq!(ALL.len(), 47);
    }

    #[test]
    fn bbands_brackets_the_mean() {
        let x: Vec<f64> = (0..50).map(|k| 100.0 + (k as f64 * 0.5).sin()).collect();
        let out = bbands(&[&x], &[5.0, 2.0, 2.0, 0.0]);
        assert!(out[0][49] > out[1][49] && out[1][49] > out[2][49]);
        assert!(out[1][3].is_nan());
        // [1..5]: mean 3, population sd sqrt(2)
        let out = bbands(&[&[1.0, 2.0, 3.0, 4.0, 5.0]], &[5.0, 2.0, 1.0, 0.0]);
        assert!(near(out[0][4], 3.0 + 2.0 * 2f64.sqrt()));
        assert!(near(out[2][4], 3.0 - 2f64.sqrt()));
    }

    #[test]
    fn ema_and_smma_values() {
        let x = [1.0, 2.0, 3.0, 4.0, 5.0];
        let e = ema(&[&x], &[3.0]);
        assert!(e[0].is_nan() && e[1].is_nan());
        assert!(near(e[2], 2.0) && near(e[3], 3.0) && near(e[4], 4.0));
        let s = smma(&[&x], &[3.0]);
        assert!(near(s[2], 2.0));
        assert!(near(s[3], (2.0 * 2.0 + 4.0) / 3.0));
    }

    #[test]
    fn dema_tema_track_a_line_exactly() {
        let x = line(40);
        let d = dema(&[&x], &[5.0]);
        let t = tema(&[&x], &[5.0]);
        assert!(d[7].is_nan() && near(d[8], x[8]) && near(d[39], x[39]));
        assert!(t[11].is_nan() && near(t[12], x[12]) && near(t[39], x[39]));
        // gd with v=1 is dema; t3 of a constant is the constant from 6*(p-1)
        let g = gd(&[&x], &[5.0, 1.0]);
        assert!(near(g[20], d[20]));
        let c = vec![7.0; 40];
        let t3v = t3(&[&c], &[3.0, 0.7]);
        assert!(t3v[11].is_nan() && near(t3v[12], 7.0));
    }

    #[test]
    fn wma_matches_core_and_hand_value() {
        let w = wma(&[&[1.0, 2.0, 3.0, 4.0]], &[3.0]);
        assert!(w[1].is_nan());
        assert!(near(w[2], 14.0 / 6.0) && near(w[3], 20.0 / 6.0));
        let mut x: Vec<f64> = (0..300)
            .map(|k| 50.0 + (k as f64 * 0.3).sin() * 9.0)
            .collect();
        x[100] = NAN;
        for n in [1, 2, 7, 30] {
            let (a, b) = (wma_v(&x, n), crate::core::wma(&x, n));
            for k in 0..x.len() {
                assert!(a[k].is_nan() == b[k].is_nan(), "n={n} k={k}");
                assert!(a[k].is_nan() || (a[k] - b[k]).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn hma_tracks_a_line_and_trima_is_centred() {
        let x = line(20);
        // p=4: 2*WMA(2) - WMA(4) leads by slope/3, WMA(2) lags by slope/3
        let h = hma(&[&x], &[4.0]);
        assert!(h[3].is_nan() && near(h[4], x[4]) && near(h[19], x[19]));
        // trima(4) = SMA(SMA(x,3),2) -> weights [1,2,2,1]/6 == swma
        let t = trima(&[&x], &[4.0]);
        let s = swma(&[&x], &[]);
        assert!(t[2].is_nan() && near(t[3], (x[0] + 2.0 * x[1] + 2.0 * x[2] + x[3]) / 6.0));
        assert!(near(t[10], s[10]));
        // zlema of a line with p=3: source leads by one bar, EMA(3) lags by one bar
        // (the pass-through of the first bar leaves a seed error that halves every bar)
        let x = line(60);
        let z = zlema(&[&x], &[3.0]);
        assert!(z[1].is_nan() && near(z[55], x[55]));
    }

    #[test]
    fn kama_values() {
        // monotonic: efficiency ratio 1 -> sc = (2/3)^2
        let x = line(10);
        let k = kama(&[&x], &[3.0]);
        assert!(k[2].is_nan());
        assert!(near(k[3], x[2] + 4.0 / 9.0 * (x[3] - x[2])));
        assert!(near(k[4], k[3] + 4.0 / 9.0 * (x[4] - k[3])));
        // flat: stays put, no division by zero
        let k = kama(&[&[5.0; 10]], &[3.0]);
        assert!(near(k[9], 5.0));
    }

    #[test]
    fn sar_rising_then_reversal() {
        let h = [10.0, 11.0, 12.0, 13.0, 9.5];
        let l = [9.0, 10.0, 11.0, 12.0, 8.0];
        let s = sar(&[&h, &l], &[0.02, 0.2]);
        assert!(s[0].is_nan());
        assert!(near(s[1], 9.0));
        // TA-Lib: 9 + 0.02*(11-9) = 9.04 (clamped only by bar 1's low, 10)
        assert!(near(s[2], 9.04));
        // new EP 12, AF 0.04: 9.04 + 0.04*(12-9.04)
        assert!(near(s[3], 9.04 + 0.04 * (12.0 - 9.04)));
        // bar 4 trades through the stop: SAR flips to the extreme point (13)
        assert!(near(s[4], 13.0));
        let e = sarext(&[&h, &l], &[0.0, 0.0, 0.02, 0.02, 0.2, 0.02, 0.02, 0.2]);
        assert!((1..5).all(|k| near(e[k], s[k])));
        // forced short start at 20
        let e = sarext(&[&h, &l], &[-20.0, 0.0, 0.02, 0.02, 0.2, 0.02, 0.02, 0.2]);
        assert!(near(e[1], 20.0));
    }

    #[test]
    fn supertrend_and_vstop_follow_a_steady_uptrend() {
        let c: Vec<f64> = (0..12).map(|k| 100.0 + k as f64).collect();
        let (h, l) = bars(&c);
        // TR is 2 on every bar, so ATR = 2
        let st = supertrend(&[&h, &l, &c], &[2.0, 1.0]);
        assert!(st[0][1].is_nan() && st[1][1].is_nan());
        for k in 2..12 {
            assert!(near(st[0][k], c[k] - 2.0), "k={k}");
            assert!(near(st[1][k], 1.0));
        }
        let vs = vstop(&[&h, &l, &c], &[2.0, 2.0]);
        assert!(vs[0][1].is_nan());
        assert!(near(vs[0][5], c[5] - 4.0) && near(vs[1][5], 1.0));
        // a crash flips both
        let mut c2 = c.clone();
        c2[11] = 80.0;
        let (h2, l2) = bars(&c2);
        let st = supertrend(&[&h2, &l2, &c2], &[2.0, 1.0]);
        assert!(near(st[1][11], -1.0) && st[0][11] > c2[11]);
        let vs = vstop(&[&h2, &l2, &c2], &[2.0, 2.0]);
        assert!(near(vs[1][11], -1.0) && vs[0][11] > c2[11]);
    }

    #[test]
    fn donchian_midpoint_midprice() {
        let h = [5.0, 7.0, 6.0, 9.0, 8.0];
        let l = [4.0, 5.0, 3.0, 6.0, 7.0];
        let d = donchian(&[&h, &l], &[3.0]);
        assert!(d[0][1].is_nan());
        assert_eq!((d[0][2], d[1][2], d[2][2]), (7.0, 5.0, 3.0));
        assert_eq!((d[0][4], d[1][4], d[2][4]), (9.0, 6.0, 3.0));
        assert_eq!(midprice(&[&h, &l], &[3.0])[4], 6.0);
        assert_eq!(midpoint(&[&h], &[2.0])[2], 6.5);
    }

    #[test]
    fn ichimoku_shifts() {
        let c: Vec<f64> = (0..12).map(|k| k as f64).collect();
        let (h, l) = bars(&c);
        let o = ichimoku(&[&h, &l, &c], &[2.0, 3.0, 4.0, 2.0]);
        // tenkan = (max(h[k-1..=k]) + min(l[k-1..=k]))/2 = k - 0.5
        assert!(o[0][0].is_nan() && near(o[0][5], 4.5));
        assert!(o[1][1].is_nan() && near(o[1][5], 4.0));
        // senkou_a[k] = (tenkan + kijun)[k-2] / 2 ; senkou_b[k] = mid4[k-2]
        assert!(o[2][3].is_nan() && near(o[2][7], (4.5 + 4.0) / 2.0));
        assert!(o[3][4].is_nan() && near(o[3][7], 3.5));
        // chikou[k] = close[k+2]
        assert!(near(o[4][0], 2.0) && near(o[4][9], 11.0) && o[4][10].is_nan());
    }

    #[test]
    fn pivot_points_use_prior_bar() {
        let (o, h, l, c) = ([10.0, 0.0], [12.0, 0.0], [8.0, 0.0], [11.0, 0.0]);
        let p = cpr(&[&h, &l, &c], &[]);
        assert!(p[0][0].is_nan());
        assert!(near(p[0][1], 31.0 / 3.0) && near(p[2][1], 10.0));
        assert!(near(p[1][1], 2.0 * 31.0 / 3.0 - 10.0));
        let cam = camarilla(&[&h, &l, &c], &[]);
        assert!(near(cam[4][1], 11.0 + 4.0 * 1.1 / 2.0) && near(cam[5][1], 11.0 - 4.4 / 12.0));
        let w = woodie(&[&h, &l, &c], &[]);
        assert!(near(w[0][1], 10.5) && near(w[1][1], 13.0) && near(w[4][1], 6.5));
        let f = fibpivots(&[&h, &l, &c], &[]);
        assert!(near(f[2][1], 31.0 / 3.0 + 0.618 * 4.0) && near(f[6][1], 31.0 / 3.0 - 4.0));
        // close > open: x = 2h + l + c = 43
        let d = demarkpiv(&[&o, &h, &l, &c], &[]);
        assert!(near(d[0][1], 10.75) && near(d[1][1], 13.5) && near(d[2][1], 9.5));
    }

    #[test]
    fn alligator_is_lagged_smma() {
        let c: Vec<f64> = (0..40).map(|k| 50.0 + (k as f64 * 0.4).sin()).collect();
        let (h, l) = bars(&c);
        let a = alligator(&[&h, &l], &[]);
        let lips = rma(&c, 5);
        assert!(a[2][6].is_nan() && near(a[2][7], lips[4]) && near(a[2][30], lips[27]));
        assert!(a[0][19].is_nan() && !a[0][20].is_nan());
    }

    #[test]
    fn weighted_averages() {
        let x = [1.0, 2.0, 4.0, 8.0];
        // fibonacci weights 1,1,2 ; pascal weights 1,2,1 ; sine weights for p=3
        assert!(near(fwma(&[&x], &[3.0])[2], (1.0 + 2.0 + 8.0) / 4.0));
        assert!(near(pwma(&[&x], &[3.0])[3], (2.0 + 8.0 + 8.0) / 4.0));
        let s = std::f64::consts::FRAC_1_SQRT_2;
        assert!(near(
            sinwma(&[&x], &[3.0])[2],
            (s + 2.0 + 4.0 * s) / (1.0 + 2.0 * s)
        ));
        assert!(near(swma(&[&x], &[])[3], (1.0 + 4.0 + 8.0 + 8.0) / 6.0));
        // alma with offset 1 and a tiny width collapses onto the newest bar
        assert!(near(alma(&[&x], &[3.0, 1000.0, 1.0])[3], 8.0));
        assert!(alma(&[&x], &[3.0, 6.0, 0.85])[1].is_nan());
    }

    #[test]
    fn ma_dispatch_and_mavp() {
        let x: Vec<f64> = (0..60)
            .map(|k| 20.0 + (k as f64 * 0.2).cos() * 3.0)
            .collect();
        assert!(near(ma(&[&x], &[5.0, 1.0])[40], ema(&[&x], &[5.0])[40]));
        assert!(near(ma(&[&x], &[5.0, 6.0])[40], kama(&[&x], &[5.0])[40]));
        assert!(near(ma(&[&x], &[5.0, 7.0])[40], sma(&[&x], &[5.0])[40]));
        assert_eq!(ma(&[&x], &[1.0, 0.0]), x);
        let periods: Vec<f64> = (0..60).map(|k| if k < 30 { 1.0 } else { 100.0 }).collect();
        let m = mavp(&[&x, &periods], &[2.0, 10.0, 0.0]);
        assert!(near(m[20], (x[19] + x[20]) / 2.0));
        assert!(near(m[50], crate::core::sma(&x, 10)[50]));
    }

    #[test]
    fn recursive_filters_hold_a_constant() {
        let x = vec![42.0; 80];
        assert!(near(mcginley(&[&x], &[10.0, 0.6])[79], 42.0));
        assert!(near(ssf(&[&x], &[10.0])[79], 42.0));
        assert!(near(gaussian(&[&x], &[20.0])[79], 42.0));
        assert!(near(hwma(&[&x], &[0.2, 0.1, 0.1])[79], 42.0));
        assert!(near(vidya(&[&x], &[14.0, 9.0])[79], 42.0));
        assert!(near(frama(&[&x, &x, &x], &[16.0])[79], 42.0));
        assert!(near(httrendline(&[&x], &[])[79], 42.0));
        let m = mama(&[&x], &[0.5, 0.05]);
        assert!(m[0][31].is_nan() && near(m[0][32], 42.0) && near(m[1][79], 42.0));
        // first McGinley step: 10 + (11 - 10) / (0.6 * 10 * 1.1^4)
        let md = mcginley(&[&[10.0, 11.0]], &[10.0, 0.6]);
        assert!(near(md[0], 10.0) && near(md[1], 10.0 + 1.0 / (6.0 * 1.1f64.powi(4))));
    }

    #[test]
    fn vidya_trend_uses_full_alpha() {
        // straight line: |CMO| = 100, so VIDYA is an EMA with alpha = 2/(p+1)
        let x = line(12);
        let v = vidya(&[&x], &[3.0, 2.0]);
        assert!(v[1].is_nan() && near(v[2], x[2]));
        assert!(near(v[3], 0.5 * x[3] + 0.5 * x[2]));
    }

    #[test]
    fn hilo_chandelier_cksp_fcb() {
        let c: Vec<f64> = (0..12).map(|k| 100.0 + k as f64).collect();
        let (h, l) = bars(&c);
        let hl = hilo(&[&h, &l, &c], &[2.0, 3.0]);
        assert!(hl[0][1].is_nan());
        assert!(near(hl[0][5], c[4] - 1.0) && near(hl[1][5], 1.0));
        // ATR = 2: long exit = highest high - 3*2, short exit = lowest low + 3*2
        let ce = chandexit(&[&h, &l, &c], &[3.0, 3.0]);
        assert!(ce[0][2].is_nan());
        assert!(near(ce[0][6], h[6] - 6.0) && near(ce[1][6], l[4] + 6.0));
        let ck = cksp(&[&h, &l, &c], &[3.0, 1.0, 2.0]);
        assert!(ck[0][3].is_nan());
        assert!(near(ck[0][6], h[6] - 2.0) && near(ck[1][6], l[5] + 2.0));
        let fh = [1.0, 2.0, 5.0, 2.0, 1.0, 1.0, 1.0];
        let fl = [1.0, 0.5, 0.2, 0.5, 1.0, 1.0, 1.0];
        let f = fcb(&[&fh, &fl], &[]);
        assert!(f[0][1].is_nan() && near(f[0][2], 5.0) && near(f[0][6], 5.0));
        assert!(near(f[1][2], 0.2) && near(f[1][6], 0.2));
    }

    #[test]
    fn nan_gap_only_blanks_the_gap_for_stateful_indicators() {
        let mut c: Vec<f64> = (0..80)
            .map(|k| 100.0 + (k as f64 * 0.3).sin() * 5.0)
            .collect();
        let (h, l) = bars(&c);
        let clean = kama(&[&c], &[10.0]);
        c[40] = NAN;
        let gappy = kama(&[&c], &[10.0]);
        assert!(gappy[40].is_nan() && !gappy[41].is_nan() && near(gappy[39], clean[39]));
        let st = supertrend(&[&h, &l, &c], &[10.0, 3.0]);
        assert!(st[0][40].is_nan() && !st[0][41].is_nan());
        let s = sar(&[&h, &l], &[0.02, 0.2]);
        assert!(s[1..].iter().all(|v| v.is_finite()));
    }
}
