//! Shared numeric primitives for indicators.
//!
//! Conventions (all indicators follow them):
//! - A series is `&[f64]` for one instrument, ordered by time.
//! - "No value" is `f64::NAN` (SQL `NULL`). Outputs have the input's length.
//! - Rolling functions emit `NaN` until a full window of valid values exists,
//!   and `NaN` whenever the current window contains a `NaN` (or ±inf).
//! - Rolling sums / extrema are O(n) regardless of the period.

use std::collections::VecDeque;

pub const NAN: f64 = f64::NAN;

/// Convert a numeric parameter to a window length (>= 1).
/// Largest window / parameter magnitude accepted anywhere (1M bars). Bounds
/// allocations so no parameter can abort the process (e.g. `alma(close, 1e15)`).
pub const MAX_PERIOD: usize = 1_000_000;

pub fn period(p: f64) -> usize {
    if p.is_finite() && p >= 1.0 {
        (p as usize).min(MAX_PERIOD)
    } else {
        1
    }
}

pub fn nan_vec(n: usize) -> Vec<f64> {
    vec![NAN; n]
}

/// Element-wise combination of two series.
pub fn zip2(a: &[f64], b: &[f64], f: impl Fn(f64, f64) -> f64) -> Vec<f64> {
    a.iter().zip(b).map(|(x, y)| f(*x, *y)).collect()
}

/// Element-wise combination of three series.
pub fn zip3(a: &[f64], b: &[f64], c: &[f64], f: impl Fn(f64, f64, f64) -> f64) -> Vec<f64> {
    (0..a.len()).map(|i| f(a[i], b[i], c[i])).collect()
}

pub fn map(a: &[f64], f: impl Fn(f64) -> f64) -> Vec<f64> {
    a.iter().map(|x| f(*x)).collect()
}

/// `x[t] - x[t-k]` (NaN for the first `k`).
pub fn diff(x: &[f64], k: usize) -> Vec<f64> {
    (0..x.len())
        .map(|i| if i >= k { x[i] - x[i - k] } else { NAN })
        .collect()
}

/// `x[t-k]` (NaN for the first `k`).
pub fn shift(x: &[f64], k: usize) -> Vec<f64> {
    (0..x.len())
        .map(|i| if i >= k { x[i - k] } else { NAN })
        .collect()
}

/// Running total; NaN inputs are skipped (treated as 0).
pub fn cumsum(x: &[f64]) -> Vec<f64> {
    let mut acc = 0.0;
    x.iter()
        .map(|v| {
            if !v.is_nan() {
                acc += v;
            }
            acc
        })
        .collect()
}

pub fn mean(w: &[f64]) -> f64 {
    w.iter().sum::<f64>() / w.len() as f64
}

/// Population standard deviation of a slice.
pub fn stdev_pop(w: &[f64]) -> f64 {
    let m = mean(w);
    (w.iter().map(|v| (v - m).powi(2)).sum::<f64>() / w.len() as f64).sqrt()
}

/// Apply `f` to every full trailing window of length `n` (O(n*k)); NaN if the
/// window contains NaN. Prefer the specialised O(n) functions below when they fit.
pub fn rolling(x: &[f64], n: usize, f: impl Fn(&[f64]) -> f64) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    if n == 0 || x.len() < n {
        return out;
    }
    let mut nans = x[..n - 1].iter().filter(|v| v.is_nan()).count();
    for i in (n - 1)..x.len() {
        if x[i].is_nan() {
            nans += 1;
        }
        if nans == 0 {
            out[i] = f(&x[i + 1 - n..=i]);
        }
        if x[i + 1 - n].is_nan() {
            nans -= 1;
        }
    }
    out
}

/// Rolling sum, O(n), numerically stable (see [`window_sums`]).
pub fn rolling_sum(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let k = n as f64;
    window_sums(x, n, |i, c, s1, _, _| out[i] = s1 + k * c);
    out
}

/// Simple moving average, O(n).
pub fn sma(x: &[f64], n: usize) -> Vec<f64> {
    let k = n as f64;
    rolling_sum(x, n).into_iter().map(|s| s / k).collect()
}

/// Sliding-window sums over every full, NaN-free window of length `n`,
/// computed in O(len) and numerically stable: values are shifted by `c` (the
/// first value of the window at the last full recompute) and the sums are
/// recomputed from scratch every `n` steps, so neither large price levels nor
/// long series accumulate round-off. Calls `f(i, c, s1, s2, w)` for the window
/// ending at `i`, where (d = x - c, k = 0..n-1 within the window):
/// `s1 = Σd`, `s2 = Σd²`, `w = Σk·d`.
pub fn window_sums(x: &[f64], n: usize, mut f: impl FnMut(usize, f64, f64, f64, f64)) {
    if n == 0 || x.len() < n {
        return;
    }
    // nan_prefix[i] = number of NaNs in x[..i] -> O(1) "window has NaN" test
    let mut nan_prefix = Vec::with_capacity(x.len() + 1);
    nan_prefix.push(0usize);
    for v in x {
        // ±inf counts as missing too: one inf must not poison later windows
        nan_prefix.push(nan_prefix.last().unwrap() + usize::from(!v.is_finite()));
    }
    let nf = n as f64;
    let (mut c, mut s1, mut s2, mut w) = (0.0, 0.0, 0.0, 0.0);
    let mut valid = false;
    let mut since = 0usize;
    for i in (n - 1)..x.len() {
        let start = i + 1 - n;
        if nan_prefix[i + 1] - nan_prefix[start] > 0 {
            valid = false;
            continue;
        }
        if !valid || since >= n {
            c = x[start];
            (s1, s2, w) = (0.0, 0.0, 0.0);
            for (k, v) in x[start..=i].iter().enumerate() {
                let d = v - c;
                s1 += d;
                s2 += d * d;
                w += k as f64 * d;
            }
            valid = true;
            since = 0;
        } else {
            let old = x[start - 1] - c;
            let d = x[i] - c;
            w = w - (s1 - old) + (nf - 1.0) * d;
            s1 = s1 - old + d;
            s2 = s2 - old * old + d * d;
            since += 1;
        }
        f(i, c, s1, s2, w);
    }
}

/// Rolling population variance, O(n), numerically stable (see [`window_sums`]).
pub fn variance(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let k = n as f64;
    window_sums(x, n, |i, _, s1, s2, _| {
        // clamp tiny negative round-off
        out[i] = ((s2 / k) - (s1 / k).powi(2)).max(0.0);
    });
    out
}

/// Rolling population standard deviation, O(n).
pub fn stddev(x: &[f64], n: usize) -> Vec<f64> {
    variance(x, n).into_iter().map(f64::sqrt).collect()
}

fn rolling_extreme(x: &[f64], n: usize, better: impl Fn(f64, f64) -> bool) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    if n == 0 {
        return out;
    }
    let mut dq: VecDeque<usize> = VecDeque::new();
    let mut nans = 0usize;
    for i in 0..x.len() {
        if x[i].is_nan() {
            nans += 1;
        } else {
            while dq.back().is_some_and(|&j| better(x[i], x[j])) {
                dq.pop_back();
            }
            dq.push_back(i);
        }
        if i >= n {
            if x[i - n].is_nan() {
                nans -= 1;
            }
            if dq.front() == Some(&(i - n)) {
                dq.pop_front();
            }
        }
        if i + 1 >= n && nans == 0 {
            out[i] = x[*dq.front().expect("window has values")];
        }
    }
    out
}

/// Rolling maximum, O(n).
pub fn highest(x: &[f64], n: usize) -> Vec<f64> {
    rolling_extreme(x, n, |new, old| new >= old)
}

/// Rolling minimum, O(n).
pub fn lowest(x: &[f64], n: usize) -> Vec<f64> {
    rolling_extreme(x, n, |new, old| new <= old)
}

/// Exponential smoothing with factor `alpha`, seeded with the SMA of the first
/// `n` consecutive valid values. A NaN input after seeding emits NaN and keeps state.
pub fn smooth(x: &[f64], n: usize, alpha: f64) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let n = n.max(1);
    let mut run = 0usize;
    let mut state: Option<f64> = None;
    for i in 0..x.len() {
        let v = x[i];
        match state {
            None => {
                if v.is_nan() {
                    run = 0;
                    continue;
                }
                run += 1;
                if run >= n {
                    let s = mean(&x[i + 1 - n..=i]);
                    state = Some(s);
                    out[i] = s;
                }
            }
            Some(prev) => {
                if v.is_nan() {
                    continue;
                }
                let s = alpha * v + (1.0 - alpha) * prev;
                state = Some(s);
                out[i] = s;
            }
        }
    }
    out
}

/// Exponential moving average (alpha = 2/(n+1), SMA-seeded like TA-Lib).
pub fn ema(x: &[f64], n: usize) -> Vec<f64> {
    smooth(x, n, 2.0 / (n as f64 + 1.0))
}

/// Wilder's smoothing / RMA / SMMA (alpha = 1/n).
pub fn rma(x: &[f64], n: usize) -> Vec<f64> {
    smooth(x, n, 1.0 / n.max(1) as f64)
}

/// Linearly weighted moving average (most recent weight = n).
pub fn wma(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let denom = n as f64 * (n as f64 + 1.0) / 2.0;
    // Σ(k+1)·x = Σk·d + Σd + c·denom  (weights 1..n, d = x - c)
    window_sums(x, n, |i, c, s1, _, w| out[i] = (w + s1) / denom + c);
    out
}

/// True range. The first bar (no previous close) is `high - low`.
pub fn true_range(h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    (0..c.len())
        .map(|i| {
            let hl = h[i] - l[i];
            if i == 0 || c[i - 1].is_nan() {
                hl
            } else {
                hl.max((h[i] - c[i - 1]).abs()).max((l[i] - c[i - 1]).abs())
            }
        })
        .collect()
}

/// Average true range (Wilder).
pub fn atr(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    rma(&true_range(h, l, c), n)
}

/// (high + low + close) / 3
pub fn typical_price(h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    zip3(h, l, c, |h, l, c| (h + l + c) / 3.0)
}

/// Least-squares line over each trailing window: returns (slope, intercept)
/// with x = 0..n-1, so the fitted value at the last bar is `intercept + slope*(n-1)`.
pub fn linreg(x: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let mut slope = nan_vec(x.len());
    let mut icpt = nan_vec(x.len());
    if n < 2 {
        return (slope, icpt);
    }
    let k = n as f64;
    let sx = k * (k - 1.0) / 2.0;
    let sxx = (k - 1.0) * k * (2.0 * k - 1.0) / 6.0;
    let denom = k * sxx - sx * sx;
    // Slope is shift-invariant, so the shifted sums give it directly; O(n).
    window_sums(x, n, |i, c, s1, _, w| {
        let b = (k * w - sx * s1) / denom;
        slope[i] = b;
        icpt[i] = (s1 / k + c) - b * sx / k;
    });
    (slope, icpt)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn sma_and_nan_gaps() {
        let v = sma(&[1.0, 2.0, 3.0, 4.0], 2);
        assert!(v[0].is_nan());
        assert_eq!(&v[1..], &[1.5, 2.5, 3.5]);
        let v = sma(&[1.0, NAN, 3.0, 4.0], 2);
        assert!(v[1].is_nan() && v[2].is_nan());
        assert_eq!(v[3], 3.5);
    }

    #[test]
    fn extremes_match_naive() {
        let x: Vec<f64> = (0..200)
            .map(|i| ((i * 37) % 23) as f64 - (i as f64 * 0.01))
            .collect();
        for n in [1, 3, 14] {
            let hi = highest(&x, n);
            let lo = lowest(&x, n);
            let nh = rolling(&x, n, |w| w.iter().cloned().fold(f64::MIN, f64::max));
            let nl = rolling(&x, n, |w| w.iter().cloned().fold(f64::MAX, f64::min));
            for i in 0..x.len() {
                assert!(hi[i] == nh[i] || (hi[i].is_nan() && nh[i].is_nan()));
                assert!(lo[i] == nl[i] || (lo[i].is_nan() && nl[i].is_nan()));
            }
        }
    }

    #[test]
    fn stddev_matches_naive() {
        let x: Vec<f64> = (0..100)
            .map(|i| (i as f64 * 0.7).sin() * 10.0 + 50.0)
            .collect();
        let a = stddev(&x, 10);
        let b = rolling(&x, 10, stdev_pop);
        for i in 9..x.len() {
            assert!((a[i] - b[i]).abs() < 1e-7);
        }
    }

    fn naive_wma(x: &[f64], n: usize) -> Vec<f64> {
        let denom = (n * (n + 1)) as f64 / 2.0;
        rolling(x, n, |w| {
            w.iter()
                .enumerate()
                .map(|(k, v)| (k + 1) as f64 * v)
                .sum::<f64>()
                / denom
        })
    }

    #[test]
    fn sliding_sums_match_naive_with_gaps_and_large_offsets() {
        // large price level, tiny moves, NaN gaps, many recompute cycles
        let mut x: Vec<f64> = (0..5000)
            .map(|i| 100_000.0 + ((i * 7919) % 101) as f64 * 0.01)
            .collect();
        x[1234] = NAN;
        x[3000] = NAN;
        for n in [1, 2, 3, 14, 200] {
            let (wa, wb) = (wma(&x, n), naive_wma(&x, n));
            let (va, vb) = (variance(&x, n), rolling(&x, n, |w| stdev_pop(w).powi(2)));
            let (sa, _) = linreg(&x, n);
            let sb = rolling(&x, n, |w| {
                let k = w.len() as f64;
                let mx = (k - 1.0) / 2.0;
                let my = mean(w);
                let num: f64 = w
                    .iter()
                    .enumerate()
                    .map(|(i, v)| (i as f64 - mx) * (v - my))
                    .sum();
                let den: f64 = (0..w.len()).map(|i| (i as f64 - mx).powi(2)).sum();
                if den == 0.0 { NAN } else { num / den }
            });
            for i in 0..x.len() {
                assert_eq!(wa[i].is_nan(), wb[i].is_nan(), "wma nan n={n} i={i}");
                assert_eq!(va[i].is_nan(), vb[i].is_nan(), "var nan n={n} i={i}");
                if !wa[i].is_nan() {
                    assert!((wa[i] - wb[i]).abs() < 1e-7, "wma n={n} i={i}");
                    assert!(
                        (va[i] - vb[i]).abs() < 1e-9,
                        "var n={n} i={i}: {} {}",
                        va[i],
                        vb[i]
                    );
                }
                if n >= 2 && !sa[i].is_nan() {
                    assert!((sa[i] - sb[i]).abs() < 1e-9, "slope n={n} i={i}");
                }
            }
        }
    }

    #[test]
    fn infinity_does_not_poison_later_windows() {
        let mut x: Vec<f64> = (0..10).map(|i| i as f64).collect();
        x[3] = f64::INFINITY;
        let s = sma(&x, 2);
        assert!(s[3].is_nan() && s[4].is_nan());
        assert_eq!(s[5], 4.5);
        assert_eq!(s[9], 8.5);
    }

    #[test]
    fn rolling_sum_does_not_drift_after_a_huge_value() {
        let mut x = vec![1.0; 2000];
        x[10] = 1e17;
        let s = rolling_sum(&x, 3);
        assert_eq!(s[1999], 3.0);
    }

    #[test]
    fn variance_of_constant_series_is_exactly_zero() {
        let x = vec![100.1; 50];
        assert!(variance(&x, 10)[20] == 0.0);
        assert!(stddev(&x, 10)[49] == 0.0);
    }

    #[test]
    fn variance_is_nan_during_warmup_and_gaps() {
        let v = variance(&[1.0, 2.0, 3.0, NAN, 5.0, 6.0, 7.0], 3);
        assert!(v[0].is_nan() && v[1].is_nan());
        assert!(v[3].is_nan() && v[4].is_nan() && v[5].is_nan());
        assert!(!v[2].is_nan() && !v[6].is_nan());
    }

    #[test]
    fn ema_seeded_with_sma() {
        let v = ema(&[1.0, 2.0, 3.0, 4.0], 3);
        assert!(v[1].is_nan());
        assert!(close(v[2], 2.0));
        assert!(close(v[3], 3.0));
    }

    #[test]
    fn linreg_recovers_line() {
        let x: Vec<f64> = (0..20).map(|i| 3.0 + 2.0 * i as f64).collect();
        let (s, b) = linreg(&x, 5);
        assert!(close(s[10], 2.0));
        assert!(close(b[10] + s[10] * 4.0, x[10]));
    }
}
