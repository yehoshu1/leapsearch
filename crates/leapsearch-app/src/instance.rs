//! Single-instance ownership: engine lock first, activation socket second.
//!
//! The instance lock is the source of truth. A launch first tries to acquire
//! `instance.lock` in the private runtime directory. If acquisition succeeds,
//! this process becomes the primary owner and binds the activation socket.
//! If the lock is already held, the launch sends a versioned activation
//! request to the existing owner and exits. A missing or stale socket never
//! causes the lock to be stolen.

use std::fmt;
use std::path::Path;

use leapsearch_persist::lock::{InstanceLock, LockError};

use crate::ipc::{ActivationServer, IpcError, IpcRequest, send_request, socket_path};

/// Primary instance resources. Dropping releases the lock (closing the lock
/// file) and removes the activation socket path.
pub struct PrimaryInstance {
    lock: InstanceLock,
    server: ActivationServer,
}

impl PrimaryInstance {
    /// The bound activation server for this instance.
    #[must_use]
    pub fn server(&self) -> &ActivationServer {
        &self.server
    }

    /// The held advisory lock.
    #[must_use]
    pub fn lock(&self) -> &InstanceLock {
        &self.lock
    }

    /// Splits ownership so the lock can live in UI state while the server
    /// runs on a dedicated activation thread.
    #[must_use]
    pub fn into_parts(self) -> (InstanceLock, ActivationServer) {
        (self.lock, self.server)
    }
}

/// Result of attempting to become the single engine instance.
pub enum InstanceAcquisition {
    /// This process acquired the lock and now owns engine startup.
    Primary(PrimaryInstance),
    /// Another process owns the lock and accepted an activation request.
    ActivatedExisting,
}

impl fmt::Debug for InstanceAcquisition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Primary(primary) => f
                .debug_struct("Primary")
                .field("socket", &primary.server.path())
                .finish_non_exhaustive(),
            Self::ActivatedExisting => f.write_str("ActivatedExisting"),
        }
    }
}

/// Failure during single-instance startup or activation.
#[derive(Debug)]
pub enum InstanceError {
    /// Acquiring the advisory instance lock failed for a reason other than
    /// "already held".
    Lock(LockError),
    /// The lock was already held, but activation socket communication failed
    /// (including a stale or missing socket).
    Ipc(IpcError),
}

impl fmt::Display for InstanceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lock(err) => write!(f, "failed to acquire instance lock: {err}"),
            Self::Ipc(err) => write!(f, "failed to activate existing instance: {err}"),
        }
    }
}

impl std::error::Error for InstanceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Lock(err) => Some(err),
            Self::Ipc(err) => Some(err),
        }
    }
}

impl From<IpcError> for InstanceError {
    fn from(err: IpcError) -> Self {
        Self::Ipc(err)
    }
}

impl From<LockError> for InstanceError {
    fn from(err: LockError) -> Self {
        Self::Lock(err)
    }
}

/// Attempts to become the primary instance; if the lock is already held,
/// sends an `Activate` request to the existing instance.
pub fn acquire_or_activate(runtime_dir: &Path) -> Result<InstanceAcquisition, InstanceError> {
    acquire_or_activate_with(runtime_dir, IpcRequest::Activate)
}

/// Like [`acquire_or_activate`] but sends an explicit request to an existing
/// instance (`Activate` or `Show`).
pub fn acquire_or_activate_with(
    runtime_dir: &Path,
    request: IpcRequest,
) -> Result<InstanceAcquisition, InstanceError> {
    match InstanceLock::acquire(runtime_dir) {
        Ok(lock) => {
            let server = ActivationServer::bind(runtime_dir)?;
            Ok(InstanceAcquisition::Primary(PrimaryInstance {
                lock,
                server,
            }))
        }
        Err(LockError::AlreadyHeld) => {
            send_request(&socket_path(runtime_dir), request)?;
            Ok(InstanceAcquisition::ActivatedExisting)
        }
        Err(err) => Err(InstanceError::Lock(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn second_launch_activates_primary_and_drop_releases_lock() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let primary = match acquire_or_activate(&runtime).unwrap() {
            InstanceAcquisition::Primary(primary) => primary,
            InstanceAcquisition::ActivatedExisting => panic!("first launch must become primary"),
        };
        assert_eq!(
            fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(fs::symlink_metadata(primary.server().path()).is_ok());

        let (second, request, creds) = thread::scope(|scope| {
            let server = primary.server();
            let handle = scope.spawn(move || server.accept());
            let second = acquire_or_activate(&runtime);
            let (request, creds) = handle.join().unwrap().unwrap();
            (second, request, creds)
        });
        assert!(matches!(second, Ok(InstanceAcquisition::ActivatedExisting)));
        assert_eq!(request, IpcRequest::Activate);
        assert_eq!(creds.uid, rustix::process::geteuid().as_raw());

        let socket = primary.server().path().to_path_buf();
        drop(primary);
        assert!(fs::symlink_metadata(&socket).is_err());
        match acquire_or_activate(&runtime).unwrap() {
            InstanceAcquisition::Primary(_) => {}
            InstanceAcquisition::ActivatedExisting => panic!("lock must be released on drop"),
        }
    }

    #[test]
    fn show_request_is_forwarded_to_existing_instance() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let primary = match acquire_or_activate(&runtime).unwrap() {
            InstanceAcquisition::Primary(primary) => primary,
            InstanceAcquisition::ActivatedExisting => panic!("first launch must become primary"),
        };
        let (second, request) = thread::scope(|scope| {
            let server = primary.server();
            let handle = scope.spawn(move || server.accept());
            let second = acquire_or_activate_with(&runtime, IpcRequest::Show);
            let (request, _) = handle.join().unwrap().unwrap();
            (second, request)
        });
        assert!(matches!(second, Ok(InstanceAcquisition::ActivatedExisting)));
        assert_eq!(request, IpcRequest::Show);
    }

    #[test]
    fn stale_socket_with_held_lock_fails_without_stealing_lock() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let lock = InstanceLock::acquire(&runtime).unwrap();
        let stale = UnixListener::bind(socket_path(&runtime)).unwrap();
        drop(stale);
        let socket = socket_path(&runtime);
        assert!(fs::symlink_metadata(&socket).is_ok());

        let result = acquire_or_activate(&runtime);
        assert!(matches!(
            result,
            Err(InstanceError::Ipc(IpcError::SocketUnavailable))
        ));
        // Lock still held and stale socket untouched: not stolen.
        assert!(matches!(
            InstanceLock::acquire(&runtime),
            Err(LockError::AlreadyHeld)
        ));
        assert!(fs::symlink_metadata(&socket).is_ok());
        drop(lock);

        // Once the stale lock is released, a new primary removes the stale
        // socket path and binds cleanly.
        match acquire_or_activate(&runtime).unwrap() {
            InstanceAcquisition::Primary(_) => {}
            InstanceAcquisition::ActivatedExisting => panic!("lock released"),
        }
    }

    #[test]
    fn missing_socket_with_held_lock_fails_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let _lock = InstanceLock::acquire(&runtime).unwrap();
        let result = acquire_or_activate(&runtime);
        assert!(matches!(
            result,
            Err(InstanceError::Ipc(IpcError::SocketUnavailable))
        ));
    }
}
