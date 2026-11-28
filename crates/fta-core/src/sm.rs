//! The sans-IO state-machine shape shared by all domain logic (`docs/design/07-modules.md` §8.1).
//!
//! Domain modules (order manager, risk, leases, feed arbitration, scheduling, gates, …) do no I/O,
//! read no clock and spawn no tasks. They receive `now` and an input, update their state, and push
//! outputs for the caller (a service, a backtest driver, or a test) to act on. This makes them
//! deterministic, replayable from a log, and testable without any runtime.

use crate::Nanos;

/// A deterministic state machine driven by inputs at given times.
pub trait StateMachine {
    /// Inputs (commands, events) the machine accepts.
    type Input;
    /// Outputs (events, effects) the machine produces.
    type Output;

    /// Applies one input at time `now`, appending any outputs to `out`.
    ///
    /// Implementations must be deterministic: the same state, `now` and input always produce
    /// the same new state and outputs.
    fn handle(&mut self, now: Nanos, input: Self::Input, out: &mut Vec<Self::Output>);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny example: counts inputs and emits every `n`th one.
    struct EveryNth {
        n: u32,
        seen: u32,
    }

    impl StateMachine for EveryNth {
        type Input = u32;
        type Output = (Nanos, u32);
        fn handle(&mut self, now: Nanos, input: u32, out: &mut Vec<(Nanos, u32)>) {
            self.seen += 1;
            if self.seen.is_multiple_of(self.n) {
                out.push((now, input));
            }
        }
    }

    #[test]
    fn replay_is_deterministic() {
        let run = || {
            let mut sm = EveryNth { n: 3, seen: 0 };
            let mut out = Vec::new();
            for i in 0..10 {
                sm.handle(Nanos::from_raw(i64::from(i)), i, &mut out);
            }
            out
        };
        assert_eq!(run(), run());
        assert_eq!(run().len(), 3);
    }
}
