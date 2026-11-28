//! The extension-point registry (`docs/design/06-extensibility.md` §7.2).
//!
//! Each extension point has a stable, versioned id. The trait or protobuf/WIT contract for a point
//! is added in the milestone that first needs it; until then the point is only registered here,
//! so ids can't drift or collide.

/// A registered extension point.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ExtensionPoint {
    /// Market-data provider (historical + live).
    Provider,
    /// Broker connector (stateless gateway).
    Broker,
    /// Indicator or feature.
    Indicator,
    /// Pre-trade risk rule (restrict-only).
    Risk,
    /// Execution algorithm.
    Algo,
    /// Simulation model (fill, fee, slippage, latency, queue).
    SimModel,
    /// Promotion-gate check.
    Gate,
    /// Placement policy.
    Placement,
    /// Secret-store backend.
    Secrets,
    /// Authentication / identity provider.
    Auth,
    /// Notifier (email, webhook, chat, push).
    Notify,
    /// Event hook (observe only).
    Hook,
    /// Contributed CLI/MCP operations.
    Ops,
    /// Portfolio allocation method.
    Allocator,
    /// Elastic compute (burst workers).
    Compute,
}

impl ExtensionPoint {
    /// Every registered point.
    pub const ALL: [Self; 15] = [
        Self::Provider,
        Self::Broker,
        Self::Indicator,
        Self::Risk,
        Self::Algo,
        Self::SimModel,
        Self::Gate,
        Self::Placement,
        Self::Secrets,
        Self::Auth,
        Self::Notify,
        Self::Hook,
        Self::Ops,
        Self::Allocator,
        Self::Compute,
    ];

    /// The stable id, e.g. `fta.ext.broker.v1`.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Provider => "fta.ext.provider.v1",
            Self::Broker => "fta.ext.broker.v1",
            Self::Indicator => "fta.ext.indicator.v1",
            Self::Risk => "fta.ext.risk.v1",
            Self::Algo => "fta.ext.algo.v1",
            Self::SimModel => "fta.ext.simmodel.v1",
            Self::Gate => "fta.ext.gate.v1",
            Self::Placement => "fta.ext.placement.v1",
            Self::Secrets => "fta.ext.secrets.v1",
            Self::Auth => "fta.ext.auth.v1",
            Self::Notify => "fta.ext.notify.v1",
            Self::Hook => "fta.ext.hook.v1",
            Self::Ops => "fta.ext.ops.v1",
            Self::Allocator => "fta.ext.allocator.v1",
            Self::Compute => "fta.ext.compute.v1",
        }
    }

    /// Looks up a point by id.
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_well_formed() {
        let ids: HashSet<_> = ExtensionPoint::ALL.iter().map(|p| p.id()).collect();
        assert_eq!(ids.len(), ExtensionPoint::ALL.len());
        for p in ExtensionPoint::ALL {
            let id = p.id();
            assert!(id.starts_with("fta.ext.") && id.ends_with(".v1"), "{id}");
            assert_eq!(ExtensionPoint::from_id(id), Some(p));
        }
        assert_eq!(ExtensionPoint::from_id("fta.ext.nope.v1"), None);
    }
}
