//! A tamper-evident, append-only audit log (`docs/design/05-operations-security.md` §6.1).
//!
//! Every entry commits to the hash of the previous entry (a hash chain). Editing, reordering or
//! deleting any entry breaks every hash after it, and [`verify`] reports the first broken entry.
//! The log is append-only by construction: [`AuditChain`] only appends.

use fta_core::{ContentHash, Nanos};
use serde::{Deserialize, Serialize};

/// The `prev` hash of the first entry.
pub const GENESIS: ContentHash = ContentHash::from_bytes([0; 32]);

/// The result of an audited operation.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Authorized and completed.
    Allowed,
    /// Refused by authorization.
    Denied,
    /// Authorized but failed.
    Failed,
}

impl Outcome {
    const fn tag(self) -> u8 {
        match self {
            Self::Allowed => 1,
            Self::Denied => 2,
            Self::Failed => 3,
        }
    }
}

/// One audit-log entry.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Position in the log, starting at 1, without gaps.
    pub seq: u64,
    /// When the operation happened.
    pub ts: Nanos,
    /// Who performed it.
    pub principal: String,
    /// The operation name (e.g. `principal.add`).
    pub op: String,
    /// What happened.
    pub outcome: Outcome,
    /// Free-text detail (arguments, denial reason). Never contains secrets.
    pub detail: String,
    /// Hash of the previous entry ([`GENESIS`] for the first).
    pub prev: ContentHash,
    /// Hash of this entry's fields and `prev`.
    pub hash: ContentHash,
}

fn put_field(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(bytes);
}

/// The hash of an entry's content. Fields are length-prefixed, so no two different entries
/// share an encoding.
pub fn entry_hash(
    seq: u64,
    ts: Nanos,
    principal: &str,
    op: &str,
    outcome: Outcome,
    detail: &str,
    prev: &ContentHash,
) -> ContentHash {
    let mut buf = Vec::with_capacity(128 + principal.len() + op.len() + detail.len());
    buf.extend_from_slice(b"fta.audit.v1");
    buf.extend_from_slice(&seq.to_be_bytes());
    buf.extend_from_slice(&ts.raw().to_be_bytes());
    put_field(&mut buf, principal.as_bytes());
    put_field(&mut buf, op.as_bytes());
    buf.push(outcome.tag());
    put_field(&mut buf, detail.as_bytes());
    buf.extend_from_slice(prev.as_bytes());
    ContentHash::of(&buf)
}

/// The head of the chain: what the next entry links to.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct AuditChain {
    /// Sequence number of the last entry (0 when empty).
    pub last_seq: u64,
    /// Hash of the last entry ([`GENESIS`] when empty).
    pub last_hash: ContentHash,
}

impl Default for AuditChain {
    fn default() -> Self {
        Self {
            last_seq: 0,
            last_hash: GENESIS,
        }
    }
}

impl AuditChain {
    /// Creates the next entry and advances the head.
    pub fn append(
        &mut self,
        ts: Nanos,
        principal: &str,
        op: &str,
        outcome: Outcome,
        detail: &str,
    ) -> AuditEntry {
        let seq = self.last_seq + 1;
        let prev = self.last_hash;
        let hash = entry_hash(seq, ts, principal, op, outcome, detail, &prev);
        self.last_seq = seq;
        self.last_hash = hash;
        AuditEntry {
            seq,
            ts,
            principal: principal.to_owned(),
            op: op.to_owned(),
            outcome,
            detail: detail.to_owned(),
            prev,
            hash,
        }
    }
}

/// The first problem found by [`verify`].
#[derive(Clone, PartialEq, Eq, Debug, thiserror::Error)]
#[error("audit entry {seq}: {reason}")]
pub struct Broken {
    /// The first bad entry's sequence number (or the expected one, for a gap).
    pub seq: u64,
    /// What is wrong.
    pub reason: &'static str,
}

/// Verifies a complete log, in order from the first entry. Returns the head on success.
pub fn verify<'a>(entries: impl IntoIterator<Item = &'a AuditEntry>) -> Result<AuditChain, Broken> {
    let mut head = AuditChain::default();
    for e in entries {
        let expected = head.last_seq + 1;
        if e.seq != expected {
            return Err(Broken {
                seq: expected,
                reason: "missing or out-of-order entry",
            });
        }
        if e.prev != head.last_hash {
            return Err(Broken {
                seq: e.seq,
                reason: "does not link to the previous entry",
            });
        }
        if e.hash
            != entry_hash(
                e.seq,
                e.ts,
                &e.principal,
                &e.op,
                e.outcome,
                &e.detail,
                &e.prev,
            )
        {
            return Err(Broken {
                seq: e.seq,
                reason: "content does not match its hash (modified)",
            });
        }
        head = AuditChain {
            last_seq: e.seq,
            last_hash: e.hash,
        };
    }
    Ok(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(n: u64) -> Vec<AuditEntry> {
        let mut chain = AuditChain::default();
        (0..n)
            .map(|i| {
                let i = i as i64;
                chain.append(
                    Nanos::from_raw(i),
                    "alice",
                    "server.status",
                    Outcome::Allowed,
                    "",
                )
            })
            .collect()
    }

    #[test]
    fn valid_log_verifies() {
        let entries = log(5);
        let head = verify(&entries).unwrap();
        assert_eq!(head.last_seq, 5);
        assert_eq!(head.last_hash, entries[4].hash);
        assert_eq!(verify(&[]).unwrap(), AuditChain::default());
    }

    #[test]
    fn detects_modification_deletion_and_reordering() {
        let entries = log(5);

        let mut modified = entries.clone();
        modified[2].detail = "edited".into();
        assert_eq!(verify(&modified).unwrap_err().seq, 3);

        let mut deleted = entries.clone();
        deleted.remove(1);
        assert_eq!(verify(&deleted).unwrap_err().seq, 2);

        let mut swapped = entries.clone();
        swapped.swap(3, 4);
        assert_eq!(verify(&swapped).unwrap_err().seq, 4);

        // Rewriting an entry *and* its hash still breaks the link from the next entry.
        let mut rehashed = entries.clone();
        rehashed[1].outcome = Outcome::Denied;
        let e = &rehashed[1];
        rehashed[1].hash = entry_hash(
            e.seq,
            e.ts,
            &e.principal,
            &e.op,
            e.outcome,
            &e.detail,
            &e.prev,
        );
        assert_eq!(verify(&rehashed).unwrap_err().seq, 3);
    }

    #[test]
    fn serde_round_trip() {
        let e = log(1).remove(0);
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"outcome\":\"allowed\""), "{json}");
        let back: AuditEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
    }
}
