//! Time-based one-time passwords (RFC 6238; HMAC-SHA1, 30 s steps, 6 digits): the second factor
//! for human-only operations (`docs/design/05-operations-security.md` §6.5, invariant 9).
//!
//! These parameters are what authenticator apps support by default. Pure: callers pass `now` and
//! keep the last accepted step to refuse replays.

use fta_core::Nanos;

/// Step length (seconds).
pub const STEP_SECS: i64 = 30;
/// Code length.
pub const DIGITS: u32 = 6;
/// Accepted clock drift, in steps on each side.
pub const WINDOW: i64 = 1;

/// The time step containing `now`.
pub fn step(now: Nanos) -> i64 {
    now.raw().div_euclid(1_000_000_000).div_euclid(STEP_SECS)
}

/// The code for a given time step.
pub fn code_at(secret: &[u8], step: i64) -> u32 {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = <Hmac<sha1::Sha1> as KeyInit>::new_from_slice(secret)
        .unwrap_or_else(|_| unreachable!("HMAC accepts any key length"));
    mac.update(&(step as u64).to_be_bytes());
    let h = mac.finalize().into_bytes();
    let offset = usize::from(h[h.len() - 1] & 0x0f);
    let bin = (u32::from(h[offset]) & 0x7f) << 24
        | u32::from(h[offset + 1]) << 16
        | u32::from(h[offset + 2]) << 8
        | u32::from(h[offset + 3]);
    bin % 10u32.pow(DIGITS)
}

/// Why a code was rejected.
#[derive(Clone, Copy, PartialEq, Eq, Debug, thiserror::Error)]
pub enum Rejected {
    /// Not six digits.
    #[error("a code is 6 digits")]
    Malformed,
    /// Doesn't match any step in the window.
    #[error("wrong or expired code")]
    Wrong,
    /// Matches a step that was already used.
    #[error("this code was already used; wait for the next one")]
    Replayed,
}

/// Verifies `code` at `now` (±[`WINDOW`] steps). `last_used` is the last accepted step for this
/// secret; a code for that step or an earlier one is a replay. Returns the matched step.
pub fn verify(
    secret: &[u8],
    now: Nanos,
    code: &str,
    last_used: Option<i64>,
) -> Result<i64, Rejected> {
    let code = code.trim();
    if code.len() != DIGITS as usize || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Rejected::Malformed);
    }
    let want: u32 = code.parse().map_err(|_| Rejected::Malformed)?;
    let now_step = step(now);
    let matched = (-WINDOW..=WINDOW)
        .map(|d| now_step + d)
        .find(|s| code_at(secret, *s) == want);
    match (matched, last_used) {
        (None, _) => Err(Rejected::Wrong),
        (Some(s), Some(last)) if s <= last => Err(Rejected::Replayed),
        (Some(s), _) => Ok(s),
    }
}

/// RFC 4648 base32 (no padding), the format authenticator apps expect.
pub fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for &b in bytes {
        buf = (buf << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            out.push(char::from(ALPHABET[((buf >> (bits - 5)) & 31) as usize]));
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[((buf << (5 - bits)) & 31) as usize]));
    }
    out
}

/// Decodes RFC 4648 base32 (no padding; case-insensitive; spaces ignored).
pub fn base32_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let v = match c.to_ascii_uppercase() {
            c @ b'A'..=b'Z' => c - b'A',
            c @ b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        buf = (buf << 5) | u32::from(v);
        bits += 5;
        if bits >= 8 {
            out.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

/// An `otpauth://` URI for authenticator apps (paste it, or render it as a QR code).
pub fn otpauth_uri(issuer: &str, account: &str, secret: &[u8]) -> String {
    format!(
        "otpauth://totp/{issuer}:{account}?secret={}&issuer={issuer}&algorithm=SHA1&digits={DIGITS}&period={STEP_SECS}",
        base32(secret)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &[u8] = b"12345678901234567890";

    fn at(secs: i64) -> Nanos {
        Nanos::from_secs(secs).unwrap()
    }

    #[test]
    fn rfc6238_sha1_vectors() {
        // RFC 6238 Appendix B (8-digit values; the 6-digit code is the last six digits).
        for (t, expected) in [
            (59, 94_287_082u32),
            (1_111_111_109, 7_081_804),
            (1_234_567_890, 89_005_924),
            (2_000_000_000, 69_279_037),
        ] {
            assert_eq!(code_at(SEED, step(at(t))), expected % 1_000_000, "t={t}");
        }
    }

    #[test]
    fn window_and_replay() {
        let now = at(1_800_000_000);
        let s = step(now);
        let code = |st: i64| format!("{:06}", code_at(SEED, st));
        assert_eq!(verify(SEED, now, &code(s), None), Ok(s));
        assert_eq!(
            verify(SEED, now, &code(s - 1), None),
            Ok(s - 1),
            "one step of drift is accepted"
        );
        assert_eq!(verify(SEED, now, &code(s + 2), None), Err(Rejected::Wrong));
        assert_eq!(
            verify(SEED, now, &code(s), Some(s)),
            Err(Rejected::Replayed)
        );
        assert_eq!(
            verify(SEED, now, &code(s - 1), Some(s)),
            Err(Rejected::Replayed)
        );
        assert_eq!(verify(SEED, now, "12345", None), Err(Rejected::Malformed));
        assert_eq!(verify(SEED, now, "abcdef", None), Err(Rejected::Malformed));
    }

    #[test]
    fn base32_and_uri() {
        assert_eq!(base32(b""), "");
        assert_eq!(base32(b"f"), "MY");
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32(SEED), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!(
            base32_decode("gezd gnbv GY3TQOJQGEZDGNBVGY3TQOJQ").unwrap(),
            SEED
        );
        assert_eq!(base32_decode(&base32(b"foobar")).unwrap(), b"foobar");
        assert!(base32_decode("not base32!").is_none());
        let uri = otpauth_uri("fta", "alice", SEED);
        assert!(
            uri.starts_with("otpauth://totp/fta:alice?secret=GEZDGNBV")
                && uri.contains("period=30"),
            "{uri}"
        );
    }
}
