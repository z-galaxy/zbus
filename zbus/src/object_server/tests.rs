use std::{
    io,
    num::NonZeroU32,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use futures_util::{FutureExt, StreamExt, TryStreamExt, poll, try_join};
use ntest::timeout;
use serde::Serialize;
use test_log::test;
use zruntime::sync::Event;

use super::{Interface, InterfaceRef};
use crate::{
    Connection, Error, Guid, Message, MessageStream, ObjectServer, Result,
    connection::{Builder, socket::Channel},
    fdo,
    message::{Flags, Type},
    runtime::{Runtime, test_runtime::under_every_runtime},
    wire,
};

/// The server only serves the calls of all interfaces sequentially while it's told to.
#[test]
#[timeout(15000)]
fn all_calls_are_served_sequentially_on_request() {
    under_every_runtime(|runtime| async move {
        let (service, mut client) = connect(&runtime, |builder| {
            #[cfg(feature = "object-manager")]
            let builder = builder.serve_at("/", crate::fdo::ObjectManager);

            builder.serve_at(PATH, Spawning)
        })
        .await;
        let server = service.object_server();
        let iface = server.interface::<_, Spawning>(PATH).await.unwrap();

        assert!(!server.serves_calls_sequentially());
        for sequentially in [false, true, false] {
            server.serve_calls_sequentially(sequentially);
            assert_eq!(server.serves_calls_sequentially(), sequentially);

            for call in [
                call(PATH, "org.zbus.Spawning", "Wait", &()),
                #[cfg(feature = "object-manager")]
                call("/", OBJECT_MANAGER, "GetManagedObjects", &()),
                call(PATH, INTROSPECTABLE, "Introspect", &()),
                call(PATH, PROPERTIES, "GetAll", &"org.zbus.Spawning"),
            ] {
                check_next_call(call, &iface, sequentially, &mut client, &runtime).await;
            }
        }
    });
}

/// What the builder is told applies to the object server that it sets up, and to one that the
/// connection only gets later.
#[test]
#[timeout(15000)]
fn builder_has_calls_served_sequentially() {
    under_every_runtime(|runtime| async move {
        for later in [false, true] {
            let (service, mut client) = connect(&runtime, |builder| {
                let builder = builder.serve_calls_sequentially(true);

                if later {
                    builder
                } else {
                    builder.serve_at(PATH, Spawning)
                }
            })
            .await;
            if later {
                let started = Event::new();
                let listener = started.listen();
                service.start_object_server(Some(started));
                listener.await;
                service.object_server().at(PATH, Spawning).await.unwrap();
            }
            let server = service.object_server();
            assert!(server.serves_calls_sequentially());
            let iface = server.interface::<_, Spawning>(PATH).await.unwrap();

            let call = call(PATH, "org.zbus.Spawning", "Wait", &());
            check_next_call(call, &iface, true, &mut client, &runtime).await;
        }
    });
}

/// An object server that outlives its connection has no calls to serve.
#[test]
#[timeout(15000)]
fn option_can_be_set_without_connection() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Spawning);
        let (service, _client) = connect(&runtime, configure).await;
        let server = service.object_server().clone();
        service.graceful_shutdown().await;

        server.serve_calls_sequentially(true);
        assert!(!server.serves_calls_sequentially());
    });
}

/// An object server that outlives its connection can't register, look up or unregister an
/// interface.
#[test]
#[timeout(15000)]
fn interfaces_need_the_connection() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Spawning);
        let (service, _client) = connect(&runtime, configure).await;
        let server = service.object_server().clone();
        service.graceful_shutdown().await;

        for result in [
            server.at(PATH, InTurn).await.map(|_| ()),
            server.at_fallback(PATH, InTurn).await.map(|_| ()),
            server.interface::<_, Spawning>(PATH).await.map(|_| ()),
            server.remove::<Spawning, _>(PATH).await.map(|_| ()),
        ] {
            let Err(Error::InputOutput(e)) = result else {
                panic!("the connection is gone, but got {result:?}");
            };
            assert_eq!(e.kind(), io::ErrorKind::NotConnected);
        }
    });
}

/// A call that expects no reply doesn't get an error either.
#[test]
#[timeout(15000)]
fn calls_that_expect_no_reply_get_no_error() {
    under_every_runtime(|runtime| async move {
        for sequentially in [false, true] {
            let (service, mut client) = connect(&runtime, |builder| {
                builder
                    .serve_calls_sequentially(sequentially)
                    .serve_at(PATH, Failing)
            })
            .await;
            let calls = |flags| {
                [
                    (PATH, "org.zbus.Failing", "Fail"),
                    // Its argument is missing.
                    (PATH, "org.zbus.Failing", "Take"),
                    (PATH, "org.zbus.Failing", "Unknown"),
                    (PATH, "org.zbus.Unknown", "Fail"),
                    ("/org/zbus/Unknown", "org.zbus.Failing", "Fail"),
                ]
                .map(|(path, interface, member)| {
                    Message::method_call(path, member)
                        .interface(interface)
                        .with_flags(flags)
                        .build(&())
                        .unwrap()
                })
            };
            let connection = Connection::from(&client);
            let unexpecting = calls(Flags::NO_REPLY_EXPECTED);
            connection.send_all(&unexpecting).await.unwrap();
            let expecting = calls(Flags::empty());
            connection.send_all(&expecting).await.unwrap();

            // The other calls get their errors, so the service has all the calls by then. It
            // completes them before it shuts down.
            let mut unanswered = expecting
                .map(|call| call.primary_header().serial_num())
                .to_vec();
            while !unanswered.is_empty() {
                let msg = client.try_next().await.unwrap().unwrap();
                assert_eq!(msg.message_type(), Type::Error, "{msg:?}");
                let serial = msg.header().reply_serial().unwrap();
                let num_unanswered = unanswered.len();
                unanswered.retain(|unanswered| *unanswered != serial);
                assert_eq!(unanswered.len(), num_unanswered - 1, "{msg:?}");
            }
            service.graceful_shutdown().await;
            let next = client.next().await;
            assert!(!matches!(next, Some(Ok(_))), "{next:?}");
        }
    });
}

/// `spawn = false` only covers the calls of its own interface, and not those of the standard ones.
#[test]
#[timeout(15000)]
fn spawn_setting_only_covers_its_own_interface() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, InTurn);
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let iface = server.interface::<_, InTurn>(PATH).await.unwrap();

        let own = call(PATH, "org.zbus.InTurn", "Wait", &());
        check_next_call(own, &iface, true, &mut client, &runtime).await;
        let standard = call(PATH, PROPERTIES, "GetAll", &"org.zbus.InTurn");
        check_next_call(standard, &iface, false, &mut client, &runtime).await;
    });
}

/// While a call waits for an interface, whoever holds that interface can register and unregister
/// objects. A `&mut self` method holds its interface for as long as it runs.
#[test]
#[timeout(15000)]
fn objects_can_change_while_a_call_waits_for_an_interface() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Dial);
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        for call in [
            call(PATH, INTROSPECTABLE, "Introspect", &()),
            call("/", INTROSPECTABLE, "Introspect", &()),
        ] {
            let mut serving = pin!(serve(&call, &service));
            {
                let _locked = iface.get_mut().await;
                assert!(poll!(serving.as_mut()).is_pending());
                assert!(server.at(CHILD_PATH, InTurn).await.unwrap().is_none());
                assert!(server.remove::<InTurn, _>(CHILD_PATH).await.unwrap());
            }
            serving.await;
            let serial = call.primary_header().serial_num();
            assert_eq!(answered(&mut client).await.unwrap(), serial);
        }
    });
}

/// An interface is dropped after the tree is unlocked. So its `Drop` can use the object server.
#[test]
#[timeout(15000)]
fn interfaces_are_dropped_after_the_tree_is_unlocked() {
    under_every_runtime(|runtime| async move {
        let (service, _client) = connect(&runtime, |builder| builder).await;
        let server = service.object_server();
        let drops = Arc::new(AtomicU8::new(0));
        let leaving = Leaving(server.clone(), drops.clone());

        server.at(PATH, leaving).await.unwrap();
        server.remove::<Leaving, _>(PATH).await.unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 1);
    });
}

/// Whoever holds an interface can look it up, such as a `&mut self` method of it.
#[test]
#[timeout(15000)]
fn interfaces_can_be_looked_up_while_held() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Dial);
        let (service, _client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        let _locked = iface.get_mut().await;
        server.interface::<_, Dial>(PATH).await.unwrap();
        // The type of the interface has to match all the same.
        let result = server.interface::<_, Clock>(PATH).await;
        assert!(matches!(result, Err(Error::InterfaceNotFound)));
    });
}

/// Not every bus sets the destination of its calls to a client. ibus-daemon doesn't when it calls
/// an input method engine. The server serves such a call.
#[cfg(unix)]
#[test]
#[timeout(15000)]
fn serves_calls_of_a_bus_without_a_destination() {
    under_every_runtime(|runtime| async move {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let service = Builder::unix_stream(ours)
            .on_runtime(&runtime)
            // The replies then come in the order of the calls.
            .serve_calls_sequentially(true)
            .serve_at(PATH, Spawning);
        let bus = async {
            let mut bus = Builder::unix_stream(theirs)
                .on_runtime(&runtime)
                .server(Guid::generate())
                .p2p()
                .build_message_stream()
                .await?;
            // The service waits for the unique name that the bus gives it.
            let hello = bus.try_next().await?.unwrap();
            Connection::from(&bus)
                .reply(&hello.header(), &":1.1")
                .await?;

            Ok(bus)
        };
        let (service, mut bus) = try_join!(service.build(), bus).unwrap();
        assert!(service.is_bus());
        assert_eq!(service.unique_name().unwrap().as_str(), ":1.1");

        let call = || Message::method_call(PATH, "Wait").interface("org.zbus.Spawning");
        let calls = [
            call().destination(":1.2"),
            call(),
            call().destination(":1.1"),
        ]
        .map(|call| call.build(&()).unwrap());
        Connection::from(&bus).send_all(&calls).await.unwrap();

        // The first one is for another client.
        for call in &calls[1..] {
            let serial = call.primary_header().serial_num();
            assert_eq!(answered(&mut bus).await.unwrap(), serial);
        }
    });
}

/// Without a bus, a call can come without a destination. The server serves it, but no call that is
/// for another name. The unique name can also be set once the server runs.
#[cfg(feature = "bus-impl")]
#[test]
#[timeout(15000)]
fn serves_calls_without_a_destination_or_to_its_own_names() {
    under_every_runtime(|runtime| async move {
        for has_name_at_start in [true, false] {
            let (service, mut client) = connect(&runtime, |builder| {
                #[allow(deprecated)]
                let builder = if has_name_at_start {
                    builder.unique_name(":1.1")
                } else {
                    builder
                };

                builder
                    .name("org.zbus.Ours")
                    // The replies then come in the order of the calls.
                    .serve_calls_sequentially(true)
                    .serve_at(PATH, Spawning)
            })
            .await;
            if !has_name_at_start {
                #[allow(deprecated)]
                service.set_unique_name(":1.1").unwrap();
            }
            let call = || Message::method_call(PATH, "Wait").interface("org.zbus.Spawning");
            let calls = [
                call().destination(":1.2"),
                call().destination("org.zbus.Theirs"),
                call(),
                call().destination(":1.1"),
                call().destination("org.zbus.Ours"),
            ]
            .map(|call| call.build(&()).unwrap());
            Connection::from(&client).send_all(&calls).await.unwrap();

            // The first two are for others.
            for call in &calls[2..] {
                let serial = call.primary_header().serial_num();
                assert_eq!(answered(&mut client).await.unwrap(), serial);
            }
        }
    });
}

/// An interface that has a task spawned for each call.
struct Spawning;

#[crate::interface(name = "org.zbus.Spawning")]
impl Spawning {
    fn wait(&self) {}
}

/// An interface that has no tasks spawned.
struct InTurn;

#[crate::interface(name = "org.zbus.InTurn", spawn = false)]
impl InTurn {
    fn wait(&self) {}
}

/// An interface whose calls fail.
struct Failing;

#[crate::interface(name = "org.zbus.Failing")]
impl Failing {
    fn fail(&self) -> fdo::Result<()> {
        Err(fdo::Error::Failed("as it always does".into()))
    }

    fn take(&self, _argument: &str) {}
}

/// An interface of the same name as [`Clock`].
struct Dial;

#[crate::interface(name = "org.zbus.Dial")]
impl Dial {}

/// An interface of the same name as [`Dial`].
struct Clock;

#[crate::interface(name = "org.zbus.Dial")]
impl Clock {}

/// An interface that counts how often it's dropped while the object tree isn't locked.
struct Leaving(ObjectServer, Arc<AtomicU8>);

#[crate::interface(name = "org.zbus.Leaving")]
impl Leaving {}

impl Drop for Leaving {
    fn drop(&mut self) {
        if self.0.root().write().now_or_never().is_some() {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Two connected peers: that of the service, which `configure` configures, and that of its client.
async fn connect<F>(runtime: &Runtime, configure: F) -> (Connection, MessageStream)
where
    F: FnOnce(Builder<'static>) -> Builder<'static>,
{
    let (ours, theirs) = Channel::pair();
    let guid = Guid::generate();
    let service = Builder::authenticated_socket(ours, guid.clone())
        .on_runtime(runtime)
        .p2p();
    let client = Builder::authenticated_socket(theirs, guid)
        .on_runtime(runtime)
        .p2p()
        .build_message_stream();

    try_join!(configure(service).build(), client).unwrap()
}

/// Check that the call after `call` waits for it if calls are served `sequentially`, and doesn't
/// otherwise. `call` has to be one that waits for the lock of `iface`.
async fn check_next_call<I>(
    call: Message,
    iface: &InterfaceRef<I>,
    sequentially: bool,
    client: &mut MessageStream,
    runtime: &Runtime,
) where
    I: Interface,
{
    let next = self::call(PATH, "org.freedesktop.DBus.Peer", "Ping", &());
    let [serial, next_serial] = [&call, &next].map(|msg| msg.primary_header().serial_num());
    {
        let _locked = iface.get_mut().await;
        let calls = [call, next];
        Connection::from(&*client).send_all(&calls).await.unwrap();
        if sequentially {
            let early = runtime.timeout(answered(client), WAIT).await;
            assert!(early.is_err(), "a call wasn't served in turn: {early:?}");
        } else {
            assert_eq!(answered(client).await.unwrap(), next_serial);
        }
    }

    assert_eq!(answered(client).await.unwrap(), serial);
    if sequentially {
        assert_eq!(answered(client).await.unwrap(), next_serial);
    }
}

/// Serve `call` as `service` does, but not in a task of its own. So a poll of this ends where the
/// call has to wait.
async fn serve(call: &Message, service: &Connection) {
    let server = service.object_server();
    let hdr = call.header();
    let (path, name) = (hdr.path().unwrap(), hdr.interface().unwrap());
    let iface = server.root().read().await.interface_at(path, name).unwrap();

    server
        .dispatch_call_to_iface(iface.instance, service, call, &hdr)
        .await
        .unwrap();
}

/// The serial number of the call that the next reply answers.
async fn answered(client: &mut MessageStream) -> Result<NonZeroU32> {
    loop {
        let msg = client.try_next().await?.unwrap();
        // The `ObjectManager` sends signals.
        if msg.message_type() == Type::Signal {
            continue;
        }
        assert_eq!(msg.message_type(), Type::MethodReturn, "{msg:?}");

        return Ok(msg.header().reply_serial().unwrap());
    }
}

/// A call of the method `member` of `interface` at `path`.
fn call<B>(path: &str, interface: &str, member: &str, body: &B) -> Message
where
    B: Serialize + wire::DynamicType,
{
    Message::method_call(path, member)
        .interface(interface)
        .build(body)
        .unwrap()
}

const PATH: &str = "/org/zbus/Test";
const CHILD_PATH: &str = "/org/zbus/Test/Child";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
#[cfg(feature = "object-manager")]
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// How long to wait for an early reply while the interface is locked.
const WAIT: Duration = Duration::from_millis(50);
