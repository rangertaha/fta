//! fta interfaces (layer L2, MIT).
//!
//! - [`ports`]: the **internal port traits** that services use for all I/O (clock, blob storage,
//!   key-value storage, …). Each port has a real adapter in `fta-server` and a fake in
//!   `fta-testkit`, and both must pass the same contract suite (`fta_testkit::contract`).
//! - [`ext`]: the **extension-point registry** (`docs/design/06-extensibility.md` §7.2). The
//!   contracts for each point are added in the milestone that needs them.
//!
//! This crate is MIT-licensed so that plugins and agents built against it can stay proprietary
//! (ADR-0002). Domain logic (L1) does no I/O and doesn't depend on this crate.

pub mod ext;
pub mod ports;

pub use ports::PortError;
