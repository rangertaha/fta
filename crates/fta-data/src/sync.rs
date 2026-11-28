//! Backfill: download a provider's day files, normalize, and write them to the lake, resumably.
//!
//! - Each day file becomes one idempotent lake write (a partition replace), so a crash or stop at
//!   any point loses at most the day in progress, and re-running never duplicates rows.
//! - A **checkpoint** per (provider, dataset, date) records the file's ETag and which instruments
//!   were written (`all`, or a set). A day is skipped when the ETag is unchanged and the request is
//!   covered; Massive republishing a corrected file (new ETag) re-imports it.
//! - Downloads and parsing run `concurrency` at a time (sized to the provider's limits); lake
//!   writes are sequential (one writer).

use crate::bars::{self, Interval};
use crate::lake::Lake;
use crate::massive::{self, Dataset, DayFile, FlatFiles};
use anyhow::{Context, Result, bail};
use arrow::array::RecordBatch;
use fta_core::InstrumentId;
use fta_spi::ports::KvStore;
use futures::StreamExt;
use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CHECKPOINT: &str = "data/ckpt/";
/// Commit after this many days, or rows, whichever comes first.
const FLUSH_DAYS: usize = 64;
const FLUSH_ROWS: u64 = 2_000_000;

/// What to backfill.
#[derive(Clone, Debug)]
pub struct Request {
    /// The dataset.
    pub dataset: Dataset,
    /// First date, `YYYY-MM-DD`.
    pub from: String,
    /// Last date, `YYYY-MM-DD`.
    pub to: String,
    /// Only these instruments (`None`: everything in the files).
    pub instruments: Option<BTreeSet<InstrumentId>>,
    /// Ignore checkpoints and re-import every day.
    pub force: bool,
}

/// Live progress of a backfill.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Progress {
    /// Day files in range.
    pub files_total: u64,
    /// Files imported in this run.
    pub files_done: u64,
    /// Files skipped (already imported).
    pub files_skipped: u64,
    /// Bars written.
    pub bars: u64,
    /// Rows that failed to parse or map.
    pub rejected: u64,
    /// Bytes downloaded.
    pub bytes: u64,
    /// The day being processed.
    pub current: String,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
struct Checkpoint {
    etag: String,
    /// `None`: every instrument in the file.
    instruments: Option<BTreeSet<String>>,
}

fn validate_date(d: &str) -> Result<()> {
    let b = d.as_bytes();
    let ok = b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit());
    if !ok {
        bail!("dates are YYYY-MM-DD (got {d:?})");
    }
    Ok(())
}

impl Request {
    /// Checks dates and the instruments' venue against the dataset.
    pub fn validate(&self) -> Result<()> {
        validate_date(&self.from)?;
        validate_date(&self.to)?;
        if self.from > self.to {
            bail!("--from {} is after --to {}", self.from, self.to);
        }
        if let Some(ids) = &self.instruments {
            let venue = self.dataset.asset.venue();
            if let Some(bad) = ids.iter().find(|i| i.venue().to_string() != venue) {
                bail!(
                    "{bad} is not in dataset {} (its instruments end in .{venue})",
                    self.dataset.name
                );
            }
        }
        Ok(())
    }
}

fn key(dataset: &Dataset, date: &str) -> Vec<u8> {
    format!("{CHECKPOINT}{}/{}/{date}", massive::PROVIDER, dataset.name).into_bytes()
}

/// Whether a stored checkpoint already covers this request for this file.
fn covered(ck: &Checkpoint, file: &DayFile, want: Option<&BTreeSet<String>>) -> bool {
    ck.etag == file.etag
        && match (&ck.instruments, want) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(have), Some(want)) => want.is_subset(have),
        }
}

/// Runs a backfill to completion (or until `cancel` is set). `progress` is updated as it goes.
pub async fn run<K: KvStore>(
    source: &FlatFiles,
    lake: &Lake,
    kv: &K,
    req: &Request,
    concurrency: usize,
    progress: &Mutex<Progress>,
    cancel: &AtomicBool,
) -> Result<()> {
    req.validate()?;
    let update = |f: &dyn Fn(&mut Progress)| {
        if let Ok(mut p) = progress.lock() {
            f(&mut p);
        }
    };
    let files = source.list(&req.dataset, &req.from, &req.to).await?;
    let n = files.len() as u64;
    update(&|p| p.files_total = n);
    let want: Option<BTreeSet<String>> = req
        .instruments
        .as_ref()
        .map(|s| s.iter().map(ToString::to_string).collect());

    // Skip covered days.
    let mut todo = Vec::new();
    for f in files {
        let ck: Option<Checkpoint> = match kv
            .get(&key(&req.dataset, &f.date))
            .await
            .context("reading checkpoints")?
        {
            Some(v) => serde_json::from_slice(&v).ok(),
            None => None,
        };
        match ck {
            Some(ck) if !req.force && covered(&ck, &f, want.as_ref()) => {
                update(&|p| p.files_skipped += 1)
            }
            other => todo.push((f, other)),
        }
    }

    let keep: Option<Arc<HashSet<InstrumentId>>> = req
        .instruments
        .as_ref()
        .map(|s| Arc::new(s.iter().cloned().collect()));
    let asset = req.dataset.asset;
    let mut downloads = futures::stream::iter(todo.into_iter().map(|(file, ck)| {
        let source = source.clone();
        let keep = keep.clone();
        async move {
            let bytes = source.get(&file).await?;
            let size = bytes.len() as u64;
            let parsed = tokio::task::spawn_blocking(move || {
                massive::parse_aggs(&bytes, asset, keep.as_deref())
            })
            .await
            .context("parser panicked")??;
            anyhow::Ok((file, ck, parsed, size))
        }
    }))
    .buffered(concurrency.max(1));

    // Parsed days wait here and are committed together: one Delta commit per ~64 days instead
    // of one per day (a commit costs far more than a small day file).
    let mut pending: Vec<(DayFile, Option<Checkpoint>, RecordBatch, u64, u64, u64)> = Vec::new();
    let mut pending_rows = 0u64;
    let interval: Interval = req.dataset.interval;
    let venue = asset.venue();
    let flush = |pending: Vec<(DayFile, Option<Checkpoint>, RecordBatch, u64, u64, u64)>| async {
        if pending.is_empty() {
            return anyhow::Ok(());
        }
        let dates: Vec<String> = pending.iter().map(|p| p.0.date.clone()).collect();
        let batches = pending.iter().map(|p| p.2.clone()).collect();
        lake.write_days(batches, interval, venue, &dates, req.instruments.as_ref())
            .await?;
        for (file, ck, _, rows, rejected, size) in pending {
            // Record what this day now holds.
            let instruments = match (&want, ck) {
                (None, _) => None,
                (
                    Some(w),
                    Some(Checkpoint {
                        etag,
                        instruments: Some(mut have),
                    }),
                ) if etag == file.etag => {
                    have.extend(w.iter().cloned());
                    Some(have)
                }
                (Some(w), _) => Some(w.clone()),
            };
            let ck = Checkpoint {
                etag: file.etag.clone(),
                instruments,
            };
            kv.put(&key(&req.dataset, &file.date), &serde_json::to_vec(&ck)?)
                .await
                .context("writing checkpoint")?;
            update(&|p| {
                p.files_done += 1;
                p.bars += rows;
                p.rejected += rejected;
                p.bytes += size;
            });
        }
        tracing::info!(dataset = req.dataset.name, days = dates.len(), first = %dates[0], last = %dates[dates.len() - 1], "imported");
        anyhow::Ok(())
    };
    while let Some(item) = downloads.next().await {
        if cancel.load(Ordering::Relaxed) {
            flush(std::mem::take(&mut pending)).await?;
            bail!("cancelled");
        }
        let (file, ck, parsed, size) = item?;
        update(&|p| p.current = file.date.clone());
        let rows = parsed.rows.len() as u64;
        let batch = bars::to_batch(parsed.rows, interval, venue, &file.date, massive::PROVIDER)?;
        pending.push((file, ck, batch, rows, parsed.rejected, size));
        pending_rows += rows;
        if pending.len() >= FLUSH_DAYS || pending_rows >= FLUSH_ROWS {
            flush(std::mem::take(&mut pending)).await?;
            pending_rows = 0;
        }
    }
    flush(pending).await?;
    update(&|p| p.current.clear());
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::massive::tests::gz;
    use fta_testkit::MemKvStore;

    /// Writes a bucket-shaped mirror with `days` of stocks-day files for AAPL and MSFT.
    pub(crate) fn mirror(dir: &std::path::Path, days: &[&str], close: &str) {
        for (i, d) in days.iter().enumerate() {
            let p = dir.join(format!(
                "us_stocks_sip/day_aggs_v1/{}/{}",
                &d[..4],
                &d[5..7]
            ));
            std::fs::create_dir_all(&p).unwrap();
            let ts = 1_735_776_000_000_000_000i64 + i as i64 * 86_400_000_000_000;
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
        let source = FlatFiles::connect(
            &format!("file://{}", bucket.display()),
            massive::DEFAULT_BUCKET,
            None,
        )
        .unwrap();
        let lake = Lake::new(tmp.path().join("lake"));
        let kv = MemKvStore::default();
        let aapl: InstrumentId = "AAPL.US".parse().unwrap();
        let mut req = Request {
            dataset: massive::dataset("stocks-day").unwrap(),
            from: "2025-01-01".into(),
            to: "2025-01-31".into(),
            instruments: Some([aapl.clone()].into()),
            force: false,
        };
        let go = |req: Request| {
            let (source, lake, kv) = (&source, &lake, &kv);
            async move {
                let p = Mutex::new(Progress::default());
                run(source, lake, kv, &req, 2, &p, &AtomicBool::new(false))
                    .await
                    .unwrap();
                p.into_inner().unwrap()
            }
        };
        let p = go(req.clone()).await;
        assert_eq!(
            (p.files_total, p.files_done, p.files_skipped, p.bars),
            (3, 3, 0, 3)
        );
        assert_eq!(
            lake.bars(&aapl, Interval::Day, "2025-01-01", "2025-01-31")
                .await
                .unwrap()
                .len(),
            3
        );

        // Again: everything is covered.
        let p = go(req.clone()).await;
        assert_eq!((p.files_done, p.files_skipped), (0, 3));

        // Widening to every instrument re-imports, and keeps AAPL exactly once per day.
        req.instruments = None;
        let p = go(req.clone()).await;
        assert_eq!((p.files_done, p.bars, p.rejected), (3, 6, 3));
        assert_eq!(
            lake.bars(&aapl, Interval::Day, "2025-01-01", "2025-01-31")
                .await
                .unwrap()
                .len(),
            3
        );
        // ...after which a filtered request is covered.
        req.instruments = Some([aapl.clone()].into());
        assert_eq!(go(req.clone()).await.files_skipped, 3);

        // A republished file (new content → new ETag) is re-imported.
        mirror(&bucket, &["2025-01-02"], "9");
        let p = go(req.clone()).await;
        assert_eq!((p.files_done, p.files_skipped), (1, 2));
        assert_eq!(
            lake.bars(&aapl, Interval::Day, "2025-01-02", "2025-01-02")
                .await
                .unwrap()[0]
                .close
                .raw(),
            9_000_000_000
        );
        assert_eq!(
            lake.bars(
                &"MSFT.US".parse().unwrap(),
                Interval::Day,
                "2025-01-02",
                "2025-01-02"
            )
            .await
            .unwrap()
            .len(),
            1,
            "other instruments survive"
        );

        // Wrong venue and bad dates are rejected up front.
        req.instruments = Some(["BTC-USD.CRYPTO".parse().unwrap()].into());
        assert!(req.validate().is_err());
        req.instruments = None;
        req.from = "2025-1-1".into();
        assert!(req.validate().is_err());
    }
}
