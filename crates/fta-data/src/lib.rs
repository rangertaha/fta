//! fta data: historical-data providers, the canonical bar schema and the local lake
//! (`docs/design/03-data.md`).
//!
//! - [`massive`]: Massive (formerly Polygon.io) flat files, the first historical provider.
//! - [`bars`]: the canonical `md.bars` schema (fixed-point, UTC ns, open-time labels).
//! - [`lake`]: Delta tables under the server's data directory, queried with DataFusion.
//! - [`features`]: indicator columns over bars (`rsi:14`), causal.
//! - [`indicators_sql`]: every indicator as a SQL window function over the lake (causal).
//! - [`provider`]: the plug-in interface every provider implements.
//! - [`providers`]: the registry (which providers exist, and building one from its config).
//! - [`sync`]: the shared engine: resumable, idempotent backfill from any provider into the lake.

pub mod alpaca;
pub mod bars;
pub mod binance;
pub mod coinbase;
pub mod conformance;
pub mod databento;
pub mod features;
pub mod http;
pub mod indicators_sql;
pub mod kraken;
pub mod lake;
pub mod massive;
pub mod provider;
pub mod providers;
pub mod sync;
