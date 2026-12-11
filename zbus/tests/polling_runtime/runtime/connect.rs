//! The connects the runtime makes on its own poller and timer, with no thread to wait on.

use std::{
    future::poll_fn,
    io,
    net::{SocketAddr, TcpStream},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{self, UnixStream},
    },
    path::Path,
    time::Duration,
};

use zbus::runtime::{
    Interest, IoSource,
    traits::{self, PollIo},
};

use super::Handle;

/// A stream socket connected to the TCP endpoint at `address`.
pub(super) async fn tcp(handle: &Handle, address: SocketAddr) -> io::Result<IoSource> {
    made(handle, zocket::connect_tcp_nonblocking(&address)?).await
}

/// A stream socket connected to the unix-domain socket at `path`.
///
/// A non-blocking connect to a listener whose backlog is full is turned away at once, where a
/// blocking one would wait in the kernel for room in it. So the wait is done here instead, on the
/// runtime's own timer: the connect is tried again for as long as the backlog stays full.
pub(super) async fn unix(handle: &Handle, path: &Path) -> io::Result<IoSource> {
    let address = unix_address(path)?;

    loop {
        match zocket::connect_nonblocking(&address) {
            Ok(connection) => return made(handle, connection).await,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                traits::Runtime::sleep(handle, BACKLOG_INTERVAL).await
            }
            Err(e) => return Err(e),
        }
    }
}

/// The address of the unix-domain socket at `path`.
///
/// On Linux and Android, a `path` whose first byte is zero names a socket in the abstract namespace
/// by the rest of its bytes, as the runtime trait has it.
fn unix_address(path: &Path) -> io::Result<net::SocketAddr> {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        #[cfg(target_os = "android")]
        use std::os::android::net::SocketAddrExt;
        #[cfg(target_os = "linux")]
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::ffi::OsStrExt;

        if let Some((0, name)) = path.as_os_str().as_bytes().split_first() {
            return net::SocketAddr::from_abstract_name(name);
        }
    }

    net::SocketAddr::from_pathname(path)
}

/// The socket of `connection`, once its connection is made.
///
/// The socket is non-blocking from the moment it exists, so a connection the kernel cannot
/// complete straight away is waited for on the poller. The wait is for the socket to become
/// writable, which the kernel reports once it is done with the connection either way, and
/// [`settled`] then says which way it went.
async fn made<S>(handle: &Handle, connection: zocket::Connection<S>) -> io::Result<IoSource>
where
    S: Stream,
{
    let under_way = connection.under_way;
    let source = IoSource::from(connection.stream.into());
    if !under_way {
        return Ok(source);
    }

    let registration = traits::Runtime::register_io_source(handle, source.clone())?;
    let outcome =
        poll_fn(|cx| registration.poll_io(cx, Interest::Writable, || settled::<S>(&source))).await;
    // The poller has no more to watch the socket for, and zbus is about to register it again for
    // the connection's own traffic.
    drop(registration);
    outcome?;

    Ok(source)
}

/// How long a connect that a full listen backlog turned away waits before it is tried again.
const BACKLOG_INTERVAL: Duration = Duration::from_millis(20);

/// What has become of the connection under way on `source`, a socket of `S`'s domain.
///
/// A socket has no peer until its connection is made, so `getpeername` reporting `ENOTCONN` — which
/// arrives here as [`io::ErrorKind::NotConnected`] — is the mark of one still under way, and
/// `SO_ERROR` holds the reason for one that failed. A connection still under way is reported as a
/// would-block, which is what makes the wait a readiness wait like any other.
///
/// Both of the polling orders [`PollIo`] allows an implementation to choose between end up at the
/// same answer. Asked before the socket is known to be ready, this says the connection is still
/// under way and the caller waits; asked once the kernel has reported writability, it finds the
/// settled answer.
fn settled<S>(source: &IoSource) -> io::Result<()>
where
    S: Stream,
{
    // A duplicate of the descriptor is the same socket, whose error it takes.
    let stream = S::from(source.as_fd().try_clone_to_owned()?);

    match stream.take_error()? {
        Some(e) => Err(e),
        None => match stream.has_peer() {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotConnected => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            Err(e) => Err(e),
        },
    }
}

/// A stream of std's that a connect hands back, which tells what became of its connection.
///
/// Each asks for the peer of a socket of its own domain only, and fails on one of another domain.
trait Stream: From<OwnedFd> + Into<OwnedFd> {
    /// The error of the socket, which a connection that failed leaves.
    fn take_error(&self) -> io::Result<Option<io::Error>>;

    /// Whether the socket has a peer, which it has once its connection is made.
    fn has_peer(&self) -> io::Result<()>;
}

impl Stream for TcpStream {
    fn take_error(&self) -> io::Result<Option<io::Error>> {
        TcpStream::take_error(self)
    }

    fn has_peer(&self) -> io::Result<()> {
        self.peer_addr().map(|_| ())
    }
}

impl Stream for UnixStream {
    fn take_error(&self) -> io::Result<Option<io::Error>> {
        UnixStream::take_error(self)
    }

    fn has_peer(&self) -> io::Result<()> {
        self.peer_addr().map(|_| ())
    }
}
