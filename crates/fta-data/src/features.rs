//! Indicator columns over bars: `rsi:14`, `bbands:20:2:2`, `macd` (`fta data bars --ind …`,
//! MCP `data_read`). Values are the **causal** series (`fta_indicators::stream::causal`): what was
//! knowable at each bar, so they are safe to use as backtest features.

use anyhow::{Context, Result, bail};
use fta_core::Bar;
use fta_indicators::IndicatorDef;

/// A parsed indicator spec.
#[derive(Clone, Debug)]
pub struct Spec {
    /// The indicator.
    pub def: &'static IndicatorDef,
    /// Parameters given (the rest use defaults).
    pub params: Vec<f64>,
}

impl Spec {
    /// Parses `name[:p1[:p2…]]`.
    pub fn parse(s: &str) -> Result<Self> {
        let mut parts = s.trim().split(':');
        let name = parts.next().unwrap_or_default();
        let def = fta_indicators::lookup(name).with_context(|| {
            let sug = fta_indicators::suggest(name, 3);
            if sug.is_empty() {
                format!("unknown indicator {name:?} (fta data indicators lists them)")
            } else {
                format!(
                    "unknown indicator {name:?}; did you mean {}?",
                    sug.join(", ")
                )
            }
        })?;
        let params = parts
            .map(|p| {
                p.trim()
                    .parse::<f64>()
                    .with_context(|| format!("{name}: parameter {p:?} is not a number"))
            })
            .collect::<Result<Vec<_>>>()?;
        if params.len() > def.params.len() {
            bail!(
                "{} takes at most {} parameter(s): {}",
                def.name,
                def.params.len(),
                def.signature()
            );
        }
        Ok(Self { def, params })
    }

    /// Column labels, one per output: `rsi(14)`, `bbands.upper(20,2,2)`, `macd.signal(12,26,9)`.
    pub fn labels(&self) -> Vec<String> {
        let effective: Vec<String> = self
            .def
            .params
            .iter()
            .enumerate()
            .map(|(i, (_, d))| fmt_num(self.params.get(i).copied().unwrap_or(*d)))
            .collect();
        let args = if effective.is_empty() {
            String::new()
        } else {
            format!("({})", effective.join(","))
        };
        if self.def.is_multi() {
            self.def
                .outputs
                .iter()
                .map(|o| format!("{}.{o}{args}", self.def.name))
                .collect()
        } else {
            vec![format!("{}{args}", self.def.name)]
        }
    }

    /// Computes the indicator over `bars` (oldest first): one series per output, NaN while
    /// warming up.
    pub fn compute(&self, bars: &[Bar]) -> Vec<Vec<f64>> {
        let f = |v: i64| v as f64 / 1e9;
        let col = |name: &str| -> Vec<f64> {
            bars.iter()
                .map(|b| match name {
                    "open" => f(b.open.raw()),
                    "high" => f(b.high.raw()),
                    "low" => f(b.low.raw()),
                    "volume" => f(b.volume.raw()),
                    // `close`, `values`, `a`, `b`: the close series.
                    _ => f(b.close.raw()),
                })
                .collect()
        };
        let series: Vec<Vec<f64>> = self.def.inputs.iter().map(|i| col(i)).collect();
        let refs: Vec<&[f64]> = series.iter().map(Vec::as_slice).collect();
        fta_indicators::stream::causal(self.def, &refs, &self.params)
    }
}

fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Computes every spec over `bars`: `(labels, columns)`, columns aligned with `bars`.
pub fn compute_all(specs: &[Spec], bars: &[Bar]) -> (Vec<String>, Vec<Vec<f64>>) {
    let mut labels = Vec::new();
    let mut cols = Vec::new();
    for s in specs {
        labels.extend(s.labels());
        cols.extend(s.compute(bars));
    }
    (labels, cols)
}

fn input(b: &Bar, name: &str) -> f64 {
    let f = |v: i64| v as f64 / 1e9;
    match name {
        "open" => f(b.open.raw()),
        "high" => f(b.high.raw()),
        "low" => f(b.low.raw()),
        "volume" => f(b.volume.raw()),
        _ => f(b.close.raw()),
    }
}

/// Indicator columns computed one bar at a time (live deployments). While the history fits in
/// `max_history`, values equal [`compute_all`]'s for every causal indicator (the parity test in
/// `fta-indicators`); look-ahead indicators stream their causal form either way.
pub struct Live {
    streams: Vec<(fta_indicators::stream::Stream, &'static [&'static str])>,
}

impl Live {
    /// Streams for `specs`.
    pub fn new(specs: &[Spec], max_history: usize) -> Result<Self> {
        let streams = specs
            .iter()
            .map(|s| {
                Ok((
                    fta_indicators::stream::Stream::new(s.def.name, &s.params, max_history)
                        .map_err(anyhow::Error::msg)?,
                    s.def.inputs,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { streams })
    }

    /// Feeds one bar: every column's value at it (NaN while warming up).
    pub fn update(&mut self, bar: &Bar) -> Vec<f64> {
        let mut out = Vec::new();
        for (stream, inputs) in &mut self.streams {
            let x: Vec<f64> = inputs.iter().map(|i| input(bar, i)).collect();
            out.extend(stream.update(&x));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fta_core::{DurationNs, Nanos, Price, Qty};

    fn bars(n: usize) -> Vec<Bar> {
        (0..n)
            .map(|i| {
                let c = 100.0 + (i as f64 * 0.3).sin() * 5.0;
                let p = |x: f64| Price::from_raw((x * 1e9) as i64);
                Bar {
                    instrument_id: "AAPL.US".parse().unwrap(),
                    ts_event: Nanos::from_raw(i as i64 * 86_400_000_000_000),
                    interval: DurationNs::from_secs(86_400),
                    open: p(c - 0.5),
                    high: p(c + 1.0),
                    low: p(c - 1.0),
                    close: p(c),
                    volume: Qty::from_raw(1_000_000_000_000),
                }
            })
            .collect()
    }

    #[test]
    fn specs_labels_and_values() {
        let s = Spec::parse("sma:3").unwrap();
        assert_eq!(s.labels(), ["sma(3)"]);
        let b = bars(5);
        let v = &s.compute(&b)[0];
        assert!(v[0].is_nan() && v[1].is_nan());
        let c: Vec<f64> = b.iter().map(|x| x.close.raw() as f64 / 1e9).collect();
        assert!((v[2] - (c[0] + c[1] + c[2]) / 3.0).abs() < 1e-9);

        let bb = Spec::parse("bbands:20").unwrap();
        assert_eq!(bb.labels().len(), bb.def.outputs.len());
        assert!(
            bb.labels()[0].starts_with("bbands.") && bb.labels()[0].contains("(20,"),
            "{:?}",
            bb.labels()
        );

        let (labels, cols) = compute_all(
            &[Spec::parse("rsi:14").unwrap(), Spec::parse("macd").unwrap()],
            &bars(60),
        );
        assert_eq!(labels.len(), cols.len());
        assert!(cols.iter().all(|c| c.len() == 60));

        assert!(
            Spec::parse("rsii")
                .unwrap_err()
                .to_string()
                .contains("did you mean")
        );
        assert!(Spec::parse("sma:x").is_err());
        assert!(Spec::parse("sma:1:2:3:4:5").is_err());
    }
}
