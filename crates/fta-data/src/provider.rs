//! The provider plug-in interface (`docs/design/03-data.md` §4, §4.1).
//!
//! A provider only translates: it says what exists ([`HistoricalProvider::plan`]), downloads it
//! ([`HistoricalProvider::fetch`]) and maps it to canonical rows ([`HistoricalProvider::normalize`],
//! a pure function, so the conformance kit can test it on recorded samples). Everything else
//! (checkpoints, batching, idempotent lake writes, progress, cancellation and resume) is the shared
//! engine's job ([`crate::sync`]), so every provider stores data in exactly the same format.
//!
//! Providers are in-process modules for now (each behind a cargo feature). The same contract
//! becomes `fta.ext.provider.v1` for out-of-process plug-ins later.

use crate::bars::{Interval, Row};
use anyhow::{Result, bail};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::future::BoxFuture;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

/// Static description of a provider.
#[derive(Clone, Debug)]
pub struct ProviderInfo {
    /// Name, as stored in the `source` column (lowercase).
    pub name: &'static str,
    /// One line for humans.
    pub description: &'static str,
    /// Vault secrets it needs, read from `providers/<name>/<secret>` (empty: none).
    pub credentials: &'static [&'static str],
    /// The provider works without them for some datasets (e.g. Alpaca crypto).
    pub optional_credentials: bool,
    /// The production endpoint (override with `FTA_<NAME>_ENDPOINT`).
    pub default_endpoint: &'static str,
    /// Concurrent fetches the provider tolerates.
    pub concurrency: usize,
    /// Its datasets.
    pub datasets: Vec<DatasetInfo>,
}

impl ProviderInfo {
    /// Looks up a dataset.
    pub fn dataset(&self, name: &str) -> Result<DatasetInfo> {
        match self.datasets.iter().find(|d| d.name == name) {
            Some(d) => Ok(d.clone()),
            None => bail!(
                "{} has no dataset {name:?}; available: {}",
                self.name,
                self.datasets
                    .iter()
                    .map(|d| d.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
}

/// One dataset of a provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetInfo {
    /// Name, e.g. `stocks-day`.
    pub name: &'static str,
    /// Bar interval.
    pub interval: Interval,
    /// Venue code of its instruments (`AAPL.US` → `US`).
    pub venue: &'static str,
    /// Whether requests must name instruments (REST APIs); bulk files don't.
    pub needs_instruments: bool,
    /// One line for humans.
    pub description: &'static str,
}

/// How a provider instance is configured.
#[derive(Clone, Debug, Default)]
pub struct Config {
    /// Endpoint (`https://…`, or `file:///dir` for a local mirror where supported).
    pub endpoint: String,
    /// Secrets by name (see [`ProviderInfo::credentials`]).
    pub secrets: BTreeMap<String, String>,
    /// Provider-specific options (e.g. a bucket).
    pub options: BTreeMap<String, String>,
}

/// What to plan.
#[derive(Clone, Debug)]
pub struct PlanRequest {
    /// The dataset.
    pub dataset: DatasetInfo,
    /// First date, `YYYY-MM-DD`.
    pub from: String,
    /// Last date, `YYYY-MM-DD`.
    pub to: String,
    /// Only these instruments (`None`: all, for datasets that allow it).
    pub instruments: Option<BTreeSet<InstrumentId>>,
    /// The current time (UTC ns), from the server's clock: units ending after it are incomplete.
    pub now_ns: i64,
}

/// One unit of work: a day file, or an (instrument, time range) chunk of a REST API.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    /// Stable id within the dataset (checkpoint key), e.g. `2025-01-02` or `BTC-USD/2025-01-02`.
    pub id: String,
    /// The partition dates this unit fills. They are replaced as a whole, so a date with no rows
    /// is cleared.
    pub dates: Vec<String>,
    /// Content version (an ETag); a change re-imports the unit. Empty if unknown.
    pub version: String,
    /// `false` while the source may still change it (e.g. today's candles): never checkpointed.
    pub complete: bool,
    /// Instruments the unit is limited to (REST units); `None` for files with every instrument.
    pub instruments: Option<BTreeSet<InstrumentId>>,
    /// Provider-private locator (object key, URL, …).
    pub locator: String,
    /// The exact UTC time span `[start, end)` (ns) the unit covers, when it isn't whole UTC days
    /// (e.g. a US stock day file runs from New York midnight to New York midnight). `None`: from
    /// the first date's 00:00 UTC to the day after the last. A write replaces exactly this span.
    pub span: Option<(i64, i64)>,
}

/// Canonical rows produced from one unit.
#[derive(Debug, Default)]
pub struct Normalized {
    /// Rows per partition date.
    pub days: BTreeMap<String, Vec<Row>>,
    /// Rows that failed to parse or map.
    pub rejected: u64,
}

impl Normalized {
    /// Adds a row under its partition date.
    pub fn push(&mut self, date: String, row: Row) {
        self.days.entry(date).or_default().push(row);
    }
}

/// A historical-data provider.
pub trait HistoricalProvider: Send + Sync {
    /// What it is.
    fn info(&self) -> &ProviderInfo;

    /// Lists the units covering `req`, oldest first.
    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>>;

    /// Downloads one unit (one or more raw payloads, e.g. pages).
    fn fetch<'a>(
        &'a self,
        dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>>;

    /// Maps raw payloads to canonical rows (pure: no I/O). `keep` filters instruments.
    fn normalize(
        &self,
        dataset: &DatasetInfo,
        unit: &Unit,
        raw: &[Bytes],
        keep: Option<&HashSet<InstrumentId>>,
    ) -> Result<Normalized>;
}

/// A shared provider.
pub type Provider = Arc<dyn HistoricalProvider>;

/// The UTC date (`YYYY-MM-DD`) of a timestamp in ns.
pub fn utc_date(ns: i64) -> String {
    let (y, m, d) = civil(ns.div_euclid(1_000_000_000).div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Unix days → (year, month, day) (Howard Hinnant's days-to-civil).
pub fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `YYYY-MM-DD` → Unix days.
pub fn days_from_civil(date: &str) -> Result<i64> {
    let p = |r: std::ops::Range<usize>| date.get(r).and_then(|s| s.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d)) = (p(0..4), p(5..7), p(8..10)) else {
        bail!("dates are YYYY-MM-DD (got {date:?})");
    };
    if date.len() != 10 || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        bail!("dates are YYYY-MM-DD (got {date:?})");
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Ok(era * 146_097 + doe - 719_468)
}

/// Every date from `from` to `to`, inclusive.
pub fn dates(from: &str, to: &str) -> Result<Vec<String>> {
    let (a, b) = (days_from_civil(from)?, days_from_civil(to)?);
    Ok((a..=b)
        .map(|d| {
            let (y, m, dd) = civil(d);
            format!("{y:04}-{m:02}-{dd:02}")
        })
        .collect())
}

/// Splits `[from, to]` into consecutive chunks of at most `days` dates.
pub fn chunk_dates(from: &str, to: &str, days: usize) -> Result<Vec<Vec<String>>> {
    Ok(dates(from, to)?
        .chunks(days.max(1))
        .map(<[String]>::to_vec)
        .collect())
}

/// The UTC time range `[start, end)` (ns) a unit covers: its [`Unit::span`], or its dates.
pub fn unit_range_ns(unit: &Unit) -> Result<(i64, i64)> {
    const DAY: i64 = 86_400_000_000_000;
    if let Some(span) = unit.span {
        return Ok(span);
    }
    let (Some(first), Some(last)) = (unit.dates.first(), unit.dates.last()) else {
        bail!("unit {} has no dates", unit.id);
    };
    Ok((
        days_from_civil(first)? * DAY,
        (days_from_civil(last)? + 1) * DAY,
    ))
}

/// Whether US daylight saving time is in effect at local midnight starting `date` (the switch
/// happens at 02:00, so midnight belongs to the old regime). Rules: since 2007, second Sunday of
/// March to first Sunday of November; 1987–2006, first Sunday of April to last Sunday of October.
pub fn us_dst_at_midnight(date: &str) -> Result<bool> {
    let day = days_from_civil(date)?;
    let year: i64 = date[..4].parse()?;
    // Weekday of a Unix day: 1970-01-01 was a Thursday (0 = Sunday).
    let weekday = |d: i64| (d + 4).rem_euclid(7);
    let nth_sunday = |month: i64, n: i64| -> Result<i64> {
        let first = days_from_civil(&format!("{year:04}-{month:02}-01"))?;
        Ok(first + (7 - weekday(first)).rem_euclid(7) + 7 * (n - 1))
    };
    let last_sunday = |month: i64| -> Result<i64> {
        let next = if month == 12 {
            format!("{:04}-01-01", year + 1)
        } else {
            format!("{year:04}-{:02}-01", month + 1)
        };
        let last = days_from_civil(&next)? - 1;
        Ok(last - weekday(last))
    };
    let (start, end) = if year >= 2007 {
        (nth_sunday(3, 2)?, nth_sunday(11, 1)?)
    } else {
        (nth_sunday(4, 1)?, last_sunday(10)?)
    };
    Ok(day > start && day <= end)
}

/// The UTC instant (ns) of local midnight starting `date` in a US zone with standard offset
/// `std_hours` behind UTC (Eastern 5, Central 6).
pub fn us_local_midnight(date: &str, std_hours: i64) -> Result<i64> {
    let offset = if us_dst_at_midnight(date)? {
        std_hours - 1
    } else {
        std_hours
    };
    Ok(days_from_civil(date)? * 86_400_000_000_000 + offset * 3_600_000_000_000)
}

/// Parses an RFC 3339 UTC-or-offset timestamp (`2025-01-02T05:00:00Z`,
/// `2025-01-02T00:00:00.123456789-05:00`) to UTC ns.
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 20
        || s.as_bytes()
            .get(10)
            .is_none_or(|b| *b != b'T' && *b != b' ')
    {
        return None;
    }
    let day = days_from_civil(&s[..10]).ok()?;
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (h, m, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut rest = &s[19..];
    let mut frac_ns = 0i64;
    if let Some(f) = rest.strip_prefix('.') {
        let digits = f.bytes().take_while(u8::is_ascii_digit).count();
        let mut v: i64 = f[..digits.min(9)].parse().ok()?;
        for _ in digits.min(9)..9 {
            v *= 10;
        }
        frac_ns = v;
        rest = &f[digits..];
    }
    let offset_s = match rest {
        "Z" | "z" => 0,
        o if o.len() == 6 && (o.starts_with('+') || o.starts_with('-')) => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            sign * (o[1..3].parse::<i64>().ok()? * 3_600 + o[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    Some(((day * 86_400 + h * 3_600 + m * 60 + sec - offset_s) * 1_000_000_000) + frac_ns)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        assert_eq!(utc_date(1_735_776_000_000_000_000), "2025-01-02");
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(days_from_civil("1970-01-01").unwrap(), 0);
        assert_eq!(days_from_civil("2025-01-02").unwrap(), 20_090);
        assert_eq!(
            dates("2024-02-28", "2024-03-01").unwrap(),
            ["2024-02-28", "2024-02-29", "2024-03-01"]
        );
        assert!(days_from_civil("2024-13-01").is_err());
        assert!(days_from_civil("2024-1-01").is_err());
        let c = chunk_dates("2025-01-01", "2025-01-05", 2).unwrap();
        assert_eq!(c.len(), 3);
        assert_eq!(c[2], ["2025-01-05"]);
        assert_eq!(
            parse_rfc3339("2025-01-02T00:00:00Z"),
            Some(1_735_776_000_000_000_000)
        );
        assert_eq!(
            parse_rfc3339("2025-01-02T05:00:00Z"),
            parse_rfc3339("2025-01-02T00:00:00-05:00")
        );
        assert_eq!(
            parse_rfc3339("2025-01-02T00:00:00.5Z"),
            Some(1_735_776_000_500_000_000)
        );
        assert_eq!(parse_rfc3339("2025-01-02"), None);
        // US DST: 2025 runs Mar 9 – Nov 2; midnight on the switch days is still the old regime.
        assert!(
            !us_dst_at_midnight("2025-03-09").unwrap() && us_dst_at_midnight("2025-03-10").unwrap()
        );
        assert!(
            us_dst_at_midnight("2025-11-02").unwrap() && !us_dst_at_midnight("2025-11-03").unwrap()
        );
        assert!(
            us_dst_at_midnight("2005-04-04").unwrap() && !us_dst_at_midnight("2005-10-31").unwrap()
        );
        // New York midnight on 2025-11-03 (EST) is 05:00Z; on 2025-07-01 (EDT) 04:00Z.
        assert_eq!(
            us_local_midnight("2025-11-03", 5).unwrap(),
            parse_rfc3339("2025-11-03T05:00:00Z").unwrap()
        );
        assert_eq!(
            us_local_midnight("2025-07-01", 5).unwrap(),
            parse_rfc3339("2025-07-01T04:00:00Z").unwrap()
        );
        assert_eq!(parse_rfc3339("2025-01-02T00:00:00"), None);
    }
}
