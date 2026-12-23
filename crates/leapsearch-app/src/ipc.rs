//! Local Unix-socket activation protocol and single-instance signalling.
//!
//! The activation socket lives at `<runtime_dir>/ipc.sock` in a user-private
//! `0700` directory. The socket is `0600`, every peer's UID is checked with
//! `SO_PEERCRED` before a request is read, and both requests and responses
//! are versioned and bounded.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::AsFd as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{
    AddressFamily, SocketAddrUnix, SocketType, accept, bind, listen, socket,
    sockopt::socket_peercred,
};
use rustix::process::geteuid;

/// File name of the activation socket inside the runtime directory.
pub const IPC_SOCKET_NAME: &str = "ipc.sock";
/// Request magic bytes (`8` ASCII bytes).
pub const IPC_MAGIC: [u8; 8] = *b"LEAPIPC1";
/// Current IPC protocol version.
pub const IPC_PROTOCOL_VERSION: u32 = 1;
/// Exact encoded request length: magic (8) + version (4 LE) + kind (1).
pub const IPC_REQUEST_LEN: usize = 13;
/// Maximum bytes accepted for any request (bounds reads).
pub const IPC_MAX_REQUEST_LEN: usize = 64;

const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Versioned client request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcRequest {
    /// Bring the existing instance's window to the foreground.
    Activate = 1,
    /// Show the existing instance's window without toggling it away.
    Show = 2,
    /// Ask the existing instance to open a new search window.
    NewWindow = 3,
}

impl IpcRequest {
    #[must_use]
    pub const fn kind_byte(self) -> u8 {
        self as u8
    }

    const fn from_kind_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Activate),
            2 => Some(Self::Show),
            3 => Some(Self::NewWindow),
            _ => None,
        }
    }
}

/// Single-byte server response status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum IpcStatus {
    /// Request accepted.
    Ok = 0,
    /// Requested protocol version is not supported.
    UnsupportedVersion = 1,
    /// Request framing or kind is invalid.
    InvalidRequest = 2,
    /// Peer credentials did not match the engine owner.
    Unauthorized = 3,
}

impl IpcStatus {
    const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Ok),
            1 => Some(Self::UnsupportedVersion),
            2 => Some(Self::InvalidRequest),
            3 => Some(Self::Unauthorized),
            _ => None,
        }
    }
}

/// Peer credentials reported by `SO_PEERCRED`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerCredentials {
    /// Peer process ID.
    pub pid: u32,
    /// Peer user ID.
    pub uid: u32,
    /// Peer group ID.
    pub gid: u32,
}

/// IPC failure.
#[derive(Debug)]
pub enum IpcError {
    /// Underlying filesystem or socket I/O failure.
    Io(io::Error),
    /// The configured socket path exists but is not a Unix socket.
    SocketPathNotSocket,
    /// The socket path is not owned by the current user or is accessible to
    /// group/other users.
    SocketInsecure { uid: u32, mode: u32 },
    /// Connecting failed because no live listener owns the socket (missing
    /// or stale socket path). The caller must not steal the engine lock.
    SocketUnavailable,
    /// Peer UID did not equal the expected engine owner UID.
    PeerUidMismatch { expected: u32, actual: u32 },
    /// Request version is not supported.
    UnsupportedVersion { found: u32, expected: u32 },
    /// Request framing or kind is invalid.
    InvalidMessage,
    /// Server returned a non-OK status.
    Rejected(IpcStatus),
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(f, "IPC I/O error: {err}"),
            Self::SocketPathNotSocket => {
                f.write_str("activation socket path exists but is not a Unix socket")
            }
            Self::SocketInsecure { uid, mode } => {
                write!(
                    f,
                    "activation socket has insecure owner/mode {uid}:{mode:04o}"
                )
            }
            Self::SocketUnavailable => {
                f.write_str("activation socket is missing or stale (connection refused)")
            }
            Self::PeerUidMismatch { expected, actual } => write!(
                f,
                "activation peer UID {actual} does not match expected UID {expected}"
            ),
            Self::UnsupportedVersion { found, expected } => write!(
                f,
                "unsupported IPC protocol version {found} (expected {expected})"
            ),
            Self::InvalidMessage => f.write_str("invalid activation request message"),
            Self::Rejected(status) => write!(f, "activation request rejected: {status:?}"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<io::Error> for IpcError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Returns the activation socket path inside `runtime_dir`.
#[must_use]
pub fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(IPC_SOCKET_NAME)
}

/// Encodes a request into the fixed 13-byte wire format.
#[must_use]
pub fn encode_request(request: IpcRequest) -> [u8; IPC_REQUEST_LEN] {
    let mut out = [0u8; IPC_REQUEST_LEN];
    out[..8].copy_from_slice(&IPC_MAGIC);
    out[8..12].copy_from_slice(&IPC_PROTOCOL_VERSION.to_le_bytes());
    out[12] = request.kind_byte();
    out
}

/// Decodes and validates a request from bytes.
///
/// The input must be exactly [`IPC_REQUEST_LEN`] bytes and carry the current
/// magic, version, and a known request kind.
pub fn decode_request(bytes: &[u8]) -> Result<IpcRequest, IpcError> {
    if bytes.len() != IPC_REQUEST_LEN {
        return Err(IpcError::InvalidMessage);
    }
    if bytes[..8] != IPC_MAGIC {
        return Err(IpcError::InvalidMessage);
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    if version != IPC_PROTOCOL_VERSION {
        return Err(IpcError::UnsupportedVersion {
            found: version,
            expected: IPC_PROTOCOL_VERSION,
        });
    }
    IpcRequest::from_kind_byte(bytes[12]).ok_or(IpcError::InvalidMessage)
}

/// Reads `SO_PEERCRED` for a connected Unix stream.
pub fn peer_credentials(stream: &UnixStream) -> Result<PeerCredentials, IpcError> {
    let cred = socket_peercred(stream.as_fd()).map_err(io::Error::from)?;
    Ok(PeerCredentials {
        pid: u32::try_from(cred.pid.as_raw_pid()).unwrap_or(0),
        uid: cred.uid.as_raw(),
        gid: cred.gid.as_raw(),
    })
}

/// Writes a one-byte response status.
fn write_status(stream: &mut UnixStream, status: IpcStatus) -> Result<(), IpcError> {
    stream.write_all(&[status as u8])?;
    Ok(())
}

fn write_encoding_error(stream: &mut UnixStream, error: &IpcError) -> Result<(), IpcError> {
    let status = match error {
        IpcError::UnsupportedVersion { .. } => IpcStatus::UnsupportedVersion,
        _ => IpcStatus::InvalidRequest,
    };
    write_status(stream, status)
}

/// Listener for incoming activation requests.
pub struct ActivationServer {
    listener: std::os::fd::OwnedFd,
    path: PathBuf,
}

impl ActivationServer {
    /// Creates the private runtime directory if needed, removes a stale socket
    /// file (the engine lock must already be held by the caller), binds a new
    /// Unix stream socket, restricts it to `0600`, and starts listening.
    pub fn bind(runtime_dir: &Path) -> Result<Self, IpcError> {
        fs::create_dir_all(runtime_dir)?;
        let dir_meta = fs::symlink_metadata(runtime_dir)?;
        if !dir_meta.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "runtime directory path is not a directory",
            )
            .into());
        }
        fs::set_permissions(runtime_dir, fs::Permissions::from_mode(0o700))?;
        let path = socket_path(runtime_dir);
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_socket() {
                    fs::remove_file(&path)?;
                } else {
                    return Err(IpcError::SocketPathNotSocket);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let listener =
            socket(AddressFamily::UNIX, SocketType::STREAM, None).map_err(io::Error::from)?;
        let address = SocketAddrUnix::new(&path).map_err(io::Error::from)?;
        bind(&listener, &address).map_err(io::Error::from)?;
        let setup = (|| -> io::Result<()> {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            listen(&listener, 16).map_err(io::Error::from)?;
            Ok(())
        })();
        if let Err(err) = setup {
            let _ = fs::remove_file(&path);
            return Err(err.into());
        }
        Ok(Self { listener, path })
    }

    /// Path of the bound socket.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn prepare_stream(
        &self,
        fd: std::os::fd::OwnedFd,
    ) -> Result<(UnixStream, PeerCredentials), IpcError> {
        let stream = UnixStream::from(fd);
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let creds = peer_credentials(&stream)?;
        Ok((stream, creds))
    }

    fn accept_stream(&self) -> Result<(UnixStream, PeerCredentials), IpcError> {
        loop {
            match accept(&self.listener) {
                Ok(fd) => return self.prepare_stream(fd),
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => return Err(io::Error::from(err).into()),
            }
        }
    }

    fn read_request_stream(
        &self,
        mut stream: UnixStream,
        creds: PeerCredentials,
        expected_uid: u32,
    ) -> Result<(IpcRequest, PeerCredentials), IpcError> {
        if creds.uid != expected_uid {
            let _ = write_status(&mut stream, IpcStatus::Unauthorized);
            return Err(IpcError::PeerUidMismatch {
                expected: expected_uid,
                actual: creds.uid,
            });
        }
        let mut buf = [0u8; IPC_REQUEST_LEN];
        if let Err(err) = stream.read_exact(&mut buf) {
            let _ = write_status(&mut stream, IpcStatus::InvalidRequest);
            return Err(IpcError::Io(err));
        }
        match decode_request(&buf) {
            Ok(request) => {
                write_status(&mut stream, IpcStatus::Ok)?;
                Ok((request, creds))
            }
            Err(err) => {
                write_encoding_error(&mut stream, &err)?;
                Err(err)
            }
        }
    }

    /// Waits for one activation request, validating that the peer runs under
    /// the engine's effective UID.
    pub fn accept(&self) -> Result<(IpcRequest, PeerCredentials), IpcError> {
        self.accept_expecting_uid(geteuid().as_raw())
    }

    /// Waits for one activation request, validating the peer against an
    /// explicit UID. Exposed for tests and service-account wrappers.
    pub fn accept_expecting_uid(
        &self,
        expected_uid: u32,
    ) -> Result<(IpcRequest, PeerCredentials), IpcError> {
        let (stream, creds) = self.accept_stream()?;
        self.read_request_stream(stream, creds, expected_uid)
    }

    /// Non-blocking check for one activation request (used by the UI loop
    /// and orderly shutdown polling). Returns `Ok(None)` when no connection is
    /// pending.
    pub fn try_accept_expecting_uid(
        &self,
        expected_uid: u32,
    ) -> Result<Option<(IpcRequest, PeerCredentials)>, IpcError> {
        let mut fds = [PollFd::new(&self.listener, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(None),
            Err(err) => return Err(io::Error::from(err).into()),
        }
        let (stream, creds) = self.accept_stream()?;
        self.read_request_stream(stream, creds, expected_uid)
            .map(Some)
    }

    /// Non-blocking activation check validated against the engine UID.
    pub fn try_accept(&self) -> Result<Option<(IpcRequest, PeerCredentials)>, IpcError> {
        self.try_accept_expecting_uid(geteuid().as_raw())
    }
}

impl Drop for ActivationServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Sends one request to a live activation server and waits for its status.
///
/// Returns [`IpcError::SocketUnavailable`] when the socket is missing or has
/// no listener (stale socket). It never removes or replaces the socket.
pub fn send_request(socket_path: &Path, request: IpcRequest) -> Result<(), IpcError> {
    let meta = match fs::symlink_metadata(socket_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(IpcError::SocketUnavailable);
        }
        Err(err) => return Err(err.into()),
    };
    if !meta.file_type().is_socket() {
        return Err(IpcError::SocketPathNotSocket);
    }
    let mut stream = match UnixStream::connect(socket_path) {
        Ok(stream) => stream,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            return Err(IpcError::SocketUnavailable);
        }
        Err(err) => return Err(err.into()),
    };
    // Validate permissions only once we know a live listener accepted the
    // connection, so a stale dead socket still reports `SocketUnavailable`.
    // Nothing has been written yet, so a rejected socket never sees a request.
    let meta = fs::symlink_metadata(socket_path)?;
    if !meta.file_type().is_socket() {
        return Err(IpcError::SocketPathNotSocket);
    }
    let mode = meta.permissions().mode() & 0o777;
    let uid = meta.uid();
    if uid != geteuid().as_raw() || mode & 0o077 != 0 {
        return Err(IpcError::SocketInsecure { uid, mode });
    }
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.write_all(&encode_request(request))?;
    let mut response = [0u8; 1];
    stream.read_exact(&mut response)?;
    match IpcStatus::from_byte(response[0]) {
        Some(IpcStatus::Ok) => Ok(()),
        Some(status) => Err(IpcError::Rejected(status)),
        None => Err(IpcError::InvalidMessage),
    }
}

/// Requests activation of the instance listening in `runtime_dir`.
pub fn request_activation(runtime_dir: &Path) -> Result<(), IpcError> {
    send_request(&socket_path(runtime_dir), IpcRequest::Activate)
}

/// Requests the instance in `runtime_dir` to show its window.
pub fn request_show(runtime_dir: &Path) -> Result<(), IpcError> {
    send_request(&socket_path(runtime_dir), IpcRequest::Show)
}

/// Requests the instance in `runtime_dir` to open another search window.
pub fn request_new_window(runtime_dir: &Path) -> Result<(), IpcError> {
    send_request(&socket_path(runtime_dir), IpcRequest::NewWindow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn request_encoding_roundtrips_and_rejects_malformed() {
        for request in [
            IpcRequest::Activate,
            IpcRequest::Show,
            IpcRequest::NewWindow,
        ] {
            let encoded = encode_request(request);
            assert_eq!(decode_request(&encoded).unwrap(), request);
        }
        assert!(matches!(
            decode_request(&[0u8; 4]),
            Err(IpcError::InvalidMessage)
        ));
        let mut bad_version = encode_request(IpcRequest::Activate);
        bad_version[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(matches!(
            decode_request(&bad_version),
            Err(IpcError::UnsupportedVersion {
                found: 2,
                expected: 1
            })
        ));
        let mut bad_kind = encode_request(IpcRequest::Activate);
        bad_kind[12] = 99;
        assert!(matches!(
            decode_request(&bad_kind),
            Err(IpcError::InvalidMessage)
        ));
        let mut bad_magic = encode_request(IpcRequest::Activate);
        bad_magic[0] = b'X';
        assert!(matches!(
            decode_request(&bad_magic),
            Err(IpcError::InvalidMessage)
        ));
    }

    #[test]
    fn activation_roundtrip_and_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        assert_eq!(
            fs::metadata(&runtime).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(server.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let handle = thread::spawn(move || server.accept());
        request_activation(&runtime).unwrap();
        let (request, creds) = handle.join().unwrap().unwrap();
        assert_eq!(request, IpcRequest::Activate);
        assert_eq!(creds.uid, geteuid().as_raw());
        assert_eq!(creds.gid, rustix::process::getegid().as_raw());
    }

    #[test]
    fn new_window_request_is_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        let handle = thread::spawn(move || server.accept());
        request_new_window(&runtime).unwrap();
        assert_eq!(handle.join().unwrap().unwrap().0, IpcRequest::NewWindow);
    }

    #[test]
    fn show_request_is_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        let handle = thread::spawn(move || server.accept());
        request_show(&runtime).unwrap();
        assert_eq!(handle.join().unwrap().unwrap().0, IpcRequest::Show);
    }

    #[test]
    fn stale_socket_is_replaced_by_server_and_reported_by_client() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        fs::create_dir_all(&runtime).unwrap();
        let path = socket_path(&runtime);
        let stale = UnixListener::bind(&path).unwrap();
        drop(stale);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());
        assert!(matches!(
            request_activation(&runtime),
            Err(IpcError::SocketUnavailable)
        ));
        let server = ActivationServer::bind(&runtime).unwrap();
        let handle = thread::spawn(move || server.accept());
        request_activation(&runtime).unwrap();
        assert_eq!(handle.join().unwrap().unwrap().0, IpcRequest::Activate);
    }

    #[test]
    fn non_socket_path_is_not_removed_and_missing_socket_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        assert!(matches!(
            request_activation(&runtime),
            Err(IpcError::SocketUnavailable)
        ));
        fs::create_dir_all(&runtime).unwrap();
        let path = socket_path(&runtime);
        fs::write(&path, b"keep me").unwrap();
        assert!(matches!(
            ActivationServer::bind(&runtime),
            Err(IpcError::SocketPathNotSocket)
        ));
        assert_eq!(fs::read(&path).unwrap(), b"keep me");
        assert!(matches!(
            request_activation(&runtime),
            Err(IpcError::SocketPathNotSocket)
        ));
    }

    #[test]
    fn try_accept_is_nonblocking_then_delivers_request() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        assert!(server.try_accept().unwrap().is_none());
        let handle = thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                if let Some(result) = server.try_accept().unwrap() {
                    return result;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "request never arrived"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        request_activation(&runtime).unwrap();
        let (request, _creds) = handle.join().unwrap();
        assert_eq!(request, IpcRequest::Activate);
    }

    #[test]
    fn insecure_socket_permissions_are_rejected_by_client() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        fs::set_permissions(server.path(), fs::Permissions::from_mode(0o666)).unwrap();
        assert!(matches!(
            request_activation(&runtime),
            Err(IpcError::SocketInsecure { mode: 0o666, .. })
        ));
    }

    #[test]
    fn peer_uid_mismatch_is_rejected_with_unauthorized_status() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        let uid = geteuid().as_raw();
        let wrong = uid.wrapping_add(1);
        let handle = thread::spawn(move || server.accept_expecting_uid(wrong));
        let result = request_activation(&runtime);
        assert!(matches!(
            result,
            Err(IpcError::Rejected(IpcStatus::Unauthorized))
        ));
        let server_result = handle.join().unwrap();
        assert!(matches!(
            server_result,
            Err(IpcError::PeerUidMismatch { expected, actual })
                if expected == wrong && actual == uid
        ));
    }

    #[test]
    fn unsupported_version_request_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        let handle = thread::spawn(move || server.accept());
        let mut stream = UnixStream::connect(socket_path(&runtime)).unwrap();
        let mut request = encode_request(IpcRequest::Activate);
        request[8..12].copy_from_slice(&7u32.to_le_bytes());
        stream.write_all(&request).unwrap();
        let mut response = [0u8; 1];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(response[0], IpcStatus::UnsupportedVersion as u8);
        assert!(matches!(
            handle.join().unwrap(),
            Err(IpcError::UnsupportedVersion {
                found: 7,
                expected: 1
            })
        ));
    }

    #[test]
    fn truncated_request_is_rejected_with_invalid_request_status() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        let handle = thread::spawn(move || server.accept());
        let mut stream = UnixStream::connect(socket_path(&runtime)).unwrap();
        stream
            .write_all(&encode_request(IpcRequest::Activate)[..4])
            .unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        let mut response = [0u8; 1];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(response[0], IpcStatus::InvalidRequest as u8);
        assert!(matches!(handle.join().unwrap(), Err(IpcError::Io(_))));
    }

    #[test]
    fn invalid_request_kind_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        let server = ActivationServer::bind(&runtime).unwrap();
        let handle = thread::spawn(move || server.accept());
        let mut stream = UnixStream::connect(socket_path(&runtime)).unwrap();
        let mut request = encode_request(IpcRequest::Activate);
        request[12] = 200;
        stream.write_all(&request).unwrap();
        let mut response = [0u8; 1];
        stream.read_exact(&mut response).unwrap();
        assert_eq!(response[0], IpcStatus::InvalidRequest as u8);
        assert!(matches!(
            handle.join().unwrap(),
            Err(IpcError::InvalidMessage)
        ));
    }
}
