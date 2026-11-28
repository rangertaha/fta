//! Client-side authentication: attach a bearer token to every request.
//!
//! Without a token, a local caller is identified as the server's owner through the Unix socket's
//! peer credentials. With a token (`FTA_TOKEN`, or one passed explicitly), the caller acts as the
//! principal the token belongs to, e.g. an AI agent's principal.

use tonic::metadata::{Ascii, MetadataValue};
use tonic::service::Interceptor;
use tonic::{Request, Status};

/// The metadata key carrying `Bearer <token>`.
pub const AUTHORIZATION: &str = "authorization";

/// An interceptor that adds `authorization: Bearer <token>` when a token is set.
#[derive(Clone, Debug, Default)]
pub struct Bearer(Option<MetadataValue<Ascii>>);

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
            .map(Self)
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
