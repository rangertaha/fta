//! `rsi-revert`: mean reversion on **server-side indicators** (Ta.Compute). The agent links only
//! the MIT SDK; RSI and Bollinger bands come from the host's full `fta-indicators` library, with
//! the same causal values as `fta data bars --ind` and SQL.
//!
//! Long when RSI is oversold and the close is below the lower band; flat when RSI recovers.
//! Parameters: `rsi` (period, 14), `entry` (30), `exit` (55), `qty` (1.0).

use fta_agent::core::{Bar, Qty, SCALE};
use fta_agent::{Ctx, Ind, Strategy};

struct RsiRevert {
    rsi: Option<Ind>,
    bands: Option<Ind>,
    entry: f64,
    exit: f64,
    qty: Qty,
}

impl Strategy for RsiRevert {
    fn on_start(&mut self, ctx: &mut Ctx) {
        let period = ctx.param_usize("rsi", 14);
        self.rsi = Some(ctx.indicator(&format!("rsi:{period}")));
        self.bands = Some(ctx.indicator("bbands:20:2:2"));
    }

    fn on_bar(&mut self, ctx: &mut Ctx, bar: &Bar) {
        let (Some(rsi), Some(bands)) = (self.rsi, self.bands) else {
            return;
        };
        let (Some(rsi), Some(lower)) = (ctx.value(rsi), ctx.output(bands, 2)) else {
            return; // warming up
        };
        let close = bar.close.raw() as f64 / SCALE as f64;
        let long = ctx.position(&bar.instrument_id).is_positive();
        if !long && rsi < self.entry && close < lower {
            ctx.target(
                &bar.instrument_id,
                self.qty,
                format!("rsi {rsi:.1} < {} and below the lower band", self.entry),
            );
        } else if long && rsi > self.exit {
            ctx.target(
                &bar.instrument_id,
                Qty::ZERO,
                format!("rsi {rsi:.1} > {}", self.exit),
            );
        }
    }
}

fn main() -> anyhow::Result<()> {
    fta_agent::run("rsi-revert", |ctx| RsiRevert {
        rsi: None,
        bands: None,
        entry: ctx.param_f64("entry", 30.0),
        exit: ctx.param_f64("exit", 55.0),
        qty: Qty::from_raw((ctx.param_f64("qty", 1.0) * SCALE as f64) as i64),
    })
}
