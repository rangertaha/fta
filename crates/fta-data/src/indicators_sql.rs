#![allow(missing_docs, clippy::unwrap_used)] // Ported; documented by the module docs and registry.
//! DataFusion window functions for every `fta-indicators` indicator (ported from massive-ta's
//! `sql` module). Every function evaluates the **causal** series (`fta_indicators::stream::causal`),
//! so a query over the lake can never use future bars, even for look-ahead indicators.
//!
//! Use over `md.bars`, one partition per instrument:
//! `rsi(close, 14) OVER (PARTITION BY instrument_id ORDER BY ts_event)`.
//!
//! - Single-output indicator `rsi` -> SQL `rsi(close, 14)`.
//! - Multi-output indicator `bbands` (upper, middle, lower) -> SQL
//!   `bbands_upper(...)`, `bbands_middle(...)`, `bbands_lower(...)`.
//! - Names that collide with DataFusion built-ins (`max`, `min`, `median`,
//!   `stddev`, ...) get a `ta_` prefix (`ta_max`) so normal SQL keeps working.
//! - Every function is also reachable as `ta_<name>`.
//!
//! Arguments: the series inputs (columns or expressions, any numeric type),
//! then optional numeric literal parameters (missing ones use defaults).
//! Use as window functions, one partition per instrument:
//! `rsi(close, 14) OVER (PARTITION BY ticker ORDER BY window_start)`.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};

use datafusion::arrow::array::{Array, ArrayRef, Float64Array};
use datafusion::arrow::compute::cast;
use datafusion::arrow::datatypes::{DataType, Field, FieldRef};
use datafusion::common::{Result, plan_err};
use datafusion::logical_expr::function::{PartitionEvaluatorArgs, WindowUDFFieldArgs};
use datafusion::logical_expr::{
    PartitionEvaluator, Signature, Volatility, WindowUDF, WindowUDFImpl,
};
use datafusion::prelude::SessionContext;

use fta_indicators::{IndicatorDef, registry};

/// One SQL function: an indicator and which of its outputs it returns.
#[derive(Debug, Clone, Copy)]
pub struct SqlFunction {
    pub def: &'static IndicatorDef,
    pub output: usize,
}

/// Lower-case names of every built-in DataFusion function (scalar, aggregate, window).
static BUILTINS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    let state = SessionContext::new().state();
    state
        .scalar_functions()
        .keys()
        .chain(state.aggregate_functions().keys())
        .chain(state.window_functions().keys())
        .map(|k| k.to_ascii_lowercase())
        .collect()
});

/// Prefix used for collision-free names and aliases.
pub const PREFIX: &str = "ta_";

impl SqlFunction {
    /// `name` or `name_output` before collision handling.
    fn base_name(&self) -> String {
        if self.def.is_multi() {
            format!("{}_{}", self.def.name, self.def.outputs[self.output])
        } else {
            self.def.name.to_string()
        }
    }

    /// SQL name: `name` / `name_output`, or `ta_...` if that collides with a built-in.
    pub fn sql_name(&self) -> String {
        let base = self.base_name();
        if BUILTINS.contains(&base) {
            format!("{PREFIX}{base}")
        } else {
            base
        }
    }

    /// Additional `ta_` alias (empty if the SQL name is already prefixed).
    pub fn alias(&self) -> Option<String> {
        let name = self.sql_name();
        (!name.starts_with(PREFIX)).then(|| format!("{PREFIX}{name}"))
    }

    /// e.g. `bbands_upper(values, period=5, nbdev_up=2, nbdev_dn=2)`
    pub fn signature(&self) -> String {
        let mut parts: Vec<String> = self.def.inputs.iter().map(|s| s.to_string()).collect();
        parts.extend(self.def.params.iter().map(|(n, d)| format!("{n}={d}")));
        format!("{}({})", self.sql_name(), parts.join(", "))
    }
}

/// Every SQL function (one per indicator output), sorted by SQL name.
pub fn functions() -> Vec<SqlFunction> {
    let mut v: Vec<SqlFunction> = registry()
        .iter()
        .flat_map(|d| (0..d.outputs.len()).map(move |o| SqlFunction { def: d, output: o }))
        .collect();
    v.sort_by_key(|f| f.sql_name());
    v
}

/// Find the SQL function for an indicator and optional output name.
pub fn function(name: &str, output: Option<&str>) -> Option<SqlFunction> {
    let def = fta_indicators::lookup(name)?;
    let output = match output {
        None if def.is_multi() => return None,
        None => 0,
        Some(o) => def.outputs.iter().position(|x| x.eq_ignore_ascii_case(o))?,
    };
    Some(SqlFunction { def, output })
}

/// Register every indicator output as a window function on `ctx`.
pub fn register_all(ctx: &SessionContext) {
    for f in functions() {
        ctx.register_udwf(WindowUDF::from(TaWindowUdf::new(f)));
    }
}

/// Generic DataFusion window UDF wrapping one indicator output.
#[derive(Debug)]
pub struct TaWindowUdf {
    func: SqlFunction,
    name: String,
    aliases: Vec<String>,
    signature: Signature,
}

impl TaWindowUdf {
    pub fn new(func: SqlFunction) -> Self {
        Self {
            name: func.sql_name(),
            aliases: func.alias().into_iter().collect(),
            func,
            signature: Signature::user_defined(Volatility::Immutable),
        }
    }
}

impl PartialEq for TaWindowUdf {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}
impl Eq for TaWindowUdf {}
impl Hash for TaWindowUdf {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl WindowUDFImpl for TaWindowUdf {
    fn name(&self) -> &str {
        &self.name
    }

    fn aliases(&self) -> &[String] {
        &self.aliases
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn coerce_types(&self, arg_types: &[DataType]) -> Result<Vec<DataType>> {
        let def = self.func.def;
        let min = def.inputs.len();
        let max = min + def.params.len();
        if arg_types.len() < min || arg_types.len() > max {
            return plan_err!(
                "{} expects {min}..={max} arguments: {}",
                self.name,
                self.func.signature()
            );
        }
        for t in arg_types {
            if !(t.is_numeric() || t.is_null()) {
                return plan_err!("{}: argument of type {t} is not numeric", self.name);
            }
        }
        Ok(vec![DataType::Float64; arg_types.len()])
    }

    fn partition_evaluator(
        &self,
        _args: PartitionEvaluatorArgs,
    ) -> Result<Box<dyn PartitionEvaluator>> {
        Ok(Box::new(TaEvaluator { func: self.func }))
    }

    fn field(&self, field_args: WindowUDFFieldArgs) -> Result<FieldRef> {
        Ok(Arc::new(Field::new(
            field_args.name(),
            DataType::Float64,
            true,
        )))
    }
}

#[derive(Debug)]
struct TaEvaluator {
    func: SqlFunction,
}

fn to_f64_vec(arr: &ArrayRef) -> Result<Vec<f64>> {
    let arr = cast(arr, &DataType::Float64)?;
    let arr = arr
        .as_any()
        .downcast_ref::<Float64Array>()
        .expect("cast to Float64");
    // NULL and ±inf (e.g. close / volume with volume = 0) are both "missing".
    Ok((0..arr.len())
        .map(|i| {
            if arr.is_null(i) {
                f64::NAN
            } else {
                arr.value(i)
            }
        })
        .map(|v| if v.is_finite() { v } else { f64::NAN })
        .collect())
}

impl PartitionEvaluator for TaEvaluator {
    fn evaluate_all(&mut self, values: &[ArrayRef], num_rows: usize) -> Result<ArrayRef> {
        let def = self.func.def;
        let n_in = def.inputs.len();
        let series: Vec<Vec<f64>> = values[..n_in]
            .iter()
            .map(to_f64_vec)
            .collect::<Result<_>>()?;
        // Parameters are literals: take the first row's value.
        let mut params = Vec::with_capacity(values.len() - n_in);
        for (k, arr) in values[n_in..].iter().enumerate() {
            let arr = cast(arr, &DataType::Float64)?;
            let arr = arr
                .as_any()
                .downcast_ref::<Float64Array>()
                .expect("Float64");
            let first = if arr.is_empty() || arr.is_null(0) {
                f64::NAN
            } else {
                arr.value(0)
            };
            // A parameter is one value per call; a column that varies within
            // the partition would otherwise silently use its first row.
            let varies = (1..arr.len()).any(|i| {
                let v = if arr.is_null(i) {
                    f64::NAN
                } else {
                    arr.value(i)
                };
                !(v == first || (v.is_nan() && first.is_nan()))
            });
            if varies {
                let name = def.params.get(k).map(|p| p.0).unwrap_or("?");
                return datafusion::common::exec_err!(
                    "{}: parameter `{name}` must be a constant, not a varying column",
                    def.name
                );
            }
            params.push(first);
        }
        let refs: Vec<&[f64]> = series.iter().map(|v| v.as_slice()).collect();
        let mut outs = fta_indicators::stream::causal(def, &refs, &params);
        let out = outs.swap_remove(self.func.output);
        debug_assert_eq!(out.len(), num_rows);
        let arr: Float64Array = out
            .into_iter()
            .map(|x| (!x.is_nan() && x.is_finite()).then_some(x))
            .collect();
        Ok(Arc::new(arr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use datafusion::arrow::array::{Int64Array, StringArray};
    use datafusion::arrow::datatypes::Schema;
    use datafusion::arrow::record_batch::RecordBatch;

    async fn ctx() -> Result<SessionContext> {
        let ctx = SessionContext::new();
        register_all(&ctx);
        let schema = Arc::new(Schema::new(vec![
            Field::new("ticker", DataType::Utf8, false),
            Field::new("ts", DataType::Int64, false),
            Field::new("close", DataType::Float64, false),
        ]));
        let n = 40;
        let mut t = vec![];
        let mut ts = vec![];
        let mut c = vec![];
        for (tk, base) in [("A", 10.0), ("B", 100.0)] {
            for k in 0..n {
                t.push(tk);
                ts.push(k as i64);
                c.push(base + (k as f64 * 0.4).sin() * base * 0.05 + k as f64 * 0.1);
            }
        }
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(StringArray::from(t)),
                Arc::new(Int64Array::from(ts)),
                Arc::new(Float64Array::from(c)),
            ],
        )?;
        ctx.register_batch("t", batch)?;
        Ok(ctx)
    }

    #[test]
    fn builtins_are_not_shadowed() {
        let names: Vec<String> = functions().iter().map(|f| f.sql_name()).collect();
        for b in ["max", "min", "median", "stddev"] {
            assert!(!names.contains(&b.to_string()), "{b} shadows a builtin");
        }
        assert!(names.contains(&"ta_max".to_string()));
        assert!(names.contains(&"rsi".to_string()));
    }

    #[tokio::test]
    async fn builtin_aggregates_still_work_and_aliases_resolve() -> Result<()> {
        let ctx = ctx().await?;
        let df = ctx
            .sql(
                "SELECT max(close) AS m, \
                 max(close) OVER (PARTITION BY ticker) AS mw, \
                 ta_rsi(close, 3) OVER (PARTITION BY ticker ORDER BY ts) AS r, \
                 ta_max(close, 3) OVER (PARTITION BY ticker ORDER BY ts) AS tm \
                 FROM t GROUP BY ticker, ts, close",
            )
            .await;
        // grouping + window mix is just to plan both kinds; must not error
        assert!(df.is_ok(), "{:?}", df.err());
        let agg = ctx.sql("SELECT max(close) FROM t").await?.collect().await?;
        assert_eq!(agg[0].num_rows(), 1);
        Ok(())
    }

    #[test]
    fn sql_names_are_unique() {
        let mut names: Vec<String> = functions().iter().map(|f| f.sql_name()).collect();
        let n = names.len();
        names.sort();
        names.dedup();
        assert_eq!(n, names.len());
    }

    #[tokio::test]
    async fn partitions_by_ticker() -> Result<()> {
        let ctx = ctx().await?;
        let df = ctx
            .sql(
                "SELECT ticker, ts, sma(close, 2) OVER (PARTITION BY ticker ORDER BY ts) AS s, \
                 close FROM t ORDER BY ticker, ts",
            )
            .await?;
        let b = &df.collect().await?[0];
        let s = b.column(2).as_any().downcast_ref::<Float64Array>().unwrap();
        let c = b.column(3).as_any().downcast_ref::<Float64Array>().unwrap();
        assert!(s.is_null(0));
        assert!((s.value(1) - (c.value(0) + c.value(1)) / 2.0).abs() < 1e-12);
        assert!(s.is_null(40), "first row of ticker B must restart warm-up");
        Ok(())
    }

    #[tokio::test]
    async fn every_function_plans_and_runs() -> Result<()> {
        let ctx = ctx().await?;
        for f in functions() {
            // feed `close` to every series input; defaults for params
            let args = vec!["close"; f.def.inputs.len()].join(", ");
            let sql = format!(
                "SELECT {}({args}) OVER (PARTITION BY ticker ORDER BY ts) FROM t",
                f.sql_name()
            );
            let r = ctx.sql(&sql).await;
            let r = match r {
                Ok(df) => df.collect().await,
                Err(e) => Err(e),
            };
            assert!(r.is_ok(), "{}: {:?}", f.sql_name(), r.err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn varying_parameter_column_is_an_error() -> Result<()> {
        let ctx = ctx().await?;
        let r = ctx
            .sql(
                "SELECT sma(close, CASE WHEN ts = 0 THEN 2 ELSE 5 END) \
                 OVER (PARTITION BY ticker ORDER BY ts) FROM t",
            )
            .await?
            .collect()
            .await;
        assert!(r.is_err());
        // division by zero -> inf input is treated as missing, not an error
        let sql = "SELECT sma(close / 0.0, 2) OVER (PARTITION BY ticker ORDER BY ts) FROM t";
        assert!(ctx.sql(sql).await?.collect().await.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn huge_period_does_not_abort() -> Result<()> {
        let ctx = ctx().await?;
        for f in [
            "alma",
            "pwma",
            "fwma",
            "sinwma",
            "ta_median",
            "quantile",
            "wma",
            "aroon_up",
        ] {
            let sql =
                format!("SELECT {f}(close, 1e15) OVER (PARTITION BY ticker ORDER BY ts) FROM t");
            if let Err(e) = ctx.sql(&sql).await {
                // a plan error (e.g. arity) is fine; aborting/panicking is not
                assert!(!e.to_string().is_empty());
                continue;
            }
            ctx.sql(&sql).await?.collect().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn bad_arity_is_a_plan_error() {
        let ctx = ctx().await.unwrap();
        assert!(
            ctx.sql("SELECT sma(close, 2, 3, 4) OVER () FROM t")
                .await
                .is_err()
        );
        assert!(ctx.sql("SELECT sma() OVER () FROM t").await.is_err());
    }
}
