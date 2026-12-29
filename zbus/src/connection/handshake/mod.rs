mod auth_mechanism;
mod client;
mod command;
mod common;
#[cfg(feature = "p2p")]
mod server;

use async_trait::async_trait;
#[cfg(unix)]
use rustix::process::geteuid;
use std::fmt::Debug;
use zbus_names::OwnedUniqueName;

#[cfg(windows)]
use crate::win32;
use crate::{Error, OwnedGuid, Result};

use super::socket::{BoxedSplit, ReadHalf, WriteHalf};

pub use auth_mechanism::AuthMechanism;
use client::Client;
use command::Command;
use common::Common;
#[cfg(feature = "p2p")]
use server::Server;

/// The result of a finalized handshake
///
/// The result of a finalized [`ClientHandshake`] or [`ServerHandshake`].
///
/// [`ClientHandshake`]: struct.ClientHandshake.html
/// [`ServerHandshake`]: struct.ServerHandshake.html
#[derive(Debug)]
pub struct Authenticated {
    pub(crate) socket_write: Box<dyn WriteHalf>,
    /// The server Guid
    pub(crate) server_guid: OwnedGuid,
    /// Whether file descriptor passing has been accepted by both sides
    #[cfg(unix)]
    pub(crate) cap_unix_fd: bool,

    pub(crate) socket_read: Option<Box<dyn ReadHalf>>,
    pub(crate) already_received_bytes: Vec<u8>,
    #[cfg(unix)]
    pub(crate) already_received_fds: Vec<std::os::fd::OwnedFd>,
    pub(crate) unique_name: Option<OwnedUniqueName>,
}

impl Authenticated {
    /// Create a client-side `Authenticated` for the given `socket`.
    pub async fn client(
        socket: BoxedSplit,
        server_guid: Option<OwnedGuid>,
        mechanism: Option<AuthMechanism>,
        bus: bool,
        user_id: Option<u32>,
    ) -> Result<Self> {
        Client::new(socket, mechanism, server_guid, bus, user_id)
            .perform()
            .await
    }

    /// Create a server-side `Authenticated` for the given `socket`.
    ///
    /// The function takes `client_uid` on Unix only. On Windows, it takes `client_sid` instead.
    #[cfg(feature = "p2p")]
    pub async fn server(
        socket: BoxedSplit,
        guid: OwnedGuid,
        #[cfg(unix)] client_uid: Option<u32>,
        #[cfg(windows)] client_sid: Option<String>,
        auth_mechanism: Option<AuthMechanism>,
        unique_name: Option<OwnedUniqueName>,
    ) -> Result<Self> {
        Server::new(
            socket,
            guid,
            #[cfg(unix)]
            client_uid,
            #[cfg(windows)]
            client_sid,
            auth_mechanism,
            unique_name,
        )?
        .perform()
        .await
    }
}

#[async_trait]
pub trait Handshake {
    /// Perform the handshake.
    ///
    /// On a successful handshake, you get an `Authenticated`. If you need to send a Bus Hello,
    /// this remains to be done.
    async fn perform(mut self) -> Result<Authenticated>;
}

fn sasl_auth_id() -> Result<String> {
    let id = {
        #[cfg(unix)]
        {
            geteuid().as_raw().to_string()
        }

        #[cfg(windows)]
        {
            win32::ProcessToken::open(None)?.sid()?
        }
    };

    Ok(id)
}

#[cfg(feature = "p2p")]
#[cfg(unix)]
#[cfg(test)]
mod tests {
    use futures_util::future::join;
    #[cfg(feature = "async-io")]
    use futures_util::io::{AsyncWrite, AsyncWriteExt};
    use ntest::timeout;
    #[cfg(feature = "async-io")]
    use std::os::unix::net::UnixStream;
    use std::{
        io::{self, Cursor},
        os::fd::{AsFd, BorrowedFd, OwnedFd},
    };
    use test_log::test;
    #[cfg(not(feature = "async-io"))]
    use tokio::{
        io::{AsyncWrite, AsyncWriteExt},
        net::UnixStream,
    };

    use super::*;

    use crate::{
        Guid,
        connection::{Socket, socket::Split},
    };

    fn create_async_socket_pair() -> (impl AsyncWrite + Socket, impl AsyncWrite + Socket) {
        // Tokio needs us to call the sync function from async context. :shrug:
        let (p0, p1) = crate::utils::block_on(async { UnixStream::pair().unwrap() });

        // initialize both handshakes
        #[cfg(feature = "async-io")]
        let (p0, p1) = {
            p0.set_nonblocking(true).unwrap();
            p1.set_nonblocking(true).unwrap();

            (
                async_io::Async::new(p0).unwrap(),
                async_io::Async::new(p1).unwrap(),
            )
        };

        (p0, p1)
    }

    #[test]
    #[timeout(15000)]
    fn handshake() {
        let (p0, p1) = create_async_socket_pair();

        let guid = OwnedGuid::from(Guid::generate());
        let client = Client::new(p0.into(), None, Some(guid.clone()), false, None);
        let server = Server::new(p1.into(), guid, Some(geteuid().as_raw()), None, None).unwrap();

        // proceed to the handshakes
        let (client, server) = crate::utils::block_on(join(
            async move { client.perform().await.unwrap() },
            async move { server.perform().await.unwrap() },
        ));

        assert_eq!(client.server_guid, server.server_guid);
        assert_eq!(client.cap_unix_fd, server.cap_unix_fd);
    }

    #[test]
    #[timeout(15000)]
    fn pipelined_handshake() {
        let (mut p0, p1) = create_async_socket_pair();
        let server = Server::new(
            p1.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            None,
            None,
        )
        .unwrap();

        crate::utils::block_on(
            p0.write_all(
                format!(
                    "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
                    hex::encode(sasl_auth_id().unwrap())
                )
                .as_bytes(),
            ),
        )
        .unwrap();
        let server = crate::utils::block_on(server.perform()).unwrap();

        assert!(server.cap_unix_fd);
    }

    #[test]
    #[timeout(15000)]
    fn separate_external_data() {
        let (mut p0, p1) = create_async_socket_pair();
        let server = Server::new(
            p1.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            None,
            None,
        )
        .unwrap();

        crate::utils::block_on(
            p0.write_all(
                format!(
                    "\0AUTH EXTERNAL\r\nDATA {}\r\nBEGIN\r\n",
                    hex::encode(sasl_auth_id().unwrap())
                )
                .as_bytes(),
            ),
        )
        .unwrap();
        crate::utils::block_on(server.perform()).unwrap();
    }

    #[test]
    #[timeout(15000)]
    fn missing_external_data() {
        let (mut p0, p1) = create_async_socket_pair();
        let server = Server::new(
            p1.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            None,
            None,
        )
        .unwrap();

        crate::utils::block_on(p0.write_all(b"\0AUTH EXTERNAL\r\nDATA\r\nBEGIN\r\n")).unwrap();
        crate::utils::block_on(server.perform()).unwrap();
    }

    /// A server that has no credentials of its client rejects `EXTERNAL`, whether the client sends
    /// a user ID or not.
    #[test]
    #[timeout(15000)]
    fn missing_external_data_without_credentials() {
        for data in [String::new(), hex::encode(sasl_auth_id().unwrap())] {
            let (mut client, server) = create_async_socket_pair();
            // The server rejects all of these attempts, and then gives up on the client.
            let attempts = format!("AUTH EXTERNAL\r\nDATA {data}\r\n").repeat(6);
            crate::utils::block_on(client.write_all(format!("\0{attempts}").as_bytes())).unwrap();

            let server =
                Server::new(server.into(), Guid::generate().into(), None, None, None).unwrap();
            let error = crate::utils::block_on(server.perform()).unwrap_err();

            let too_many = "D-Bus handshake failed: Client rejected too many times";
            assert_eq!(error.to_string(), too_many);
        }
    }

    #[test]
    #[timeout(15000)]
    fn anonymous_handshake() {
        let (mut p0, p1) = create_async_socket_pair();
        let server = Server::new(
            p1.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            Some(AuthMechanism::Anonymous),
            None,
        )
        .unwrap();

        crate::utils::block_on(p0.write_all(b"\0AUTH ANONYMOUS abcd\r\nBEGIN\r\n")).unwrap();
        crate::utils::block_on(server.perform()).unwrap();
    }

    #[test]
    #[timeout(15000)]
    fn separate_anonymous_data() {
        let (mut p0, p1) = create_async_socket_pair();
        let server = Server::new(
            p1.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            Some(AuthMechanism::Anonymous),
            None,
        )
        .unwrap();

        crate::utils::block_on(p0.write_all(b"\0AUTH ANONYMOUS\r\nDATA abcd\r\nBEGIN\r\n"))
            .unwrap();
        crate::utils::block_on(server.perform()).unwrap();
    }

    /// A line feed that no carriage return precedes is an invalid line ending wherever the next
    /// command begins: as the first byte of a client, or right after a line of its commands.
    #[test]
    #[timeout(15000)]
    fn line_feed_without_carriage_return() {
        let invalid_line_ending = "D-Bus handshake failed: Invalid line ending in handshake";
        for commands in [&b"\n"[..], &b"\0AUTH EXTERNAL\r\n\nBEGIN\r\n"[..]] {
            let error = server_greeted_with(commands).unwrap_err();

            assert_eq!(error.to_string(), invalid_line_ending, "{commands:?}");
        }
    }

    /// The client fails its handshake the same way when the first byte of the server's answer is a
    /// line feed that no carriage return precedes.
    #[test]
    #[timeout(15000)]
    fn line_feed_without_carriage_return_from_the_server() {
        let (client, mut server) = create_async_socket_pair();
        crate::utils::block_on(server.write_all(b"\n")).unwrap();

        let client = Client::new(client.into(), None, None, false, None);
        let error = crate::utils::block_on(client.perform()).unwrap_err();

        let invalid_line_ending = "D-Bus handshake failed: Invalid line ending in handshake";
        assert_eq!(error.to_string(), invalid_line_ending);
    }

    /// A line that is too long fails the handshake of a server, and that of a client.
    #[test]
    fn a_line_that_does_not_end() {
        let line = [b"\0AUTH EXTERNAL ", &[b'3'; 20 * 1024][..]].concat();
        let too_long = "D-Bus handshake failed: Line too long in handshake";

        let error = server_reading(line.clone(), None).unwrap_err();
        assert_eq!(error.to_string(), too_long);

        let client = Client::new(socket_in_memory(line), None, None, false, None);
        let error = crate::utils::block_on(client.perform()).unwrap_err();
        assert_eq!(error.to_string(), too_long);
    }

    /// A line can be 16 KiB long. A longer one fails the handshake, even if the end of the line
    /// comes in along with what makes the line too long.
    #[test]
    fn the_longest_line() {
        let handshake = |len: usize| {
            let mut commands = b"\0AUTH ANONYMOUS ".to_vec();
            commands.resize(len - 2, b'3');
            commands.extend(b"\r\nBEGIN\r\n");

            server_reading(commands, Some(AuthMechanism::Anonymous))
        };
        let too_long = "D-Bus handshake failed: Line too long in handshake";

        handshake(16 * 1024).unwrap();
        // The server reads 1024 bytes at once. The end of the line is the first byte of the last
        // read, and then the last one.
        for len in [16 * 1024 + 1, 17 * 1024] {
            let error = handshake(len).unwrap_err().to_string();
            assert_eq!(error, too_long, "{len}");
        }
    }

    /// File descriptors that come along with a line before the last one fail the handshake.
    #[test]
    #[timeout(15000)]
    fn descriptors_before_the_end_of_the_handshake() {
        let error = server_greeted_with_fd(b"\0AUTH EXTERNAL\r\n").unwrap_err();

        let unexpected = "D-Bus handshake failed: Unexpected file descriptors in handshake";
        assert_eq!(error.to_string(), unexpected);
    }

    /// File descriptors that come along with the last line are kept for the first message.
    #[test]
    #[timeout(15000)]
    fn descriptors_along_with_the_end_of_the_handshake() {
        let commands = b"\0AUTH EXTERNAL\r\nDATA\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\nmessage";
        let server = server_greeted_with_fd(commands).unwrap();

        assert_eq!(server.already_received_bytes, b"message");
        assert_eq!(server.already_received_fds.len(), 1);
    }

    /// A client that the server rejected can try again. The handshake fails once the server
    /// rejected the client too many times.
    #[test]
    #[timeout(15000)]
    fn rejected_too_many_times() {
        let commands = |rejected| {
            format!(
                "\0{}AUTH EXTERNAL\r\nDATA\r\nBEGIN\r\n",
                "AUTH ANONYMOUS\r\n".repeat(rejected),
            )
        };

        server_greeted_with(commands(5).as_bytes()).unwrap();

        let error = server_greeted_with(commands(6).as_bytes()).unwrap_err();
        let too_many = "D-Bus handshake failed: Client rejected too many times";
        assert_eq!(error.to_string(), too_many);
    }

    /// The handshake of a server whose client has already sent `commands`.
    fn server_greeted_with(commands: &[u8]) -> Result<Authenticated> {
        let (mut client, server) = create_async_socket_pair();
        crate::utils::block_on(client.write_all(commands)).unwrap();

        let server = Server::new(
            server.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            None,
            None,
        )
        .unwrap();

        crate::utils::block_on(server.perform())
    }

    /// The handshake of a server whose client has already sent `commands` along with a file
    /// descriptor.
    fn server_greeted_with_fd(commands: &[u8]) -> Result<Authenticated> {
        let (client, server) = create_async_socket_pair();
        let (_, mut client) = client.split().take();
        let stdout = io::stdout();
        let sent = crate::utils::block_on(client.sendmsg(commands, &[stdout.as_fd()])).unwrap();
        assert_eq!(sent, commands.len());

        let server = Server::new(
            server.into(),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            None,
            None,
        )
        .unwrap();

        crate::utils::block_on(server.perform())
    }

    /// The handshake of a server over a socket in memory that `commands` come in on.
    fn server_reading(
        commands: Vec<u8>,
        mechanism: Option<AuthMechanism>,
    ) -> Result<Authenticated> {
        let server = Server::new(
            socket_in_memory(commands),
            Guid::generate().into(),
            Some(geteuid().as_raw()),
            mechanism,
            None,
        )
        .unwrap();

        crate::utils::block_on(server.perform())
    }

    /// A socket in memory. `bytes` are all that comes in on it. What goes out is lost.
    ///
    /// It holds any number of bytes. By default, a unix socket on macOS only holds 8 KiB. A test
    /// that writes more to it before anything reads from it never ends.
    fn socket_in_memory(bytes: Vec<u8>) -> BoxedSplit {
        Split::new(Box::new(Cursor::new(bytes)), Box::new(io::sink()))
    }

    #[async_trait]
    impl ReadHalf for Cursor<Vec<u8>> {
        async fn recvmsg(&mut self, buffer: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
            Ok((io::Read::read(self, buffer)?, vec![]))
        }
    }

    #[async_trait]
    impl WriteHalf for io::Sink {
        async fn sendmsg(&mut self, buffer: &[u8], _: &[BorrowedFd<'_>]) -> io::Result<usize> {
            Ok(buffer.len())
        }

        async fn close(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
