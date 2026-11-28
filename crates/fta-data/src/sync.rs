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
        let mut dates: Vec<String> = pending
            .iter()
            .flat_map(|p| p.unit.dates.iter().cloned())
            .collect();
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
        let mut rows = 0u64;
        let mut batches = Vec::new();
        for (date, day) in normalized.days {
            if !unit.dates.contains(&date) {
                bail!(
                    "{} returned rows for {date}, outside unit {} ({:?})",
                    info.name,
                    unit.id,
                    unit.dates
                );
            }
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
            rejected: normalized.rejected,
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
