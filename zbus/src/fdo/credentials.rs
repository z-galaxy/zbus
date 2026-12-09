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
    /// * on Linux and Android, its process ID, unless its process has none in the PID namespace of
    ///   this one,
    /// * on Linux 6.5 and later, a file descriptor that pins its process ([`Self::process_fd`]),
    ///   unless the kernel has none to give, as before Linux 6.16 for a process that has exited,
    /// * on Linux 4.13 and later, its groups, those that its process had as it connected.
    ///
    /// On macOS and the BSDs, the socket tells the user ID alone. On Linux before 4.13 and on
    /// Android, it doesn't tell the groups, so the credentials leave them out:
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
fn socket_credentials(fd: BorrowedFd<'_>) -> io::Result<ConnectionCredentials> {
    let mut creds = ConnectionCredentials::default();

    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        let ucred = peer_ucred(fd)?;
        // Where the socket holds no credentials of a peer, the kernel tells a user ID of -1, which
        // no process has, rather than fail as `getpeereid(3)` does on the BSDs.
        if ucred.uid == libc::uid_t::MAX {
            return Err(no_peer(fd));
        }
        creds = creds.set_unix_user_id(ucred.uid);
        // The kernel gives 0 for a peer whose process has no ID in the PID namespace of the caller,
        // which names no process here. Its process descriptor, below, still does.
        if let Some(pid) = u32::try_from(ucred.pid).ok().filter(|&pid| pid != 0) {
            creds = creds.set_process_id(pid);
        }

        #[cfg(target_os = "linux")]
        {
            // FIXME: Replace with rustix API when it provides SO_PEERPIDFD sockopt:
            // https://github.com/bytecodealliance/rustix/pull/1474
            use libc::{c_int, socklen_t};
            use std::{
                mem::{MaybeUninit, size_of},
                os::fd::{AsRawFd, FromRawFd, OwnedFd},
            };

            let mut pidfd = MaybeUninit::<c_int>::zeroed();
            let mut len = size_of::<c_int>() as socklen_t;

            // SAFETY: `pidfd` has room for the `len` bytes of the descriptor that `SO_PEERPIDFD`
            // fills in, and `fd` stays open for as long as the call lasts.
            let ret = unsafe {
                libc::getsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERPIDFD,
                    pidfd.as_mut_ptr().cast(),
                    &mut len,
                )
            };

            if ret == 0 {
                // SAFETY: `pidfd` was zeroed, and any bytes make a valid `c_int`.
                let pidfd = unsafe { pidfd.assume_init() };
                // SAFETY: The call opened `pidfd` for this process, and nothing else owns it.
                let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
                creds = creds.set_process_fd(pidfd.into());
            } else if ret < 0 {
                let err = io::Error::last_os_error();
                // The kernel may have no descriptor to give, which leaves it out, as dbus-broker
                // does: one older than 6.5 has no such option (ENOPROTOOPT), the socket may have
                // no peer process (ENODATA), and one older than 6.16 has none for a process that
                // has exited (EINVAL or ESRCH), as one that connected and went may have.
                if !matches!(
                    err.raw_os_error(),
                    Some(libc::ENOPROTOOPT | libc::ENODATA | libc::EINVAL | libc::ESRCH)
                ) {
                    return Err(err);
                }
            }
        }

        // The groups that the process of the peer had as it connected, which the socket tells on
        // Linux from 4.13 on. Where it doesn't, the credentials leave them out, as the D-Bus
        // specification wants them complete or absent.
        #[cfg(target_os = "linux")]
        if let Some(groups) = peer_groups(fd, ucred.gid)? {
            for group in groups {
                creds = creds.add_unix_group_id(group);
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        use std::os::fd::AsRawFd;

        // FIXME: Replace with rustix API when it provides the require API:
        // https://github.com/bytecodealliance/rustix/issues/1533
        let mut uid: libc::uid_t = 0;
        let mut gid: libc::gid_t = 0;

        // SAFETY: `uid` and `gid` are valid for the writes of the call, and `fd` stays open for as
        // long as it lasts.
        let ret = unsafe { libc::getpeereid(fd.as_raw_fd(), &mut uid, &mut gid) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }

        creds = creds.set_unix_user_id(uid);

        // FIXME: Handle pid fetching too
    }

    Ok(creds)
}

/// The credentials that the peer of the socket `fd` had as it connected, from `SO_PEERCRED`.
///
/// rustix has this call, but it holds the process ID in a type that has no 0, which the kernel
/// gives for a peer in another PID namespace, and fails for such a peer.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn peer_ucred(fd: BorrowedFd<'_>) -> io::Result<libc::ucred> {
    use std::os::fd::AsRawFd;

    let mut ucred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `ucred` has room for the `len` bytes that `SO_PEERCRED` fills in, and `fd` stays open
    // for as long as the call lasts.
    let ret = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut ucred).cast(),
            &mut len,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(ucred)
}

/// The error for the socket `fd`, which holds no credentials of a peer, as FreeBSD's
/// `getpeereid(3)` has it: `ENOTCONN` for a socket that connects to its peer, such as a stream
/// socket, which isn't connected then, and `EINVAL` for a socket of datagrams.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn no_peer(fd: BorrowedFd<'_>) -> io::Error {
    use std::os::fd::AsRawFd;

    let mut kind: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `kind` has room for the `len` bytes that `SO_TYPE` fills in, and `fd` stays open for
    // as long as the call lasts.
    let ret = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_TYPE,
            std::ptr::from_mut(&mut kind).cast(),
            &mut len,
        )
    };
    let errno = match kind {
        libc::SOCK_STREAM | libc::SOCK_SEQPACKET if ret == 0 => libc::ENOTCONN,
        _ => libc::EINVAL,
    };

    io::Error::from_raw_os_error(errno)
}

/// The groups that the process of the peer of the socket `fd` had as it connected, from
/// `SO_PEERGROUPS`, with `gid`, its primary group, numerically sorted as the D-Bus specification
/// requires them: none if the kernel is older than 4.13, which has no such option, or holds no
/// credentials of the peer.
#[cfg(target_os = "linux")]
fn peer_groups(fd: BorrowedFd<'_>, gid: libc::gid_t) -> io::Result<Option<Vec<u32>>> {
    use std::{mem::size_of, os::fd::AsRawFd};

    let mut groups: Vec<libc::gid_t> = vec![0; INITIAL_GROUPS];
    loop {
        let room = groups.len() * size_of::<libc::gid_t>();
        let mut len = libc::socklen_t::try_from(room).unwrap_or(libc::socklen_t::MAX);
        // SAFETY: `groups` has room for the `len` bytes that `SO_PEERGROUPS` fills in, and `fd`
        // stays open for as long as the call lasts.
        let ret = unsafe {
            libc::getsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERGROUPS,
                groups.as_mut_ptr().cast(),
                &mut len,
            )
        };
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        if ret == 0 {
            groups.truncate(len / size_of::<libc::gid_t>());

            break;
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            // The peer has more groups than there is room for, and `len` is the room they take.
            Some(libc::ERANGE) if len > room => {
                groups.resize(len.div_ceil(size_of::<libc::gid_t>()), 0);
            }
            Some(libc::ENOPROTOOPT | libc::ENODATA) => return Ok(None),
            _ => return Err(err),
        }
    }
    // The kernel gives the supplementary groups alone.
    groups.push(gid);
    groups.sort_unstable();
    groups.dedup();

    Ok(Some(groups))
}

/// How many groups a lookup of the groups of a peer makes room for at first, which is enough for
/// most users: it makes room for more if the user has more.
#[cfg(target_os = "linux")]
const INITIAL_GROUPS: usize = 64;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::net::UnixStream;

    use rustix::process::{getegid, geteuid, getgroups};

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
        assert_eq!(credentials.unix_user_id(), Some(geteuid().as_raw()));
        assert_eq!(credentials.process_id(), Some(std::process::id()));
        let mut groups: Vec<_> = getgroups()
            .unwrap()
            .into_iter()
            .map(|group| group.as_raw())
            .chain([getegid().as_raw()])
            .collect();
        groups.sort_unstable();
        groups.dedup();
        assert_eq!(credentials.unix_group_ids(), Some(&groups));
    }
}
