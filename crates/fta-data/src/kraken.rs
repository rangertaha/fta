//! Kraken (spot) public market data, no key. fta's second trading venue.
//!
//! Three paths, picked per unit:
//! - **OHLC** (`/0/public/OHLC`): one request, but only the most recent 720 candles (12 hours of
//!   1m, 30 days of 1h, ~2 years of 1d). Used for units inside that window.
//! - **Trades** (`/0/public/Trades`): the full trade history, paged by a nanosecond cursor (1000
//!   trades per call, ~1 call/s), aggregated into bars. Used for older units. Slow but complete.
//! - **Archive import** (`FTA_KRAKEN_ENDPOINT=file:///dir`): Kraken's official OHLCVT CSV files
//!   (`<PAIR>_<minutes>.csv`: `timestamp,open,high,low,close,volume,trades`, no header), once
//!   downloaded and unzipped.
//!
//! Instruments: `BTC-USD.KRAKEN` is pair `XBTUSD` (Kraken calls BTC `XBT` and DOGE `XDG`).

use crate::bars::{Interval, Row, fixed, fixed_saturating, quality};
use crate::http::Http;
use crate::provider::{
    Config, DatasetInfo, HistoricalProvider, Normalized, PlanRequest, ProviderInfo, Unit,
    unit_range_ns, utc_date,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::future::BoxFuture;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::time::Duration;

/// The provider's name.
pub const PROVIDER: &str = "kraken";
/// The venue code.
pub const VENUE: &str = "KRAKEN";
const MAX_TRADE_PAGES: usize = 5_000;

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
        description: "Kraken spot: OHLC for recent bars, full history rebuilt from trades, or an OHLCVT archive (file://); no key",
        credentials: &[],
        optional_credentials: false,
        default_endpoint: "https://api.kraken.com",
        concurrency: 1,
        datasets: vec![
            ds("spot-1m", Interval::Minute, "OHLC interval=1, or trades"),
            ds("spot-1h", Interval::Hour, "OHLC interval=60, or trades"),
            ds("spot-1d", Interval::Day, "OHLC interval=1440, or trades"),
        ],
    }
}

/// `BTC-USD` → `XBTUSD`.
pub fn pair(id: &InstrumentId) -> String {
    let sym = id.symbol().to_string();
    let rename = |a: &str| match a {
        "BTC" => "XBT".to_owned(),
        "DOGE" => "XDG".to_owned(),
        other => other.to_owned(),
    };
    match sym.split_once('-') {
        Some((b, q)) => format!("{}{}", rename(b), rename(q)),
        None => sym,
    }
}

fn minutes(i: Interval) -> i64 {
    i.duration().as_nanos() / 60_000_000_000
}

/// The Kraken provider.
pub struct Kraken {
    endpoint: String,
    archive: Option<PathBuf>,
    http: Http,
    info: ProviderInfo,
}

impl Kraken {
    /// A client for `cfg.endpoint`: production, another URL, or `file:///dir` (archive import).
    pub fn new(cfg: &Config) -> Result<Self> {
        let endpoint = if cfg.endpoint.is_empty() {
            info().default_endpoint.to_owned()
        } else {
            cfg.endpoint.trim_end_matches('/').to_owned()
        };
        let archive = endpoint.strip_prefix("file://").map(PathBuf::from);
        if let Some(dir) = &archive
            && !dir.is_dir()
        {
            bail!("Kraken archive directory {} does not exist", dir.display());
        }
        Ok(Self {
            endpoint,
            archive,
            http: Http::new(Duration::from_millis(1_100))?,
            info: info(),
        })
    }

    async fn get_json(&self, url: &str) -> Result<Bytes> {
        for attempt in 0..6u32 {
            let body = self
                .http
                .get(url)
                .await?
                .with_context(|| format!("{url}: not found"))?;
            let v: serde_json::Value =
                serde_json::from_slice(&body).with_context(|| format!("{url}: not JSON"))?;
            let errors: Vec<String> = v["error"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|e| e.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            if errors.is_empty() {
                return Ok(body);
            }
            if errors.iter().any(|e| {
                e.contains("Too many requests") || e.contains("Busy") || e.contains("Unavailable")
            }) {
                let wait = Duration::from_secs(2u64.pow(attempt.min(5)));
                tracing::warn!(url, ?errors, ?wait, "Kraken rate limit; waiting");
                tokio::time::sleep(wait).await;
                continue;
            }
            bail!("{url}: Kraken error {}", errors.join(", "));
        }
        bail!("{url}: Kraken kept rate-limiting")
    }
}

impl HistoricalProvider for Kraken {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>> {
        Box::pin(async move {
            if self.archive.is_some() {
                // One unit per instrument: the archive file covers the whole range.
                let all = crate::provider::dates(&req.from, &req.to)?;
                return Ok(req
                    .instruments
                    .iter()
                    .flatten()
                    .map(|id| Unit {
                        id: format!("{}/archive/{}..{}", id.symbol(), req.from, req.to),
                        dates: all.clone(),
                        version: String::new(),
                        complete: true,
                        instruments: Some(BTreeSet::from([id.clone()])),
                        locator: format!("{}_{}.csv", pair(id), minutes(req.dataset.interval)),
                        span: None,
                    })
                    .collect());
            }
            let days = match req.dataset.interval {
                Interval::Minute => 1,
                Interval::Hour => 12,
                Interval::Day => 300,
            };
            crate::coinbase::plan_chunked(req, days, pair)
        })
    }

    fn fetch<'a>(
        &'a self,
        dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            if let Some(dir) = &self.archive {
                let path = dir.join(&unit.locator);
                return match std::fs::read(&path) {
                    Ok(b) => Ok(vec![Bytes::from(b)]),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
                    Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
                };
            }
            let (start, end) = unit_range_ns(unit)?;
            // The OHLC endpoint serves the last 720 candles, counted back from the newest one.
            // Wall time isn't available here, so decide from the newest candle Kraken returns.
            let ohlc_url = format!(
                "{}/0/public/OHLC?pair={}&interval={}&since={}",
                self.endpoint,
                unit.locator,
                minutes(dataset.interval),
                start / 1_000_000_000 - 1
            );
            let ohlc = self.get_json(&ohlc_url).await?;
            if let Some(oldest) = oldest_ohlc(&ohlc)?
                && oldest <= start
            {
                return Ok(vec![ohlc]);
            }
            // Older than the OHLC window: rebuild from trades.
            let mut pages = Vec::new();
            let mut since = start;
            for _ in 0..MAX_TRADE_PAGES {
                let url = format!(
                    "{}/0/public/Trades?pair={}&since={since}&count=1000",
                    self.endpoint, unit.locator
                );
                let page = self.get_json(&url).await?;
                let (last_ts, cursor, n) = trades_page_info(&page)?;
                pages.push(page);
                if n == 0 || last_ts >= end || cursor <= since {
                    break;
                }
                since = cursor;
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
        if self.archive.is_some() {
            parse_archive(dataset, unit, raw)
        } else {
            parse_api(dataset, unit, raw)
        }
    }
}

fn result_rows(page: &serde_json::Value) -> Option<&Vec<serde_json::Value>> {
    page["result"]
        .as_object()?
        .iter()
        .find(|(k, _)| *k != "last")
        .and_then(|(_, v)| v.as_array())
}

/// The open time (ns) of the oldest candle in an OHLC response.
fn oldest_ohlc(page: &Bytes) -> Result<Option<i64>> {
    let v: serde_json::Value = serde_json::from_slice(page)?;
    Ok(result_rows(&v)
        .and_then(|r| r.first())
        .and_then(|c| c[0].as_i64())
        .map(|s| s * 1_000_000_000))
}

/// (time of the last trade, next cursor, trades in page).
fn trades_page_info(page: &Bytes) -> Result<(i64, i64, usize)> {
    let v: serde_json::Value = serde_json::from_slice(page)?;
    let rows = result_rows(&v).context("no trades in Kraken response")?;
    let last_ts = rows
        .last()
        .and_then(|t| t[2].as_f64())
        .map_or(i64::MIN, |s| (s * 1e9) as i64);
    let cursor = v["result"]["last"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .unwrap_or(i64::MIN);
    Ok((last_ts, cursor, rows.len()))
}

#[derive(Default)]
struct Agg {
    open: i64,
    high: i64,
    low: i64,
    close: i64,
    volume: i64,
    saturated: bool,
    trades: i64,
}

/// Parses OHLC pages or trade pages (told apart by the row shape) into one unit's bars.
pub fn parse_api(dataset: &DatasetInfo, unit: &Unit, raw: &[Bytes]) -> Result<Normalized> {
    let id = unit
        .instruments
        .as_ref()
        .and_then(|s| s.first())
        .context("a Kraken unit names its instrument")?
        .clone();
    let (start, end) = unit_range_ns(unit)?;
    let step = dataset.interval.duration().as_nanos();
    let mut out = Normalized::default();
    let mut bars: BTreeMap<i64, Agg> = BTreeMap::new();
    let mut seen_trades = HashSet::new();
    for page in raw {
        let v: serde_json::Value = serde_json::from_slice(page)?;
        let Some(rows) = result_rows(&v) else {
            continue;
        };
        for r in rows {
            let Some(a) = r.as_array() else {
                out.rejected += 1;
                continue;
            };
            if a.first().is_some_and(serde_json::Value::is_i64) {
                // OHLC: [time, open, high, low, close, vwap, volume, count]
                let row = (|| {
                    let ts = a[0].as_i64()?.checked_mul(1_000_000_000)?;
                    let s = |i: usize| a.get(i)?.as_str();
                    let (volume, sat) = fixed_saturating(s(6)?)?;
                    Some(Row {
                        instrument_id: id.clone(),
                        ts_event: ts,
                        open: fixed(s(1)?)?,
                        high: fixed(s(2)?)?,
                        low: fixed(s(3)?)?,
                        close: fixed(s(4)?)?,
                        volume,
                        trades: a.get(7)?.as_i64(),
                        quality: if sat { quality::VOLUME_SATURATED } else { 0 },
                    })
                })();
                match row {
                    // The newest OHLC candle is still forming: drop it.
                    Some(r)
                        if (start..end).contains(&r.ts_event)
                            && r.ts_event < ohlc_last_closed(&v) =>
                    {
                        out.push(utc_date(r.ts_event), r)
                    }
                    Some(_) => {}
                    None => out.rejected += 1,
                }
            } else {
                // Trade: [price, volume, time(s, float), side, type, misc, trade_id]
                let trade = (|| {
                    let price = fixed(a.first()?.as_str()?)?;
                    let (vol, sat) = fixed_saturating(a.get(1)?.as_str()?)?;
                    let ts = (a.get(2)?.as_f64()? * 1e9) as i64;
                    let tid = a.get(6).and_then(serde_json::Value::as_i64).unwrap_or(ts);
                    Some((price, vol, sat, ts, tid))
                })();
                let Some((price, vol, sat, ts, tid)) = trade else {
                    out.rejected += 1;
                    continue;
                };
                if !(start..end).contains(&ts) || !seen_trades.insert(tid) {
                    continue;
                }
                let bucket = ts.div_euclid(step) * step;
                let b = bars.entry(bucket).or_insert_with(|| Agg {
                    open: price,
                    high: price,
                    low: price,
                    ..Agg::default()
                });
                b.high = b.high.max(price);
                b.low = b.low.min(price);
                b.close = price;
                b.volume = b.volume.saturating_add(vol);
                b.saturated |= sat || b.volume == i64::MAX;
                b.trades += 1;
            }
        }
    }
    for (ts, b) in bars {
        out.push(
            utc_date(ts),
            Row {
                instrument_id: id.clone(),
                ts_event: ts,
                open: b.open,
                high: b.high,
                low: b.low,
                close: b.close,
                volume: if b.saturated { i64::MAX } else { b.volume },
                trades: Some(b.trades),
                quality: if b.saturated {
                    quality::VOLUME_SATURATED
                } else {
                    0
                },
            },
        );
    }
    Ok(out)
}

/// The close time of the last finished candle in an OHLC response: the newest candle is still
/// forming, so everything before it is final.
fn ohlc_last_closed(v: &serde_json::Value) -> i64 {
    result_rows(v)
        .and_then(|r| r.last())
        .and_then(|c| c[0].as_i64())
        .map_or(i64::MAX, |s| s * 1_000_000_000)
}

/// Parses an OHLCVT archive file (`timestamp,open,high,low,close,volume,trades`, seconds).
pub fn parse_archive(_dataset: &DatasetInfo, unit: &Unit, raw: &[Bytes]) -> Result<Normalized> {
    let id = unit
        .instruments
        .as_ref()
        .and_then(|s| s.first())
        .context("a Kraken unit names its instrument")?
        .clone();
    let (start, end) = unit_range_ns(unit)?;
    let mut out = Normalized::default();
    let Some(file) = raw.first() else {
        return Ok(out);
    };
    for line in std::str::from_utf8(file)
        .context("archive is not UTF-8")?
        .lines()
    {
        let f: Vec<&str> = line.split(',').collect();
        let row = (|| {
            let ts = f
                .first()?
                .trim()
                .parse::<i64>()
                .ok()?
                .checked_mul(1_000_000_000)?;
            let (volume, sat) = fixed_saturating(f.get(5)?)?;
            Some(Row {
                instrument_id: id.clone(),
                ts_event: ts,
                open: fixed(f.get(1)?)?,
                high: fixed(f.get(2)?)?,
                low: fixed(f.get(3)?)?,
                close: fixed(f.get(4)?)?,
                volume,
                trades: f.get(6).and_then(|s| s.trim().parse().ok()),
                quality: if sat { quality::VOLUME_SATURATED } else { 0 },
            })
        })();
        match row {
            Some(r) if (start..end).contains(&r.ts_event) => out.push(utc_date(r.ts_event), r),
            Some(_) => {}
            None if line.trim().is_empty() => {}
            None => out.rejected += 1,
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
            instruments: Some(BTreeSet::from(["BTC-USD.KRAKEN".parse().unwrap()])),
            locator: "XBTUSD".into(),
            span: None,
        }
    }

    #[test]
    fn pairs() {
        let p = |s: &str| pair(&s.parse().unwrap());
        assert_eq!(p("BTC-USD.KRAKEN"), "XBTUSD");
        assert_eq!(p("DOGE-EUR.KRAKEN"), "XDGEUR");
        assert_eq!(p("ETH-USD.KRAKEN"), "ETHUSD");
    }

    #[test]
    fn aggregates_trades_into_bars() {
        let ds = info().dataset("spot-1m").unwrap();
        let u = unit(&["2025-01-02"]);
        // The real response shape.
        let page = Bytes::from_static(br#"{"error":[],"result":{"XXBTZUSD":[["94380.90000","0.00052194",1735776000.1276355,"b","l","",78070622],["94390.00000","0.5",1735776030.5,"s","l","",78070623],["94370.00000","0.25",1735776059.9,"b","l","",78070624],["94400.00000","1",1735776060.1,"b","l","",78070625]],"last":"1735776060100000000"}}"#);
        let out = parse_api(&ds, &u, &[page.clone(), page]).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        assert_eq!(r.rows, 2, "two minutes; duplicate trades ignored");
        let b = &out.days["2025-01-02"][0];
        assert_eq!(
            (b.open, b.high, b.low, b.close, b.trades),
            (
                94_380_900_000_000,
                94_390_000_000_000,
                94_370_000_000_000,
                94_370_000_000_000,
                Some(3)
            )
        );
        assert_eq!(b.volume, 750_521_940);
    }

    #[test]
    fn parses_ohlc_and_drops_the_forming_candle() {
        let ds = info().dataset("spot-1d").unwrap();
        let u = unit(&["2025-01-02", "2025-01-03", "2025-01-04"]);
        let page = Bytes::from_static(br#"{"error":[],"result":{"XXBTZUSD":[[1735776000,"94380.9","97719.9","94167.2","96805.2","96494.6","1727.87834504",40932],[1735862400,"96805.3","98888.0","96034.1","98111.1","97693.7","1520.22829624",32349],[1735948800,"98111.1","98714.8","97548.4","98208.9","97996.0","630.75266227",23359]],"last":1735948800}}"#);
        let out = parse_api(&ds, &u, &[page]).unwrap();
        conformance::check(&ds, &u, &out).unwrap();
        assert_eq!(
            out.days.values().map(Vec::len).sum::<usize>(),
            2,
            "the newest candle is still forming"
        );
    }

    #[test]
    fn imports_an_ohlcvt_archive() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("XBTUSD_1440.csv"), "1735776000,94380.9,97719.9,94167.2,96805.2,1727.87834504,40932\n1735862400,96805.3,98888.0,96034.1,98111.1,1520.22829624,32349\n").unwrap();
        let k = Kraken::new(&Config {
            endpoint: format!("file://{}", tmp.path().display()),
            ..Config::default()
        })
        .unwrap();
        let ds = info().dataset("spot-1d").unwrap();
        let req = PlanRequest {
            dataset: ds.clone(),
            from: "2025-01-01".into(),
            to: "2025-01-31".into(),
            instruments: Some(BTreeSet::from(["BTC-USD.KRAKEN".parse().unwrap()])),
            now_ns: i64::MAX,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let units = rt.block_on(k.plan(&req)).unwrap();
        assert_eq!(
            (units.len(), units[0].locator.as_str()),
            (1, "XBTUSD_1440.csv")
        );
        let raw = rt.block_on(k.fetch(&ds, &units[0])).unwrap();
        let out = k.normalize(&ds, &units[0], &raw, None).unwrap();
        assert_eq!(conformance::check(&ds, &units[0], &out).unwrap().rows, 2);
    }

    /// `cargo test -p fta-data -- --ignored live_kraken` (public API, no key).
    #[tokio::test]
    #[ignore]
    async fn live_kraken() {
        let k = Kraken::new(&Config::default()).unwrap();
        let ds = info().dataset("spot-1d").unwrap();
        let u = Unit {
            dates: vec!["2025-06-01".into(), "2025-06-02".into()],
            ..unit(&["2025-06-01"])
        };
        let raw = k.fetch(&ds, &u).await.unwrap();
        let out = k.normalize(&ds, &u, &raw, None).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        eprintln!(
            "kraken 1d 2025-06-01..02 via {}: {} bars",
            if raw.len() == 1 { "OHLC" } else { "trades" },
            r.rows
        );
        assert_eq!(r.rows, 2);

        // Old 1m bars are outside the OHLC window: rebuilt from trades (a quiet pair and day).
        let ds = info().dataset("spot-1m").unwrap();
        let id: InstrumentId = "LTC-GBP.KRAKEN".parse().unwrap();
        let u = Unit {
            instruments: Some(BTreeSet::from([id.clone()])),
            locator: pair(&id),
            span: None,
            ..unit(&["2023-03-01"])
        };
        let raw = k.fetch(&ds, &u).await.unwrap();
        let out = k.normalize(&ds, &u, &raw, None).unwrap();
        let r = conformance::check(&ds, &u, &out).unwrap();
        eprintln!(
            "kraken 1m LTC-GBP 2023-03-01 via trades: {} pages, {} bars",
            raw.len(),
            r.rows
        );
        // 2023 is far outside the 720-minute OHLC window, so these bars can only come from trades.
        assert!(r.rows > 0 && r.rows <= 1_440);
        let first: serde_json::Value = serde_json::from_slice(&raw[0]).unwrap();
        assert!(
            result_rows(&first).unwrap()[0][0].is_string(),
            "trade rows, not OHLC"
        );
    }
}
