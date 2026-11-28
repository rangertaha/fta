//! Adapters: implementations of the `fta_spi::ports` traits on real systems. Each one must pass
//! its port's contract suite from `fta-testkit`.

#[cfg(feature = "surreal")]
pub mod surreal;
