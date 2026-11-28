//! The agent sandbox (`docs/design/02-agents.md` §3.2, invariant 3: agents open no network
//! connections).
//!
//! Every agent process is started (directly, without a helper binary) with:
//! - a **new user + network namespace**: the agent has no network interfaces except a loopback
//!   that is down, so it can reach neither the internet nor services on the host's `127.0.0.1`.
//!   The host socket still works because Unix sockets bound to paths are not tied to a network
//!   namespace;
//! - `PR_SET_NO_NEW_PRIVS`: setuid binaries can't regain privileges;
//! - resource limits: open files, file size, no core dumps;
//! - its own session (signals from ftad's terminal don't reach it);
//! - a cleared environment and a private working directory (set by the caller).
//!
//! Memory and CPU limits (cgroups v2 through systemd) come with the supervisor (M2b-2); seccomp
//! filters in M7.
//!
//! If the kernel forbids unprivileged user namespaces, [`Sandbox::probe`] reports it: runs then go
//! ahead unsandboxed and say so in their report, unless the policy is `required`.

#![allow(unsafe_code)] // `pre_exec` runs async-signal-safe syscalls between fork and exec.

use std::io;

/// Whether sandboxing is mandatory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Refuse to start agents if the sandbox is unavailable.
    Required,
    /// Start agents unsandboxed (and say so) if the sandbox is unavailable.
    BestEffort,
}

impl Policy {
    /// From `FTA_SANDBOX` (`required` or `best-effort`, the default).
    pub fn from_env() -> Self {
        match std::env::var("FTA_SANDBOX").as_deref() {
            Ok("required") => Self::Required,
            _ => Self::BestEffort,
        }
    }
}

/// Resource limits applied to every agent.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum open file descriptors.
    pub nofile: u64,
    /// Maximum size of any file the agent writes (bytes).
    pub fsize: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            nofile: 1024,
            fsize: 1 << 30,
        }
    }
}

/// The sandbox, with the result of the startup probe.
#[derive(Clone, Debug)]
pub struct Sandbox {
    policy: Policy,
    limits: Limits,
    /// `None` if namespaces work; otherwise why not.
    unavailable: Option<String>,
}

fn set_limit(resource: libc::__rlimit_resource_t, value: u64) -> io::Result<()> {
    let lim = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    // SAFETY: setrlimit with a valid pointer to a local struct.
    if unsafe { libc::setrlimit(resource, &lim) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Runs in the child between fork and exec: only async-signal-safe syscalls, no allocation.
fn confine(isolate: bool, limits: Limits) -> io::Result<()> {
    // SAFETY: plain syscalls with constant arguments.
    unsafe {
        if libc::setsid() < 0 {
            return Err(io::Error::last_os_error());
        }
        if isolate && libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNET) != 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    set_limit(libc::RLIMIT_NOFILE, limits.nofile)?;
    set_limit(libc::RLIMIT_FSIZE, limits.fsize)?;
    set_limit(libc::RLIMIT_CORE, 0)?;
    Ok(())
}

impl Sandbox {
    /// Checks once whether namespaces can be created here.
    pub fn probe(policy: Policy, limits: Limits) -> Self {
        let mut cmd = std::process::Command::new("/bin/true");
        // SAFETY: `confine` only makes async-signal-safe syscalls.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || confine(true, limits));
        }
        let unavailable = match cmd.status() {
            Ok(s) if s.success() => None,
            Ok(s) => Some(format!("probe exited with {s}")),
            Err(e) => Some(e.to_string()),
        };
        if let Some(why) = &unavailable {
            tracing::warn!(reason = %why, "agent sandbox unavailable (unprivileged user namespaces disabled?)");
        }
        Self {
            policy,
            limits,
            unavailable,
        }
    }

    /// `true` if agents will be isolated.
    pub fn available(&self) -> bool {
        self.unavailable.is_none()
    }

    /// Configures `cmd` to start inside the sandbox. Returns whether it will be isolated, or an
    /// error if isolation is required but unavailable.
    pub fn apply(&self, cmd: &mut tokio::process::Command) -> Result<bool, String> {
        let isolate = match (&self.unavailable, self.policy) {
            (None, _) => true,
            (Some(why), Policy::Required) => {
                return Err(format!(
                    "the agent sandbox is required but unavailable: {why}"
                ));
            }
            (Some(_), Policy::BestEffort) => false,
        };
        let limits = self.limits;
        // SAFETY: `confine` only makes async-signal-safe syscalls.
        unsafe {
            cmd.pre_exec(move || confine(isolate, limits));
        }
        Ok(isolate)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_policy_refuses_when_unavailable() {
        let s = Sandbox {
            policy: Policy::Required,
            limits: Limits::default(),
            unavailable: Some("test".into()),
        };
        let mut cmd = tokio::process::Command::new("/bin/true");
        assert!(s.apply(&mut cmd).is_err());
        let s = Sandbox {
            policy: Policy::BestEffort,
            ..s
        };
        assert_eq!(s.apply(&mut cmd), Ok(false));
    }

    #[test]
    fn isolated_child_has_no_network() {
        let s = Sandbox::probe(Policy::BestEffort, Limits::default());
        if !s.available() {
            eprintln!("skipped: user namespaces unavailable on this host");
            return;
        }
        // Inside the sandbox, the only interface is a loopback that is down.
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("cat /proc/net/dev | tail -n +3 | cut -d: -f1 | tr -d ' '")
            .output();
        let host_ifaces = out
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|_| unreachable!());
        let inside = rt.block_on(async {
            let mut cmd = tokio::process::Command::new("/bin/sh");
            cmd.arg("-c")
                .arg("cat /proc/net/dev | tail -n +3 | cut -d: -f1 | tr -d ' '");
            assert_eq!(s.apply(&mut cmd), Ok(true));
            cmd.output()
                .await
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        });
        assert_eq!(
            inside.trim(),
            "lo",
            "sandbox interfaces: {inside:?} (host: {host_ifaces:?})"
        );
    }
}
