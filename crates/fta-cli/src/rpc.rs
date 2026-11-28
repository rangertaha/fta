//! Connecting to ftad: the Unix socket plus the caller's token (`FTA_TOKEN`), if any.

use crate::Target;
use anyhow::{Result, anyhow};
use fta_rpc::auth::Bearer;
use fta_rpc::tonic::Status;
use fta_rpc::tonic::service::interceptor::InterceptedService;
use fta_rpc::tonic::transport::Channel;

/// A channel that attaches the caller's token to every request.
pub type Ch = InterceptedService<Channel, Bearer>;

/// Connects to the instance's socket (or to the `--remote` server over mTLS). Returns `None` if
/// no local server is listening; a remote that can't be reached is an error, with the cause.
pub async fn try_connect(t: &Target) -> Result<Option<(Channel, Bearer)>> {
    if let Some(name) = &t.remote {
        let profile = crate::remote::load_profile(name)?;
        let ch = fta_rpc::tls::connect(&profile.addr, &profile.tls)
            .await
            .map_err(|e| anyhow!("cannot reach remote {name} at {}: {e:?}", profile.addr))?;
        // Remote callers are identified by their client certificate; tokens are not used.
        return Ok(Some((
            ch,
            Bearer::new(None).map_err(|s| anyhow!("{}", s.message()))?,
        )));
    }
    let bearer = Bearer::from_env().map_err(|s| anyhow!("FTA_TOKEN: {}", s.message()))?;
    Ok(fta_rpc::uds::connect(&t.socket)
        .await
        .ok()
        .map(|ch| (ch, bearer)))
}

/// Connects, or fails with a helpful message if the server isn't running.
pub async fn connect(t: &Target) -> Result<(Channel, Bearer)> {
    try_connect(t).await?.ok_or_else(|| {
        anyhow!(
            "ftad (instance {}) is not running: no server on {}. Start it with `fta server start`.",
            t.instance,
            t.socket.display()
        )
    })
}

/// Turns a gRPC error into a short, human-readable error.
pub fn status_err(s: Status) -> anyhow::Error {
    use fta_rpc::tonic::Code;
    let what = match s.code() {
        Code::PermissionDenied => "permission denied",
        Code::Unauthenticated => "not authenticated",
        Code::InvalidArgument => "invalid request",
        Code::NotFound => "not found",
        Code::AlreadyExists => "already exists",
        Code::FailedPrecondition => "not allowed now",
        Code::Unavailable => "server unavailable",
        _ => "server error",
    };
    anyhow!("{what}: {}", s.message())
}

/// `true` if the server asks for a second factor.
pub fn needs_step_up(s: &Status) -> bool {
    s.code() == fta_rpc::tonic::Code::Unauthenticated
        && s.message().contains("second factor required")
}

/// Gets a one-time code (from `FTA_OTP`, or a hidden prompt) and attaches it to `bearer`.
pub fn provide_otp(bearer: &Bearer) -> Result<()> {
    use std::io::IsTerminal;
    let code = match std::env::var("FTA_OTP")
        .ok()
        .filter(|c| !c.trim().is_empty())
    {
        Some(c) => c,
        None if std::io::stdin().is_terminal() => rpassword::prompt_password("2FA code: ")?,
        None => {
            anyhow::bail!("this operation needs a 2FA code: set FTA_OTP or run it in a terminal")
        }
    };
    bearer
        .set_otp(&code)
        .map_err(|s| anyhow!("{}", s.message()))
}

/// Runs a human-only call; if the server asks for a second factor, gets a code and retries once.
#[macro_export]
macro_rules! step_up {
    ($bearer:expr, $call:expr) => {{
        match $call.await {
            Err(s) if $crate::rpc::needs_step_up(&s) => {
                $crate::rpc::provide_otp(&$bearer)?;
                $call.await
            }
            other => other,
        }
    }};
}
