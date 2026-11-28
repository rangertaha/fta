//! fta indicators: the full technical-analysis library (307 indicators in 11 groups), ported
//! from the author's `massive-ta` (massive-mcp). AGPL-3.0-or-later (ADR-0002): the server, the
//! lab and SQL use it directly; MIT agents reach it through the host's `Ta.Compute`, and keep
//! `fta-ta`'s incremental indicators for in-process use.
//!
//! - [`core`]: shared O(n) primitives (SMA, EMA, rolling extrema, ...).
//! - [`indicators`]: one module per group; every indicator is a plain function over `f64`
//!   slices plus an [`IndicatorDef`] entry created with [`ind!`].
//! - [`registry`] / [`lookup`] / [`suggest`]: the catalog (names follow TA-Lib).
//! - [`stream`]: runs any indicator one bar at a time (live use), and [`stream::causal`], the
//!   look-ahead-free series every backtest, feature and SQL query uses ([`stream::LOOKAHEAD`]).
//! - SQL window functions over the lake are registered by `fta-data` (`rsi(close, 14) OVER w`).
//!
//! Adding an indicator: write the function in the group's module and add one `ind!(...)` line to
//! that module's `ALL`.
#![allow(missing_docs, clippy::unwrap_used)] // Ported code; documented through the registry.

pub mod core;
mod def;
pub mod indicators;
pub mod stream;

use std::sync::LazyLock;

pub use def::{ComputeFn, IndicatorDef};

static REGISTRY: LazyLock<Vec<&'static IndicatorDef>> = LazyLock::new(|| {
    let mut all: Vec<&'static IndicatorDef> = indicators::groups()
        .into_iter()
        .flat_map(|g| g.iter())
        .collect();
    all.sort_by_key(|d| d.name);
    all
});

/// All indicators, sorted by name.
pub fn registry() -> &'static [&'static IndicatorDef] {
    &REGISTRY
}

/// Find an indicator by canonical name (case-insensitive).
pub fn lookup(name: &str) -> Option<&'static IndicatorDef> {
    let n = name.trim().to_ascii_lowercase();
    registry()
        .binary_search_by(|d| d.name.cmp(n.as_str()))
        .ok()
        .map(|i| registry()[i])
}

/// Up to `limit` indicator names similar to `name` (for "did you mean").
/// Ranks by substring match, then edit distance.
pub fn suggest(name: &str, limit: usize) -> Vec<&'static str> {
    let n = name.trim().to_ascii_lowercase();
    if n.is_empty() {
        return vec![];
    }
    let max_dist = (n.len() / 3).max(1);
    let mut scored: Vec<(usize, &'static str)> = registry()
        .iter()
        .filter_map(|d| {
            if d.name.contains(n.as_str()) || (n.len() >= 4 && n.contains(d.name)) {
                return Some((0, d.name));
            }
            let dist = levenshtein(&n, d.name);
            (dist <= max_dist).then_some((dist, d.name))
        })
        .collect();
    scored.sort();
    scored.into_iter().take(limit).map(|(_, n)| n).collect()
}

fn levenshtein(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != *cb))
                .min(prev[j + 1] + 1)
                .min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

#[cfg(test)]
pub(crate) mod testdata {
    /// Deterministic synthetic OHLCV (trend + cycles + pseudo-noise), `n` bars.
    pub fn ohlcv(n: usize) -> [Vec<f64>; 5] {
        let mut seed = 0x2545F4914F6CDD1Du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5
        };
        let (mut o, mut h, mut l, mut c, mut v) = (vec![], vec![], vec![], vec![], vec![]);
        let mut prev = 100.0;
        for i in 0..n {
            let t = i as f64;
            let close =
                100.0 + 0.05 * t + 6.0 * (t * 0.11).sin() + 3.0 * (t * 0.37).cos() + rnd() * 2.0;
            let open = prev + rnd() * 0.8;
            let high = open.max(close) + rnd().abs() * 1.5 + 0.05;
            let low = open.min(close) - rnd().abs() * 1.5 - 0.05;
            o.push(open);
            h.push(high);
            l.push(low);
            c.push(close);
            v.push(1_000_000.0 + 400_000.0 * (t * 0.23).sin() + rnd() * 200_000.0);
            prev = close;
        }
        [o, h, l, c, v]
    }

    /// Inputs for a definition, mapped by input name.
    pub fn inputs_for<'a>(def: &crate::IndicatorDef, d: &'a [Vec<f64>; 5]) -> Vec<&'a [f64]> {
        def.inputs
            .iter()
            .map(|name| match *name {
                "open" => d[0].as_slice(),
                "high" => d[1].as_slice(),
                "low" => d[2].as_slice(),
                "volume" => d[4].as_slice(),
                "b" => d[0].as_slice(),
                _ => d[3].as_slice(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOWED_INPUTS: &[&str] = &["open", "high", "low", "close", "volume", "values", "a", "b"];

    #[test]
    fn definitions_are_well_formed() {
        let mut names = std::collections::HashSet::new();
        for d in registry() {
            assert!(
                names.insert(d.name.to_string()),
                "duplicate indicator {}",
                d.name
            );
            assert!(!d.inputs.is_empty(), "{} has no inputs", d.name);
            assert!(!d.outputs.is_empty(), "{} has no outputs", d.name);
            assert!(!d.description.is_empty(), "{} has no description", d.name);
            for i in d.inputs {
                assert!(ALLOWED_INPUTS.contains(i), "{}: bad input name {i}", d.name);
            }
            let ident = |s: &str| {
                s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            };
            assert!(ident(d.name), "{}", d.name);
            for o in d.outputs {
                assert!(ident(o), "{}: bad output name {o}", d.name);
            }
        }
        // generated per-output function names must not collide either
        for d in registry().iter().filter(|d| d.is_multi()) {
            for o in d.outputs {
                assert!(
                    names.insert(format!("{}_{o}", d.name)),
                    "{}_{o} collides",
                    d.name
                );
            }
        }
    }

    #[test]
    fn every_indicator_runs_on_synthetic_data() {
        let n = 400;
        let data = testdata::ohlcv(n);
        for d in registry() {
            let inputs = testdata::inputs_for(d, &data);
            let out = d.run(&inputs, &[]);
            assert_eq!(out.len(), d.outputs.len(), "{}: output count", d.name);
            for (series, name) in out.iter().zip(d.outputs) {
                assert_eq!(series.len(), n, "{}.{name}: length", d.name);
                assert!(
                    series.iter().any(|v| !v.is_nan()),
                    "{}.{name}: all NaN on 400 bars",
                    d.name
                );
                assert!(
                    series.iter().all(|v| !v.is_infinite()),
                    "{}.{name}: infinite",
                    d.name
                );
            }
        }
    }

    #[test]
    fn every_indicator_handles_short_and_gappy_input() {
        let mut data = testdata::ohlcv(60);
        for d in registry() {
            // too-short input must not panic
            let short: Vec<Vec<f64>> = data.iter().map(|s| s[..3].to_vec()).collect();
            let short: [Vec<f64>; 5] = short.try_into().unwrap();
            let out = d.run(&testdata::inputs_for(d, &short), &[]);
            assert!(out.iter().all(|s| s.len() == 3), "{}: short input", d.name);
            let out = d.run(
                &testdata::inputs_for(d, &[vec![], vec![], vec![], vec![], vec![]]),
                &[],
            );
            assert!(out.iter().all(|s| s.is_empty()), "{}: empty input", d.name);
        }
        // NaN gaps must not panic
        for s in data.iter_mut() {
            s[20] = f64::NAN;
            s[21] = f64::NAN;
        }
        for d in registry() {
            let out = d.run(&testdata::inputs_for(d, &data), &[]);
            assert!(out.iter().all(|s| s.len() == 60), "{}: gappy input", d.name);
        }
    }

    fn run1(name: &str, inputs: &[&[f64]], params: &[f64]) -> Vec<Vec<f64>> {
        lookup(name).unwrap().run(inputs, params)
    }

    #[test]
    fn bughunt_regressions() {
        // reflex on a linear ramp tends to 0 (it used to tend to +1: slope sign)
        let ramp: Vec<f64> = (0..400).map(|i| 100.0 + i as f64).collect();
        let r = &run1("reflex", &[&ramp], &[20.0])[0];
        assert!(r[399].abs() < 0.05, "reflex {}", r[399]);

        // hma(14): final WMA over floor(sqrt 14) = 3 bars -> first value at 13 + 2 = 15
        let x: Vec<f64> = (0..60)
            .map(|i| (i as f64 * 0.3).sin() * 10.0 + 50.0)
            .collect();
        let h = &run1("hma", &[&x], &[14.0])[0];
        assert!(h[14].is_nan() && !h[15].is_nan());

        // ultosc does not depend on the order of its periods
        let d = testdata::ohlcv(200);
        let (hh, ll, cc) = (&d[1][..], &d[2][..], &d[3][..]);
        let a = &run1("ultosc", &[hh, ll, cc], &[7.0, 14.0, 28.0])[0];
        let b = &run1("ultosc", &[hh, ll, cc], &[28.0, 14.0, 7.0])[0];
        assert!((a[150] - b[150]).abs() < 1e-12);

        // gaussian: a sine at the cutoff period passes at ~0.707 amplitude
        let p = 40.0;
        let sine: Vec<f64> = (0..4000)
            .map(|i| (2.0 * std::f64::consts::PI * i as f64 / p).sin())
            .collect();
        let g = &run1("gaussian", &[&sine], &[p])[0];
        let amp = g[3000..]
            .iter()
            .cloned()
            .fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((amp - 0.707).abs() < 0.03, "gaussian amplitude {amp}");

        // mfisignal agrees with mfi when there is no money flow at all
        let flat = vec![10.0; 40];
        let zero = vec![0.0; 40];
        let m = &run1("mfi", &[&flat, &flat, &flat, &zero], &[14.0])[0];
        let ms = &run1("mfisignal", &[&flat, &flat, &flat, &zero], &[14.0, 9.0])[0];
        assert!(m[30].is_nan() && ms[30].is_nan());

        // huge parameters are clamped, never abort
        let data50 = testdata::ohlcv(50);
        for name in [
            "alma", "fwma", "pwma", "sinwma", "median", "quantile", "aroon", "ichimoku",
        ] {
            let d = lookup(name).unwrap();
            let inputs = testdata::inputs_for(d, &data50);
            let params = vec![1e300; d.params.len()];
            let out = d.run(&inputs, &params);
            assert!(out.iter().all(|s| s.len() == 50), "{name}");
        }
    }

    #[test]
    fn lookup_and_suggest() {
        assert!(lookup("RSI").is_some());
        assert!(lookup("nope").is_none());
        assert!(suggest("rs", 5).contains(&"rsi"));
    }
}
