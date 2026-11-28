//! volume indicators.

#![allow(unused_imports)]
use crate::core::*;
use crate::{IndicatorDef, ind};

// ---------------------------------------------------------------- helpers

/// Running total of `delta(i)`. A NaN delta emits NaN for that bar and leaves
/// the total untouched, so one bad bar never poisons the rest of the series.
fn accumulate(n: usize, mut delta: impl FnMut(usize) -> f64) -> Vec<f64> {
    let mut acc = 0.0;
    (0..n)
        .map(|i| {
            let d = delta(i);
            if d.is_nan() {
                return NAN;
            }
            acc += d;
            acc
        })
        .collect()
}

/// `a / b`, NaN when the divisor is zero (or either side is NaN).
fn ratio(a: f64, b: f64) -> f64 {
    if b == 0.0 { NAN } else { a / b }
}

/// Money flow volume: ((c-l) - (h-c)) / (h-l) * volume; 0 on a zero-range bar.
fn mfv_v(h: &[f64], l: &[f64], c: &[f64], v: &[f64]) -> Vec<f64> {
    (0..c.len())
        .map(|i| {
            let hl = h[i] - l[i];
            if hl.is_nan() {
                NAN
            } else if hl > 0.0 {
                ((c[i] - l[i]) - (h[i] - c[i])) / hl * v[i]
            } else {
                0.0
            }
        })
        .collect()
}

fn ad_v(h: &[f64], l: &[f64], c: &[f64], v: &[f64]) -> Vec<f64> {
    let m = mfv_v(h, l, c, v);
    accumulate(m.len(), |i| m[i])
}

/// +volume on an up close, -volume on a down close, 0 otherwise (bar 0 = `first`).
fn signed_volume(c: &[f64], v: &[f64], i: usize, first: f64, tick: f64) -> f64 {
    if c[i].is_nan() || v[i].is_nan() {
        NAN
    } else if i == 0 {
        first
    } else if c[i] - c[i - 1] > tick {
        v[i]
    } else if c[i] - c[i - 1] < -tick {
        -v[i]
    } else {
        0.0
    }
}

fn obv_v(c: &[f64], v: &[f64]) -> Vec<f64> {
    accumulate(c.len(), |i| signed_volume(c, v, i, v[i], 0.0))
}

/// (x - SMA) / population stddev over `n`; NaN when the window is flat.
fn zscore_v(x: &[f64], n: usize) -> Vec<f64> {
    let (m, s) = (crate::core::sma(x, n), stddev(x, n));
    (0..x.len()).map(|i| ratio(x[i] - m[i], s[i])).collect()
}

fn cmf_v(h: &[f64], l: &[f64], c: &[f64], v: &[f64], n: usize) -> Vec<f64> {
    zip2(
        &rolling_sum(&mfv_v(h, l, c, v), n),
        &rolling_sum(v, n),
        ratio,
    )
}

/// Money Flow Index (O(n) via rolling sums of positive / negative flow).
fn mfi_v(h: &[f64], l: &[f64], c: &[f64], v: &[f64], n: usize) -> Vec<f64> {
    let tp = typical_price(h, l, c);
    let len = tp.len();
    let (mut pos, mut neg) = (nan_vec(len), nan_vec(len));
    for i in 1..len {
        let mf = tp[i] * v[i];
        if mf.is_nan() || tp[i - 1].is_nan() {
            continue;
        }
        pos[i] = if tp[i] > tp[i - 1] { mf } else { 0.0 };
        neg[i] = if tp[i] < tp[i - 1] { mf } else { 0.0 };
    }
    zip2(&rolling_sum(&pos, n), &rolling_sum(&neg, n), |p, q| {
        if p.is_nan() || q.is_nan() {
            NAN
        } else if q <= 0.0 {
            // no negative flow: 100 if there was positive flow, else undefined
            if p > 0.0 { 100.0 } else { NAN }
        } else {
            100.0 - 100.0 / (1.0 + p.max(0.0) / q)
        }
    })
}

/// Klinger oscillator line: EMA(volume force, fast) - EMA(volume force, slow).
fn kvo_v(h: &[f64], l: &[f64], c: &[f64], v: &[f64], fast: usize, slow: usize) -> Vec<f64> {
    let n = c.len();
    let mut vf = nan_vec(n);
    // (hlc3, dm, trend, cm) of the previous valid bar
    let mut prev: Option<(f64, f64, f64, f64)> = None;
    for i in 0..n {
        let dm = h[i] - l[i];
        let hlc = (h[i] + l[i] + c[i]) / 3.0;
        if dm.is_nan() || hlc.is_nan() || v[i].is_nan() {
            continue;
        }
        match prev {
            None => prev = Some((hlc, dm, 0.0, 0.0)),
            Some((p_hlc, p_dm, p_trend, p_cm)) => {
                let trend = if hlc > p_hlc {
                    1.0
                } else if hlc < p_hlc {
                    -1.0
                } else {
                    p_trend
                };
                let cm = if trend == p_trend {
                    p_cm + dm
                } else {
                    p_dm + dm
                };
                vf[i] = if cm != 0.0 {
                    v[i] * (2.0 * (dm / cm) - 1.0).abs() * trend * 100.0
                } else {
                    0.0
                };
                prev = Some((hlc, dm, trend, cm));
            }
        }
    }
    zip2(&ema(&vf, fast), &ema(&vf, slow), |a, b| a - b)
}

/// Cumulative VWAP of HLC3, restarting every `anchor` bars.
fn vwap_v(h: &[f64], l: &[f64], c: &[f64], v: &[f64], anchor: usize) -> Vec<f64> {
    let (mut pv, mut vv) = (0.0, 0.0);
    (0..c.len())
        .map(|i| {
            if i % anchor == 0 {
                pv = 0.0;
                vv = 0.0;
            }
            let x = (h[i] + l[i] + c[i]) / 3.0 * v[i];
            if x.is_nan() {
                return NAN;
            }
            pv += x;
            vv += v[i];
            ratio(pv, vv)
        })
        .collect()
}

/// NVI (`rising = false`) / PVI (`rising = true`), starting at 1000.
fn volume_index(c: &[f64], v: &[f64], rising: bool) -> Vec<f64> {
    let mut idx = 1000.0;
    (0..c.len())
        .map(|i| {
            if c[i].is_nan() || v[i].is_nan() {
                return NAN;
            }
            if i > 0 {
                let hit = if rising {
                    v[i] > v[i - 1]
                } else {
                    v[i] < v[i - 1]
                };
                if hit && c[i - 1] != 0.0 && !c[i - 1].is_nan() {
                    idx += (c[i] - c[i - 1]) / c[i - 1] * idx;
                }
            }
            idx
        })
        .collect()
}

// ------------------------------------------------------------- indicators

fn ad(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    ad_v(i[0], i[1], i[2], i[3])
}

fn adosc(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let a = ad_v(i[0], i[1], i[2], i[3]);
    zip2(&ema(&a, period(p[0])), &ema(&a, period(p[1])), |f, s| f - s)
}

fn adpct(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let a = ad_v(i[0], i[1], i[2], i[3]);
    zip2(&a, &shift(&a, period(p[0])), |x, old| {
        ratio(100.0 * (x - old), old.abs())
    })
}

fn adsmooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&ad_v(i[0], i[1], i[2], i[3]), period(p[0]))
}

fn adzscore(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zscore_v(&ad_v(i[0], i[1], i[2], i[3]), period(p[0]))
}

/// Outputs: long (EMA of OBV over `fast_period`), short (EMA over `slow_period`).
fn aobv(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let o = obv_v(i[0], i[1]);
    vec![ema(&o, period(p[0])), ema(&o, period(p[1]))]
}

fn cmf(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    cmf_v(i[0], i[1], i[2], i[3], period(p[0]))
}

/// Outputs: cmf, signal.
fn cmfsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let c = cmf_v(i[0], i[1], i[2], i[3], period(p[0]));
    let s = ema(&c, period(p[1]));
    vec![c, s]
}

fn cvd(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    accumulate(i[0].len(), |k| signed_volume(i[0], i[1], k, 0.0, 0.0))
}

fn efi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&zip2(&diff(i[0], 1), i[1], |d, v| d * v), period(p[0]))
}

fn eom(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (h, l, v, div) = (i[0], i[1], i[2], p[1]);
    let n = h.len();
    let mut emv = nan_vec(n);
    if div == 0.0 || div.is_nan() {
        return emv;
    }
    for k in 1..n {
        let dist = (h[k] + l[k]) / 2.0 - (h[k - 1] + l[k - 1]) / 2.0;
        let rng = h[k] - l[k];
        let boxr = (v[k] / div) / rng;
        emv[k] = if dist.is_nan() || rng.is_nan() || v[k].is_nan() {
            NAN
        } else if rng == 0.0 || boxr == 0.0 {
            0.0
        } else {
            dist / boxr
        };
    }
    crate::core::sma(&emv, period(p[0]))
}

fn fve(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (h, l, c, v) = (i[0], i[1], i[2], i[3]);
    let (n, len) = (period(p[0]), c.len());
    let intra = zip2(h, l, |h, l| {
        if h > 0.0 && l > 0.0 {
            h.ln() - l.ln()
        } else {
            NAN
        }
    });
    let cutoff = map(&stddev(&intra, n), |s| s * p[1]);
    let tp = typical_price(h, l, c);
    let mut fv = nan_vec(len);
    for k in 1..len {
        let mf = c[k] - tp[k] + (tp[k] - tp[k - 1]);
        if mf.is_nan() || cutoff[k].is_nan() {
            continue;
        }
        let flag = if mf > cutoff[k] {
            1.0
        } else if mf < -cutoff[k] {
            -1.0
        } else {
            0.0
        };
        fv[k] = flag * v[k];
    }
    zip2(&rolling_sum(&fv, n), &rolling_sum(v, n), |f, s| {
        ratio(f, s) * 100.0
    })
}

/// Outputs: kvo, signal.
fn kvo(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let k = kvo_v(i[0], i[1], i[2], i[3], period(p[0]), period(p[1]));
    let s = ema(&k, period(p[2]));
    vec![k, s]
}

fn kvopct(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let slow = period(p[1]);
    let k = kvo_v(i[0], i[1], i[2], i[3], period(p[0]), slow);
    let scale = crate::core::sma(&map(&k, f64::abs), slow);
    zip2(&k, &scale, |k, s| ratio(100.0 * k, s))
}

/// Outputs: mfi, signal.
fn mfisignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let m = mfi_v(i[0], i[1], i[2], i[3], period(p[0]));
    let s = ema(&m, period(p[1]));
    vec![m, s]
}

fn mfismooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&mfi_v(i[0], i[1], i[2], i[3], period(p[0])), period(p[1]))
}

fn mfv(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    mfv_v(i[0], i[1], i[2], i[3])
}

fn nvi(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    volume_index(i[0], i[1], false)
}

fn obv(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    obv_v(i[0], i[1])
}

/// Outputs: obv, signal.
fn obvsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let o = obv_v(i[0], i[1]);
    let s = ema(&o, period(p[0]));
    vec![o, s]
}

fn obvsmooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&obv_v(i[0], i[1]), period(p[0]))
}

fn obvzscore(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zscore_v(&obv_v(i[0], i[1]), period(p[0]))
}

fn pvi(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    volume_index(i[0], i[1], true)
}

fn pvr(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let (c, v) = (i[0], i[1]);
    let (dc, dv) = (diff(c, 1), diff(v, 1));
    zip2(&dc, &dv, |dc, dv| {
        if dc.is_nan() || dv.is_nan() {
            NAN
        } else {
            match (dc > 0.0, dv > 0.0) {
                (true, true) => 1.0,
                (true, false) => 2.0,
                (false, true) => 3.0,
                (false, false) => 4.0,
            }
        }
    })
}

fn pvt(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let (c, v) = (i[0], i[1]);
    accumulate(c.len(), |k| {
        if c[k].is_nan() || v[k].is_nan() {
            NAN
        } else if k == 0 || c[k - 1] == 0.0 || c[k - 1].is_nan() {
            0.0
        } else {
            v[k] * (c[k] - c[k - 1]) / c[k - 1]
        }
    })
}

fn tmf(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (h, l, c, v) = (i[0], i[1], i[2], i[3]);
    let (n, len) = (period(p[0]), c.len());
    let mut adv = nan_vec(len);
    for k in 1..len {
        let (th, tl) = (h[k].max(c[k - 1]), l[k].min(c[k - 1]));
        let rng = th - tl;
        adv[k] = if rng.is_nan() || c[k - 1].is_nan() {
            NAN
        } else if rng == 0.0 {
            0.0
        } else {
            v[k] * ((c[k] - tl) - (th - c[k])) / rng
        };
    }
    zip2(&ema(&adv, n), &ema(v, n), ratio)
}

fn tvi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    accumulate(i[0].len(), |k| signed_volume(i[0], i[1], k, 0.0, p[0]))
}

fn vo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(
        &ema(i[0], period(p[0])),
        &ema(i[0], period(p[1])),
        |f, s| ratio(100.0 * (f - s), s),
    )
}

fn volratio(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(i[0], &crate::core::sma(i[0], period(p[0])), ratio)
}

fn vwap(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    vwap_v(i[0], i[1], i[2], i[3], usize::MAX)
}

fn vwapanch(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    vwap_v(i[0], i[1], i[2], i[3], period(p[0]))
}

fn vwappct(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let w = vwap_v(i[0], i[1], i[2], i[3], usize::MAX);
    zip2(i[2], &w, |c, w| ratio(100.0 * (c - w), w))
}

fn vwma(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let pv = zip2(i[0], i[1], |x, v| x * v);
    zip2(&rolling_sum(&pv, n), &rolling_sum(i[1], n), ratio)
}

fn wad(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let (h, l, c) = (i[0], i[1], i[2]);
    accumulate(c.len(), |k| {
        if h[k].is_nan() || l[k].is_nan() || c[k].is_nan() {
            NAN
        } else if k == 0 || c[k - 1].is_nan() {
            0.0
        } else if c[k] > c[k - 1] {
            c[k] - l[k].min(c[k - 1])
        } else if c[k] < c[k - 1] {
            c[k] - h[k].max(c[k - 1])
        } else {
            0.0
        }
    })
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        ad,
        "volume",
        "Chaikin A/D Line",
        [high, low, close, volume],
        []
    ),
    ind!(
        adosc,
        "volume",
        "Chaikin A/D Oscillator: EMA(AD, fast) - EMA(AD, slow)",
        [high, low, close, volume],
        [(fast_period, 3), (slow_period, 10)]
    ),
    ind!(
        adpct,
        "volume",
        "Percent change of the A/D line over period: 100 * (AD - AD[-p]) / |AD[-p]|",
        [high, low, close, volume],
        [(period, 10)]
    ),
    ind!(
        adsmooth,
        "volume",
        "EMA-smoothed Accumulation/Distribution line",
        [high, low, close, volume],
        [(period, 14)]
    ),
    ind!(
        adzscore,
        "volume",
        "Rolling Z-score of the Accumulation/Distribution line",
        [high, low, close, volume],
        [(period, 30)]
    ),
    ind!(aobv, "volume", "Accumulation OBV: EMAs of OBV (long = fast_period EMA, short = slow_period EMA)",
        [values, volume], [(fast_period, 4), (slow_period, 12)] => [long, short]),
    ind!(
        cmf,
        "volume",
        "Chaikin Money Flow: SUM(money flow volume, p) / SUM(volume, p)",
        [high, low, close, volume],
        [(period, 20)]
    ),
    ind!(cmfsignal, "volume", "Chaikin Money Flow with an EMA signal line", [high, low, close, volume],
        [(period, 20), (signal_period, 9)] => [cmf, signal]),
    ind!(
        cvd,
        "volume",
        "Cumulative Volume Delta (close-tick approximation): cumulative sign(close change) * volume",
        [close, volume],
        []
    ),
    ind!(
        efi,
        "volume",
        "Elder's Force Index: EMA((close - prev close) * volume, period)",
        [close, volume],
        [(period, 13)]
    ),
    ind!(
        eom,
        "volume",
        "Ease of Movement: SMA(midpoint move / ((volume / divisor) / (high - low)), period)",
        [high, low, volume],
        [(period, 14), (divisor, 100000000.0)]
    ),
    ind!(
        fve,
        "volume",
        "Finite Volume Element: directional volume index with a stddev-based intraday cutoff",
        [high, low, close, volume],
        [(period, 22), (factor, 0.3)]
    ),
    ind!(kvo, "volume", "Klinger Volume Oscillator: EMA(volume force, fast) - EMA(volume force, slow), with EMA signal",
        [high, low, close, volume], [(fast_period, 34), (slow_period, 55), (signal_period, 13)] => [kvo, signal]),
    ind!(
        kvopct,
        "volume",
        "Normalised Klinger oscillator: 100 * KVO / SMA(|KVO|, slow_period)",
        [high, low, close, volume],
        [(fast_period, 34), (slow_period, 55), (signal_period, 13)]
    ),
    ind!(mfisignal, "volume", "Money Flow Index with an EMA signal line", [high, low, close, volume],
        [(period, 14), (signal_period, 9)] => [mfi, signal]),
    ind!(
        mfismooth,
        "volume",
        "EMA-smoothed Money Flow Index",
        [high, low, close, volume],
        [(mfi_period, 14), (smooth_period, 5)]
    ),
    ind!(
        mfv,
        "volume",
        "Per-bar Money Flow Volume: ((c-l) - (h-c)) / (h-l) * volume",
        [high, low, close, volume],
        []
    ),
    ind!(
        nvi,
        "volume",
        "Negative Volume Index (starts at 1000; updates when volume falls)",
        [close, volume],
        []
    ),
    ind!(obv, "volume", "On Balance Volume", [values, volume], []),
    ind!(obvsignal, "volume", "On Balance Volume with an EMA signal line", [values, volume], [(signal_period, 9)]
        => [obv, signal]),
    ind!(
        obvsmooth,
        "volume",
        "EMA-smoothed On Balance Volume",
        [values, volume],
        [(period, 21)]
    ),
    ind!(
        obvzscore,
        "volume",
        "Rolling Z-score of On Balance Volume",
        [values, volume],
        [(period, 30)]
    ),
    ind!(
        pvi,
        "volume",
        "Positive Volume Index (starts at 1000; updates when volume rises)",
        [close, volume],
        []
    ),
    ind!(
        pvr,
        "volume",
        "Price Volume Rank: 1 close up/vol up, 2 close up/vol down, 3 close down/vol up, 4 close down/vol down",
        [close, volume],
        []
    ),
    ind!(
        pvt,
        "volume",
        "Price Volume Trend: cumulative volume * (close - prev close) / prev close",
        [close, volume],
        []
    ),
    ind!(
        tmf,
        "volume",
        "Twiggs Money Flow: EMA(true-range money flow volume) / EMA(volume)",
        [high, low, close, volume],
        [(period, 21)]
    ),
    ind!(
        tvi,
        "volume",
        "Trade Volume Index: cumulative volume signed by close moves larger than min_tick",
        [close, volume],
        [(min_tick, 0.5)]
    ),
    ind!(
        vo,
        "volume",
        "Volume Oscillator: 100 * (EMA(vol, fast) - EMA(vol, slow)) / EMA(vol, slow)",
        [volume],
        [(fast_period, 14), (slow_period, 28)]
    ),
    ind!(
        volratio,
        "volume",
        "Volume Ratio: value / SMA(value, period); above 1 means above-average volume",
        [values],
        [(period, 20)]
    ),
    ind!(
        vwap,
        "volume",
        "Cumulative Volume Weighted Average Price of HLC3 (no session reset)",
        [high, low, close, volume],
        []
    ),
    ind!(
        vwapanch,
        "volume",
        "Anchored VWAP that resets every anchor_bars bars",
        [high, low, close, volume],
        [(anchor_bars, 390)]
    ),
    ind!(
        vwappct,
        "volume",
        "Percent deviation of close from the cumulative VWAP: 100 * (close - VWAP) / VWAP",
        [high, low, close, volume],
        []
    ),
    ind!(
        vwma,
        "volume",
        "Volume Weighted Moving Average: SUM(value * volume, p) / SUM(volume, p)",
        [values, volume],
        [(period, 20)]
    ),
    ind!(
        wad,
        "volume",
        "Williams Accumulation/Distribution",
        [high, low, close],
        []
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    const H: [f64; 4] = [10.0, 12.0, 11.0, 13.0];
    const L: [f64; 4] = [8.0, 9.0, 9.0, 10.0];
    const C: [f64; 4] = [9.0, 12.0, 9.0, 11.5];
    const V: [f64; 4] = [100.0, 200.0, 300.0, 400.0];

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
    fn ad_mfv_cmf() {
        let i: [&[f64]; 4] = [&H, &L, &C, &V];
        assert_series(&ad(&i, &[]), &[0.0, 200.0, -100.0, -100.0]);
        assert_series(&mfv(&i, &[]), &[0.0, 200.0, -300.0, 0.0]);
        assert_series(
            &cmf(&i, &[2.0]),
            &[NAN, 200.0 / 300.0, -100.0 / 500.0, -300.0 / 700.0],
        );
        assert_series(&adpct(&i, &[1.0]), &[NAN, NAN, -150.0, 0.0]);
        // EMA(1) - EMA(2) of AD
        assert_series(
            &adosc(&i, &[1.0, 2.0]),
            &[NAN, 100.0, -200.0 / 3.0, -200.0 / 9.0],
        );
    }

    #[test]
    fn obv_cvd_tvi() {
        let i: [&[f64]; 2] = [&C, &V];
        assert_series(&obv(&i, &[]), &[100.0, 300.0, 0.0, 400.0]);
        assert_series(&cvd(&i, &[]), &[0.0, 200.0, -100.0, 300.0]);
        assert_series(&tvi(&i, &[0.5]), &[0.0, 200.0, -100.0, 300.0]);
        assert_series(&tvi(&i, &[2.75]), &[0.0, 200.0, -100.0, -100.0]);
        let out = obvsignal(&i, &[2.0]);
        assert_series(&out[0], &[100.0, 300.0, 0.0, 400.0]);
        assert_series(
            &out[1],
            &[
                NAN,
                200.0,
                200.0 / 3.0,
                200.0 / 3.0 + (400.0 - 200.0 / 3.0) * 2.0 / 3.0,
            ],
        );
    }

    #[test]
    fn accumulations_survive_nan_bars() {
        let c = [9.0, NAN, 10.0, 11.0];
        let v = [100.0, 200.0, 300.0, 400.0];
        assert_series(&obv(&[&c, &v], &[]), &[100.0, NAN, 100.0, 500.0]);
        assert_series(&nvi(&[&c, &v], &[]), &[1000.0, NAN, 1000.0, 1000.0]);
    }

    #[test]
    fn pvt_matches_hand_calc() {
        let a = 200.0 * 3.0 / 9.0;
        let b = a - 300.0 * 3.0 / 12.0;
        assert_series(&pvt(&[&C, &V], &[]), &[0.0, a, b, b + 400.0 * 2.5 / 9.0]);
    }

    #[test]
    fn nvi_and_pvi() {
        let up = 1000.0 * 12.0 / 9.0;
        assert_series(
            &pvi(&[&C, &V], &[]),
            &[1000.0, up, 1000.0, 1000.0 * 11.5 / 9.0],
        );
        assert_series(&nvi(&[&C, &V], &[]), &[1000.0; 4]);
        let v = [100.0, 50.0, 80.0, 40.0];
        assert_series(&nvi(&[&C, &v], &[]), &[1000.0, up, up, up * 11.5 / 9.0]);
    }

    #[test]
    fn vwap_family() {
        let i: [&[f64]; 4] = [&H, &L, &C, &V];
        assert_series(&vwap(&i, &[]), &[9.0, 3100.0 / 300.0, 10.0, 10.6]);
        assert_series(
            &vwapanch(&i, &[2.0]),
            &[9.0, 3100.0 / 300.0, 29.0 / 3.0, 7500.0 / 700.0],
        );
        assert_series(
            &vwappct(&i, &[]),
            &[
                0.0,
                100.0 * (12.0 - 31.0 / 3.0) / (31.0 / 3.0),
                -10.0,
                100.0 * 0.9 / 10.6,
            ],
        );
    }

    #[test]
    fn vwma_and_volume_ratios() {
        assert_series(&vwma(&[&C, &V], &[2.0]), &[NAN, 11.0, 10.2, 7300.0 / 700.0]);
        assert_series(
            &volratio(&[&V], &[2.0]),
            &[NAN, 200.0 / 150.0, 300.0 / 250.0, 400.0 / 350.0],
        );
        assert_series(
            &vo(&[&V], &[1.0, 2.0]),
            &[NAN, 100.0 / 3.0, 20.0, 100.0 / 7.0],
        );
        // zero volume window -> NaN, never infinity
        assert!(vwma(&[&C, &[0.0; 4]], &[2.0]).iter().all(|x| x.is_nan()));
    }

    #[test]
    fn pvr_and_wad() {
        assert_series(&pvr(&[&C, &V], &[]), &[NAN, 1.0, 3.0, 1.0]);
        assert_series(&wad(&[&H, &L, &C], &[]), &[0.0, 3.0, 0.0, 2.5]);
    }

    #[test]
    fn mfi_hand_calc() {
        let i: [&[f64]; 4] = [&H, &L, &C, &V];
        let out = mfisignal(&i, &[2.0, 1.0]);
        assert_series(
            &out[0],
            &[NAN, NAN, 100.0 * 2200.0 / 5100.0, 100.0 * 4600.0 / 7500.0],
        );
        assert_series(&out[1], &out[0]);
        // strictly rising typical price -> 100
        let x: Vec<f64> = (1..30).map(f64::from).collect();
        let m = mfi_v(&x, &x, &x, &x, 14);
        assert!(m[13].is_nan() && (m[14] - 100.0).abs() < 1e-9 && (m[28] - 100.0).abs() < 1e-9);
    }

    #[test]
    fn efi_and_eom() {
        // force = [_, 600, -900, 1000]; EMA(2) seeds at index 2
        assert_series(
            &efi(&[&C, &V], &[2.0]),
            &[NAN, NAN, -150.0, -150.0 + 1150.0 * 2.0 / 3.0],
        );
        // emv[k] = midpoint move * range * divisor / volume
        let e = [
            NAN,
            1.5 * 3.0 / 200.0,
            -0.5 * 2.0 / 300.0,
            1.5 * 3.0 / 400.0,
        ];
        assert_series(&eom(&[&H, &L, &V], &[1.0, 1.0]), &e);
        assert!(eom(&[&H, &L, &V], &[1.0, 0.0]).iter().all(|x| x.is_nan()));
    }

    #[test]
    fn kvo_sign_follows_trend() {
        let up: Vec<f64> = (0..40).map(|k| 10.0 + k as f64).collect();
        let hi: Vec<f64> = up.iter().map(|x| x + 1.0).collect();
        let lo: Vec<f64> = up.iter().map(|x| x - 1.0).collect();
        let vol = vec![1000.0; 40];
        let out = kvo(&[&hi, &lo, &up, &vol], &[3.0, 6.0, 3.0]);
        // first bar has no volume force, so the slow EMA is seeded at index 6
        assert!(out[0][5].is_nan() && out[0][6].is_finite());
        assert!(out[1][7].is_nan() && out[1][8].is_finite());
        // steady uptrend: volume force rises towards +100 * volume, so fast EMA leads
        assert!(out[0][39] > 0.0);
    }
}
