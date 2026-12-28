//! The credentials of the peer of a unix socket.

use std::{
    io,
    os::fd::{AsFd, BorrowedFd},
};

use super::ConnectionCredentials;

impl ConnectionCredentials {
    /// The credentials of the peer of the unix-domain socket `socket`, as a connection over the
    /// socket has them.
    ///
    /// A program that accepts connections on its own sockets, such as a bus, uses this to know who
    /// connected, with no connection over the socket and no runtime. The credentials are:
    ///
    /// * the user ID of the peer,
    /// * its process ID, unless the socket doesn't tell it, as on DragonFly, on FreeBSD before 13,
    ///   and on Apple's platforms once the peer closed its end, or its process has none in the PID
    ///   namespace of this one,
    /// * on Linux 6.5 and later, a file descriptor that pins its process ([`Self::process_fd`]),
    ///   unless the kernel has none to give, as before Linux 6.16 for a process that has exited,
    /// * on Linux 4.13 and later, its groups, those that its process had as it connected.
    ///
    /// Elsewhere, the socket doesn't tell the groups, so the credentials leave them out:
    /// [`Self::unix_group_ids`] is `None`.
    ///
    /// The call only asks the socket, and doesn't block.
    ///
    /// This method is only available on Unix platforms, when the `comms` or the `core-p2p` feature
    /// is enabled.
    ///
    /// # Errors
    ///
    /// An I/O error if the socket can't tell the credentials, such as when `socket` isn't a
    /// socket.
    ///
    /// # Example
    ///
    /// ```
    /// use std::os::unix::net::UnixStream;
    /// use zbus::fdo::ConnectionCredentials;
    ///
    /// let (socket, _peer) = UnixStream::pair()?;
    ///
    /// let credentials = ConnectionCredentials::from_socket(&socket)?;
    /// assert!(credentials.unix_user_id().is_some());
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn from_socket(socket: impl AsFd) -> io::Result<Self> {
        socket_credentials(socket.as_fd())
    }
}

/// Everything about the peer of the socket `fd` that the socket reports.
#[cfg(any(
    target_os = "android",
    target_os = "linux",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
))]
fn socket_credentials(fd: BorrowedFd<'_>) -> io::Result<ConnectionCredentials> {
    let peer = zocket::Socket::new(fd).peer_credentials()?;
    let creds = ConnectionCredentials::default().set_unix_user_id(peer.uid.as_raw());
    let creds = match peer.pid {
        Some(pid) => creds.set_process_id(pid.as_raw()),
        None => creds,
    };

    #[cfg(target_os = "linux")]
    let creds = {
        let mut creds = creds;
        if let Some(pidfd) = peer.pidfd {
            creds = creds.set_process_fd(pidfd.into());
        }

        // The groups that the process of the peer had as it connected, which the socket tells on
        // Linux from 4.13 on. Where it doesn't, the credentials leave them out, as the D-Bus
        // specification wants them complete or absent.
        if let Some(groups) = peer.groups {
            // The socket tells the supplementary groups alone, and the specification wants them
            // sorted.
            let mut groups: Vec<_> = groups.into_iter().map(zocket::Gid::as_raw).collect();
            groups.push(peer.gid.as_raw());
            groups.sort_unstable();
            groups.dedup();
            for group in groups {
                creds = creds.add_unix_group_id(group);
            }
        }

        creds
    };

    Ok(creds)
}

/// Everything about the peer of the socket `fd` that the socket reports, which is nothing on the
/// platforms not listed above.
#[cfg(not(any(
    target_os = "android",
    target_os = "linux",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd"
)))]
fn socket_credentials(_fd: BorrowedFd<'_>) -> io::Result<ConnectionCredentials> {
    Ok(ConnectionCredentials::default())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::{os::unix::net::UnixStream, ptr};

    use crate::fdo::ConnectionCredentials;

    /// The credentials of a peer come from its socket whole: its user, its process, and the groups
    /// that its process has, along with its primary group.
    #[test]
    fn credentials_of_a_peer() {
        let (socket, _peer) = UnixStream::pair().unwrap();

        let credentials = ConnectionCredentials::from_socket(&socket).unwrap();

        assert_ours(&credentials);
    }

    /// A descriptor that is not a socket has no peer to tell the credentials of.
    #[test]
    fn a_descriptor_that_is_no_socket_has_no_credentials() {
        let (read, _write) = std::io::pipe().unwrap();

        let error = ConnectionCredentials::from_socket(&read).unwrap_err();

        assert_eq!(error.raw_os_error(), Some(libc::ENOTSOCK), "{error}");
    }

    /// A socket that isn't connected holds no credentials of a peer, nor does a socket of
    /// datagrams that `connect(2)` connected, which keeps none of its peer: there are none to tell,
    /// where the kernel tells a user and a group of -1.
    #[test]
    fn a_socket_with_no_peer_has_no_credentials() {
        use std::os::{
            fd::{FromRawFd, OwnedFd},
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        };

        // SAFETY: The call has no preconditions.
        let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: The call opened `fd` for this process, and nothing else owns it.
        let unconnected = unsafe { OwnedFd::from_raw_fd(fd) };
        let error = ConnectionCredentials::from_socket(&unconnected).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTCONN), "{error}");

        let name = format!("zbus-credentials-{}", std::process::id());
        let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let _server = UnixDatagram::bind_addr(&address).unwrap();
        let client = UnixDatagram::unbound().unwrap();
        client.connect_addr(&address).unwrap();
        let error = ConnectionCredentials::from_socket(&client).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL), "{error}");
    }

    /// The credentials of the peer of a socket that no connection runs over are those that a
    /// connection over it would have.
    #[cfg(feature = "comms")]
    #[test]
    fn credentials_of_the_peer_of_a_socket_of_its_own() {
        let (socket, _peer) = UnixStream::pair().unwrap();

        let credentials = crate::block_on(ConnectionCredentials::of_peer(&socket)).unwrap();

        assert_ours(&credentials);
    }

    /// `ConnectionCredentials::of_peer` fails on a descriptor that is not a socket, as
    /// `ConnectionCredentials::from_socket` does.
    #[cfg(feature = "comms")]
    #[test]
    fn a_descriptor_that_is_no_socket_has_no_peer_credentials() {
        let (read, _write) = std::io::pipe().unwrap();

        let credentials = crate::block_on(ConnectionCredentials::of_peer(&read));

        let Err(crate::Error::InputOutput(e)) = &credentials else {
            panic!("a pipe has credentials: {credentials:?}");
        };
        assert_eq!(e.raw_os_error(), Some(libc::ENOTSOCK), "{e}");
    }

    /// Asserts that `credentials` are those of this process, as the peer of a socket pair that it
    /// made has them.
    fn assert_ours(credentials: &ConnectionCredentials) {
        assert_eq!(credentials.unix_user_id(), Some(crate::process::geteuid()));
        assert_eq!(credentials.process_id(), Some(std::process::id()));
        assert_eq!(credentials.unix_group_ids(), Some(&groups()));
    }

    /// The groups of the process, sorted: its supplementary groups and its effective group, which
    /// can be among them.
    fn groups() -> Vec<u32> {
        // SAFETY: With a size of 0, the call only counts the groups, and writes none.
        let count = unsafe { libc::getgroups(0, ptr::null_mut()) };
        assert!(count >= 0, "{}", std::io::Error::last_os_error());
        let mut groups = vec![0; usize::try_from(count).unwrap()];
        // SAFETY: `groups` has room for `count` groups, as many as the call writes at most.
        let count = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        assert!(count >= 0, "{}", std::io::Error::last_os_error());
        groups.truncate(usize::try_from(count).unwrap());
        // SAFETY: The call has no preconditions, and always succeeds.
        groups.push(unsafe { libc::getegid() });
        groups.sort_unstable();
        groups.dedup();

        groups
    }
}
