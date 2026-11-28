//! Client-side authentication: attach a bearer token to every request.
//!
//! Without a token, a local caller is identified as the server's owner through the Unix socket's
//! peer credentials. With a token (`FTA_TOKEN`, or one passed explicitly), the caller acts as the
//! principal the token belongs to, e.g. an AI agent's principal.

use std::sync::{Arc, Mutex};
use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::Interceptor;
use tonic::{Request, Status};

/// The metadata key carrying `Bearer <token>`.
pub const AUTHORIZATION: &str = "authorization";
/// The metadata key carrying a one-time code (second factor) for human-only operations.
pub const OTP_HEADER: &str = "x-fta-otp";

/// An interceptor that adds `authorization: Bearer <token>` when a token is set, and
/// `x-fta-otp: <code>` once a one-time code has been provided ([`Bearer::set_otp`]). Clones share
/// the code.
#[derive(Clone, Debug, Default)]
pub struct Bearer(
    Option<MetadataValue<Ascii>>,
    Arc<Mutex<Option<MetadataValue<Ascii>>>>,
);

impl Bearer {
    /// Uses `token` if given (it must be printable ASCII).
    pub fn new(token: Option<&str>) -> Result<Self, Status> {
        token
            .filter(|t| !t.is_empty())
            .map(|t| {
                format!("Bearer {t}")
                    .parse()
                    .map_err(|_| Status::invalid_argument("token must be printable ASCII"))
            })
            .transpose()
            .map(|t| Self(t, Arc::default()))
    }

    /// Sends `code` as the second factor on every following request (for this client and its
    /// clones).
    pub fn set_otp(&self, code: &str) -> Result<(), Status> {
        let v = code
            .trim()
            .parse()
            .map_err(|_| Status::invalid_argument("code must be printable ASCII"))?;
        if let Ok(mut slot) = self.1.lock() {
            *slot = Some(v);
        }
        Ok(())
    }

    /// Reads the token from `FTA_TOKEN` (no token if unset or empty).
    pub fn from_env() -> Result<Self, Status> {
        Self::new(std::env::var("FTA_TOKEN").ok().as_deref())
    }
}

impl Interceptor for Bearer {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        if let Some(v) = &self.0 {
            req.metadata_mut().insert(AUTHORIZATION, v.clone());
        }
        if let Some(code) = self.1.lock().ok().and_then(|s| s.clone()) {
            req.metadata_mut().insert(OTP_HEADER, code);
        }
        Ok(req)
    }
}

/// Extracts the token from `authorization: Bearer <token>`, if present.
pub fn bearer_token<T>(req: &Request<T>) -> Option<&str> {
    req.metadata()
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut b = Bearer::new(Some("fta_abc")).unwrap();
        let req = b.call(Request::new(())).unwrap();
        assert_eq!(bearer_token(&req), Some("fta_abc"));
        let mut none = Bearer::new(None).unwrap();
        assert_eq!(bearer_token(&none.call(Request::new(())).unwrap()), None);
        assert!(Bearer::new(Some("bad\ntoken")).is_err());
    }
}
