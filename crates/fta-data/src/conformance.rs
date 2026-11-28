//! The provider conformance kit (`docs/design/03-data.md` §4): one set of checks every provider's
//! output must pass, so all providers store data in exactly the same canonical form.
//!
//! Providers run [`check`] in their tests on recorded (or format-faithful synthetic) samples:
//! `normalize` is pure, so no network is needed.

use crate::bars::{self, quality};
use crate::provider::{DatasetInfo, Normalized, Unit, days_from_civil};
use anyhow::{Result, bail, ensure};
use std::collections::HashSet;

/// What [`check`] found (for assertions on counts).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Rows checked.
    pub rows: usize,
    /// Distinct instruments.
    pub instruments: usize,
    /// Rows flagged `VOLUME_SATURATED`.
    pub saturated: usize,
}

/// How far a row's open time may sit from its partition date: providers that partition by
/// trading date (US minute bars run past midnight UTC) get one day either side.
const SLACK_DAYS: i64 = 1;

/// Checks one unit's normalized output against the canonical rules.
pub fn check(dataset: &DatasetInfo, unit: &Unit, out: &Normalized) -> Result<Report> {
    let mut report = Report::default();
    let mut instruments = HashSet::new();
    let step = dataset.interval.duration().as_nanos();
    for (date, rows) in &out.days {
        ensure!(
            unit.dates.contains(date),
            "rows for {date} are outside unit {} ({:?})",
            unit.id,
            unit.dates
        );
        let day = days_from_civil(date)? * 86_400_000_000_000;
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
            // Daily bars may be labelled at the session's local midnight; others align exactly.
            if dataset.interval != bars::Interval::Day {
                ensure!(
                    r.ts_event.rem_euclid(step) == 0,
                    "{id}: open time {} is not aligned to {}",
                    r.ts_event,
                    dataset.interval.name()
                );
            }
            let lo = day - SLACK_DAYS * 86_400_000_000_000;
            let hi = day + (1 + SLACK_DAYS) * 86_400_000_000_000;
            ensure!(
                (lo..hi).contains(&r.ts_event),
                "{id}: open time {} is far from partition date {date}",
                r.ts_event
            );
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
                ensure!(t >= 0, "{id}: negative trade count");
            }
            instruments.insert(id);
            report.rows += 1;
        }
        // The batch builds with the canonical schema.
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
