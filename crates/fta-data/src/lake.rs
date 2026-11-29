//! The server's local lake: Delta tables under `<data_dir>/lake`, queried with DataFusion
//! (`docs/design/03-data.md` §4.1). The server is the only writer of its own lake.
//!
//! `md.bars` is partitioned by `interval / venue / source / date`. Every write replaces a set of
//! (source, dates), optionally limited to some instruments, so providers that cover the same
//! instrument (Massive and Alpaca both publish `AAPL.US`) never overwrite each other. Reads take
//! one source: the one asked for, or the venue's preferred source ([`preferred_sources`]).

use crate::bars::{self, Interval, PARTITIONS};
use anyhow::{Context, Result, bail, ensure};
use arrow::array::{Int64Array, RecordBatch};
use datafusion::prelude::{SessionContext, col, lit};
use deltalake::DeltaTable;
use deltalake::protocol::SaveMode;
use fta_core::{Bar, InstrumentId};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What one (interval, venue, source) holds.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Coverage {
    /// Bar interval.
    pub interval: String,
    /// Venue code.
    pub venue: String,
    /// Provider.
    pub source: String,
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

/// Which source a read uses when several cover a venue, best first. Venues not listed have one
/// natural source (the exchange itself).
pub fn preferred_sources(venue: &str) -> &'static [&'static str] {
    match venue {
        // Both are the consolidated tape; Massive has the deeper history.
        "US" => &["massive", "alpaca", "databento"],
        _ => &[],
    }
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

/// What a write replaces.
#[derive(Clone, Debug)]
pub struct Replace<'a> {
    /// Bar interval.
    pub interval: Interval,
    /// Venue code.
    pub venue: &'a str,
    /// Provider.
    pub source: &'a str,
    /// Partition dates.
    pub dates: &'a [String],
    /// Only rows whose `ts_event` falls in one of these `[start, end)` spans (empty: the whole
    /// dates).
    pub spans: &'a [(i64, i64)],
    /// Only these instruments' rows (`None`: the whole partitions).
    pub only: Option<&'a BTreeSet<InstrumentId>>,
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

    async fn open_bars(&self, version: Option<u64>) -> Result<Option<DeltaTable>> {
        let dir = self.bars_path();
        if !dir.join("_delta_log").is_dir() {
            return Ok(None);
        }
        let url = Self::url(&dir)?;
        let table = match version {
            Some(v) => deltalake::open_table_with_version(url, v)
                .await
                .with_context(|| format!("opening md.bars at version {v}"))?,
            None => deltalake::open_table(url)
                .await
                .context("opening md.bars")?,
        };
        Ok(Some(table))
    }

    /// The current version of `md.bars` (`None` while empty). Datasets pin it.
    pub async fn version(&self) -> Result<Option<u64>> {
        Ok(self.open_bars(None).await?.and_then(|t| t.version()))
    }

    /// Replaces `r` with `batches` in **one commit**. `batches` must hold only rows inside `r`.
    /// Returns the new table version.
    pub async fn replace(&self, batches: Vec<RecordBatch>, r: &Replace<'_>) -> Result<u64> {
        ensure!(
            literal_safe(r.venue) && literal_safe(r.source),
            "invalid venue or source"
        );
        ensure!(
            !r.dates.is_empty() && r.dates.iter().all(|d| literal_safe(d)),
            "invalid or no dates"
        );
        let dir = self.bars_path();
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let table = DeltaTable::try_from_url(Self::url(&dir)?)
            .await
            .context("opening md.bars")?;
        let fresh = table.version().is_none();
        let mut predicate = format!(
            "\"interval\" = '{}' AND venue = '{}' AND source = '{}' AND date IN ('{}')",
            r.interval.name(),
            r.venue,
            r.source,
            r.dates.join("', '")
        );
        if !r.spans.is_empty() {
            let any: Vec<String> = r
                .spans
                .iter()
                .map(|(a, b)| format!("(ts_event >= {a} AND ts_event < {b})"))
                .collect();
            predicate.push_str(&format!(" AND ({})", any.join(" OR ")));
        }
        if let Some(ids) = r.only {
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

    /// A DataFusion session with `bars` and every indicator function registered (`None` while
    /// the lake is empty).
    pub async fn session(&self) -> Result<Option<SessionContext>> {
        self.session_at(None).await
    }

    /// Like [`Lake::session`], reading `md.bars` as of `version` (Delta time travel).
    pub async fn session_at(&self, version: Option<u64>) -> Result<Option<SessionContext>> {
        let Some(table) = self.open_bars(version).await? else {
            return Ok(None);
        };
        let ctx = SessionContext::new();
        crate::indicators_sql::register_all(&ctx);
        table.update_datafusion_session(&ctx.state())?;
        ctx.register_table("bars", table.table_provider().await?)?;
        Ok(Some(ctx))
    }

    /// The sources holding bars of this instrument and interval in range.
    pub async fn sources(
        &self,
        instrument: &InstrumentId,
        interval: Interval,
        from: &str,
        to: &str,
    ) -> Result<Vec<String>> {
        let Some(ctx) = self.session().await? else {
            return Ok(Vec::new());
        };
        let batches = ctx
            .table("bars")
            .await?
            .filter(Self::range(instrument, interval, from, to))?
            .select_columns(&["source"])?
            .distinct()?
            .collect()
            .await?;
        let mut out = Vec::new();
        for b in &batches {
            let s = bars::strings(b, "source")?;
            out.extend((0..b.num_rows()).map(|i| s.value(i).to_owned()));
        }
        out.sort();
        Ok(out)
    }

    fn range(
        instrument: &InstrumentId,
        interval: Interval,
        from: &str,
        to: &str,
    ) -> datafusion::prelude::Expr {
        col("interval")
            .eq(lit(interval.name()))
            .and(col("venue").eq(lit(instrument.venue().to_string())))
            .and(col("instrument_id").eq(lit(instrument.to_string())))
            .and(col("date").gt_eq(lit(from)))
            .and(col("date").lt_eq(lit(to)))
    }

    /// Picks the source a read uses: `source` if given (it must exist), else the venue's
    /// preferred one present, else the only (or alphabetically first) one.
    pub async fn pick_source(
        &self,
        instrument: &InstrumentId,
        interval: Interval,
        from: &str,
        to: &str,
        source: Option<&str>,
    ) -> Result<Option<String>> {
        let have = self.sources(instrument, interval, from, to).await?;
        if let Some(s) = source {
            if !have.iter().any(|h| h == s) {
                bail!(
                    "the lake has no {} bars for {instrument} from {s} in that range (sources: {})",
                    interval.name(),
                    if have.is_empty() {
                        "none".into()
                    } else {
                        have.join(", ")
                    }
                );
            }
            return Ok(Some(s.to_owned()));
        }
        let venue = instrument.venue().to_string();
        Ok(preferred_sources(&venue)
            .iter()
            .find(|p| have.iter().any(|h| h == *p))
            .map(|s| (*s).to_owned())
            .or_else(|| have.into_iter().next()))
    }

    /// Bars of one instrument and interval with dates in `[from, to]`, oldest first, from one
    /// source ([`Lake::pick_source`]).
    pub async fn bars(
        &self,
        instrument: &InstrumentId,
        interval: Interval,
        from: &str,
        to: &str,
        source: Option<&str>,
    ) -> Result<Vec<Bar>> {
        let Some(source) = self
            .pick_source(instrument, interval, from, to, source)
            .await?
        else {
            return Ok(Vec::new());
        };
        self.bars_at(instrument, interval, from, to, &source, None)
            .await
    }

    /// Bars of one instrument, interval and source, as of `version` of `md.bars` (`None`: now).
    pub async fn bars_at(
        &self,
        instrument: &InstrumentId,
        interval: Interval,
        from: &str,
        to: &str,
        source: &str,
        version: Option<u64>,
    ) -> Result<Vec<Bar>> {
        let Some(ctx) = self.session_at(version).await? else {
            return Ok(Vec::new());
        };
        let df = ctx
            .table("bars")
            .await?
            .filter(
                Self::range(instrument, interval, from, to)
                    .and(col("source").eq(lit(source.to_owned()))),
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

    /// Runs a **read-only** SQL query (DDL, DML and statements are refused, so a query can't
    /// create tables over arbitrary server files or change anything). Tables: `bars` (canonical,
    /// fixed-point) and `ohlcv` (the same with prices and volume as floats). Every indicator is a
    /// window function: `rsi(close, 14) OVER (PARTITION BY instrument_id ORDER BY ts_event)`.
    /// Returns `(columns, rows as a JSON array, row count)`, at most `limit` rows; the count is
    /// `limit + 1` when there were more.
    pub async fn query(&self, sql: &str, limit: usize) -> Result<(Vec<String>, String, u64)> {
        let Some(ctx) = self.session().await? else {
            bail!("the lake is empty (fta data sync …)");
        };
        let view = ctx
            .sql(
                "SELECT instrument_id, \"interval\", venue, source, date, ts_event, \
                 CAST(open AS DOUBLE) / 1e9 AS open, CAST(high AS DOUBLE) / 1e9 AS high, \
                 CAST(low AS DOUBLE) / 1e9 AS low, CAST(close AS DOUBLE) / 1e9 AS close, \
                 CAST(volume AS DOUBLE) / 1e9 AS volume, trades, quality FROM bars",
            )
            .await?;
        ctx.register_table("ohlcv", view.into_view())?;
        let opts = datafusion::execution::context::SQLOptions::new()
            .with_allow_ddl(false)
            .with_allow_dml(false)
            .with_allow_statements(false);
        let df = ctx.sql_with_options(sql, opts).await?;
        let columns: Vec<String> = df
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        let batches = df.limit(0, Some(limit + 1))?.collect().await?;
        let total: usize = batches.iter().map(RecordBatch::num_rows).sum();
        // Keep `limit` rows.
        let mut kept = Vec::new();
        let mut left = limit;
        for b in batches {
            if left == 0 {
                break;
            }
            let take = b.num_rows().min(left);
            kept.push(b.slice(0, take));
            left -= take;
        }
        let mut w = arrow::json::ArrayWriter::new(Vec::new());
        for b in &kept {
            w.write(b)?;
        }
        w.finish()?;
        let mut json = String::from_utf8(w.into_inner())?;
        if json.is_empty() {
            json = "[]".into();
        }
        Ok((columns, json, total as u64))
    }

    /// What the lake holds, per (interval, venue, source).
    pub async fn coverage(&self) -> Result<Vec<Coverage>> {
        let Some(ctx) = self.session().await? else {
            return Ok(Vec::new());
        };
        let batches = ctx
            .sql(
                "SELECT \"interval\", venue, source, min(date) AS first, max(date) AS last, count(DISTINCT date) AS days, \
                 count(DISTINCT instrument_id) AS instruments, count(*) AS bars \
                 FROM bars GROUP BY \"interval\", venue, source ORDER BY \"interval\", venue, source",
            )
            .await?
            .collect()
            .await?;
        let mut out = Vec::new();
        for b in batches {
            let names = ["interval", "venue", "source", "first", "last"];
            let s = |i: usize| bars::strings(&b, names[i]);
            let n = |i: usize| {
                b.column(i)
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .context("int column")
            };
            let (interval, venue, source, first, last) = (s(0)?, s(1)?, s(2)?, s(3)?, s(4)?);
            let (days, instruments, bars) = (n(5)?, n(6)?, n(7)?);
            for r in 0..b.num_rows() {
                out.push(Coverage {
                    interval: interval.value(r).to_owned(),
                    venue: venue.value(r).to_owned(),
                    source: source.value(r).to_owned(),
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

    async fn put(
        lake: &Lake,
        rows: Vec<Row>,
        source: &str,
        date: &str,
        only: Option<&BTreeSet<InstrumentId>>,
    ) {
        let b = bars::to_batch(rows, Interval::Day, "US", date, source).unwrap();
        let dates = [date.to_owned()];
        lake.replace(
            vec![b],
            &Replace {
                interval: Interval::Day,
                venue: "US",
                source,
                dates: &dates,
                spans: &[],
                only,
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn writes_are_idempotent_filtered_and_per_source() {
        let tmp = tempfile::tempdir().unwrap();
        let lake = Lake::new(tmp.path());
        let aapl: InstrumentId = "AAPL.US".parse().unwrap();
        let read = |src: Option<&'static str>| {
            let (lake, aapl) = (&lake, &aapl);
            async move {
                lake.bars(aapl, Interval::Day, "2025-01-01", "2025-12-31", src)
                    .await
                    .unwrap()
                    .iter()
                    .map(|b| b.close.raw())
                    .collect::<Vec<_>>()
            }
        };
        assert!(read(None).await.is_empty());

        put(
            &lake,
            vec![row("AAPL.US", 1, 10), row("MSFT.US", 1, 20)],
            "massive",
            "2025-01-02",
            None,
        )
        .await;
        put(
            &lake,
            vec![row("AAPL.US", 2, 11)],
            "massive",
            "2025-01-03",
            None,
        )
        .await;
        // Re-writing a day replaces it (no duplicates).
        put(
            &lake,
            vec![row("AAPL.US", 1, 12), row("MSFT.US", 1, 20)],
            "massive",
            "2025-01-02",
            None,
        )
        .await;
        assert_eq!(read(None).await, [12, 11]);

        // A filtered write for AAPL leaves MSFT alone.
        let only: BTreeSet<InstrumentId> = [aapl.clone()].into();
        put(
            &lake,
            vec![row("AAPL.US", 1, 13)],
            "massive",
            "2025-01-02",
            Some(&only),
        )
        .await;
        assert_eq!(
            lake.bars(
                &"MSFT.US".parse().unwrap(),
                Interval::Day,
                "2025-01-02",
                "2025-01-02",
                None
            )
            .await
            .unwrap()
            .len(),
            1
        );

        // Another source for the same instrument and day doesn't touch Massive's rows.
        put(
            &lake,
            vec![row("AAPL.US", 1, 99)],
            "alpaca",
            "2025-01-02",
            None,
        )
        .await;
        assert_eq!(read(None).await, [13, 11], "Massive is preferred for US");
        assert_eq!(read(Some("alpaca")).await, [99]);
        assert_eq!(
            lake.sources(&aapl, Interval::Day, "2025-01-01", "2025-12-31")
                .await
                .unwrap(),
            ["alpaca", "massive"]
        );
        assert!(
            lake.bars(
                &aapl,
                Interval::Day,
                "2025-01-01",
                "2025-12-31",
                Some("kraken")
            )
            .await
            .is_err()
        );

        // Read-only SQL with indicators.
        let (cols, rows, n) = lake
            .query("SELECT ts_event, close, sma(close, 2) OVER (PARTITION BY instrument_id ORDER BY ts_event) AS s FROM ohlcv WHERE instrument_id = 'AAPL.US' AND source = 'massive' ORDER BY ts_event", 10)
            .await
            .unwrap();
        assert_eq!(
            (cols, n),
            (vec!["ts_event".to_owned(), "close".into(), "s".into()], 2)
        );
        let v: serde_json::Value = serde_json::from_str(&rows).unwrap();
        assert_eq!(v[1]["s"], serde_json::json!((13e-9 + 11e-9) / 2.0));
        for bad in [
            "CREATE EXTERNAL TABLE x STORED AS CSV LOCATION '/etc/passwd'",
            "INSERT INTO bars SELECT * FROM bars",
            "SET datafusion.execution.batch_size = 1",
        ] {
            assert!(lake.query(bad, 10).await.is_err(), "{bad}");
        }
        let (_, _, n) = lake.query("SELECT * FROM bars", 1).await.unwrap();
        assert_eq!(n, 2, "limit + 1 signals more rows");

        let cov = lake.coverage().await.unwrap();
        assert_eq!(cov.len(), 2);
        let m = cov.iter().find(|c| c.source == "massive").unwrap();
        assert_eq!(
            (
                m.first.as_str(),
                m.last.as_str(),
                m.days,
                m.instruments,
                m.bars
            ),
            ("2025-01-02", "2025-01-03", 2, 2, 3)
        );
    }
}
