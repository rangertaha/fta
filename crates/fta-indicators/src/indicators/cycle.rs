//! cycle indicators.
//!
//! All of these are recursive filters, so a NaN would poison the state for the
//! rest of the series. Each indicator is therefore computed independently on
//! every maximal run of finite inputs (the filter restarts after a gap).

#![allow(unused_imports)]
use std::f64::consts::PI;

use crate::core::*;
use crate::{IndicatorDef, ind};

/// Bars before the Hilbert-transform outputs are considered stable.
const HT_WARMUP: usize = 32;

/// Run `f` (returning `outputs` series) on each maximal run of finite values;
/// non-finite results and gap positions are NaN.
fn by_runs(x: &[f64], outputs: usize, f: impl Fn(&[f64]) -> Vec<Vec<f64>>) -> Vec<Vec<f64>> {
    let mut out = vec![nan_vec(x.len()); outputs];
    let mut s = 0;
    while s < x.len() {
        if !x[s].is_finite() {
            s += 1;
            continue;
        }
        let mut e = s;
        while e < x.len() && x[e].is_finite() {
            e += 1;
        }
        for (o, r) in out.iter_mut().zip(f(&x[s..e])) {
            for (j, v) in r.into_iter().enumerate() {
                if v.is_finite() {
                    o[s + j] = v;
                }
            }
        }
        s = e;
    }
    out
}

fn single(mut v: Vec<Vec<f64>>) -> Vec<f64> {
    v.pop().unwrap_or_default()
}

fn cybercycle_run(x: &[f64], alpha: f64) -> Vec<f64> {
    let n = x.len();
    let mut out = nan_vec(n);
    if n < 6 {
        return out;
    }
    let mut smooth = vec![0.0; n];
    for i in 3..n {
        smooth[i] = (x[i] + 2.0 * x[i - 1] + 2.0 * x[i - 2] + x[i - 3]) / 6.0;
    }
    let a2 = (1.0 - alpha / 2.0) * (1.0 - alpha / 2.0);
    let o = 1.0 - alpha;
    // The recursion starts at the first bar with three real `smooth` values;
    // earlier cycle values count as 0.
    let (mut c1, mut c2) = (0.0, 0.0);
    for i in 5..n {
        let c = a2 * (smooth[i] - 2.0 * smooth[i - 1] + smooth[i - 2]) + 2.0 * o * c1 - o * o * c2;
        out[i] = c;
        (c1, c2) = (c, c1);
    }
    out
}

fn cybercycle(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    single(by_runs(i[0], 1, |x| vec![cybercycle_run(x, p[0])]))
}

fn decycler_run(x: &[f64], period: usize) -> Vec<f64> {
    let n = x.len();
    if period < 2 || n < 3 {
        return nan_vec(n);
    }
    // Ehlers' decycler high-pass: w = 0.707 * 2pi / P (the unscaled w makes
    // cos(w) = 0 at P = 4, so alpha = 0 and the filter diverges).
    let w = 0.707 * 2.0 * PI / period as f64;
    if w.cos().abs() < 1e-9 {
        return nan_vec(n);
    }
    let alpha = (w.cos() + w.sin() - 1.0) / w.cos();
    let a2 = (1.0 - alpha / 2.0) * (1.0 - alpha / 2.0);
    let o = 1.0 - alpha;
    let mut hp = vec![0.0; n];
    for i in 2..n {
        hp[i] = a2 * (x[i] - 2.0 * x[i - 1] + x[i - 2]) + 2.0 * o * hp[i - 1] - o * o * hp[i - 2];
    }
    zip2(x, &hp, |v, h| v - h)
}

fn decycler(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    single(by_runs(i[0], 1, |x| vec![decycler_run(x, n)]))
}

/// Per-bar outputs of the shared Hilbert-transform pipeline (zero before the
/// filters have enough history, exactly like the reference).
struct Ht {
    smooth: Vec<f64>,
    i1: Vec<f64>,
    q1: Vec<f64>,
    smooth_period: Vec<f64>,
}

fn ht_compute(price: &[f64]) -> Ht {
    let n = price.len();
    let z = || vec![0.0; n];
    let (mut smooth, mut detrender, mut i1, mut q1) = (z(), z(), z(), z());
    let (mut ji, mut jq, mut i2, mut q2) = (z(), z(), z(), z());
    let (mut re, mut im, mut per, mut smooth_period) = (z(), z(), z(), z());
    if n >= 7 {
        for i in 3..n {
            smooth[i] =
                (4.0 * price[i] + 3.0 * price[i - 1] + 2.0 * price[i - 2] + price[i - 3]) / 10.0;
        }
        let hilbert = |s: &[f64], i: usize| {
            0.0962 * s[i] + 0.5769 * s[i - 2] - 0.5769 * s[i - 4] - 0.0962 * s[i - 6]
        };
        for i in 6..n {
            let adj = 0.075 * per[i - 1] + 0.54;
            detrender[i] = hilbert(&smooth, i) * adj;
            q1[i] = hilbert(&detrender, i) * adj;
            i1[i] = detrender[i - 3];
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
                p = 2.0 * PI / (im[i] / re[i]).atan();
            }
            if p > 1.5 * prev && prev > 0.0 {
                p = 1.5 * prev;
            }
            if prev > 0.0 && p < 0.67 * prev {
                p = 0.67 * prev;
            }
            // also maps a NaN estimate (overflowing inputs) to the lower bound
            if p.is_nan() || p < 6.0 {
                p = 6.0;
            }
            if p > 50.0 {
                p = 50.0;
            }
            per[i] = 0.2 * p + 0.8 * prev;
            smooth_period[i] = 0.33 * per[i] + 0.67 * smooth_period[i - 1];
        }
    }
    Ht {
        smooth,
        i1,
        q1,
        smooth_period,
    }
}

/// Rounded dominant-cycle length in bars (>= 1).
fn dc_len(v: f64) -> usize {
    if v.is_finite() && v >= 1.0 {
        v.round() as usize
    } else {
        1
    }
}

/// Instantaneous trendline: WMA of price over half the dominant cycle.
fn ht_trendline_run(x: &[f64], st: &Ht) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    for i in HT_WARMUP..x.len() {
        let dcp = dc_len(st.smooth_period[i] / 2.0);
        if i + 1 < dcp {
            continue;
        }
        let num: f64 = (0..dcp).map(|j| x[i - j] * (dcp - j) as f64).sum();
        out[i] = num / ((dcp * (dcp + 1)) as f64 / 2.0);
    }
    out
}

/// Dominant cycle phase in degrees.
fn ht_phase_run(x: &[f64], st: &Ht) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    for (i, slot) in out.iter_mut().enumerate().skip(HT_WARMUP) {
        let dcp = dc_len(st.smooth_period[i]);
        if i + 1 < dcp {
            continue;
        }
        let (mut real_part, mut imag_part) = (0.0, 0.0);
        for j in 0..dcp {
            let theta = 2.0 * PI * j as f64 / dcp as f64;
            real_part += theta.sin() * st.smooth[i - j];
            imag_part += theta.cos() * st.smooth[i - j];
        }
        let mut phase = if imag_part.abs() > 0.0 {
            (real_part / imag_part).atan().to_degrees()
        } else if real_part > 0.0 {
            90.0
        } else if real_part < 0.0 {
            -90.0
        } else {
            0.0
        };
        phase += 90.0;
        if imag_part < 0.0 {
            phase += 180.0;
        }
        if phase > 315.0 {
            phase -= 360.0;
        }
        *slot = phase;
    }
    out
}

fn htdcperiod(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    single(by_runs(i[0], 1, |x| {
        let st = ht_compute(x);
        vec![
            (0..x.len())
                .map(|t| {
                    if t >= HT_WARMUP {
                        st.smooth_period[t]
                    } else {
                        NAN
                    }
                })
                .collect(),
        ]
    }))
}

fn htdcphase(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    single(by_runs(i[0], 1, |x| vec![ht_phase_run(x, &ht_compute(x))]))
}

/// Outputs: in_phase, quadrature.
fn htphasor(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    by_runs(i[0], 2, |x| {
        let st = ht_compute(x);
        let cut = |s: &[f64]| {
            (0..s.len())
                .map(|t| if t >= HT_WARMUP { s[t] } else { NAN })
                .collect()
        };
        vec![cut(&st.i1), cut(&st.q1)]
    })
}

/// Outputs: sine, lead_sine.
fn htsine(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    by_runs(i[0], 2, |x| {
        let phase = ht_phase_run(x, &ht_compute(x));
        vec![
            map(&phase, |d| d.to_radians().sin()),
            map(&phase, |d| (d + 45.0).to_radians().sin()),
        ]
    })
}

fn httrendmode_run(x: &[f64]) -> Vec<f64> {
    let n = x.len();
    let mut out = nan_vec(n);
    if n <= HT_WARMUP {
        return out;
    }
    let st = ht_compute(x);
    let trendline = ht_trendline_run(x, &st);
    let mut days_in_trend = 0usize;
    for i in HT_WARMUP..n {
        let dcp = dc_len(st.smooth_period[i]);
        let mut mode = 0.0;
        // Trend when price has stayed on one side of the trendline for more
        // than half the dominant cycle.
        if i >= dcp && !trendline[i - dcp].is_nan() && !trendline[i].is_nan() {
            let above = x[i] > trendline[i];
            let persistent = (1..=dcp / 2)
                .take_while(|j| i - j >= HT_WARMUP)
                .all(|j| (x[i - j] > trendline[i - j]) == above);
            if persistent {
                days_in_trend += 1;
                if days_in_trend > dcp / 2 {
                    mode = 1.0;
                }
            } else {
                days_in_trend = 0;
            }
        }
        out[i] = mode;
    }
    out
}

fn httrendmode(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    single(by_runs(i[0], 1, |x| vec![httrendmode_run(x)]))
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        cybercycle,
        "cycle",
        "Ehlers Cyber Cycle: cycle component of a 4-bar smoothed series",
        [values],
        [(alpha, 0.07)]
    ),
    ind!(
        decycler,
        "cycle",
        "Ehlers High-Pass Decycler: value minus a 2-pole high-pass filter; removes cycles shorter than `period`",
        [values],
        [(period, 50)]
    ),
    ind!(
        htdcperiod,
        "cycle",
        "Hilbert Transform - Dominant Cycle Period",
        [values],
        []
    ),
    ind!(
        htdcphase,
        "cycle",
        "Hilbert Transform - Dominant Cycle Phase (degrees)",
        [values],
        []
    ),
    ind!(htphasor, "cycle", "Hilbert Transform - Phasor Components", [values], [] => [in_phase, quadrature]),
    ind!(htsine, "cycle", "Hilbert Transform - SineWave: sin(phase) and sin(phase + 45 degrees)",
        [values], [] => [sine, lead_sine]),
    ind!(
        httrendmode,
        "cycle",
        "Hilbert Transform - Trend vs Cycle Mode (1 = trend, 0 = cycle)",
        [values],
        []
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn sine(n: usize, period: f64) -> Vec<f64> {
        (0..n)
            .map(|t| 100.0 + 5.0 * (2.0 * PI * t as f64 / period).sin())
            .collect()
    }

    #[test]
    fn cybercycle_is_zero_on_a_line() {
        let x: Vec<f64> = (0..30).map(|t| 50.0 + 1.5 * t as f64).collect();
        let c = cybercycle(&[&x], &[0.07]);
        assert!(c[4].is_nan());
        assert!(c[5..].iter().all(|v| close(*v, 0.0)));
        // hand check of the first value on a non-linear series
        let y = [1.0, 2.0, 4.0, 7.0, 11.0, 16.0];
        // smooth[3] = 26/6, smooth[4] = 44/6, smooth[5] = 68/6 -> second difference 1
        let c = cybercycle(&[&y], &[0.5]);
        assert!(close(c[5], 0.75 * 0.75));
    }

    #[test]
    fn decycler_passes_constant_and_first_values() {
        let d = decycler(&[&[7.0; 20]], &[10.0]);
        assert!(d.iter().all(|v| close(*v, 7.0)));
        let x = [1.0, 2.0, 4.0, 3.0];
        let d = decycler(&[&x], &[10.0]);
        assert!(close(d[0], 1.0) && close(d[1], 2.0));
        let w = 0.707 * 2.0 * PI / 10.0;
        let alpha = (w.cos() + w.sin() - 1.0) / w.cos();
        let hp2 = (1.0 - alpha / 2.0).powi(2) * (4.0 - 4.0 + 1.0);
        assert!(close(d[2], 4.0 - hp2));
        assert!(decycler(&[&x], &[1.0]).iter().all(|v| v.is_nan()));
        // period 4 used to make alpha = 0 and diverge (3073 on a 100..120 ramp)
        let ramp: Vec<f64> = (0..2000)
            .map(|i| 100.0 + 20.0 * i as f64 / 1999.0)
            .collect();
        let d = decycler(&[&ramp], &[4.0]);
        assert!((d[1999] - 120.0).abs() < 1.0, "{}", d[1999]);
    }

    #[test]
    fn ht_outputs_have_warmup_and_sane_ranges() {
        let x = sine(300, 20.0);
        let per = htdcperiod(&[&x], &[]);
        assert!(per[..HT_WARMUP].iter().all(|v| v.is_nan()));
        assert!(per[HT_WARMUP..].iter().all(|v| *v > 0.0 && *v <= 50.0));
        // a clean 20-bar cycle is measured as roughly 20 bars
        assert!((per[299] - 20.0).abs() < 3.0, "period {}", per[299]);
        let phase = htdcphase(&[&x], &[]);
        assert!(phase[HT_WARMUP - 1].is_nan());
        assert!(phase[100..].iter().all(|v| (-45.0..=315.0).contains(v)));
        let s = htsine(&[&x], &[]);
        assert!(s[0][HT_WARMUP - 1].is_nan() && s[1][HT_WARMUP - 1].is_nan());
        assert!(
            s[0][100..]
                .iter()
                .chain(&s[1][100..])
                .all(|v| v.abs() <= 1.0)
        );
        assert!(close(s[0][200], phase[200].to_radians().sin()));
        let ph = htphasor(&[&x], &[]);
        assert!(
            ph[0][HT_WARMUP - 1].is_nan()
                && !ph[0][HT_WARMUP].is_nan()
                && !ph[1][HT_WARMUP].is_nan()
        );
    }

    #[test]
    fn trendmode_flags_a_steady_trend() {
        let x: Vec<f64> = (0..200).map(|t| 100.0 + t as f64).collect();
        let m = httrendmode(&[&x], &[]);
        assert!(m[HT_WARMUP - 1].is_nan());
        assert!(m[HT_WARMUP..].iter().all(|v| *v == 0.0 || *v == 1.0));
        assert_eq!(m[199], 1.0);
    }

    #[test]
    fn filters_restart_after_a_gap() {
        let mut x = sine(120, 20.0);
        x[40] = f64::NAN;
        let d = decycler(&[&x], &[10.0]);
        assert!(d[40].is_nan());
        assert!(close(d[41], x[41]) && !d[119].is_nan());
        let per = htdcperiod(&[&x], &[]);
        assert!(per[39].is_finite());
        assert!(per[40..41 + HT_WARMUP].iter().all(|v| v.is_nan()));
        assert!(per[41 + HT_WARMUP].is_finite());
    }
}
