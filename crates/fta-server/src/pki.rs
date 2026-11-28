//! The cluster PKI for remote access over mTLS (`docs/design/01-cluster.md` §2.0,
//! `05-operations-security.md` §6.6).
//!
//! - **CA**: ECDSA P-256, self-signed. Its private key lives **in the vault** (so certificates can
//!   only be issued while unsealed); its certificate is public.
//! - **Server certificate**: signed by the CA, with the server's DNS names and IPs as SANs. Its
//!   key is stored on disk (0600) so a sealed server can still accept remote connections, e.g.
//!   to be unsealed remotely after a reboot.
//! - **Client certificates**: one per principal, `CN = <principal>`, signed by the CA. The server
//!   maps each certificate's SHA-256 fingerprint to its principal on every request, so revoking a
//!   fingerprint takes effect immediately, without CRLs.

use anyhow::{Context, Result};
use fta_core::{ContentHash, Nanos};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SanType,
};

/// A PEM certificate and its PEM private key.
pub struct Pem {
    /// Certificate, PEM.
    pub cert: String,
    /// Private key, PEM (sensitive).
    pub key: String,
}

/// Civil date (UTC) for a time, as (year, month, day).
fn civil(t: Nanos) -> (i32, u8, u8) {
    // Howard Hinnant's days-to-civil algorithm.
    let days = t.raw().div_euclid(86_400 * 1_000_000_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d)
}

fn validity(params: &mut CertificateParams, now: Nanos, years: i32) {
    let (y, m, d) = civil(now);
    let d = d.min(28); // Valid in every month, every year.
    params.not_before = rcgen::date_time_ymd(y, m, d);
    params.not_after = rcgen::date_time_ymd(y + years, m, d);
}

/// The CA's parameters. They are rebuilt identically (same name, same key) to sign new
/// certificates, so issuer names and key identifiers match the original CA certificate.
fn ca_params(cluster: &str) -> Result<CertificateParams> {
    let mut p = CertificateParams::new(Vec::<String>::new())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "fta");
    dn.push(DnType::CommonName, format!("fta CA {cluster}"));
    p.distinguished_name = dn;
    p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    Ok(p)
}

/// Creates a new CA for `cluster`.
pub fn new_ca(cluster: &str, now: Nanos) -> Result<Pem> {
    let key = KeyPair::generate()?;
    let mut params = ca_params(cluster)?;
    validity(&mut params, now, 10);
    let cert = params.self_signed(&key)?;
    Ok(Pem {
        cert: cert.pem(),
        key: key.serialize_pem(),
    })
}

/// A loaded CA, ready to sign.
pub struct Ca {
    params: CertificateParams,
    key: KeyPair,
}

impl Ca {
    /// Loads the CA from its cluster name and private key.
    pub fn load(cluster: &str, key_pem: &str) -> Result<Self> {
        Ok(Self {
            params: ca_params(cluster)?,
            key: KeyPair::from_pem(key_pem).context("parsing the CA key")?,
        })
    }

    fn issue(&self, mut params: CertificateParams, now: Nanos, years: i32) -> Result<Pem> {
        validity(&mut params, now, years);
        let key = KeyPair::generate()?;
        let issuer = Issuer::from_params(&self.params, &self.key);
        let cert = params.signed_by(&key, &issuer)?;
        Ok(Pem {
            cert: cert.pem(),
            key: key.serialize_pem(),
        })
    }

    /// A server certificate for `names` (DNS names or IP addresses), valid 2 years.
    pub fn issue_server(&self, names: &[String], now: Nanos) -> Result<Pem> {
        let mut p = CertificateParams::new(Vec::<String>::new())?;
        p.subject_alt_names = names
            .iter()
            .map(|n| match n.parse::<std::net::IpAddr>() {
                Ok(ip) => Ok(SanType::IpAddress(ip)),
                Err(_) => Ok(SanType::DnsName(n.as_str().try_into()?)),
            })
            .collect::<Result<_, rcgen::Error>>()?;
        p.distinguished_name.push(
            DnType::CommonName,
            names.first().cloned().unwrap_or_else(|| "ftad".into()),
        );
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        self.issue(p, now, 2)
    }

    /// A client certificate for `principal`, valid 1 year.
    pub fn issue_client(&self, principal: &str, now: Nanos) -> Result<Pem> {
        let mut p = CertificateParams::new(Vec::<String>::new())?;
        p.distinguished_name.push(DnType::CommonName, principal);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        self.issue(p, now, 1)
    }
}

/// The SHA-256 fingerprint of a DER certificate (lowercase hex).
pub fn fingerprint_der(der: &[u8]) -> String {
    ContentHash::of(der).to_string()
}

/// The fingerprint of the first certificate in a PEM string.
pub fn fingerprint_pem(pem: &str) -> Result<String> {
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN CERTIFICATE"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    let der = base64_decode(&body).context("decoding certificate PEM")?;
    Ok(fingerprint_der(&der))
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::new();
    let (mut buf, mut bits) = (0u32, 0u32);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        buf = (buf << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            out.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(Nanos::EPOCH), (1970, 1, 1));
        assert_eq!(
            civil(Nanos::from_secs(1_800_000_000).unwrap()),
            (2027, 1, 15)
        );
        assert_eq!(civil(Nanos::from_secs(951_782_400).unwrap()), (2000, 2, 29));
    }

    #[test]
    fn issues_server_and_client_certs() {
        let now = Nanos::from_secs(1_800_000_000).unwrap();
        let ca_pem = new_ca("test", now).unwrap();
        let ca = Ca::load("test", &ca_pem.key).unwrap();
        let server = ca
            .issue_server(&["localhost".into(), "127.0.0.1".into()], now)
            .unwrap();
        let client = ca.issue_client("alice", now).unwrap();
        assert!(server.cert.contains("BEGIN CERTIFICATE") && client.key.contains("PRIVATE KEY"));
        let (a, b) = (
            fingerprint_pem(&client.cert).unwrap(),
            fingerprint_pem(&server.cert).unwrap(),
        );
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert_eq!(fingerprint_pem(&client.cert).unwrap(), a, "stable");
    }
}
