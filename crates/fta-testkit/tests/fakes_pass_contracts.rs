//! The fakes must pass the same contract suites as real adapters.

use fta_core::{DurationNs, Nanos};
use fta_spi::ports::Clock;
use fta_testkit::{ManualClock, MemBlobStore, MemKvStore, contract};

#[test]
fn mem_blob_store_passes_contract() {
    contract::blob_store(MemBlobStore::default);
}

#[test]
fn mem_kv_store_passes_contract() {
    contract::kv_store(MemKvStore::default);
}

#[test]
fn manual_clock_passes_contract_and_never_goes_back() {
    let clock = ManualClock::new(Nanos::from_raw(100));
    contract::clock(&clock);
    clock.advance(DurationNs::from_nanos(50));
    assert_eq!(clock.now(), Nanos::from_raw(150));
    clock.advance(DurationNs::from_nanos(-1_000));
    clock.set(Nanos::from_raw(10));
    assert_eq!(clock.now(), Nanos::from_raw(150), "time went backwards");
    clock.set(Nanos::from_raw(200));
    assert_eq!(clock.now(), Nanos::from_raw(200));
}
