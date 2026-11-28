//! Exclusive ownership of a data directory: one `ftad` per data directory.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};

/// An error acquiring the data-directory lock.
#[derive(Debug, thiserror::Error)]
pub enum LockError {
    /// Another process holds the lock.
    #[error("another ftad is already using {0} (lock held on {1})")]
    Held(PathBuf, PathBuf),
    /// The lock file couldn't be opened or locked.
    #[error("cannot lock {0}: {1}")]
    Io(PathBuf, std::io::Error),
}

/// Holds an exclusive lock on `<data_dir>/ftad.lock` for as long as it lives.
#[derive(Debug)]
pub struct DataDirLock {
    _file: File,
    path: PathBuf,
}

impl DataDirLock {
    /// Acquires the lock, and records the process id in the lock file.
    ///
    /// A just-released lock can look held for a moment: a process forked elsewhere in this server
    /// (e.g. while starting an agent) briefly shares every open descriptor until it `exec`s. So a
    /// held lock is retried for up to 500 ms before concluding another server owns the directory.
    pub fn acquire(data_dir: &Path) -> Result<Self, LockError> {
        let path = data_dir.join("ftad.lock");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| LockError::Io(path.clone(), e))?;
        let mut attempt = 0;
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if attempt < 20 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(LockError::Held(data_dir.to_path_buf(), path));
                }
                Err(TryLockError::Error(e)) => return Err(LockError::Io(path, e)),
            }
        }
        file.set_len(0)
            .map_err(|e| LockError::Io(path.clone(), e))?;
        writeln!(file, "{}", std::process::id()).map_err(|e| LockError::Io(path.clone(), e))?;
        Ok(Self { _file: file, path })
    }

    /// The lock file path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_lock_is_refused_until_released() {
        let dir = tempfile::tempdir().unwrap();
        let first = DataDirLock::acquire(dir.path()).unwrap();
        assert!(matches!(
            DataDirLock::acquire(dir.path()),
            Err(LockError::Held(..))
        ));
        drop(first);
        DataDirLock::acquire(dir.path()).unwrap();
    }
}
