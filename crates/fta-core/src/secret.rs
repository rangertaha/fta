//! [`Secret`]: a wrapper for sensitive values (keys, passphrases, tokens, secret values).
//!
//! - The contents are **zeroed when dropped**.
//! - There is **no `Display`, `Serialize` or `Clone`**, and `Debug` prints `Secret(<redacted>)`, so
//!   a secret can't reach a log, a trace or an API response by accident
//!   (`docs/design/05-operations-security.md` §6.6, invariant 11).
//! - Reading it requires an explicit [`Secret::expose`].

use std::fmt;
use zeroize::Zeroize;

/// A sensitive value, zeroed on drop and redacted in `Debug`.
pub struct Secret<T: Zeroize>(Box<T>);

impl<T: Zeroize> Secret<T> {
    /// Wraps a value.
    pub fn new(value: T) -> Self {
        Self(Box::new(value))
    }

    /// Reads the value. Keep the borrow short, and never log or format it.
    pub fn expose(&self) -> &T {
        &self.0
    }
}

impl<T: Zeroize> Drop for Secret<T> {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl<T: Zeroize> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

impl<T: Zeroize> From<T> for Secret<T> {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_prints_its_value() {
        let s = Secret::new(String::from("hunter2"));
        assert_eq!(format!("{s:?}"), "Secret(<redacted>)");
        assert_eq!(format!("{:?}", Some(&s)), "Some(Secret(<redacted>))");
        assert_eq!(s.expose(), "hunter2");
    }
}
