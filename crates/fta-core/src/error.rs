//! Errors for parsing and validating core types.

/// An error produced while parsing or validating a core type.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// A decimal string could not be parsed as a fixed-point value.
    #[error("invalid decimal {input:?}: {reason}")]
    InvalidDecimal {
        /// The rejected input.
        input: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// An identifier did not match the required format.
    #[error("invalid {kind} {input:?}: {reason}")]
    InvalidId {
        /// Which identifier kind (e.g. `"symbol"`, `"venue"`).
        kind: &'static str,
        /// The rejected input.
        input: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// A content hash string was not 64 lowercase hex characters.
    #[error("invalid content hash {0:?}")]
    InvalidHash(String),
}
