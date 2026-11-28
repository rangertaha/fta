//! volatility indicators.

#![allow(unused_imports)]
use crate::core as k;
use crate::core::*;
use crate::{IndicatorDef, ind};

/// `a / b`, NaN when the divisor is zero or the result is not finite.
fn div(a: f64, b: f64) -> f64 {
    let v = a / b;
    if b == 0.0 || !v.is_finite() { NAN } else { v }
}

/// Wilder ATR as in the reference (TA-Lib style): the first bar's true range
/// is skipped, the seed is the mean of TR[1..=n] at index `n`.
fn atr_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let mut tr = k::true_range(h, l, c);
    if let Some(first) = tr.first_mut() {
        *first = NAN;
    }
    rma(&tr, n)
}

/// Rolling population stddev, NaN during warm-up (`core::stddev` yields 0 there).
fn sd_pop(x: &[f64], n: usize) -> Vec<f64> {
    zip2(&k::stddev(x, n), &rolling_sum(x, n), |s, valid| {
        if valid.is_nan() { NAN } else { s }
    })
}

/// `[mid + up*width, mid, mid - dn*width]`.
fn bands(mid: Vec<f64>, width: &[f64], mult: f64) -> Vec<Vec<f64>> {
    let upper = zip2(&mid, width, |m, w| m + mult * w);
    let lower = zip2(&mid, width, |m, w| m - mult * w);
    vec![upper, mid, lower]
}

/// `[mid*(1+pct/100), mid, mid*(1-pct/100)]`.
fn pct_envelope(mid: Vec<f64>, pct: f64) -> Vec<Vec<f64>> {
    let f = pct / 100.0;
    let upper = map(&mid, |m| m * (1.0 + f));
    let lower = map(&mid, |m| m * (1.0 - f));
    vec![upper, mid, lower]
}

/// Bollinger bandwidth in percent (SMA middle, population stddev).
fn bbw_v(x: &[f64], n: usize, up: f64, dn: f64) -> Vec<f64> {
    let mid = k::sma(x, n);
    let sd = sd_pop(x, n);
    zip2(&mid, &sd, |m, s| div(100.0 * (up + dn) * s, m))
}

/// Outputs: upper, middle, lower.
fn aberration(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let mid = k::sma(&typical_price(i[0], i[1], i[2]), period(p[0]));
    let a = atr_v(i[0], i[1], i[2], period(p[1]));
    bands(mid, &a, p[2])
}

/// Outputs: upper, middle, lower.
fn accbands(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    let ratio = |h: f64, l: f64| if h + l != 0.0 { (h - l) / (h + l) } else { 0.0 };
    let hu = zip2(i[0], i[1], |h, l| h * (1.0 + 4.0 * ratio(h, l)));
    let ll = zip2(i[0], i[1], |h, l| l * (1.0 - 4.0 * ratio(h, l)));
    vec![k::sma(&hu, n), k::sma(i[2], n), k::sma(&ll, n)]
}

fn atr(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    atr_v(i[0], i[1], i[2], period(p[0]))
}

/// Outputs: upper, middle, lower.
fn atrbands(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    bands(k::sma(i[2], n), &atr_v(i[0], i[1], i[2], n), p[1])
}

fn bbsqueeze(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let w = bbw_v(i[0], period(p[0]), p[1], p[1]);
    let lo = lowest(&w, period(p[2]));
    zip2(&w, &lo, |w, lo| {
        if w.is_nan() || lo.is_nan() {
            NAN
        } else if w <= lo {
            1.0
        } else {
            0.0
        }
    })
}

fn bbw(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    bbw_v(i[0], period(p[0]), p[1], p[2])
}

fn chaikinvol(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let hl = zip2(i[0], i[1], |h, l| h - l);
    let e = ema(&hl, period(p[0]));
    let prev = shift(&e, period(p[1]));
    zip2(&e, &prev, |e, pr| div(100.0 * (e - pr), pr))
}

fn chop(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    if n < 2 {
        return nan_vec(i[0].len());
    }
    let sum_tr = rolling_sum(&k::true_range(i[0], i[1], i[2]), n);
    let (hh, ll) = (highest(i[0], n), lowest(i[1], n));
    let denom = (n as f64).log10();
    zip3(&sum_tr, &hh, &ll, |s, h, l| {
        let ratio = div(s, h - l);
        if ratio > 0.0 {
            100.0 * ratio.log10() / denom
        } else {
            NAN
        }
    })
}

/// Outputs: upper, middle, lower.
fn emaenv(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    pct_envelope(ema(i[0], period(p[0])), p[1])
}

/// Outputs: upper, middle, lower.
fn envelope(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    pct_envelope(k::sma(i[0], period(p[0])), p[1])
}

/// Holt-Winters moving average (level / trend / acceleration). The state is
/// seeded with the first valid value; NaN inputs emit NaN and keep the state.
fn hwma_v(x: &[f64], na: f64, nb: f64, nc: f64) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    let mut state: Option<(f64, f64, f64)> = None;
    for (o, &x) in out.iter_mut().zip(x) {
        if x.is_nan() {
            continue;
        }
        match state {
            None => {
                state = Some((x, 0.0, 0.0));
                *o = x;
            }
            Some((lf, lv, la)) => {
                let f = (1.0 - na) * (lf + lv + 0.5 * la) + na * x;
                let v = (1.0 - nb) * (lv + la) + nb * (f - lf);
                let a = (1.0 - nc) * la + nc * (v - lv);
                let y = f + v + 0.5 * a;
                if y.is_finite() {
                    *o = y;
                }
                state = Some((f, v, a));
            }
        }
    }
    out
}

/// Outputs: upper, middle, lower.
fn hwc(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let mid = hwma_v(i[0], p[0], p[1], p[2]);
    let err = zip2(i[0], &mid, |c, m| c - m);
    let sd = sd_pop(&err, period(p[3]));
    bands(mid, &sd, p[4])
}

/// Outputs: upper, middle, lower.
fn kc(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let n = period(p[0]);
    bands(ema(i[2], n), &atr_v(i[0], i[1], i[2], n), p[1])
}

fn massi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let hl = zip2(i[0], i[1], |h, l| h - l);
    let e1 = ema(&hl, 9);
    let e2 = ema(&e1, 9);
    rolling_sum(&zip2(&e1, &e2, div), period(p[0]))
}

fn natr(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(&atr_v(i[0], i[1], i[2], period(p[0])), i[2], |a, c| {
        div(100.0 * a, c)
    })
}

fn pdist(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let (o, h, l, c) = (i[0], i[1], i[2], i[3]);
    (0..c.len())
        .map(|t| {
            let gap = if t > 0 { (o[t] - c[t - 1]).abs() } else { 0.0 };
            2.0 * (h[t] - l[t]) - (c[t] - o[t]).abs() + gap
        })
        .collect()
}

fn rangepct(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    zip3(i[0], i[1], i[2], |h, l, c| div(100.0 * (h - l), c))
}

fn ratrpct(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let tr = k::true_range(i[0], i[1], i[2]);
    zip2(&tr, &atr_v(i[0], i[1], i[2], period(p[0])), div)
}

/// Outputs: thermo, smoothed.
fn thermo(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l) = (i[0], i[1]);
    let t: Vec<f64> = (0..h.len())
        .map(|t| {
            if t == 0 {
                return NAN;
            }
            let (dh, dl) = ((h[t] - h[t - 1]).abs(), (l[t - 1] - l[t]).abs());
            if dh.is_nan() || dl.is_nan() {
                NAN
            } else {
                dh.max(dl)
            }
        })
        .collect();
    let smoothed = ema(&t, period(p[0]));
    vec![t, smoothed]
}

fn trange(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    k::true_range(i[0], i[1], i[2])
}

fn trangesmooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&k::true_range(i[0], i[1], i[2]), period(p[0]))
}

fn trpct(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    zip2(&k::true_range(i[0], i[1], i[2]), i[2], |tr, c| {
        div(100.0 * tr, c)
    })
}

fn ulcer(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let dd2 = zip2(i[0], &highest(i[0], n), |c, mx| {
        let d = div(100.0 * (c - mx), mx);
        d * d
    });
    map(&k::sma(&dd2, n), f64::sqrt)
}

/// Outputs: upper, middle, lower.
fn wmaenv(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    pct_envelope(wma(i[0], period(p[0])), p[1])
}

pub static ALL: &[IndicatorDef] = &[
    ind!(aberration, "volatility", "Aberration: SMA(HLC3, length) +/- atr_mult * ATR(atr_length)",
        [high, low, close], [(length, 5), (atr_length, 15), (atr_mult, 1.0)] => [upper, middle, lower]),
    ind!(accbands, "volatility", "Acceleration Bands: SMA of high*(1+4r) / close / low*(1-4r), r=(h-l)/(h+l)",
        [high, low, close], [(period, 20)] => [upper, middle, lower]),
    ind!(
        atr,
        "volatility",
        "Average True Range (Wilder)",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(atrbands, "volatility", "ATR Bands: SMA(close, period) +/- multiplier * ATR(period)",
        [high, low, close], [(period, 14), (multiplier, 2.0)] => [upper, middle, lower]),
    ind!(
        bbsqueeze,
        "volatility",
        "Bollinger Squeeze (1/0): 1 when Bollinger Bandwidth is at its lowest of the last `lookback` bars",
        [values],
        [(period, 20), (dev, 2.0), (lookback, 120)]
    ),
    ind!(
        bbw,
        "volatility",
        "Bollinger Bandwidth (%): 100 * (upper - lower) / middle",
        [values],
        [(period, 20), (nbdevup, 2.0), (nbdevdn, 2.0)]
    ),
    ind!(
        chaikinvol,
        "volatility",
        "Chaikin Volatility: 100 * ROC(EMA(high-low, ema_period), roc_period)",
        [high, low],
        [(ema_period, 10), (roc_period, 10)]
    ),
    ind!(
        chop,
        "volatility",
        "Choppiness Index: 100 * log10(SUM(TR,p) / (HHV(high,p) - LLV(low,p))) / log10(p)",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(emaenv, "volatility", "EMA Envelope: EMA(values, period) * (1 +/- percent/100)",
        [values], [(period, 20), (percent, 2.5)] => [upper, middle, lower]),
    ind!(envelope, "volatility", "Moving Average Envelope: SMA(values, period) * (1 +/- percent/100)",
        [values], [(period, 20), (percent, 2.5)] => [upper, middle, lower]),
    ind!(hwc, "volatility",
        "Holt-Winters Channel: HWMA(na, nb, nc) +/- scalar * STDDEV(values - HWMA, channel_period)",
        [values], [(na, 0.2), (nb, 0.1), (nc, 0.1), (channel_period, 20), (scalar, 1.0)]
        => [upper, middle, lower]),
    ind!(kc, "volatility", "Keltner Channels: EMA(close, period) +/- multiplier * ATR(period)",
        [high, low, close], [(period, 20), (multiplier, 2.0)] => [upper, middle, lower]),
    ind!(
        massi,
        "volatility",
        "Mass Index: rolling sum of EMA9(high-low) / EMA9(EMA9(high-low))",
        [high, low],
        [(period, 25)]
    ),
    ind!(
        natr,
        "volatility",
        "Normalized Average True Range: 100 * ATR / close",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        pdist,
        "volatility",
        "Price Distance: 2*(high - low) - |close - open| + |open - previous close|",
        [open, high, low, close],
        []
    ),
    ind!(
        rangepct,
        "volatility",
        "Bar range as a percentage of close: 100 * (high - low) / close",
        [high, low, close],
        []
    ),
    ind!(
        ratrpct,
        "volatility",
        "True Range / ATR(period); above 1 means a larger range than the recent average",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(thermo, "volatility", "Elder Thermometer: max(|high change|, |low change|) and its EMA",
        [high, low], [(period, 20)] => [thermo, smoothed]),
    ind!(trange, "volatility", "True Range", [high, low, close], []),
    ind!(
        trangesmooth,
        "volatility",
        "EMA-smoothed True Range",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        trpct,
        "volatility",
        "True Range as a percentage of close: 100 * TR / close",
        [high, low, close],
        []
    ),
    ind!(
        ulcer,
        "volatility",
        "Ulcer Index: sqrt(mean(drawdown^2, p)), drawdown = 100 * (value - max(value, p)) / max(value, p)",
        [values],
        [(period, 14)]
    ),
    ind!(wmaenv, "volatility", "WMA Envelope: WMA(values, period) * (1 +/- percent/100)",
        [values], [(period, 20), (percent, 2.5)] => [upper, middle, lower]),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    const H: [f64; 4] = [10.0, 11.0, 12.0, 15.0];
    const L: [f64; 4] = [9.0, 9.0, 10.0, 12.0];
    const C: [f64; 4] = [9.5, 10.0, 11.0, 12.5];

    #[test]
    fn trange_atr_natr() {
        let i: [&[f64]; 3] = [&H, &L, &C];
        assert_eq!(trange(&i, &[]), vec![1.0, 2.0, 2.0, 4.0]);
        // first TR is skipped: seed = mean(TR[1..=2]) at index 2
        let a = atr(&i, &[2.0]);
        assert!(a[0].is_nan() && a[1].is_nan());
        assert!(close(a[2], 2.0));
        assert!(close(a[3], 3.0));
        let n = natr(&i, &[2.0]);
        assert!(close(n[3], 24.0));
        let r = ratrpct(&i, &[2.0]);
        assert!(close(r[3], 4.0 / 3.0));
        assert!(close(trpct(&i, &[])[1], 20.0));
        assert!(close(rangepct(&i, &[])[1], 20.0));
    }

    #[test]
    fn kc_and_atrbands_on_constant_bars() {
        let (h, l, c) = ([11.0; 6], [9.0; 6], [10.0; 6]);
        let out = kc(&[&h, &l, &c], &[3.0, 2.0]);
        assert!(close(out[1][2], 10.0));
        assert!(out[0][2].is_nan());
        assert!(close(out[0][3], 14.0) && close(out[1][3], 10.0) && close(out[2][3], 6.0));
        let out = atrbands(&[&h, &l, &c], &[3.0, 1.5]);
        assert!(close(out[0][5], 13.0) && close(out[2][5], 7.0));
        let out = aberration(&[&h, &l, &c], &[2.0, 3.0, 1.0]);
        assert!(close(out[0][4], 12.0) && close(out[1][1], 10.0) && close(out[2][4], 8.0));
    }

    #[test]
    fn bbw_and_squeeze() {
        let x = [2.0, 4.0, 4.0, 6.0];
        let w = bbw(&[&x], &[2.0, 2.0, 2.0]);
        assert!(w[0].is_nan());
        assert!(close(w[1], 400.0 / 3.0));
        assert!(close(w[2], 0.0));
        assert!(close(w[3], 80.0));
        let s = bbsqueeze(&[&x], &[2.0, 2.0, 2.0]);
        assert!(s[1].is_nan());
        assert_eq!(&s[2..], &[1.0, 0.0]);
    }

    #[test]
    fn ulcer_index() {
        let u = ulcer(&[&[10.0, 10.0, 9.0, 10.0]], &[2.0]);
        assert!(u[1].is_nan());
        assert!(close(u[2], 50f64.sqrt()));
        assert!(close(u[3], 50f64.sqrt()));
    }

    #[test]
    fn chop_and_massi_on_constant_bars() {
        let (h, l, c) = ([11.0; 30], [9.0; 30], [10.0; 30]);
        let ch = chop(&[&h, &l, &c], &[4.0]);
        assert!(ch[2].is_nan());
        assert!(close(ch[3], 100.0));
        let m = massi(&[&h, &l], &[3.0]);
        assert!(m[17].is_nan());
        assert!(close(m[18], 3.0));
        let cv = chaikinvol(&[&h, &l], &[3.0, 2.0]);
        assert!(cv[3].is_nan());
        assert!(close(cv[4], 0.0));
    }

    #[test]
    fn envelopes_and_accbands() {
        let x = [10.0; 5];
        for f in [envelope, emaenv, wmaenv] {
            let out = f(&[&x], &[3.0, 10.0]);
            assert!(out[0][1].is_nan());
            assert!(close(out[0][4], 11.0) && close(out[1][4], 10.0) && close(out[2][4], 9.0));
        }
        let out = accbands(&[&[11.0; 3], &[9.0; 3], &[10.0; 3]], &[2.0]);
        assert!(close(out[0][2], 15.4) && close(out[1][2], 10.0) && close(out[2][2], 5.4));
    }

    #[test]
    fn pdist_and_thermo() {
        let d = pdist(
            &[&[10.0, 11.5], &[12.0, 13.0], &[9.0, 10.0], &[11.0, 12.0]],
            &[],
        );
        assert!(close(d[0], 5.0));
        assert!(close(d[1], 6.0));
        let t = thermo(&[&[10.0, 12.0, 11.0], &[8.0, 9.0, 5.0]], &[2.0]);
        assert!(t[0][0].is_nan());
        assert_eq!(&t[0][1..], &[2.0, 4.0]);
        assert!(t[1][1].is_nan());
        assert!(close(t[1][2], 3.0));
    }

    #[test]
    fn hwc_tracks_a_constant() {
        let out = hwc(&[&[5.0; 6]], &[0.2, 0.1, 0.1, 3.0, 1.0]);
        assert!(close(out[1][0], 5.0) && close(out[1][5], 5.0));
        assert!(out[0][1].is_nan());
        assert!(close(out[0][5], 5.0) && close(out[2][5], 5.0));
    }

    #[test]
    fn zero_divisors_give_nan() {
        let z = [0.0; 4];
        assert!(natr(&[&H, &L, &z], &[2.0]).iter().all(|v| v.is_nan()));
        assert!(rangepct(&[&H, &L, &z], &[]).iter().all(|v| v.is_nan()));
        assert!(bbw(&[&z], &[2.0, 2.0, 2.0]).iter().all(|v| v.is_nan()));
    }
}
