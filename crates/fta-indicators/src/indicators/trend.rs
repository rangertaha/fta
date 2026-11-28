//! trend indicators.

#![allow(unused_imports)]
use crate::core::*;
use crate::{IndicatorDef, ind};

/// True range with NaN on the first bar (Wilder seeds from bar 1).
fn tr_from_bar1(h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    let mut tr = true_range(h, l, c);
    if let Some(first) = tr.first_mut() {
        *first = NAN;
    }
    tr
}

/// Wilder ADX: first value at index `2n - 1`.
fn adx_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let len = h.len();
    let (mut pdm, mut mdm) = (nan_vec(len), nan_vec(len));
    for i in 1..len {
        let (up, dn) = (h[i] - h[i - 1], l[i - 1] - l[i]);
        if up.is_nan() || dn.is_nan() {
            continue;
        }
        pdm[i] = if up > dn && up > 0.0 { up } else { 0.0 };
        mdm[i] = if dn > up && dn > 0.0 { dn } else { 0.0 };
    }
    // Ratios of Wilder averages equal ratios of Wilder sums.
    let dx = zip3(
        &rma(&pdm, n),
        &rma(&mdm, n),
        &rma(&tr_from_bar1(h, l, c), n),
        |p, m, t| {
            if p.is_nan() || m.is_nan() || t.is_nan() {
                NAN
            } else if t > 0.0 && p + m > 0.0 {
                100.0 * (p - m).abs() / (p + m)
            } else {
                0.0
            }
        },
    );
    rma(&dx, n)
}

fn compare(x: &[f64], n: usize, f: impl Fn(f64, f64) -> bool) -> Vec<f64> {
    zip2(x, &shift(x, n), |a, b| {
        if a.is_nan() || b.is_nan() {
            NAN
        } else if f(a, b) {
            1.0
        } else {
            0.0
        }
    })
}

/// Outputs: adx, signal.
fn adxsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let a = adx_v(i[0], i[1], i[2], period(p[0]));
    let s = ema(&a, period(p[1]));
    vec![a, s]
}

fn csi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (h, l, c, n) = (i[0], i[1], i[2], period(p[0]));
    let a = adx_v(h, l, c, n);
    let adxr = zip2(&a, &shift(&a, n - 1), |x, y| (x + y) / 2.0);
    zip2(&adxr, &rma(&tr_from_bar1(h, l, c), n), |r, t| r * t * p[1])
}

fn decay(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let step = 1.0 / period(p[0]) as f64;
    let mut prev: Option<f64> = None;
    i[0].iter()
        .map(|&x| {
            if x.is_nan() {
                return NAN;
            }
            let v = match prev {
                None => x,
                Some(q) => x.max(q - step).max(0.0),
            };
            prev = Some(v);
            v
        })
        .collect()
}

fn decreasing(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    compare(i[0], period(p[0]), |a, b| a < b)
}

/// Outputs: up, down (1.0 on the centre bar of a 5-bar fractal, else 0.0).
/// The first and last two bars cannot be classified and are NaN.
fn fractal(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l) = (i[0], i[1]);
    let n = h.len();
    let (mut up, mut down) = (nan_vec(n), nan_vec(n));
    let mark = |x: &[f64], c: usize, f: fn(f64, f64) -> bool| {
        let w = [x[c - 2], x[c - 1], x[c + 1], x[c + 2]];
        if x[c].is_nan() || w.iter().any(|v| v.is_nan()) {
            NAN
        } else if w.iter().all(|&v| f(x[c], v)) {
            1.0
        } else {
            0.0
        }
    };
    for c in 2..n.saturating_sub(2) {
        up[c] = mark(h, c, |a, b| a > b);
        down[c] = mark(l, c, |a, b| a < b);
    }
    vec![up, down]
}

fn increasing(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    compare(i[0], period(p[0]), |a, b| a > b)
}

fn trendscore(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let dir = map(&diff(i[0], 1), |d| {
        if d.is_nan() {
            NAN
        } else if d > 0.0 {
            1.0
        } else if d < 0.0 {
            -1.0
        } else {
            0.0
        }
    });
    rolling_sum(&dir, period(p[0]))
}

fn ttmtrend(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let avg = sma(&zip2(i[0], i[1], |h, l| (h + l) / 2.0), period(p[0]));
    zip2(i[2], &avg, |c, a| {
        if c.is_nan() || a.is_nan() {
            NAN
        } else if c > a {
            1.0
        } else {
            -1.0
        }
    })
}

fn vhf(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (x, n) = (i[0], period(p[0]));
    let path = rolling_sum(&map(&diff(x, 1), f64::abs), n);
    zip3(&highest(x, n), &lowest(x, n), &path, |hi, lo, s| {
        if s == 0.0 { NAN } else { (hi - lo) / s }
    })
}

pub static ALL: &[IndicatorDef] = &[
    ind!(adxsignal, "trend", "ADX with an EMA signal line", [high, low, close], [(period, 14), (signal_period, 9)]
        => [adx, signal]),
    ind!(
        csi,
        "trend",
        "Commodity Selection Index (simplified): scalar * ADXR(period) * ATR(period)",
        [high, low, close],
        [(period, 14), (scalar, 1.0)]
    ),
    ind!(
        decay,
        "trend",
        "Linear decay: max(value, previous output - 1/period, 0)",
        [values],
        [(period, 5)]
    ),
    ind!(
        decreasing,
        "trend",
        "1 when value < value[-period], else 0",
        [values],
        [(period, 1)]
    ),
    ind!(fractal, "trend", "Bill Williams Fractals: 1 on the centre bar of a 5-bar pattern (confirmed two bars later)",
        [high, low], [] => [up, down]),
    ind!(
        increasing,
        "trend",
        "1 when value > value[-period], else 0",
        [values],
        [(period, 1)]
    ),
    ind!(
        trendscore,
        "trend",
        "Sum of sign(change) over the last period bars; range [-period, +period]",
        [values],
        [(period, 14)]
    ),
    ind!(
        ttmtrend,
        "trend",
        "TTM Trend: +1 if close > SMA((high + low) / 2, period), else -1",
        [high, low, close],
        [(period, 6)]
    ),
    ind!(
        vhf,
        "trend",
        "Vertical Horizontal Filter: (highest - lowest) / SUM(|change|) over period",
        [values],
        [(period, 28)]
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_series(got: &[f64], want: &[f64]) {
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, w) in got.iter().zip(want) {
            assert!(
                (g.is_nan() && w.is_nan()) || (g - w).abs() < 1e-9,
                "got {got:?}, want {want:?}"
            );
        }
    }

    #[test]
    fn increasing_and_decreasing() {
        let x = [1.0, 2.0, 2.0, 1.0, 3.0];
        assert_series(&increasing(&[&x], &[1.0]), &[NAN, 1.0, 0.0, 0.0, 1.0]);
        assert_series(&decreasing(&[&x], &[1.0]), &[NAN, 0.0, 0.0, 1.0, 0.0]);
        assert_series(&increasing(&[&x], &[2.0]), &[NAN, NAN, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn vhf_hand_calc() {
        let x = [1.0, 2.0, 4.0, 3.0];
        assert_series(&vhf(&[&x], &[2.0]), &[NAN, NAN, 2.0 / 3.0, 1.0 / 3.0]);
        // flat series: zero path length -> NaN, not infinity
        assert!(vhf(&[&[5.0; 6]], &[2.0]).iter().all(|v| v.is_nan()));
    }

    #[test]
    fn trendscore_and_decay() {
        let x = [1.0, 2.0, 4.0, 3.0, 3.0];
        assert_series(&trendscore(&[&x], &[2.0]), &[NAN, NAN, 2.0, 0.0, -1.0]);
        let d = [1.0, 0.0, 0.0, 0.9, 0.0];
        assert_series(&decay(&[&d], &[5.0]), &[1.0, 0.8, 0.6, 0.9, 0.7]);
        assert_series(&decay(&[&[0.3, 0.0, 0.0]], &[5.0]), &[0.3, 0.1, 0.0]);
    }

    #[test]
    fn fractal_marks_centre_bar() {
        let h = [1.0, 2.0, 5.0, 2.0, 1.0, 1.0, 1.0];
        let l = [5.0, 4.0, 1.0, 4.0, 5.0, 5.0, 5.0];
        let out = fractal(&[&h, &l], &[]);
        assert_series(&out[0], &[NAN, NAN, 1.0, 0.0, 0.0, NAN, NAN]);
        assert_series(&out[1], &[NAN, NAN, 1.0, 0.0, 0.0, NAN, NAN]);
    }

    #[test]
    fn ttmtrend_sign() {
        let h = [2.0, 4.0, 6.0, 4.0];
        let l = [0.0, 2.0, 4.0, 2.0];
        let c = [1.0, 4.0, 3.0, 4.0];
        // SMA(hl2, 2) = [_, 2, 4, 4]
        assert_series(&ttmtrend(&[&h, &l, &c], &[2.0]), &[NAN, 1.0, -1.0, -1.0]);
    }

    #[test]
    fn adx_and_csi_on_steady_uptrend() {
        let l: Vec<f64> = (0..40).map(f64::from).collect();
        let h: Vec<f64> = l.iter().map(|x| x + 1.0).collect();
        let c: Vec<f64> = l.iter().map(|x| x + 0.5).collect();
        let out = adxsignal(&[&h, &l, &c], &[5.0, 3.0]);
        // +DM = 1 and -DM = 0 on every bar -> DX = ADX = 100 from index 2n-1
        assert!(out[0][8].is_nan());
        assert!((out[0][9] - 100.0).abs() < 1e-9 && (out[0][39] - 100.0).abs() < 1e-9);
        assert!(out[1][10].is_nan() && (out[1][11] - 100.0).abs() < 1e-9);
        // ADXR valid from 3n-2; TR = 1.5 on every bar after the first
        let s = csi(&[&h, &l, &c], &[5.0, 2.0]);
        assert!(s[12].is_nan());
        assert!((s[13] - 300.0).abs() < 1e-9);
    }
}
