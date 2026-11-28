//! The secrets vault's pure logic (`docs/design/05-operations-security.md` §6.6, invariant 11).
//!
//! **Envelope encryption**:
//! - each secret version is encrypted with its own random **data key (DEK)**, using
//!   XChaCha20-Poly1305;
//! - the DEK is wrapped by the vault's **key-encryption key (KEK)**;
//! - both encryptions bind the secret's path and version as associated data, so ciphertexts can't
//!   be moved between secrets or versions.
//!
//! **Seals** protect the KEK at rest:
//! - `passphrase`: Argon2id;
//! - `shamir`: K-of-N shares ([`shamir`]); only a check value is stored.
//!
//! Sans-IO: callers supply all randomness (keys, nonces, salts, polynomial coefficients).

use fta_core::{ContentHash, Nanos, Secret};
use serde::{Deserialize, Serialize};

/// Key length (bytes).
pub const KEY_LEN: usize = 32;
/// XChaCha20-Poly1305 nonce length (bytes).
pub const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const CHECK: &[u8] = b"fta.vault.check.v1";

/// Vault errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VaultError {
    /// Decryption failed: wrong key, tampered data, or wrong path/version binding.
    #[error("decryption failed (wrong key or tampered data)")]
    Decrypt,
    /// A malformed record or input.
    #[error("invalid: {0}")]
    Invalid(&'static str),
    /// Key derivation failed.
    #[error("key derivation failed: {0}")]
    Kdf(String),
}

/// A 256-bit key, zeroed on drop.
pub type Key = Secret<[u8; KEY_LEN]>;

/// Encrypts `msg` with associated data `aad`; returns `nonce || ciphertext || tag`.
pub fn aead_seal(key: &Key, nonce: &[u8; NONCE_LEN], msg: &[u8], aad: &[u8]) -> Vec<u8> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::{XChaCha20Poly1305, XNonce};
    let cipher = XChaCha20Poly1305::new(&chacha20poly1305::Key::from(*key.expose()));
    let ct = cipher
        .encrypt(&XNonce::from(*nonce), Payload { msg, aad })
        .unwrap_or_default(); // Encryption only fails for messages over ~256 GiB.
    let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ct);
    out
}

/// Decrypts the output of [`aead_seal`].
pub fn aead_open(key: &Key, sealed: &[u8], aad: &[u8]) -> Result<Secret<Vec<u8>>, VaultError> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::{XChaCha20Poly1305, XNonce};
    if sealed.len() < NONCE_LEN + TAG_LEN {
        return Err(VaultError::Decrypt);
    }
    let (nonce, ct) = sealed.split_at(NONCE_LEN);
    let nonce: [u8; NONCE_LEN] = nonce.try_into().map_err(|_| VaultError::Decrypt)?;
    let cipher = XChaCha20Poly1305::new(&chacha20poly1305::Key::from(*key.expose()));
    cipher
        .decrypt(&XNonce::from(nonce), Payload { msg: ct, aad })
        .map(Secret::new)
        .map_err(|_| VaultError::Decrypt)
}

/// Argon2id parameters.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Kdf {
    /// Memory in KiB.
    pub m_kib: u32,
    /// Iterations.
    pub t: u32,
    /// Parallelism.
    pub p: u32,
}

impl Kdf {
    /// Production defaults: 64 MiB, 3 iterations, 1 lane (OWASP guidance for Argon2id).
    pub const DEFAULT: Self = Self {
        m_kib: 64 * 1024,
        t: 3,
        p: 1,
    };
}

/// Derives a key from a passphrase with Argon2id.
pub fn derive_key(passphrase: &[u8], salt: &[u8; 16], kdf: Kdf) -> Result<Key, VaultError> {
    use argon2::{Algorithm, Argon2, Params, Version};
    let params = Params::new(kdf.m_kib, kdf.t, kdf.p, Some(KEY_LEN))
        .map_err(|e| VaultError::Kdf(e.to_string()))?;
    let mut out = [0u8; KEY_LEN];
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(passphrase, salt, &mut out)
        .map_err(|e| VaultError::Kdf(e.to_string()))?;
    Ok(Secret::new(out))
}

/// How the KEK is protected at rest.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SealConfig {
    /// KEK wrapped by an Argon2id-derived key.
    Passphrase {
        /// KDF parameters.
        kdf: Kdf,
        /// Salt.
        #[serde(with = "hexbytes")]
        salt: Vec<u8>,
        /// The KEK, sealed with the derived key.
        #[serde(with = "hexbytes")]
        wrapped_kek: Vec<u8>,
    },
    /// KEK split into `shares` Shamir shares; any `threshold` of them reconstruct it.
    Shamir {
        /// Total shares.
        shares: u8,
        /// Shares needed to unseal.
        threshold: u8,
    },
}

/// Vault metadata stored in the clear (it contains no secret).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct VaultMeta {
    /// Format version.
    pub format: u32,
    /// The seal.
    pub seal: SealConfig,
    /// A known plaintext sealed with the KEK, to check a candidate KEK.
    #[serde(with = "hexbytes")]
    pub check: Vec<u8>,
    /// When the vault was initialized.
    pub created_at: Nanos,
}

impl VaultMeta {
    /// Builds metadata for a new vault with key `kek`.
    pub fn new(
        seal: SealConfig,
        kek: &Key,
        check_nonce: &[u8; NONCE_LEN],
        created_at: Nanos,
    ) -> Self {
        Self {
            format: 1,
            seal,
            check: aead_seal(kek, check_nonce, CHECK, CHECK),
            created_at,
        }
    }

    /// `true` if `kek` is this vault's key.
    pub fn accepts(&self, kek: &Key) -> bool {
        aead_open(kek, &self.check, CHECK).is_ok_and(|p| p.expose().as_slice() == CHECK)
    }

    /// Unwraps the KEK of a passphrase seal.
    pub fn unseal_with_passphrase(&self, passphrase: &[u8]) -> Result<Key, VaultError> {
        let SealConfig::Passphrase {
            kdf,
            salt,
            wrapped_kek,
        } = &self.seal
        else {
            return Err(VaultError::Invalid(
                "this vault is not sealed with a passphrase",
            ));
        };
        let salt: [u8; 16] = salt
            .as_slice()
            .try_into()
            .map_err(|_| VaultError::Invalid("salt"))?;
        let wrapping = derive_key(passphrase, &salt, *kdf)?;
        let kek = aead_open(&wrapping, wrapped_kek, b"fta.vault.kek")?;
        let kek: [u8; KEY_LEN] = kek
            .expose()
            .as_slice()
            .try_into()
            .map_err(|_| VaultError::Invalid("kek length"))?;
        let kek = Secret::new(kek);
        if self.accepts(&kek) {
            Ok(kek)
        } else {
            Err(VaultError::Decrypt)
        }
    }
}

/// Wraps a KEK for a passphrase seal.
pub fn passphrase_seal(
    kek: &Key,
    passphrase: &[u8],
    salt: [u8; 16],
    kdf: Kdf,
    nonce: &[u8; NONCE_LEN],
) -> Result<SealConfig, VaultError> {
    let wrapping = derive_key(passphrase, &salt, kdf)?;
    Ok(SealConfig::Passphrase {
        kdf,
        salt: salt.to_vec(),
        wrapped_kek: aead_seal(&wrapping, nonce, kek.expose(), b"fta.vault.kek"),
    })
}

/// One encrypted version of a secret.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SecretVersion {
    /// Version number, from 1.
    pub version: u32,
    /// When it was written.
    pub created_at: Nanos,
    /// Who wrote it.
    pub created_by: String,
    /// The DEK, sealed with the KEK.
    #[serde(with = "hexbytes")]
    pub wrapped_dek: Vec<u8>,
    /// The value, sealed with the DEK.
    #[serde(with = "hexbytes")]
    pub ciphertext: Vec<u8>,
}

/// A secret: its path and every version (newest last).
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SecretRecord {
    /// Path, e.g. `broker/coinbase/main`.
    pub path: String,
    /// Versions, oldest first.
    pub versions: Vec<SecretVersion>,
}

fn aad(kind: &str, path: &str, version: u32) -> Vec<u8> {
    format!("fta.vault.v1|{kind}|{path}|{version}").into_bytes()
}

/// Randomness for one secret version: a fresh DEK and two nonces.
pub struct VersionRandomness {
    /// The data key.
    pub dek: Key,
    /// Nonce for wrapping the DEK.
    pub dek_nonce: [u8; NONCE_LEN],
    /// Nonce for the value.
    pub value_nonce: [u8; NONCE_LEN],
}

/// Encrypts `value` as version `version` of `path`.
pub fn encrypt_version(
    kek: &Key,
    path: &str,
    version: u32,
    value: &[u8],
    rnd: &VersionRandomness,
    created_at: Nanos,
    created_by: &str,
) -> SecretVersion {
    SecretVersion {
        version,
        created_at,
        created_by: created_by.to_owned(),
        wrapped_dek: aead_seal(
            kek,
            &rnd.dek_nonce,
            rnd.dek.expose(),
            &aad("dek", path, version),
        ),
        ciphertext: aead_seal(
            &rnd.dek,
            &rnd.value_nonce,
            value,
            &aad("value", path, version),
        ),
    }
}

/// Decrypts version `v` of `path`.
pub fn decrypt_version(
    kek: &Key,
    path: &str,
    v: &SecretVersion,
) -> Result<Secret<Vec<u8>>, VaultError> {
    let dek = aead_open(kek, &v.wrapped_dek, &aad("dek", path, v.version))?;
    let dek: [u8; KEY_LEN] = dek
        .expose()
        .as_slice()
        .try_into()
        .map_err(|_| VaultError::Invalid("dek length"))?;
    aead_open(
        &Secret::new(dek),
        &v.ciphertext,
        &aad("value", path, v.version),
    )
}

/// `true` if `path` is a valid secret path: 1–8 `/`-separated segments of `a–z 0–9 . _ -`, each
/// 1–64 characters, not `.` or `..`.
pub fn valid_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    (1..=8).contains(&segments.len())
        && segments.iter().all(|s| {
            !s.is_empty()
                && s.len() <= 64
                && *s != "."
                && *s != ".."
                && s.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
        })
}

/// Shamir secret sharing over GF(2⁸) (AES polynomial), byte-wise.
///
/// Share strings are `fta-share-` + hex(`x || y || checksum`), where the 4-byte checksum (SHA-256)
/// catches typing errors before reconstruction is attempted. Fewer than `threshold` shares reveal
/// nothing about the secret.
pub mod shamir {
    use super::{ContentHash, VaultError};

    const fn tables() -> ([u8; 256], [u8; 256]) {
        let mut exp = [0u8; 256];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        let mut i = 0;
        while i < 255 {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
            // Multiply by the generator 3: x * 2 ^ x, reduced by 0x11b.
            let mut x2 = x << 1;
            if x2 & 0x100 != 0 {
                x2 ^= 0x11b;
            }
            x = x2 ^ x;
            i += 1;
        }
        exp[255] = exp[0];
        (exp, log)
    }

    const TABLES: ([u8; 256], [u8; 256]) = tables();

    fn mul(a: u8, b: u8) -> u8 {
        if a == 0 || b == 0 {
            return 0;
        }
        let (exp, log) = &TABLES;
        exp[(usize::from(log[a as usize]) + usize::from(log[b as usize])) % 255]
    }

    fn div(a: u8, b: u8) -> u8 {
        debug_assert!(b != 0);
        if a == 0 {
            return 0;
        }
        let (exp, log) = &TABLES;
        exp[(usize::from(log[a as usize]) + 255 - usize::from(log[b as usize])) % 255]
    }

    /// One share: x-coordinate (1–255) and one y byte per secret byte.
    #[derive(Clone, PartialEq, Eq, Debug)]
    pub struct Share {
        /// x-coordinate.
        pub x: u8,
        /// y values.
        pub y: Vec<u8>,
    }

    fn checksum(x: u8, y: &[u8]) -> [u8; 4] {
        let mut buf = b"fta.share.v1".to_vec();
        buf.push(x);
        buf.extend_from_slice(y);
        let h = ContentHash::of(&buf);
        let b = h.as_bytes();
        [b[0], b[1], b[2], b[3]]
    }

    impl Share {
        /// Encodes the share for a human to store.
        pub fn encode(&self) -> String {
            let mut bytes = vec![self.x];
            bytes.extend_from_slice(&self.y);
            bytes.extend_from_slice(&checksum(self.x, &self.y));
            format!("fta-share-{}", super::hexbytes::encode(&bytes))
        }

        /// Decodes and checks a share string.
        pub fn decode(s: &str) -> Result<Self, VaultError> {
            let hex = s
                .trim()
                .strip_prefix("fta-share-")
                .ok_or(VaultError::Invalid("a share starts with fta-share-"))?;
            let bytes = super::hexbytes::decode(hex)
                .ok_or(VaultError::Invalid("share is not valid hex"))?;
            if bytes.len() < 6 {
                return Err(VaultError::Invalid("share is too short"));
            }
            let (body, sum) = bytes.split_at(bytes.len() - 4);
            let (x, y) = (body[0], body[1..].to_vec());
            if x == 0 || checksum(x, &y) != sum {
                return Err(VaultError::Invalid("share checksum mismatch (typo?)"));
            }
            Ok(Self { x, y })
        }
    }

    /// Splits `secret` into `n` shares, any `k` of which reconstruct it. `random` must hold
    /// `secret.len() * (k - 1)` uniformly random bytes.
    pub fn split(secret: &[u8], n: u8, k: u8, random: &[u8]) -> Result<Vec<Share>, VaultError> {
        if k < 2 || n < k {
            return Err(VaultError::Invalid("need 2 <= threshold <= shares"));
        }
        let degree = usize::from(k - 1);
        if random.len() != secret.len() * degree {
            return Err(VaultError::Invalid("wrong amount of randomness"));
        }
        let mut shares: Vec<Share> = (1..=n)
            .map(|x| Share {
                x,
                y: Vec::with_capacity(secret.len()),
            })
            .collect();
        for (i, &s) in secret.iter().enumerate() {
            let coeffs = &random[i * degree..(i + 1) * degree];
            for share in &mut shares {
                // Horner: s + c1*x + c2*x^2 + ...
                let mut y = 0u8;
                for &c in coeffs.iter().rev() {
                    y = mul(y, share.x) ^ c;
                }
                y = mul(y, share.x) ^ s;
                share.y.push(y);
            }
        }
        Ok(shares)
    }

    /// Reconstructs the secret from shares (Lagrange interpolation at 0). With fewer than the
    /// threshold, the result is unrelated to the secret; callers check it (`VaultMeta::accepts`).
    pub fn combine(shares: &[Share]) -> Result<Vec<u8>, VaultError> {
        let first = shares.first().ok_or(VaultError::Invalid("no shares"))?;
        let len = first.y.len();
        for (i, a) in shares.iter().enumerate() {
            if a.x == 0 || a.y.len() != len {
                return Err(VaultError::Invalid("inconsistent shares"));
            }
            if shares[..i].iter().any(|b| b.x == a.x) {
                return Err(VaultError::Invalid("duplicate share"));
            }
        }
        let mut secret = vec![0u8; len];
        for (j, sj) in shares.iter().enumerate() {
            // Lagrange basis at 0: prod over m != j of x_m / (x_m - x_j); subtraction is XOR.
            let mut basis = 1u8;
            for (m, sm) in shares.iter().enumerate() {
                if m != j {
                    basis = mul(basis, div(sm.x, sm.x ^ sj.x));
                }
            }
            for (b, &y) in secret.iter_mut().zip(&sj.y) {
                *b ^= mul(y, basis);
            }
        }
        Ok(secret)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use proptest::prelude::*;

        #[test]
        fn field_inverse() {
            for a in 1..=255u8 {
                assert_eq!(mul(a, div(1, a)), 1, "{a}");
            }
        }

        proptest! {
            #[test]
            fn any_threshold_subset_reconstructs(
                secret in proptest::collection::vec(any::<u8>(), 1..48),
                n in 2u8..8,
                kk in 0u8..8,
                seed in any::<u64>(),
            ) {
                let k = 2 + kk % (n - 1);
                let mut state = seed | 1;
                let random: Vec<u8> = (0..secret.len() * usize::from(k - 1)).map(|_| {
                    state ^= state << 13; state ^= state >> 7; state ^= state << 17; state as u8
                }).collect();
                let shares = split(&secret, n, k, &random).unwrap();
                // Every window of k consecutive shares (and the last k) reconstructs.
                for start in 0..=usize::from(n - k) {
                    let subset = &shares[start..start + usize::from(k)];
                    prop_assert_eq!(combine(subset).unwrap(), secret.clone());
                }
                // Encoding round-trips, and a typo is caught.
                let s = shares[0].encode();
                prop_assert_eq!(Share::decode(&s).unwrap(), shares[0].clone());
                let mut typo = s.into_bytes();
                let last = typo.len() - 1;
                typo[last] = if typo[last] == b'0' { b'1' } else { b'0' };
                prop_assert!(Share::decode(&String::from_utf8(typo).unwrap()).is_err());
            }
        }

        #[test]
        fn rejects_bad_inputs() {
            assert!(split(b"x", 3, 1, &[]).is_err());
            assert!(split(b"x", 2, 3, &[0, 0]).is_err());
            assert!(split(b"x", 3, 2, &[]).is_err());
            let shares = split(b"ab", 3, 2, &[7, 9]).unwrap();
            assert!(combine(&[shares[0].clone(), shares[0].clone()]).is_err());
            assert!(combine(&[]).is_err());
        }
    }
}

/// Hex encoding for byte fields in stored JSON.
pub mod hexbytes {
    use serde::{Deserialize, Deserializer, Serializer};

    /// Lowercase hex.
    pub fn encode(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Parses lowercase or uppercase hex.
    pub fn decode(s: &str) -> Option<Vec<u8>> {
        if !s.len().is_multiple_of(2) {
            return None;
        }
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
            .collect()
    }

    /// Serde serializer.
    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&encode(bytes))
    }

    /// Serde deserializer.
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        decode(&String::deserialize(d)?).ok_or_else(|| serde::de::Error::custom("invalid hex"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(b: u8) -> Key {
        Secret::new([b; KEY_LEN])
    }

    fn rnd(b: u8) -> VersionRandomness {
        VersionRandomness {
            dek: key(b),
            dek_nonce: [b; NONCE_LEN],
            value_nonce: [b.wrapping_add(1); NONCE_LEN],
        }
    }

    #[test]
    fn envelope_round_trip_and_binding() {
        let kek = key(1);
        let v = encrypt_version(
            &kek,
            "broker/coinbase/main",
            1,
            b"api-secret",
            &rnd(9),
            Nanos::EPOCH,
            "alice",
        );
        assert_eq!(
            decrypt_version(&kek, "broker/coinbase/main", &v)
                .unwrap()
                .expose()
                .as_slice(),
            b"api-secret"
        );
        // The plaintext never appears in the stored record.
        let json = serde_json::to_string(&v).unwrap();
        assert!(!json.contains("api-secret"));
        // Wrong key, wrong path, wrong version, tampered bytes: all fail.
        assert_eq!(
            decrypt_version(&key(2), "broker/coinbase/main", &v).unwrap_err(),
            VaultError::Decrypt
        );
        assert!(decrypt_version(&kek, "broker/kraken/main", &v).is_err());
        let mut bumped = v.clone();
        bumped.version = 2;
        assert!(decrypt_version(&kek, "broker/coinbase/main", &bumped).is_err());
        let mut tampered = v.clone();
        let last = tampered.ciphertext.len() - 1;
        tampered.ciphertext[last] ^= 1;
        assert!(decrypt_version(&kek, "broker/coinbase/main", &tampered).is_err());
    }

    #[test]
    fn passphrase_seal_round_trip() {
        let kek = key(5);
        let fast = Kdf {
            m_kib: 64,
            t: 1,
            p: 1,
        };
        let seal = passphrase_seal(&kek, b"correct horse", [3; 16], fast, &[4; NONCE_LEN]).unwrap();
        let meta = VaultMeta::new(seal, &kek, &[6; NONCE_LEN], Nanos::EPOCH);
        assert!(meta.accepts(&kek));
        assert!(!meta.accepts(&key(6)));
        assert_eq!(
            meta.unseal_with_passphrase(b"correct horse")
                .unwrap()
                .expose(),
            kek.expose()
        );
        assert_eq!(
            meta.unseal_with_passphrase(b"wrong").unwrap_err(),
            VaultError::Decrypt
        );
        let back: VaultMeta = serde_json::from_str(&serde_json::to_string(&meta).unwrap()).unwrap();
        assert_eq!(back, meta);
    }

    #[test]
    fn shamir_seal_reconstructs_the_kek() {
        let kek = key(7);
        let meta = VaultMeta::new(
            SealConfig::Shamir {
                shares: 5,
                threshold: 3,
            },
            &kek,
            &[1; NONCE_LEN],
            Nanos::EPOCH,
        );
        let random: Vec<u8> = (0..KEY_LEN * 2).map(|i| (i * 37 + 11) as u8).collect();
        let shares = shamir::split(kek.expose(), 5, 3, &random).unwrap();
        let three = [shares[4].clone(), shares[0].clone(), shares[2].clone()];
        let rebuilt: [u8; KEY_LEN] = shamir::combine(&three).unwrap().try_into().unwrap();
        assert!(meta.accepts(&Secret::new(rebuilt)));
        let two = [shares[1].clone(), shares[3].clone()];
        let wrong: [u8; KEY_LEN] = shamir::combine(&two).unwrap().try_into().unwrap();
        assert!(
            !meta.accepts(&Secret::new(wrong)),
            "below threshold must not unseal"
        );
    }

    #[test]
    fn paths() {
        for ok in [
            "broker/coinbase/main",
            "provider/kraken",
            "agent/dep-1/api_key",
            "x",
        ] {
            assert!(valid_path(ok), "{ok}");
        }
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            "A/b",
            "a/../b",
            "a/./b",
            "a b",
            "a/b/c/d/e/f/g/h/i",
        ] {
            assert!(!valid_path(bad), "{bad}");
        }
    }
}
