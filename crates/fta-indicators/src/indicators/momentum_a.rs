//! momentum indicators (part A: adx .. minusdi).

#![allow(unused_imports)]
use std::collections::VecDeque;

use crate::core::*;
use crate::{IndicatorDef, ind};

// ---------------------------------------------------------------------------
// private helpers
// ---------------------------------------------------------------------------

/// `a / b`, NaN when the divisor is zero or either side is NaN.
fn sdiv(a: f64, b: f64) -> f64 {
    if b == 0.0 || a.is_nan() || b.is_nan() {
        NAN
    } else {
        a / b
    }
}

/// `max(v, 0)` that keeps NaN (f64::max would turn NaN into 0).
fn pos(v: f64) -> f64 {
    if v.is_nan() { NAN } else { v.max(0.0) }
}

fn sub(a: &[f64], b: &[f64]) -> Vec<f64> {
    zip2(a, b, |x, y| x - y)
}

fn median_price(h: &[f64], l: &[f64]) -> Vec<f64> {
    zip2(h, l, |h, l| (h + l) / 2.0)
}

/// Wilder RSI (flat window = 50).
fn rsi_v(x: &[f64], n: usize) -> Vec<f64> {
    let d = diff(x, 1);
    let gain = map(&d, pos);
    let loss = map(&d, |v| pos(-v));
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

/// Rate of change in percent: `(x[t] / x[t-k] - 1) * 100`.
fn roc_v(x: &[f64], k: usize) -> Vec<f64> {
    (0..x.len())
        .map(|i| {
            if i >= k {
                (sdiv(x[i], x[i - k]) - 1.0) * 100.0
            } else {
                NAN
            }
        })
        .collect()
}

/// Kaufman adaptive MA (fast 2, slow 30), first value at index `n`, seeded with `x[n-1]`.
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

/// Moving average selected by TA-Lib code: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA
/// 5=TRIMA 6=KAMA 7=MAMA (unsupported, falls back to SMA) 8=T3 (vfactor 0.7).
/// A period <= 1 returns the input unchanged.
fn ma_v(x: &[f64], n: usize, code: f64) -> Vec<f64> {
    if n <= 1 {
        return x.to_vec();
    }
    match code as i64 {
        1 => ema(x, n),
        2 => wma(x, n),
        3 => {
            let e1 = ema(x, n);
            let e2 = ema(&e1, n);
            zip2(&e1, &e2, |a, b| 2.0 * a - b)
        }
        4 => {
            let e1 = ema(x, n);
            let e2 = ema(&e1, n);
            let e3 = ema(&e2, n);
            zip3(&e1, &e2, &e3, |a, b, c| 3.0 * a - 3.0 * b + c)
        }
        // SMA of SMA with windows n/2+1 and ceil(n/2) (equal for odd n)
        5 => sma(&sma(x, n / 2 + 1), n.div_ceil(2)),
        6 => kama_v(x, n),
        8 => {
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
        _ => sma(x, n),
    }
}

/// Zero-lag EMA: EMA of `2*x[t] - x[t-lag]`, lag = (n-1)/2. The first `lag`
/// valid samples are used as-is.
fn zlema_v(x: &[f64], n: usize) -> Vec<f64> {
    let lag = (n - 1) / 2;
    let start = x.iter().position(|v| !v.is_nan()).unwrap_or(x.len());
    let src: Vec<f64> = (0..x.len())
        .map(|i| {
            if i < start {
                NAN
            } else if i < start + lag {
                x[i]
            } else {
                2.0 * x[i] - x[i - lag]
            }
        })
        .collect();
    ema(&src, n)
}

/// True range with the first bar (no previous close) undefined.
fn tr_v(h: &[f64], l: &[f64], c: &[f64]) -> Vec<f64> {
    (0..c.len())
        .map(|i| {
            if i == 0 {
                NAN
            } else {
                (h[i] - l[i])
                    .max((h[i] - c[i - 1]).abs())
                    .max((l[i] - c[i - 1]).abs())
            }
        })
        .collect()
}

/// Wilder ATR seeded at index `n` from TR[1..=n] (the reference's seeding).
fn atr_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    rma(&tr_v(h, l, c), n)
}

/// (+DI, -DI): 100 * Wilder(+/-DM) / Wilder(TR), first value at index `n`.
fn di_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let len = c.len();
    let (mut pdm, mut mdm) = (nan_vec(len), nan_vec(len));
    let mut tr = tr_v(h, l, c);
    for i in 1..len {
        let (up, dn) = (h[i] - h[i - 1], l[i - 1] - l[i]);
        if up.is_nan() || dn.is_nan() || tr[i].is_nan() {
            tr[i] = NAN;
            continue;
        }
        pdm[i] = if up > dn && up > 0.0 { up } else { 0.0 };
        mdm[i] = if dn > up && dn > 0.0 { dn } else { 0.0 };
    }
    let str_ = rma(&tr, n);
    let di = |dm: &[f64]| {
        zip2(&rma(dm, n), &str_, |d, t| {
            if t > 0.0 { 100.0 * d / t } else { NAN }
        })
    };
    (di(&pdm), di(&mdm))
}

fn dx_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let (p, m) = di_v(h, l, c, n);
    zip2(&p, &m, |p, m| {
        if p + m > 0.0 {
            100.0 * (p - m).abs() / (p + m)
        } else {
            NAN
        }
    })
}

fn adx_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    rma(&dx_v(h, l, c, n), n)
}

/// Bars since the extreme of each trailing window of `w` bars (ties: most recent).
fn bars_since(x: &[f64], w: usize, better: impl Fn(f64, f64) -> bool) -> Vec<f64> {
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
        if i >= w {
            if x[i - w].is_nan() {
                nans -= 1;
            }
            if dq.front() == Some(&(i - w)) {
                dq.pop_front();
            }
        }
        if i + 1 >= w
            && nans == 0
            && let Some(&j) = dq.front()
        {
            out[i] = (i - j) as f64;
        }
    }
    out
}

/// (down, up) Aroon over `n + 1` bars.
fn aroon_v(h: &[f64], l: &[f64], n: usize) -> (Vec<f64>, Vec<f64>) {
    let k = n as f64;
    let up = map(&bars_since(h, n + 1, |new, old| new >= old), |s| {
        100.0 * (k - s) / k
    });
    let down = map(&bars_since(l, n + 1, |new, old| new <= old), |s| {
        100.0 * (k - s) / k
    });
    (down, up)
}

/// (macd, signal, histogram) with EMA lines; fast/slow are swapped if reversed.
fn macd_v(x: &[f64], fast: usize, slow: usize, signal: usize) -> Vec<Vec<f64>> {
    let (f, s) = if fast > slow {
        (slow, fast)
    } else {
        (fast, slow)
    };
    let m = sub(&ema(x, f), &ema(x, s));
    let sg = ema(&m, signal);
    let hist = sub(&m, &sg);
    vec![m, sg, hist]
}

fn macdzl_v(x: &[f64], fast: usize, slow: usize, signal: usize) -> Vec<Vec<f64>> {
    let m = sub(&zlema_v(x, fast), &zlema_v(x, slow));
    let sg = zlema_v(&m, signal);
    let hist = sub(&m, &sg);
    vec![m, sg, hist]
}

fn bbp_v(x: &[f64], n: usize, up: f64, dn: f64) -> Vec<f64> {
    let mid = if n <= 1 { x.to_vec() } else { sma(x, n) };
    let sd = stddev(x, n);
    zip3(x, &mid, &sd, |c, m, s| {
        let (upper, lower) = (m + up * s, m - dn * s);
        sdiv(c - lower, upper - lower)
    })
}

fn cci_v(h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let tp = typical_price(h, l, c);
    rolling(&tp, n, |w| {
        let m = mean(w);
        let md = w.iter().map(|v| (v - m).abs()).sum::<f64>() / w.len() as f64;
        if md > 0.0 {
            (w[w.len() - 1] - m) / (0.015 * md)
        } else {
            NAN
        }
    })
}

/// 4-bar symmetric weighted MA, weights [1, 2, 2, 1] / 6.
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

/// Relative Vigor Index: SUM(SWMA(close-open), n) / SUM(SWMA(high-low), n).
fn rvi_v(o: &[f64], h: &[f64], l: &[f64], c: &[f64], n: usize) -> Vec<f64> {
    let num = rolling_sum(&swma4(&sub(c, o)), n);
    let den = rolling_sum(&swma4(&sub(h, l)), n);
    zip2(&num, &den, sdiv)
}

/// Percent of the previous `k - 1` values strictly below the current one.
fn percent_rank(x: &[f64], k: usize) -> Vec<f64> {
    let mut out = nan_vec(x.len());
    if k < 2 {
        return out;
    }
    let w = k - 1;
    let mut sorted: Vec<f64> = Vec::with_capacity(k);
    let mut nans = 0usize;
    for i in 0..x.len() {
        // `sorted` holds the valid values of x[i-w..i]
        if i >= w && nans == 0 && !x[i].is_nan() {
            let below = sorted.partition_point(|v| *v < x[i]);
            out[i] = below as f64 / w as f64 * 100.0;
        }
        if x[i].is_nan() {
            nans += 1;
        } else {
            let at = sorted.partition_point(|v| *v < x[i]);
            sorted.insert(at, x[i]);
        }
        if i >= w {
            let old = x[i - w];
            if old.is_nan() {
                nans -= 1;
            } else {
                let at = sorted.partition_point(|v| *v < old);
                sorted.remove(at);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// indicators
// ---------------------------------------------------------------------------

fn adx(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    adx_v(i[0], i[1], i[2], period(p[0]))
}

fn adxr(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let a = adx_v(i[0], i[1], i[2], n);
    zip2(&a, &shift(&a, n - 1), |x, y| (x + y) / 2.0)
}

fn ao(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    let m = median_price(i[0], i[1]);
    sub(&sma(&m, 5), &sma(&m, 34))
}

fn aoacc(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let a = ao(i, p);
    sub(&a, &sma(&a, 5))
}

fn apo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (a, b) = (period(p[0]), period(p[1]));
    let (f, s) = if a > b { (b, a) } else { (a, b) };
    sub(&ma_v(i[0], f, p[2]), &ma_v(i[0], s, p[2]))
}

/// Outputs: down, up.
fn aroon(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (down, up) = aroon_v(i[0], i[1], period(p[0]));
    vec![down, up]
}

fn aroonosc(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let (down, up) = aroon_v(i[0], i[1], period(p[0]));
    sub(&up, &down)
}

fn bbp(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    bbp_v(i[0], period(p[0]), p[1], p[2])
}

/// Outputs: bbp, signal.
fn bbpsignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let b = bbp_v(i[0], period(p[0]), p[1], p[2]);
    let sig = ema(&b, period(p[3]));
    vec![b, sig]
}

fn bias(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(i[0], &sma(i[0], period(p[0])), |c, m| {
        100.0 * sdiv(c - m, m)
    })
}

fn bop(i: &[&[f64]], _p: &[f64]) -> Vec<f64> {
    (0..i[0].len())
        .map(|k| {
            let hl = i[1][k] - i[2][k];
            if hl > 0.0 {
                (i[3][k] - i[0][k]) / hl
            } else {
                NAN
            }
        })
        .collect()
}

/// Outputs: ar, br.
fn brar(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (o, h, l, c) = (i[0], i[1], i[2], i[3]);
    let n = period(p[0]);
    let pc = shift(c, 1);
    let ratio = |num: &[f64], den: &[f64]| {
        zip2(&rolling_sum(num, n), &rolling_sum(den, n), |a, b| {
            100.0 * sdiv(a, b)
        })
    };
    let ar = ratio(&sub(h, o), &sub(o, l));
    let br = ratio(
        &zip2(h, &pc, |h, pc| pos(h - pc)),
        &zip2(&pc, l, |pc, l| pos(pc - l)),
    );
    vec![ar, br]
}

fn cci(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    cci_v(i[0], i[1], i[2], period(p[0]))
}

/// Outputs: cci, signal.
fn ccisignal(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let c = cci_v(i[0], i[1], i[2], period(p[0]));
    let sig = ema(&c, period(p[1]));
    vec![c, sig]
}

fn cfo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let (slope, icpt) = linreg(i[0], n);
    zip3(i[0], &slope, &icpt, |x, s, b| {
        100.0 * sdiv(x - (b + s * n as f64), x)
    })
}

fn cmo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let d = diff(i[0], 1);
    let gain = rma(&map(&d, pos), n);
    let loss = rma(&map(&d, |v| pos(-v)), n);
    zip2(&gain, &loss, |g, l| {
        if g + l > 0.0 {
            100.0 * (g - l) / (g + l)
        } else {
            NAN
        }
    })
}

fn coppock(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let sum = zip2(
        &roc_v(i[0], period(p[0])),
        &roc_v(i[0], period(p[1])),
        |a, b| a + b,
    );
    wma(&sum, period(p[2]))
}

fn crsi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let c = i[0];
    let mut streak = vec![0.0; c.len()];
    for k in 1..c.len() {
        if c[k] > c[k - 1] {
            streak[k] = if streak[k - 1] >= 0.0 {
                streak[k - 1] + 1.0
            } else {
                1.0
            };
        } else if c[k] < c[k - 1] {
            streak[k] = if streak[k - 1] <= 0.0 {
                streak[k - 1] - 1.0
            } else {
                -1.0
            };
        }
    }
    let r1 = rsi_v(c, period(p[0]));
    let r2 = rsi_v(&streak, period(p[1]));
    let rank = percent_rank(&roc_v(c, 1), period(p[2]));
    zip3(&r1, &r2, &rank, |a, b, c| (a + b + c) / 3.0)
}

fn cti(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    if n < 2 {
        return nan_vec(i[0].len());
    }
    let tm = (n as f64 - 1.0) / 2.0;
    let vt = (n * n - 1) as f64 / 12.0;
    rolling(i[0], n, |w| {
        let m = mean(w);
        let (mut cov, mut vy) = (0.0, 0.0);
        for (k, y) in w.iter().enumerate() {
            cov += (k as f64 - tm) * (y - m);
            vy += (y - m) * (y - m);
        }
        let k = w.len() as f64;
        let denom = (vt * vy / k).sqrt();
        if denom > 0.0 {
            (cov / k / denom).clamp(-1.0, 1.0)
        } else {
            NAN
        }
    })
}

fn dem(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let dmax = sma(&map(&diff(i[0], 1), pos), n);
    let dmin = sma(&map(&diff(i[1], 1), |d| pos(-d)), n);
    zip2(&dmax, &dmin, |a, b| sdiv(a, a + b))
}

fn donchianpct(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    zip3(i[2], &highest(i[0], n), &lowest(i[1], n), |c, hh, ll| {
        sdiv(c - ll, hh - ll)
    })
}

fn dpo(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    sub(&shift(i[0], n / 2 + 1), &sma(i[0], n))
}

fn dx(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    dx_v(i[0], i[1], i[2], period(p[0]))
}

fn emadiff(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    sub(&ema(i[0], period(p[0])), &ema(i[0], period(p[1])))
}

fn er(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let vol = rolling_sum(&map(&diff(i[0], 1), f64::abs), n);
    zip2(&diff(i[0], n), &vol, |d, v| sdiv(d.abs(), v))
}

/// Outputs: bull, bear.
fn eri(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let e = ema(i[2], period(p[0]));
    vec![sub(i[0], &e), sub(i[1], &e)]
}

/// Outputs: fisher, signal.
fn fisher(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (h, l) = (i[0], i[1]);
    let n = period(p[0]);
    let (hh, ll) = (highest(h, n), lowest(l, n));
    let mut f = nan_vec(h.len());
    let (mut x, mut fprev) = (0.0f64, 0.0f64);
    for k in 0..h.len() {
        if hh[k].is_nan() || ll[k].is_nan() {
            continue;
        }
        let hl2 = (h[k] + l[k]) / 2.0;
        let raw = if hh[k] != ll[k] {
            2.0 * ((hl2 - ll[k]) / (hh[k] - ll[k])) - 1.0
        } else {
            0.0
        };
        x = (0.66 * raw + 0.67 * x).clamp(-0.999, 0.999);
        fprev = 0.5 * ((1.0 + x) / (1.0 - x)).ln() + 0.5 * fprev;
        f[k] = fprev;
    }
    let signal = shift(&f, 1);
    vec![f, signal]
}

/// Outputs: upper, lower.
fn gator(i: &[&[f64]], _p: &[f64]) -> Vec<Vec<f64>> {
    let m = median_price(i[0], i[1]);
    let jaw = shift(&rma(&m, 13), 8);
    let teeth = shift(&rma(&m, 8), 5);
    let lips = shift(&rma(&m, 5), 3);
    vec![
        zip2(&jaw, &teeth, |a, b| (a - b).abs()),
        zip2(&teeth, &lips, |a, b| -(a - b).abs()),
    ]
}

fn ifisher(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    // (e^2v - 1) / (e^2v + 1) == tanh(v), which stays finite for large |v|
    map(i[0], |v| (p[0] * v).tanh())
}

fn inertia(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[1]);
    let rvi = rvi_v(i[0], i[1], i[2], i[3], period(p[0]));
    let (slope, icpt) = linreg(&rvi, n);
    zip2(&slope, &icpt, |s, b| b + s * (n as f64 - 1.0))
}

fn kcb(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let mid = ema(i[2], n);
    let atr = atr_v(i[0], i[1], i[2], n);
    zip3(i[2], &mid, &atr, |c, m, a| {
        let (upper, lower) = (m + p[1] * a, m - p[1] * a);
        sdiv(c - lower, upper - lower)
    })
}

/// Outputs: k, d, j.
fn kdj(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let c = i[2];
    let n = period(p[0]);
    let (hh, ll) = (highest(i[0], n), lowest(i[1], n));
    let (mut k, mut d, mut j) = (nan_vec(c.len()), nan_vec(c.len()), nan_vec(c.len()));
    let (mut pk, mut pd) = (50.0, 50.0);
    for t in 0..c.len() {
        if hh[t].is_nan() || ll[t].is_nan() || c[t].is_nan() {
            continue;
        }
        let rsv = if hh[t] != ll[t] {
            (c[t] - ll[t]) / (hh[t] - ll[t]) * 100.0
        } else {
            0.0
        };
        pk = (2.0 / 3.0) * pk + (1.0 / 3.0) * rsv;
        pd = (2.0 / 3.0) * pd + (1.0 / 3.0) * pk;
        k[t] = pk;
        d[t] = pd;
        j[t] = 3.0 * pk - 2.0 * pd;
    }
    vec![k, d, j]
}

/// Outputs: kst, signal.
fn kst(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let mut k = vec![0.0; i[0].len()];
    for q in 0..4 {
        let rc = sma(&roc_v(i[0], period(p[q])), period(p[q + 4]));
        for (acc, v) in k.iter_mut().zip(&rc) {
            *acc += (q + 1) as f64 * v;
        }
    }
    let sig = sma(&k, period(p[8]));
    vec![k, sig]
}

/// Outputs: macd, signal, histogram.
fn macd(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    macd_v(i[0], period(p[0]), period(p[1]), period(p[2]))
}

/// Outputs: macd, signal, histogram.
fn macdext(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let (mut f, mut ft, mut s, mut st) = (period(p[0]), p[1], period(p[2]), p[3]);
    if f > s {
        std::mem::swap(&mut f, &mut s);
        std::mem::swap(&mut ft, &mut st);
    }
    let m = sub(&ma_v(i[0], f, ft), &ma_v(i[0], s, st));
    let sg = ma_v(&m, period(p[4]), p[5]);
    let hist = sub(&m, &sg);
    vec![m, sg, hist]
}

/// Outputs: macd, signal, histogram.
fn macdfix(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    macd_v(i[0], 12, 26, period(p[0]))
}

fn macdhist(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    macd(i, p).swap_remove(2)
}

fn macdpct(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    zip2(&macd(i, p)[0], i[0], |m, x| 100.0 * sdiv(m, x))
}

/// Outputs: macd_v, signal, histogram.
fn macdv(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    let c = i[2];
    let slow = period(p[1]);
    let d = sub(&ema(c, period(p[0])), &ema(c, slow));
    let m = zip2(&d, &atr_v(i[0], i[1], c, slow), |d, a| sdiv(d, a) * 100.0);
    let sg = ema(&m, period(p[2]));
    let hist = sub(&m, &sg);
    vec![m, sg, hist]
}

/// Outputs: macd, signal, histogram.
fn macdzl(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>> {
    macdzl_v(i[0], period(p[0]), period(p[1]), period(p[2]))
}

fn macdzlhist(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    macdzl(i, p).swap_remove(2)
}

fn mansfield(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let r = zip2(i[0], i[1], sdiv);
    zip2(&r, &sma(&r, period(p[0])), |r, m| 100.0 * sdiv(r - m, m))
}

fn mfi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    let n = period(p[0]);
    let tp = typical_price(i[0], i[1], i[2]);
    let v = i[3];
    let flow = |up: bool| -> Vec<f64> {
        let raw: Vec<f64> = (0..tp.len())
            .map(|k| {
                if k == 0 || tp[k].is_nan() || tp[k - 1].is_nan() || v[k].is_nan() {
                    NAN
                } else if (up && tp[k] > tp[k - 1]) || (!up && tp[k] < tp[k - 1]) {
                    tp[k] * v[k]
                } else {
                    0.0
                }
            })
            .collect();
        rolling_sum(&raw, n)
    };
    zip2(&flow(true), &flow(false), |pos, neg| {
        if pos.is_nan() || neg.is_nan() {
            NAN
        } else if neg <= 0.0 {
            if pos > 0.0 { 100.0 } else { NAN }
        } else {
            (100.0 - 100.0 / (1.0 + pos / neg)).clamp(0.0, 100.0)
        }
    })
}

fn minusdi(i: &[&[f64]], p: &[f64]) -> Vec<f64> {
    di_v(i[0], i[1], i[2], period(p[0])).1
}

pub static ALL: &[IndicatorDef] = &[
    ind!(
        adx,
        "momentum",
        "Average Directional Movement Index",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        adxr,
        "momentum",
        "Average Directional Movement Index Rating",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        ao,
        "momentum",
        "Awesome Oscillator: SMA((H+L)/2, 5) - SMA((H+L)/2, 34)",
        [high, low],
        []
    ),
    ind!(
        aoacc,
        "momentum",
        "Bill Williams' Acceleration/Deceleration: AO - SMA(AO, 5)",
        [high, low],
        []
    ),
    ind!(
        apo,
        "momentum",
        "Absolute Price Oscillator: MA(fast) - MA(slow). matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA(falls back to SMA) 8=T3",
        [values],
        [(fast_period, 12), (slow_period, 26), (matype, 0)]
    ),
    ind!(aroon, "momentum", "Aroon down/up", [high, low], [(period, 14)] => [down, up]),
    ind!(
        aroonosc,
        "momentum",
        "Aroon Oscillator: up - down",
        [high, low],
        [(period, 14)]
    ),
    ind!(
        bbp,
        "momentum",
        "Bollinger %B: (close - lower) / (upper - lower)",
        [values],
        [(period, 20), (nbdevup, 2), (nbdevdn, 2)]
    ),
    ind!(bbpsignal, "momentum", "Bollinger %B with an EMA-smoothed signal line",
        [values], [(period, 20), (nbdevup, 2), (nbdevdn, 2), (signal_period, 9)] => [bbp, signal]),
    ind!(
        bias,
        "momentum",
        "Bias: 100 * (close - SMA(close, p)) / SMA(close, p)",
        [values],
        [(period, 26)]
    ),
    ind!(
        bop,
        "momentum",
        "Balance of Power: (close - open) / (high - low)",
        [open, high, low, close],
        []
    ),
    ind!(brar, "momentum", "BRAR: AR (open vs range) and BR (prior close vs range) over `period` bars",
        [open, high, low, close], [(period, 26)] => [ar, br]),
    ind!(
        cci,
        "momentum",
        "Commodity Channel Index",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(ccisignal, "momentum", "Commodity Channel Index with an EMA-smoothed signal line",
        [high, low, close], [(period, 20), (signal_period, 9)] => [cci, signal]),
    ind!(
        cfo,
        "momentum",
        "Chande Forecast Oscillator: 100 * (x - TSF(x, p)) / x",
        [values],
        [(period, 9)]
    ),
    ind!(
        cmo,
        "momentum",
        "Chande Momentum Oscillator (Wilder-smoothed, TA-Lib style)",
        [values],
        [(period, 14)]
    ),
    ind!(
        coppock,
        "momentum",
        "Coppock Curve: WMA(ROC(x, long) + ROC(x, short), wma_period)",
        [values],
        [(long_period, 14), (short_period, 11), (wma_period, 10)]
    ),
    ind!(
        crsi,
        "momentum",
        "Connors RSI: (RSI(close, rsi_period) + RSI(streak, streak_period) + percent_rank(ROC1, rank_period)) / 3",
        [values],
        [(rsi_period, 3), (streak_period, 2), (rank_period, 100)]
    ),
    ind!(
        cti,
        "momentum",
        "Correlation Trend Indicator: rolling correlation of price with time over p bars",
        [values],
        [(period, 12)]
    ),
    ind!(
        dem,
        "momentum",
        "DeMarker: SMA(demax, p) / (SMA(demax, p) + SMA(demin, p))",
        [high, low],
        [(period, 14)]
    ),
    ind!(
        donchianpct,
        "momentum",
        "Donchian %B: (close - lower) / (upper - lower) over `period` bars",
        [high, low, close],
        [(period, 20)]
    ),
    ind!(
        dpo,
        "momentum",
        "Detrended Price Oscillator: close[t - (p/2+1)] - SMA(close, p)[t]",
        [values],
        [(period, 20)]
    ),
    ind!(
        dx,
        "momentum",
        "Directional Movement Index",
        [high, low, close],
        [(period, 14)]
    ),
    ind!(
        emadiff,
        "momentum",
        "EMA(x, fast) - EMA(x, slow): the MACD line without signal smoothing",
        [values],
        [(fast_period, 12), (slow_period, 26)]
    ),
    ind!(
        er,
        "momentum",
        "Kaufman Efficiency Ratio: |x - x[-p]| / SUM(|dx|, p), range [0,1]",
        [values],
        [(period, 10)]
    ),
    ind!(eri, "momentum", "Elder Ray Index: bull = high - EMA(close, p), bear = low - EMA(close, p)",
        [high, low, close], [(period, 13)] => [bull, bear]),
    ind!(fisher, "momentum", "Ehlers Fisher Transform of (H+L)/2 with a one-bar lagged signal",
        [high, low], [(period, 9)] => [fisher, signal]),
    ind!(gator, "momentum", "Gator Oscillator: upper = |jaw - teeth|, lower = -|teeth - lips|",
        [high, low], [] => [upper, lower]),
    ind!(
        ifisher,
        "momentum",
        "Inverse Fisher Transform of amplitude * signal, compressed into [-1, +1]",
        [values],
        [(amplitude, 1)]
    ),
    ind!(
        inertia,
        "momentum",
        "Inertia: linear-regression smoothing of RVI over `regression_period`",
        [open, high, low, close],
        [(rvi_period, 14), (regression_period, 20)]
    ),
    ind!(
        kcb,
        "momentum",
        "Keltner %B: (close - lower_kc) / (upper_kc - lower_kc)",
        [high, low, close],
        [(period, 20), (multiplier, 2)]
    ),
    ind!(kdj, "momentum", "KDJ stochastic: K and D are 2/3-1/3 smoothings of the raw stochastic, J = 3K - 2D",
        [high, low, close], [(period, 9)] => [k, d, j]),
    ind!(kst, "momentum", "Know Sure Thing: weighted sum of four ROC SMAs plus an SMA signal",
        [values],
        [(roc1, 10), (roc2, 15), (roc3, 20), (roc4, 30), (sma1, 10), (sma2, 10), (sma3, 10), (sma4, 15), (signal_period, 9)]
        => [kst, signal]),
    ind!(macd, "momentum", "Moving Average Convergence/Divergence",
        [values], [(fast_period, 12), (slow_period, 26), (signal_period, 9)] => [macd, signal, histogram]),
    ind!(macdext, "momentum",
        "MACD with selectable MA types. matype: 0=SMA 1=EMA 2=WMA 3=DEMA 4=TEMA 5=TRIMA 6=KAMA 7=MAMA(falls back to SMA) 8=T3",
        [values],
        [(fast_period, 12), (fast_matype, 0), (slow_period, 26), (slow_matype, 0), (signal_period, 9), (signal_matype, 0)]
        => [macd, signal, histogram]),
    ind!(macdfix, "momentum", "MACD with fixed fast=12, slow=26",
        [values], [(signal_period, 9)] => [macd, signal, histogram]),
    ind!(
        macdhist,
        "momentum",
        "MACD histogram only (macd - signal)",
        [values],
        [(fast_period, 12), (slow_period, 26), (signal_period, 9)]
    ),
    ind!(
        macdpct,
        "momentum",
        "MACD as a percent of price: 100 * MACD / close",
        [values],
        [(fast_period, 12), (slow_period, 26), (signal_period, 9)]
    ),
    ind!(macdv, "momentum", "MACD-V: (EMA(close, fast) - EMA(close, slow)) / ATR(slow) * 100",
        [high, low, close], [(fast_period, 12), (slow_period, 26), (signal_period, 9)]
        => [macd_v, signal, histogram]),
    ind!(macdzl, "momentum", "Zero-Lag MACD: ZLEMA(fast) - ZLEMA(slow) with ZLEMA signal and histogram",
        [values], [(fast_period, 12), (slow_period, 26), (signal_period, 9)] => [macd, signal, histogram]),
    ind!(
        macdzlhist,
        "momentum",
        "Zero-Lag MACD histogram only (zl_macd - zl_signal)",
        [values],
        [(fast_period, 12), (slow_period, 26), (signal_period, 9)]
    ),
    ind!(
        mansfield,
        "momentum",
        "Mansfield Relative Strength: 100 * (a/b - SMA(a/b, p)) / SMA(a/b, p)",
        [a, b],
        [(period, 52)]
    ),
    ind!(
        mfi,
        "momentum",
        "Money Flow Index",
        [high, low, close, volume],
        [(period, 14)]
    ),
    ind!(
        minusdi,
        "momentum",
        "Minus Directional Indicator",
        [high, low, close],
        [(period, 14)]
    ),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn ramp(n: usize) -> Vec<f64> {
        (0..n).map(|k| k as f64).collect()
    }

    /// Steadily rising bars: high = k+1, low = k, close = k+0.5 (TR = 1.5, +DM = 1, -DM = 0).
    fn rising(n: usize) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let x = ramp(n);
        (map(&x, |v| v + 1.0), x.clone(), map(&x, |v| v + 0.5))
    }

    #[test]
    fn directional_family_on_trends() {
        let (h, l, c) = rising(20);
        let up: [&[f64]; 3] = [&h, &l, &c];
        let mdi = minusdi(&up, &[3.0]);
        assert!(mdi[2].is_nan());
        assert!(close(mdi[3], 0.0));
        let d = dx(&up, &[3.0]);
        assert!(d[2].is_nan() && close(d[3], 100.0));
        let a = adx(&up, &[3.0]);
        assert!(a[4].is_nan() && close(a[5], 100.0) && close(a[19], 100.0));
        let r = adxr(&up, &[3.0]);
        assert!(r[6].is_nan() && close(r[7], 100.0));

        // mirror image: falling bars -> -DM = 1, TR = 1.5 -> -DI = 66.67
        let (fh, fl, fc) = (
            map(&h, |v| 100.0 - v + 1.0),
            map(&l, |v| 100.0 - v - 1.0),
            map(&c, |v| 100.0 - v),
        );
        let mdi = minusdi(&[&fh, &fl, &fc], &[3.0]);
        assert!(close(mdi[3], 100.0 / 1.5) && close(mdi[19], 100.0 / 1.5));
        // flat market: no range, everything undefined (never infinite)
        let flat = vec![5.0; 20];
        assert!(
            adx(&[&flat, &flat, &flat], &[3.0])
                .iter()
                .all(|v| v.is_nan())
        );
    }

    #[test]
    fn macd_family_on_ramp() {
        // An SMA-seeded EMA of a ramp lags by exactly (n-1)/2, so EMA3 - EMA6 = 1.5.
        let x = ramp(30);
        let m = macd(&[&x], &[3.0, 6.0, 3.0]);
        assert!(m[0][4].is_nan() && close(m[0][5], 1.5) && close(m[0][29], 1.5));
        assert!(m[1][6].is_nan() && close(m[1][7], 1.5));
        assert!(m[2][6].is_nan() && close(m[2][7], 0.0));
        // reversed periods are swapped
        assert!(close(macd(&[&x], &[6.0, 3.0, 3.0])[0][10], 1.5));
        assert!(close(emadiff(&[&x], &[3.0, 6.0])[10], 1.5));
        assert!(close(macdhist(&[&x], &[3.0, 6.0, 3.0])[10], 0.0));
        assert!(close(macdpct(&[&x], &[3.0, 6.0, 3.0])[10], 15.0));
        let fix = macdfix(&[&x], &[9.0]);
        let reference = macd(&[&x], &[12.0, 26.0, 9.0]);
        assert!(
            fix[0][24].is_nan() && close(fix[0][25], 7.0) && close(fix[0][29], reference[0][29])
        );
    }

    #[test]
    fn macdext_and_apo_ma_types() {
        let x: Vec<f64> = (0..80)
            .map(|k| 50.0 + (k as f64 * 0.3).sin() * 5.0 + k as f64 * 0.1)
            .collect();
        // EMA everywhere == macd
        let e = macdext(&[&x], &[5.0, 1.0, 10.0, 1.0, 4.0, 1.0]);
        let m = macd(&[&x], &[5.0, 10.0, 4.0]);
        for k in 0..3 {
            assert!(close(e[k][60], m[k][60]));
        }
        // SMA on a ramp: SMA3 - SMA6 = 1.5
        let r = ramp(20);
        let a = apo(&[&r], &[3.0, 6.0, 0.0]);
        assert!(a[4].is_nan() && close(a[5], 1.5));
        assert!(close(apo(&[&r], &[6.0, 3.0, 0.0])[5], 1.5));
        assert!(close(apo(&[&r], &[3.0, 6.0, 1.0])[9], 1.5));
        // every MA code yields finite values eventually; DEMA/TEMA/T3 track a ramp exactly
        for code in 0..=8 {
            let v = ma_v(&x, 5, code as f64);
            assert_eq!(v.len(), x.len());
            assert!(v[79].is_finite(), "ma code {code}");
        }
        let long = ramp(60);
        for code in [3.0, 4.0] {
            assert!(close(ma_v(&long, 5, code)[59], 59.0), "ma code {code}");
        }
        // T3 (v = 0.7) lags a ramp by 3 * (1 - v) * (n - 1) / 2 = 1.8
        assert!(close(ma_v(&long, 5, 8.0)[59], 59.0 - 1.8));
        // KAMA of a ramp: ER = 1 -> sc = (2/3)^2, steady-state lag (1 - sc) / sc = 1.25
        assert!((ma_v(&long, 5, 6.0)[59] - (59.0 - 1.25)).abs() < 1e-6);
        assert!(close(ma_v(&long, 5, 2.0)[59], 59.0 - 4.0 / 3.0));
        assert!(close(ma_v(&long, 6, 5.0)[59], 59.0 - 2.5));
    }

    #[test]
    fn macdv_and_zero_lag() {
        let (h, l, c) = rising(30);
        // EMA diff = 1.5 and ATR = 1.5 -> 100
        let v = macdv(&[&h, &l, &c], &[3.0, 6.0, 3.0]);
        assert!(v[0][5].is_nan() && close(v[0][6], 100.0));
        assert!(close(v[1][8], 100.0) && close(v[2][8], 0.0));
        let flat = vec![7.0; 40];
        let z = macdzl(&[&flat], &[3.0, 6.0, 3.0]);
        assert!(z[0][4].is_nan() && close(z[0][5], 0.0) && close(z[1][7], 0.0));
        let zh = macdzlhist(&[&c], &[3.0, 6.0, 3.0]);
        let z = macdzl(&[&c], &[3.0, 6.0, 3.0]);
        assert!(close(zh[20], z[0][20] - z[1][20]));
        // on a ramp ZLEMA3 has no lag and ZLEMA6 (de-lag 2, EMA lag 2.5) lags 0.5
        assert!((z[0][29] - 0.5).abs() < 1e-2);
    }

    #[test]
    fn cci_values() {
        // tp = k, window [k-2, k-1, k]: mean k-1, mean deviation 2/3 -> 1 / (0.015 * 2/3) = 100
        let x = ramp(10);
        let v = cci(&[&x, &x, &x], &[3.0]);
        assert!(v[1].is_nan() && close(v[2], 100.0) && close(v[9], 100.0));
        let flat = vec![3.0; 10];
        assert!(
            cci(&[&flat, &flat, &flat], &[3.0])
                .iter()
                .all(|v| v.is_nan())
        );
        let s = ccisignal(&[&x, &x, &x], &[3.0, 2.0]);
        assert!(s[1][2].is_nan() && close(s[1][3], 100.0));
    }

    #[test]
    fn aroon_values() {
        let (h, l, _) = rising(10);
        let a = aroon(&[&h, &l], &[3.0]);
        assert!(a[0][2].is_nan() && a[1][2].is_nan());
        assert!(close(a[0][3], 0.0) && close(a[1][3], 100.0));
        assert!(close(aroonosc(&[&h, &l], &[3.0])[9], 100.0));
        // high 3 bars ago, low 1 bar ago, period 4
        let h = [1.0, 9.0, 2.0, 2.0, 2.0];
        let l = [1.0, 1.0, 1.0, 0.0, 0.5];
        let a = aroon(&[&h, &l], &[4.0]);
        assert!(close(a[1][4], 25.0) && close(a[0][4], 75.0));
        // ties resolve to the most recent bar
        let t = [2.0, 2.0, 2.0];
        let a = aroon(&[&t, &t], &[2.0]);
        assert!(close(a[0][2], 100.0) && close(a[1][2], 100.0));
    }

    #[test]
    fn cmo_values() {
        let v = cmo(&[&ramp(10)], &[3.0]);
        assert!(v[2].is_nan() && close(v[3], 100.0));
        // 0,1,0,1,...: seed gain = loss = 0.5 -> 0; next up-bar: gain 0.75, loss 0.25 -> 50
        let x: Vec<f64> = (0..10).map(|k| (k % 2) as f64).collect();
        let v = cmo(&[&x], &[2.0]);
        assert!(v[1].is_nan() && close(v[2], 0.0) && close(v[3], 50.0));
        assert!(cmo(&[&[4.0; 8]], &[3.0]).iter().all(|v| v.is_nan()));
    }

    #[test]
    fn mfi_values() {
        let tp = [1.0, 2.0, 1.0, 2.0, 1.0];
        let vol = [1.0; 5];
        let v = mfi(&[&tp, &tp, &tp, &vol], &[2.0]);
        // window (bar1 up: flow 2, bar2 down: flow 1) -> 100 - 100/(1 + 2) = 66.67
        assert!(v[1].is_nan() && close(v[2], 100.0 - 100.0 / 3.0));
        assert!(close(v[3], 100.0 - 100.0 / 3.0));
        let (h, l, c) = rising(10);
        assert!(close(mfi(&[&h, &l, &c, &[10.0; 10]], &[3.0])[5], 100.0));
    }

    #[test]
    fn fisher_values() {
        let h = [1.0, 2.0, 2.0];
        let l = [0.0, 1.0, 1.0];
        let f = fisher(&[&h, &l], &[2.0]);
        // bar 1: hh=2, ll=0, hl2=1.5 -> raw 0.5, x = 0.33
        let f1 = 0.5 * (1.33f64 / 0.67).ln();
        assert!(f[0][0].is_nan() && close(f[0][1], f1));
        assert!(f[1][1].is_nan() && close(f[1][2], f1));
        // bar 2: hh=2, ll=1, hl2=1.5 -> raw 0, x = 0.67 * 0.33
        let x2: f64 = 0.67 * 0.33;
        assert!(close(
            f[0][2],
            0.5 * ((1.0 + x2) / (1.0 - x2)).ln() + 0.5 * f1
        ));
        // inverse fisher is tanh and saturates without overflow
        let v = ifisher(&[&[0.0, 0.5, 1000.0, -1000.0]], &[2.0]);
        assert!(
            close(v[0], 0.0) && close(v[1], 1f64.tanh()) && close(v[2], 1.0) && close(v[3], -1.0)
        );
    }

    #[test]
    fn kdj_values() {
        let out = kdj(&[&[2.0, 2.0], &[0.0, 0.0], &[2.0, 0.0]], &[1.0]);
        let k0 = 2.0 / 3.0 * 50.0 + 100.0 / 3.0;
        let d0 = 2.0 / 3.0 * 50.0 + k0 / 3.0;
        assert!(
            close(out[0][0], k0) && close(out[1][0], d0) && close(out[2][0], 3.0 * k0 - 2.0 * d0)
        );
        let k1 = 2.0 / 3.0 * k0;
        assert!(close(out[0][1], k1) && close(out[1][1], 2.0 / 3.0 * d0 + k1 / 3.0));
        let (h, l, c) = rising(6);
        assert!(kdj(&[&h, &l, &c], &[3.0])[0][1].is_nan());
    }

    #[test]
    fn band_position_indicators() {
        let x = ramp(12);
        // SMA3 = k-1, population sd = sqrt(2/3): %B = (1 + 2sd) / (4sd)
        let sd = (2.0f64 / 3.0).sqrt();
        let b = bbp(&[&x], &[3.0, 2.0, 2.0]);
        assert!(b[1].is_nan() && close(b[5], (1.0 + 2.0 * sd) / (4.0 * sd)));
        let s = bbpsignal(&[&x], &[3.0, 2.0, 2.0, 2.0]);
        assert!(s[1][2].is_nan() && close(s[1][3], b[5]));
        let (h, l, c) = rising(12);
        // close = k+0.5 within [k-2, k+1]
        assert!(close(donchianpct(&[&h, &l, &c], &[3.0])[5], 2.5 / 3.0));
        // EMA3 of close = k-0.5, ATR = 1.5, mult 2: (1 + 3) / 6
        let k = kcb(&[&h, &l, &c], &[3.0, 2.0]);
        assert!(k[2].is_nan() && close(k[3], 4.0 / 6.0));
        let e = eri(&[&h, &l, &c], &[3.0]);
        assert!(close(e[0][5], 1.5) && close(e[1][5], 0.5));
    }

    #[test]
    fn simple_ratio_oscillators() {
        let x = ramp(12);
        assert!(close(bias(&[&x], &[3.0])[5], 25.0));
        assert!(close(er(&[&x], &[3.0])[5], 1.0) && er(&[&x], &[3.0])[2].is_nan());
        assert!(close(er(&[&[0.0, 1.0, 0.0, 1.0, 0.0]], &[2.0])[4], 0.0));
        assert!(close(dpo(&[&x], &[4.0])[6], -1.5) && dpo(&[&x], &[4.0])[2].is_nan());
        assert!(close(cti(&[&x], &[5.0])[6], 1.0));
        assert!(close(cti(&[&map(&x, |v| -v)], &[5.0])[6], -1.0));
        // TSF of a ramp is the next value: 100 * (k - (k+1)) / k
        assert!(close(cfo(&[&x], &[4.0])[5], -20.0));
        let o = [1.0, 2.0, 5.0];
        let b = bop(
            &[&o, &[3.0, 2.0, 6.0], &[1.0, 2.0, 2.0], &[2.0, 2.0, 3.0]],
            &[],
        );
        assert!(close(b[0], 0.5) && b[1].is_nan() && close(b[2], -0.5));
        let (h, l, _) = rising(8);
        assert!(close(dem(&[&h, &l], &[3.0])[3], 1.0) && dem(&[&h, &l], &[3.0])[2].is_nan());
        let a = [2.0, 4.0, 6.0, 8.0];
        let bb = [1.0, 2.0, 3.0, 0.0];
        let m = mansfield(&[&a, &bb], &[2.0]);
        assert!(m[0].is_nan() && close(m[1], 0.0) && close(m[2], 0.0) && m[3].is_nan());
    }

    #[test]
    fn williams_oscillators() {
        let (h, l, _) = rising(45);
        // median = k+0.5: SMA5 lags 2, SMA34 lags 16.5
        let a = ao(&[&h, &l], &[]);
        assert!(a[32].is_nan() && close(a[33], 14.5));
        let acc = aoacc(&[&h, &l], &[]);
        assert!(acc[36].is_nan() && close(acc[37], 0.0));
        let flat = vec![3.0; 30];
        let g = gator(&[&flat, &flat], &[]);
        assert!(g[0][19].is_nan() && close(g[0][20], 0.0) && close(g[1][20], 0.0));
        assert!(g[1][11].is_nan() && close(g[1][12], 0.0));
    }

    #[test]
    fn roc_based_and_composites() {
        // constant 1% growth: ROC(p) = (1.01^p - 1) * 100
        let x: Vec<f64> = (0..40).map(|k| 1.01f64.powi(k)).collect();
        let roc = |p: i32| (1.01f64.powi(p) - 1.0) * 100.0;
        let c = coppock(&[&x], &[5.0, 3.0, 4.0]);
        assert!(c[7].is_nan() && (c[8] - (roc(5) + roc(3))).abs() < 1e-8);
        let k = kst(&[&x], &[2.0, 3.0, 4.0, 5.0, 2.0, 2.0, 2.0, 3.0, 2.0]);
        let want = roc(2) + 2.0 * roc(3) + 3.0 * roc(4) + 4.0 * roc(5);
        assert!(k[0][6].is_nan() && (k[0][7] - want).abs() < 1e-8);
        assert!(k[1][7].is_nan() && (k[1][8] - want).abs() < 1e-8);
        let r = ramp(12);
        // ramp: ROC1 shrinks every bar, so nothing in the window is below -> (100 + 100 + 0) / 3
        let v = crsi(&[&map(&r, |v| v + 1.0)], &[3.0, 2.0, 4.0]);
        assert!(v[3].is_nan() && close(v[4], 200.0 / 3.0));
        let rank = percent_rank(&[5.0, 1.0, 2.0, 3.0, 2.5], 4);
        assert!(rank[2].is_nan() && close(rank[3], 200.0 / 3.0) && close(rank[4], 200.0 / 3.0));
    }

    #[test]
    fn brar_and_inertia() {
        let n = 30;
        let (o, h, l, c) = (vec![10.0; n], vec![12.0; n], vec![9.0; n], vec![10.0; n]);
        let v = brar(&[&o, &h, &l, &c], &[4.0]);
        assert!(v[0][2].is_nan() && close(v[0][3], 200.0));
        assert!(v[1][3].is_nan() && close(v[1][4], 200.0));
        // close - open = 1, high - low = 3 on every bar -> RVI = 1/3, and so is its regression
        let c = vec![11.0; n];
        let v = inertia(&[&o, &h, &l, &c], &[3.0, 4.0]);
        assert!(v[7].is_nan() && close(v[8], 1.0 / 3.0) && close(v[29], 1.0 / 3.0));
    }
}
