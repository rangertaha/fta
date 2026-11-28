//! statistic indicators.

#![allow(unused_imports)]
use crate::core as k;
use crate::core::*;
use crate::{IndicatorDef, ind};

/// `a / b`, NaN when the divisor is zero or the result is not finite.
fn div(a: f64, b: f64) -> f64 {
    let v = a / b;
    if b == 0.0 || !v.is_finite() { NAN } else { v }
}

/// Rolling population variance, NaN during warm-up (`core::variance` yields 0 there).
fn var_pop(x: &[f64], n: usize) -> Vec<f64> {
    zip2(&k::variance(x, n), &rolling_sum(x, n), |v, valid| {
        if valid.is_nan() { NAN } else { v }
    })
}

/// `100 * (x[t] - x[t-n]) / x[t-n]`.
fn pctret_v(x: &[f64], n: usize) -> Vec<f64> {
    zip2(x, &shift(x, n), |v, prev| div(100.0 * (v - prev), prev))
}

/// `(x - SMA(x, n)) / population stddev(x, n)`.
fn zscore_v(x: &[f64], n: usize) -> Vec<f64> {
    zip3(x, &k::sma(x, n), &var_pop(x, n), |v, m, var| {
        div(v - m, var.sqrt())
    })
}

/// (slope, value of the fitted line at the last bar of each window).
fn linreg_last(x: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let (slope, icpt) = linreg(x, n);
    let last = zip2(&slope, &icpt, |s, b| b + s * (n as f64 - 1.0));
    (slope, last)
}

/// Apply `f` to every full trailing window, presented in ascending order.
/// The sorted window is maintained incrementally; NaN in the window gives NaN.
fn rolling_sorted(x: &[f64], n: usize, f: impl Fn(&[f64]) -> f64) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    if n == 0 || n > x.len() {
        return out;
    }
    let mut w: Vec<f64> = Vec::with_capacity(n);
    for i in 0..x.len() {
        if i >= n {
            let old = x[i - n];
            if !old.is_nan() {
                let pos = w.partition_point(|v| *v < old);
                w.remove(pos);
            }
        }
        if !x[i].is_nan() {
            let pos = w.partition_point(|v| *v < x[i]);
            w.insert(pos, x[i]);
        }
        if w.len() == n {
            out[i] = f(&w);
        }
    }
    out
}

fn beta(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let nf = n as f64;
    let ret = |s: &[f64]| zip2(s, &shift(s, 1), |v, prev| div(v, prev) - 1.0);
    // regress the returns of `a` (y) on the returns of `b` (x)
    let (y, x) = (ret(i[0]), ret(i[1]));
    let sx = rolling_sum(&x, n);
    let sy = rolling_sum(&y, n);
    let sxx = rolling_sum(&zip2(&x, &x, |a, b| a * b), n);
    let sxy = rolling_sum(&zip2(&x, &y, |a, b| a * b), n);
    (0..sx.len())
        .map(|t| div(nf * sxy[t] - sx[t] * sy[t], nf * sxx[t] - sx[t] * sx[t]))
        .collect()
}

fn correl(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let nf = n as f64;
    let (x, y) = (i[0], i[1]);
    let sx = rolling_sum(x, n);
    let sy = rolling_sum(y, n);
    let sxx = rolling_sum(&zip2(x, x, |a, b| a * b), n);
    let syy = rolling_sum(&zip2(y, y, |a, b| a * b), n);
    let sxy = rolling_sum(&zip2(x, y, |a, b| a * b), n);
    (0..sx.len())
        .map(|t| {
            let (mx, my) = (sx[t] / nf, sy[t] / nf);
            let cov = sxy[t] / nf - mx * my;
            let denom = ((sxx[t] / nf - mx * mx) * (syy[t] / nf - my * my)).sqrt();
            if denom > 0.0 { div(cov, denom) } else { NAN }
        })
        .collect()
}

fn entropy(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    // H = -sum(p ln p) with p = v/S  ==  ln S - sum(v ln v) / S   (positive v only)
    let pos = map(i[0], |v| if v > 0.0 || v.is_nan() { v } else { 0.0 });
    let s = rolling_sum(&pos, n);
    let s_log = rolling_sum(&map(&pos, |v| if v > 0.0 { v * v.ln() } else { v }), n);
    zip2(&s, &s_log, |s, sl| {
        if s > 0.0 {
            (s.ln() - sl / s).max(0.0)
        } else {
            NAN
        }
    })
}

fn kurtosis(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    if n < 2 {
        return nan_vec(i[0].len());
    }
    rolling(i[0], n, |w| {
        let m = mean(w);
        let (mut m2, mut m4) = (0.0, 0.0);
        for v in w {
            let d2 = (v - m) * (v - m);
            m2 += d2;
            m4 += d2 * d2;
        }
        let (m2, m4) = (m2 / n as f64, m4 / n as f64);
        div(m4, m2 * m2) - 3.0
    })
}

fn linearreg(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    linreg_last(i[0], period(p[0])).1
}

fn linearregangle(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    map(&linreg(i[0], period(p[0])).0, |s| s.atan().to_degrees())
}

fn linearregintercept(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    // The reference fits with x = 1..=period, so its intercept (x = 0) is the
    // line's value one bar before the window starts.
    let (slope, icpt) = linreg(i[0], period(p[0]));
    zip2(&slope, &icpt, |s, b| b - s)
}

fn linearregslope(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    linreg(i[0], period(p[0])).0
}

fn linregresid(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(i[0], &linreg_last(i[0], period(p[0])).1, |v, fit| v - fit)
}

fn logret(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(i[0], &shift(i[0], period(p[0])), |v, prev| {
        if v > 0.0 && prev > 0.0 {
            (v / prev).ln()
        } else {
            NAN
        }
    })
}

fn mad(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    rolling(i[0], period(p[0]), |w| {
        let m = mean(w);
        w.iter().map(|v| (v - m).abs()).sum::<f64>() / w.len() as f64
    })
}

fn median(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    rolling_sorted(i[0], n, |w| {
        if n % 2 == 1 {
            w[n / 2]
        } else {
            (w[n / 2 - 1] + w[n / 2]) / 2.0
        }
    })
}

fn pctret(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    pctret_v(i[0], period(p[0]))
}

fn quantile(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (n, q) = (period(p[0]), p[1]);
    if !(0.0..=1.0).contains(&q) {
        return nan_vec(i[0].len());
    }
    let pos = q * (n as f64 - 1.0);
    let lo = pos.floor() as usize;
    let hi = (pos.ceil() as usize).min(n - 1);
    let frac = pos - lo as f64;
    rolling_sorted(i[0], n, |w| {
        if lo == hi {
            w[lo]
        } else {
            w[lo] * (1.0 - frac) + w[hi] * frac
        }
    })
}

fn retzscore(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zscore_v(&pctret_v(i[0], 1), period(p[0]))
}

fn skew(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    if n < 2 {
        return nan_vec(i[0].len());
    }
    rolling(i[0], n, |w| {
        let m = mean(w);
        let (mut m2, mut m3) = (0.0, 0.0);
        for v in w {
            let d = v - m;
            m2 += d * d;
            m3 += d * d * d;
        }
        let (m2, m3) = (m2 / n as f64, m3 / n as f64);
        div(m3, m2.powf(1.5))
    })
}

fn slopepct(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (slope, last) = linreg_last(i[0], period(p[0]));
    zip2(&slope, &last, |s, v| div(100.0 * s, v))
}

fn stddev(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    map(&var_pop(i[0], period(p[0])), |v| v.sqrt() * p[1])
}

fn tsf(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let (slope, icpt) = linreg(i[0], n);
    zip2(&slope, &icpt, |s, b| b + s * n as f64)
}

fn variance(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    var_pop(i[0], period(p[0]))
}

fn zscore(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zscore_v(i[0], period(p[0]))
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        beta,
        "statistic",
        "Beta: regression slope of the one-bar returns of `a` on the one-bar returns of `b`",
        [a, b],
        [(period, 5)]
    ),
    ind!(
        correl,
        "statistic",
        "Pearson correlation coefficient",
        [a, b],
        [(period, 30)]
    ),
    ind!(
        entropy,
        "statistic",
        "Shannon entropy (natural log) of the window normalised to a probability distribution; non-positive values contribute nothing",
        [values],
        [(period, 10)]
    ),
    ind!(
        kurtosis,
        "statistic",
        "Rolling excess kurtosis (population moments): m4 / m2^2 - 3",
        [values],
        [(period, 30)]
    ),
    ind!(
        linearreg,
        "statistic",
        "Linear Regression: fitted value at the current bar",
        [values],
        [(period, 14)]
    ),
    ind!(
        linearregangle,
        "statistic",
        "Linear Regression Angle (degrees)",
        [values],
        [(period, 14)]
    ),
    ind!(
        linearregintercept,
        "statistic",
        "Linear Regression Intercept (line value one bar before the window, x = 1..period)",
        [values],
        [(period, 14)]
    ),
    ind!(
        linearregslope,
        "statistic",
        "Linear Regression Slope",
        [values],
        [(period, 14)]
    ),
    ind!(
        linregresid,
        "statistic",
        "Residual from a rolling linear regression: value - LINEARREG(value, period)",
        [values],
        [(period, 20)]
    ),
    ind!(
        logret,
        "statistic",
        "Natural log return: ln(value / value[period bars ago])",
        [values],
        [(period, 1)]
    ),
    ind!(
        mad,
        "statistic",
        "Mean Absolute Deviation around the rolling mean",
        [values],
        [(period, 30)]
    ),
    ind!(
        median,
        "statistic",
        "Rolling median",
        [values],
        [(period, 30)]
    ),
    ind!(
        pctret,
        "statistic",
        "Percent return: 100 * (value - value[period bars ago]) / value[period bars ago]",
        [values],
        [(period, 1)]
    ),
    ind!(
        quantile,
        "statistic",
        "Rolling quantile q in [0,1] with linear interpolation",
        [values],
        [(period, 30), (q, 0.5)]
    ),
    ind!(
        retzscore,
        "statistic",
        "Rolling Z-score of one-bar percent returns",
        [values],
        [(period, 30)]
    ),
    ind!(
        skew,
        "statistic",
        "Rolling skewness (population moments): m3 / m2^1.5",
        [values],
        [(period, 30)]
    ),
    ind!(
        slopepct,
        "statistic",
        "100 * linear regression slope / linear regression value",
        [values],
        [(period, 20)]
    ),
    ind!(
        stddev,
        "statistic",
        "Rolling population standard deviation, scaled by nbdev",
        [values],
        [(period, 5), (nbdev, 1.0)]
    ),
    ind!(
        tsf,
        "statistic",
        "Time Series Forecast: linear regression extrapolated one bar ahead",
        [values],
        [(period, 14)]
    ),
    ind!(
        variance,
        "statistic",
        "Rolling population variance",
        [values],
        [(period, 5)]
    ),
    ind!(
        zscore,
        "statistic",
        "Rolling Z-score: (value - SMA) / population stddev",
        [values],
        [(period, 30)]
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn stddev_and_variance_are_population() {
        let x = [2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0];
        let v = variance(&[&x], &[8.0]);
        assert!(v[6].is_nan());
        assert!(close(v[7], 4.0));
        assert!(close(stddev(&[&x], &[8.0, 1.0])[7], 2.0));
        assert!(close(stddev(&[&x], &[8.0, 2.5])[7], 5.0));
    }

    #[test]
    fn zscore_values() {
        let z = zscore(&[&[1.0, 2.0, 3.0, 3.0]], &[3.0]);
        assert!(z[1].is_nan());
        assert!(close(z[2], 1.5f64.sqrt()));
        // constant window: zero stddev -> NaN, not infinity
        assert!(zscore(&[&[5.0, 5.0, 5.0]], &[3.0])[2].is_nan());
        let r = retzscore(&[&[100.0, 110.0, 110.0, 121.0]], &[3.0]);
        assert!(r[2].is_nan());
        // returns 10, 0, 10 -> mean 20/3, pop sd sqrt(200/9)
        assert!(close(r[3], (10.0 - 20.0 / 3.0) / (200.0f64 / 9.0).sqrt()));
    }

    #[test]
    fn correl_of_identical_and_mirrored_series() {
        let a: Vec<f64> = (0..40)
            .map(|t| 100.0 + (t as f64 * 0.7).sin() * 5.0 + t as f64 * 0.1)
            .collect();
        let neg: Vec<f64> = a.iter().map(|v| 300.0 - 2.0 * v).collect();
        let c = correl(&[&a, &a], &[10.0]);
        assert!(c[8].is_nan());
        assert!((c[9] - 1.0).abs() < 1e-7 && (c[39] - 1.0).abs() < 1e-7);
        assert!((correl(&[&a, &neg], &[10.0])[39] + 1.0).abs() < 1e-7);
        assert!(correl(&[&[1.0; 5], &[1.0, 2.0, 3.0, 4.0, 5.0]], &[5.0])[4].is_nan());
    }

    #[test]
    fn beta_recovers_return_multiple() {
        let r = [0.1, -0.1, 0.05, 0.02, -0.03, 0.04, 0.01];
        let (mut a, mut b) = (vec![100.0], vec![50.0]);
        for x in r {
            a.push(a[a.len() - 1] * (1.0 + 2.0 * x));
            b.push(b[b.len() - 1] * (1.0 + x));
        }
        let out = beta(&[&a, &b], &[5.0]);
        assert!(out[4].is_nan());
        assert!(close(out[5], 2.0) && close(out[7], 2.0));
        assert!(close(beta(&[&b, &b], &[5.0])[7], 1.0));
    }

    #[test]
    fn regression_family_on_an_exact_line() {
        let x: Vec<f64> = (0..20).map(|t| 3.0 + 2.0 * t as f64).collect();
        let p = [5.0];
        assert!(linearreg(&[&x], &p)[3].is_nan());
        assert!(close(linearreg(&[&x], &p)[10], x[10]));
        assert!(close(linearregslope(&[&x], &p)[10], 2.0));
        assert!(close(
            linearregangle(&[&x], &p)[10],
            2f64.atan().to_degrees()
        ));
        assert!(close(linearregintercept(&[&x], &p)[10], x[6] - 2.0));
        assert!(close(tsf(&[&x], &p)[10], x[10] + 2.0));
        assert!(close(linregresid(&[&x], &p)[10], 0.0));
        assert!(close(slopepct(&[&x], &p)[10], 200.0 / x[10]));
    }

    #[test]
    fn skew_and_kurtosis_of_symmetric_window() {
        let x = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert!(close(skew(&[&x], &[5.0])[4], 0.0));
        assert!(close(kurtosis(&[&x], &[5.0])[4], -1.3));
        // right tail -> positive skew: m2 = 2, m3 = 6 over 3 samples [0,0,3]... check sign only
        assert!(skew(&[&[0.0, 0.0, 3.0]], &[3.0])[2] > 0.0);
        assert!(skew(&[&[4.0; 3]], &[3.0])[2].is_nan());
        assert!(kurtosis(&[&[4.0; 3]], &[3.0])[2].is_nan());
    }

    #[test]
    fn median_and_quantile() {
        let x = [5.0, 1.0, 4.0, 2.0, 3.0, 10.0];
        let m = median(&[&x], &[3.0]);
        assert!(m[1].is_nan());
        assert_eq!(&m[2..], &[4.0, 2.0, 3.0, 3.0]);
        assert_eq!(median(&[&x], &[4.0])[3], 3.0);
        assert_eq!(median(&[&x], &[4.0])[5], 3.5);
        assert!(close(quantile(&[&x], &[5.0, 0.25])[4], 2.0));
        assert!(close(quantile(&[&x], &[4.0, 0.5])[3], 3.0));
        assert!(close(quantile(&[&x], &[5.0, 0.0])[5], 1.0));
        assert!(close(quantile(&[&x], &[5.0, 1.0])[5], 10.0));
        assert!(close(
            quantile(&[&x], &[5.0, 0.9])[5],
            4.0 * 0.4 + 10.0 * 0.6
        ));
        assert!(quantile(&[&x], &[5.0, 1.5]).iter().all(|v| v.is_nan()));
        // NaN leaves the window after `period` bars
        let g = median(&[&[1.0, f64::NAN, 3.0, 2.0, 7.0]], &[3.0]);
        assert!(g[2].is_nan() && g[3].is_nan());
        assert_eq!(g[4], 3.0);
    }

    #[test]
    fn mad_entropy_and_returns() {
        assert!(close(mad(&[&[1.0, 2.0, 3.0, 4.0, 5.0]], &[5.0])[4], 1.2));
        let e = entropy(&[&[2.0, 2.0, 2.0, 2.0, 0.0]], &[4.0]);
        assert!(e[2].is_nan());
        assert!(close(e[3], 4f64.ln()));
        assert!(close(e[4], 3f64.ln()));
        assert!(entropy(&[&[0.0, -1.0]], &[2.0])[1].is_nan());
        let x = [100.0, 110.0, 121.0, 0.0, 5.0];
        let pr = pctret(&[&x], &[1.0]);
        assert!(pr[0].is_nan() && pr[4].is_nan());
        assert!(close(pr[1], 10.0) && close(pr[3], -100.0));
        assert!(close(pctret(&[&x], &[2.0])[2], 21.0));
        let lr = logret(&[&x], &[1.0]);
        assert!(lr[0].is_nan() && lr[3].is_nan() && lr[4].is_nan());
        assert!(close(lr[2], 1.1f64.ln()));
    }
}
