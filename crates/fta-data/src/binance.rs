//! Binance public data (`data.binance.vision`): daily and monthly kline zips, spot, no key.
//! Free, deep crypto history (data only: Binance doesn't serve US trading).
//!
//! - Past months come from monthly files, the current month from daily files.
//! - Files are immutable once published. A missing file (404) near the present is "not
//!   published yet" (incomplete, fetched again next run); older ones mean no data.
//! - CSV without a header: `open_time, open, high, low, close, volume, close_time, quote_volume,
//!   trades, taker_buy_base, taker_buy_quote, ignore`. Times are milliseconds before 2025 and
//!   microseconds from 2025 on.
//! - Instruments: `BTC-USDT.BINANCE` is symbol `BTCUSDT`.

use crate::bars::{Interval, Row, fixed, fixed_saturating, quality};
use crate::http::Http;
use crate::provider::{
    Config, DatasetInfo, HistoricalProvider, Normalized, PlanRequest, ProviderInfo, Unit, civil,
    dates, days_from_civil, unit_range_ns, utc_date,
};
use anyhow::{Context, Result};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::future::BoxFuture;
use std::collections::{BTreeSet, HashSet};
use std::io::Read;
use std::time::Duration;

/// The provider's name.
pub const PROVIDER: &str = "binance";
/// The venue code.
pub const VENUE: &str = "BINANCE";
const DAY: i64 = 86_400_000_000_000;
/// How long after a period ends Binance may take to publish its file.
const PUBLISH_DELAY: i64 = 3 * DAY;

/// The provider's description.
pub fn info() -> ProviderInfo {
    let ds = |name, interval, description| DatasetInfo {
        name,
        interval,
        venue: VENUE,
        needs_instruments: true,
        description,
    };
    ProviderInfo {
        name: PROVIDER,
        description: "Binance public data (data.binance.vision): spot klines from daily and monthly files; no key",
        credentials: &[],
        optional_credentials: false,
        default_endpoint: "https://data.binance.vision",
        concurrency: 4,
        datasets: vec![
            ds(
                "spot-1m",
                Interval::Minute,
                "data/spot/{daily,monthly}/klines/<SYMBOL>/1m",
            ),
            ds(
                "spot-1h",
                Interval::Hour,
                "data/spot/{daily,monthly}/klines/<SYMBOL>/1h",
            ),
            ds(
                "spot-1d",
                Interval::Day,
                "data/spot/{daily,monthly}/klines/<SYMBOL>/1d",
            ),
        ],
    }
}

/// `BTC-USDT` → `BTCUSDT`.
pub fn symbol(id: &InstrumentId) -> String {
    id.symbol().to_string().replace('-', "")
}

/// The Binance provider.
pub struct Binance {
    endpoint: String,
    http: Http,
    info: ProviderInfo,
}

impl Binance {
    /// A client for `cfg.endpoint` (default production; a `file://` mirror isn't supported).
    pub fn new(cfg: &Config) -> Result<Self> {
        let endpoint = if cfg.endpoint.is_empty() {
            info().default_endpoint.to_owned()
        } else {
            cfg.endpoint.trim_end_matches('/').to_owned()
        };
        Ok(Self {
            endpoint,
            http: Http::new(Duration::from_millis(50))?,
            info: info(),
        })
    }
}

/// Plans monthly units for months that ended before the current month, daily units after.
pub fn plan(req: &PlanRequest) -> Result<Vec<Unit>> {
    let iv = req.dataset.interval.name();
    let today = req.now_ns.div_euclid(DAY);
    let (ty, tm, _) = civil(today);
    let month_start_now = days_from_civil(&format!("{ty:04}-{tm:02}-01"))?;
    let mut units = Vec::new();
    for id in req.instruments.iter().flatten() {
        let sym = symbol(id);
        let all = dates(&req.from, &req.to)?;
        let mut i = 0;
        while i < all.len() {
            let d = &all[i];
            let day = days_from_civil(d)?;
            let month = &d[..7];
            if day < month_start_now {
                // The whole month, as one file.
                let month_dates: Vec<String> = dates(&format!("{month}-01"), &last_day(month)?)?;
                let end = (days_from_civil(month_dates.last().context("empty month")?)? + 1) * DAY;
                units.push(Unit {
                    id: format!("{sym}/{month}"),
                    complete: end + PUBLISH_DELAY <= req.now_ns,
                    dates: month_dates,
                    version: String::new(),
                    instruments: Some(BTreeSet::from([id.clone()])),
                    locator: format!("data/spot/monthly/klines/{sym}/{iv}/{sym}-{iv}-{month}.zip"),
                    span: None,
                });
                while i < all.len() && all[i].starts_with(month) {
                    i += 1;
                }
            } else {
                let end = (day + 1) * DAY;
                units.push(Unit {
                    id: format!("{sym}/{d}"),
                    dates: vec![d.clone()],
                    version: String::new(),
                    complete: end + PUBLISH_DELAY <= req.now_ns,
                    instruments: Some(BTreeSet::from([id.clone()])),
                    locator: format!("data/spot/daily/klines/{sym}/{iv}/{sym}-{iv}-{d}.zip"),
                    span: None,
                });
                i += 1;
            }
        }
    }
    Ok(units)
}

fn last_day(month: &str) -> Result<String> {
    let (y, m): (i64, i64) = (month[..4].parse()?, month[5..7].parse()?);
    let next = if m == 12 {
        format!("{:04}-01-01", y + 1)
    } else {
        format!("{y:04}-{:02}-01", m + 1)
    };
    let (yy, mm, dd) = civil(days_from_civil(&next)? - 1);
    Ok(format!("{yy:04}-{mm:02}-{dd:02}"))
}

impl HistoricalProvider for Binance {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>> {
        Box::pin(async move { plan(req) })
    }

    fn fetch<'a>(
        &'a self,
        _dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            Ok(self
                .http
                .get(&format!("{}/{}", self.endpoint, unit.locator))
                .await?
                .into_iter()
                .collect())
        })
    }

    fn normalize(
        &self,
        _dataset: &DatasetInfo,
        unit: &Unit,
        raw: &[Bytes],
        _keep: Option<&HashSet<InstrumentId>>,
    ) -> Result<Normalized> {
        parse(unit, raw)
    }
}

/// Parses a kline zip (empty `raw`: the file doesn't exist).
pub fn parse(unit: &Unit, raw: &[Bytes]) -> Result<Normalized> {
    let id = unit
        .instruments
        .as_ref()
        .and_then(|s| s.first())
        .context("a Binance unit names its instrument")?
        .clone();
    let (start, end) = unit_range_ns(unit)?;
    let mut out = Normalized::default();
    let Some(zip) = raw.first() else {
        return Ok(out);
    };
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(zip.as_ref())).context("not a zip")?;
    for i in 0..archive.len() {
        let mut text = String::new();
        archive.by_index(i)?.read_to_string(&mut text)?;
        for line in text.lines() {
            let f: Vec<&str> = line.split(',').collect();
            let row = (|| {
                let t: i64 = f.first()?.trim().parse().ok()?;
                // Microseconds from 2025 on, milliseconds before.
                let ts = if t > 100_000_000_000_000 {
                    t.checked_mul(1_000)?
                } else {
                    t.checked_mul(1_000_000)?
                };
                let (volume, sat) = fixed_saturating(f.get(5)?)?;
                Some(Row {
                    instrument_id: id.clone(),
                    ts_event: ts,
                    open: fixed(f.get(1)?)?,
                    high: fixed(f.get(2)?)?,
                    low: fixed(f.get(3)?)?,
                    close: fixed(f.get(4)?)?,
                    volume,
                    trades: f.get(8).and_then(|s| s.trim().parse().ok()),
                    quality: if sat { quality::VOLUME_SATURATED } else { 0 },
                })
            })();
            match row {
                Some(r) if (start..end).contains(&r.ts_event) => out.push(utc_date(r.ts_event), r),
                Some(_) => {}
                // A header line (some files have one) or junk.
                None if f.first().is_some_and(|s| s.contains("open")) => {}
                None => out.rejected += 1,
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance;
    use std::io::Write;

    fn zip_of(name: &str, csv: &str) -> Bytes {
        let mut buf = std::io::Cursor::new(Vec::new());
        let mut z = zip::ZipWriter::new(&mut buf);
        z.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(csv.as_bytes()).unwrap();
        z.finish().unwrap();
        Bytes::from(buf.into_inner())
    }

    fn req(from: &str, to: &str, now: &str) -> PlanRequest {
        PlanRequest {
            dataset: info().dataset("spot-1d").unwrap(),
            from: from.into(),
            to: to.into(),
            instruments: Some(BTreeSet::from(["BTC-USDT.BINANCE".parse().unwrap()])),
            now_ns: days_from_civil(now).unwrap() * DAY,
        }
    }

    #[test]
    fn plans_months_then_days() {
        let u = plan(&req("2024-11-15", "2025-01-03", "2025-01-05")).unwrap();
        let ids: Vec<&str> = u.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "BTCUSDT/2024-11",
                "BTCUSDT/2024-12",
                "BTCUSDT/2025-01-01",
                "BTCUSDT/2025-01-02",
                "BTCUSDT/2025-01-03"
            ]
        );
        assert_eq!(u[0].dates.len(), 30, "the whole month");
        assert_eq!(
            u[0].locator,
            "data/spot/monthly/klines/BTCUSDT/1d/BTCUSDT-1d-2024-11.zip"
        );
        assert!(u[1].complete, "December ended more than 3 days ago");
        assert!(!u[4].complete, "January 3 may not be published yet");
        assert_eq!(last_day("2024-02").unwrap(), "2024-02-29");
    }

    #[test]
    fn parses_both_timestamp_units_and_conforms() {
        let ds = info().dataset("spot-1m").unwrap();
        let u = Unit {
            id: "BTCUSDT/2025-01-02".into(),
            dates: vec!["2025-01-02".into()],
            version: String::new(),
            complete: true,
            instruments: Some(BTreeSet::from(["BTC-USDT.BINANCE".parse().unwrap()])),
            locator: String::new(),
            span: None,
        };
        // Real rows (2025: microseconds).
        let z = zip_of(
            "BTCUSDT-1m-2025-01-02.csv",
            "1735776000000000,94591.78000000,94627.53000000,94591.78000000,94627.53000000,5.10967000,1735776059999999,483431.34086130,1114,3.19736000,302491.14141960,0\n\
             1735862340000000,96984.79000000,96984.79000000,96984.78000000,96984.79000000,1.38423000,1735862399999999,134249.24727190,204,0.52525000,50941.26094750,0\n",
        );
        let out = parse(&u, &[z]).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        assert_eq!(r.rows, 2);
        assert_eq!(out.days["2025-01-02"][0].trades, Some(1114));
        // 2024: milliseconds.
        let u24 = Unit {
            dates: vec!["2024-12-01".into()],
            ..u.clone()
        };
        let z = zip_of(
            "x.csv",
            "1733011200000,96407.99000000,97836.00000000,95693.88000000,97185.18000000,16938.60452000,1733097599999,1641327626.6,3342200,8114.8,786489040.1,0\n",
        );
        let out = parse(&u24, &[z]).unwrap();
        assert_eq!(
            out.days["2024-12-01"][0].ts_event,
            1_733_011_200_000_000_000
        );
        // A missing file is no data, not an error.
        assert!(parse(&u, &[]).unwrap().days.is_empty());
    }

    /// `cargo test -p fta-data -- --ignored live_binance` (public, no key).
    #[tokio::test]
    #[ignore]
    async fn live_binance() {
        let b = Binance::new(&Config::default()).unwrap();
        for (ds, from, to) in [
            ("spot-1m", "2025-01-02", "2025-01-02"),
            ("spot-1d", "2024-12-01", "2024-12-31"),
        ] {
            let ds = info().dataset(ds).unwrap();
            let r = PlanRequest {
                dataset: ds.clone(),
                now_ns: days_from_civil("2026-11-28").unwrap() * DAY,
                ..req(from, to, "2026-11-28")
            };
            let units = plan(&r).unwrap();
            let raw = b.fetch(&ds, &units[0]).await.unwrap();
            let out = b.normalize(&ds, &units[0], &raw, None).unwrap();
            let rep = conformance::check(&ds, &units[0], &out).unwrap();
            eprintln!("binance {} {}: {} bars", ds.name, units[0].id, rep.rows);
            assert!(rep.rows >= 31);
        }
    }
}
