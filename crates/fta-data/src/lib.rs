//! fta data: historical-data providers, the canonical bar schema and the local lake
//! (`docs/design/03-data.md`).
//!
//! - [`massive`]: Massive (formerly Polygon.io) flat files, the first historical provider.
//! - [`bars`]: the canonical `md.bars` schema (fixed-point, UTC ns, open-time labels).
//! - [`lake`]: Delta tables under the server's data directory, queried with DataFusion.
//! - [`sync`]: resumable, idempotent backfill from a provider into the lake.

pub mod bars;
pub mod lake;
pub mod massive;
pub mod sync;
