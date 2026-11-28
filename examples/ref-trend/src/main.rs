//! `ref-trend`: the reference strategy (`docs/design/README.md`, "Reference strategy").
//!
//! Long/flat trend following on one instrument:
//! - enter when EMA(`fast`) crosses above EMA(`slow`);
//! - exit when it crosses back below, or when the close falls `stop_atr` × ATR(`atr`) below the
//!   entry price.
//!
//! Parameters (with defaults): `fast` 20, `slow` 50, `atr` 14, `stop_atr` 3.0, `qty` 1.0 (units of
//! the base asset). It isn't expected to make money; it exercises the whole platform.

use fta_agent::core::{Bar, Qty, SCALE};
use fta_agent::ta::{Atr, Ema, Hlc, Indicator};
use fta_agent::{Ctx, Fill, Strategy};

struct RefTrend {
    fast: Ema,
    slow: Ema,
    atr: Atr,
    stop_atr: f64,
    qty: Qty,
    entry: Option<f64>,
    prev_spread: Option<f64>,
}

fn f(p: fta_agent::core::Price) -> f64 {
    p.raw() as f64 / SCALE as f64
}

impl RefTrend {
    fn new(ctx: &Ctx) -> Self {
        let qty = ctx.param_f64("qty", 1.0);
        Self {
            fast: Ema::new(ctx.param_usize("fast", 20)),
            slow: Ema::new(ctx.param_usize("slow", 50)),
            atr: Atr::new(ctx.param_usize("atr", 14)),
            stop_atr: ctx.param_f64("stop_atr", 3.0),
            qty: Qty::from_raw((qty * SCALE as f64).round() as i64),
            entry: None,
            prev_spread: None,
        }
    }
}

impl Strategy for RefTrend {
    fn on_bar(&mut self, ctx: &mut Ctx, bar: &Bar) {
        let close = f(bar.close);
        let fast = self.fast.update(close);
        let slow = self.slow.update(close);
        let atr = self.atr.update(Hlc {
            high: f(bar.high),
            low: f(bar.low),
            close,
        });
        let (Some(fast), Some(slow), Some(atr)) = (fast, slow, atr) else {
            return;
        };
        let spread = fast - slow;
        let crossed_up = self.prev_spread.is_some_and(|p| p <= 0.0) && spread > 0.0;
        let crossed_down = self.prev_spread.is_some_and(|p| p >= 0.0) && spread < 0.0;
        self.prev_spread = Some(spread);

        let long = ctx.position(&bar.instrument_id).is_positive();
        if !long && crossed_up {
            ctx.target(&bar.instrument_id, self.qty, "ema cross up");
        } else if long && crossed_down {
            ctx.target(&bar.instrument_id, Qty::ZERO, "ema cross down");
        } else if long && self.entry.is_some_and(|e| close < e - self.stop_atr * atr) {
            ctx.target(&bar.instrument_id, Qty::ZERO, "atr stop");
        }
    }

    fn on_fill(&mut self, ctx: &mut Ctx, fill: &Fill) {
        self.entry = ctx
            .position(&fill.instrument_id)
            .is_positive()
            .then(|| f(fill.price));
    }
}

fn main() -> anyhow::Result<()> {
    fta_agent::run("ref-trend", RefTrend::new)
}
