use std::{
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
};

use crate::wire::{Endian, NATIVE_ENDIAN};
#[cfg(feature = "proxy")]
use futures_util::StreamExt;
use futures_util::TryStreamExt;
use ntest::timeout;
use test_log::test;
use zruntime::sync::Event;

#[cfg(unix)]
use super::test_utils::over_a_half_of_your_own;
use super::{Builder, Connection, socket};
#[cfg(feature = "proxy")]
use crate::Proxy;
#[cfg(all(unix, feature = "tokio", feature = "default-rt"))]
use crate::runtime::Runtime;
#[cfg(unix)]
use crate::runtime::test_runtime::under_every_runtime;
use crate::{Guid, Message, MessageStream, Result, conn::AuthMechanism};

// Same numbered client and server are already paired up.
async fn test_p2p(
    server1: Connection,
    client1: Connection,
    server2: Connection,
    client2: Connection,
) -> Result<()> {
    let forward1 = {
        let stream = MessageStream::from(server1.clone());
        let sink = client2.clone();

        stream.try_for_each(move |msg| {
            let sink = sink.clone();
            async move { sink.send(&msg).await }
        })
    };
    let forward2 = {
        let stream = MessageStream::from(client2.clone());
        let sink = server1.clone();

        stream.try_for_each(move |msg| {
            let sink = sink.clone();
            async move { sink.send(&msg).await }
        })
    };
    let _forward_task = client1.runtime().spawn("forward_task", async move {
        let _ = futures_util::try_join!(forward1, forward2);
    });

    let server_ready = Event::new();
    let server_ready_listener = server_ready.listen();
    let client_done = Event::new();
    let client_done_listener = client_done.listen();

    let server_future = async move {
        let mut stream = MessageStream::from(&server2);
        server_ready.notify(1);
        let method = loop {
            let m = stream.try_next().await?.unwrap();
            if m.to_string() == "Method call Test" {
                assert_eq!(m.body().deserialize::<u64>().unwrap(), 64);
                break m;
            }
        };

        // Send another message first to check the queueing function on client side.
        server2
            .emit_signal(None::<()>, "/", "org.zbus.p2p", "ASignalForYou", &())
            .await?;
        server2.reply(&method.header(), &("yay")).await?;
        client_done_listener.await;

        Ok(())
    };

    let client_future = async move {
        let mut stream = MessageStream::from(&client1);
        server_ready_listener.await;
        // We want to set non-native endian to ensure that:
        // 1. the message is actually encoded with the specified endian.
        // 2. the server side is able to decode it and replies in the same encoding.
        let endian = match NATIVE_ENDIAN {
            Endian::Little => Endian::Big,
            Endian::Big => Endian::Little,
        };
        let method = Message::method_call("/", "Test")
            .interface("org.zbus.p2p")
            .endian(endian)
            .build(&64u64)?;
        client1.send(&method).await?;
        // Check we didn't miss the signal that was sent during the call.
        let m = stream.try_next().await?.unwrap();
        client_done.notify(1);
        assert_eq!(m.to_string(), "Signal ASignalForYou");
        let reply = stream.try_next().await?.unwrap();
        assert_eq!(reply.to_string(), "Method return");
        // Check if the reply was in the non-native endian.
        assert_eq!(Endian::from(reply.primary_header().endian_sig()), endian);
        reply.body().deserialize::<String>()
    };

    let (val, _) = futures_util::try_join!(client_future, server_future,)?;
    assert_eq!(val, "yay");

    Ok(())
}

#[test]
#[timeout(15000)]
fn tcp_p2p() {
    crate::utils::block_on(test_tcp_p2p()).unwrap();
}

async fn test_tcp_p2p() -> Result<()> {
    let (server1, client1) = tcp_p2p_pipe().await?;
    let (server2, client2) = tcp_p2p_pipe().await?;

    test_p2p(server1, client1, server2, client2).await
}

async fn tcp_p2p_pipe() -> Result<(Connection, Connection)> {
    let guid = Guid::generate();

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let p1 = std::net::TcpStream::connect(addr).unwrap();
    let p0 = listener.incoming().next().unwrap().unwrap();

    futures_util::try_join!(
        Builder::tcp_stream(p0)
            .server(guid)
            .p2p()
            .auth_mechanism(AuthMechanism::Anonymous)
            .build(),
        Builder::tcp_stream(p1).p2p().build(),
    )
}

// An invalid message ends a connection, and closes its socket. A program that then closes the
// connection too gets no error, even if the peer is gone by then.
#[test]
#[timeout(15000)]
fn close_after_an_invalid_message() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (stream, _) = listener.accept().unwrap();
    peer.write_all(b"\0AUTH ANONYMOUS 7a627573\r\nBEGIN\r\n")
        .unwrap();
    peer.write_all(&[0; 16]).unwrap();

    crate::utils::block_on(async {
        let conn = Builder::tcp_stream(stream)
            .server(Guid::generate())
            .p2p()
            .auth_mechanism(AuthMechanism::Anonymous)
            .build()
            .await
            .unwrap();
        conn.closed().await;
        peer.read_to_end(&mut vec![]).unwrap();
        peer.shutdown(Shutdown::Both).unwrap();

        conn.close().await.unwrap();
    });
}

// The server side of a connection keeps the credentials of the client that its handshake
// looked up, and gives them while a send holds the socket up.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn server_keeps_the_credentials_of_its_handshake() {
    crate::utils::block_on(async {
        // The client comes first.
        let (_client, server) = unix_p2p_pipe().await.unwrap();

        let _sending = server.inner.socket_write.lock().await;
        let credentials = server.peer_creds().await.unwrap();
        assert_eq!(credentials.unix_user_id(), Some(crate::process::geteuid()));
    });
}

#[cfg(unix)]
#[test]
#[timeout(15000)]
fn unix_p2p() {
    crate::utils::block_on(test_unix_p2p()).unwrap();
}

#[cfg(unix)]
async fn test_unix_p2p() -> Result<()> {
    let (server1, client1) = unix_p2p_pipe().await?;
    let (server2, client2) = unix_p2p_pipe().await?;

    test_p2p(server1, client1, server2, client2).await
}

#[cfg(unix)]
async fn unix_p2p_pipe() -> Result<(Connection, Connection)> {
    use std::os::unix::net::UnixStream;

    let guid = Guid::generate();

    let (p0, p1) = UnixStream::pair().unwrap();

    futures_util::try_join!(
        Builder::unix_stream(p1).p2p().build(),
        Builder::unix_stream(p0).server(guid).p2p().build(),
    )
}

// The D-Bus specification requires messages of unknown types to be ignored. Such a message reaches
// no stream. The connection goes on with the messages after it.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn a_message_of_an_unknown_type_leaves_the_connection_open() {
    use std::io::Write;

    under_every_runtime(|runtime| async move {
        let (conn, mut peer, _) = over_a_half_of_your_own(&runtime, None, None).await;
        let mut stream = MessageStream::from(&conn);
        let signal = Message::signal("/", "org.zbus.p2p", "Test")
            .build(&())
            .unwrap();
        let mut unknown = signal.data().to_vec();
        unknown[1] = 5;

        peer.write_all(&unknown).unwrap();
        peer.write_all(signal.data()).unwrap();

        let msg = stream.try_next().await.unwrap().unwrap();
        assert_eq!(msg.data().bytes(), signal.data().bytes());
        assert!(!conn.is_closed(), "the connection is closed");
    });
}

// A peer can send a `NameOwnerChanged` signal with any arguments. We ignore one with the wrong
// arguments. A proxy then still waits for the reply with the owner of its destination, and
// `receive_owner_changed` for the next signal.
#[cfg(feature = "proxy")]
#[test]
#[timeout(15000)]
fn name_owner_changed_with_wrong_arguments_is_ignored() {
    use futures_lite::FutureExt;

    const BUS: &str = "org.freedesktop.DBus";
    const NAME: &str = "org.zbus.p2p";
    const OWNER: &str = ":1.1";

    let name_owner_changed =
        || Message::signal("/org/freedesktop/DBus", BUS, "NameOwnerChanged").sender(BUS);

    crate::utils::block_on(async {
        let (client, peer) = create_channel_pair().await;
        let proxy = Proxy::new(&client, NAME, "/", NAME).await?;
        let mut calls = MessageStream::from(&peer);

        let watch = async {
            let mut signals = proxy.receive_signal("Test").await?;
            for sender in [":1.2", OWNER] {
                let signal = Message::signal("/", NAME, "Test").sender(sender);
                peer.send(&signal.build(&())?).await?;
            }
            let signal = signals.next().await.unwrap();
            assert_eq!(signal.header().sender().unwrap(), OWNER);

            let mut owners = proxy.receive_owner_changed().await?;
            peer.send(&name_owner_changed().build(&NAME)?).await?;
            let changed = name_owner_changed().build(&(NAME, "", ":1.3"))?;
            peer.send(&changed).await?;
            assert_eq!(owners.next().await.unwrap().unwrap(), ":1.3");

            Result::Ok(())
        };
        let answer_calls = async {
            // The proxy only calls `GetNameOwner`.
            while let Some(call) = calls.try_next().await? {
                peer.send(&name_owner_changed().build(&NAME)?).await?;
                peer.reply(&call.header(), &OWNER).await?;
            }

            Ok(())
        };

        watch.or(answer_calls).await
    })
    .unwrap();
}

// A connection built outside every Tokio context lands on zruntime, even where Tokio is
// compiled in, and carries a whole peer-to-peer conversation there. The driver is
// `futures_lite`, which leaves the calling thread free of a Tokio context;
// `crate::utils::block_on` would establish one on this build and so send the builder to the
// Tokio arm instead. The guard on the spawned task is that runtime's own timer, so the task
// and the timer are both under test here.
#[cfg(all(unix, feature = "tokio", feature = "default-rt"))]
#[test]
#[timeout(15000)]
fn unix_p2p_zruntime_backend() {
    use futures_lite::FutureExt;
    use std::time::Duration;

    futures_lite::future::block_on(async {
        let (server1, client1) = unix_p2p_pipe().await.unwrap();
        assert!(matches!(server1.runtime(), Runtime::ZRuntime(_)));
        assert!(matches!(client1.runtime(), Runtime::ZRuntime(_)));

        server1
            .runtime()
            .spawn("a task outside every Tokio context", async {
                assert!(
                    tokio::runtime::Handle::try_current().is_err(),
                    "the task unexpectedly entered a Tokio runtime",
                );
            })
            .or(async {
                client1.runtime().sleep(Duration::from_secs(5)).await;
                panic!("the spawned task did not run");
            })
            .await
            .unwrap();

        let (server2, client2) = unix_p2p_pipe().await.unwrap();

        test_p2p(server1, client1, server2, client2).await.unwrap();
    });
}

#[test]
#[timeout(15000)]
fn channel_pair() {
    crate::utils::block_on(test_channel_pair()).unwrap();
}

async fn test_channel_pair() -> Result<()> {
    let (server1, client1) = create_channel_pair().await;
    let (server2, client2) = create_channel_pair().await;

    test_p2p(server1, client1, server2, client2).await
}

// A `Channel` passes a message on as it is. One of another version of the protocol still ends the
// connection.
#[test]
#[timeout(15000)]
fn another_protocol_version_over_a_channel() {
    crate::utils::block_on(async {
        let (client, server) = create_channel_pair().await;
        let mut stream = MessageStream::from(&server);
        let msg = Message::signal("/", "org.zbus.Test", "Test")
            .build(&())
            .unwrap();
        let mut header = msg.header();
        header.primary_mut().set_protocol_version(2);
        let msg = crate::message::Builder::from(header).build(&()).unwrap();

        client.send(&msg).await.unwrap();

        let error = stream.try_next().await.unwrap_err();
        assert_eq!(error, crate::Error::InvalidField);
        assert!(stream.try_next().await.unwrap().is_none());
    });
}

async fn create_channel_pair() -> (Connection, Connection) {
    let (a, b) = socket::Channel::pair();

    let guid = crate::Guid::generate();
    let conn1 = Builder::authenticated_socket(a, guid.clone())
        .p2p()
        .build()
        .await
        .unwrap();
    let conn2 = Builder::authenticated_socket(b, guid)
        .p2p()
        .build()
        .await
        .unwrap();

    (conn1, conn2)
}

/// The messages of a `send_all` reach the peer in order, each with its own file descriptors,
/// over a unix socket, whose write half sends several at once, and over a channel, whose write
/// half sends them one by one.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn send_all() {
    crate::utils::block_on(async {
        let (server, client) = unix_p2p_pipe().await?;
        assert_sent_all(&client, &server).await?;
        let (server, client) = create_channel_pair().await;
        assert_sent_all(&client, &server).await
    })
    .unwrap();
}

/// Has `sender` send 20 messages at once, every seventh of which, from the fourth on, carries
/// a file descriptor, and checks that `receiver` gets them as they were sent.
#[cfg(unix)]
async fn assert_sent_all(sender: &Connection, receiver: &Connection) -> Result<()> {
    let mut stream = MessageStream::from(receiver);
    let stdout = std::io::stdout();
    let msgs = (0..20u32)
        .map(|i| {
            let builder = Message::signal("/", "org.zbus.p2p", "Batch");
            if i % 7 == 3 {
                builder.build(&(i, crate::Fd::from(&stdout)))
            } else {
                builder.build(&i)
            }
        })
        .collect::<Result<Vec<_>>>()?;

    sender.send_all(&msgs).await?;

    for sent in &msgs {
        let received = stream.try_next().await?.unwrap();
        assert_eq!(
            received.primary_header().serial_num(),
            sent.primary_header().serial_num(),
        );
        assert_eq!(received.data().fds().len(), sent.data().fds().len());
    }

    Ok(())
}

/// A `send_all` over a connection that can't pass file descriptors fails if any of its
/// messages carries some, before it sends anything.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn send_all_of_fds_without_fd_passing() {
    crate::utils::block_on(async {
        let (server, client) = tcp_p2p_pipe().await?;
        let mut stream = MessageStream::from(&server);
        let stdout = std::io::stdout();
        let msgs = [
            Message::signal("/", "org.zbus.p2p", "First").build(&())?,
            Message::signal("/", "org.zbus.p2p", "WithFd").build(&crate::Fd::from(&stdout))?,
        ];

        let error = client.send_all(&msgs).await.unwrap_err();
        assert!(
            matches!(error, crate::Error::Unsupported),
            "the messages failed with `{error}` rather than as unsupported",
        );

        // Nothing went out: the next message is the first one that the peer gets.
        let next = Message::signal("/", "org.zbus.p2p", "Next").build(&())?;
        client.send_all(std::slice::from_ref(&next)).await?;
        let received = stream.try_next().await?.unwrap();
        assert_eq!(
            received.primary_header().serial_num(),
            next.primary_header().serial_num(),
        );

        Result::Ok(())
    })
    .unwrap();
}

/// `send_all` hands its messages to the write half of the socket all at once.
#[test]
#[timeout(15000)]
fn send_all_hands_the_messages_over_at_once() {
    /// A write half that only takes several messages at a time.
    #[derive(Debug)]
    struct AtOnce(socket::channel::Writer);

    #[async_trait::async_trait]
    impl socket::WriteHalf for AtOnce {
        async fn send_message(&mut self, _msg: &Message) -> Result<()> {
            panic!("a message was handed over on its own");
        }

        async fn send_messages(&mut self, msgs: &[Message]) -> Result<()> {
            for msg in msgs {
                self.0.send_message(msg).await?;
            }

            Ok(())
        }

        async fn close(&mut self) -> std::io::Result<()> {
            self.0.close().await
        }
    }

    crate::utils::block_on(async {
        let (a, b) = socket::Channel::pair();
        let (read, write) = socket::Socket::split(a).take();
        let a = socket::Split::new(
            Box::new(read) as Box<dyn socket::ReadHalf>,
            Box::new(AtOnce(write)) as Box<dyn socket::WriteHalf>,
        );
        let guid = Guid::generate();
        let sender = Builder::authenticated_socket(a, guid.clone())
            .p2p()
            .build()
            .await?;
        let receiver = Builder::authenticated_socket(b, guid).p2p().build().await?;
        let mut stream = MessageStream::from(&receiver);
        let msgs = [
            Message::signal("/", "org.zbus.p2p", "First").build(&())?,
            Message::signal("/", "org.zbus.p2p", "Second").build(&())?,
        ];

        sender.send_all(&msgs).await?;

        for sent in &msgs {
            let received = stream.try_next().await?.unwrap();
            assert_eq!(
                received.primary_header().serial_num(),
                sent.primary_header().serial_num(),
            );
        }

        Result::Ok(())
    })
    .unwrap();
}
