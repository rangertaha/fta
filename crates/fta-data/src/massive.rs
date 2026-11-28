//! Massive (formerly Polygon.io) **flat files**: an S3-compatible bucket with one gzipped CSV per
//! dataset per trading day, `<prefix>/YYYY/MM/YYYY-MM-DD.csv.gz`.
//!
//! - Endpoint `https://files.massive.com`, bucket `flatfiles`; credentials are the account's Flat
//!   Files S3 access key and secret (held in the server's vault, never in agents).
//! - An endpoint of `file:///dir` reads a local directory laid out like the bucket (mirrors,
//!   archives, offline tests).
//!
//! ## Instrument naming
//! Massive's aggregates are consolidated across venues, so each asset class maps to one venue code:
//!
//! | Massive ticker | fta instrument | venue meaning |
//! |---|---|---|
//! | `AAPL`, `BRK.B` | `AAPL.US`, `BRK.B.US` | US consolidated tape (SIP) |
//! | `X:BTCUSD` | `BTC-USD.CRYPTO` | Massive's cross-exchange crypto aggregate |
//! | `C:EURUSD` | `EUR-USD.FX` | Massive's forex aggregate |
//! | `I:SPX` | `SPX.INDEX` | index values |

use crate::bars::{Interval, Row, fixed, fixed_saturating, quality};
use crate::provider::{
    Config, DatasetInfo, HistoricalProvider, Normalized, PlanRequest, ProviderInfo, Unit,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use object_store::path::Path as ObjPath;
use object_store::{ObjectStore, ObjectStoreExt};
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::sync::Arc;

/// The provider's name, as stored in the `source` column.
pub const PROVIDER: &str = "massive";
/// The production endpoint.
pub const DEFAULT_ENDPOINT: &str = "https://files.massive.com";
/// The production bucket.
pub const DEFAULT_BUCKET: &str = "flatfiles";

/// One Massive dataset fta can backfill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dataset {
    /// fta's name for it (`stocks-day`, …).
    pub name: &'static str,
    /// The bucket prefix.
    pub prefix: &'static str,
    /// Bar interval.
    pub interval: Interval,
    /// Asset class.
    pub asset: Asset,
}

/// Massive asset classes (each maps to one venue code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asset {
    /// US stocks (consolidated tape).
    Stocks,
    /// Crypto.
    Crypto,
    /// Forex.
    Forex,
    /// US indices.
    Indices,
}

impl Asset {
    /// The fta venue code for this asset class.
    pub fn venue(self) -> &'static str {
        match self {
            Self::Stocks => "US",
            Self::Crypto => "CRYPTO",
            Self::Forex => "FX",
            Self::Indices => "INDEX",
        }
    }
}

/// Every supported dataset.
pub const DATASETS: [Dataset; 8] = [
    Dataset {
        name: "stocks-day",
        prefix: "us_stocks_sip/day_aggs_v1",
        interval: Interval::Day,
        asset: Asset::Stocks,
    },
    Dataset {
        name: "stocks-minute",
        prefix: "us_stocks_sip/minute_aggs_v1",
        interval: Interval::Minute,
        asset: Asset::Stocks,
    },
    Dataset {
        name: "crypto-day",
        prefix: "global_crypto/day_aggs_v1",
        interval: Interval::Day,
        asset: Asset::Crypto,
    },
    Dataset {
        name: "crypto-minute",
        prefix: "global_crypto/minute_aggs_v1",
        interval: Interval::Minute,
        asset: Asset::Crypto,
    },
    Dataset {
        name: "forex-day",
        prefix: "global_forex/day_aggs_v1",
        interval: Interval::Day,
        asset: Asset::Forex,
    },
    Dataset {
        name: "forex-minute",
        prefix: "global_forex/minute_aggs_v1",
        interval: Interval::Minute,
        asset: Asset::Forex,
    },
    Dataset {
        name: "indices-day",
        prefix: "us_indices/day_aggs_v1",
        interval: Interval::Day,
        asset: Asset::Indices,
    },
    Dataset {
        name: "indices-minute",
        prefix: "us_indices/minute_aggs_v1",
        interval: Interval::Minute,
        asset: Asset::Indices,
    },
];

/// Looks up a dataset by name.
pub fn dataset(name: &str) -> Result<Dataset> {
    DATASETS
        .iter()
        .copied()
        .find(|d| d.name == name)
        .with_context(|| {
            format!(
                "unknown Massive dataset {name:?}; available: {}",
                DATASETS.map(|d| d.name).join(", ")
            )
        })
}

/// Quote currencies recognised at the end of a crypto pair, longest first.
const CRYPTO_QUOTES: [&str; 12] = [
    "USDT", "USDC", "FDUSD", "USD", "EUR", "GBP", "JPY", "CAD", "AUD", "BTC", "ETH", "SOL",
];

/// Maps a Massive ticker to an fta instrument id (`None` for tickers fta can't represent).
pub fn instrument(asset: Asset, ticker: &str) -> Option<InstrumentId> {
    let symbol = match asset {
        Asset::Stocks => ticker.to_owned(),
        Asset::Indices => ticker.strip_prefix("I:")?.to_owned(),
        Asset::Forex => {
            let pair = ticker.strip_prefix("C:")?;
            if pair.len() == 6 && pair.is_ascii() {
                format!("{}-{}", &pair[..3], &pair[3..])
            } else {
                pair.to_owned()
            }
        }
        Asset::Crypto => {
            // Flat files write pairs dashed (`X:BTC-USD`); the REST API doesn't (`X:BTCUSD`).
            let pair = ticker.strip_prefix("X:")?;
            if pair.contains('-') {
                pair.to_owned()
            } else {
                match CRYPTO_QUOTES
                    .iter()
                    .find(|q| pair.len() > q.len() && pair.ends_with(*q))
                {
                    Some(q) => format!("{}-{q}", &pair[..pair.len() - q.len()]),
                    None => pair.to_owned(),
                }
            }
        }
    };
    format!("{symbol}.{}", asset.venue()).parse().ok()
}

/// Rows parsed from one day file.
#[derive(Debug, Default)]
pub struct Parsed {
    /// Canonical rows (filtered).
    pub rows: Vec<Row>,
    /// Rows that failed to parse or map (quarantine counts, §4.1).
    pub rejected: u64,
}

/// Parses a day-aggregates file (`ticker,volume,open,close,high,low,window_start,transactions`;
/// columns matched by header name, `volume`/`transactions` optional), keeping only `keep` when
/// given.
pub fn parse_aggs(gz: &[u8], asset: Asset, keep: Option<&HashSet<InstrumentId>>) -> Result<Parsed> {
    let mut lines = BufReader::new(flate2::read::GzDecoder::new(gz)).lines();
    let header = lines.next().context("empty file")??;
    let cols: Vec<&str> = header.trim().split(',').collect();
    let idx = |name: &str| cols.iter().position(|c| *c == name);
    let (Some(t), Some(o), Some(h), Some(l), Some(c), Some(w)) = (
        idx("ticker"),
        idx("open"),
        idx("high"),
        idx("low"),
        idx("close"),
        idx("window_start"),
    ) else {
        bail!("not an aggregates file (header: {header})");
    };
    let (v, n) = (idx("volume"), idx("transactions"));
    let mut out = Parsed::default();
    // Massive files list each ticker's rows together: map each ticker once.
    let mut last: Option<(String, Option<InstrumentId>)> = None;
    for line in lines {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(',').collect();
        let Some(ticker) = f.get(t) else {
            out.rejected += 1;
            continue;
        };
        let id = match &last {
            Some((k, id)) if k == ticker => id.clone(),
            _ => {
                let id = instrument(asset, ticker);
                last = Some(((*ticker).to_owned(), id.clone()));
                id
            }
        };
        let Some(id) = id else {
            out.rejected += 1;
            continue;
        };
        if keep.is_some_and(|k| !k.contains(&id)) {
            continue;
        }
        let num = |i: usize| f.get(i).and_then(|s| fixed(s));
        let row = (|| {
            let (volume, saturated) = match v {
                Some(i) => fixed_saturating(f.get(i)?)?,
                None => (0, false),
            };
            Some(Row {
                instrument_id: id,
                ts_event: f.get(w)?.trim().parse().ok()?,
                open: num(o)?,
                high: num(h)?,
                low: num(l)?,
                close: num(c)?,
                volume,
                trades: n.and_then(|i| f.get(i)?.trim().parse().ok()),
                quality: if saturated {
                    quality::VOLUME_SATURATED
                } else {
                    0
                },
            })
        })();
        match row {
            Some(r) => out.rows.push(r),
            None => out.rejected += 1,
        }
    }
    Ok(out)
}

/// One day file in the bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DayFile {
    /// Object key.
    pub key: String,
    /// Trading date, `YYYY-MM-DD`.
    pub date: String,
    /// Size in bytes.
    pub size: u64,
    /// ETag (changes when Massive republishes a corrected file).
    pub etag: String,
}

/// Flat Files credentials.
pub struct Credentials {
    /// S3 access key id.
    pub access_key: String,
    /// S3 secret.
    pub secret_key: String,
}

/// The flat-files bucket.
#[derive(Clone)]
pub struct FlatFiles {
    store: Arc<dyn ObjectStore>,
}

impl FlatFiles {
    /// Connects to `endpoint` (`https://…` with credentials, or `file:///dir`).
    pub fn connect(endpoint: &str, bucket: &str, creds: Option<Credentials>) -> Result<Self> {
        if let Some(dir) = endpoint.strip_prefix("file://") {
            let store = object_store::local::LocalFileSystem::new_with_prefix(dir)
                .with_context(|| format!("flat files directory {dir}"))?;
            return Ok(Self {
                store: Arc::new(store),
            });
        }
        let creds = creds.context(
            "Massive Flat Files credentials are missing: store them with `fta secret put providers/massive/s3-access-key` and `fta secret put providers/massive/s3-secret-key`",
        )?;
        let store = object_store::aws::AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_bucket_name(bucket)
            .with_region("us-east-1")
            .with_access_key_id(creds.access_key)
            .with_secret_access_key(creds.secret_key)
            .with_virtual_hosted_style_request(false)
            .build()
            .context("building the S3 client")?;
        Ok(Self {
            store: Arc::new(store),
        })
    }

    /// Lists the day files of `dataset` with dates in `[from, to]` (`YYYY-MM-DD`), oldest first.
    pub async fn list(&self, dataset: &Dataset, from: &str, to: &str) -> Result<Vec<DayFile>> {
        let year = |d: &str| {
            d.get(..4)
                .and_then(|y| y.parse::<i32>().ok())
                .with_context(|| format!("bad date {d:?}"))
        };
        let mut out = Vec::new();
        for y in year(from)?..=year(to)? {
            let prefix = ObjPath::from(format!("{}/{y}", dataset.prefix));
            let metas: Vec<_> = match self.store.list(Some(&prefix)).try_collect().await {
                Ok(m) => m,
                Err(object_store::Error::NotFound { .. }) => continue,
                Err(e) => return Err(e).with_context(|| format!("listing {prefix}")),
            };
            for m in metas {
                let key = m.location.to_string();
                let Some(date) = key
                    .rsplit('/')
                    .next()
                    .and_then(|f| f.strip_suffix(".csv.gz"))
                else {
                    continue;
                };
                if date.len() == 10 && date >= from && date <= to {
                    out.push(DayFile {
                        date: date.to_owned(),
                        key: key.clone(),
                        size: m.size,
                        etag: m.e_tag.unwrap_or_default(),
                    });
                }
            }
        }
        out.sort_by(|a, b| a.date.cmp(&b.date));
        Ok(out)
    }

    /// Downloads one file.
    pub async fn get(&self, file: &DayFile) -> Result<bytes::Bytes> {
        let r = self
            .store
            .get(&ObjPath::from(file.key.as_str()))
            .await
            .map_err(|e| match e {
                object_store::Error::PermissionDenied { .. }
                | object_store::Error::Unauthenticated { .. } => {
                    anyhow::anyhow!(
                        "{}: not included in your Massive plan, or the credentials are wrong",
                        file.key
                    )
                }
                e => anyhow::anyhow!("downloading {}: {e}", file.key),
            })?;
        Ok(r.bytes().await?)
    }
}

/// Vault secret names (under `providers/massive/`).
pub const ACCESS_KEY: &str = "s3-access-key";
/// See [`ACCESS_KEY`].
pub const SECRET_KEY: &str = "s3-secret-key";

/// The provider's description.
pub fn info() -> ProviderInfo {
    ProviderInfo {
        name: PROVIDER,
        description: "Massive (formerly Polygon.io) flat files: US stocks (SIP), global crypto, forex and US indices; daily and minute bars",
        credentials: &[ACCESS_KEY, SECRET_KEY],
        optional_credentials: false,
        default_endpoint: DEFAULT_ENDPOINT,
        concurrency: 4,
        datasets: DATASETS
            .iter()
            .map(|d| DatasetInfo {
                name: d.name,
                interval: d.interval,
                venue: d.asset.venue(),
                needs_instruments: false,
                description: d.prefix,
            })
            .collect(),
    }
}

/// The UTC span one minute file covers, measured on real files (2025-11-03): US stocks run New
/// York midnight to New York midnight (04:00–20:00 ET sessions cross midnight UTC), US indices
/// Chicago midnight to Chicago midnight; crypto and forex are UTC days (`None`).
pub fn session_span(ds: &Dataset, date: &str) -> Result<Option<(i64, i64)>> {
    let zone = match (ds.asset, ds.interval) {
        (Asset::Stocks, Interval::Minute) => 5,
        (Asset::Indices, Interval::Minute) => 6,
        _ => return Ok(None),
    };
    let next = {
        let (y, m, d) = crate::provider::civil(crate::provider::days_from_civil(date)? + 1);
        format!("{y:04}-{m:02}-{d:02}")
    };
    Ok(Some((
        crate::provider::us_local_midnight(date, zone)?,
        crate::provider::us_local_midnight(&next, zone)?,
    )))
}

/// The Massive provider.
pub struct Massive {
    files: FlatFiles,
    info: ProviderInfo,
}

impl Massive {
    /// Connects with `cfg` (endpoint, `bucket` option, and the two secrets unless `file://`).
    pub fn new(cfg: &Config) -> Result<Self> {
        let endpoint = if cfg.endpoint.is_empty() {
            DEFAULT_ENDPOINT
        } else {
            cfg.endpoint.as_str()
        };
        let bucket = cfg
            .options
            .get("bucket")
            .map_or(DEFAULT_BUCKET, String::as_str);
        let creds = match (cfg.secrets.get(ACCESS_KEY), cfg.secrets.get(SECRET_KEY)) {
            (Some(a), Some(s)) => Some(Credentials {
                access_key: a.clone(),
                secret_key: s.clone(),
            }),
            _ => None,
        };
        Ok(Self {
            files: FlatFiles::connect(endpoint, bucket, creds)?,
            info: info(),
        })
    }
}

impl HistoricalProvider for Massive {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>> {
        Box::pin(async move {
            let ds = dataset(req.dataset.name)?;
            self.files
                .list(&ds, &req.from, &req.to)
                .await?
                .into_iter()
                .map(|f| {
                    let span = session_span(&ds, &f.date)?;
                    Ok(Unit {
                        id: f.date.clone(),
                        dates: vec![f.date],
                        version: f.etag,
                        complete: true,
                        instruments: None,
                        locator: f.key,
                        span,
                    })
                })
                .collect()
        })
    }

    fn fetch<'a>(
        &'a self,
        _dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let file = DayFile {
                key: unit.locator.clone(),
                date: unit.id.clone(),
                size: 0,
                etag: unit.version.clone(),
            };
            Ok(vec![self.files.get(&file).await?])
        })
    }

    fn normalize(
        &self,
        dataset: &DatasetInfo,
        unit: &Unit,
        raw: &[Bytes],
        keep: Option<&HashSet<InstrumentId>>,
    ) -> Result<Normalized> {
        let ds = dataset_by_name(dataset.name)?;
        let file = raw.first().context("no payload")?;
        let parsed = parse_aggs(file, ds.asset, keep)?;
        let mut out = Normalized {
            rejected: parsed.rejected,
            ..Normalized::default()
        };
        // A day file's rows belong to its trading date (US minute bars run past midnight UTC).
        out.days.insert(unit.dates[0].clone(), parsed.rows);
        Ok(out)
    }
}

fn dataset_by_name(name: &str) -> Result<Dataset> {
    dataset(name)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    pub(crate) fn gz(text: &str) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        e.write_all(text.as_bytes()).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn ticker_mapping() {
        let s = |a, t| instrument(a, t).map(|i| i.to_string());
        assert_eq!(s(Asset::Stocks, "AAPL").as_deref(), Some("AAPL.US"));
        assert_eq!(s(Asset::Stocks, "BRK.B").as_deref(), Some("BRK.B.US"));
        assert_eq!(
            s(Asset::Crypto, "X:BTCUSD").as_deref(),
            Some("BTC-USD.CRYPTO")
        );
        assert_eq!(
            s(Asset::Crypto, "X:ETHUSDT").as_deref(),
            Some("ETH-USDT.CRYPTO")
        );
        assert_eq!(
            s(Asset::Crypto, "X:ETHBTC").as_deref(),
            Some("ETH-BTC.CRYPTO")
        );
        assert_eq!(s(Asset::Forex, "C:EURUSD").as_deref(), Some("EUR-USD.FX"));
        assert_eq!(s(Asset::Indices, "I:SPX").as_deref(), Some("SPX.INDEX"));
        assert_eq!(s(Asset::Crypto, "BTCUSD"), None, "missing prefix");
        let id: InstrumentId = "BRK.B.US".parse().unwrap();
        assert_eq!(id.venue().to_string(), "US");
    }

    #[test]
    fn parses_aggregates_by_header_and_filters() {
        let file = gz(
            "ticker,volume,open,close,high,low,window_start,transactions\n\
                       AAPL,100,10.5,11,11.25,10,1735833600000000000,7\n\
                       MSFT,5.5,1,2,3,0.5,1735833600000000000,3\n\
                       BONK,1379778483208.18,0.0000143100,0.00001194,0.00001436,0.00001169,1735833600000000000,45882\n\
                       BAD,x,1,2,3,0.5,1735833600000000000,3\n",
        );
        let all = parse_aggs(&file, Asset::Stocks, None).unwrap();
        assert_eq!(all.rows.len(), 3);
        let bonk = &all.rows[2];
        assert_eq!(
            (bonk.volume, bonk.quality, bonk.close),
            (i64::MAX, quality::VOLUME_SATURATED, 11_940)
        );
        assert_eq!(all.rows[0].quality, 0);
        assert_eq!(all.rejected, 1);
        assert_eq!(all.rows[0].close, 11_000_000_000);
        assert_eq!(all.rows[1].volume, 5_500_000_000);
        assert_eq!(all.rows[0].trades, Some(7));
        let keep: HashSet<InstrumentId> = ["MSFT.US".parse().unwrap()].into();
        let some = parse_aggs(&file, Asset::Stocks, Some(&keep)).unwrap();
        assert_eq!(some.rows.len(), 1);
        // Indices have no volume or transactions.
        let idx = parse_aggs(
            &gz("ticker,open,close,high,low,window_start\nI:SPX,1,2,3,0.5,10\n"),
            Asset::Indices,
            None,
        )
        .unwrap();
        assert_eq!((idx.rows[0].volume, idx.rows[0].trades), (0, None));
        assert!(parse_aggs(&gz("a,b\n1,2\n"), Asset::Stocks, None).is_err());
    }

    #[test]
    fn conforms() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Massive::new(&Config {
            endpoint: format!("file://{}", tmp.path().display()),
            ..Config::default()
        })
        .unwrap();
        let ds = m.info().dataset("crypto-day").unwrap();
        let unit = Unit {
            id: "2025-11-03".into(),
            dates: vec!["2025-11-03".into()],
            version: String::new(),
            complete: true,
            instruments: None,
            locator: String::new(),
            span: None,
        };
        // Format-faithful sample (real header and number formats, invented values).
        let raw = Bytes::from(gz(
            "ticker,volume,open,close,high,low,window_start,transactions\n\
            X:1INCH-USD,1025547.1136564400,0.1720000000,0.1517000000,0.1724000000,0.1460000000,1762128000000000000,812\n\
            X:BONK-USD,1379778483208.1827093800,0.0000143100,0.0000119400,0.0000143600,0.0000116900,1762128000000000000,45882\n\
            X:BTC-USD,15000.5,107000.12,106500.5,108000,105000,1762128000000000000,99000\n",
        ));
        let out = m.normalize(&ds, &unit, &[raw], None).unwrap();
        let r = crate::conformance::check(&ds, &unit, &out).unwrap();
        assert_eq!(
            r,
            crate::conformance::Report {
                rows: 3,
                instruments: 3,
                saturated: 1,
                dropped: 0,
                empty: 0
            }
        );
        // Rows outside the unit's dates never reach the lake.
        let mut bad = out;
        let rows = bad.days.remove("2025-11-03").unwrap();
        bad.days.insert("2025-11-04".into(), rows);
        let r = crate::conformance::check(&ds, &unit, &bad).unwrap();
        assert_eq!(
            (r.rows, r.dropped),
            (0, 3),
            "the contract drops rows outside the unit"
        );
    }

    #[tokio::test]
    async fn lists_a_local_mirror() {
        let tmp = tempfile::tempdir().unwrap();
        for d in ["2024-12-31", "2025-01-02", "2025-01-03"] {
            let dir = tmp.path().join(format!(
                "us_stocks_sip/day_aggs_v1/{}/{}",
                &d[..4],
                &d[5..7]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(format!("{d}.csv.gz")),
                gz("ticker,open,close,high,low,window_start\n"),
            )
            .unwrap();
        }
        let ff = FlatFiles::connect(
            &format!("file://{}", tmp.path().display()),
            DEFAULT_BUCKET,
            None,
        )
        .unwrap();
        let ds = dataset("stocks-day").unwrap();
        let files = ff.list(&ds, "2025-01-01", "2025-01-31").await.unwrap();
        assert_eq!(
            files.iter().map(|f| f.date.as_str()).collect::<Vec<_>>(),
            ["2025-01-02", "2025-01-03"]
        );
        assert!(!ff.get(&files[0]).await.unwrap().is_empty());
        assert!(
            FlatFiles::connect(DEFAULT_ENDPOINT, DEFAULT_BUCKET, None).is_err(),
            "S3 needs credentials"
        );
    }
}

/// Against the real bucket: `MASSIVE_S3_ACCESS_KEY=… MASSIVE_S3_SECRET_KEY=… cargo test -p fta-data
/// -- --ignored live_massive`. Reads one day file per asset class (plus crypto minutes) and requires
/// every row to parse and map.
#[cfg(test)]
mod live {
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn live_massive() {
        let creds = Credentials {
            access_key: std::env::var("MASSIVE_S3_ACCESS_KEY").expect("MASSIVE_S3_ACCESS_KEY"),
            secret_key: std::env::var("MASSIVE_S3_SECRET_KEY").expect("MASSIVE_S3_SECRET_KEY"),
        };
        let ff = FlatFiles::connect(DEFAULT_ENDPOINT, DEFAULT_BUCKET, Some(creds)).unwrap();
        for name in [
            "stocks-day",
            "stocks-minute",
            "crypto-day",
            "crypto-minute",
            "forex-day",
            "forex-minute",
            "indices-day",
            "indices-minute",
        ] {
            let ds = dataset(name).unwrap();
            let files = ff.list(&ds, "2025-11-03", "2025-11-07").await.unwrap();
            assert!(!files.is_empty(), "{name}: no files");
            let bytes = ff.get(&files[0]).await.unwrap();
            let p = parse_aggs(&bytes, ds.asset, None).unwrap();
            let saturated = p.rows.iter().filter(|r| r.quality != 0).count();
            let sample: Vec<String> = p
                .rows
                .iter()
                .take(2)
                .map(|r| {
                    format!(
                        "{} close={}",
                        r.instrument_id,
                        fta_core::Price::from_raw(r.close)
                    )
                })
                .collect();
            eprintln!(
                "{name} {}: {} rows ({saturated} volume-saturated), {} rejected, {} KiB; {sample:?}",
                files[0].date,
                p.rows.len(),
                p.rejected,
                bytes.len() / 1024
            );
            assert!(p.rows.len() > 10, "{name}");
            assert_eq!(p.rejected, 0, "{name}: rows failed to parse or map");
            // The whole canonical contract, on the real file, with its real session span.
            let unit = Unit {
                id: files[0].date.clone(),
                dates: vec![files[0].date.clone()],
                version: String::new(),
                complete: true,
                instruments: None,
                locator: String::new(),
                span: session_span(&ds, &files[0].date).unwrap(),
            };
            let info = info().dataset(name).unwrap();
            let mut n = Normalized::default();
            n.days.insert(files[0].date.clone(), p.rows.clone());
            let report = crate::conformance::check(&info, &unit, &n).unwrap();
            eprintln!(
                "  {name}: contract ok, {} bars kept, {} empty (zero trades) dropped",
                report.rows, report.empty
            );
            // Every real bar sits inside its session span and is aligned; the only drops allowed
            // are the source's own duplicates (Massive's indices file repeats a few rows).
            let (a, b) = crate::provider::unit_range_ns(&unit).unwrap();
            let step = info.interval.duration().as_nanos();
            let daily = info.interval == Interval::Day;
            let outside = p
                .rows
                .iter()
                .filter(|r| !daily && !(a..b).contains(&r.ts_event))
                .count();
            let misaligned = p
                .rows
                .iter()
                .filter(|r| !daily && r.ts_event.rem_euclid(step) != 0)
                .count();
            assert_eq!(
                (outside, misaligned),
                (0, 0),
                "{name}: bars outside the span or misaligned"
            );
            if report.dropped > 0 {
                eprintln!(
                    "  {name}: {} duplicate rows in the source file, one kept each",
                    report.dropped
                );
            }
            let (lo, hi) = (
                p.rows.iter().map(|r| r.ts_event).min().unwrap(),
                p.rows.iter().map(|r| r.ts_event).max().unwrap(),
            );
            eprintln!(
                "  {name} span: {} .. {}",
                crate::provider::utc_date(lo)
                    + &format!(
                        " {:02}:{:02}Z",
                        lo / 3_600_000_000_000 % 24,
                        lo / 60_000_000_000 % 60
                    ),
                crate::provider::utc_date(hi)
                    + &format!(
                        " {:02}:{:02}Z",
                        hi / 3_600_000_000_000 % 24,
                        hi / 60_000_000_000 % 60
                    )
            );
        }
    }
}
