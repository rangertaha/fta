//! Instrument identifiers: `SYMBOL.VENUE` (`docs/design/03-data.md` §4.1).
//!
//! - **Venue**: an ISO 10383 MIC (e.g. `XNYS`) or an fta-assigned code for venues without one
//!   (e.g. `COINBASE`, `KRAKEN`). 1–16 characters from `A–Z`, `0–9`, `_`.
//! - **Symbol**: the venue's symbol (e.g. `BTC-USD`, `XBT/USD`, `BRK.B`). 1–64 printable ASCII
//!   characters from `A–Z a–z 0–9 - _ / : .`. Symbols may contain `.`; the id splits at the
//!   **last** `.`.

use crate::CoreError;
use std::fmt;
use std::str::FromStr;

/// A venue code (MIC or fta-assigned).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Venue(String);

/// A venue-specific symbol.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Symbol(String);

/// An instrument: a symbol on a venue, written `SYMBOL.VENUE`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct InstrumentId {
    symbol: Symbol,
    venue: Venue,
}

impl Venue {
    /// Validates and creates a venue code.
    pub fn new(code: &str) -> Result<Self, CoreError> {
        let err = |reason| CoreError::InvalidId {
            kind: "venue",
            input: code.to_owned(),
            reason,
        };
        if code.is_empty() || code.len() > 16 {
            return Err(err("must be 1-16 characters"));
        }
        if !code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return Err(err("only A-Z, 0-9 and '_' are allowed"));
        }
        Ok(Self(code.to_owned()))
    }

    /// The code as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Symbol {
    /// Validates and creates a symbol.
    pub fn new(symbol: &str) -> Result<Self, CoreError> {
        let err = |reason| CoreError::InvalidId {
            kind: "symbol",
            input: symbol.to_owned(),
            reason,
        };
        if symbol.is_empty() || symbol.len() > 64 {
            return Err(err("must be 1-64 characters"));
        }
        if !symbol
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b':' | b'.'))
        {
            return Err(err("only A-Z a-z 0-9 - _ / : . are allowed"));
        }
        if symbol.starts_with('.') || symbol.ends_with('.') {
            return Err(err("must not start or end with '.'"));
        }
        Ok(Self(symbol.to_owned()))
    }

    /// The symbol as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl InstrumentId {
    /// Creates an instrument id from its parts.
    pub fn new(symbol: Symbol, venue: Venue) -> Self {
        Self { symbol, venue }
    }

    /// The symbol part.
    pub fn symbol(&self) -> &Symbol {
        &self.symbol
    }

    /// The venue part.
    pub fn venue(&self) -> &Venue {
        &self.venue
    }
}

impl FromStr for InstrumentId {
    type Err = CoreError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (symbol, venue) = s.rsplit_once('.').ok_or_else(|| CoreError::InvalidId {
            kind: "instrument id",
            input: s.to_owned(),
            reason: "expected SYMBOL.VENUE",
        })?;
        Ok(Self::new(Symbol::new(symbol)?, Venue::new(venue)?))
    }
}

impl fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.symbol.0, self.venue.0)
    }
}

impl fmt::Display for Venue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(feature = "serde")]
mod serde_impls {
    use super::*;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    impl Serialize for InstrumentId {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            s.collect_str(self)
        }
    }

    impl<'de> Deserialize<'de> for InstrumentId {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            let s = String::deserialize(d)?;
            s.parse().map_err(serde::de::Error::custom)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_forms() {
        for (input, sym, venue) in [
            ("BTC-USD.COINBASE", "BTC-USD", "COINBASE"),
            ("XBT/USD.KRAKEN", "XBT/USD", "KRAKEN"),
            ("BRK.B.XNYS", "BRK.B", "XNYS"),
            ("ES:Z26.XCME", "ES:Z26", "XCME"),
        ] {
            let id: InstrumentId = input.parse().unwrap();
            assert_eq!(id.symbol().as_str(), sym);
            assert_eq!(id.venue().as_str(), venue);
            assert_eq!(id.to_string(), input);
        }
    }

    #[test]
    fn rejects_invalid() {
        for bad in [
            "BTCUSD",
            ".COINBASE",
            "BTC-USD.",
            "BTC USD.COINBASE",
            "BTC-USD.coinbase",
            "BTC-USD.TOO_LONG_VENUE_CODE_X",
        ] {
            assert!(bad.parse::<InstrumentId>().is_err(), "accepted {bad:?}");
        }
    }
}
