//! Core types shared by every fta crate (layer L0, MIT).
//!
//! - [`bar`]: OHLCV [`Bar`]s.
//! - [`fixed`]: fixed-point [`Price`], [`Qty`] and [`Notional`] (int64, scale 1e-9). No floats.
//! - [`time`]: [`Nanos`] (UTC nanoseconds since the Unix epoch) and [`DurationNs`].
//! - [`id`]: [`InstrumentId`] (`SYMBOL.VENUE`).
//! - [`hash`]: [`ContentHash`] (SHA-256) for content-addressed artifacts and blobs.
//! - [`sm`]: the sans-IO [`StateMachine`] shape used by all domain logic.
//! - [`secret`]: [`Secret`], a wrapper that zeroes its contents on drop and never prints them.
//!
//! See `docs/design/README.md` §0 and `docs/design/03-data.md` §4.1 for the rules these types encode.

pub mod bar;
pub mod error;
pub mod fixed;
pub mod hash;
pub mod id;
pub mod secret;
pub mod side;
pub mod sm;
pub mod time;

pub use bar::Bar;
pub use error::CoreError;
pub use fixed::{Notional, Price, Qty, SCALE};
pub use hash::ContentHash;
pub use id::{InstrumentId, Symbol, Venue};
pub use secret::Secret;
pub use side::Side;
pub use sm::StateMachine;
pub use time::{DurationNs, Nanos};
