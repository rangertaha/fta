//! fta test kit (MIT).
//!
//! - [`fakes`]: in-memory fakes for every port in `fta_spi::ports`.
//! - [`contract`]: one contract suite per port. **Both the fake and every real adapter must pass
//!   the same suite**, so fakes stay honest (`docs/design/07-modules.md` §8.1).
//!
//! Synthetic market generators and the bundled dev dataset arrive in M2–M3.

pub mod contract;
pub mod fakes;

pub use fakes::{ManualClock, MemBlobStore, MemKvStore};
