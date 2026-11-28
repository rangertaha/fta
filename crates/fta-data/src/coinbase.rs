//! Coinbase (Advanced Trade API) public candles: `GET /api/v3/brokerage/market/products/{id}/candles`.
//! No key; at most 350 candles per request (fta asks for 300), newest first. fta's first trading
//! venue, so backtests use the prices it trades at.
//!
//! Instruments: `BTC-USD.COINBASE` is product `BTC-USD`. Units: one UTC day of 1m bars (5
//! requests), 12 days of 1h bars, or 300 days of 1d bars, per instrument.

use crate::bars::{Interval, Row, fixed, fixed_saturating, quality};
use crate::http::Http;
use crate::provider::{
    Config, DatasetInfo, HistoricalProvider, Normalized, PlanRequest, ProviderInfo, Unit,
    chunk_dates, unit_range_ns, utc_date,
};
use anyhow::{Context, Result};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::future::BoxFuture;
use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

/// The provider's name.
pub const PROVIDER: &str = "coinbase";
/// The venue code.
pub const VENUE: &str = "COINBASE";
const PER_REQUEST: i64 = 300;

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
        description: "Coinbase Advanced Trade public candles (spot); no key",
        credentials: &[],
        optional_credentials: false,
        default_endpoint: "https://api.coinbase.com",
        concurrency: 4,
        datasets: vec![
            ds("spot-1m", Interval::Minute, "ONE_MINUTE candles"),
            ds("spot-1h", Interval::Hour, "ONE_HOUR candles"),
            ds("spot-1d", Interval::Day, "ONE_DAY candles"),
        ],
    }
}

fn granularity(i: Interval) -> &'static str {
    match i {
        Interval::Minute => "ONE_MINUTE",
        Interval::Hour => "ONE_HOUR",
        Interval::Day => "ONE_DAY",
    }
}

fn days_per_unit(i: Interval) -> usize {
    match i {
        Interval::Minute => 1,
        Interval::Hour => 12,
        Interval::Day => 300,
    }
}

/// The Coinbase provider.
pub struct Coinbase {
    endpoint: String,
    http: Http,
    info: ProviderInfo,
}

impl Coinbase {
    /// A client for `cfg.endpoint` (default production). Public endpoints allow ~10 requests/s.
    pub fn new(cfg: &Config) -> Result<Self> {
        let endpoint = if cfg.endpoint.is_empty() {
            info().default_endpoint.to_owned()
        } else {
            cfg.endpoint.trim_end_matches('/').to_owned()
        };
        Ok(Self {
            endpoint,
            http: Http::new(Duration::from_millis(120))?,
            info: info(),
        })
    }
}

/// Plans per-instrument units of `days_per_unit` dates; a unit ending after `now_ns` is
/// incomplete.
pub(crate) fn plan_chunked(
    req: &PlanRequest,
    days: usize,
    locator: impl Fn(&InstrumentId) -> String,
) -> Result<Vec<Unit>> {
    let mut units = Vec::new();
    for id in req.instruments.iter().flatten() {
        for chunk in chunk_dates(&req.from, &req.to, days)? {
            let mut u = Unit {
                id: format!("{}/{}", id.symbol(), chunk[0]),
                dates: chunk,
                version: String::new(),
                complete: true,
                instruments: Some(BTreeSet::from([id.clone()])),
                locator: locator(id),
                span: None,
            };
            let (_, end) = unit_range_ns(&u)?;
            u.complete = end <= req.now_ns;
            units.push(u);
        }
    }
    Ok(units)
}

impl HistoricalProvider for Coinbase {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>> {
        Box::pin(async move {
            plan_chunked(req, days_per_unit(req.dataset.interval), |id| {
                id.symbol().to_string()
            })
        })
    }

    fn fetch<'a>(
        &'a self,
        dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let (start, end) = unit_range_ns(unit)?;
            let step = dataset.interval.duration().as_nanos() / 1_000_000_000;
            let (mut t, end) = (start / 1_000_000_000, end / 1_000_000_000);
            let mut pages = Vec::new();
            while t < end {
                let page_end = (t + PER_REQUEST * step).min(end);
                // `end` is inclusive at Coinbase: stop one second short of the next page.
                let url = format!(
                    "{}/api/v3/brokerage/market/products/{}/candles?start={t}&end={}&granularity={}&limit=350",
                    self.endpoint,
                    unit.locator,
                    page_end - 1,
                    granularity(dataset.interval)
                );
                if let Some(b) = self.http.get(&url).await? {
                    pages.push(b);
                }
                t = page_end;
            }
            Ok(pages)
        })
    }

    fn normalize(
        &self,
        dataset: &DatasetInfo,
        unit: &Unit,
        raw: &[Bytes],
        _keep: Option<&HashSet<InstrumentId>>,
    ) -> Result<Normalized> {
        parse(dataset, unit, raw)
    }
}

#[derive(serde::Deserialize)]
struct Candles {
    candles: Vec<Candle>,
}

#[derive(serde::Deserialize)]
struct Candle {
    start: String,
    low: String,
    high: String,
    open: String,
    close: String,
    volume: String,
}

/// Parses candle pages into one unit's rows.
pub fn parse(_dataset: &DatasetInfo, unit: &Unit, raw: &[Bytes]) -> Result<Normalized> {
    let id = unit
        .instruments
        .as_ref()
        .and_then(|s| s.first())
        .context("a Coinbase unit names its instrument")?
        .clone();
    let (start, end) = unit_range_ns(unit)?;
    let mut out = Normalized::default();
    let mut seen = HashSet::new();
    for page in raw {
        let c: Candles = serde_json::from_slice(page).with_context(|| {
            format!(
                "Coinbase candles: {}",
                String::from_utf8_lossy(&page[..page.len().min(200)])
            )
        })?;
        for k in c.candles {
            let row = (|| {
                let ts = k.start.parse::<i64>().ok()?.checked_mul(1_000_000_000)?;
                let (volume, sat) = fixed_saturating(&k.volume)?;
                Some(Row {
                    instrument_id: id.clone(),
                    ts_event: ts,
                    open: fixed(&k.open)?,
                    high: fixed(&k.high)?,
                    low: fixed(&k.low)?,
                    close: fixed(&k.close)?,
                    volume,
                    trades: None,
                    quality: if sat { quality::VOLUME_SATURATED } else { 0 },
                })
            })();
            match row {
                Some(r) if (start..end).contains(&r.ts_event) => {
                    if seen.insert(r.ts_event) {
                        out.push(utc_date(r.ts_event), r);
                    }
                }
                Some(_) => {}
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

    fn unit(dates: &[&str]) -> Unit {
        Unit {
            id: "BTC-USD/x".into(),
            dates: dates.iter().map(|d| (*d).to_owned()).collect(),
            version: String::new(),
            complete: true,
            instruments: Some(BTreeSet::from(["BTC-USD.COINBASE".parse().unwrap()])),
            locator: "BTC-USD".into(),
            span: None,
        }
    }

    #[test]
    fn parses_real_shaped_candles_and_conforms() {
        let ds = info().dataset("spot-1m").unwrap();
        let u = unit(&["2025-01-02"]);
        // The real response shape (newest first, strings), from the live API.
        let page = Bytes::from_static(br#"{"candles":[{"start":"1735776060","low":"94253.87","high":"94330.71","open":"94329","close":"94254.71","volume":"10.55990964"},{"start":"1735776000","low":"94239.01","high":"94305.32","open":"94254.71","close":"94305.31","volume":"12.16147563"},{"start":"1735862400","low":"1","high":"1","open":"1","close":"1","volume":"1"}]}"#);
        let out = parse(&ds, &u, &[page.clone(), page]).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        assert_eq!(
            (r.rows, r.instruments),
            (2, 1),
            "deduplicated, and the next day's candle dropped"
        );
        assert_eq!(out.days["2025-01-02"][0].close, 94_254_710_000_000);
    }

    #[test]
    fn plans_chunks_and_marks_unfinished_units() {
        let ds = info().dataset("spot-1h").unwrap();
        let req = PlanRequest {
            dataset: ds,
            from: "2025-01-01".into(),
            to: "2025-01-30".into(),
            instruments: Some(BTreeSet::from([
                "BTC-USD.COINBASE".parse().unwrap(),
                "ETH-USD.COINBASE".parse().unwrap(),
            ])),
            now_ns: crate::provider::days_from_civil("2025-01-20").unwrap() * 86_400_000_000_000,
        };
        let units = plan_chunked(&req, 12, |i| i.symbol().to_string()).unwrap();
        assert_eq!(units.len(), 6, "3 chunks × 2 instruments");
        assert!(units[0].complete && !units[1].complete && !units[2].complete);
        assert_eq!(units[0].dates.len(), 12);
    }

    /// `cargo test -p fta-data -- --ignored live_coinbase` (public API, no key).
    #[tokio::test]
    #[ignore]
    async fn live_coinbase() {
        let cb = Coinbase::new(&Config::default()).unwrap();
        let ds = info().dataset("spot-1m").unwrap();
        let u = unit(&["2025-01-02"]);
        let raw = cb.fetch(&ds, &u).await.unwrap();
        let out = cb.normalize(&ds, &u, &raw, None).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        eprintln!(
            "coinbase 1m 2025-01-02: {} pages, {} bars",
            raw.len(),
            r.rows
        );
        assert!(r.rows > 1_400, "{}", r.rows);
    }
}
