//! Deterministic synthetic markets, so the inner loop works with no provider, keys or network
//! (`docs/design/README.md` north star: time to first backtest < 5 min; §4.2 dev dataset).
//!
//! A seeded geometric Brownian motion with slow regime switches (trending and ranging phases),
//! producing OHLCV bars. The same `(seed, bars, …)` always yields identical bars.

use fta_core::{Bar, DurationNs, InstrumentId, Nanos, Price, Qty, SCALE};

/// Parameters of a synthetic series.
#[derive(Clone, Debug)]
pub struct SynthSpec {
    /// Instrument the bars are labelled with.
    pub instrument_id: InstrumentId,
    /// RNG seed.
    pub seed: u64,
    /// Number of bars.
    pub bars: usize,
    /// Bar length.
    pub interval: DurationNs,
    /// Time of the first bar's open.
    pub start: Nanos,
    /// First price.
    pub start_price: f64,
    /// Volatility per bar (standard deviation of log returns).
    pub vol: f64,
}

impl SynthSpec {
    /// The bundled **dev dataset**: two years of hourly BTC-USD-like bars on `COINBASE`,
    /// starting 2024-01-01, seed 42. Used by `fta test` when no dataset is given.
    pub fn dev() -> Self {
        Self {
            instrument_id: "BTC-USD.COINBASE"
                .parse()
                .unwrap_or_else(|_| unreachable!("valid id")),
            seed: 42,
            bars: 2 * 365 * 24,
            interval: DurationNs::from_secs(3600),
            start: Nanos::from_secs(1_704_067_200).unwrap_or(Nanos::EPOCH),
            start_price: 42_000.0,
            vol: 0.006,
        }
    }
}

/// xorshift64*: small, fast, and deterministic across platforms.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in (0, 1).
    fn unit(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    /// Standard normal (Box-Muller).
    fn normal(&mut self) -> f64 {
        let (u, v) = (self.unit(), self.unit());
        (-2.0 * u.ln()).sqrt() * (2.0 * std::f64::consts::PI * v).cos()
    }
}

fn price(x: f64) -> Price {
    // Round to cents: realistic tick size, and exact in fixed point.
    Price::from_raw(((x * 100.0).round() as i64) * (SCALE / 100))
}

/// Generates the bars described by `spec`.
pub fn bars(spec: &SynthSpec) -> Vec<Bar> {
    let mut rng = Rng(spec.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut p = spec.start_price;
    let mut drift = 0.0;
    let mut out = Vec::with_capacity(spec.bars);
    for i in 0..spec.bars {
        // Regime: every ~500 bars, pick a new drift (up-trend, down-trend or flat).
        if i % 500 == 0 {
            drift = match rng.next_u64() % 3 {
                0 => spec.vol * 0.08,
                1 => -spec.vol * 0.08,
                _ => 0.0,
            };
        }
        let open = p;
        let mut hi = open;
        let mut lo = open;
        // Four sub-steps per bar to form a high and low.
        for _ in 0..4 {
            p *= (drift / 4.0 + spec.vol / 2.0 * rng.normal()).exp();
            hi = hi.max(p);
            lo = lo.min(p);
        }
        let vol_units = 50.0 + 50.0 * rng.unit();
        let ts = spec
            .start
            .checked_add(DurationNs::from_nanos(
                spec.interval.as_nanos().saturating_mul(i as i64),
            ))
            .unwrap_or(Nanos::MAX);
        out.push(Bar {
            instrument_id: spec.instrument_id.clone(),
            ts_event: ts,
            interval: spec.interval,
            open: price(open),
            high: price(hi),
            low: price(lo),
            close: price(p),
            volume: Qty::from_raw((vol_units * SCALE as f64) as i64),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_well_formed() {
        let spec = SynthSpec {
            bars: 2_000,
            ..SynthSpec::dev()
        };
        let a = bars(&spec);
        assert_eq!(a, bars(&spec), "same seed, same bars");
        let other = bars(&SynthSpec {
            seed: 7,
            ..spec.clone()
        });
        assert_ne!(a, other);
        for (i, b) in a.iter().enumerate() {
            assert!(
                b.low <= b.open.min(b.close) && b.high >= b.open.max(b.close),
                "bar {i}: {b:?}"
            );
            assert!(b.low.is_positive());
            if i > 0 {
                assert_eq!(
                    b.ts_event.raw() - a[i - 1].ts_event.raw(),
                    3_600_000_000_000
                );
            }
        }
        assert_eq!(SynthSpec::dev().bars, 17_520);
    }
}
