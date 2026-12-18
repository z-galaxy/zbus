#[cfg(all(feature = "service", any(feature = "default-rt", feature = "tokio")))]
use super::*;
#[cfg(all(
    feature = "proxy",
    feature = "service",
    any(feature = "default-rt", feature = "tokio")
))]
use crate::fdo::DBusProxy;
use crate::runtime::io::tests::RefusedPort;
#[cfg(all(feature = "service", any(feature = "default-rt", feature = "tokio")))]
use ntest::timeout;
#[cfg(all(feature = "service", any(feature = "default-rt", feature = "tokio")))]
use std::{pin::pin, time::Duration};
#[cfg(all(
    feature = "proxy",
    feature = "service",
    any(feature = "default-rt", feature = "tokio")
))]
use test_log::test;

#[cfg(windows)]
#[test]
fn connect_autolaunch_session_bus() {
    let addr = crate::win32::autolaunch_bus_address().expect("Unable to get session bus address");

    crate::block_on(async {
        addr.connect(&crate::runtime::Runtime::default_for_build()?)
            .await
    })
    .expect("Unable to connect to session bus");
}

#[cfg(target_os = "macos")]
#[test]
fn connect_launchd_session_bus() {
    use crate::address::{Address, Transport, transport::Launchd};
    crate::block_on(async {
        let addr = Address::from(Transport::Launchd(Launchd::new(
            "DBUS_LAUNCHD_SESSION_BUS_SOCKET",
        )));
        addr.connect(&crate::runtime::Runtime::default_for_build()?)
            .await
    })
    .expect("Unable to connect to session bus");
}

#[test]
#[ntest::timeout(15000)]
fn a_session_connection_over_an_external_runtime() {
    crate::utils::block_on(async {
        let connection = super::Builder::session()
            .runtime(crate::runtime::test_runtime::TestRuntime::new())
            .build()
            .await
            .unwrap();

        connection
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus.Peer"),
                "Ping",
                &(),
            )
            .await
            .unwrap();
    });
}

#[test]
#[ntest::timeout(15000)]
fn a_tcp_host_name_resolves_through_spawn_blocking() {
    let runtime = crate::runtime::test_runtime::TestRuntime::new();
    // A connection to a name tries every address that name resolves to, so the port has to
    // be refused on all of them.
    let refused = RefusedPort::for_host("localhost");
    let address = format!("tcp:host=localhost,port={}", refused.port());

    let error = connection_error(address.as_str(), runtime.clone());

    assert!(
        matches!(&error, crate::Error::Connection(e, _)
            if e.kind() == std::io::ErrorKind::ConnectionRefused),
        "connecting to a closed port reported `{error}` rather than a refused connection",
    );
    // The test runtime connects on blocking work as well: one call for each address the name
    // resolves to, since a refused connection moves on to the next one, and one for the
    // lookup itself.
    let addresses = std::net::ToSocketAddrs::to_socket_addrs(&("localhost", refused.port()))
        .unwrap()
        .count();
    assert_eq!(
        runtime.blocking_calls(),
        addresses + 1,
        "the host name was resolved without asking the runtime for blocking work",
    );
}

#[test]
#[ntest::timeout(15000)]
fn a_tcp_literal_skips_resolution() {
    let runtime = crate::runtime::test_runtime::TestRuntime::new();
    let refused = RefusedPort::on(std::net::Ipv4Addr::LOCALHOST.into());
    let address = format!("tcp:host=127.0.0.1,port={}", refused.port());

    let error = connection_error(address.as_str(), runtime.clone());

    assert!(
        matches!(&error, crate::Error::Connection(e, _)
            if e.kind() == std::io::ErrorKind::ConnectionRefused),
        "connecting to a closed port reported `{error}` rather than a refused connection",
    );
    // The one call is the connect, which the test runtime makes on blocking work.
    assert_eq!(
        runtime.blocking_calls(),
        1,
        "an address that is already an IP address was handed to the resolver anyway",
    );
}

/// The error a connection to `address` over `runtime` fails with.
fn connection_error(
    address: &str,
    runtime: crate::runtime::test_runtime::TestRuntime,
) -> crate::Error {
    crate::utils::block_on(super::Builder::address(address).runtime(runtime).build()).unwrap_err()
}

#[cfg(all(
    feature = "proxy",
    feature = "service",
    any(feature = "default-rt", feature = "tokio")
))]
#[test]
#[timeout(15000)]
fn disconnect_on_drop() {
    // Reproducer for https://github.com/z-galaxy/zbus/issues/308 where setting up the
    // objectserver would cause the connection to not disconnect on drop.
    crate::utils::block_on(test_disconnect_on_drop());
}

#[cfg(all(
    feature = "proxy",
    feature = "service",
    any(feature = "default-rt", feature = "tokio")
))]
async fn test_disconnect_on_drop() {
    use futures_lite::StreamExt;

    #[derive(Default)]
    struct MyInterface {}

    #[crate::interface(name = "dev.peelz.FooBar.Baz")]
    impl MyInterface {
        fn do_thing(&self) {}
    }
    let name = "dev.peelz.foobar";
    let connection = Builder::session()
        .name(name)
        .serve_at("/dev/peelz/FooBar", MyInterface::default())
        .build()
        .await
        .unwrap();

    let connection2 = Connection::session().await.unwrap();
    let dbus = DBusProxy::new(&connection2).await.unwrap();
    let mut stream = dbus
        .receive_name_owner_changed_with_args(&[(0, name), (2, "")])
        .await
        .unwrap();

    drop(connection);

    // If the connection is not dropped, this will hang forever.
    stream.next().await.unwrap();

    // Let's still make sure the name is gone.
    let name_has_owner = dbus.name_has_owner(name.try_into().unwrap()).await.unwrap();
    assert!(!name_has_owner);
}

#[cfg(all(feature = "service", any(feature = "default-rt", feature = "tokio")))]
#[tokio::test(start_paused = true)]
#[timeout(15000)]
async fn test_graceful_shutdown() {
    // If we have a second reference, it should wait until we drop it.
    let connection = Connection::session().await.unwrap();
    let clone = connection.clone();
    let mut shutdown = pin!(connection.graceful_shutdown());
    // Due to start_paused above, tokio will auto-advance time once the runtime is idle.
    // See https://docs.rs/tokio/latest/tokio/time/fn.pause.html.
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(u64::MAX)) => {},
        _ = &mut shutdown => {
            panic!("Graceful shutdown unexpectedly completed");
        }
    }

    drop(clone);
    shutdown.await;

    // An outstanding method call should also be sufficient to keep the connection alive.
    struct GracefulInterface {
        method_called: Event,
        wait_before_return: Option<EventListener>,
        announce_done: Event,
    }

    #[crate::interface(name = "dev.peelz.TestGracefulShutdown")]
    impl GracefulInterface {
        async fn do_thing(&mut self) {
            self.method_called.notify(1);
            if let Some(listener) = self.wait_before_return.take() {
                listener.await;
            }
            self.announce_done.notify(1);
        }
    }

    let method_called = Event::new();
    let method_called_listener = method_called.listen();

    let trigger_return = Event::new();
    let wait_before_return = Some(trigger_return.listen());

    let announce_done = Event::new();
    let done_listener = announce_done.listen();

    let interface = GracefulInterface {
        method_called,
        wait_before_return,
        announce_done,
    };

    let name = "dev.peelz.TestGracefulShutdown";
    let obj = "/dev/peelz/TestGracefulShutdown";
    let connection = Builder::session()
        .name(name)
        .serve_at(obj, interface)
        .build()
        .await
        .unwrap();

    // Call the method from another connection - it won't return until we tell it to.
    let client_conn = Connection::session().await.unwrap();
    tokio::spawn(async move {
        client_conn
            .call_method(Some(name), obj, Some(name), "DoThing", &())
            .await
            .unwrap();
    });

    // Avoid races - make sure we've actually received the method call before we drop our
    // Connection handle.
    method_called_listener.await;

    let mut shutdown = pin!(connection.graceful_shutdown());
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(u64::MAX)) => {},
        _ = &mut shutdown => {
            // While that method call is outstanding, graceful shutdown should not complete.
            panic!("Graceful shutdown unexpectedly completed");
        }
    }

    // If we let the call complete, then the shutdown should complete eventually.
    trigger_return.notify(1);
    shutdown.await;

    // The method call should have been allowed to finish properly.
    done_listener.await;
}

/// A clone of a stream for a match rule goes on yielding the signals of the rule once the
/// stream is gone, and the connection removes the rule only once the clone is gone too.
#[cfg(any(feature = "default-rt", feature = "tokio"))]
#[test]
#[ntest::timeout(15000)]
fn a_clone_of_a_stream_for_a_match_rule_outlives_it() {
    use futures_util::StreamExt;

    use crate::{AsyncDrop, MatchRule, MessageStream, OwnedMatchRule, message::Type};

    crate::block_on(async {
        let conn = super::Connection::session().await.unwrap();
        let emitter = super::Connection::session().await.unwrap();
        let rule: OwnedMatchRule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(emitter.unique_name().unwrap().as_str())
            .interface("org.zbus.CloneTest")
            .build()
            .unwrap()
            .to_owned()
            .into();
        let stream = MessageStream::for_match_rule(rule.clone(), &conn, None)
            .await
            .unwrap();
        let mut clone = stream.clone();
        stream.async_drop().await;

        emitter
            .emit_signal(
                None::<()>,
                "/org/zbus/CloneTest",
                "org.zbus.CloneTest",
                "Test",
                &(),
            )
            .await
            .unwrap();
        let signal = clone.next().await.unwrap().unwrap();
        assert_eq!(signal.header().member().unwrap(), "Test");
        clone.async_drop().await;
        assert!(!conn.inner.subscriptions.lock().await.contains_key(&rule));
    });
}
