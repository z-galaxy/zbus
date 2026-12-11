//! Opening a socket on a thread that is free to wait in the kernel.
//!
//! The connects here are blocking ones, so the kernel completes them before they return: for a
//! TCP stream that is the handshake, and for a unix stream whose listener's backlog is full, it is
//! a wait for room in it. That is why they belong on a thread made for blocking work, such as the
//! one [`Runtime::spawn_blocking`] hands out, and not on one that drives a runtime.
//!
//! A stream is switched to non-blocking mode only once it is connected, which is how the
//! connection registers it with a runtime and does its I/O on it.
//!
//! [`Runtime::spawn_blocking`]: crate::runtime::traits::Runtime::spawn_blocking

#[cfg(test)]
use std::net::{SocketAddr, TcpStream};
use std::{io, path::Path};

use crate::runtime::IoSource;

/// A new TCP stream, connected to `address` and in non-blocking mode.
#[cfg(test)]
pub(crate) fn connect_tcp_blocking(address: SocketAddr) -> io::Result<IoSource> {
    // A signal handler without `SA_RESTART` interrupts a connect that has yet to complete, and the
    // connection carries on in the kernel. std's connect asks again, which waits for it, or, where
    // the kernel made it in between, takes the socket being connected already for the success
    // asked for.
    let stream = TcpStream::connect(address)?;
    stream.set_nonblocking(true)?;

    Ok(IoSource::from(super::Owned::from(stream)))
}

/// A new unix stream, connected to the socket at `path` and in non-blocking mode.
///
/// On Linux and Android, a `path` whose first byte is zero names a socket in the abstract
/// namespace.
pub(crate) fn connect_unix_blocking(path: &Path) -> io::Result<IoSource> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;

        let address = super::unix_socket_address(path)?;
        // A signal handler without `SA_RESTART` interrupts a connect that waits for room in the
        // listener's backlog, and std's connect of a unix stream doesn't ask again. Nothing of the
        // connection stays under way in the kernel then, so a new socket starts it over.
        let stream = loop {
            match UnixStream::connect_addr(&address) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                connected => break connected?,
            }
        };
        stream.set_nonblocking(true)?;

        Ok(IoSource::from(super::Owned::from(stream)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::{FromRawSocket, IntoRawSocket, OwnedSocket};

        let stream = uds_windows::UnixStream::connect(path)?;
        stream.set_nonblocking(true)?;
        // SAFETY: The stream hands its socket over, and so no longer owns it: the `OwnedSocket` is
        // its only owner from then on.
        let socket = unsafe { OwnedSocket::from_raw_socket(stream.into_raw_socket()) };

        Ok(IoSource::from(socket))
    }
}
