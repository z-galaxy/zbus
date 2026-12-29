//! The handshake that opens a connection, before any message: the D-Bus authentication protocol.
//!
//! The protocol is a profile of [SASL]. Each command is one line, which [`Command`] parses and
//! writes. The client authenticates with `AUTH`, which names a mechanism ([`AuthMechanism`]) and
//! holds the client's initial response. The server answers with `OK` and its GUID, or with
//! `REJECTED` and the mechanisms that it supports, which the client can try next. Once
//! authenticated, the client can ask to pass file descriptors with `NEGOTIATE_UNIX_FD`, which the
//! server accepts with `AGREE_UNIX_FD`. The client ends the handshake with `BEGIN`, and messages
//! follow on the same socket.
//!
//! Before its first command, the client sends a 0 byte, which is not part of any command. On some
//! platforms, the server gets the credentials of the client from it.
//!
//! A zbus connection does the handshake by itself. A program that does its own I/O, such as a bus,
//! does it with these commands.
//!
//! [SASL]: https://dbus.freedesktop.org/doc/dbus-specification.html#auth-protocol

mod auth_mechanism;
#[cfg(feature = "comms")]
mod client;
mod command;
#[cfg(feature = "comms")]
mod common;
#[cfg(feature = "p2p")]
mod server;

#[cfg(feature = "comms")]
use async_trait::async_trait;
#[cfg(feature = "comms")]
use std::fmt::Debug;

#[cfg(all(unix, feature = "comms"))]
use crate::process::geteuid;
#[cfg(all(windows, feature = "comms"))]
use crate::win32;
#[cfg(feature = "comms")]
use crate::{Error, OwnedGuid, Result, fdo::ConnectionCredentials, names::OwnedUniqueName};

#[cfg(feature = "comms")]
use super::socket::{BoxedSplit, ReadHalf, WriteHalf};

pub use auth_mechanism::AuthMechanism;
#[cfg(feature = "comms")]
use client::Client;
pub use command::Command;
#[cfg(feature = "comms")]
use common::Common;
#[cfg(feature = "p2p")]
use server::Server;

/// The result of a finalized handshake
///
/// The result of a finalized [`ClientHandshake`] or [`ServerHandshake`].
///
/// [`ClientHandshake`]: struct.ClientHandshake.html
/// [`ServerHandshake`]: struct.ServerHandshake.html
#[cfg(feature = "comms")]
#[derive(Debug)]
pub(crate) struct Authenticated {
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
    /// The credentials of the peer, if the handshake looked them up.
    pub(crate) peer_credentials: Option<ConnectionCredentials>,
}

#[cfg(feature = "comms")]
impl Authenticated {
    /// Create a client-side `Authenticated` for the given `socket`.
    pub(crate) async fn client(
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
    /// The function takes `client_uid` on Unix and WASI only. On Windows, it takes `client_sid`
    /// instead.
    #[cfg(feature = "p2p")]
    pub(crate) async fn server(
        socket: BoxedSplit,
        guid: OwnedGuid,
        #[cfg(any(unix, target_os = "wasi"))] client_uid: Option<u32>,
        #[cfg(windows)] client_sid: Option<String>,
        auth_mechanism: Option<AuthMechanism>,
        unique_name: Option<OwnedUniqueName>,
    ) -> Result<Self> {
        Server::new(
            socket,
            guid,
            #[cfg(any(unix, target_os = "wasi"))]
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

#[cfg(feature = "comms")]
#[async_trait]
pub(crate) trait Handshake {
    /// Perform the handshake.
    ///
    /// On a successful handshake, you get an `Authenticated`. If you need to send a Bus Hello,
    /// this remains to be done.
    async fn perform(mut self) -> Result<Authenticated>;
}

#[cfg(feature = "comms")]
fn sasl_auth_id() -> Result<String> {
    #[cfg(unix)]
    {
        Ok(geteuid().to_string())
    }

    #[cfg(windows)]
    {
        Ok(win32::ProcessToken::open(None)?.sid()?)
    }

    // A WASI program has no user of its own: the one it authenticates as is the one the other end
    // of the socket knows its host by, which only whoever builds the connection can say.
    #[cfg(target_os = "wasi")]
    {
        Err(Error::Handshake(
            "WASI has no user ID to authenticate with `EXTERNAL` as: set one with \
             `Builder::user_id`"
                .to_owned(),
        ))
    }
}

// Most of the handshakes run over a real socket pair.
#[cfg(all(test, unix, feature = "p2p"))]
mod tests {
    use std::{
        io::{self, Cursor, IoSlice, Write},
        net::Shutdown,
        os::{
            fd::{AsFd, BorrowedFd},
            unix::net::UnixStream,
        },
    };

    use futures_lite::future::block_on;
    use futures_util::future::join;
    use ntest::timeout;
    use test_log::test;

    use super::*;
    use crate::{
        Fd, Guid, Message,
        connection::socket::{BoxedSplit, RecvmsgResult, Split},
        runtime::{
            Runtime,
            io::{
                UnixOps, registered,
                tests::{DropsOne, assert_fds_dropped},
            },
            test_runtime::under_every_runtime,
        },
    };

    #[test]
    #[timeout(15000)]
    fn handshake() {
        under_every_runtime(|runtime| async move {
            let (p0, p1) = socket_pair(&runtime);

            let guid = OwnedGuid::from(Guid::generate());
            let client = Client::new(p0, None, Some(guid.clone()), false, None);
            let server = Server::new(p1, guid, Some(geteuid()), None, None).unwrap();

            let (client, server) =
                join(async move { client.perform().await.unwrap() }, async move {
                    server.perform().await.unwrap()
                })
                .await;

            assert_eq!(client.server_guid, server.server_guid);
            assert_eq!(client.cap_unix_fd, server.cap_unix_fd);
        });
    }

    #[test]
    #[timeout(15000)]
    fn holding_sockets() {
        under_every_runtime(|runtime| async move {
            let (p0, p1) = socket_pair(&runtime);
            let (p0, p1) = (holding(p0), holding(p1));

            let guid = OwnedGuid::from(Guid::generate());
            let client = Client::new(p0, None, Some(guid.clone()), false, None);
            let server = Server::new(p1, guid, Some(geteuid()), None, None).unwrap();

            // Neither side would see the other's commands if they stayed held.
            let (mut client, mut server) =
                join(async move { client.perform().await.unwrap() }, async move {
                    server.perform().await.unwrap()
                })
                .await;

            // Nor a message sent once the handshake is done.
            let sent = Message::method_call("/", "Ping")
                .interface("org.freedesktop.DBus.Peer")
                .build(&())
                .unwrap();
            client.socket_write.send_message(&sent).await.unwrap();
            let received = server
                .socket_read
                .as_mut()
                .unwrap()
                .receive_message(
                    0,
                    &mut server.already_received_bytes,
                    &mut server.already_received_fds,
                )
                .await
                .unwrap();

            assert_eq!(received.to_string(), sent.to_string());
        });
    }

    #[test]
    #[timeout(15000)]
    fn pipelined_handshake() {
        let commands = format!(
            "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
            hex::encode(sasl_auth_id().unwrap()),
        );

        under_every_runtime(|runtime| {
            let commands = commands.clone();

            async move {
                let server = server_greeted_with(&runtime, commands.as_bytes(), None);

                assert!(server.await.unwrap().cap_unix_fd);
            }
        });
    }

    #[test]
    #[timeout(15000)]
    fn pipelining_client() {
        under_every_runtime(|runtime| async move {
            let (client, server) = UnixStream::pair().unwrap();
            let guid = OwnedGuid::from(Guid::generate());

            // A server that only answers once it has read the whole of the client's side of the
            // handshake, which a client waiting for an answer to `AUTH` would never send.
            let server = std::thread::spawn({
                let guid = guid.clone();

                move || {
                    let mut received = vec![];
                    while !received.ends_with(b"BEGIN\r\n") {
                        let mut buffer = [0; 1024];
                        let read = std::io::Read::read(&mut &server, &mut buffer).unwrap();
                        assert_ne!(read, 0, "the client hung up halfway through the handshake");
                        received.extend_from_slice(&buffer[..read]);
                    }
                    (&server)
                        .write_all(format!("OK {guid}\r\nAGREE_UNIX_FD\r\n").as_bytes())
                        .unwrap();

                    (received, server)
                }
            });

            let client = Client::new(
                registered(&runtime, client, UnixOps).unwrap().into(),
                None,
                Some(guid),
                false,
                None,
            );
            let authenticated = client.perform().await.unwrap();
            let (received, _server) = server.join().unwrap();

            let expected = format!(
                "\0AUTH EXTERNAL {}\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n",
                hex::encode(sasl_auth_id().unwrap()),
            );
            assert_eq!(received, expected.as_bytes());
            assert!(authenticated.cap_unix_fd);
        });
    }

    /// A message that the server sends along with the end of its side of the handshake, and whose
    /// file descriptors the kernel drops some of, fails as any other such message does: the read
    /// of the handshake notes that the kernel cut it off.
    #[test]
    #[timeout(15000)]
    fn a_message_whose_descriptors_the_kernel_dropped_fails_after_the_handshake() {
        under_every_runtime(|runtime| async move {
            let (client, server) = UnixStream::pair().unwrap();
            let guid = OwnedGuid::from(Guid::generate());
            let (pipe, _) = io::pipe().unwrap();
            let msg = Message::method_call("/", "Test")
                .build(&(Fd::from(pipe.as_fd()), Fd::from(pipe.as_fd())))
                .unwrap();

            // A server that sends the message, and its descriptors, along with its answer, once it
            // has read the whole of the client's side of the handshake.
            let server = std::thread::spawn({
                let guid = guid.clone();

                move || {
                    let mut received = vec![];
                    while !received.ends_with(b"BEGIN\r\n") {
                        let mut buffer = [0; 1024];
                        let read = std::io::Read::read(&mut &server, &mut buffer).unwrap();
                        assert_ne!(read, 0, "the client hung up halfway through the handshake");
                        received.extend_from_slice(&buffer[..read]);
                    }
                    let answer = format!("OK {guid}\r\nAGREE_UNIX_FD\r\n");
                    let bytes = [
                        IoSlice::new(answer.as_bytes()),
                        IoSlice::new(&msg.data()[..]),
                    ];
                    let fds: Vec<_> = msg.data().fds().iter().map(|fd| fd.as_fd()).collect();
                    let sent = zocket::Socket::new(&server)
                        .send(&zocket::Message::vectored(&bytes).with_fds(&fds))
                        .unwrap();
                    assert_eq!(sent, answer.len() + msg.data().len());

                    server
                }
            });

            let client = Client::new(
                registered(&runtime, client, DropsOne::default())
                    .unwrap()
                    .into(),
                None,
                Some(guid),
                false,
                None,
            );
            let mut authenticated = client.perform().await.unwrap();
            let _server = server.join().unwrap();

            let error = authenticated
                .socket_read
                .as_mut()
                .unwrap()
                .receive_message(
                    0,
                    &mut authenticated.already_received_bytes,
                    &mut authenticated.already_received_fds,
                )
                .await
                .unwrap_err();
            assert_fds_dropped(&error);
        });
    }

    #[test]
    #[timeout(15000)]
    fn separate_external_data() {
        let commands = format!(
            "\0AUTH EXTERNAL\r\nDATA {}\r\nBEGIN\r\n",
            hex::encode(sasl_auth_id().unwrap()),
        );

        under_every_runtime(|runtime| {
            let commands = commands.clone();

            async move {
                server_greeted_with(&runtime, commands.as_bytes(), None)
                    .await
                    .unwrap();
            }
        });
    }

    #[test]
    #[timeout(15000)]
    fn missing_external_data() {
        under_every_runtime(|runtime| async move {
            server_greeted_with(&runtime, b"\0AUTH EXTERNAL\r\nDATA\r\nBEGIN\r\n", None)
                .await
                .unwrap();
        });
    }

    /// A server that has no credentials of its client rejects `EXTERNAL`, whether the client sends
    /// a user ID or not.
    #[test]
    #[timeout(15000)]
    fn missing_external_data_without_credentials() {
        under_every_runtime(|runtime| async move {
            for data in [String::new(), hex::encode(sasl_auth_id().unwrap())] {
                let (client, server) = UnixStream::pair().unwrap();
                let commands = format!("\0AUTH EXTERNAL\r\nDATA {data}\r\n");
                (&client).write_all(commands.as_bytes()).unwrap();
                client.shutdown(Shutdown::Write).unwrap();
                let server = Server::new(
                    registered(&runtime, server, UnixOps).unwrap().into(),
                    Guid::generate().into(),
                    None,
                    None,
                    None,
                )
                .unwrap();

                // The client doesn't try again.
                server.perform().await.unwrap_err();

                let answers = io::read_to_string(&client).unwrap();
                assert_eq!(answers, "DATA\r\nREJECTED EXTERNAL\r\n");
            }
        });
    }

    #[test]
    #[timeout(15000)]
    fn anonymous_handshake() {
        under_every_runtime(|runtime| async move {
            server_greeted_with(
                &runtime,
                b"\0AUTH ANONYMOUS abcd\r\nBEGIN\r\n",
                Some(AuthMechanism::Anonymous),
            )
            .await
            .unwrap();
        });
    }

    #[test]
    #[timeout(15000)]
    fn separate_anonymous_data() {
        under_every_runtime(|runtime| async move {
            server_greeted_with(
                &runtime,
                b"\0AUTH ANONYMOUS\r\nDATA abcd\r\nBEGIN\r\n",
                Some(AuthMechanism::Anonymous),
            )
            .await
            .unwrap();
        });
    }

    /// A line feed that no carriage return precedes is an invalid line ending wherever the next
    /// command begins: as the first byte of a client, or right after a line of its commands.
    #[test]
    #[timeout(15000)]
    fn line_feed_without_carriage_return() {
        under_every_runtime(|runtime| async move {
            let invalid_line_ending = Error::Handshake("Invalid line ending in handshake".into());
            for commands in [&b"\n"[..], &b"\0AUTH EXTERNAL\r\n\nBEGIN\r\n"[..]] {
                let error = server_greeted_with(&runtime, commands, None)
                    .await
                    .unwrap_err();

                assert_eq!(error, invalid_line_ending, "{commands:?}");
            }
        });
    }

    /// The client fails its handshake the same way when the first byte of the server's answer is a
    /// line feed that no carriage return precedes.
    #[test]
    #[timeout(15000)]
    fn line_feed_without_carriage_return_from_the_server() {
        under_every_runtime(|runtime| async move {
            let (client, server) = UnixStream::pair().unwrap();
            (&server).write_all(b"\n").unwrap();

            let client = Client::new(
                registered(&runtime, client, UnixOps).unwrap().into(),
                None,
                None,
                false,
                None,
            );

            let invalid_line_ending = Error::Handshake("Invalid line ending in handshake".into());
            let error = client.perform().await.unwrap_err();

            assert_eq!(error, invalid_line_ending);
        });
    }

    /// A line that is too long fails the handshake of a server, and that of a client.
    #[test]
    fn a_line_that_does_not_end() {
        let line = [b"\0AUTH EXTERNAL ", &[b'3'; 20 * 1024][..]].concat();
        let too_long = "D-Bus handshake failed: Line too long in handshake";

        let error = server_reading(line.clone(), None).unwrap_err();
        assert_eq!(error.to_string(), too_long);

        let client = Client::new(socket_in_memory(line), None, None, false, None);
        let error = block_on(client.perform()).unwrap_err();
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
        under_every_runtime(|runtime| async move {
            let (client, server) = UnixStream::pair().unwrap();
            let (pipe, _) = io::pipe().unwrap();
            zocket::Socket::new(&client)
                .send(&zocket::Message::new(b"\0AUTH EXTERNAL\r\n").with_fds(&[pipe.as_fd()]))
                .unwrap();
            let server = Server::new(
                registered(&runtime, server, UnixOps).unwrap().into(),
                Guid::generate().into(),
                Some(geteuid()),
                None,
                None,
            )
            .unwrap();

            let error = server.perform().await.unwrap_err().to_string();

            let unexpected = "D-Bus handshake failed: Unexpected file descriptors in handshake";
            assert_eq!(error, unexpected);
        });
    }

    /// A client can send its first message along with the last line of its handshake. The
    /// connection then receives the message with its file descriptors.
    #[test]
    #[timeout(15000)]
    fn descriptors_along_with_the_end_of_the_handshake() {
        let (pipe, _) = io::pipe().unwrap();
        let msg = Message::method_call("/", "Test")
            .build(&Fd::from(pipe.as_fd()))
            .unwrap();
        let commands = b"\0AUTH EXTERNAL\r\nDATA\r\nNEGOTIATE_UNIX_FD\r\nBEGIN\r\n";

        under_every_runtime(|runtime| {
            let msg = msg.clone();

            async move {
                let (client, server) = UnixStream::pair().unwrap();
                let bytes = [IoSlice::new(commands), IoSlice::new(&msg.data()[..])];
                let fds: Vec<_> = msg.data().fds().iter().map(|fd| fd.as_fd()).collect();
                zocket::Socket::new(&client)
                    .send(&zocket::Message::vectored(&bytes).with_fds(&fds))
                    .unwrap();
                let server = Server::new(
                    registered(&runtime, server, UnixOps).unwrap().into(),
                    Guid::generate().into(),
                    Some(geteuid()),
                    None,
                    None,
                )
                .unwrap();

                let mut server = server.perform().await.unwrap();
                let received = server
                    .socket_read
                    .as_mut()
                    .unwrap()
                    .receive_message(
                        0,
                        &mut server.already_received_bytes,
                        &mut server.already_received_fds,
                    )
                    .await
                    .unwrap();

                assert_eq!(&received.data()[..], &msg.data()[..]);
                assert_eq!(received.data().fds().len(), 1);
            }
        });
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

        under_every_runtime(|runtime| async move {
            server_greeted_with(&runtime, commands(5).as_bytes(), None)
                .await
                .unwrap();

            let error = server_greeted_with(&runtime, commands(6).as_bytes(), None)
                .await
                .unwrap_err();
            let too_many = "D-Bus handshake failed: Client rejected too many times";
            assert_eq!(error.to_string(), too_many);
        });
    }

    /// A server handshake over a socket a client has already sent `commands` down.
    ///
    /// Everything the client has to say is in the socket before the server reads a byte, which is
    /// what a client that pipelines its commands does.
    fn server_greeted_with(
        runtime: &Runtime,
        commands: &[u8],
        mechanism: Option<AuthMechanism>,
    ) -> impl Future<Output = Result<Authenticated>> {
        let (client, server) = UnixStream::pair().unwrap();
        (&client).write_all(commands).unwrap();

        let server = Server::new(
            registered(runtime, server, UnixOps).unwrap().into(),
            Guid::generate().into(),
            Some(geteuid()),
            mechanism,
            None,
        )
        .unwrap();

        async move {
            let authenticated = server.perform().await;
            drop(client);

            authenticated
        }
    }

    /// A server handshake over a socket in memory that `commands` come in on.
    fn server_reading(
        commands: Vec<u8>,
        mechanism: Option<AuthMechanism>,
    ) -> Result<Authenticated> {
        let server = Server::new(
            socket_in_memory(commands),
            Guid::generate().into(),
            Some(geteuid()),
            mechanism,
            None,
        )
        .unwrap();

        block_on(server.perform())
    }

    /// A socket in memory. `bytes` are all that comes in on it. What goes out is lost.
    ///
    /// It holds any number of bytes. By default, a unix socket on macOS only holds 8 KiB. A test
    /// that writes more to it before anything reads from it never ends.
    fn socket_in_memory(bytes: Vec<u8>) -> BoxedSplit {
        Split::new(Box::new(Cursor::new(bytes)), Box::new(io::sink()))
    }

    /// Both ends of a socket pair, each registered on `runtime`.
    fn socket_pair(runtime: &Runtime) -> (BoxedSplit, BoxedSplit) {
        let (p0, p1) = UnixStream::pair().unwrap();

        (
            registered(runtime, p0, UnixOps).unwrap().into(),
            registered(runtime, p1, UnixOps).unwrap().into(),
        )
    }

    /// `socket`, with a write half that holds on to what it is given until it is flushed.
    fn holding(socket: BoxedSplit) -> BoxedSplit {
        let (read, write) = socket.take();

        Split::new(
            read,
            Box::new(Holding {
                half: write,
                held: vec![],
            }),
        )
    }

    /// A write half that only sends what it is given once it is flushed.
    #[derive(Debug)]
    struct Holding {
        half: Box<dyn WriteHalf>,
        held: Vec<u8>,
    }

    #[async_trait]
    impl WriteHalf for Holding {
        async fn sendmsg(&mut self, buffer: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
            assert!(
                fds.is_empty(),
                "no file descriptors are sent in these tests"
            );
            self.held.extend_from_slice(buffer);

            Ok(buffer.len())
        }

        async fn flush(&mut self) -> io::Result<()> {
            let mut held = &self.held[..];
            while !held.is_empty() {
                let written = self.half.sendmsg(held, &[]).await?;
                held = &held[written..];
            }
            self.held.clear();

            self.half.flush().await
        }

        async fn close(&mut self) -> io::Result<()> {
            self.half.close().await
        }
    }

    #[async_trait]
    impl ReadHalf for Cursor<Vec<u8>> {
        async fn recvmsg(&mut self, buffer: &mut [u8]) -> RecvmsgResult {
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
