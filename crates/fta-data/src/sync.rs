//! The backfill engine: runs any [`HistoricalProvider`] into the lake, resumably and idempotently.
//!
//! - **Units**: the provider plans units (day files, or instrument/time chunks of a REST API);
//!   each unit's dates are replaced as a whole, so re-running never duplicates rows.
//! - **Checkpoints** per (provider, dataset, unit) record the unit's version (ETag) and which
//!   instruments were written. A unit is skipped when the version is unchanged and the request is
//!   covered; a republished file is re-imported. Incomplete units (e.g. today's candles) are never
//!   checkpointed, so the next run fetches them again.
//! - **Scope**: a unit limited to some instruments (REST), or a filtered request, replaces only
//!   those instruments' rows, never anyone else's, and never another source's.
//! - **Batching**: fetching and normalizing run `concurrency` at a time; up to [`FLUSH_UNITS`]
//!   units (or [`FLUSH_ROWS`] rows) are committed together, because a Delta commit costs far more
//!   than a small unit. Lake writes are sequential (one writer).

use crate::bars;
use crate::lake::{Lake, Replace};
use crate::provider::{HistoricalProvider, PlanRequest, Unit};
use anyhow::{Context, Result, bail};
use arrow::array::RecordBatch;
use fta_core::InstrumentId;
use fta_spi::ports::KvStore;
use futures::StreamExt;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CHECKPOINT: &str = "data/ckpt/";
/// Commit after this many units, or rows, whichever comes first.
pub const FLUSH_UNITS: usize = 64;
/// See [`FLUSH_UNITS`].
pub const FLUSH_ROWS: u64 = 2_000_000;

/// What to backfill.
#[derive(Clone, Debug)]
pub struct Request {
    /// What to plan (dataset, dates, instruments).
    pub plan: PlanRequest,
    /// Ignore checkpoints and re-import every unit.
    pub force: bool,
}

/// Live progress of a backfill.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Progress {
    /// Units in range (`files_total` for compatibility with day-file providers).
    pub files_total: u64,
    /// Units imported in this run.
    pub files_done: u64,
    /// Units skipped (already imported).
    pub files_skipped: u64,
    /// Bars written.
    pub bars: u64,
    /// Rows that failed to parse or map.
    pub rejected: u64,
    /// Bytes downloaded.
    pub bytes: u64,
    /// The unit being processed.
    pub current: String,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
struct Checkpoint {
    etag: String,
    /// `None`: everything the unit can hold.
    instruments: Option<BTreeSet<String>>,
}

fn validate_date(d: &str) -> Result<()> {
    crate::provider::days_from_civil(d).map(|_| ())
}

impl Request {
    /// Checks dates, and the instruments against the dataset's venue and needs.
    pub fn validate(&self) -> Result<()> {
        let p = &self.plan;
        validate_date(&p.from)?;
        validate_date(&p.to)?;
        if p.from > p.to {
            bail!("--from {} is after --to {}", p.from, p.to);
        }
        match &p.instruments {
            Some(ids) => {
                if let Some(bad) = ids
                    .iter()
                    .find(|i| i.venue().to_string() != p.dataset.venue)
                {
                    bail!(
                        "{bad} is not in dataset {} (its instruments end in .{})",
                        p.dataset.name,
                        p.dataset.venue
                    );
                }
            }
            None if p.dataset.needs_instruments => {
                bail!(
                    "dataset {} needs --instruments (e.g. X.{})",
                    p.dataset.name,
                    p.dataset.venue
                )
            }
            None => {}
        }
        Ok(())
    }
}

fn key(provider: &str, dataset: &str, unit: &str) -> Vec<u8> {
    format!("{CHECKPOINT}{provider}/{dataset}/{unit}").into_bytes()
}

/// Whether a stored checkpoint already covers this unit for this request.
fn covered(ck: &Checkpoint, unit: &Unit, want: Option<&BTreeSet<String>>) -> bool {
    ck.etag == unit.version
        && match (&ck.instruments, want) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(have), Some(want)) => want.is_subset(have),
        }
}

/// A unit's rows after the canonical bar contract was applied (see [`canonicalize`]).
#[derive(Debug, Default)]
pub struct Canonical {
    /// Rows per partition date.
    pub days: std::collections::BTreeMap<String, Vec<crate::bars::Row>>,
    /// Rows dropped as invalid (unparsable, outside the unit, misaligned).
    pub rejected: u64,
    /// Bars dropped because their interval had no trades.
    pub empty: u64,
}

/// Applies the **canonical bar contract** (`docs/design/03-data.md` §4.1.3) to a provider's
/// output, so every provider stores identical bars no matter how its source labels them:
///
/// 1. **Intraday** (1m, 1h): `ts_event` is the open time, aligned to the interval, inside the
///    unit's span; the partition `date` is the **UTC date of `ts_event`** (a US stock day file
///    that runs past midnight UTC is split across two dates).
/// 2. **Daily**: one bar per session date; `ts_event` is **00:00 UTC of that date**, whatever
///    the source used (New York midnight, Chicago midnight, UTC).
/// 3. **No empty bars**: a bar whose source reports zero trades is dropped (some sources emit
///    them, most don't), so every source has the same gaps.
pub fn canonicalize(
    dataset: &crate::provider::DatasetInfo,
    unit: &Unit,
    out: crate::provider::Normalized,
) -> Result<Canonical> {
    const DAY: i64 = 86_400_000_000_000;
    let (start, end) = crate::provider::unit_range_ns(unit)?;
    let step = dataset.interval.duration().as_nanos();
    let mut c = Canonical {
        rejected: out.rejected,
        ..Canonical::default()
    };
    for (date, rows) in out.days {
        for mut r in rows {
            if r.trades == Some(0) {
                c.empty += 1;
                continue;
            }
            let date = if dataset.interval == crate::bars::Interval::Day {
                if !unit.dates.contains(&date) {
                    c.rejected += 1;
                    continue;
                }
                r.ts_event = crate::provider::days_from_civil(&date)? * DAY;
                date.clone()
            } else {
                if !(start..end).contains(&r.ts_event) || r.ts_event.rem_euclid(step) != 0 {
                    c.rejected += 1;
                    continue;
                }
                crate::provider::utc_date(r.ts_event)
            };
            c.days.entry(date).or_default().push(r);
        }
    }
    // One bar per (instrument, open time): the first wins.
    for rows in c.days.values_mut() {
        let mut seen = HashSet::new();
        let before = rows.len();
        rows.retain(|r| seen.insert((r.instrument_id.clone(), r.ts_event)));
        c.rejected += (before - rows.len()) as u64;
    }
    Ok(c)
}

/// The UTC dates a time span `[start, end)` touches.
fn span_dates(start: i64, end: i64) -> Vec<String> {
    const DAY: i64 = 86_400_000_000_000;
    (start.div_euclid(DAY)..=(end - 1).div_euclid(DAY))
        .map(|d| crate::provider::utc_date(d * DAY))
        .collect()
}

/// One normalized unit waiting to be committed.
struct Pending {
    unit: Unit,
    ck: Option<Checkpoint>,
    batches: Vec<RecordBatch>,
    rows: u64,
    rejected: u64,
    bytes: u64,
}

/// Runs a backfill to completion (or until `cancel` is set). `progress` is updated as it goes.
pub async fn run<K: KvStore>(
    provider: &dyn HistoricalProvider,
    lake: &Lake,
    kv: &K,
    req: &Request,
    progress: &Mutex<Progress>,
    cancel: &AtomicBool,
) -> Result<()> {
    req.validate()?;
    let info = provider.info();
    let ds = &req.plan.dataset;
    let update = |f: &dyn Fn(&mut Progress)| {
        if let Ok(mut p) = progress.lock() {
            f(&mut p);
        }
    };
    let units = provider.plan(&req.plan).await?;
    let n = units.len() as u64;
    update(&|p| p.files_total = n);
    let want: Option<BTreeSet<String>> = req
        .plan
        .instruments
        .as_ref()
        .map(|s| s.iter().map(ToString::to_string).collect());

    // Skip covered units.
    let mut todo = Vec::new();
    for u in units {
        let ck: Option<Checkpoint> = match kv
            .get(&key(info.name, ds.name, &u.id))
            .await
            .context("reading checkpoints")?
        {
            Some(v) => serde_json::from_slice(&v).ok(),
            None => None,
        };
        let unit_want = if u.instruments.is_some() {
            None
        } else {
            want.as_ref()
        };
        match ck {
            Some(ck) if !req.force && u.complete && covered(&ck, &u, unit_want) => {
                update(&|p| p.files_skipped += 1)
            }
            other => todo.push((u, other)),
        }
    }

    let keep: Option<Arc<HashSet<InstrumentId>>> = req
        .plan
        .instruments
        .as_ref()
        .map(|s| Arc::new(s.iter().cloned().collect()));
    let mut downloads = futures::stream::iter(todo.into_iter().map(|(unit, ck)| {
        let keep = keep.clone();
        async move {
            let raw = provider
                .fetch(ds, &unit)
                .await
                .with_context(|| format!("fetching {}", unit.id))?;
            let bytes: u64 = raw.iter().map(|b| b.len() as u64).sum();
            let normalized = provider
                .normalize(ds, &unit, &raw, keep.as_deref())
                .with_context(|| format!("normalizing {}", unit.id))?;
            anyhow::Ok((unit, ck, normalized, bytes))
        }
    }))
    .buffered(info.concurrency.max(1));

    let mut pending: Vec<Pending> = Vec::new();
    let mut pending_rows = 0u64;
    let mut pending_scope: Option<Option<BTreeSet<InstrumentId>>> = None;
    let want_ref = &want;
    let flush = |pending: Vec<Pending>, scope: Option<BTreeSet<InstrumentId>>| async move {
        if pending.is_empty() {
            return anyhow::Ok(());
        }
        // Replace exactly the units' spans (never merged across units, so a skipped unit in
        // between keeps its rows), in the dates those spans touch.
        let daily = ds.interval == crate::bars::Interval::Day;
        let mut dates: Vec<String> = Vec::new();
        let mut spans: Vec<(i64, i64)> = Vec::new();
        for p in &pending {
            let (a, b) = crate::provider::unit_range_ns(&p.unit)?;
            if daily {
                dates.extend(p.unit.dates.iter().cloned());
            } else {
                dates.extend(span_dates(a, b));
                spans.push((a, b));
            }
        }
        dates.sort();
        dates.dedup();
        let batches: Vec<RecordBatch> = pending
            .iter()
            .flat_map(|p| p.batches.iter().cloned())
            .collect();
        lake.replace(
            batches,
            &Replace {
                interval: ds.interval,
                venue: ds.venue,
                source: info.name,
                dates: &dates,
                spans: &spans,
                only: scope.as_ref(),
            },
        )
        .await?;
        for p in pending {
            let instruments = match (want_ref, p.unit.instruments.is_some(), p.ck) {
                (_, true, _) | (None, _, _) => None,
                (
                    Some(w),
                    false,
                    Some(Checkpoint {
                        etag,
                        instruments: Some(mut have),
                    }),
                ) if etag == p.unit.version => {
                    have.extend(w.iter().cloned());
                    Some(have)
                }
                (Some(w), false, _) => Some(w.clone()),
            };
            if p.unit.complete {
                let ck = Checkpoint {
                    etag: p.unit.version.clone(),
                    instruments,
                };
                kv.put(
                    &key(info.name, ds.name, &p.unit.id),
                    &serde_json::to_vec(&ck)?,
                )
                .await
                .context("writing checkpoint")?;
            }
            update(&|pr| {
                pr.files_done += 1;
                pr.bars += p.rows;
                pr.rejected += p.rejected;
                pr.bytes += p.bytes;
            });
        }
        tracing::info!(provider = info.name, dataset = ds.name, dates = dates.len(), first = %dates[0], last = %dates[dates.len() - 1], "imported");
        anyhow::Ok(())
    };
    while let Some(item) = downloads.next().await {
        if cancel.load(Ordering::Relaxed) {
            flush(std::mem::take(&mut pending), pending_scope.take().flatten()).await?;
            bail!("cancelled");
        }
        let (unit, ck, normalized, bytes) = item?;
        update(&|p| p.current = unit.id.clone());
        // What this unit's write replaces: its own instruments (REST), else the request's filter.
        let scope = unit
            .instruments
            .clone()
            .or_else(|| req.plan.instruments.clone());
        if pending_scope.as_ref().is_some_and(|s| *s != scope) {
            flush(std::mem::take(&mut pending), pending_scope.take().flatten()).await?;
            pending_rows = 0;
        }
        pending_scope = Some(scope);
        let canonical = canonicalize(ds, &unit, normalized)?;
        let mut rows = 0u64;
        let mut batches = Vec::new();
        for (date, day) in canonical.days {
            rows += day.len() as u64;
            if !day.is_empty() {
                batches.push(bars::to_batch(
                    day,
                    ds.interval,
                    ds.venue,
                    &date,
                    info.name,
                )?);
            }
        }
        pending.push(Pending {
            unit,
            ck,
            batches,
            rows,
            rejected: canonical.rejected,
            bytes,
        });
        pending_rows += rows;
        if pending.len() >= FLUSH_UNITS || pending_rows >= FLUSH_ROWS {
            flush(std::mem::take(&mut pending), pending_scope.take().flatten()).await?;
            pending_rows = 0;
        }
    }
    flush(pending, pending_scope.flatten()).await?;
    update(&|p| p.current.clear());
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::bars::Interval;
    use crate::massive::{self, tests::gz};
    use crate::provider::Config;
    use fta_testkit::MemKvStore;

    /// Writes a bucket-shaped mirror with `days` of stocks-day files for AAPL and MSFT.
    pub(crate) fn mirror(dir: &std::path::Path, days: &[&str], close: &str) {
        for d in days {
            let p = dir.join(format!(
                "us_stocks_sip/day_aggs_v1/{}/{}",
                &d[..4],
                &d[5..7]
            ));
            std::fs::create_dir_all(&p).unwrap();
            let ts = crate::provider::days_from_civil(d).unwrap() * 86_400_000_000_000;
            let body = format!(
                "ticker,volume,open,close,high,low,window_start,transactions\nAAPL,1000,1,{close},3,0.5,{ts},10\nMSFT,500,2,2.5,3,1,{ts},5\nBAD!,1,1,1,1,1,{ts},1\n"
            );
            std::fs::write(p.join(format!("{d}.csv.gz")), gz(&body)).unwrap();
        }
    }

    #[tokio::test]
    async fn backfill_is_resumable_filtered_and_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("bucket");
        mirror(&bucket, &["2025-01-02", "2025-01-03", "2025-01-06"], "2");
        let provider = massive::Massive::new(&Config {
            endpoint: format!("file://{}", bucket.display()),
            ..Config::default()
        })
        .unwrap();
        let lake = Lake::new(tmp.path().join("lake"));
        let kv = MemKvStore::default();
        let aapl: InstrumentId = "AAPL.US".parse().unwrap();
        let dataset = provider.info().dataset("stocks-day").unwrap();
        let mut req = Request {
            plan: PlanRequest {
                dataset,
                from: "2025-01-01".into(),
                to: "2025-01-31".into(),
                instruments: Some([aapl.clone()].into()),
                now_ns: i64::MAX,
            },
            force: false,
        };
        let go = |req: Request| {
            let (provider, lake, kv) = (&provider, &lake, &kv);
            async move {
                let p = Mutex::new(Progress::default());
                run(provider, lake, kv, &req, &p, &AtomicBool::new(false))
                    .await
                    .unwrap();
                p.into_inner().unwrap()
            }
        };
        let read = |from: &'static str, to: &'static str, id: &'static str| {
            let lake = &lake;
            async move {
                lake.bars(&id.parse().unwrap(), Interval::Day, from, to, None)
                    .await
                    .unwrap()
            }
        };
        let p = go(req.clone()).await;
        assert_eq!(
            (p.files_total, p.files_done, p.files_skipped, p.bars),
            (3, 3, 0, 3)
        );
        assert_eq!(read("2025-01-01", "2025-01-31", "AAPL.US").await.len(), 3);

        // Again: everything is covered.
        let p = go(req.clone()).await;
        assert_eq!((p.files_done, p.files_skipped), (0, 3));

        // Widening to every instrument re-imports, and keeps AAPL exactly once per day.
        req.plan.instruments = None;
        let p = go(req.clone()).await;
        assert_eq!((p.files_done, p.bars, p.rejected), (3, 6, 3));
        assert_eq!(read("2025-01-01", "2025-01-31", "AAPL.US").await.len(), 3);
        // ...after which a filtered request is covered.
        req.plan.instruments = Some([aapl.clone()].into());
        assert_eq!(go(req.clone()).await.files_skipped, 3);

        // A republished file (new content → new ETag) is re-imported.
        mirror(&bucket, &["2025-01-02"], "9");
        let p = go(req.clone()).await;
        assert_eq!((p.files_done, p.files_skipped), (1, 2));
        assert_eq!(
            read("2025-01-02", "2025-01-02", "AAPL.US").await[0]
                .close
                .raw(),
            9_000_000_000
        );
        assert_eq!(
            read("2025-01-02", "2025-01-02", "MSFT.US").await.len(),
            1,
            "other instruments survive"
        );

        // Wrong venue and bad dates are rejected up front.
        req.plan.instruments = Some(["BTC-USD.CRYPTO".parse().unwrap()].into());
        assert!(req.validate().is_err());
        req.plan.instruments = None;
        req.plan.from = "2025-1-1".into();
        assert!(req.validate().is_err());
    }
}

/// The canonical bar contract, across providers.
#[cfg(test)]
mod contract {
    use super::*;
    use crate::bars::Interval;
    use crate::massive::{self, tests::gz};
    use crate::provider::{Config, DatasetInfo, days_from_civil};
    use bytes::Bytes;
    use std::collections::BTreeSet;

    const DAY: i64 = 86_400_000_000_000;

    fn unit(id: &str, dates: &[&str], locator: &str) -> Unit {
        Unit {
            id: "u".into(),
            dates: dates.iter().map(|d| (*d).to_owned()).collect(),
            version: String::new(),
            complete: true,
            instruments: Some(BTreeSet::from([id.parse().unwrap()])),
            locator: locator.into(),
            span: None,
        }
    }

    fn ohlcv(c: &Canonical) -> Vec<(String, i64, i64, i64, i64, i64, i64)> {
        c.days
            .iter()
            .flat_map(|(d, rows)| {
                rows.iter().map(move |r| {
                    (
                        d.clone(),
                        r.ts_event,
                        r.open,
                        r.high,
                        r.low,
                        r.close,
                        r.volume,
                    )
                })
            })
            .collect()
    }

    /// One AAPL session (2025-01-02) as Massive (New York midnight), Alpaca (New York midnight)
    /// and Databento (UTC midnight) label it: identical canonical bars, stamped 00:00 UTC.
    #[test]
    fn the_same_daily_bar_is_identical_from_every_provider() {
        let ny = 1_735_794_000; // 2025-01-02T05:00:00Z
        let utc = 1_735_776_000; // 2025-01-02T00:00:00Z
        let us = |p: &str| -> DatasetInfo {
            DatasetInfo {
                venue: "US",
                ..crate::providers::info(p)
                    .unwrap()
                    .datasets
                    .into_iter()
                    .find(|d| d.interval == Interval::Day)
                    .unwrap()
            }
        };

        let m = massive::Massive::new(&Config {
            endpoint: format!("file://{}", std::env::temp_dir().display()),
            ..Config::default()
        })
        .unwrap();
        let mu = Unit {
            instruments: None,
            ..unit("AAPL.US", &["2025-01-02"], "")
        };
        let file = Bytes::from(gz(&format!(
            "ticker,volume,open,close,high,low,window_start,transactions\nAAPL,55740731,248.93,243.85,249.1,241.82,{ny}000000000,754591\n"
        )));
        let from_massive = canonicalize(
            &us("massive"),
            &mu,
            m.normalize(&us("massive"), &mu, &[file], None).unwrap(),
        )
        .unwrap();

        let au = unit("AAPL.US", &["2025-01-02"], "AAPL");
        let json = Bytes::from_static(
            br#"{"bars":{"AAPL":[{"c":243.85,"h":249.1,"l":241.82,"n":754591,"o":248.93,"t":"2025-01-02T05:00:00Z","v":55740731}]},"next_page_token":null}"#,
        );
        let from_alpaca = canonicalize(
            &us("alpaca"),
            &au,
            crate::alpaca::parse(&au, &[json]).unwrap(),
        )
        .unwrap();

        let csv = Bytes::from(format!(
            "ts_event,rtype,publisher_id,instrument_id,open,high,low,close,volume,symbol\n{utc}000000000,35,2,1,248.930000000,249.100000000,241.820000000,243.850000000,55740731,AAPL\n"
        ));
        let from_databento = canonicalize(
            &us("databento"),
            &au,
            crate::databento::parse(&au, &[csv]).unwrap(),
        )
        .unwrap();

        let want = vec![(
            "2025-01-02".to_owned(),
            utc * 1_000_000_000,
            248_930_000_000,
            249_100_000_000,
            241_820_000_000,
            243_850_000_000,
            55_740_731_000_000_000,
        )];
        assert_eq!(ohlcv(&from_massive), want, "Massive");
        assert_eq!(ohlcv(&from_alpaca), want, "Alpaca");
        assert_eq!(ohlcv(&from_databento), want, "Databento");

        // Crypto daily bars from Kraken (UTC) land the same way.
        let ku = unit("BTC-USD.KRAKEN", &["2025-01-02"], "XBTUSD");
        let kds = crate::providers::info("kraken")
            .unwrap()
            .dataset("spot-1d")
            .unwrap();
        let page = Bytes::from_static(br#"{"error":[],"result":{"XXBTZUSD":[[1735776000,"94380.9","97719.9","94167.2","96805.2","96494.6","1727.87834504",40932],[1735862400,"1","1","1","1","1","1",1]],"last":1735862400}}"#);
        let k = canonicalize(
            &kds,
            &ku,
            crate::kraken::parse_api(&kds, &ku, &[page]).unwrap(),
        )
        .unwrap();
        assert_eq!(k.days["2025-01-02"][0].ts_event, utc * 1_000_000_000);
    }

    #[test]
    fn intraday_bars_partition_by_utc_date_and_empty_bars_are_dropped() {
        let ds = crate::providers::info("binance")
            .unwrap()
            .dataset("spot-1m")
            .unwrap();
        let u = Unit {
            span: Some((
                days_from_civil("2025-01-02").unwrap() * DAY + 9 * 3_600_000_000_000,
                days_from_civil("2025-01-03").unwrap() * DAY + 5 * 3_600_000_000_000,
            )),
            ..unit("BTC-USDT.BINANCE", &["2025-01-02"], "")
        };
        let row = |ts: i64, trades| crate::bars::Row {
            instrument_id: "BTC-USDT.BINANCE".parse().unwrap(),
            ts_event: ts,
            open: 1,
            high: 1,
            low: 1,
            close: 1,
            volume: 1,
            trades,
            quality: 0,
        };
        let base = days_from_civil("2025-01-02").unwrap() * DAY;
        let mut n = crate::provider::Normalized::default();
        for r in [
            row(base + 10 * 3_600_000_000_000, Some(5)), // 10:00 Jan 2
            row(base + 10 * 3_600_000_000_000 + 60_000_000_000, Some(0)), // empty: dropped
            row(base + 24 * 3_600_000_000_000 + 30 * 60_000_000_000, Some(3)), // 00:30 Jan 3
            row(base + 10 * 3_600_000_000_000 + 1, Some(1)), // misaligned
            row(base + 8 * 3_600_000_000_000, Some(1)),  // before the span
        ] {
            n.push("2025-01-02".into(), r);
        }
        let c = canonicalize(&ds, &u, n).unwrap();
        assert_eq!(
            c.days.keys().collect::<Vec<_>>(),
            ["2025-01-02", "2025-01-03"]
        );
        assert_eq!((c.empty, c.rejected), (1, 2));
    }

    /// A Massive US stock minute file runs 04:00–20:00 New York time, past midnight UTC. Its late
    /// bars land on the next UTC date, and importing the next file never erases them.
    #[tokio::test]
    async fn stock_minute_files_crossing_midnight_utc_keep_every_bar() {
        let tmp = tempfile::tempdir().unwrap();
        let bucket = tmp.path().join("bucket");
        // 2025-01-02 (EST): a bar at 23:30 ET = 04:30Z Jan 3; 2025-01-03: a bar at 09:30 ET = 14:30Z.
        let write = |d: &str, ts: i64, close: &str| {
            let p = bucket.join("us_stocks_sip/minute_aggs_v1/2025/01");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join(format!("{d}.csv.gz")), gz(&format!("ticker,volume,open,close,high,low,window_start,transactions\nAAPL,10,{close},{close},{close},{close},{ts},2\n"))).unwrap();
        };
        let jan3 = days_from_civil("2025-01-03").unwrap() * DAY;
        write(
            "2025-01-02",
            jan3 + 4 * 3_600_000_000_000 + 30 * 60_000_000_000,
            "1",
        );
        write(
            "2025-01-03",
            jan3 + 14 * 3_600_000_000_000 + 30 * 60_000_000_000,
            "2",
        );
        let provider = massive::Massive::new(&Config {
            endpoint: format!("file://{}", bucket.display()),
            ..Config::default()
        })
        .unwrap();
        let lake = Lake::new(tmp.path().join("lake"));
        let kv = fta_testkit::MemKvStore::default();
        let dataset = provider.info().dataset("stocks-minute").unwrap();
        let req = |from: &str, to: &str| Request {
            plan: PlanRequest {
                dataset: dataset.clone(),
                from: from.into(),
                to: to.into(),
                instruments: None,
                now_ns: i64::MAX,
            },
            force: false,
        };
        let go = |r: Request| {
            let (provider, lake, kv) = (&provider, &lake, &kv);
            async move {
                run(
                    provider,
                    lake,
                    kv,
                    &r,
                    &Mutex::new(Progress::default()),
                    &AtomicBool::new(false),
                )
                .await
                .unwrap()
            }
        };
        // Import the two days in separate runs (the second must not erase the first's late bar).
        go(req("2025-01-02", "2025-01-02")).await;
        go(req("2025-01-03", "2025-01-03")).await;
        let bars = lake
            .bars(
                &"AAPL.US".parse().unwrap(),
                Interval::Minute,
                "2025-01-01",
                "2025-01-31",
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            bars.iter().map(|b| b.close.raw()).collect::<Vec<_>>(),
            [1_000_000_000, 2_000_000_000]
        );
        // Both bars sit on UTC date 2025-01-03, as the contract says.
        let on_jan3 = lake
            .bars(
                &"AAPL.US".parse().unwrap(),
                Interval::Minute,
                "2025-01-03",
                "2025-01-03",
                None,
            )
            .await
            .unwrap();
        assert_eq!(on_jan3.len(), 2);
    }
}
