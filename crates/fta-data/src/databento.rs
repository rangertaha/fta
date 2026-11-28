//! Databento historical data (`hist.databento.com`): normalized exchange data, billed per GB.
//!
//! - **Datasets**: CME Globex futures (`GLBX.MDP3` → venue `GLBX`, e.g. `ESZ5.GLBX`, or a
//!   continuous contract `ES.c.0.GLBX`), Nasdaq (`XNAS.ITCH` → `XNAS`), NYSE (`XNYS.PILLAR` →
//!   `XNYS`) and Databento US Equities (`DBEQ.BASIC` → `DBEQ`); `ohlcv-1m|1h|1d` bars.
//! - **Cost guard**: `plan` asks `metadata.get_cost` for the whole request first and refuses
//!   anything above `FTA_DATABENTO_MAX_COST` (USD, default 0: only free requests). The refusal
//!   states the price, so the human decides.
//! - Secret: `providers/databento/api-key` (HTTP basic auth, key as the user name).
//! - Requests ask for CSV with decimal prices (`pretty_px`) and integer ns times; columns are
//!   matched by header name.

use crate::bars::{Interval, Row, fixed, fixed_saturating, quality};
use crate::provider::{
    Config, DatasetInfo, HistoricalProvider, Normalized, PlanRequest, ProviderInfo, Unit,
    days_from_civil, unit_range_ns, utc_date,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::future::BoxFuture;
use std::collections::HashSet;
use std::time::Duration;

/// The provider's name.
pub const PROVIDER: &str = "databento";
/// Vault secret name.
pub const API_KEY: &str = "api-key";
const DAY: i64 = 86_400_000_000_000;

/// Databento datasets fta reads: (fta prefix, Databento dataset, venue).
const DATASETS: [(&str, &str, &str); 4] = [
    ("glbx", "GLBX.MDP3", "GLBX"),
    ("xnas", "XNAS.ITCH", "XNAS"),
    ("xnys", "XNYS.PILLAR", "XNYS"),
    ("dbeq", "DBEQ.BASIC", "DBEQ"),
];

/// fta dataset names, per [`DATASETS`] entry: 1m, 1h, 1d.
const NAMES: [[&str; 3]; 4] = [
    ["glbx-1m", "glbx-1h", "glbx-1d"],
    ["xnas-1m", "xnas-1h", "xnas-1d"],
    ["xnys-1m", "xnys-1h", "xnys-1d"],
    ["dbeq-1m", "dbeq-1h", "dbeq-1d"],
];

/// The provider's description.
pub fn info() -> ProviderInfo {
    let mut datasets = Vec::new();
    for ((_, db, venue), names) in DATASETS.iter().zip(NAMES) {
        for (iv, name) in [Interval::Minute, Interval::Hour, Interval::Day]
            .into_iter()
            .zip(names)
        {
            datasets.push(DatasetInfo {
                name,
                interval: iv,
                venue,
                needs_instruments: true,
                description: db,
            });
        }
    }
    ProviderInfo {
        name: PROVIDER,
        description: "Databento: CME futures, Nasdaq, NYSE and US equities OHLCV; pay per GB, cost-guarded (FTA_DATABENTO_MAX_COST)",
        credentials: &[API_KEY],
        optional_credentials: false,
        default_endpoint: "https://hist.databento.com",
        concurrency: 2,
        datasets,
    }
}

fn schema(i: Interval) -> &'static str {
    match i {
        Interval::Minute => "ohlcv-1m",
        Interval::Hour => "ohlcv-1h",
        Interval::Day => "ohlcv-1d",
    }
}

/// Continuous (`ES.c.0`), open-interest (`.n.`) or volume (`.v.`) rolls use their own symbology.
fn stype(symbol: &str) -> &'static str {
    let parts: Vec<&str> = symbol.split('.').collect();
    if parts.len() == 3 && matches!(parts[1], "c" | "n" | "v") && parts[2].parse::<u32>().is_ok() {
        "continuous"
    } else {
        "raw_symbol"
    }
}

/// The Databento provider.
pub struct Databento {
    endpoint: String,
    key: String,
    max_cost: f64,
    client: reqwest::Client,
    info: ProviderInfo,
}

impl Databento {
    /// A client; needs the `api-key` secret; `max_cost` option in USD (default 0).
    pub fn new(cfg: &Config) -> Result<Self> {
        let endpoint = if cfg.endpoint.is_empty() {
            info().default_endpoint.to_owned()
        } else {
            cfg.endpoint.trim_end_matches('/').to_owned()
        };
        let key = cfg.secrets.get(API_KEY).cloned().context(
            "Databento needs an API key: fta secret put providers/databento/api-key --stdin",
        )?;
        let max_cost = match cfg.options.get("max_cost") {
            Some(v) => v.parse().with_context(|| {
                format!("FTA_DATABENTO_MAX_COST must be a number of USD (got {v:?})")
            })?,
            None => 0.0,
        };
        let client = reqwest::Client::builder()
            .user_agent(concat!("fta-data/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(600))
            .build()?;
        Ok(Self {
            endpoint,
            key,
            max_cost,
            client,
            info: info(),
        })
    }

    async fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Bytes> {
        for attempt in 0..5u32 {
            let r = self
                .client
                .get(format!("{}/v0/{path}", self.endpoint))
                .basic_auth(&self.key, Some(""))
                .query(query)
                .send()
                .await;
            match r {
                Ok(r) if r.status().is_success() => return Ok(r.bytes().await?),
                Ok(r)
                    if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    tracing::warn!(path, status = %r.status(), "Databento: retrying");
                }
                Ok(r) => {
                    let status = r.status();
                    bail!(
                        "Databento {path}: HTTP {status}: {}",
                        r.text()
                            .await
                            .unwrap_or_default()
                            .chars()
                            .take(400)
                            .collect::<String>()
                    );
                }
                Err(e) => tracing::warn!(path, error = %e, "Databento: retrying"),
            }
            tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
        }
        bail!("Databento {path}: kept failing")
    }

    fn range_query(
        dataset: &DatasetInfo,
        symbol: &str,
        start: i64,
        end: i64,
    ) -> Vec<(&'static str, String)> {
        let db = DATASETS
            .iter()
            .find(|d| d.2 == dataset.venue)
            .map_or("", |d| d.1);
        vec![
            ("dataset", db.to_owned()),
            ("symbols", symbol.to_owned()),
            ("schema", schema(dataset.interval).to_owned()),
            ("stype_in", stype(symbol).to_owned()),
            ("start", start.to_string()),
            ("end", end.to_string()),
        ]
    }
}

impl HistoricalProvider for Databento {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>> {
        Box::pin(async move {
            let days = match req.dataset.interval {
                Interval::Minute => 7,
                Interval::Hour => 180,
                Interval::Day => 1_000,
            };
            let mut units = crate::coinbase::plan_chunked(req, days, |id| id.symbol().to_string())?;
            for u in &mut units {
                let (_, end) = unit_range_ns(u)?;
                u.complete = end + DAY <= req.now_ns;
            }
            // The cost guard: price the whole request before downloading anything.
            let (start, end) = (
                days_from_civil(&req.from)? * DAY,
                (days_from_civil(&req.to)? + 1) * DAY,
            );
            let mut cost = 0.0;
            for id in req.instruments.iter().flatten() {
                let body = self
                    .get(
                        "metadata.get_cost",
                        &Self::range_query(&req.dataset, &id.symbol().to_string(), start, end),
                    )
                    .await?;
                let c: f64 = std::str::from_utf8(&body)?
                    .trim()
                    .parse()
                    .with_context(|| {
                        format!("Databento get_cost: {}", String::from_utf8_lossy(&body))
                    })?;
                cost += c;
            }
            if cost > self.max_cost {
                bail!(
                    "this Databento request costs ${cost:.2} (limit ${:.2}); to allow it, restart ftad with FTA_DATABENTO_MAX_COST={:.2} or more",
                    self.max_cost,
                    cost.ceil()
                );
            }
            tracing::info!(cost, "Databento request priced");
            Ok(units)
        })
    }

    fn fetch<'a>(
        &'a self,
        dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let (start, end) = unit_range_ns(unit)?;
            let mut q = Self::range_query(dataset, &unit.locator, start, end);
            q.extend([
                ("encoding", "csv".to_owned()),
                ("pretty_px", "true".to_owned()),
                ("pretty_ts", "false".to_owned()),
                ("map_symbols", "true".to_owned()),
            ]);
            Ok(vec![self.get("timeseries.get_range", &q).await?])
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

/// Parses OHLCV CSV (`ts_event,rtype,publisher_id,instrument_id,open,high,low,close,volume,
/// symbol`; matched by header name).
pub fn parse(unit: &Unit, raw: &[Bytes]) -> Result<Normalized> {
    let id = unit
        .instruments
        .as_ref()
        .and_then(|s| s.first())
        .context("a Databento unit names its instrument")?
        .clone();
    let (start, end) = unit_range_ns(unit)?;
    let mut out = Normalized::default();
    let mut seen = HashSet::new();
    for body in raw {
        let text = std::str::from_utf8(body).context("Databento CSV is not UTF-8")?;
        let mut lines = text.lines();
        let Some(header) = lines.next() else { continue };
        let cols: Vec<&str> = header.split(',').collect();
        let idx = |n: &str| cols.iter().position(|c| *c == n);
        let (Some(t), Some(o), Some(h), Some(l), Some(c), Some(v)) = (
            idx("ts_event"),
            idx("open"),
            idx("high"),
            idx("low"),
            idx("close"),
            idx("volume"),
        ) else {
            bail!("not a Databento OHLCV CSV (header: {header})");
        };
        for line in lines.filter(|l| !l.is_empty()) {
            let f: Vec<&str> = line.split(',').collect();
            let row = (|| {
                let (volume, sat) = fixed_saturating(f.get(v)?)?;
                Some(Row {
                    instrument_id: id.clone(),
                    ts_event: f.get(t)?.trim().parse().ok()?,
                    open: fixed(f.get(o)?)?,
                    high: fixed(f.get(h)?)?,
                    low: fixed(f.get(l)?)?,
                    close: fixed(f.get(c)?)?,
                    volume,
                    trades: None,
                    quality: if sat { quality::VOLUME_SATURATED } else { 0 },
                })
            })();
            match row {
                Some(r) if (start..end).contains(&r.ts_event) => {
                    // A continuous symbol can map to two contracts on a roll day: keep the first.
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
    use std::collections::BTreeSet;

    fn unit(id: &str, dates: &[&str]) -> Unit {
        let id: InstrumentId = id.parse().unwrap();
        Unit {
            id: "x".into(),
            dates: dates.iter().map(|d| (*d).to_owned()).collect(),
            version: String::new(),
            complete: true,
            locator: id.symbol().to_string(),
            span: None,
            instruments: Some(BTreeSet::from([id])),
        }
    }

    #[test]
    fn catalog_and_symbology() {
        let i = info();
        assert_eq!(i.datasets.len(), 12);
        assert_eq!(i.dataset("glbx-1m").unwrap().venue, "GLBX");
        assert_eq!(stype("ES.c.0"), "continuous");
        assert_eq!(stype("ESZ5"), "raw_symbol");
        assert_eq!(stype("BRK.B"), "raw_symbol");
        let id: InstrumentId = "ES.c.0.GLBX".parse().unwrap();
        assert_eq!(id.symbol().to_string(), "ES.c.0");
    }

    #[test]
    fn parses_ohlcv_csv_and_conforms() {
        let ds = info().dataset("glbx-1m").unwrap();
        let u = unit("ES.c.0.GLBX", &["2025-01-02"]);
        let csv = Bytes::from_static(
            b"ts_event,rtype,publisher_id,instrument_id,open,high,low,close,volume,symbol\n\
              1735776000000000000,33,1,5002,5925.250000000,5927.000000000,5924.500000000,5926.750000000,1520,ESH5\n\
              1735776060000000000,33,1,5002,5926.750000000,5928.250000000,5926.000000000,5927.500000000,980,ESH5\n\
              1735776060000000000,33,1,5003,5960.000000000,5961.000000000,5959.000000000,5960.500000000,3,ESM5\n",
        );
        let out = parse(&u, &[csv]).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        assert_eq!(r.rows, 2, "a roll-day duplicate minute is dropped");
        assert_eq!(out.days["2025-01-02"][0].close, 5_926_750_000_000);
        assert!(parse(&u, &[Bytes::from_static(b"a,b\n1,2\n")]).is_err());
    }

    #[test]
    fn needs_a_key_and_a_numeric_cost_limit() {
        assert!(Databento::new(&Config::default()).is_err());
        let mut cfg = Config::default();
        cfg.secrets.insert(API_KEY.into(), "db-test".into());
        cfg.options.insert("max_cost".into(), "ten".into());
        assert!(Databento::new(&cfg).is_err());
        cfg.options.insert("max_cost".into(), "10".into());
        assert_eq!(Databento::new(&cfg).unwrap().max_cost, 10.0);
    }

    /// `DATABENTO_API_KEY=… cargo test -p fta-data -- --ignored live_databento`: prices a tiny
    /// request, and downloads it only if it is free.
    #[tokio::test]
    #[ignore]
    async fn live_databento() {
        let mut cfg = Config::default();
        cfg.secrets.insert(
            API_KEY.into(),
            std::env::var("DATABENTO_API_KEY").expect("DATABENTO_API_KEY"),
        );
        let d = Databento::new(&cfg).unwrap();
        let ds = info().dataset("glbx-1d").unwrap();
        let req = PlanRequest {
            dataset: ds.clone(),
            from: "2025-01-02".into(),
            to: "2025-01-03".into(),
            instruments: Some(BTreeSet::from(["ES.c.0.GLBX".parse().unwrap()])),
            now_ns: i64::MAX,
        };
        match d.plan(&req).await {
            Ok(units) => {
                let raw = d.fetch(&ds, &units[0]).await.unwrap();
                let out = d.normalize(&ds, &units[0], &raw, None).unwrap();
                eprintln!(
                    "databento: {} bars",
                    conformance::check(&ds, &units[0], &out).unwrap().rows
                );
            }
            Err(e) => eprintln!("databento (not free, not downloaded): {e}"),
        }
    }
}
