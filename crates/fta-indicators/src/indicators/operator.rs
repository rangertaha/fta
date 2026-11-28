//! operator indicators.

#![allow(unused_imports)]
use std::collections::VecDeque;

use crate::core::*;
use crate::{IndicatorDef, ind};

/// Position (index into the series) of the rolling extreme, O(n). `better`
/// must be strict so ties resolve to the earliest bar, like the reference.
fn rolling_arg(x: &[f64], n: usize, better: impl Fn(f64, f64) -> bool) -> Vec<f64> {
    let mut out = nan_vec(x.len());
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
        if i + 1 >= n
            && nans == 0
            && let Some(&j) = dq.front()
        {
            out[i] = j as f64;
        }
    }
    out
}

fn max(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    highest(i[0], period(p[0]))
}

fn maxindex(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    rolling_arg(i[0], period(p[0]), |new, old| new > old)
}

fn min(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    lowest(i[0], period(p[0]))
}

fn minindex(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    rolling_arg(i[0], period(p[0]), |new, old| new < old)
}

/// Outputs: min, max.
fn minmax(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    vec![min(i, p), max(i, p)]
}

/// Outputs: min_idx, max_idx.
fn minmaxindex(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    vec![minindex(i, p), maxindex(i, p)]
}

fn sumwindow(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    rolling_sum(i[0], period(p[0]))
}

pub static ALL: &[IndicatorDef] = &[
    ind!(max, "operator", "Rolling maximum", [values], [(period, 30)]),
    ind!(
        maxindex,
        "operator",
        "Index (0-based position in the series) of the rolling maximum; ties give the earliest bar",
        [values],
        [(period, 30)]
    ),
    ind!(min, "operator", "Rolling minimum", [values], [(period, 30)]),
    ind!(
        minindex,
        "operator",
        "Index (0-based position in the series) of the rolling minimum; ties give the earliest bar",
        [values],
        [(period, 30)]
    ),
    ind!(minmax, "operator", "Rolling minimum and maximum", [values], [(period, 30)] => [min, max]),
    ind!(minmaxindex, "operator", "Indices (0-based positions) of the rolling minimum and maximum",
        [values], [(period, 30)] => [min_idx, max_idx]),
    ind!(
        sumwindow,
        "operator",
        "Rolling sum",
        [values],
        [(period, 30)]
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    const X: [f64; 8] = [3.0, 1.0, 4.0, 1.0, 5.0, 9.0, 2.0, 6.0];

    #[test]
    fn max_min_values() {
        let (mx, mn) = (max(&[&X], &[3.0]), min(&[&X], &[3.0]));
        assert!(mx[1].is_nan() && mn[1].is_nan());
        assert_eq!(&mx[2..], &[4.0, 4.0, 5.0, 9.0, 9.0, 9.0]);
        assert_eq!(&mn[2..], &[1.0, 1.0, 1.0, 1.0, 2.0, 2.0]);
        let both = minmax(&[&X], &[3.0]);
        assert_eq!(&both[0][2..], &mn[2..]);
        assert_eq!(&both[1][2..], &mx[2..]);
    }

    #[test]
    fn index_of_extremes_prefers_earliest_tie() {
        let (mx, mn) = (maxindex(&[&X], &[3.0]), minindex(&[&X], &[3.0]));
        assert!(mx[1].is_nan() && mn[1].is_nan());
        assert_eq!(&mx[2..], &[2.0, 2.0, 4.0, 5.0, 5.0, 5.0]);
        assert_eq!(&mn[2..], &[1.0, 1.0, 3.0, 3.0, 6.0, 6.0]);
        let both = minmaxindex(&[&X], &[3.0]);
        assert_eq!(&both[0][2..], &mn[2..]);
        assert_eq!(&both[1][2..], &mx[2..]);
        assert_eq!(&maxindex(&[&[7.0, 7.0, 7.0]], &[2.0])[1..], &[0.0, 1.0]);
    }

    #[test]
    fn index_matches_naive_scan() {
        let x: Vec<f64> = (0..300).map(|i| ((i * 37) % 23) as f64).collect();
        for n in [1usize, 5, 30] {
            let got = maxindex(&[&x], &[n as f64]);
            for (i, g) in got.iter().enumerate().skip(n - 1) {
                let start = i + 1 - n;
                let mut idx = start;
                for j in start..=i {
                    if x[j] > x[idx] {
                        idx = j;
                    }
                }
                assert_eq!(*g, idx as f64);
            }
        }
    }

    #[test]
    fn sumwindow_values_and_gaps() {
        let s = sumwindow(&[&X], &[3.0]);
        assert!(s[1].is_nan());
        assert_eq!(&s[2..], &[8.0, 6.0, 10.0, 15.0, 16.0, 17.0]);
        let g = maxindex(&[&[1.0, f64::NAN, 3.0, 2.0]], &[2.0]);
        assert!(g[1].is_nan() && g[2].is_nan());
        assert_eq!(g[3], 2.0);
    }
}
