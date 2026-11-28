//! The provider conformance kit (`docs/design/03-data.md` §4): one set of checks every provider's
//! output must pass, so all providers store data in exactly the same canonical form.
//!
//! Providers run [`check`] in their tests on recorded (or format-faithful synthetic) samples:
//! `normalize` is pure, so no network is needed.

use crate::bars::{self, quality};
use crate::provider::{DatasetInfo, Normalized, Unit, days_from_civil, unit_range_ns, utc_date};
use anyhow::{Result, bail, ensure};
use std::collections::HashSet;

/// What [`check`] found (for assertions on counts).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Rows checked (after the canonical contract).
    pub rows: usize,
    /// Distinct instruments.
    pub instruments: usize,
    /// Rows flagged `VOLUME_SATURATED`.
    pub saturated: usize,
    /// Rows the contract dropped as invalid (outside the unit, misaligned, duplicate).
    pub dropped: u64,
    /// Bars the contract dropped as empty (zero trades).
    pub empty: u64,
}

/// Checks one unit's normalized output: applies the canonical contract
/// ([`crate::sync::canonicalize`], exactly what the engine stores) and verifies every rule on the
/// result.
pub fn check(dataset: &DatasetInfo, unit: &Unit, out: &Normalized) -> Result<Report> {
    const DAY: i64 = 86_400_000_000_000;
    let copy = Normalized {
        days: out.days.clone(),
        rejected: 0,
    };
    let canonical = crate::sync::canonicalize(dataset, unit, copy)?;
    let mut report = Report {
        dropped: canonical.rejected,
        empty: canonical.empty,
        ..Report::default()
    };
    let mut instruments = HashSet::new();
    let step = dataset.interval.duration().as_nanos();
    let (start, end) = unit_range_ns(unit)?;
    let daily = dataset.interval == bars::Interval::Day;
    for (date, rows) in &canonical.days {
        let day = days_from_civil(date)? * DAY;
        let mut seen = HashSet::new();
        for r in rows {
            let id = r.instrument_id.to_string();
            ensure!(
                r.instrument_id.venue().to_string() == dataset.venue,
                "{id}: venue is not {}",
                dataset.venue
            );
            if let Some(only) = &unit.instruments {
                ensure!(
                    only.contains(&r.instrument_id),
                    "{id} is not one of the unit's instruments"
                );
            }
            ensure!(
                seen.insert((id.clone(), r.ts_event)),
                "{id}: duplicate bar at {}",
                r.ts_event
            );
            if daily {
                ensure!(
                    unit.dates.contains(date),
                    "{id}: daily bar for {date} outside unit {}",
                    unit.id
                );
                ensure!(
                    r.ts_event == day,
                    "{id}: daily bar not stamped at 00:00 UTC of {date}"
                );
            } else {
                ensure!(
                    r.ts_event.rem_euclid(step) == 0,
                    "{id}: open time {} is not aligned to {}",
                    r.ts_event,
                    dataset.interval.name()
                );
                ensure!(
                    (start..end).contains(&r.ts_event),
                    "{id}: open time {} outside the unit's span",
                    r.ts_event
                );
                ensure!(
                    utc_date(r.ts_event) == *date,
                    "{id}: partition {date} is not the UTC date of {}",
                    r.ts_event
                );
            }
            ensure!(r.low <= r.high, "{id}: low {} > high {}", r.low, r.high);
            for (name, v) in [("open", r.open), ("close", r.close)] {
                ensure!(
                    r.low <= v && v <= r.high,
                    "{id}: {name} {v} outside [low {}, high {}]",
                    r.low,
                    r.high
                );
            }
            ensure!(r.low >= 0, "{id}: negative price");
            if r.quality & quality::VOLUME_SATURATED != 0 {
                ensure!(
                    r.volume == i64::MAX,
                    "{id}: VOLUME_SATURATED without a saturated volume"
                );
                report.saturated += 1;
            } else {
                ensure!(r.volume >= 0, "{id}: negative volume");
            }
            if let Some(t) = r.trades {
                ensure!(t > 0, "{id}: an empty bar survived");
            }
            instruments.insert(id);
            report.rows += 1;
        }
        let b = bars::to_batch(
            rows.clone(),
            dataset.interval,
            dataset.venue,
            date,
            "conformance",
        )?;
        if b.schema() != bars::schema() {
            bail!("batch schema differs from md.bars");
        }
    }
    report.instruments = instruments.len();
    Ok(report)
}
