//! Principals, roles and authorization (`docs/design/05-operations-security.md` §6.5, invariant 9).
//!
//! Pure rules, no I/O: who may do what. Identity resolution (sockets, tokens) and storage live in
//! `fta-server`.
//!
//! Rules enforced here:
//! - every operation lists the roles allowed to perform it; `admin` may perform every operation;
//! - **AI principals can never hold `admin`**, must have a human **owner**, and are **denied
//!   human-only operations** whatever their roles;
//! - disabled principals are denied everything.

use fta_core::Nanos;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

/// Whether a principal is a person or an AI agent.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A person (CLI, phone).
    Human,
    /// An AI agent (MCP), always accountable to a human owner.
    Ai,
}

/// A role granted to a principal.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Read-only access.
    Viewer,
    /// Start, stop and operate servers and workloads.
    Operator,
    /// Develop, test, train and publish agents.
    Developer,
    /// Deploy to paper accounts.
    Trader,
    /// Everything, including membership, limits and live approval. Humans only.
    Admin,
}

impl Role {
    /// Every role.
    pub const ALL: [Self; 5] = [
        Self::Viewer,
        Self::Operator,
        Self::Developer,
        Self::Trader,
        Self::Admin,
    ];

    /// The role's lowercase name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Operator => "operator",
            Self::Developer => "developer",
            Self::Trader => "trader",
            Self::Admin => "admin",
        }
    }

    /// Parses a lowercase role name.
    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|r| r.name() == s)
    }
}

/// An actor: a person or an AI agent.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Principal {
    /// Unique name (see [`valid_name`]).
    pub name: String,
    /// Human or AI.
    pub kind: Kind,
    /// Granted roles.
    pub roles: BTreeSet<Role>,
    /// The accountable human, required for AI principals.
    pub owner: Option<String>,
    /// When the principal was created.
    pub created_at: Nanos,
    /// Disabled principals are denied every operation.
    #[serde(default)]
    pub disabled: bool,
}

/// Operations subject to authorization. Every API call maps to exactly one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Op {
    /// Show the calling principal.
    WhoAmI,
    /// Read server status.
    ServerStatus,
    /// Shut the server down.
    ServerShutdown,
    /// List principals.
    PrincipalList,
    /// Create a principal.
    PrincipalAdd,
    /// Remove a principal.
    PrincipalRemove,
    /// Read the audit log.
    AuditList,
    /// Verify the audit hash chain.
    AuditVerify,
    /// Read vault status (sealed, seal type).
    VaultStatus,
    /// Initialize the vault (create the KEK and its seal).
    VaultInit,
    /// Unseal the vault (provide a share or the passphrase).
    VaultUnseal,
    /// Seal the vault (forget the KEK). A restrictive action, open to operators.
    VaultSeal,
    /// List secret paths and versions (metadata only, never values).
    SecretList,
    /// Read a secret's version history (metadata only).
    SecretHistory,
    /// Read a secret's value.
    SecretGet,
    /// Write a new secret version.
    SecretPut,
    /// Destroy a secret and all its versions.
    SecretRemove,
    /// Enroll (or replace) one's own second factor (TOTP).
    TotpEnroll,
    /// Create the cluster CA and server certificate.
    RemoteInit,
    /// Issue a client certificate.
    RemoteIssue,
    /// Revoke a client certificate.
    RemoteRevoke,
    /// List client certificates.
    RemoteList,
    /// Run a backtest of an agent.
    RunBacktest,
    /// Read run reports.
    RunRead,
    /// Create, start, stop or remove deployments.
    DeployManage,
    /// Read deployments and their logs.
    DeployRead,
    /// Send a command to a running agent.
    AgentCall,
    /// Start or cancel backfills from data providers.
    DataSync,
    /// Read lake coverage, bars and backfill jobs.
    DataRead,
    /// Publish agent binaries to the registry.
    AgentPublish,
    /// Read the registry.
    AgentRead,
    /// Add or remove one's own publisher keys.
    PublisherManage,
}

const ANY: &[Role] = &Role::ALL;

impl Op {
    /// Every operation.
    pub const ALL: [Self; 32] = [
        Self::WhoAmI,
        Self::ServerStatus,
        Self::ServerShutdown,
        Self::PrincipalList,
        Self::PrincipalAdd,
        Self::PrincipalRemove,
        Self::AuditList,
        Self::AuditVerify,
        Self::VaultStatus,
        Self::VaultInit,
        Self::VaultUnseal,
        Self::VaultSeal,
        Self::SecretList,
        Self::SecretHistory,
        Self::SecretGet,
        Self::SecretPut,
        Self::SecretRemove,
        Self::TotpEnroll,
        Self::RemoteInit,
        Self::RemoteIssue,
        Self::RemoteRevoke,
        Self::RemoteList,
        Self::RunBacktest,
        Self::RunRead,
        Self::DeployManage,
        Self::DeployRead,
        Self::AgentCall,
        Self::DataSync,
        Self::DataRead,
        Self::AgentPublish,
        Self::AgentRead,
        Self::PublisherManage,
    ];

    /// Stable name used in the audit log, e.g. `principal.add`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::WhoAmI => "whoami",
            Self::ServerStatus => "server.status",
            Self::ServerShutdown => "server.shutdown",
            Self::PrincipalList => "principal.list",
            Self::PrincipalAdd => "principal.add",
            Self::PrincipalRemove => "principal.remove",
            Self::AuditList => "audit.list",
            Self::AuditVerify => "audit.verify",
            Self::VaultStatus => "vault.status",
            Self::VaultInit => "vault.init",
            Self::VaultUnseal => "vault.unseal",
            Self::VaultSeal => "vault.seal",
            Self::SecretList => "secret.list",
            Self::SecretHistory => "secret.history",
            Self::SecretGet => "secret.get",
            Self::SecretPut => "secret.put",
            Self::SecretRemove => "secret.remove",
            Self::TotpEnroll => "auth.totp_enroll",
            Self::RemoteInit => "remote.init",
            Self::RemoteIssue => "remote.issue",
            Self::RemoteRevoke => "remote.revoke",
            Self::RemoteList => "remote.list",
            Self::RunBacktest => "run.backtest",
            Self::RunRead => "run.read",
            Self::DeployManage => "deploy.manage",
            Self::DeployRead => "deploy.read",
            Self::AgentCall => "agent.call",
            Self::DataSync => "data.sync",
            Self::DataRead => "data.read",
            Self::AgentPublish => "agent.publish",
            Self::AgentRead => "agent.read",
            Self::PublisherManage => "publisher.manage",
        }
    }

    /// Roles allowed to perform the operation (`admin` is always allowed too).
    pub const fn allowed_roles(self) -> &'static [Role] {
        match self {
            Self::WhoAmI | Self::ServerStatus | Self::VaultStatus | Self::TotpEnroll => ANY,
            Self::RunRead => ANY,
            Self::RunBacktest => &[Role::Developer],
            Self::DeployRead => ANY,
            Self::DataRead => ANY,
            Self::AgentRead => ANY,
            Self::AgentPublish => &[Role::Developer],
            Self::PublisherManage => &[Role::Developer],
            Self::DataSync => &[Role::Developer, Role::Operator],
            Self::DeployManage => &[Role::Trader, Role::Operator],
            Self::AgentCall => &[Role::Developer, Role::Trader, Role::Operator],
            Self::ServerShutdown => &[Role::Operator],
            Self::PrincipalList | Self::PrincipalAdd | Self::PrincipalRemove => &[],
            Self::AuditList | Self::AuditVerify => &[Role::Operator],
            Self::VaultUnseal | Self::VaultSeal | Self::SecretList | Self::SecretHistory => {
                &[Role::Operator]
            }
            Self::VaultInit | Self::SecretGet | Self::SecretPut | Self::SecretRemove => &[],
            Self::RemoteInit | Self::RemoteIssue | Self::RemoteRevoke => &[],
            Self::RemoteList => &[Role::Operator],
        }
    }

    /// Human-only operations that need a second factor once the caller has enrolled one. The
    /// exceptions prove possession another way: unsealing needs shares or the passphrase, and
    /// enrollment verifies its own proof.
    pub const fn needs_step_up(self) -> bool {
        self.human_only() && !matches!(self, Self::VaultUnseal | Self::TotpEnroll)
    }

    /// Human-only operations are never performed by AI principals (invariant 9).
    pub const fn human_only(self) -> bool {
        matches!(
            self,
            Self::PrincipalAdd
                | Self::PrincipalRemove
                | Self::VaultInit
                | Self::VaultUnseal
                | Self::SecretGet
                | Self::SecretPut
                | Self::SecretRemove
                | Self::TotpEnroll
                | Self::RemoteInit
                | Self::RemoteIssue
                | Self::RemoteRevoke
        )
    }
}

/// Why an operation was denied.
#[derive(Clone, PartialEq, Eq, Debug, thiserror::Error)]
pub enum Denied {
    /// The principal is disabled.
    #[error("principal {0} is disabled")]
    Disabled(String),
    /// AI principals may not perform human-only operations.
    #[error("{op} is a human-only operation and {principal} is an AI principal")]
    HumanOnly {
        /// The operation.
        op: &'static str,
        /// The AI principal.
        principal: String,
    },
    /// None of the principal's roles allows the operation.
    #[error("{principal} lacks a role allowed to {op} (needs one of: {needed})")]
    MissingRole {
        /// The operation.
        op: &'static str,
        /// The principal.
        principal: String,
        /// Allowed roles, comma-separated.
        needed: String,
    },
}

/// Decides whether `p` may perform `op`.
pub fn authorize(p: &Principal, op: Op) -> Result<(), Denied> {
    if p.disabled {
        return Err(Denied::Disabled(p.name.clone()));
    }
    if p.kind == Kind::Ai && op.human_only() {
        return Err(Denied::HumanOnly {
            op: op.name(),
            principal: p.name.clone(),
        });
    }
    // AI principals never act as admin, even if a corrupted record grants it.
    let admin = p.kind == Kind::Human && p.roles.contains(&Role::Admin);
    if admin
        || op
            .allowed_roles()
            .iter()
            .any(|r| p.roles.contains(r) && *r != Role::Admin)
    {
        return Ok(());
    }
    let mut needed: Vec<&str> = op.allowed_roles().iter().map(|r| r.name()).collect();
    needed.push("admin");
    needed.dedup();
    Err(Denied::MissingRole {
        op: op.name(),
        principal: p.name.clone(),
        needed: needed.join(", "),
    })
}

/// Why a principal definition is invalid.
#[derive(Clone, PartialEq, Eq, Debug, thiserror::Error)]
pub enum Invalid {
    /// The name doesn't match the allowed format.
    #[error(
        "invalid name {0:?}: use 1-64 characters from a-z, 0-9, '-', '_' and '.', starting with a letter"
    )]
    Name(String),
    /// No roles were given.
    #[error("a principal needs at least one role")]
    NoRoles,
    /// AI principals can't be admins.
    #[error("AI principals cannot hold the admin role")]
    AiAdmin,
    /// AI principals need an owner.
    #[error("AI principals need an owner (an existing human principal)")]
    AiWithoutOwner,
    /// The owner must be an existing human principal.
    #[error("owner {0:?} is not an existing human principal")]
    BadOwner(String),
    /// Humans don't have owners.
    #[error("only AI principals have an owner")]
    HumanWithOwner,
}

/// `true` if `name` is a valid principal name.
pub fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z'))
        && name.len() <= 64
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

/// Validates a new principal. `owner_kind` is the kind of the named owner, if it exists.
pub fn validate(p: &Principal, owner_kind: Option<Kind>) -> Result<(), Invalid> {
    if !valid_name(&p.name) {
        return Err(Invalid::Name(p.name.clone()));
    }
    if p.roles.is_empty() {
        return Err(Invalid::NoRoles);
    }
    match p.kind {
        Kind::Ai => {
            if p.roles.contains(&Role::Admin) {
                return Err(Invalid::AiAdmin);
            }
            let owner = p.owner.as_ref().ok_or(Invalid::AiWithoutOwner)?;
            if owner_kind != Some(Kind::Human) {
                return Err(Invalid::BadOwner(owner.clone()));
            }
        }
        Kind::Human => {
            if p.owner.is_some() {
                return Err(Invalid::HumanWithOwner);
            }
        }
    }
    Ok(())
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Human => "human",
            Self::Ai => "ai",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn principal(kind: Kind, roles: &[Role]) -> Principal {
        Principal {
            name: "p".into(),
            kind,
            roles: roles.iter().copied().collect(),
            owner: (kind == Kind::Ai).then(|| "alice".into()),
            created_at: Nanos::EPOCH,
            disabled: false,
        }
    }

    #[test]
    fn role_matrix() {
        let viewer = principal(Kind::Human, &[Role::Viewer]);
        assert!(authorize(&viewer, Op::ServerStatus).is_ok());
        assert!(authorize(&viewer, Op::ServerShutdown).is_err());
        let operator = principal(Kind::Human, &[Role::Operator]);
        assert!(authorize(&operator, Op::ServerShutdown).is_ok());
        assert!(authorize(&operator, Op::AuditList).is_ok());
        assert!(authorize(&operator, Op::PrincipalAdd).is_err());
        let admin = principal(Kind::Human, &[Role::Admin]);
        for op in Op::ALL {
            assert!(authorize(&admin, op).is_ok(), "{op:?}");
        }
    }

    /// Invariant 11: no AI principal can read or write a secret value, whatever its roles.
    #[test]
    fn ai_never_touches_secret_values() {
        let ai = principal(Kind::Ai, &Role::ALL);
        for op in [
            Op::SecretGet,
            Op::SecretPut,
            Op::SecretRemove,
            Op::VaultInit,
            Op::VaultUnseal,
        ] {
            assert!(authorize(&ai, op).is_err(), "{op:?}");
        }
        let operator = principal(Kind::Human, &[Role::Operator]);
        assert!(authorize(&operator, Op::SecretList).is_ok());
        assert!(
            authorize(&operator, Op::SecretGet).is_err(),
            "values are admin-only"
        );
    }

    #[test]
    fn disabled_is_denied_everything() {
        let mut admin = principal(Kind::Human, &[Role::Admin]);
        admin.disabled = true;
        for op in Op::ALL {
            assert!(matches!(authorize(&admin, op), Err(Denied::Disabled(_))));
        }
    }

    #[test]
    fn validation() {
        let ok_ai = principal(Kind::Ai, &[Role::Developer]);
        assert_eq!(validate(&ok_ai, Some(Kind::Human)), Ok(()));
        assert_eq!(
            validate(&ok_ai, Some(Kind::Ai)),
            Err(Invalid::BadOwner("alice".into()))
        );
        assert_eq!(
            validate(&ok_ai, None),
            Err(Invalid::BadOwner("alice".into()))
        );
        assert_eq!(
            validate(&principal(Kind::Ai, &[Role::Admin]), Some(Kind::Human)),
            Err(Invalid::AiAdmin)
        );
        let mut orphan = principal(Kind::Ai, &[Role::Viewer]);
        orphan.owner = None;
        assert_eq!(validate(&orphan, None), Err(Invalid::AiWithoutOwner));
        let mut owned_human = principal(Kind::Human, &[Role::Viewer]);
        owned_human.owner = Some("x".into());
        assert_eq!(validate(&owned_human, None), Err(Invalid::HumanWithOwner));
        assert_eq!(
            validate(&principal(Kind::Human, &[]), None),
            Err(Invalid::NoRoles)
        );
        for bad in ["", "Alice", "1bot", "a b", &"a".repeat(65)] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(valid_name("research-bot.2"));
    }

    fn any_kind() -> impl Strategy<Value = Kind> {
        prop_oneof![Just(Kind::Human), Just(Kind::Ai)]
    }

    fn any_roles() -> impl Strategy<Value = BTreeSet<Role>> {
        proptest::collection::btree_set(proptest::sample::select(Role::ALL.to_vec()), 0..=5)
    }

    proptest! {
        /// Invariant 9: an AI principal is never authorized for a human-only operation, and never
        /// gains admin power, whatever roles its (possibly corrupted) record claims.
        #[test]
        fn ai_never_gets_human_only_or_admin_powers(roles in any_roles(), op_idx in 0usize..Op::ALL.len()) {
            let op = Op::ALL[op_idx];
            let ai = Principal { roles: roles.clone(), ..principal(Kind::Ai, &[]) };
            if op.human_only() {
                prop_assert!(authorize(&ai, op).is_err());
            }
            let without_admin: BTreeSet<Role> = roles.iter().copied().filter(|r| *r != Role::Admin).collect();
            let ai_no_admin = Principal { roles: without_admin, ..ai.clone() };
            prop_assert_eq!(authorize(&ai, op).is_ok(), authorize(&ai_no_admin, op).is_ok());
        }

        #[test]
        fn validated_ai_principals_never_hold_admin(kind in any_kind(), roles in any_roles()) {
            let p = Principal { roles, ..principal(kind, &[]) };
            if validate(&p, Some(Kind::Human)).is_ok() && p.kind == Kind::Ai {
                prop_assert!(!p.roles.contains(&Role::Admin));
            }
        }
    }
}
