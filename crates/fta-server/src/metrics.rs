//! Prometheus metrics (`docs/design/05-operations-security.md` §6.2).
//!
//! A small registry of labelled counters and gauges, rendered in the Prometheus text format and
//! served on `GET /metrics` when `ftad --metrics <addr>` is set (off by default). It deliberately
//! has no dependencies beyond the HTTP server already in the tree.
//!
//! Exported:
//! - `fta_build_info{version}` (1)
//! - `fta_uptime_seconds`
//! - `fta_requests_total{op, outcome}`: every API call, by operation and outcome
//!   (`allowed | denied | failed`)
//! - `fta_audit_entries_total`
//! - `fta_vault_sealed` (1 when sealed or not initialized)

use fta_core::Nanos;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// The process-wide metrics registry.
#[derive(Debug, Default)]
pub struct Metrics {
    requests: Mutex<BTreeMap<(String, &'static str), u64>>,
    audit_entries: AtomicU64,
    vault_sealed: AtomicI64,
    started_at_ns: AtomicI64,
}

impl Metrics {
    /// A registry for a server started at `started_at`.
    pub fn new(started_at: Nanos) -> Self {
        let m = Self::default();
        m.started_at_ns.store(started_at.raw(), Ordering::Relaxed);
        m.vault_sealed.store(1, Ordering::Relaxed);
        m
    }

    /// Counts one API call.
    pub fn request(&self, op: &str, outcome: &'static str) {
        if let Ok(mut map) = self.requests.lock() {
            *map.entry((op.to_owned(), outcome)).or_default() += 1;
        }
    }

    /// Counts one audit-log append.
    pub fn audit_entry(&self) {
        self.audit_entries.fetch_add(1, Ordering::Relaxed);
    }

    /// Records whether the vault is sealed.
    pub fn set_vault_sealed(&self, sealed: bool) {
        self.vault_sealed
            .store(i64::from(sealed), Ordering::Relaxed);
    }

    /// Renders every metric in the Prometheus text exposition format.
    pub fn render(&self, now: Nanos) -> String {
        let mut out = String::new();
        let uptime = (now.raw() - self.started_at_ns.load(Ordering::Relaxed)).max(0) as f64 / 1e9;
        let _ = writeln!(
            out,
            "# HELP fta_build_info ftad build information.\n# TYPE fta_build_info gauge"
        );
        let _ = writeln!(out, "fta_build_info{{version=\"{}\"}} 1", crate::VERSION);
        let _ = writeln!(
            out,
            "# HELP fta_uptime_seconds Seconds since ftad started.\n# TYPE fta_uptime_seconds gauge"
        );
        let _ = writeln!(out, "fta_uptime_seconds {uptime:.3}");
        let _ = writeln!(
            out,
            "# HELP fta_requests_total API calls by operation and outcome.\n# TYPE fta_requests_total counter"
        );
        if let Ok(map) = self.requests.lock() {
            for ((op, outcome), n) in map.iter() {
                let _ = writeln!(
                    out,
                    "fta_requests_total{{op=\"{op}\",outcome=\"{outcome}\"}} {n}"
                );
            }
        }
        let _ = writeln!(
            out,
            "# HELP fta_audit_entries_total Audit-log entries appended.\n# TYPE fta_audit_entries_total counter"
        );
        let _ = writeln!(
            out,
            "fta_audit_entries_total {}",
            self.audit_entries.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            out,
            "# HELP fta_vault_sealed 1 if the secrets vault is sealed (or not initialized).\n# TYPE fta_vault_sealed gauge"
        );
        let _ = writeln!(
            out,
            "fta_vault_sealed {}",
            self.vault_sealed.load(Ordering::Relaxed)
        );
        out
    }
}

/// Serves `GET /metrics` on `listener` until `shutdown` turns true.
pub async fn serve(
    listener: tokio::net::TcpListener,
    metrics: std::sync::Arc<Metrics>,
    clock: std::sync::Arc<dyn fta_spi::ports::Clock>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    use http_body_util::Full;
    use hyper::body::Bytes;
    use hyper::{Response, StatusCode};
    loop {
        let accepted = tokio::select! {
            a = listener.accept() => a,
            _ = shutdown.wait_for(|stop| *stop) => return,
        };
        let Ok((stream, _)) = accepted else { continue };
        let metrics = metrics.clone();
        let clock = clock.clone();
        tokio::spawn(async move {
            let svc =
                hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let body = if req.uri().path() == "/metrics" {
                        Ok(metrics.render(clock.now()))
                    } else {
                        Err(())
                    };
                    async move {
                        let resp = match body {
                            Ok(text) => Response::builder()
                                .header("content-type", "text/plain; version=0.0.4")
                                .body(Full::new(Bytes::from(text))),
                            Err(()) => Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(Full::new(Bytes::from("not found\n"))),
                        };
                        resp.map_err(std::io::Error::other)
                    }
                });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_prometheus_text() {
        let m = Metrics::new(Nanos::from_secs(100).unwrap());
        m.request("server.status", "allowed");
        m.request("server.status", "allowed");
        m.request("secret.get", "denied");
        m.audit_entry();
        m.set_vault_sealed(false);
        let text = m.render(Nanos::from_secs(160).unwrap());
        assert!(
            text.contains("fta_requests_total{op=\"server.status\",outcome=\"allowed\"} 2"),
            "{text}"
        );
        assert!(text.contains("fta_requests_total{op=\"secret.get\",outcome=\"denied\"} 1"));
        assert!(text.contains("fta_audit_entries_total 1"));
        assert!(text.contains("fta_vault_sealed 0"));
        assert!(text.contains("fta_uptime_seconds 60.000"));
        assert!(text.contains("# TYPE fta_requests_total counter"));
    }
}
