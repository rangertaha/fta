//! The provider registry: every built-in provider, and building one from its configuration.

use crate::provider::{Config, Provider, ProviderInfo};
use anyhow::{Result, bail};
use std::sync::Arc;

/// Every built-in provider's description, by name.
pub fn catalog() -> Vec<ProviderInfo> {
    vec![crate::massive::info()]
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
        other => bail!("unknown provider {other:?}"),
    })
}
