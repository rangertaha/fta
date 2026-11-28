//! Standard locations for an ftad instance (`docs/design/01-cluster.md` §2.0, several instances
//! per machine).
//!
//! | What | Override | Default |
//! |---|---|---|
//! | data dir | `--data-dir`, `FTA_DATA_DIR` | `$XDG_DATA_HOME/fta/<instance>`, else `~/.local/share/fta/<instance>` |
//! | socket | `--socket`, `FTA_SOCKET` | `$XDG_RUNTIME_DIR/fta/<instance>/ftad.sock`, else `<data dir>/run/ftad.sock` |
//! | client config (remote profiles) | `FTA_CONFIG_DIR` | `$XDG_CONFIG_HOME/fta`, else `~/.config/fta` |

use std::env;
use std::path::PathBuf;

/// The default instance name.
pub const DEFAULT_INSTANCE: &str = "default";

/// `true` if `name` is a valid instance name: 1–32 characters from `a–z`, `0–9`, `-`, `_`.
pub fn valid_instance(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn non_empty_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The data directory for `instance`, honouring `FTA_DATA_DIR`.
pub fn data_dir(instance: &str) -> Option<PathBuf> {
    if let Some(dir) = non_empty_env("FTA_DATA_DIR") {
        return Some(dir);
    }
    let base = non_empty_env("XDG_DATA_HOME")
        .or_else(|| non_empty_env("HOME").map(|h| h.join(".local/share")))?;
    Some(base.join("fta").join(instance))
}

/// The client configuration directory (`$XDG_CONFIG_HOME/fta`, else `~/.config/fta`), holding
/// remote profiles under `remotes/<name>/`.
pub fn config_dir() -> Option<PathBuf> {
    if let Some(dir) = non_empty_env("FTA_CONFIG_DIR") {
        return Some(dir);
    }
    let base = non_empty_env("XDG_CONFIG_HOME")
        .or_else(|| non_empty_env("HOME").map(|h| h.join(".config")))?;
    Some(base.join("fta"))
}

/// The client socket for `instance` with data dir `data_dir`, honouring `FTA_SOCKET`.
pub fn socket_path(instance: &str, data_dir: &std::path::Path) -> PathBuf {
    if let Some(sock) = non_empty_env("FTA_SOCKET") {
        return sock;
    }
    match non_empty_env("XDG_RUNTIME_DIR") {
        Some(run) => run.join("fta").join(instance).join("ftad.sock"),
        None => data_dir.join("run").join("ftad.sock"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names() {
        for ok in ["default", "b", "test-1", "dev_cluster"] {
            assert!(valid_instance(ok), "{ok}");
        }
        for bad in ["", "Bad", "a/b", "a.b", "x".repeat(33).as_str()] {
            assert!(!valid_instance(bad), "{bad}");
        }
    }
}
