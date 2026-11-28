//! The minimal backtest engine of the walking skeleton (M2a): a simulated exchange, a portfolio
//! and the run metrics (`docs/design/04-trading.md` §5, `10-research-lifecycle.md` §13.2).
//!
//! Rules (no look-ahead, invariant 6):
//! - An agent decides after bar *t* closes; its intents are queued.
//! - Queued intents fill at the **open of bar t+1**, adjusted for slippage, minus fees.
//! - The portfolio is marked to market at every close.
//!
//! Pure and deterministic: the same bars and intents always give the same fills and metrics.
//! Order-path quantities are fixed-point; metrics (analytics) are `f64`.

use fta_core::{Bar, InstrumentId, Nanos, Price, Qty, SCALE};
use std::collections::BTreeMap;

/// Simulation settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimConfig {
    /// Starting cash, in quote currency (fixed-point).
    pub initial_cash: i64,
    /// Fee per fill, in basis points of notional.
    pub fee_bps: u32,
    /// Slippage per fill, in basis points of price (against the trader).
    pub slippage_bps: u32,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            initial_cash: 100_000 * SCALE,
            fee_bps: 10,
            slippage_bps: 5,
        }
    }
}

/// A queued intent: move to `target` position in an instrument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The intent's sequence number.
    pub seq: u64,
    /// Target signed position.
    pub qty: Qty,
    /// Why (for the decision log).
    pub reason: String,
}

/// A simulated fill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimFill {
    /// Instrument.
    pub instrument_id: InstrumentId,
    /// The intent that caused it.
    pub intent_seq: u64,
    /// +1 buy, -1 sell.
    pub side: i32,
    /// Absolute quantity.
    pub qty: Qty,
    /// Fill price (after slippage).
    pub price: Price,
    /// Fee paid (quote currency, fixed-point).
    pub fee: i64,
    /// Fill time (the bar's open).
    pub ts: Nanos,
}

/// The simulated exchange plus portfolio for one run.
#[derive(Debug)]
pub struct Backtest {
    cfg: SimConfig,
    cash: i128,
    positions: BTreeMap<InstrumentId, Qty>,
    pending: BTreeMap<InstrumentId, Target>,
    last_close: BTreeMap<InstrumentId, Price>,
    equity: Vec<(Nanos, f64)>,
    fills: Vec<SimFill>,
    bars: u64,
    bars_exposed: u64,
    fees: i128,
}

fn notional(price: Price, qty: Qty) -> i128 {
    i128::from(price.raw()) * i128::from(qty.raw()) / i128::from(SCALE)
}

impl Backtest {
    /// A new run.
    pub fn new(cfg: SimConfig) -> Self {
        Self {
            cfg,
            cash: i128::from(cfg.initial_cash),
            positions: BTreeMap::new(),
            pending: BTreeMap::new(),
            last_close: BTreeMap::new(),
            equity: Vec::new(),
            fills: Vec::new(),
            bars: 0,
            bars_exposed: 0,
            fees: 0,
        }
    }

    /// Current position.
    pub fn position(&self, id: &InstrumentId) -> Qty {
        self.positions.get(id).copied().unwrap_or(Qty::ZERO)
    }

    /// Queues an intent to fill at the next bar's open (a later intent replaces an earlier one).
    pub fn submit(&mut self, id: InstrumentId, target: Target) {
        self.pending.insert(id, target);
    }

    /// Bar opens: fills the queued intent for its instrument at the open.
    pub fn on_open(&mut self, bar: &Bar) -> Option<SimFill> {
        let target = self.pending.remove(&bar.instrument_id)?;
        let current = self.position(&bar.instrument_id);
        let delta = target.qty.raw().checked_sub(current.raw())?;
        if delta == 0 {
            return None;
        }
        let side: i32 = if delta > 0 { 1 } else { -1 };
        let qty = Qty::from_raw(delta.checked_abs()?);
        let slip = i128::from(bar.open.raw()) * i128::from(self.cfg.slippage_bps) / 10_000;
        let price = Price::from_raw(
            i64::try_from(i128::from(bar.open.raw()) + i128::from(side) * slip).ok()?,
        );
        let gross = notional(price, qty);
        let fee = gross * i128::from(self.cfg.fee_bps) / 10_000;
        self.cash -= i128::from(side) * gross + fee;
        self.fees += fee;
        self.positions.insert(bar.instrument_id.clone(), target.qty);
        let fill = SimFill {
            instrument_id: bar.instrument_id.clone(),
            intent_seq: target.seq,
            side,
            qty,
            price,
            fee: i64::try_from(fee).unwrap_or(i64::MAX),
            ts: bar.ts_event,
        };
        self.fills.push(fill.clone());
        Some(fill)
    }

    /// Bar closes: marks the portfolio to market.
    pub fn on_close(&mut self, bar: &Bar) {
        self.last_close.insert(bar.instrument_id.clone(), bar.close);
        self.bars += 1;
        if self.positions.values().any(|q| !q.is_zero()) {
            self.bars_exposed += 1;
        }
        self.equity.push((bar.close_time(), self.equity_value()));
    }

    /// Cash plus positions at their last close.
    pub fn equity_value(&self) -> f64 {
        let mut e = self.cash;
        for (id, q) in &self.positions {
            if let Some(p) = self.last_close.get(id) {
                e += notional(*p, *q);
            }
        }
        e as f64 / SCALE as f64
    }

    /// Every fill so far.
    pub fn fills(&self) -> &[SimFill] {
        &self.fills
    }

    /// The equity curve: (time, equity) at every close.
    pub fn equity_curve(&self) -> &[(Nanos, f64)] {
        &self.equity
    }

    /// Run metrics. `periods_per_year` annualizes Sharpe (e.g. 8760 for hourly bars).
    pub fn report(&self, periods_per_year: f64) -> Metrics {
        let initial = self.cfg.initial_cash as f64 / SCALE as f64;
        let final_equity = self.equity.last().map_or(initial, |e| e.1);
        let mut peak = initial;
        let mut max_dd: f64 = 0.0;
        let mut rets = Vec::with_capacity(self.equity.len());
        let mut prev = initial;
        for &(_, e) in &self.equity {
            peak = peak.max(e);
            if peak > 0.0 {
                max_dd = max_dd.max((peak - e) / peak);
            }
            if prev > 0.0 {
                rets.push(e / prev - 1.0);
            }
            prev = e;
        }
        let n = rets.len() as f64;
        let mean = if n > 0.0 {
            rets.iter().sum::<f64>() / n
        } else {
            0.0
        };
        let var = if n > 1.0 {
            rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0)
        } else {
            0.0
        };
        let sharpe = if var > 0.0 {
            mean / var.sqrt() * periods_per_year.sqrt()
        } else {
            0.0
        };
        Metrics {
            bars: self.bars,
            fills: self.fills.len() as u64,
            initial_equity: initial,
            final_equity,
            total_return: if initial > 0.0 {
                final_equity / initial - 1.0
            } else {
                0.0
            },
            max_drawdown: max_dd,
            sharpe,
            exposure: if self.bars > 0 {
                self.bars_exposed as f64 / self.bars as f64
            } else {
                0.0
            },
            fees: self.fees as f64 / SCALE as f64,
        }
    }
}

/// Summary metrics of a run.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Metrics {
    /// Bars replayed.
    pub bars: u64,
    /// Fills.
    pub fills: u64,
    /// Starting equity.
    pub initial_equity: f64,
    /// Ending equity.
    pub final_equity: f64,
    /// `final / initial - 1`.
    pub total_return: f64,
    /// Largest peak-to-trough decline, as a fraction.
    pub max_drawdown: f64,
    /// Annualized Sharpe ratio of per-bar returns (risk-free rate 0).
    pub sharpe: f64,
    /// Fraction of bars with an open position.
    pub exposure: f64,
    /// Total fees paid.
    pub fees: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use fta_core::DurationNs;

    fn bar(i: i64, open: i64, close: i64) -> Bar {
        Bar {
            instrument_id: "BTC-USD.COINBASE".parse().unwrap(),
            ts_event: Nanos::from_secs(i * 3600).unwrap(),
            interval: DurationNs::from_secs(3600),
            open: Price::from_int(open).unwrap(),
            high: Price::from_int(open.max(close) + 1).unwrap(),
            low: Price::from_int(open.min(close) - 1).unwrap(),
            close: Price::from_int(close).unwrap(),
            volume: Qty::ONE,
        }
    }

    #[test]
    fn fills_at_next_open_with_costs() {
        let id: InstrumentId = "BTC-USD.COINBASE".parse().unwrap();
        let cfg = SimConfig {
            initial_cash: 10_000 * SCALE,
            fee_bps: 10,
            slippage_bps: 0,
        };
        let mut bt = Backtest::new(cfg);
        let b0 = bar(0, 100, 100);
        assert!(bt.on_open(&b0).is_none());
        bt.on_close(&b0);
        // Decided at b0's close: buy 10.
        bt.submit(
            id.clone(),
            Target {
                seq: 1,
                qty: Qty::from_int(10).unwrap(),
                reason: "enter".into(),
            },
        );
        let b1 = bar(1, 110, 120);
        let f = bt.on_open(&b1).unwrap();
        assert_eq!(
            (f.side, f.price, f.intent_seq),
            (1, Price::from_int(110).unwrap(), 1),
            "fills at the NEXT open"
        );
        assert_eq!(f.fee, 1_100_000_000, "10 bps of 1100");
        bt.on_close(&b1);
        // Equity: 10000 - 1100 - 1.1 fee + 10 * 120 = 10098.9
        assert!((bt.equity_value() - 10_098.9).abs() < 1e-9);
        bt.submit(
            id.clone(),
            Target {
                seq: 2,
                qty: Qty::ZERO,
                reason: "exit".into(),
            },
        );
        let b2 = bar(2, 130, 130);
        let f = bt.on_open(&b2).unwrap();
        assert_eq!((f.side, f.qty), (-1, Qty::from_int(10).unwrap()));
        bt.on_close(&b2);
        let m = bt.report(8760.0);
        assert_eq!((m.bars, m.fills), (3, 2));
        // 10000 - 1100 - 1.1 + 1300 - 1.3 = 10197.6
        assert!((m.final_equity - 10_197.6).abs() < 1e-9, "{m:?}");
        assert!((m.fees - 2.4).abs() < 1e-9);
        assert!((m.exposure - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn slippage_is_against_the_trader_and_same_target_is_a_no_op() {
        let id: InstrumentId = "BTC-USD.COINBASE".parse().unwrap();
        let mut bt = Backtest::new(SimConfig {
            initial_cash: 10_000 * SCALE,
            fee_bps: 0,
            slippage_bps: 100,
        });
        bt.submit(
            id.clone(),
            Target {
                seq: 1,
                qty: Qty::ONE,
                reason: String::new(),
            },
        );
        assert_eq!(
            bt.on_open(&bar(0, 100, 100)).unwrap().price,
            Price::from_int(101).unwrap()
        );
        bt.submit(
            id.clone(),
            Target {
                seq: 2,
                qty: Qty::ONE,
                reason: String::new(),
            },
        );
        assert!(bt.on_open(&bar(1, 100, 100)).is_none(), "already at target");
        bt.submit(
            id.clone(),
            Target {
                seq: 3,
                qty: Qty::ZERO,
                reason: String::new(),
            },
        );
        assert_eq!(
            bt.on_open(&bar(2, 100, 100)).unwrap().price,
            Price::from_int(99).unwrap()
        );
    }

    #[test]
    fn drawdown_and_sharpe() {
        let id: InstrumentId = "BTC-USD.COINBASE".parse().unwrap();
        let mut bt = Backtest::new(SimConfig {
            initial_cash: 1_000 * SCALE,
            fee_bps: 0,
            slippage_bps: 0,
        });
        bt.submit(
            id.clone(),
            Target {
                seq: 1,
                qty: Qty::from_int(10).unwrap(),
                reason: String::new(),
            },
        );
        for (i, (o, c)) in [(100, 100), (100, 110), (110, 88), (88, 99)]
            .iter()
            .enumerate()
        {
            let b = bar(i as i64, *o, *c);
            bt.on_open(&b);
            bt.on_close(&b);
        }
        let m = bt.report(8760.0);
        // Equity: 1000, 1100, 880, 990 -> max drawdown 20% from 1100 to 880.
        assert!((m.max_drawdown - 0.2).abs() < 1e-9, "{m:?}");
        assert!(m.sharpe.is_finite());
    }
}
