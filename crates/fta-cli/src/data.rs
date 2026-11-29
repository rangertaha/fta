//! `fta data …`: historical-data providers, backfill into the server's lake, coverage and bars.

use crate::Target;
use crate::rpc::{self, status_err};
use anyhow::Result;
use clap::Subcommand;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::data_service_client::DataServiceClient;
use serde_json::{Value, json};
use std::process::ExitCode;
use std::time::Duration;

/// Data commands.
#[derive(Subcommand, Debug)]
pub enum DataCmd {
    /// List providers, their datasets, and whether credentials are configured.
    Providers,
    /// Backfill a provider's dataset into this server's lake (resumable; re-runs skip covered days).
    Sync {
        /// Provider (massive).
        provider: String,
        /// Dataset, e.g. stocks-day, stocks-minute, crypto-day, crypto-minute (see `fta data providers`).
        dataset: String,
        /// First date, YYYY-MM-DD.
        #[arg(long)]
        from: String,
        /// Last date, YYYY-MM-DD (default: today).
        #[arg(long)]
        to: Option<String>,
        /// Only these instruments, e.g. AAPL.US,MSFT.US or BTC-USD.CRYPTO (default: all).
        #[arg(long, value_delimiter = ',')]
        instruments: Vec<String>,
        /// Re-import days that are already covered.
        #[arg(long)]
        force: bool,
        /// Return as soon as the job is queued instead of following its progress.
        #[arg(long)]
        detach: bool,
    },
    /// Backfill jobs, newest first.
    Jobs {
        /// Number of jobs.
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: u32,
    },
    /// Cancel a queued or running backfill job.
    Cancel {
        /// Job id.
        id: String,
    },
    /// What the lake holds, per interval and venue.
    Coverage,
    /// Show bars from the lake.
    Bars {
        /// Instrument, e.g. AAPL.US.
        instrument: String,
        /// Interval: 1m, 1h or 1d.
        #[arg(default_value = "1d")]
        interval: String,
        /// First date, YYYY-MM-DD.
        #[arg(long)]
        from: Option<String>,
        /// Last date, YYYY-MM-DD.
        #[arg(long)]
        to: Option<String>,
        /// The most recent N bars in range.
        #[arg(long, short = 'n', default_value_t = 20)]
        limit: u32,
        /// A specific source (provider); default: the venue's preferred one.
        #[arg(long)]
        source: Option<String>,
        /// Indicator columns, e.g. --ind rsi:14 --ind bbands:20:2:2 (repeatable; see `fta data indicators`).
        #[arg(long = "ind")]
        indicators: Vec<String>,
    },
    /// The indicator catalog (307 indicators; parameters and defaults).
    Indicators {
        /// Only names containing this.
        search: Option<String>,
        /// Only this group (overlap, momentum, volatility, volume, statistic, cycle, candlestick, …).
        #[arg(long)]
        group: Option<String>,
    },
    /// Pin a lake selection as a named, versioned dataset (reproducible backtests:
    /// `fta test … --dataset dataset:<name>`). Pinning again with new data makes the next number.
    Pin {
        /// Dataset name.
        name: String,
        /// lake:<SYMBOL.VENUE>:<1m|1h|1d>:<from>..<to>[@source]
        spec: String,
    },
    /// Split a pinned dataset into train / val / test periods (once). The test period is a locked
    /// holdout: only `fta test --gate` reads it, and every read is counted.
    Split {
        /// name[@n] (default: the latest pin).
        dataset: String,
        /// Train period, from..to.
        #[arg(long)]
        train: String,
        /// Validation period, from..to.
        #[arg(long)]
        val: String,
        /// Test (holdout) period, from..to.
        #[arg(long)]
        test: String,
        /// Whole days left out between periods.
        #[arg(long, default_value_t = 0)]
        embargo_days: u32,
    },
    /// Pinned datasets, newest number first.
    Datasets {
        /// Only this name.
        name: Option<String>,
    },
    /// Read-only SQL over the lake: tables `bars` (fixed-point) and `ohlcv` (floats); indicators are
    /// window functions, e.g. `rsi(close, 14) OVER (PARTITION BY instrument_id ORDER BY ts_event)`.
    Query {
        /// The SQL.
        sql: String,
        /// Maximum rows.
        #[arg(long, short = 'n', default_value_t = 100)]
        limit: u32,
    },
}

/// A job as JSON (CLI `--json` and MCP share this shape).
pub fn job_json(j: &pb::SyncJob) -> Value {
    let r = j.request.clone().unwrap_or_default();
    json!({
        "id": j.id, "state": j.state, "error": j.error,
        "provider": r.provider, "dataset": r.dataset, "from": r.from, "to": r.to,
        "instruments": r.instruments, "force": r.force,
        "files_total": j.files_total, "files_done": j.files_done, "files_skipped": j.files_skipped,
        "bars": j.bars, "rejected": j.rejected, "bytes": j.bytes, "current": j.current,
        "created_by": j.created_by,
    })
}

/// Coverage as JSON.
pub fn coverage_json(c: &[pb::CoverageEntry]) -> Value {
    json!({ "coverage": c.iter().map(|e| json!({
        "interval": e.interval, "venue": e.venue, "source": e.source, "first": e.first, "last": e.last,
        "days": e.days, "instruments": e.instruments, "bars": e.bars,
    })).collect::<Vec<_>>() })
}

/// Bars as JSON (decimal strings for prices, like everywhere else).
pub fn bars_json(instrument: &str, interval: &str, r: &pb::BarsResponse) -> Value {
    let d = |v: i64| fta_core::Price::from_raw(v).to_string();
    json!({
        "instrument_id": instrument, "interval": interval, "source": r.source, "total": r.total,
        "bars": r.bars.iter().map(|b| json!({
            "ts_event_ns": b.ts_event_ns, "open": d(b.open), "high": d(b.high), "low": d(b.low),
            "close": d(b.close), "volume": fta_core::Qty::from_raw(b.volume).to_string(),
            "indicators": r.columns.iter().zip(&b.values).map(|(c, v)| (c.clone(), if v.is_finite() { json!(v) } else { Value::Null })).collect::<serde_json::Map<_, _>>(),
        })).collect::<Vec<_>>(),
    })
}

/// A pinned dataset as JSON.
pub fn pinned_json(d: &pb::PinnedDataset) -> Value {
    json!({
        "dataset": format!("dataset:{}@{}", d.name, d.number), "name": d.name, "number": d.number, "spec": d.spec,
        "source": d.source, "lake_version": d.lake_version, "bars": d.bars, "hash": d.hash,
        "created_by": d.created_by, "unchanged": d.unchanged,
        "splits": d.train.as_ref().map(|t| json!({
            "train": format!("{}..{}", t.from, t.to),
            "val": d.val.as_ref().map(|x| format!("{}..{}", x.from, x.to)),
            "test": d.test.as_ref().map(|x| format!("{}..{}", x.from, x.to)),
            "embargo_days": d.embargo_days,
        })),
        "holdout_reads": d.holdout_reads,
    })
}

/// The indicator catalog as JSON.
pub fn indicators_json(list: &[pb::IndicatorInfo]) -> Value {
    json!({ "indicators": list.iter().map(|i| json!({
        "name": i.name, "group": i.group, "description": i.description, "inputs": i.inputs,
        "params": i.params.iter().map(|p| json!({ "name": p.name, "default": p.default })).collect::<Vec<_>>(),
        "outputs": i.outputs, "lookahead": i.lookahead,
    })).collect::<Vec<_>>(), "count": list.len() })
}

/// Today's UTC date.
#[allow(clippy::disallowed_methods)] // A default for a user-facing flag, not trading logic.
pub fn today() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = civil(secs);
    format!("{y:04}-{m:02}-{d:02}")
}

/// A UTC timestamp (ns) as `YYYY-MM-DD HH:MM`.
pub fn utc(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let (y, m, d) = civil(secs);
    let tod = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        tod / 3_600,
        tod % 3_600 / 60
    )
}

/// Civil date from Unix seconds (Howard Hinnant's days-to-civil).
fn civil(secs: i64) -> (i64, i64, i64) {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn mib(b: u64) -> String {
    format!("{:.1} MiB", b as f64 / 1_048_576.0)
}

fn line(j: &pb::SyncJob) -> String {
    let r = j.request.clone().unwrap_or_default();
    let what = if r.instruments.is_empty() {
        "all instruments".to_owned()
    } else {
        r.instruments.join(",")
    };
    format!(
        "{} {:<9} {} {} {}..{} ({what}) · files {}/{} (+{} skipped) · {} bars · {}{}",
        j.id,
        j.state,
        r.provider,
        r.dataset,
        r.from,
        r.to,
        j.files_done,
        j.files_total.saturating_sub(j.files_skipped),
        j.files_skipped,
        j.bars,
        mib(j.bytes),
        if j.error.is_empty() {
            String::new()
        } else {
            format!(" · error: {}", j.error)
        }
    )
}

/// `fta data …`.
pub async fn run(cmd: DataCmd, t: &Target) -> Result<ExitCode> {
    let (ch, b) = rpc::connect(t).await?;
    let mut c = DataServiceClient::with_interceptor(ch, b);
    match cmd {
        DataCmd::Providers => {
            let ps = c
                .providers(pb::ProvidersRequest {})
                .await
                .map_err(status_err)?
                .into_inner()
                .providers;
            if t.json {
                println!(
                    "{}",
                    json!({ "providers": ps.iter().map(|p| json!({
                        "name": p.name, "configured": p.configured, "endpoint": p.endpoint,
                        "datasets": p.datasets.iter().map(|d| json!({ "name": d.name, "interval": d.interval, "venue": d.venue, "source": d.source })).collect::<Vec<_>>(),
                    })).collect::<Vec<_>>() })
                );
            } else {
                for p in &ps {
                    let creds = if p.credentials.is_empty() {
                        "no credentials needed"
                    } else if p.configured {
                        "credentials configured"
                    } else {
                        "credentials MISSING"
                    };
                    println!("{}: {} ({}, {creds})", p.name, p.description, p.endpoint);
                    for d in &p.datasets {
                        println!(
                            "  {:<16} {:<3} *.{:<9}{}",
                            d.name,
                            d.interval,
                            d.venue,
                            if d.needs_instruments {
                                "needs --instruments"
                            } else {
                                ""
                            }
                        );
                    }
                    if !p.configured && !p.credentials.is_empty() {
                        println!("  store the credentials (human owner, vault unsealed):");
                        for c in &p.credentials {
                            println!("    fta secret put {c} --stdin");
                        }
                    }
                    println!();
                }
            }
        }
        DataCmd::Sync {
            provider,
            dataset,
            from,
            to,
            instruments,
            force,
            detach,
        } => {
            let job = c
                .sync(pb::SyncRequest {
                    provider,
                    dataset,
                    from,
                    to: to.unwrap_or_else(today),
                    instruments,
                    force,
                })
                .await
                .map_err(status_err)?
                .into_inner();
            if detach {
                if t.json {
                    println!("{}", job_json(&job));
                } else {
                    println!("{}", line(&job));
                }
                return Ok(ExitCode::SUCCESS);
            }
            // Follow the job until it ends.
            let mut last = String::new();
            loop {
                let jobs = c
                    .jobs(pb::JobsRequest { limit: 200 })
                    .await
                    .map_err(status_err)?
                    .into_inner()
                    .jobs;
                let Some(j) = jobs.into_iter().find(|j| j.id == job.id) else {
                    anyhow::bail!("job {} disappeared", job.id);
                };
                let l = line(&j);
                if !t.json && l != last {
                    eprintln!("{l}");
                    last = l;
                }
                if matches!(j.state.as_str(), "done" | "failed" | "cancelled") {
                    if t.json {
                        println!("{}", job_json(&j));
                    }
                    return Ok(if j.state == "done" {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    });
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
        DataCmd::Jobs { limit } => {
            let jobs = c
                .jobs(pb::JobsRequest { limit })
                .await
                .map_err(status_err)?
                .into_inner()
                .jobs;
            if t.json {
                println!(
                    "{}",
                    json!({ "jobs": jobs.iter().map(job_json).collect::<Vec<_>>() })
                );
            } else if jobs.is_empty() {
                println!("no backfill jobs (fta data sync massive stocks-day --from 2024-01-01)");
            } else {
                for j in &jobs {
                    println!("{}", line(j));
                }
            }
        }
        DataCmd::Cancel { id } => {
            let j = c
                .cancel_job(pb::CancelJobRequest { id })
                .await
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!("{}", job_json(&j));
            } else {
                println!("cancelling {}", j.id);
            }
        }
        DataCmd::Coverage => {
            let e = c
                .coverage(pb::CoverageRequest {})
                .await
                .map_err(status_err)?
                .into_inner()
                .entries;
            if t.json {
                println!("{}", coverage_json(&e));
            } else if e.is_empty() {
                println!("the lake is empty (fta data sync …)");
            } else {
                println!(
                    "{:<4} {:<8} {:<10} {:<10} {:<10} {:>6} {:>11} {:>12}",
                    "INT", "VENUE", "SOURCE", "FIRST", "LAST", "DAYS", "INSTRUMENTS", "BARS"
                );
                for x in &e {
                    println!(
                        "{:<4} {:<8} {:<10} {:<10} {:<10} {:>6} {:>11} {:>12}",
                        x.interval,
                        x.venue,
                        x.source,
                        x.first,
                        x.last,
                        x.days,
                        x.instruments,
                        x.bars
                    );
                }
            }
        }
        DataCmd::Bars {
            instrument,
            interval,
            from,
            to,
            limit,
            source,
            indicators,
        } => {
            let r = c
                .bars(pb::BarsRequest {
                    instrument_id: instrument.clone(),
                    interval: interval.clone(),
                    from: from.unwrap_or_default(),
                    to: to.unwrap_or_default(),
                    limit,
                    source: source.unwrap_or_default(),
                    indicators,
                })
                .await
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!("{}", bars_json(&instrument, &interval, &r));
            } else {
                let d = |v: i64| fta_core::Price::from_raw(v).to_string();
                println!(
                    "{instrument} {interval} from {}: {} bars in range, showing {}",
                    r.source,
                    r.total,
                    r.bars.len()
                );
                let mut head = format!(
                    "{:<17} {:>12} {:>12} {:>12} {:>12} {:>16}",
                    "OPEN TIME (UTC)", "OPEN", "HIGH", "LOW", "CLOSE", "VOLUME"
                );
                for c in &r.columns {
                    head.push_str(&format!(" {c:>16}"));
                }
                println!("{head}");
                for b in &r.bars {
                    let mut line = format!(
                        "{:<17} {:>12} {:>12} {:>12} {:>12} {:>16}",
                        utc(b.ts_event_ns),
                        d(b.open),
                        d(b.high),
                        d(b.low),
                        d(b.close),
                        fta_core::Qty::from_raw(b.volume)
                    );
                    for v in &b.values {
                        line.push_str(&if v.is_finite() {
                            format!(" {v:>16.4}")
                        } else {
                            format!(" {:>16}", "-")
                        });
                    }
                    println!("{line}");
                }
            }
        }
        DataCmd::Indicators { search, group } => {
            let list = c
                .indicators(pb::IndicatorsRequest {
                    group: group.unwrap_or_default(),
                    search: search.unwrap_or_default(),
                })
                .await
                .map_err(status_err)?
                .into_inner()
                .indicators;
            if t.json {
                println!("{}", indicators_json(&list));
            } else {
                for i in &list {
                    let params: Vec<String> = i
                        .params
                        .iter()
                        .map(|p| format!("{}={}", p.name, p.default))
                        .collect();
                    let outs = if i.outputs.len() > 1 {
                        format!(" -> {}", i.outputs.join(", "))
                    } else {
                        String::new()
                    };
                    let warn = if i.lookahead {
                        "  [look-ahead in textbook form; served causal]"
                    } else {
                        ""
                    };
                    println!(
                        "{:<12} {:<11} {}({}){outs}  {}{warn}",
                        i.name,
                        i.group,
                        i.name,
                        i.inputs
                            .iter()
                            .cloned()
                            .chain(params)
                            .collect::<Vec<_>>()
                            .join(", "),
                        i.description
                    );
                }
                println!(
                    "\n{} indicators. Use: fta data bars AAPL.US 1d --ind rsi:14 --ind bbands:20:2:2",
                    list.len()
                );
            }
        }
        DataCmd::Pin { name, spec } => {
            let d = c
                .create_dataset(pb::CreateDatasetRequest { name, spec })
                .await
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!("{}", pinned_json(&d));
            } else if d.unchanged {
                println!(
                    "dataset:{}@{} already holds exactly this data ({})",
                    d.name,
                    d.number,
                    &d.hash[..12]
                );
            } else {
                println!(
                    "pinned dataset:{}@{}: {} bars from {} at lake version {} ({})",
                    d.name,
                    d.number,
                    d.bars,
                    d.source,
                    d.lake_version,
                    &d.hash[..12]
                );
                println!(
                    "  fta test <agent> --dataset dataset:{}@{}",
                    d.name, d.number
                );
            }
        }
        DataCmd::Split {
            dataset,
            train,
            val,
            test,
            embargo_days,
        } => {
            let (name, number) = match dataset.trim_start_matches("dataset:").split_once('@') {
                Some((n, v)) => (
                    n.to_owned(),
                    v.parse()
                        .map_err(|_| anyhow::anyhow!("bad dataset number in {dataset:?}"))?,
                ),
                None => (dataset.trim_start_matches("dataset:").to_owned(), 0),
            };
            let range = |s: &str| -> Result<pb::DateRange> {
                let (a, b) = s
                    .split_once("..")
                    .ok_or_else(|| anyhow::anyhow!("periods are from..to (got {s:?})"))?;
                Ok(pb::DateRange {
                    from: a.to_owned(),
                    to: b.to_owned(),
                })
            };
            let d = c
                .split_dataset(pb::SplitDatasetRequest {
                    name,
                    number,
                    train: Some(range(&train)?),
                    val: Some(range(&val)?),
                    test: Some(range(&test)?),
                    embargo_days,
                })
                .await
                .map_err(status_err)?
                .into_inner();
            if t.json {
                println!("{}", pinned_json(&d));
            } else {
                println!(
                    "split dataset:{}@{}: train {train}, val {val}, test {test} (locked holdout), embargo {embargo_days} day(s)",
                    d.name, d.number
                );
                println!(
                    "  fta test <agent> --dataset dataset:{}@{}#train  (or #val)",
                    d.name, d.number
                );
                println!(
                    "  fta test <agent> --gate --dataset dataset:{}@{}#test   (counted)",
                    d.name, d.number
                );
            }
        }
        DataCmd::Datasets { name } => {
            let ds = c
                .datasets(pb::DatasetsRequest {
                    name: name.unwrap_or_default(),
                })
                .await
                .map_err(status_err)?
                .into_inner()
                .datasets;
            if t.json {
                println!(
                    "{}",
                    json!({ "datasets": ds.iter().map(pinned_json).collect::<Vec<_>>() })
                );
            } else if ds.is_empty() {
                println!("no pinned datasets (fta data pin <name> lake:…)");
            } else {
                for d in &ds {
                    println!(
                        "dataset:{}@{:<4} {:>8} bars  {:<10} v{:<5} {}  {}",
                        d.name,
                        d.number,
                        d.bars,
                        d.source,
                        d.lake_version,
                        &d.hash[..12],
                        d.spec
                    );
                }
            }
        }
        DataCmd::Query { sql, limit } => {
            let r = c
                .query(pb::QueryRequest { sql, limit })
                .await
                .map_err(status_err)?
                .into_inner();
            let rows: Value = serde_json::from_str(&r.rows_json).unwrap_or(Value::Null);
            if t.json {
                println!(
                    "{}",
                    json!({ "columns": r.columns, "rows": rows, "truncated": r.total > u64::from(limit) })
                );
            } else {
                println!("{}", r.columns.join("\t"));
                for row in rows.as_array().into_iter().flatten() {
                    let cells: Vec<String> = r
                        .columns
                        .iter()
                        .map(|c| match &row[c] {
                            Value::Null => "-".into(),
                            Value::String(s) => s.clone(),
                            v => v.to_string(),
                        })
                        .collect();
                    println!("{}", cells.join("\t"));
                }
                if r.total > u64::from(limit) {
                    eprintln!("(more rows; raise --limit)");
                }
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    #[test]
    fn today_is_a_date() {
        let d = super::today();
        assert_eq!(d.len(), 10);
        assert!(d.as_str() > "2026-01-01");
        assert_eq!(super::utc(1_735_776_000_000_000_000), "2025-01-02 00:00");
        assert_eq!(super::utc(0), "1970-01-01 00:00");
    }
}
