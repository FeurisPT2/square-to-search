//! Cross-platform single-instance guard backed by an advisory OS file lock and loopback wakeup IPC.

use std::fs::{self, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::PlatformError;

/// Protocol token transmitted over `127.0.0.1` to raise the primary window.
pub const WAKEUP_TOKEN: &str = "STS_WAKE_V1";
const WAKEUP_IO_TIMEOUT: Duration = Duration::from_millis(300);

/// Returns the `.port` sidecar path paired with `lock_path` for loopback wakeup IPC.
#[must_use]
pub fn port_path_for(lock_path: &Path) -> PathBuf {
    let mut os = lock_path.as_os_str().to_os_string();
    os.push(".port");
    PathBuf::from(os)
}

/// Sends `"STS_WAKE_V1\n"` to an existing primary instance listening on the loopback port recorded
/// in [`port_path_for(lock_path)`] with a 300ms connect/write timeout.
#[must_use]
pub fn notify_existing_instance(lock_path: &Path) -> bool {
    let port_path = port_path_for(lock_path);
    let Ok(raw_port) = fs::read_to_string(&port_path) else {
        return false;
    };
    let Ok(port) = raw_port.trim().parse::<u16>() else {
        return false;
    };

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, WAKEUP_IO_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(WAKEUP_IO_TIMEOUT));
    let payload = format!("{WAKEUP_TOKEN}\n");
    stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok()
}

/// Holds an exclusive advisory OS file lock for the lifetime of the primary process.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    _file: std::fs::File,
    path: PathBuf,
}

impl SingleInstanceGuard {
    /// Attempts to acquire an exclusive lock at `path` without blocking.
    ///
    /// Returns `Ok(Some(guard))` when this process is the primary instance, `Ok(None)` when
    /// another active process already holds the lock, or [`PlatformError::SingleInstanceFailed`] on
    /// filesystem/OS errors.
    pub fn try_acquire_at(path: impl Into<PathBuf>) -> Result<Option<Self>, PlatformError> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                PlatformError::SingleInstanceFailed(format!(
                    "failed to create lock directory `{}`: {err}",
                    parent.display()
                ))
            })?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|err| {
                PlatformError::SingleInstanceFailed(format!(
                    "failed to open lock file `{}`: {err}",
                    path.display()
                ))
            })?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file, path })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(PlatformError::SingleInstanceFailed(format!(
                "failed to lock `{}`: {err}",
                path.display()
            ))),
        }
    }

    /// Binds an ephemeral loopback `127.0.0.1` TCP listener and records its port in
    /// [`port_path_for(self.lock_path())`] so secondary launches can wake the primary window.
    pub fn bind_wakeup_listener(&self) -> Result<Option<TcpListener>, PlatformError> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).map_err(|err| {
            PlatformError::SingleInstanceFailed(format!(
                "failed to bind single-instance wakeup listener: {err}"
            ))
        })?;
        let port = listener
            .local_addr()
            .map_err(|err| {
                PlatformError::SingleInstanceFailed(format!(
                    "failed to read wakeup listener port: {err}"
                ))
            })?
            .port();

        let port_path = port_path_for(&self.path);
        fs::write(&port_path, port.to_string()).map_err(|err| {
            PlatformError::SingleInstanceFailed(format!(
                "failed to write wakeup port file `{}`: {err}",
                port_path.display()
            ))
        })?;

        Ok(Some(listener))
    }

    /// Returns the filesystem path of the acquired lock file.
    #[must_use]
    pub fn lock_path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        let port_path = port_path_for(&self.path);
        if let Err(err) = fs::remove_file(&port_path)
            && err.kind() != ErrorKind::NotFound
        {
            tracing::debug!(
                path = %port_path.display(),
                error = %err,
                "failed to remove single-instance wakeup port file on drop"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn single_instance_guard_blocks_second_acquire_and_allows_reacquire_after_drop()
    -> Result<(), PlatformError> {
        let dir =
            TempDir::new().map_err(|err| PlatformError::SingleInstanceFailed(err.to_string()))?;
        let lock_path = dir.path().join("square-to-search.lock");

        let guard1 = SingleInstanceGuard::try_acquire_at(&lock_path)?;
        assert!(guard1.is_some(), "first acquire should succeed");
        let guard1 = match guard1 {
            Some(g) => g,
            None => {
                return Err(PlatformError::SingleInstanceFailed(String::from(
                    "expected first lock acquire to return Some",
                )));
            }
        };
        assert_eq!(guard1.lock_path(), lock_path.as_path());

        let guard2 = SingleInstanceGuard::try_acquire_at(&lock_path)?;
        assert!(
            guard2.is_none(),
            "second acquire while primary holds guard must return Ok(None)"
        );

        drop(guard1);

        let guard3 = SingleInstanceGuard::try_acquire_at(&lock_path)?;
        assert!(
            guard3.is_some(),
            "lock must be acquirable again after dropping primary guard"
        );
        Ok(())
    }

    #[test]
    fn single_instance_guard_creates_missing_parent_directories() -> Result<(), PlatformError> {
        let dir =
            TempDir::new().map_err(|err| PlatformError::SingleInstanceFailed(err.to_string()))?;
        let nested_lock = dir
            .path()
            .join("nested")
            .join("config")
            .join("square-to-search.lock");

        let guard = SingleInstanceGuard::try_acquire_at(&nested_lock)?;
        assert!(guard.is_some());
        assert!(nested_lock.exists());
        Ok(())
    }

    #[test]
    fn wakeup_ipc_delivers_token_to_primary_listener() -> Result<(), PlatformError> {
        use std::io::Read;

        let dir =
            TempDir::new().map_err(|err| PlatformError::SingleInstanceFailed(err.to_string()))?;
        let lock_path = dir.path().join("square-to-search.lock");

        let guard = match SingleInstanceGuard::try_acquire_at(&lock_path)? {
            Some(g) => g,
            None => {
                return Err(PlatformError::SingleInstanceFailed(String::from(
                    "expected primary guard acquire",
                )));
            }
        };

        let listener = match guard.bind_wakeup_listener()? {
            Some(listener) => listener,
            None => {
                return Err(PlatformError::SingleInstanceFailed(String::from(
                    "expected wakeup TcpListener",
                )));
            }
        };
        let port_path = port_path_for(&lock_path);
        assert!(port_path.exists(), "wakeup port file should exist");

        let lock_path_clone = lock_path.clone();
        let sender_thread = std::thread::spawn(move || notify_existing_instance(&lock_path_clone));

        let (mut stream, _) = listener
            .accept()
            .map_err(|err| PlatformError::SingleInstanceFailed(err.to_string()))?;
        let mut received = String::new();
        stream
            .read_to_string(&mut received)
            .map_err(|err| PlatformError::SingleInstanceFailed(err.to_string()))?;

        let sent = sender_thread.join().map_err(|_| {
            PlatformError::SingleInstanceFailed(String::from("sender thread panicked"))
        })?;
        assert!(sent, "notify_existing_instance should return true");
        assert_eq!(received.trim(), "STS_WAKE_V1");

        drop(listener);
        drop(guard);
        assert!(
            !port_path.exists(),
            "dropping SingleInstanceGuard must remove wakeup port file"
        );
        assert!(!notify_existing_instance(&lock_path));
        Ok(())
    }
}
