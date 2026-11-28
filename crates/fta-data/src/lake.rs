//! The server's local lake: Delta tables under `<data_dir>/lake`, queried with DataFusion
//! (`docs/design/03-data.md` §4.1). The server is the only writer of its own lake.

use crate::bars::{self, Interval, PARTITIONS};
use anyhow::{Context, Result, ensure};
use arrow::array::{Int64Array, RecordBatch};
use datafusion::prelude::{SessionContext, col, lit};
use deltalake::DeltaTable;
use deltalake::protocol::SaveMode;
use fta_core::{Bar, InstrumentId};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What one (interval, venue) holds.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Coverage {
    /// Bar interval.
    pub interval: String,
    /// Venue code.
    pub venue: String,
    /// First date.
    pub first: String,
    /// Last date.
    pub last: String,
    /// Number of dates.
    pub days: i64,
    /// Number of instruments.
    pub instruments: i64,
    /// Number of bars.
    pub bars: i64,
}

/// The local lake.
#[derive(Clone, Debug)]
pub struct Lake {
    root: PathBuf,
}

/// Only these characters reach a Delta predicate (they can't end a SQL string literal).
fn literal_safe(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b':' | b'.'))
}

impl Lake {
    /// The lake under `root` (created on first write).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Where `md.bars` lives.
    pub fn bars_path(&self) -> PathBuf {
        self.root.join("md").join("bars")
    }

    fn url(dir: &Path) -> Result<url::Url> {
        url::Url::from_directory_path(dir)
            .map_err(|()| anyhow::anyhow!("lake path {} is not absolute", dir.display()))
    }

    async fn open_bars(&self) -> Result<Option<DeltaTable>> {
        let dir = self.bars_path();
        if !dir.join("_delta_log").is_dir() {
            return Ok(None);
        }
        Ok(Some(
            deltalake::open_table(Self::url(&dir)?)
                .await
                .context("opening md.bars")?,
        ))
    }

    /// Replaces one day of one (interval, venue): see [`Lake::write_days`].
    pub async fn write_day(
        &self,
        batch: RecordBatch,
        interval: Interval,
        venue: &str,
        date: &str,
        only: Option<&BTreeSet<InstrumentId>>,
    ) -> Result<u64> {
        self.write_days(vec![batch], interval, venue, &[date.to_owned()], only)
            .await
    }

    /// Replaces some days of one (interval, venue) in **one commit**: every row of those
    /// partitions, or with `only`, just those instruments' rows (so a filtered backfill never
    /// deletes other instruments). `batches` must hold only those days. Returns the new version.
    pub async fn write_days(
        &self,
        batches: Vec<RecordBatch>,
        interval: Interval,
        venue: &str,
        dates: &[String],
        only: Option<&BTreeSet<InstrumentId>>,
    ) -> Result<u64> {
        ensure!(
            literal_safe(venue) && dates.iter().all(|d| literal_safe(d)),
            "invalid venue or date"
        );
        ensure!(!dates.is_empty(), "no dates to write");
        let dir = self.bars_path();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let table = DeltaTable::try_from_url(Self::url(&dir)?)
            .await
            .context("opening md.bars")?;
        let fresh = table.version().is_none();
        let mut predicate = format!(
            "\"interval\" = '{}' AND venue = '{venue}' AND date IN ('{}')",
            interval.name(),
            dates.join("', '")
        );
        if let Some(ids) = only {
            let list: Vec<String> = ids.iter().map(ToString::to_string).collect();
            ensure!(
                list.iter().all(|s| literal_safe(s)),
                "invalid instrument id"
            );
            if list.is_empty() {
                return Ok(table.version().unwrap_or(0));
            }
            predicate.push_str(&format!(" AND instrument_id IN ('{}')", list.join("', '")));
        }
        let mut write = table.write(batches).with_partition_columns(PARTITIONS);
        write = if fresh {
            write.with_save_mode(SaveMode::Append)
        } else {
            write
                .with_save_mode(SaveMode::Overwrite)
                .with_replace_where(predicate)
        };
        let table = write.await.context("writing md.bars")?;
        Ok(table.version().unwrap_or(0))
    }

    async fn session(&self) -> Result<Option<SessionContext>> {
        let Some(table) = self.open_bars().await? else {
            return Ok(None);
        };
        let ctx = SessionContext::new();
        table.update_datafusion_session(&ctx.state())?;
        ctx.register_table("bars", table.table_provider().await?)?;
        Ok(Some(ctx))
    }

    /// Bars of one instrument and interval with dates in `[from, to]`, oldest first.
    pub async fn bars(
        &self,
        instrument: &InstrumentId,
        interval: Interval,
        from: &str,
        to: &str,
    ) -> Result<Vec<Bar>> {
        let Some(ctx) = self.session().await? else {
            return Ok(Vec::new());
        };
        let df = ctx
            .table("bars")
            .await?
            .filter(
                col("interval")
                    .eq(lit(interval.name()))
                    .and(col("venue").eq(lit(instrument.venue().to_string())))
                    .and(col("instrument_id").eq(lit(instrument.to_string())))
                    .and(col("date").gt_eq(lit(from)))
                    .and(col("date").lt_eq(lit(to))),
            )?
            .select_columns(&[
                "instrument_id",
                "ts_event",
                "open",
                "high",
                "low",
                "close",
                "volume",
            ])?
            .sort(vec![col("ts_event").sort(true, false)])?;
        bars::from_batches(&df.collect().await?, interval)
    }

    /// What the lake holds, per (interval, venue).
    pub async fn coverage(&self) -> Result<Vec<Coverage>> {
        let Some(ctx) = self.session().await? else {
            return Ok(Vec::new());
        };
        let batches = ctx
            .sql(
                "SELECT \"interval\", venue, min(date) AS first, max(date) AS last, count(DISTINCT date) AS days, \
                 count(DISTINCT instrument_id) AS instruments, count(*) AS bars \
                 FROM bars GROUP BY \"interval\", venue ORDER BY \"interval\", venue",
            )
            .await?
            .collect()
            .await?;
        let mut out = Vec::new();
        for b in batches {
            let names = ["interval", "venue", "first", "last"];
            let s = |i: usize| bars::strings(&b, names[i]);
            let n = |i: usize| {
                b.column(i)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .context("int column")
            };
            let (interval, venue, first, last) = (s(0)?, s(1)?, s(2)?, s(3)?);
            let (days, instruments, bars) = (n(4)?, n(5)?, n(6)?);
            for r in 0..b.num_rows() {
                out.push(Coverage {
                    interval: interval.value(r).to_owned(),
                    venue: venue.value(r).to_owned(),
                    first: first.value(r).to_owned(),
                    last: last.value(r).to_owned(),
                    days: days.value(r),
                    instruments: instruments.value(r),
                    bars: bars.value(r),
                });
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bars::Row;

    fn row(id: &str, ts: i64, close: i64) -> Row {
        Row {
            instrument_id: id.parse().unwrap(),
            ts_event: ts,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1,
            trades: None,
            quality: 0,
        }
    }

    #[tokio::test]
    async fn writes_are_idempotent_and_filtered_writes_keep_other_instruments() {
        let tmp = tempfile::tempdir().unwrap();
        let lake = Lake::new(tmp.path());
        let aapl: InstrumentId = "AAPL.US".parse().unwrap();
        let day = |rows, d: &str| bars::to_batch(rows, Interval::Day, "US", d, "massive").unwrap();
        assert!(
            lake.bars(&aapl, Interval::Day, "2025-01-01", "2025-12-31")
                .await
                .unwrap()
                .is_empty()
        );

        lake.write_day(
            day(
                vec![row("AAPL.US", 1, 10), row("MSFT.US", 1, 20)],
                "2025-01-02",
            ),
            Interval::Day,
            "US",
            "2025-01-02",
            None,
        )
        .await
        .unwrap();
        lake.write_day(
            day(vec![row("AAPL.US", 2, 11)], "2025-01-03"),
            Interval::Day,
            "US",
            "2025-01-03",
            None,
        )
        .await
        .unwrap();
        // Re-writing a day replaces it (no duplicates).
        lake.write_day(
            day(
                vec![row("AAPL.US", 1, 12), row("MSFT.US", 1, 20)],
                "2025-01-02",
            ),
            Interval::Day,
            "US",
            "2025-01-02",
            None,
        )
        .await
        .unwrap();
        let bars = lake
            .bars(&aapl, Interval::Day, "2025-01-01", "2025-12-31")
            .await
            .unwrap();
        assert_eq!(
            bars.iter().map(|b| b.close.raw()).collect::<Vec<_>>(),
            [12, 11]
        );

        // A filtered write for AAPL leaves MSFT alone.
        let only: BTreeSet<InstrumentId> = [aapl.clone()].into();
        lake.write_day(
            day(vec![row("AAPL.US", 1, 13)], "2025-01-02"),
            Interval::Day,
            "US",
            "2025-01-02",
            Some(&only),
        )
        .await
        .unwrap();
        let msft = lake
            .bars(
                &"MSFT.US".parse().unwrap(),
                Interval::Day,
                "2025-01-02",
                "2025-01-02",
            )
            .await
            .unwrap();
        assert_eq!(msft.len(), 1);
        assert_eq!(
            lake.bars(&aapl, Interval::Day, "2025-01-02", "2025-01-02")
                .await
                .unwrap()[0]
                .close
                .raw(),
            13
        );

        let cov = lake.coverage().await.unwrap();
        assert_eq!(cov.len(), 1);
        assert_eq!(
            (
                cov[0].first.as_str(),
                cov[0].last.as_str(),
                cov[0].days,
                cov[0].instruments,
                cov[0].bars
            ),
            ("2025-01-02", "2025-01-03", 2, 2, 3)
        );
    }
}
