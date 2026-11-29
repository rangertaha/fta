//! Historical data on this server: providers, backfill jobs and the local lake
//! (`docs/design/03-data.md` §4). Backfill runs here, on the developer's own server; the lake
//! lives under `<data_dir>/lake` and this server is its only writer.
//!
//! - Jobs run one at a time in the background (each with bounded download concurrency) and are
//!   persisted: a job that was queued or running when the server stopped resumes on start, and
//!   day-level checkpoints make the resume lossless (`fta_data::sync`).
//! - Providers are the registry's (`fta_data::providers`). Their secrets are read from the vault
//!   at `providers/<provider>/<secret>` (e.g. `providers/massive/s3-access-key`), so the vault must
//!   be unsealed while a job downloads. `FTA_<PROVIDER>_ENDPOINT` overrides a provider's endpoint
//!   (`file:///dir` reads a local mirror where the provider supports it), and
//!   `FTA_<PROVIDER>_<OPTION>` sets an option (e.g. `FTA_MASSIVE_BUCKET`).

use crate::identity::Identity;
use crate::vault::Vault;
use fta_core::InstrumentId;
use fta_data::bars::Interval;
use fta_data::lake::Lake;
use fta_data::provider::{Config, PlanRequest, ProviderInfo};
use fta_data::providers;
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
fn store_err(e: impl std::fmt::Display) -> Status {
    Status::unavailable(format!("state store: {e}"))
}

/// A provider's configuration from the environment (secrets are added from the vault).
fn env_config(info: &ProviderInfo) -> Config {
    let prefix = format!("FTA_{}_", info.name.to_ascii_uppercase());
    let mut cfg = Config {
        endpoint: info.default_endpoint.to_owned(),
        ..Config::default()
    };
    for (k, v) in std::env::vars() {
        let Some(opt) = k.strip_prefix(&prefix) else {
            continue;
        };
        if v.is_empty() {
            continue;
        }
        if opt == "ENDPOINT" {
            cfg.endpoint = v;
        } else {
            cfg.options.insert(opt.to_ascii_lowercase(), v);
        }
    }
    cfg
}

/// A parsed `lake:` dataset name.
#[derive(Debug, PartialEq, Eq)]
pub struct LakeDataset {
    /// The instrument.
    pub instrument: InstrumentId,
    /// The bar interval.
    pub interval: Interval,
    /// First date.
    pub from: String,
    /// Last date.
    pub to: String,
    /// A specific source (`@alpaca`), else the venue's preferred one.
    pub source: Option<String>,
}

/// Parses `lake:<instrument>:<interval>:<from>..<to>[@source]`, e.g.
/// `lake:AAPL.US:1d:2024-01-01..2024-12-31` or `…..2024-12-31@alpaca`.
pub fn parse_lake_dataset(spec: &str) -> Result<LakeDataset, Status> {
    let bad = || {
        Status::invalid_argument(format!(
            "bad lake dataset {spec:?}: use lake:<SYMBOL.VENUE>:<1m|1h|1d>:<from>..<to>[@source]"
        ))
    };
    let rest = spec.strip_prefix("lake:").ok_or_else(bad)?;
    let (rest, range) = rest.rsplit_once(':').ok_or_else(bad)?;
    let (instrument, interval) = rest.rsplit_once(':').ok_or_else(bad)?;
    let (range, source) = match range.split_once('@') {
        Some((r, s)) if !s.is_empty() => (r, Some(s.to_owned())),
        Some(_) => return Err(bad()),
        None => (range, None),
    };
    let (from, to) = range.split_once("..").ok_or_else(bad)?;
    Ok(LakeDataset {
        instrument: instrument.parse().map_err(|_| bad())?,
        interval: interval.parse().map_err(|_| bad())?,
        from: from.to_owned(),
        to: to.to_owned(),
        source,
    })
}

const DATASET: &str = "dataset/";

/// A pinned dataset's periods (§4.2): train and val are open; test is the locked holdout.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Splits {
    train: (String, String),
    val: (String, String),
    test: (String, String),
    embargo_days: u32,
}

fn range_pb(r: &(String, String)) -> Option<pb::DateRange> {
    Some(pb::DateRange {
        from: r.0.clone(),
        to: r.1.clone(),
    })
}

/// A pinned dataset (`docs/design/03-data.md` §4.2): a lake selection frozen at a Delta version,
/// with the content hash of its bars.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Pin {
    name: String,
    number: u32,
    spec: String,
    source: String,
    lake_version: u64,
    bars: u64,
    hash: String,
    created_by: String,
    created_at_ns: i64,
    #[serde(default)]
    splits: Option<Splits>,
    #[serde(default)]
    holdout_reads: u64,
}

impl Pin {
    fn pb(&self, unchanged: bool) -> pb::PinnedDataset {
        pb::PinnedDataset {
            name: self.name.clone(),
            number: self.number,
            spec: self.spec.clone(),
            source: self.source.clone(),
            lake_version: self.lake_version,
            bars: self.bars,
            hash: self.hash.clone(),
            created_by: self.created_by.clone(),
            created_at_ns: self.created_at_ns,
            unchanged,
            train: self.splits.as_ref().and_then(|x| range_pb(&x.train)),
            val: self.splits.as_ref().and_then(|x| range_pb(&x.val)),
            test: self.splits.as_ref().and_then(|x| range_pb(&x.test)),
            embargo_days: self.splits.as_ref().map_or(0, |x| x.embargo_days),
            holdout_reads: self.holdout_reads,
        }
    }
}

fn pin_key(name: &str, number: u32) -> String {
    format!("{DATASET}{name}/{number:06}")
}

async fn pins<K: KvStore>(kv: &K, name: &str) -> Result<Vec<Pin>, Status> {
    let prefix = if name.is_empty() {
        DATASET.to_owned()
    } else {
        format!("{DATASET}{name}/")
    };
    let mut out: Vec<Pin> = kv
        .scan_prefix(prefix.as_bytes())
        .await
        .map_err(store_err)?
        .into_iter()
        .filter_map(|(_, v)| serde_json::from_slice(&v).ok())
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name).then(b.number.cmp(&a.number)));
    Ok(out)
}

fn valid_dataset_name(n: &str) -> bool {
    let mut b = n.bytes();
    matches!(b.next(), Some(b'a'..=b'z'))
        && n.len() <= 60
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// Resolves a dataset name to bars (no gate: a locked test period is refused). See
/// [`resolve_run`].
pub async fn resolve<K: KvStore>(
    data_dir: &Path,
    kv: &K,
    name: &str,
) -> Result<(String, Vec<fta_core::Bar>), Status> {
    resolve_run(data_dir, kv, name, false)
        .await
        .map(|(n, b, _)| (n, b))
}

/// Resolves a dataset name to bars: synthetic sets, `lake:…` (the lake now), or
/// `dataset:<name>[@n][#train|#val|#test]` (a pinned dataset, read at its Delta version and
/// checked against its hash; a part keeps only that period's bars). `#test` is the locked
/// holdout: only `gate` runs may read it, and every read is counted (the count is returned).
/// Returns the fully qualified name (`dataset:btc-1d@2#val`) for run manifests.
pub async fn resolve_run<K: KvStore>(
    data_dir: &Path,
    kv: &K,
    name: &str,
    gate: bool,
) -> Result<(String, Vec<fta_core::Bar>, Option<u64>), Status> {
    if let Some(full) = name.strip_prefix("dataset:") {
        let (rest, part) = match full.split_once('#') {
            Some((r, p)) => (r, Some(p)),
            None => (full, None),
        };
        let (n, number) = match rest.split_once('@') {
            Some((n, v)) => (
                n,
                Some(v.parse::<u32>().map_err(|_| {
                    Status::invalid_argument(format!("bad dataset version in {name:?}"))
                })?),
            ),
            None => (rest, None),
        };
        let mut pin = pins(kv, n)
            .await?
            .into_iter()
            .find(|p| number.is_none_or(|x| p.number == x))
            .ok_or_else(|| {
                Status::not_found(format!(
                    "no pinned dataset {rest} (fta data datasets lists them)"
                ))
            })?;
        let range = match part {
            None => None,
            Some(p) => {
                let s = pin.splits.as_ref().ok_or_else(|| {
                    Status::failed_precondition(format!(
                        "dataset {}@{} has no splits (fta data split)",
                        pin.name, pin.number
                    ))
                })?;
                Some(match p {
                    "train" => s.train.clone(),
                    "val" => s.val.clone(),
                    "test" if gate => s.test.clone(),
                    "test" => {
                        return Err(Status::permission_denied(
                            "the test period is a locked holdout: only gate runs read it (fta test --gate)",
                        ));
                    }
                    other => {
                        return Err(Status::invalid_argument(format!(
                            "unknown dataset part #{other} (train, val, test)"
                        )));
                    }
                })
            }
        };
        if gate && part != Some("test") {
            return Err(Status::invalid_argument(
                "a gate run evaluates a dataset's locked test period: use dataset:<name>@<n>#test",
            ));
        }
        let d = parse_lake_dataset(&pin.spec)?;
        let mut bars = Lake::new(data_dir.join("lake"))
            .bars_at(
                &d.instrument,
                d.interval,
                &d.from,
                &d.to,
                &pin.source,
                Some(pin.lake_version),
            )
            .await
            .map_err(|e| {
                Status::failed_precondition(format!(
                    "reading dataset {}@{}: {e:#}",
                    pin.name, pin.number
                ))
            })?;
        if fta_data::bars::hash_bars(&bars).to_string() != pin.hash {
            return Err(Status::data_loss(format!(
                "dataset {}@{} no longer matches its hash (was the lake rewritten or vacuumed?)",
                pin.name, pin.number
            )));
        }
        let mut reads = None;
        if let Some((from, to)) = &range {
            bars.retain(|b| {
                let day = fta_data::provider::utc_date(b.ts_event.raw());
                day.as_str() >= from.as_str() && day.as_str() <= to.as_str()
            });
            if part == Some("test") {
                pin.holdout_reads += 1;
                kv.put(
                    pin_key(&pin.name, pin.number).as_bytes(),
                    &serde_json::to_vec(&pin).map_err(store_err)?,
                )
                .await
                .map_err(store_err)?;
                reads = Some(pin.holdout_reads);
            }
        }
        let qualified = match part {
            Some(p) => format!("dataset:{}@{}#{p}", pin.name, pin.number),
            None => format!("dataset:{}@{}", pin.name, pin.number),
        };
        return Ok((qualified, bars, reads));
    }
    let (n, b) = resolve_plain(data_dir, name).await?;
    Ok((n, b, None))
}

async fn resolve_plain(
    data_dir: &Path,
    name: &str,
) -> Result<(String, Vec<fta_core::Bar>), Status> {
    if !name.starts_with("lake:") {
        return crate::runs::dataset(name);
    }
    let d = parse_lake_dataset(name)?;
    let bars = Lake::new(data_dir.join("lake"))
        .bars(
            &d.instrument,
            d.interval,
            &d.from,
            &d.to,
            d.source.as_deref(),
        )
        .await
        .map_err(|e| Status::failed_precondition(format!("reading the lake: {e:#}")))?;
    if bars.is_empty() {
        return Err(Status::failed_precondition(format!(
            "the lake has no {} bars for {} between {} and {}; backfill first (fta data sync)",
            d.interval.name(),
            d.instrument,
            d.from,
            d.to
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

    /// The provider's secrets from the vault; `None` if any is missing.
    async fn secrets(
        &self,
        info: &ProviderInfo,
    ) -> Result<Option<std::collections::BTreeMap<String, String>>, Status> {
        let mut out = std::collections::BTreeMap::new();
        for name in info.credentials {
            let path = format!("providers/{}/{name}", info.name);
            match self.vault.load_internal(&path).await? {
                Some(v) => {
                    out.insert(
                        (*name).to_owned(),
                        String::from_utf8_lossy(v.expose()).trim().to_owned(),
                    );
                }
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    /// Whether a provider can run: no secrets needed, a `file://` mirror, or all secrets present
    /// (`false` too while the vault is sealed).
    async fn configured(&self, info: &ProviderInfo) -> bool {
        info.credentials.is_empty()
            || info.optional_credentials
            || env_config(info).endpoint.starts_with("file://")
            || matches!(self.secrets(info).await, Ok(Some(_)))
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
            let info = providers::info(&job.provider).map_err(|e| e.to_string())?;
            let dataset = info.dataset(&job.dataset).map_err(|e| e.to_string())?;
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
            let mut cfg = env_config(&info);
            if !info.credentials.is_empty() && !cfg.endpoint.starts_with("file://") {
                let missing = || {
                    format!(
                        "{} credentials are missing: store them with {}",
                        info.name,
                        info.credentials
                            .iter()
                            .map(|c| format!(
                                "`fta secret put providers/{}/{c} --stdin`",
                                info.name
                            ))
                            .collect::<Vec<_>>()
                            .join(" and ")
                    )
                };
                match self.secrets(&info).await {
                    Ok(Some(secrets)) => cfg.secrets = secrets,
                    // Some datasets work without (e.g. Alpaca crypto): the provider says which don't.
                    _ if info.optional_credentials => {}
                    Ok(None) => return Err(missing()),
                    Err(s) => return Err(s.message().to_owned()),
                }
            }
            let provider = providers::build(info.name, &cfg).map_err(|e| format!("{e:#}"))?;
            let req = sync::Request {
                plan: PlanRequest {
                    dataset,
                    from: job.from.clone(),
                    to: job.to.clone(),
                    instruments,
                    now_ns: self.id.now().raw(),
                },
                force: job.force,
            };
            sync::run(
                provider.as_ref(),
                &self.lake,
                self.kv.as_ref(),
                &req,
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
        let mut providers = Vec::new();
        for info in providers::catalog() {
            let datasets = info
                .datasets
                .iter()
                .map(|ds| pb::DatasetInfo {
                    name: ds.name.into(),
                    interval: ds.interval.name().into(),
                    venue: ds.venue.into(),
                    source: ds.description.into(),
                    needs_instruments: ds.needs_instruments,
                })
                .collect();
            providers.push(pb::ProviderInfo {
                name: info.name.into(),
                datasets,
                configured: d.configured(&info).await,
                endpoint: env_config(&info).endpoint,
                description: info.description.into(),
                credentials: info
                    .credentials
                    .iter()
                    .map(|c| format!("providers/{}/{c}", info.name))
                    .collect(),
            });
        }
        Ok(Response::new(pb::ProvidersResponse { providers }))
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
        let result: Result<pb::SyncJob, Status> = async {
            let info = providers::info(&r.provider)
                .map_err(|e| Status::invalid_argument(e.to_string()))?;
            let dataset = info
                .dataset(&r.dataset)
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
                plan: PlanRequest {
                    dataset,
                    from: r.from.clone(),
                    to: r.to.clone(),
                    instruments: (!instruments.is_empty()).then(|| instruments.clone()),
                    now_ns: d.id.now().raw(),
                },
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
                source: c.source.clone(),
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
        let lake_err =
            |e: anyhow::Error| Status::failed_precondition(format!("reading the lake: {e:#}"));
        let wanted = (!r.source.is_empty()).then_some(r.source.as_str());
        let source = d
            .lake
            .pick_source(&id, interval, &from, &to, wanted)
            .await
            .map_err(lake_err)?;
        let bars = match &source {
            Some(src) => d
                .lake
                .bars(&id, interval, &from, &to, Some(src))
                .await
                .map_err(lake_err)?,
            None => Vec::new(),
        };
        let limit = match r.limit {
            0 => 1000,
            n => n.min(100_000) as usize,
        };
        // Indicators run over the whole range (warm-up uses real history), then truncate.
        let specs = r
            .indicators
            .iter()
            .map(|x| {
                fta_data::features::Spec::parse(x)
                    .map_err(|e| Status::invalid_argument(e.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (columns, values) = fta_data::features::compute_all(&specs, &bars);
        let total = bars.len() as u64;
        let start = bars.len().saturating_sub(limit);
        let bars = bars[start..]
            .iter()
            .enumerate()
            .map(|(k, b)| pb::LakeBar {
                ts_event_ns: b.ts_event.raw(),
                open: b.open.raw(),
                high: b.high.raw(),
                low: b.low.raw(),
                close: b.close.raw(),
                volume: b.volume.raw(),
                values: values.iter().map(|c| c[start + k]).collect(),
            })
            .collect();
        Ok(Response::new(pb::BarsResponse {
            bars,
            total,
            columns,
            source: source.unwrap_or_default(),
        }))
    }

    async fn indicators(
        &self,
        req: Request<pb::IndicatorsRequest>,
    ) -> Result<Response<pb::IndicatorsResponse>, Status> {
        self.0.id.authorize(&req, Op::DataRead).await?;
        let r = req.into_inner();
        let search = r.search.to_ascii_lowercase();
        let indicators = fta_indicators::registry()
            .iter()
            .filter(|d| {
                (r.group.is_empty() || d.group == r.group)
                    && (search.is_empty() || d.name.contains(&search))
            })
            .map(|d| pb::IndicatorInfo {
                name: d.name.into(),
                group: d.group.into(),
                description: d.description.into(),
                inputs: d.inputs.iter().map(|x| (*x).into()).collect(),
                params: d
                    .params
                    .iter()
                    .map(|(n, v)| pb::IndicatorParam {
                        name: (*n).into(),
                        default: *v,
                    })
                    .collect(),
                outputs: d.outputs.iter().map(|x| (*x).into()).collect(),
                lookahead: fta_indicators::stream::looks_ahead(d.name),
            })
            .collect();
        Ok(Response::new(pb::IndicatorsResponse { indicators }))
    }

    async fn query(
        &self,
        req: Request<pb::QueryRequest>,
    ) -> Result<Response<pb::QueryResponse>, Status> {
        let d = &self.0;
        let (p, _) = d.id.authorize(&req, Op::DataRead).await?;
        let r = req.into_inner();
        let limit = match r.limit {
            0 => 100,
            n => n.min(10_000) as usize,
        };
        let result = d.lake.query(&r.sql, limit).await;
        let detail: String = r.sql.chars().take(200).collect();
        let outcome = if result.is_ok() {
            Outcome::Allowed
        } else {
            Outcome::Failed
        };
        d.id.record(&p.name, "data.query", outcome, &detail).await?;
        let (columns, rows_json, total) =
            result.map_err(|e| Status::invalid_argument(format!("{e:#}")))?;
        Ok(Response::new(pb::QueryResponse {
            columns,
            rows_json,
            total,
        }))
    }

    async fn create_dataset(
        &self,
        req: Request<pb::CreateDatasetRequest>,
    ) -> Result<Response<pb::PinnedDataset>, Status> {
        let d = &self.0;
        let (p, _) = d.id.authorize(&req, Op::DataSync).await?;
        let r = req.into_inner();
        let result = async {
            if !valid_dataset_name(&r.name) {
                return Err(Status::invalid_argument(
                    "dataset names use lowercase letters, digits and '-', starting with a letter",
                ));
            }
            let spec = parse_lake_dataset(&r.spec)?;
            let version = d
                .lake
                .version()
                .await
                .map_err(|e| Status::internal(format!("{e:#}")))?
                .ok_or_else(|| {
                    Status::failed_precondition("the lake is empty (fta data sync …)")
                })?;
            let source = d
                .lake
                .pick_source(
                    &spec.instrument,
                    spec.interval,
                    &spec.from,
                    &spec.to,
                    spec.source.as_deref(),
                )
                .await
                .map_err(|e| Status::failed_precondition(format!("{e:#}")))?
                .ok_or_else(|| {
                    Status::failed_precondition(format!(
                        "the lake has no {} bars for {} in that range",
                        spec.interval.name(),
                        spec.instrument
                    ))
                })?;
            let bars = d
                .lake
                .bars_at(
                    &spec.instrument,
                    spec.interval,
                    &spec.from,
                    &spec.to,
                    &source,
                    Some(version),
                )
                .await
                .map_err(|e| Status::internal(format!("{e:#}")))?;
            if bars.is_empty() {
                return Err(Status::failed_precondition("that selection has no bars"));
            }
            let hash = fta_data::bars::hash_bars(&bars).to_string();
            let previous = pins(d.kv.as_ref(), &r.name).await?.into_iter().next();
            if let Some(prev) = &previous
                && prev.hash == hash
                && prev.spec == r.spec
            {
                return Ok(prev.pb(true));
            }
            let pin = Pin {
                name: r.name.clone(),
                number: previous.map_or(1, |p| p.number + 1),
                spec: r.spec.clone(),
                source,
                lake_version: version,
                bars: bars.len() as u64,
                hash,
                created_by: p.name.clone(),
                created_at_ns: d.id.now().raw(),
                splits: None,
                holdout_reads: 0,
            };
            d.kv.put(
                pin_key(&pin.name, pin.number).as_bytes(),
                &serde_json::to_vec(&pin).map_err(store_err)?,
            )
            .await
            .map_err(store_err)?;
            Ok(pin.pb(false))
        }
        .await;
        let (o, det) = match &result {
            Ok(x) => (
                Outcome::Allowed,
                format!("dataset {}@{} {}", x.name, x.number, &x.hash[..12]),
            ),
            Err(s) => (
                Outcome::Failed,
                format!("dataset {}: {}", r.name, s.message()),
            ),
        };
        d.id.record(&p.name, "data.dataset", o, &det).await?;
        result.map(Response::new)
    }

    async fn datasets(
        &self,
        req: Request<pb::DatasetsRequest>,
    ) -> Result<Response<pb::DatasetsResponse>, Status> {
        let d = &self.0;
        d.id.authorize(&req, Op::DataRead).await?;
        let name = req.into_inner().name;
        let datasets = pins(d.kv.as_ref(), &name)
            .await?
            .iter()
            .map(|p| p.pb(false))
            .collect();
        Ok(Response::new(pb::DatasetsResponse { datasets }))
    }

    async fn split_dataset(
        &self,
        req: Request<pb::SplitDatasetRequest>,
    ) -> Result<Response<pb::PinnedDataset>, Status> {
        let d = &self.0;
        let (p, _) = d.id.authorize(&req, Op::DataSync).await?;
        let r = req.into_inner();
        let result = async {
            let mut pin = pins(d.kv.as_ref(), &r.name)
                .await?
                .into_iter()
                .find(|x| r.number == 0 || x.number == r.number)
                .ok_or_else(|| Status::not_found(format!("no pinned dataset {}@{}", r.name, r.number)))?;
            if pin.splits.is_some() {
                return Err(Status::already_exists(format!("dataset {}@{} is already split; splits never change (pin a new dataset)", pin.name, pin.number)));
            }
            let get = |x: &Option<pb::DateRange>, what: &str| -> Result<(String, String), Status> {
                let x = x.as_ref().ok_or_else(|| Status::invalid_argument(format!("missing {what} period")))?;
                for v in [&x.from, &x.to] {
                    fta_data::provider::days_from_civil(v).map_err(|e| Status::invalid_argument(format!("{what}: {e}")))?;
                }
                if x.from > x.to {
                    return Err(Status::invalid_argument(format!("{what}: from is after to")));
                }
                Ok((x.from.clone(), x.to.clone()))
            };
            let (train, val, test) = (get(&r.train, "train")?, get(&r.val, "val")?, get(&r.test, "test")?);
            let day = |s: &str| fta_data::provider::days_from_civil(s).unwrap_or(0);
            let gap = i64::from(r.embargo_days);
            if day(&val.0) - day(&train.1) <= gap || day(&test.0) - day(&val.1) <= gap {
                return Err(Status::invalid_argument(format!("periods must be in order (train < val < test), with more than {gap} embargo day(s) between them")));
            }
            let spec = parse_lake_dataset(&pin.spec)?;
            if train.0 < spec.from || test.1 > spec.to {
                return Err(Status::invalid_argument(format!("periods must lie inside the dataset ({}..{})", spec.from, spec.to)));
            }
            pin.splits = Some(Splits { train, val, test, embargo_days: r.embargo_days });
            d.kv.put(pin_key(&pin.name, pin.number).as_bytes(), &serde_json::to_vec(&pin).map_err(store_err)?).await.map_err(store_err)?;
            Ok(pin.pb(false))
        }
        .await;
        let (o, det) = match &result {
            Ok(x) => (Outcome::Allowed, format!("split {}@{}", x.name, x.number)),
            Err(s) => (
                Outcome::Failed,
                format!("split {}: {}", r.name, s.message()),
            ),
        };
        d.id.record(&p.name, "data.dataset", o, &det).await?;
        result.map(Response::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lake_dataset_names() {
        let d = parse_lake_dataset("lake:BRK.B.US:1d:2024-01-01..2024-12-31").unwrap();
        assert_eq!(
            (
                d.instrument.to_string().as_str(),
                d.interval,
                d.from.as_str(),
                d.to.as_str(),
                d.source
            ),
            ("BRK.B.US", Interval::Day, "2024-01-01", "2024-12-31", None)
        );
        let d = parse_lake_dataset("lake:AAPL.US:1m:2024-01-01..2024-01-31@alpaca").unwrap();
        assert_eq!(
            (d.interval, d.source.as_deref()),
            (Interval::Minute, Some("alpaca"))
        );
        for bad in [
            "lake:AAPL.US:1d:a..b@",
            "lake:AAPL.US:1d",
            "lake:AAPL.US:2d:a..b",
            "lake:AAPL:1d:a..b",
            "dev",
        ] {
            assert!(parse_lake_dataset(bad).is_err(), "{bad}");
        }
    }
}
