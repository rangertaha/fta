//! Historical data on this server: providers, backfill jobs and the local lake
//! (`docs/design/03-data.md` §4). Backfill runs here, on the developer's own server; the lake
//! lives under `<data_dir>/lake` and this server is its only writer.
//!
//! - Jobs run one at a time in the background (each with bounded download concurrency) and are
//!   persisted: a job that was queued or running when the server stopped resumes on start, and
//!   day-level checkpoints make the resume lossless (`fta_data::sync`).
//! - Massive credentials are read from the vault (`providers/massive/s3-access-key`,
//!   `providers/massive/s3-secret-key`), so the vault must be unsealed while a job downloads.
//!   `FTA_MASSIVE_ENDPOINT` (default `https://files.massive.com`; `file:///dir` for a local
//!   mirror) and `FTA_MASSIVE_BUCKET` select the source.

use crate::identity::Identity;
use crate::vault::Vault;
use fta_core::InstrumentId;
use fta_data::bars::Interval;
use fta_data::lake::Lake;
use fta_data::massive::{self, Credentials, FlatFiles};
use fta_data::sync::{self, Progress};
use fta_engine::audit::Outcome;
use fta_engine::auth::Op;
use fta_rpc::api::v1 as pb;
use fta_rpc::api::v1::data_service_server::DataService;
use fta_spi::ports::{Clock, KvStore};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tonic::{Request, Response, Status};

const JOB: &str = "data/job/";
const ACCESS_KEY: &str = "providers/massive/s3-access-key";
const SECRET_KEY: &str = "providers/massive/s3-secret-key";
/// Concurrent downloads per job (Massive's flat files tolerate a handful).
const CONCURRENCY: usize = 4;

fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

fn endpoint() -> (String, String) {
    let env = |k: &str, d: &str| {
        std::env::var(k)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| d.to_owned())
    };
    (
        env("FTA_MASSIVE_ENDPOINT", massive::DEFAULT_ENDPOINT),
        env("FTA_MASSIVE_BUCKET", massive::DEFAULT_BUCKET),
    )
}

/// Parses `lake:<instrument>:<interval>:<from>..<to>`, e.g. `lake:AAPL.US:1d:2024-01-01..2024-12-31`.
pub fn parse_lake_dataset(spec: &str) -> Result<(InstrumentId, Interval, String, String), Status> {
    let bad = || {
        Status::invalid_argument(format!(
            "bad lake dataset {spec:?}: use lake:<SYMBOL.VENUE>:<1m|1h|1d>:<from>..<to>"
        ))
    };
    let rest = spec.strip_prefix("lake:").ok_or_else(bad)?;
    let (rest, range) = rest.rsplit_once(':').ok_or_else(bad)?;
    let (instrument, interval) = rest.rsplit_once(':').ok_or_else(bad)?;
    let (from, to) = range.split_once("..").ok_or_else(bad)?;
    let id: InstrumentId = instrument.parse().map_err(|_| bad())?;
    let interval: Interval = interval.parse().map_err(|_| bad())?;
    Ok((id, interval, from.to_owned(), to.to_owned()))
}

/// Resolves a dataset name to bars: synthetic sets, or `lake:…` from this server's lake.
pub async fn resolve(data_dir: &Path, name: &str) -> Result<(String, Vec<fta_core::Bar>), Status> {
    if !name.starts_with("lake:") {
        return crate::runs::dataset(name);
    }
    let (id, interval, from, to) = parse_lake_dataset(name)?;
    let bars = Lake::new(data_dir.join("lake"))
        .bars(&id, interval, &from, &to)
        .await
        .map_err(|e| Status::internal(format!("reading the lake: {e:#}")))?;
    if bars.is_empty() {
        return Err(Status::failed_precondition(format!(
            "the lake has no {} bars for {id} between {from} and {to}; backfill first (fta data sync)",
            interval.name()
        )));
    }
    Ok((name.to_owned(), bars))
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct StoredJob {
    id: String,
    provider: String,
    dataset: String,
    from: String,
    to: String,
    instruments: Vec<String>,
    force: bool,
    state: String,
    error: String,
    created_by: String,
    created_at_ns: i64,
    #[serde(default)]
    progress: Option<serde_json::Value>,
}

struct Live {
    progress: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
}

/// Backfill jobs and the lake.
pub struct Data<K: KvStore, C: Clock> {
    id: Arc<Identity<K, C>>,
    kv: Arc<K>,
    vault: Arc<Vault<K, C>>,
    lake: Lake,
    live: Mutex<HashMap<String, Live>>,
    wake: Notify,
}

impl<K: KvStore + 'static, C: Clock + 'static> Data<K, C> {
    /// The data service for `data_dir`.
    pub fn new(
        id: Arc<Identity<K, C>>,
        kv: Arc<K>,
        vault: Arc<Vault<K, C>>,
        data_dir: &Path,
    ) -> Self {
        Self {
            id,
            kv,
            vault,
            lake: Lake::new(data_dir.join("lake")),
            live: Mutex::new(HashMap::new()),
            wake: Notify::new(),
        }
    }

    /// The lake directory.
    pub fn lake_dir(&self) -> PathBuf {
        self.lake.bars_path()
    }

    async fn jobs(&self) -> Result<Vec<StoredJob>, Status> {
        let mut jobs: Vec<StoredJob> = self
            .kv
            .scan_prefix(JOB.as_bytes())
            .await
            .map_err(store_err)?
            .into_iter()
            .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
            .collect();
        jobs.sort_by(|a, b| b.id.cmp(&a.id));
        Ok(jobs)
    }

    async fn save(&self, job: &StoredJob) -> Result<(), Status> {
        self.kv
            .put(
                format!("{JOB}{}", job.id).as_bytes(),
                &serde_json::to_vec(job).map_err(store_err)?,
            )
            .await
            .map_err(store_err)
    }

    async fn credentials(&self) -> Result<Option<Credentials>, Status> {
        let read = |p: &'static str| async move {
            self.vault
                .load_internal(p)
                .await
                .map(|v| v.map(|s| String::from_utf8_lossy(s.expose()).trim().to_owned()))
        };
        match (read(ACCESS_KEY).await?, read(SECRET_KEY).await?) {
            (Some(access_key), Some(secret_key)) => Ok(Some(Credentials {
                access_key,
                secret_key,
            })),
            _ => Ok(None),
        }
    }

    /// The worker: runs queued jobs one at a time, oldest first. Jobs left `running` by a
    /// previous server process are resumed.
    pub async fn worker(self: Arc<Self>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
        // A cancel that was in flight when the previous server process stopped.
        if let Ok(jobs) = self.jobs().await {
            for mut j in jobs.into_iter().filter(|j| j.state == "cancelling") {
                j.state = "cancelled".into();
                let _ = self.save(&j).await;
            }
        }
        loop {
            let next = match self.jobs().await {
                Ok(jobs) => jobs
                    .into_iter()
                    .rev()
                    .find(|j| j.state == "queued" || j.state == "running"),
                Err(e) => {
                    tracing::error!(error = %e.message(), "listing backfill jobs");
                    None
                }
            };
            match next {
                Some(job) => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    let watch_cancel = cancel.clone();
                    let mut sd = shutdown.clone();
                    let stop = tokio::spawn(async move {
                        let _ = sd.wait_for(|s| *s).await;
                        watch_cancel.store(true, Ordering::Relaxed);
                    });
                    self.run_job(job, cancel).await;
                    stop.abort();
                    if *shutdown.borrow() {
                        return;
                    }
                }
                None => {
                    tokio::select! {
                        _ = self.wake.notified() => {}
                        _ = shutdown.wait_for(|s| *s) => return,
                    }
                }
            }
        }
    }

    async fn run_job(&self, mut job: StoredJob, cancel: Arc<AtomicBool>) {
        let progress = Arc::new(Mutex::new(Progress::default()));
        if let Ok(mut l) = self.live.lock() {
            l.insert(
                job.id.clone(),
                Live {
                    progress: progress.clone(),
                    cancel: cancel.clone(),
                },
            );
        }
        job.state = "running".into();
        let _ = self.save(&job).await;
        tracing::info!(job = %job.id, dataset = %job.dataset, from = %job.from, to = %job.to, "backfill started");
        let result = async {
            let dataset = massive::dataset(&job.dataset).map_err(|e| e.to_string())?;
            let instruments = if job.instruments.is_empty() {
                None
            } else {
                Some(
                    job.instruments
                        .iter()
                        .map(|s| s.parse::<InstrumentId>().map_err(|e| e.to_string()))
                        .collect::<Result<BTreeSet<_>, _>>()?,
                )
            };
            let (endpoint, bucket) = endpoint();
            let creds = if endpoint.starts_with("file://") {
                None
            } else {
                self.credentials()
                    .await
                    .map_err(|s| s.message().to_owned())?
            };
            let source =
                FlatFiles::connect(&endpoint, &bucket, creds).map_err(|e| format!("{e:#}"))?;
            let req = sync::Request {
                dataset,
                from: job.from.clone(),
                to: job.to.clone(),
                instruments,
                force: job.force,
            };
            sync::run(
                &source,
                &self.lake,
                self.kv.as_ref(),
                &req,
                CONCURRENCY,
                &progress,
                &cancel,
            )
            .await
            .map_err(|e| format!("{e:#}"))
        }
        .await;
        let shutting_down = cancel.load(Ordering::Relaxed) && !self.cancelled(&job.id).await;
        job.progress = progress
            .lock()
            .ok()
            .and_then(|p| serde_json::to_value(&*p).ok());
        match result {
            Ok(()) => job.state = "done".into(),
            // Server shutdown: leave it `running` so the next start resumes it.
            Err(_) if shutting_down => {}
            Err(_) if cancel.load(Ordering::Relaxed) => job.state = "cancelled".into(),
            Err(e) => {
                tracing::warn!(job = %job.id, error = %e, "backfill failed");
                job.state = "failed".into();
                job.error = e;
            }
        }
        let _ = self.save(&job).await;
        let outcome = if job.state == "done" {
            Outcome::Allowed
        } else {
            Outcome::Failed
        };
        let _ = self
            .id
            .record(
                "data",
                "data.sync.finish",
                outcome,
                &format!("{} {} {}", job.id, job.dataset, job.state),
            )
            .await;
        if let Ok(mut l) = self.live.lock() {
            l.remove(&job.id);
        }
    }

    async fn cancelled(&self, id: &str) -> bool {
        matches!(self.kv.get(format!("{JOB}{id}").as_bytes()).await, Ok(Some(v)) if serde_json::from_slice::<StoredJob>(&v).is_ok_and(|j| j.state == "cancelling"))
    }

    fn view(&self, j: &StoredJob) -> pb::SyncJob {
        let live = self.live.lock().ok().and_then(|l| {
            l.get(&j.id)
                .and_then(|x| x.progress.lock().ok().map(|p| p.clone()))
        });
        let p = live
            .or_else(|| {
                j.progress
                    .clone()
                    .and_then(|v| serde_json::from_value(v).ok())
            })
            .unwrap_or_default();
        pb::SyncJob {
            id: j.id.clone(),
            request: Some(pb::SyncRequest {
                provider: j.provider.clone(),
                dataset: j.dataset.clone(),
                from: j.from.clone(),
                to: j.to.clone(),
                instruments: j.instruments.clone(),
                force: j.force,
            }),
            state: if j.state == "cancelling" {
                "running".into()
            } else {
                j.state.clone()
            },
            error: j.error.clone(),
            files_total: p.files_total,
            files_done: p.files_done,
            files_skipped: p.files_skipped,
            bars: p.bars,
            rejected: p.rejected,
            bytes: p.bytes,
            current: p.current,
            created_by: j.created_by.clone(),
            created_at_ns: j.created_at_ns,
        }
    }
}

/// The gRPC face of [`Data`].
pub struct DataApi<K: KvStore, C: Clock>(pub Arc<Data<K, C>>);

impl<K: KvStore, C: Clock> Clone for DataApi<K, C> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[tonic::async_trait]
impl<K: KvStore + 'static, C: Clock + 'static> DataService for DataApi<K, C> {
    async fn providers(
        &self,
        req: Request<pb::ProvidersRequest>,
    ) -> Result<Response<pb::ProvidersResponse>, Status> {
        let d = &self.0;
        d.id.authorize(&req, Op::DataRead).await?;
        let (endpoint, _) = endpoint();
        let configured =
            endpoint.starts_with("file://") || d.credentials().await.ok().flatten().is_some();
        let datasets = massive::DATASETS
            .iter()
            .map(|ds| pb::DatasetInfo {
                name: ds.name.into(),
                interval: ds.interval.name().into(),
                venue: ds.asset.venue().into(),
                source: ds.prefix.into(),
            })
            .collect();
        Ok(Response::new(pb::ProvidersResponse {
            providers: vec![pb::ProviderInfo {
                name: massive::PROVIDER.into(),
                datasets,
                configured,
                endpoint,
            }],
        }))
    }

    async fn sync(&self, req: Request<pb::SyncRequest>) -> Result<Response<pb::SyncJob>, Status> {
        let d = &self.0;
        let (p, _) = d.id.authorize(&req, Op::DataSync).await?;
        let r = req.into_inner();
        let detail = format!(
            "{} {} {}..{} {}",
            r.provider,
            r.dataset,
            r.from,
            r.to,
            r.instruments.join(",")
        );
        let result = async {
            if r.provider != massive::PROVIDER {
                return Err(Status::invalid_argument(format!(
                    "unknown provider {:?} (available: massive)",
                    r.provider
                )));
            }
            let dataset = massive::dataset(&r.dataset)
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
            let instruments = r
                .instruments
                .iter()
                .map(|s| {
                    s.parse::<InstrumentId>()
                        .map_err(|e| Status::invalid_argument(e.to_string()))
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
            let check = sync::Request {
                dataset,
                from: r.from.clone(),
                to: r.to.clone(),
                instruments: (!instruments.is_empty()).then(|| instruments.clone()),
                force: r.force,
            };
            check
                .validate()
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
            let now = d.id.now();
            let mut rnd = [0u8; 3];
            getrandom::fill(&mut rnd).map_err(|e| Status::internal(e.to_string()))?;
            let job = StoredJob {
                id: format!(
                    "{:016x}{}",
                    now.raw(),
                    fta_engine::vault::hexbytes::encode(&rnd)
                ),
                provider: r.provider.clone(),
                dataset: r.dataset.clone(),
                from: r.from.clone(),
                to: r.to.clone(),
                instruments: instruments.iter().map(ToString::to_string).collect(),
                force: r.force,
                state: "queued".into(),
                error: String::new(),
                created_by: p.name.clone(),
                created_at_ns: now.raw(),
                progress: None,
            };
            d.save(&job).await?;
            d.wake.notify_one();
            Ok(d.view(&job))
        }
        .await;
        let (o, det) = match &result {
            Ok(j) => (Outcome::Allowed, format!("{} {detail}", j.id)),
            Err(s) => (Outcome::Failed, format!("{detail}: {}", s.message())),
        };
        d.id.record(&p.name, Op::DataSync.name(), o, &det).await?;
        result.map(Response::new)
    }

    async fn jobs(
        &self,
        req: Request<pb::JobsRequest>,
    ) -> Result<Response<pb::JobsResponse>, Status> {
        let d = &self.0;
        d.id.authorize(&req, Op::DataRead).await?;
        let limit = match req.into_inner().limit {
            0 => 20,
            n => n.min(200) as usize,
        };
        let jobs = d
            .jobs()
            .await?
            .iter()
            .take(limit)
            .map(|j| d.view(j))
            .collect();
        Ok(Response::new(pb::JobsResponse { jobs }))
    }

    async fn cancel_job(
        &self,
        req: Request<pb::CancelJobRequest>,
    ) -> Result<Response<pb::SyncJob>, Status> {
        let d = &self.0;
        let (p, _) = d.id.authorize(&req, Op::DataSync).await?;
        let id = req.into_inner().id;
        let v =
            d.kv.get(format!("{JOB}{id}").as_bytes())
                .await
                .map_err(store_err)?
                .ok_or_else(|| Status::not_found(format!("no job {id}")))?;
        let mut job: StoredJob = serde_json::from_slice(&v).map_err(store_err)?;
        match job.state.as_str() {
            "queued" => job.state = "cancelled".into(),
            "running" => {
                job.state = "cancelling".into();
                if let Some(l) = d
                    .live
                    .lock()
                    .ok()
                    .and_then(|l| l.get(&id).map(|x| x.cancel.clone()))
                {
                    l.store(true, Ordering::Relaxed);
                }
            }
            other => {
                return Err(Status::failed_precondition(format!(
                    "job {id} is already {other}"
                )));
            }
        }
        d.save(&job).await?;
        d.id.record(&p.name, "data.sync.cancel", Outcome::Allowed, &id)
            .await?;
        Ok(Response::new(d.view(&job)))
    }

    async fn coverage(
        &self,
        req: Request<pb::CoverageRequest>,
    ) -> Result<Response<pb::CoverageResponse>, Status> {
        let d = &self.0;
        d.id.authorize(&req, Op::DataRead).await?;
        let entries = d
            .lake
            .coverage()
            .await
            .map_err(|e| Status::internal(format!("reading the lake: {e:#}")))?
            .into_iter()
            .map(|c| pb::CoverageEntry {
                interval: c.interval,
                venue: c.venue,
                first: c.first,
                last: c.last,
                days: c.days,
                instruments: c.instruments,
                bars: c.bars,
            })
            .collect();
        Ok(Response::new(pb::CoverageResponse { entries }))
    }

    async fn bars(
        &self,
        req: Request<pb::BarsRequest>,
    ) -> Result<Response<pb::BarsResponse>, Status> {
        let d = &self.0;
        d.id.authorize(&req, Op::DataRead).await?;
        let r = req.into_inner();
        let id: InstrumentId = r
            .instrument_id
            .parse()
            .map_err(|e: fta_core::CoreError| Status::invalid_argument(e.to_string()))?;
        let interval: Interval = r
            .interval
            .parse()
            .map_err(|e: anyhow::Error| Status::invalid_argument(e.to_string()))?;
        let (from, to) = (
            if r.from.is_empty() {
                "0000-01-01".into()
            } else {
                r.from
            },
            if r.to.is_empty() {
                "9999-12-31".into()
            } else {
                r.to
            },
        );
        let bars = d
            .lake
            .bars(&id, interval, &from, &to)
            .await
            .map_err(|e| Status::internal(format!("reading the lake: {e:#}")))?;
        let limit = match r.limit {
            0 => 1000,
            n => n.min(100_000) as usize,
        };
        let total = bars.len() as u64;
        let bars = bars[bars.len().saturating_sub(limit)..]
            .iter()
            .map(|b| pb::LakeBar {
                ts_event_ns: b.ts_event.raw(),
                open: b.open.raw(),
                high: b.high.raw(),
                low: b.low.raw(),
                close: b.close.raw(),
                volume: b.volume.raw(),
            })
            .collect();
        Ok(Response::new(pb::BarsResponse { bars, total }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lake_dataset_names() {
        let (id, iv, from, to) =
            parse_lake_dataset("lake:BRK.B.US:1d:2024-01-01..2024-12-31").unwrap();
        assert_eq!(
            (id.to_string().as_str(), iv, from.as_str(), to.as_str()),
            ("BRK.B.US", Interval::Day, "2024-01-01", "2024-12-31")
        );
        for bad in [
            "lake:AAPL.US:1d",
            "lake:AAPL.US:2d:a..b",
            "lake:AAPL:1d:a..b",
            "dev",
        ] {
            assert!(parse_lake_dataset(bad).is_err(), "{bad}");
        }
    }
}
