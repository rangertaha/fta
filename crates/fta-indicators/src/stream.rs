//! Running any indicator one bar at a time (live features, `Ta.Compute` subscriptions).
//!
//! [`Stream`] keeps the input history (up to `max_history` bars) and evaluates the batch function
//! over it. While the history fits, the streamed value at every step **equals** the batch value
//! at that index: the parity test below checks all 307 indicators, which also proves none of
//! them looks ahead. Past `max_history`, the oldest bars are dropped, so indicators with infinite
//! memory (EMA-style recursions) become warm-started approximations of the full-history value.
//!
//! Cost is O(history) per update: fine for live bars. Backtests and research use the batch form.

use crate::{IndicatorDef, lookup};

/// One indicator, fed one bar at a time.
#[derive(Clone, Debug)]
pub struct Stream {
    def: &'static IndicatorDef,
    params: Vec<f64>,
    history: Vec<Vec<f64>>,
    max_history: usize,
}

impl Stream {
    /// `name` with `params` (missing or NaN: defaults), keeping at most `max_history` bars.
    pub fn new(name: &str, params: &[f64], max_history: usize) -> Result<Self, String> {
        let def = lookup(name).ok_or_else(|| {
            let s = crate::suggest(name, 3);
            if s.is_empty() {
                format!("unknown indicator {name:?}")
            } else {
                format!("unknown indicator {name:?}; did you mean {}?", s.join(", "))
            }
        })?;
        if params.len() > def.params.len() {
            return Err(format!(
                "{} takes {} parameter(s): {}",
                def.name,
                def.params.len(),
                def.signature()
            ));
        }
        Ok(Self {
            def,
            params: params.to_vec(),
            history: vec![Vec::new(); def.inputs.len()],
            max_history: max_history.max(1),
        })
    }

    /// The definition.
    pub fn def(&self) -> &'static IndicatorDef {
        self.def
    }

    /// Feeds one bar: one value per input, in [`IndicatorDef::inputs`] order. Returns the latest
    /// value of each output (NaN while warming up).
    pub fn update(&mut self, inputs: &[f64]) -> Vec<f64> {
        assert_eq!(
            inputs.len(),
            self.history.len(),
            "{} expects inputs {:?}",
            self.def.name,
            self.def.inputs
        );
        for (h, v) in self.history.iter_mut().zip(inputs) {
            h.push(*v);
            // Amortized trimming: drop the oldest bars in chunks.
            if h.len() > self.max_history * 2 {
                h.drain(..h.len() - self.max_history);
            }
        }
        let len = self.history[0].len();
        let start = len.saturating_sub(self.max_history);
        let slices: Vec<&[f64]> = self.history.iter().map(|h| &h[start..]).collect();
        self.def
            .run(&slices, &self.params)
            .into_iter()
            .map(|s| s.last().copied().unwrap_or(f64::NAN))
            .collect()
    }

    /// Clears the history.
    pub fn reset(&mut self) {
        for h in &mut self.history {
            h.clear();
        }
    }
}

/// Indicators whose textbook batch form uses **future bars** (the value at bar `i` depends on bars
/// after `i`): Bill Williams fractals (confirmed two bars later), fractal chaos bands (built on
/// them) and Ichimoku's chikou span (the close shifted 26 bars back). Their batch output must
/// never feed a backtest or a feature; use [`causal`], which is what was knowable at each bar.
/// The parity test keeps this list exact.
pub const LOOKAHEAD: [&str; 3] = ["fcb", "fractal", "ichimoku"];

/// Whether `name`'s batch form looks ahead (see [`LOOKAHEAD`]).
pub fn looks_ahead(name: &str) -> bool {
    LOOKAHEAD.contains(&name)
}

/// History kept when computing [`causal`] series of look-ahead indicators (their dependence on
/// the past is short, so this is exact in practice and keeps the cost at O(n · window)).
pub const CAUSAL_WINDOW: usize = 512;

/// The indicator as it was knowable at each bar: the batch form for causal indicators (they are
/// equal, see the parity test), and the streamed form for [`LOOKAHEAD`] ones. Backtests, features
/// and SQL use this, so fta never leaks future bars.
pub fn causal(def: &'static IndicatorDef, inputs: &[&[f64]], params: &[f64]) -> Vec<Vec<f64>> {
    if !looks_ahead(def.name) {
        return def.run(inputs, params);
    }
    let n = inputs.first().map_or(0, |x| x.len());
    let mut out = vec![Vec::with_capacity(n); def.outputs.len()];
    let mut s = Stream {
        def,
        params: params.to_vec(),
        history: vec![Vec::new(); def.inputs.len()],
        max_history: CAUSAL_WINDOW,
    };
    for i in 0..n {
        let bar: Vec<f64> = inputs.iter().map(|x| x[i]).collect();
        for (o, v) in s.update(&bar).into_iter().enumerate() {
            out[o].push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{registry, testdata};

    fn same(a: f64, b: f64) -> bool {
        (a.is_nan() && b.is_nan())
            || a == b
            || (a - b).abs() <= 1e-9 * a.abs().max(b.abs()).max(1.0)
    }

    /// Streaming equals batch at every step for every causal indicator, and the look-ahead list
    /// is exactly the set that differs. A streamed NaN where batch has a value is allowed in the
    /// first three bars (minimum-length guards on tiny inputs: decycler, gaussian, ssf).
    #[test]
    fn streaming_equals_batch_except_declared_lookahead() {
        let n = 150;
        let data = testdata::ohlcv(n);
        let mut differ = Vec::new();
        let mut details = Vec::new();
        for d in registry() {
            let inputs = testdata::inputs_for(d, &data);
            let batch = d.run(&inputs, &[]);
            let mut s = Stream::new(d.name, &[], n).unwrap();
            'bars: for i in 0..n {
                let bar: Vec<f64> = inputs.iter().map(|x| x[i]).collect();
                for (o, (streamed, full)) in s.update(&bar).iter().zip(&batch).enumerate() {
                    let warmup = i < 3 && streamed.is_nan();
                    if !warmup && !same(*streamed, full[i]) {
                        differ.push(d.name);
                        details.push(format!(
                            "{}.{} at bar {i}: streamed {streamed}, batch {}",
                            d.name, d.outputs[o], full[i]
                        ));
                        break 'bars;
                    }
                }
            }
        }
        differ.sort_unstable();
        assert_eq!(
            differ,
            LOOKAHEAD,
            "look-ahead set changed:\n{}",
            details.join("\n")
        );
    }

    #[test]
    fn causal_series_never_use_future_bars() {
        let n = 120;
        let data = testdata::ohlcv(n);
        for name in LOOKAHEAD {
            let d = lookup(name).unwrap();
            let inputs = testdata::inputs_for(d, &data);
            let full = causal(d, &inputs, &[]);
            // The causal value at bar i is the same whether or not later bars exist.
            let cut = 80;
            let prefix: Vec<&[f64]> = inputs.iter().map(|x| &x[..cut]).collect();
            let early = causal(d, &prefix, &[]);
            for (o, (a, b)) in full.iter().zip(&early).enumerate() {
                for i in 0..cut {
                    assert!(
                        same(a[i], b[i]),
                        "{name}.{} at {i}: {} vs {}",
                        d.outputs[o],
                        a[i],
                        b[i]
                    );
                }
            }
        }
        // Causal indicators return the batch form unchanged.
        let rsi = lookup("rsi").unwrap();
        let inputs = testdata::inputs_for(rsi, &data);
        assert_eq!(causal(rsi, &inputs, &[])[0].len(), n);
    }

    #[test]
    fn unknown_names_and_too_many_params() {
        assert!(
            Stream::new("rsii", &[], 10)
                .unwrap_err()
                .contains("did you mean")
        );
        assert!(Stream::new("rsi", &[14.0, 1.0, 2.0, 3.0, 4.0], 10).is_err());
        let mut s = Stream::new("sma", &[3.0], 10).unwrap();
        let v: Vec<f64> = [1.0, 2.0, 3.0, 4.0]
            .iter()
            .map(|x| s.update(&[*x])[0])
            .collect();
        assert!(v[0].is_nan() && v[1].is_nan());
        assert_eq!(&v[2..], &[2.0, 3.0]);
    }

    #[test]
    fn history_is_bounded() {
        let mut s = Stream::new("sma", &[2.0], 5).unwrap();
        for i in 0..1000 {
            s.update(&[f64::from(i)]);
        }
        assert!(s.history[0].len() <= 10);
        assert_eq!(s.update(&[1000.0])[0], 999.5);
    }
}
