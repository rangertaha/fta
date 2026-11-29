//! Starting an agent process and accepting its host-protocol session. Shared by backtests
//! ([`crate::runs`]) and deployments ([`crate::supervisor`]), so there is one implementation of
//! the security-relevant parts: the sandbox, the cleared environment, the private socket and the
//! per-instance token.

use crate::sandbox::Sandbox;
use fta_rpc::host::v1 as hpb;
use fta_rpc::host::v1::host_service_server::{HostService, HostServiceServer};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};

/// How long an agent may take to connect, and to answer each barrier or command.
pub(crate) const AGENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Unix socket paths must fit in `sun_path` (108 bytes on Linux, including the terminator).
pub(crate) const MAX_SOCKET_PATH: usize = 100;

/// Sends to the agent.
pub(crate) type Out = mpsc::Sender<Result<hpb::HostMessage, Status>>;
/// An accepted agent session: its inbound stream and the outbound sender.
type Accepted = (Streaming<hpb::AgentMessage>, Out);

/// The host side of one agent instance: hands the agent's session to whoever drives it.
struct HostSession {
    handoff: Mutex<Option<oneshot::Sender<Accepted>>>,
}

#[tonic::async_trait]
impl HostService for HostSession {
    type SessionStream = ReceiverStream<Result<hpb::HostMessage, Status>>;

    async fn session(
        &self,
        req: Request<Streaming<hpb::AgentMessage>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let handoff =
            self.handoff.lock().await.take().ok_or_else(|| {
                Status::already_exists("this agent instance already has a session")
            })?;
        let (tx, rx) = mpsc::channel(256);
        handoff
            .send((req.into_inner(), tx))
            .map_err(|_| Status::unavailable("instance ended"))?;
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

/// Picks a private (0700) directory short enough for an agent host socket named `name`.
pub(crate) fn host_socket_path(
    socket_dir: &Path,
    data_dir: &Path,
    name: &str,
) -> Result<PathBuf, Status> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata(data_dir).map(|m| m.uid()).unwrap_or(0);
    let mut candidates = vec![socket_dir.join("agents")];
    if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(run).join("fta").join("agents"));
    }
    candidates.push(PathBuf::from(format!("/tmp/fta-{uid}")));
    for dir in candidates {
        let path = dir.join(name);
        if path.as_os_str().len() > MAX_SOCKET_PATH {
            continue;
        }
        if std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .is_ok()
        {
            // Refuse a pre-existing directory that isn't ours or is open to others.
            let ok = std::fs::metadata(&dir).is_ok_and(|m| m.uid() == uid && m.mode() & 0o077 == 0);
            if ok {
                return Ok(path);
            }
        }
    }
    Err(Status::internal(
        "no private directory short enough for an agent socket",
    ))
}

/// Receives the next agent message, with a deadline.
pub(crate) async fn recv_timeout(
    inbound: &mut Streaming<hpb::AgentMessage>,
    what: &str,
) -> Result<hpb::AgentMessage, Status> {
    match tokio::time::timeout(AGENT_TIMEOUT, inbound.message()).await {
        Err(_) => Err(Status::deadline_exceeded(format!(
            "agent did not {what} within {}s",
            AGENT_TIMEOUT.as_secs()
        ))),
        Ok(Err(s)) => Err(Status::aborted(format!(
            "agent stream failed: {}",
            s.message()
        ))),
        Ok(Ok(None)) => Err(Status::aborted(format!(
            "agent disconnected before it could {what}"
        ))),
        Ok(Ok(Some(m))) => Ok(m),
    }
}

/// Sends one message to the agent.
pub(crate) async fn send(out: &Out, msg: hpb::host_message::Msg) -> Result<(), Status> {
    out.send(Ok(hpb::HostMessage { msg: Some(msg) }))
        .await
        .map_err(|_| Status::aborted("agent disconnected"))
}

/// The Ta.Compute handshake: if the agent's SDK sends `Ready` (Hello.ready), waits for it, parses
/// the requested indicator specs and answers `Subscribed` (columns and widths, or the error, after
/// which the session ends). Older SDKs get no indicators.
pub(crate) async fn await_ready(
    inbound: &mut Streaming<hpb::AgentMessage>,
    out: &Out,
    hello: &hpb::Hello,
) -> Result<Vec<fta_data::features::Spec>, Status> {
    if !hello.ready {
        return Ok(Vec::new());
    }
    let ready = loop {
        match recv_timeout(inbound, "send Ready").await?.msg {
            Some(hpb::agent_message::Msg::Ready(r)) => break r,
            Some(hpb::agent_message::Msg::Log(_)) => continue,
            _ => return Err(Status::aborted("expected Ready after Welcome")),
        }
    };
    let specs: Result<Vec<_>, _> = ready
        .indicators
        .iter()
        .map(|s| fta_data::features::Spec::parse(s))
        .collect();
    match specs {
        Ok(specs) => {
            let columns = specs
                .iter()
                .flat_map(fta_data::features::Spec::labels)
                .collect();
            let widths = specs.iter().map(|s| s.def.outputs.len() as u32).collect();
            send(
                out,
                hpb::host_message::Msg::Subscribed(hpb::Subscribed {
                    columns,
                    widths,
                    error: String::new(),
                }),
            )
            .await?;
            Ok(specs)
        }
        Err(e) => {
            let error = format!("{e:#}");
            let _ = send(
                out,
                hpb::host_message::Msg::Subscribed(hpb::Subscribed {
                    columns: Vec::new(),
                    widths: Vec::new(),
                    error: error.clone(),
                }),
            )
            .await;
            Err(Status::invalid_argument(format!(
                "indicator subscription: {error}"
            )))
        }
    }
}

/// What to start.
pub(crate) struct Spawn<'a> {
    /// The agent binary.
    pub agent_path: &'a Path,
    /// Private working directory; `agent.log` is written here.
    pub work_dir: &'a Path,
    /// Append to an existing `agent.log` (deployments) instead of truncating it (backtests).
    pub append_log: bool,
    /// Preferred directory for the host socket (the client socket's, 0700).
    pub socket_dir: &'a Path,
    /// The server's data directory (owner uid for socket-directory checks).
    pub data_dir: &'a Path,
    /// The sandbox.
    pub sandbox: &'a Sandbox,
    /// Run mode, exported as `FTA_MODE`.
    pub mode: &'a str,
    /// A short unique id, used to name the host socket.
    pub id: &'a str,
}

/// A connected agent: its stream, the outbound sender and its Hello.
pub(crate) struct Session {
    /// Messages from the agent.
    pub inbound: Streaming<hpb::AgentMessage>,
    /// Messages to the agent.
    pub out: Out,
    /// The agent's handshake.
    pub hello: hpb::Hello,
}

/// A running agent process and its private host server.
pub(crate) struct AgentProcess {
    child: tokio::process::Child,
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<Result<(), tonic::transport::Error>>>,
    /// Whether it runs inside the sandbox.
    pub sandboxed: bool,
}

impl AgentProcess {
    /// The OS process id.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Waits for the process to exit (cancel-safe).
    pub async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    /// Lets the agent exit (2 s), kills it if needed, stops the host server, removes the socket.
    pub async fn finish(mut self) {
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(server) = self.server.take() {
            let _ = server.await;
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// Starts the agent in the sandbox and waits for its authenticated Hello.
pub(crate) async fn spawn(s: Spawn<'_>) -> Result<(AgentProcess, Session), Status> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(s.work_dir)
        .map_err(|e| Status::internal(e.to_string()))?;
    let socket = host_socket_path(s.socket_dir, s.data_dir, &format!("{}.sock", s.id))?;
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)
        .map_err(|e| Status::internal(format!("host socket: {e}")))?;
    let mut token_bytes = [0u8; 16];
    getrandom::fill(&mut token_bytes).map_err(|e| Status::internal(e.to_string()))?;
    let token = fta_engine::vault::hexbytes::encode(&token_bytes);
    let (handoff_tx, handoff_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = oneshot::channel::<()>();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(HostServiceServer::new(HostSession {
                handoff: Mutex::new(Some(handoff_tx)),
            }))
            .serve_with_incoming_shutdown(fta_rpc::uds::incoming(listener), async {
                let _ = stop_rx.await;
            }),
    );

    let log_path = s.work_dir.join("agent.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(s.append_log)
        .truncate(!s.append_log)
        .open(&log_path)
        .map_err(|e| Status::internal(e.to_string()))?;
    let mut command = tokio::process::Command::new(s.agent_path);
    let sandboxed = s
        .sandbox
        .apply(&mut command)
        .map_err(Status::failed_precondition)?;
    let child = command
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("FTA_HOST_SOCKET", &socket)
        .env("FTA_HOST_TOKEN", &token)
        .env("FTA_MODE", s.mode)
        .env("RUST_BACKTRACE", "1")
        .current_dir(s.work_dir)
        .stdin(std::process::Stdio::null())
        .stdout(
            log.try_clone()
                .map_err(|e| Status::internal(e.to_string()))?,
        )
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            Status::invalid_argument(format!(
                "cannot start agent {}: {e}",
                s.agent_path.display()
            ))
        })?;
    let mut proc = AgentProcess {
        child,
        socket,
        stop: Some(stop_tx),
        server: Some(server),
        sandboxed,
    };

    let connected = async {
        let (mut inbound, out) = tokio::select! {
            h = handoff_rx => h.map_err(|_| Status::internal("host session closed"))?,
            _ = tokio::time::sleep(AGENT_TIMEOUT) => return Err(Status::deadline_exceeded("agent did not connect to the host")),
            exit = proc.child.wait() => return Err(Status::aborted(format!(
                "agent exited before connecting ({}); see {}",
                exit.map(|s| s.to_string()).unwrap_or_default(),
                log_path.display()
            ))),
        };
        let hello = match recv_timeout(&mut inbound, "say hello").await?.msg {
            Some(hpb::agent_message::Msg::Hello(h)) => h,
            _ => return Err(Status::aborted("agent's first message must be Hello")),
        };
        if hello.token != token {
            return Err(Status::unauthenticated("agent presented a wrong host token"));
        }
        Ok(Session { inbound, out, hello })
    }
    .await;
    match connected {
        Ok(session) => Ok((proc, session)),
        Err(e) => {
            proc.finish().await;
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_sockets_stay_short_and_private() {
        let tmp = tempfile::tempdir().unwrap();
        let long = tmp.path().join("x".repeat(120));
        std::fs::create_dir_all(&long).unwrap();
        let p = host_socket_path(&long, tmp.path(), "abc.sock").unwrap();
        assert!(p.as_os_str().len() <= MAX_SOCKET_PATH, "{}", p.display());
        let short = host_socket_path(tmp.path(), tmp.path(), "abc.sock").unwrap();
        assert!(
            short.starts_with(tmp.path()),
            "prefers the client socket's directory"
        );
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(short.parent().unwrap())
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o077, 0);
    }
}
