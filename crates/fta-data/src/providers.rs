//! The provider registry: every built-in provider, and building one from its configuration.

use crate::provider::{Config, Provider, ProviderInfo};
use anyhow::{Result, bail};
use std::sync::Arc;

/// Every built-in provider's description, by name.
pub fn catalog() -> Vec<ProviderInfo> {
    vec![
        crate::massive::info(),
        crate::coinbase::info(),
        crate::binance::info(),
        crate::kraken::info(),
        crate::alpaca::info(),
        crate::databento::info(),
    ]
}

/// Looks up a provider's description.
pub fn info(name: &str) -> Result<ProviderInfo> {
    match catalog().into_iter().find(|p| p.name == name) {
        Some(p) => Ok(p),
        None => bail!(
            "unknown provider {name:?}; available: {}",
            catalog()
                .iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Builds a provider.
pub fn build(name: &str, cfg: &Config) -> Result<Provider> {
    Ok(match name {
        crate::massive::PROVIDER => Arc::new(crate::massive::Massive::new(cfg)?),
        crate::coinbase::PROVIDER => Arc::new(crate::coinbase::Coinbase::new(cfg)?),
        crate::binance::PROVIDER => Arc::new(crate::binance::Binance::new(cfg)?),
        crate::kraken::PROVIDER => Arc::new(crate::kraken::Kraken::new(cfg)?),
        crate::alpaca::PROVIDER => Arc::new(crate::alpaca::Alpaca::new(cfg)?),
        crate::databento::PROVIDER => Arc::new(crate::databento::Databento::new(cfg)?),
        other => bail!("unknown provider {other:?}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every catalogued provider can be built, has a unique name and valid datasets, and every
    /// dataset's venue is a valid venue code.
    #[test]
    fn catalog_and_build_agree() {
        let mut names = std::collections::HashSet::new();
        for p in catalog() {
            assert!(names.insert(p.name), "duplicate provider {}", p.name);
            assert!(!p.datasets.is_empty(), "{}", p.name);
            for d in &p.datasets {
                assert!(
                    format!("X.{}", d.venue)
                        .parse::<fta_core::InstrumentId>()
                        .is_ok(),
                    "{}: venue {}",
                    p.name,
                    d.venue
                );
            }
            let cfg = Config {
                endpoint: p.default_endpoint.to_owned(),
                ..Config::default()
            };
            // Massive needs credentials for its S3 endpoint; everything else builds as-is.
            let built = build(p.name, &cfg);
            assert!(
                built.is_ok() || !p.credentials.is_empty(),
                "{}: {:?}",
                p.name,
                built.err()
            );
            if let Ok(b) = built {
                assert_eq!(b.info().name, p.name);
            }
        }
        assert_eq!(names.len(), 6);
        assert!(build("nope", &Config::default()).is_err());
    }
}
