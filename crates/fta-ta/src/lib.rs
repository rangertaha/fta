//! Technical-analysis indicators (layer L1, MIT): `docs/design/03-data.md` §4.
//!
//! Every indicator has an **incremental** form (used by live agents) and a **batch** form (used by
//! the lab and backtests). Tests prove they produce identical values, so features computed for
//! research match what a live agent sees. MIT-licensed because agents link it (ADR-0002).
//!
//! Indicators compute in `f64`: they are analytics, not order-path arithmetic, which stays
//! fixed-point.

/// An incremental indicator: feed one observation at a time.
pub trait Indicator {
    /// The observation type (e.g. a close price, or a bar).
    type Input;
    /// The output type.
    type Output;

    /// Feeds one observation; returns the current value once the indicator is warmed up.
    fn update(&mut self, input: Self::Input) -> Option<Self::Output>;

    /// Number of observations needed before `update` returns a value.
    fn warmup(&self) -> usize;

    /// Clears all state.
    fn reset(&mut self);
}

/// Runs an indicator over a whole series (the batch form).
pub fn batch<I: Indicator>(
    mut ind: I,
    inputs: impl IntoIterator<Item = I::Input>,
) -> Vec<Option<I::Output>> {
    inputs.into_iter().map(|x| ind.update(x)).collect()
}

/// Simple moving average over `n` values.
#[derive(Clone, Debug)]
pub struct Sma {
    n: usize,
    window: std::collections::VecDeque<f64>,
    sum: f64,
}

impl Sma {
    /// An SMA over `n >= 1` values.
    pub fn new(n: usize) -> Self {
        let n = n.max(1);
        Self {
            n,
            window: std::collections::VecDeque::with_capacity(n),
            sum: 0.0,
        }
    }
}

impl Indicator for Sma {
    type Input = f64;
    type Output = f64;
    fn update(&mut self, x: f64) -> Option<f64> {
        self.window.push_back(x);
        self.sum += x;
        if self.window.len() > self.n {
            self.sum -= self.window.pop_front().unwrap_or(0.0);
        }
        (self.window.len() == self.n).then(|| self.sum / self.n as f64)
    }
    fn warmup(&self) -> usize {
        self.n
    }
    fn reset(&mut self) {
        self.window.clear();
        self.sum = 0.0;
    }
}

/// Exponential moving average, `alpha = 2 / (n + 1)`, seeded with the SMA of the first `n` values.
#[derive(Clone, Debug)]
pub struct Ema {
    n: usize,
    alpha: f64,
    seed: Sma,
    value: Option<f64>,
}

impl Ema {
    /// An EMA with period `n >= 1`.
    pub fn new(n: usize) -> Self {
        let n = n.max(1);
        Self {
            n,
            alpha: 2.0 / (n as f64 + 1.0),
            seed: Sma::new(n),
            value: None,
        }
    }
}

impl Indicator for Ema {
    type Input = f64;
    type Output = f64;
    fn update(&mut self, x: f64) -> Option<f64> {
        self.value = match self.value {
            Some(prev) => Some(prev + self.alpha * (x - prev)),
            None => self.seed.update(x),
        };
        self.value
    }
    fn warmup(&self) -> usize {
        self.n
    }
    fn reset(&mut self) {
        self.seed.reset();
        self.value = None;
    }
}

/// One bar's high, low and close, for range-based indicators.
#[derive(Clone, Copy, Debug)]
pub struct Hlc {
    /// High.
    pub high: f64,
    /// Low.
    pub low: f64,
    /// Close.
    pub close: f64,
}

/// Average true range (Wilder smoothing) over `n` bars.
#[derive(Clone, Debug)]
pub struct Atr {
    n: usize,
    prev_close: Option<f64>,
    seed: Sma,
    value: Option<f64>,
}

impl Atr {
    /// An ATR with period `n >= 1`.
    pub fn new(n: usize) -> Self {
        let n = n.max(1);
        Self {
            n,
            prev_close: None,
            seed: Sma::new(n),
            value: None,
        }
    }
}

impl Indicator for Atr {
    type Input = Hlc;
    type Output = f64;
    fn update(&mut self, b: Hlc) -> Option<f64> {
        let tr = match self.prev_close {
            Some(pc) => (b.high - b.low)
                .max((b.high - pc).abs())
                .max((b.low - pc).abs()),
            None => b.high - b.low,
        };
        self.prev_close = Some(b.close);
        self.value = match self.value {
            Some(prev) => Some((prev * (self.n as f64 - 1.0) + tr) / self.n as f64),
            None => self.seed.update(tr),
        };
        self.value
    }
    fn warmup(&self) -> usize {
        self.n
    }
    fn reset(&mut self) {
        self.prev_close = None;
        self.seed.reset();
        self.value = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn sma_and_ema_values() {
        let s = batch(Sma::new(3), [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(s, vec![None, None, Some(2.0), Some(3.0)]);
        let e = batch(Ema::new(3), [1.0, 2.0, 3.0, 4.0]);
        assert!(e[0].is_none() && e[1].is_none());
        assert!(close(e[2].unwrap_or(0.0), 2.0));
        assert!(close(e[3].unwrap_or(0.0), 3.0)); // 2 + 0.5 * (4 - 2)
    }

    #[test]
    fn atr_values() {
        let bars = [
            Hlc {
                high: 10.0,
                low: 8.0,
                close: 9.0,
            },
            Hlc {
                high: 11.0,
                low: 9.0,
                close: 10.0,
            },
            Hlc {
                high: 12.0,
                low: 7.0,
                close: 8.0,
            },
        ];
        let a = batch(Atr::new(2), bars);
        assert_eq!(a[0], None);
        assert!(close(a[1].unwrap_or(0.0), 2.0)); // TRs 2, 2
        assert!(close(a[2].unwrap_or(0.0), 3.5)); // (2 * 1 + 5) / 2
    }

    /// Batch == incremental, including after a reset.
    #[test]
    fn batch_equals_incremental() {
        let xs: Vec<f64> = (0..500)
            .map(|i| 100.0 + (i as f64 * 0.37).sin() * 5.0 + i as f64 * 0.01)
            .collect();
        let b = batch(Ema::new(20), xs.iter().copied());
        let mut inc = Ema::new(20);
        for _ in 0..50 {
            inc.update(1.0);
        }
        inc.reset();
        let i: Vec<Option<f64>> = xs.iter().map(|&x| inc.update(x)).collect();
        assert_eq!(b, i);
    }
}
