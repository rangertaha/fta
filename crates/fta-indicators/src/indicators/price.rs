//! price indicators.

#![allow(unused_imports)]
use crate::core::*;
use crate::{IndicatorDef, ind};

fn ohlc_avg(o: &[f64], h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    (0..c.len())
        .map(|i| (o[i] + h[i] + l[i] + c[i]) / 4.0)
        .collect()
}

fn median_price(h: &[f64], l: &[f64]) -> Vec<f64> {
    zip2(h, l, |h, l| (h + l) / 2.0)
}

fn weighted_close(h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    zip3(h, l, c, |h, l, c| (h + l + 2.0 * c) / 4.0)
}

fn avgprice(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    ohlc_avg(i[0], i[1], i[2], i[3])
}

/// Outputs: open, high, low, close. A bar with a NaN input emits NaN and the
/// recursion resumes from the last valid Heikin-Ashi bar.
fn heikinashi(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let (o, h, l, c) = (i[0], i[1], i[2], i[3]);
    let n = c.len();
    let (mut ho, mut hh, mut hl, mut hc) = (nan_vec(n), nan_vec(n), nan_vec(n), nan_vec(n));
    // (ha_open, ha_close) of the previous valid bar
    let mut prev: Option<(f64, f64)> = None;
    for k in 0..n {
        let close = (o[k] + h[k] + l[k] + c[k]) / 4.0;
        if close.is_nan() {
            continue;
        }
        let (open, high, low) = match prev {
            None => ((o[k] + c[k]) / 2.0, h[k], l[k]),
            Some((po, pc)) => {
                let open = (po + pc) / 2.0;
                (open, h[k].max(open).max(close), l[k].min(open).min(close))
            }
        };
        ho[k] = open;
        hh[k] = high;
        hl[k] = low;
        hc[k] = close;
        prev = Some((open, close));
    }
    vec![ho, hh, hl, hc]
}

fn hlc3(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    typical_price(i[0], i[1], i[2])
}

fn medprice(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    median_price(i[0], i[1])
}

fn medsmooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&median_price(i[0], i[1]), period(p[0]))
}

fn ohlc4(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    ohlc_avg(i[0], i[1], i[2], i[3])
}

fn tpsmooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&typical_price(i[0], i[1], i[2]), period(p[0]))
}

fn typprice(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    typical_price(i[0], i[1], i[2])
}

fn wclprice(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    weighted_close(i[0], i[1], i[2])
}

fn wcpsmooth(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    ema(&weighted_close(i[0], i[1], i[2]), period(p[0]))
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        avgprice,
        "price",
        "Average Price: (open + high + low + close) / 4",
        [open, high, low, close],
        []
    ),
    ind!(heikinashi, "price", "Heikin-Ashi candles", [open, high, low, close], [] => [open, high, low, close]),
    ind!(
        hlc3,
        "price",
        "Typical Price: (high + low + close) / 3",
        [high, low, close],
        []
    ),
    ind!(
        medprice,
        "price",
        "Median Price: (high + low) / 2",
        [high, low],
        []
    ),
    ind!(
        medsmooth,
        "price",
        "EMA-smoothed Median Price (high + low) / 2",
        [high, low],
        [(period, 14)]
    ),
    ind!(
        ohlc4,
        "price",
        "OHLC Average: (open + high + low + close) / 4",
        [open, high, low, close],
        []
    ),
    ind!(
        tpsmooth,
        "price",
        "EMA of Typical Price (HLC3)",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        typprice,
        "price",
        "Typical Price: (high + low + close) / 3",
        [high, low, close],
        []
    ),
    ind!(
        wclprice,
        "price",
        "Weighted Close Price: (high + low + 2 * close) / 4",
        [high, low, close],
        []
    ),
    ind!(
        wcpsmooth,
        "price",
        "EMA-smoothed Weighted Close Price (high + low + 2 * close) / 4",
        [high, low, close],
        [(period, 14)]
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    const O: [f64; 3] = [10.0, 11.0, 12.0];
    const H: [f64; 3] = [12.0, 13.0, 16.0];
    const L: [f64; 3] = [9.0, 10.0, 11.0];
    const C: [f64; 3] = [11.0, 12.0, 15.0];

    #[test]
    fn price_transforms() {
        assert_eq!(avgprice(&[&O, &H, &L, &C], &[]), vec![10.5, 11.5, 13.5]);
        assert_eq!(ohlc4(&[&O, &H, &L, &C], &[]), vec![10.5, 11.5, 13.5]);
        assert_eq!(medprice(&[&H, &L], &[]), vec![10.5, 11.5, 13.5]);
        assert_eq!(
            typprice(&[&H, &L, &C], &[]),
            vec![32.0 / 3.0, 35.0 / 3.0, 14.0]
        );
        assert_eq!(hlc3(&[&H, &L, &C], &[]), typprice(&[&H, &L, &C], &[]));
        assert_eq!(wclprice(&[&H, &L, &C], &[]), vec![10.75, 11.75, 14.25]);
    }

    #[test]
    fn smoothed_prices_are_ema_of_the_transform() {
        // EMA(2): seed = mean of first two, then alpha = 2/3
        let m = medsmooth(&[&H, &L], &[2.0]);
        assert!(m[0].is_nan());
        assert!((m[1] - 11.0).abs() < 1e-12);
        assert!((m[2] - (11.0 + (13.5 - 11.0) * 2.0 / 3.0)).abs() < 1e-12);
        let w = wcpsmooth(&[&H, &L, &C], &[2.0]);
        assert!((w[1] - 11.25).abs() < 1e-12 && (w[2] - 13.25).abs() < 1e-12);
        let t = tpsmooth(&[&H, &L, &C], &[1.0]);
        assert_eq!(t, typprice(&[&H, &L, &C], &[]));
    }

    #[test]
    fn heikinashi_hand_calc() {
        let out = heikinashi(&[&O, &H, &L, &C], &[]);
        // bar 0: open = (o+c)/2, close = ohlc4; bar k: open = mean(prev open, prev close)
        assert_eq!(out[0], vec![10.5, 10.5, 11.0]);
        assert_eq!(out[1], vec![12.0, 13.0, 16.0]);
        assert_eq!(out[2], vec![9.0, 10.0, 11.0]);
        assert_eq!(out[3], vec![10.5, 11.5, 13.5]);
    }

    #[test]
    fn heikinashi_resumes_after_nan() {
        let c = [11.0, f64::NAN, 15.0];
        let out = heikinashi(&[&O, &H, &L, &c], &[]);
        assert!(out.iter().all(|s| s[1].is_nan()));
        assert_eq!(out[0][2], 10.5); // mean of bar 0's ha_open / ha_close
        assert_eq!(out[3][2], 13.5);
    }
}
