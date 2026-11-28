//! Indicator definitions and the `ind!` registration macro.

/// Computes an indicator for one instrument.
/// `inputs` are the series arguments (equal length, time-ordered); `params`
/// are the numeric parameters with defaults already applied. Returns one
/// series per entry in [`IndicatorDef::outputs`], each of the input length.
pub type ComputeFn = fn(inputs: &[&[f64]], params: &[f64]) -> Vec<Vec<f64>>;

/// Static description of one indicator.
#[derive(Debug)]
pub struct IndicatorDef {
    /// Canonical (tamcp / TA-Lib style) lower-case name, e.g. `rsi`.
    pub name: &'static str,
    /// overlap, momentum, candlestick, volume, volatility, statistic, operator, price, trend, cycle.
    pub group: &'static str,
    pub description: &'static str,
    /// Series arguments in order: `open`, `high`, `low`, `close`, `volume`,
    /// `values` (any series, usually close), or `a` / `b` (two generic series).
    pub inputs: &'static [&'static str],
    /// Numeric parameters in order with defaults, e.g. `[("period", 14.0)]`.
    pub params: &'static [(&'static str, f64)],
    /// Output names. Single-output indicators use `["value"]`.
    pub outputs: &'static [&'static str],
    pub compute: ComputeFn,
}

impl IndicatorDef {
    pub fn is_multi(&self) -> bool {
        self.outputs.len() > 1
    }

    /// Human-readable signature, e.g. `rsi(values, period=14)`.
    pub fn signature(&self) -> String {
        let mut parts: Vec<String> = self.inputs.iter().map(|s| s.to_string()).collect();
        parts.extend(self.params.iter().map(|(n, d)| format!("{n}={d}")));
        format!("{}({})", self.name, parts.join(", "))
    }

    /// Run with default parameters overridden by `params` (missing = default).
    pub fn run(&self, inputs: &[&[f64]], params: &[f64]) -> Vec<Vec<f64>> {
        let mut p: Vec<f64> = self.params.iter().map(|(_, d)| *d).collect();
        let max = crate::core::MAX_PERIOD as f64;
        for (slot, v) in p.iter_mut().zip(params) {
            if !v.is_nan() {
                // Bound every parameter (some indicators cast params to
                // integers directly): no input can trigger huge allocations
                // or integer overflow.
                *slot = v.clamp(-max, max);
            }
        }
        (self.compute)(inputs, &p)
    }
}

/// Define an [`IndicatorDef`] from a function of the same name.
///
/// ```ignore
/// // single output: fn rsi(i: &[&[f64]], p: &[f64]) -> Vec<f64>
/// ind!(rsi, "momentum", "Relative Strength Index", [values], [(period, 14)]),
/// // multiple outputs: fn macd(i: &[&[f64]], p: &[f64]) -> Vec<Vec<f64>>
/// ind!(macd, "momentum", "MACD", [values],
///      [(fast_period, 12), (slow_period, 26), (signal_period, 9)]
///      => [macd, signal, histogram]),
/// ```
#[macro_export]
macro_rules! ind {
    ($name:ident, $group:literal, $desc:literal, [$($in:ident),*], [$(($p:ident, $d:expr)),*]) => {
        $crate::IndicatorDef {
            name: stringify!($name),
            group: $group,
            description: $desc,
            inputs: &[$(stringify!($in)),*],
            params: &[$((stringify!($p), $d as f64)),*],
            outputs: &["value"],
            compute: |i, p| vec![$name(i, p)],
        }
    };
    ($name:ident, $group:literal, $desc:literal, [$($in:ident),*], [$(($p:ident, $d:expr)),*] => [$($out:ident),+]) => {
        $crate::IndicatorDef {
            name: stringify!($name),
            group: $group,
            description: $desc,
            inputs: &[$(stringify!($in)),*],
            params: &[$((stringify!($p), $d as f64)),*],
            outputs: &[$(stringify!($out)),+],
            compute: $name,
        }
    };
}
