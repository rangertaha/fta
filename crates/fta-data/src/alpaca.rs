//! Alpaca market data (`data.alpaca.markets`): US stock bars (consolidated SIP tape, back to
//! 2016) and crypto bars.
//!
//! - **Stocks** (`stocks-1m|1h|1d` → `AAPL.US`, source `alpaca`) need a free API key. The free
//!   plan serves SIP data older than 15 minutes. `FTA_ALPACA_FEED=iex` switches to the IEX feed.
//!   Prices are raw (unadjusted), like every fta source.
//! - **Crypto** (`crypto-1m|1h|1d` → `BTC-USD.ALPACA`, Alpaca's own venue) needs no key.
//! - Secrets: `providers/alpaca/api-key-id` and `providers/alpaca/api-secret-key` (optional:
//!   crypto works without them).
//! - Responses are paged (`next_page_token`). Times are RFC 3339; daily stock bars are stamped at
//!   midnight New York time.

use crate::bars::{Interval, Row, fixed, fixed_saturating, quality};
use crate::provider::{
    Config, DatasetInfo, HistoricalProvider, Normalized, PlanRequest, ProviderInfo, Unit,
    parse_rfc3339, unit_range_ns, utc_date,
};
use anyhow::{Context, Result, bail};
use bytes::Bytes;
use fta_core::InstrumentId;
use futures::future::BoxFuture;
use std::collections::HashSet;
use std::time::Duration;

/// The provider's name.
pub const PROVIDER: &str = "alpaca";
/// The crypto venue code (stocks use `US`).
pub const CRYPTO_VENUE: &str = "ALPACA";
/// Vault secret names.
pub const KEY_ID: &str = "api-key-id";
/// See [`KEY_ID`].
pub const SECRET_KEY: &str = "api-secret-key";
const MAX_PAGES: usize = 1_000;

/// The provider's description.
pub fn info() -> ProviderInfo {
    let ds = |name, interval, venue, description| DatasetInfo {
        name,
        interval,
        venue,
        needs_instruments: true,
        description,
    };
    ProviderInfo {
        name: PROVIDER,
        description: "Alpaca market data: US stocks (SIP, free key, older than 15 min) and crypto (no key)",
        credentials: &[KEY_ID, SECRET_KEY],
        optional_credentials: true,
        default_endpoint: "https://data.alpaca.markets",
        concurrency: 2,
        datasets: vec![
            ds(
                "stocks-1m",
                Interval::Minute,
                "US",
                "v2/stocks/bars timeframe=1Min (key)",
            ),
            ds(
                "stocks-1h",
                Interval::Hour,
                "US",
                "v2/stocks/bars timeframe=1Hour (key)",
            ),
            ds(
                "stocks-1d",
                Interval::Day,
                "US",
                "v2/stocks/bars timeframe=1Day (key)",
            ),
            ds(
                "crypto-1m",
                Interval::Minute,
                CRYPTO_VENUE,
                "v1beta3/crypto/us/bars timeframe=1Min",
            ),
            ds(
                "crypto-1h",
                Interval::Hour,
                CRYPTO_VENUE,
                "v1beta3/crypto/us/bars timeframe=1Hour",
            ),
            ds(
                "crypto-1d",
                Interval::Day,
                CRYPTO_VENUE,
                "v1beta3/crypto/us/bars timeframe=1Day",
            ),
        ],
    }
}

fn timeframe(i: Interval) -> &'static str {
    match i {
        Interval::Minute => "1Min",
        Interval::Hour => "1Hour",
        Interval::Day => "1Day",
    }
}

/// `BTC-USD.ALPACA` → `BTC/USD`; `AAPL.US` → `AAPL`.
pub fn symbol(id: &InstrumentId) -> String {
    let s = id.symbol().to_string();
    if id.venue().to_string() == CRYPTO_VENUE {
        s.replacen('-', "/", 1)
    } else {
        s
    }
}

/// The Alpaca provider.
pub struct Alpaca {
    endpoint: String,
    key: Option<(String, String)>,
    feed: String,
    client: reqwest::Client,
    info: ProviderInfo,
}

impl Alpaca {
    /// A client; keys from `cfg.secrets` (optional), feed from the `feed` option (default `sip`).
    pub fn new(cfg: &Config) -> Result<Self> {
        let endpoint = if cfg.endpoint.is_empty() {
            info().default_endpoint.to_owned()
        } else {
            cfg.endpoint.trim_end_matches('/').to_owned()
        };
        let key = match (cfg.secrets.get(KEY_ID), cfg.secrets.get(SECRET_KEY)) {
            (Some(a), Some(b)) => Some((a.clone(), b.clone())),
            _ => None,
        };
        let client = reqwest::Client::builder()
            .user_agent(concat!("fta-data/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            endpoint,
            key,
            feed: cfg
                .options
                .get("feed")
                .cloned()
                .unwrap_or_else(|| "sip".into()),
            client,
            info: info(),
        })
    }

    async fn get(&self, url: &str) -> Result<Bytes> {
        for attempt in 0..6u32 {
            let mut rq = self.client.get(url);
            if let Some((id, secret)) = &self.key {
                rq = rq
                    .header("APCA-API-KEY-ID", id)
                    .header("APCA-API-SECRET-KEY", secret);
            }
            match rq.send().await {
                Ok(r) if r.status().is_success() => return Ok(r.bytes().await?),
                Ok(r)
                    if r.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
                        || r.status().is_server_error() =>
                {
                    tracing::warn!(url, status = %r.status(), "Alpaca: retrying");
                }
                Ok(r) => {
                    let status = r.status();
                    let body = r.text().await.unwrap_or_default();
                    let hint = if status == reqwest::StatusCode::UNAUTHORIZED
                        || status == reqwest::StatusCode::FORBIDDEN
                    {
                        " (stock data needs an Alpaca key: fta secret put providers/alpaca/api-key-id --stdin, and api-secret-key; plans without SIP: FTA_ALPACA_FEED=iex)"
                    } else {
                        ""
                    };
                    bail!(
                        "Alpaca: HTTP {status}: {}{hint}",
                        body.chars().take(300).collect::<String>()
                    );
                }
                Err(e) => tracing::warn!(url, error = %e, "Alpaca: retrying"),
            }
            tokio::time::sleep(Duration::from_millis(500 * 2u64.pow(attempt))).await;
        }
        bail!("Alpaca: {url} kept failing")
    }
}

impl HistoricalProvider for Alpaca {
    fn info(&self) -> &ProviderInfo {
        &self.info
    }

    fn plan<'a>(&'a self, req: &'a PlanRequest) -> BoxFuture<'a, Result<Vec<Unit>>> {
        Box::pin(async move {
            if req.dataset.venue == "US" && self.key.is_none() {
                bail!(
                    "Alpaca stock data needs an API key: fta secret put providers/alpaca/api-key-id --stdin, and providers/alpaca/api-secret-key"
                );
            }
            let days = match req.dataset.interval {
                Interval::Minute => 5,
                Interval::Hour => 60,
                Interval::Day => 1_000,
            };
            let mut units = crate::coinbase::plan_chunked(req, days, symbol)?;
            // The free plan can't read the last 15 minutes of SIP; treat a unit as complete one
            // hour after it ends.
            for u in &mut units {
                let (_, end) = unit_range_ns(u)?;
                u.complete = end + 3_600_000_000_000 <= req.now_ns;
            }
            Ok(units)
        })
    }

    fn fetch<'a>(
        &'a self,
        dataset: &'a DatasetInfo,
        unit: &'a Unit,
    ) -> BoxFuture<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let (start, end) = unit_range_ns(unit)?;
            let iso = |ns: i64| {
                let d = utc_date(ns);
                format!("{d}T00:00:00Z")
            };
            let base = if dataset.venue == "US" {
                format!(
                    "{}/v2/stocks/bars?feed={}&adjustment=raw&",
                    self.endpoint, self.feed
                )
            } else {
                format!("{}/v1beta3/crypto/us/bars?", self.endpoint)
            };
            let mut pages = Vec::new();
            let mut token: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let mut url = format!(
                    "{base}symbols={}&timeframe={}&start={}&end={}&limit=10000&sort=asc",
                    unit.locator.replace('/', "%2F"),
                    timeframe(dataset.interval),
                    iso(start),
                    iso(end)
                );
                if let Some(t) = &token {
                    url.push_str(&format!("&page_token={t}"));
                }
                let page = self.get(&url).await?;
                let v: serde_json::Value =
                    serde_json::from_slice(&page).context("Alpaca: not JSON")?;
                token = v["next_page_token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                pages.push(page);
                if token.is_none() {
                    break;
                }
            }
            Ok(pages)
        })
    }

    fn normalize(
        &self,
        _dataset: &DatasetInfo,
        unit: &Unit,
        raw: &[Bytes],
        _keep: Option<&HashSet<InstrumentId>>,
    ) -> Result<Normalized> {
        parse(unit, raw)
    }
}

/// A JSON number as its exact decimal text (Rust prints the shortest round-trip form).
fn dec(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Number(n) => Some(n.as_i64().map_or_else(
            || n.as_f64().map(|f| f.to_string()).unwrap_or_default(),
            |i| i.to_string(),
        )),
        serde_json::Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Parses bar pages: `{"bars": {"<symbol>": [{t, o, h, l, c, v, n, vw}]}, "next_page_token": …}`.
pub fn parse(unit: &Unit, raw: &[Bytes]) -> Result<Normalized> {
    let id = unit
        .instruments
        .as_ref()
        .and_then(|s| s.first())
        .context("an Alpaca unit names its instrument")?
        .clone();
    let (start, end) = unit_range_ns(unit)?;
    let mut out = Normalized::default();
    let mut seen = HashSet::new();
    for page in raw {
        let v: serde_json::Value = serde_json::from_slice(page)?;
        let Some(bars) = v["bars"].get(&unit.locator).and_then(|b| b.as_array()) else {
            continue;
        };
        for b in bars {
            let row = (|| {
                let ts = parse_rfc3339(b["t"].as_str()?)?;
                let (volume, sat) = fixed_saturating(&dec(&b["v"])?)?;
                Some(Row {
                    instrument_id: id.clone(),
                    ts_event: ts,
                    open: fixed(&dec(&b["o"])?)?,
                    high: fixed(&dec(&b["h"])?)?,
                    low: fixed(&dec(&b["l"])?)?,
                    close: fixed(&dec(&b["c"])?)?,
                    volume,
                    trades: b["n"].as_i64(),
                    quality: if sat { quality::VOLUME_SATURATED } else { 0 },
                })
            })();
            match row {
                Some(r) if (start..end).contains(&r.ts_event) => {
                    if seen.insert(r.ts_event) {
                        out.push(utc_date(r.ts_event), r);
                    }
                }
                Some(_) => {}
                None => out.rejected += 1,
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance;
    use std::collections::BTreeSet;

    fn unit(id: &str, dates: &[&str]) -> Unit {
        let id: InstrumentId = id.parse().unwrap();
        Unit {
            id: "x".into(),
            dates: dates.iter().map(|d| (*d).to_owned()).collect(),
            version: String::new(),
            complete: true,
            locator: symbol(&id),
            span: None,
            instruments: Some(BTreeSet::from([id])),
        }
    }

    #[test]
    fn crypto_bars_conform_with_exact_prices() {
        let ds = info().dataset("crypto-1d").unwrap();
        let u = unit("BTC-USD.ALPACA", &["2025-01-02", "2025-01-03"]);
        assert_eq!(u.locator, "BTC/USD");
        // The real response (live API, 2026-11-28).
        let page = Bytes::from_static(br#"{"bars":{"BTC/USD":[{"c":96828.83,"h":97784.17075,"l":94222.25,"n":275,"o":94372.431,"t":"2025-01-02T00:00:00Z","v":2.680558076,"vw":96435.4322794372},{"c":98094.423,"h":98946.1865,"l":96028.515,"n":271,"o":96921.7555,"t":"2025-01-03T00:00:00Z","v":3.850015809,"vw":97387.2709722792},{"c":98288.378,"h":98744.462,"l":97551.235,"n":146,"o":98184.25,"t":"2025-01-04T00:00:00Z","v":0.812106587,"vw":98168.1312949488}]},"next_page_token":null}"#);
        let out = parse(&u, &[page]).unwrap();
        assert_eq!(
            conformance::check(&ds, &u, &out).unwrap().rows,
            2,
            "Jan 4 is outside the unit"
        );
        let b = &out.days["2025-01-02"][0];
        assert_eq!(
            (b.high, b.volume, b.trades),
            (97_784_170_750_000, 2_680_558_076, Some(275))
        );
    }

    #[test]
    fn stock_daily_bars_at_new_york_midnight_conform() {
        let ds = info().dataset("stocks-1d").unwrap();
        let u = unit("AAPL.US", &["2025-01-02"]);
        let page = Bytes::from_static(br#"{"bars":{"AAPL":[{"c":243.85,"h":249.1,"l":241.82,"n":754591,"o":248.93,"t":"2025-01-02T05:00:00Z","v":55740731,"vw":245.374}]},"next_page_token":null}"#);
        let out = parse(&u, &[page]).unwrap();
        assert_eq!(conformance::check(&ds, &u, &out).unwrap().rows, 1);
        assert_eq!(out.days["2025-01-02"][0].close, 243_850_000_000);
    }

    #[tokio::test]
    async fn stocks_without_a_key_explain_how_to_add_one() {
        let a = Alpaca::new(&Config::default()).unwrap();
        let req = PlanRequest {
            dataset: info().dataset("stocks-1d").unwrap(),
            from: "2025-01-02".into(),
            to: "2025-01-03".into(),
            instruments: Some(BTreeSet::from(["AAPL.US".parse().unwrap()])),
            now_ns: i64::MAX,
        };
        assert!(
            a.plan(&req)
                .await
                .unwrap_err()
                .to_string()
                .contains("api-key-id")
        );
    }

    /// `cargo test -p fta-data -- --ignored live_alpaca` (crypto: public; stocks: set
    /// `ALPACA_KEY_ID` and `ALPACA_SECRET_KEY`).
    #[tokio::test]
    #[ignore]
    async fn live_alpaca() {
        let mut cfg = Config::default();
        if let (Ok(a), Ok(b)) = (
            std::env::var("ALPACA_KEY_ID"),
            std::env::var("ALPACA_SECRET_KEY"),
        ) {
            cfg.secrets.insert(KEY_ID.into(), a);
            cfg.secrets.insert(SECRET_KEY.into(), b);
        }
        let has_key = !cfg.secrets.is_empty();
        let a = Alpaca::new(&cfg).unwrap();
        let mut cases = vec![("crypto-1m", "BTC-USD.ALPACA")];
        if has_key {
            cases.push(("stocks-1m", "AAPL.US"));
        }
        for (ds, id) in cases {
            let ds = info().dataset(ds).unwrap();
            let u = unit(id, &["2025-01-02"]);
            let raw = a.fetch(&ds, &u).await.unwrap();
            let out = a.normalize(&ds, &u, &raw, None).unwrap();
            let r = conformance::check(&ds, &u, &out).unwrap();
            eprintln!(
                "alpaca {} {id} 2025-01-02: {} pages, {} bars",
                ds.name,
                raw.len(),
                r.rows
            );
            assert!(r.rows > 100);
        }
    }
}
