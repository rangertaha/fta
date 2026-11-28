//! A small HTTP client for REST providers: paced requests, retries with backoff on 429/5xx and
//! connection errors, and `None` for 404 (no data). Identifies itself generically.

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Paced, retrying GETs.
pub struct Http {
    client: reqwest::Client,
    min_interval: Duration,
    last: Mutex<Option<Instant>>,
    retries: u32,
}

impl Http {
    /// At most one request per `min_interval` (shared by all callers of this client).
    pub fn new(min_interval: Duration) -> Result<Self> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("fta-data/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()
            .context("building the HTTP client")?;
        Ok(Self {
            client,
            min_interval,
            last: Mutex::new(None),
            retries: 5,
        })
    }

    async fn pace(&self) {
        let mut last = self.last.lock().await;
        if let Some(t) = *last {
            let next = t + self.min_interval;
            if next > Instant::now() {
                tokio::time::sleep_until(next).await;
            }
        }
        *last = Some(Instant::now());
    }

    /// GETs `url`: the body, or `None` on 404.
    pub async fn get(&self, url: &str) -> Result<Option<Bytes>> {
        let mut attempt = 0;
        loop {
            self.pace().await;
            let res = self.client.get(url).send().await;
            let retry_after = match res {
                Ok(r) if r.status().is_success() => {
                    return Ok(Some(
                        r.bytes().await.with_context(|| format!("reading {url}"))?,
                    ));
                }
                Ok(r) if r.status() == reqwest::StatusCode::NOT_FOUND => return Ok(None),
                Ok(r)
                    if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    let wait = r
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok())
                        .map(Duration::from_secs);
                    (format!("HTTP {}", r.status()), wait)
                }
                Ok(r) => {
                    let status = r.status();
                    let body = r.text().await.unwrap_or_default();
                    bail!(
                        "GET {url}: HTTP {status}: {}",
                        body.chars().take(300).collect::<String>()
                    );
                }
                Err(e) => (e.to_string(), None),
            };
            attempt += 1;
            if attempt > self.retries {
                bail!("GET {url}: {} (after {attempt} attempts)", retry_after.0);
            }
            let backoff = retry_after
                .1
                .unwrap_or(Duration::from_millis(500 * 2u64.pow(attempt.min(6))));
            tracing::warn!(url, error = %retry_after.0, ?backoff, "retrying");
            tokio::time::sleep(backoff).await;
        }
    }
}
