use std::{
    collections::HashMap,
    env,
    num::NonZeroU32,
    pin::pin,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use futures_util::{FutureExt, TryStreamExt, join, poll, try_join};
use ntest::timeout;
use serde::Serialize;
use test_log::test;
use zbus_names::InterfaceName;
use zvariant::{DynamicType, ObjectPath, Value};

use super::{Interface, SignalEmitter};
use crate::{
    Connection, Error, Guid, Message, MessageStream, ObjectServer, Result,
    connection::{Builder, acquire_serial_num_semaphore, socket::Channel},
    fdo, interface,
    message::Type,
};

/// While a call waits for an interface, whoever holds that interface can register and unregister
/// objects. A `&mut self` method holds its interface for as long as it runs.
#[test]
#[timeout(15000)]
fn objects_can_change_while_a_call_waits_for_an_interface() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at("/", fdo::ObjectManager).await.unwrap();
        server.at(PATH, Dial(0)).await.unwrap();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        for call in [
            call(PATH, INTROSPECTABLE, "Introspect", &()),
            call("/", INTROSPECTABLE, "Introspect", &()),
            call("/", OBJECT_MANAGER, "GetManagedObjects", &()),
        ] {
            let mut serving = pin!(serve(&call, &service));
            {
                let _locked = iface.get_mut().await;
                assert!(poll!(serving.as_mut()).is_pending());
                assert!(server.at(CHILD_PATH, Empty).await.unwrap());
                assert!(server.remove::<Empty, _>(CHILD_PATH).await.unwrap());
            }
            serving.await;
            let serial = call.primary_header().serial_num();
            assert_eq!(answered(&mut client).await, serial);
        }
    });
}

/// Inside Flatpak, a message needs a permit from when it is built until it is sent. A signal has to
/// wait for its turn before it takes the permit. Whoever has a turn can wait for the permit.
#[test]
#[timeout(15000)]
fn signals_have_their_turn_before_they_take_a_permit() {
    const NAME: &str = "object_server::tests::signals_have_their_turn_before_they_take_a_permit";
    // This variable tells zbus that it runs inside Flatpak. All connections of a process share one
    // permit. So the test runs in a process of its own, where no other test takes the permit.
    if env::var_os("FLATPAK_ID").is_none() {
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("FLATPAK_ID", "org.zbus.Test")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("1 passed"), "{stdout}");

        return;
    }

    block_on(async {
        let (service, _client) = connect().await;
        let server = service.object_server();
        server.at("/", fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();

        let mut signalling = pin!(emit_level(1, &service));
        // This takes a turn, and then the permit. If the signal waited for the permit without a
        // turn, neither could go on.
        let mut removing = pin!(server.remove::<Empty, _>(CHILD_PATH));
        {
            let _permit = acquire_serial_num_semaphore().await;
            assert!(poll!(signalling.as_mut()).is_pending());
            assert!(poll!(removing.as_mut()).is_pending());
        }
        let (signalled, removed) = join!(signalling, removing);
        signalled.unwrap();
        assert!(removed.unwrap());
    });
}

/// The reply to `GetManagedObjects` agrees with the signals before it. Clients may ignore these.
#[test]
#[timeout(15000)]
fn managed_objects_agree_with_earlier_signals() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        for path in ["/", "/M"] {
            server.at(path, fdo::ObjectManager).await.unwrap();
        }
        for (path, level) in [
            ("/M/A", 1),
            ("/M/A/B", 2),
            ("/M/A/B/C", 3),
            ("/M/A/B/C/D", 4),
            ("/M/A/B/C/D/E", 5),
            ("/M/F", 6),
        ] {
            server.at(path, Dial(level)).await.unwrap();
        }
        server.at("/M/G", Empty).await.unwrap();
        let call = call("/M", OBJECT_MANAGER, "GetManagedObjects", &());

        // The call reads the properties of an object before those of the objects below it. So it
        // has read those of `A` and `B` when it waits for `C`, but not those of `D` and `E`.
        let iface = server.interface::<_, Dial>("/M/A/B/C").await.unwrap();
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            for path in ["/M/A", "/M/A/B", "/M/A/B/C/D", "/M/A/B/C/D/E", "/M/F"] {
                server.remove::<Dial, _>(path).await.unwrap();
            }
            for (path, level) in [
                ("/M/A/B/C/D/E", 15),
                ("/M/G", 17),
                ("/M/H", 18),
                // No signal tells about its new parent.
                ("/M/I/J", 19),
                // Not below the object that the call is for.
                ("/MK", 20),
            ] {
                assert!(server.at(path, Dial(level)).await.unwrap());
            }
            // No signal tells about this either.
            server.at("/M/L", fdo::ObjectManager).await.unwrap();
            // The reply has the level that the signal told. The call doesn't read it again, even if
            // it has read that of an earlier interface.
            for path in ["/M/A/B", "/M/N"] {
                server.at(path, Counter::default()).await.unwrap();
            }
        }
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/M/A",
                "/M/A/B with level 1",
                "/M/A/B/C with level 3",
                "/M/A/B/C/D",
                "/M/A/B/C/D/E with level 15",
                "/M/G with level 17",
                "/M/H with level 18",
                "/M/I",
                "/M/I/J with level 19",
                "/M/L",
                "/M/N with level 1",
            ]
        );

        // The call waits for an interface that is unregistered meanwhile.
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            server.remove::<Dial, _>("/M/A/B/C").await.unwrap();
        }
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/M/A",
                "/M/A/B with level 2",
                "/M/A/B/C",
                "/M/A/B/C/D",
                "/M/A/B/C/D/E with level 15",
                "/M/G with level 17",
                "/M/H with level 18",
                "/M/I",
                "/M/I/J with level 19",
                "/M/L",
                "/M/N with level 2",
            ]
        );
    });
}

/// The reply to `GetManagedObjects` also agrees with the `PropertiesChanged` signals before it.
#[test]
#[timeout(15000)]
fn managed_objects_have_earlier_property_changes() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at("/M", fdo::ObjectManager).await.unwrap();
        for (path, level) in [("/M/A", 1), ("/M/A/B", 2), ("/M/A/B/C/D", 4)] {
            server.at(path, Dial(level)).await.unwrap();
        }
        server.at("/M/A/B/C", Gauge(3)).await.unwrap();
        let call = call("/M", OBJECT_MANAGER, "GetManagedObjects", &());

        // The call has read the properties of `A` to `C` when it waits for `D`.
        let removed = server.interface::<_, Dial>("/M/A/B").await.unwrap();
        let iface = server.interface::<_, Dial>("/M/A/B/C/D").await.unwrap();
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            for level in [10, 11] {
                serve(&set("/M/A", level), &service).await;
            }
            // An interface can have a signal of the same name. It tells nothing about the property.
            let changed = HashMap::from([("Level", Value::from(12u8))]);
            let args = ("org.zbus.Dial", changed, &[] as &[&str]);
            let emitter = SignalEmitter::new(&service, "/M/A").unwrap();
            let other = emitter.emit("org.zbus.Dial", "PropertiesChanged", &args);
            other.await.unwrap();
            server.remove::<Dial, _>("/M/A/B").await.unwrap();
            // It isn't the interface of the object anymore.
            let emitter = removed.signal_emitter();
            removed.get().await.level_changed(emitter).await.unwrap();
            serve(&set("/M/A/B/C", 13), &service).await;
            server.at("/M/E", Dial(5)).await.unwrap();
            serve(&set("/M/E", 15), &service).await;
            server.at("/M/F", Gauge(6)).await.unwrap();
            serve(&set("/M/F", 16), &service).await;
            // The call still waits for the interface that was there before.
            server.remove::<Dial, _>("/M/A/B/C/D").await.unwrap();
            server.at("/M/A/B/C/D", Gauge(4)).await.unwrap();
            serve(&set("/M/A/B/C/D", 14), &service).await;
        }
        serving.await;
        for _ in 0..6 {
            // The reply to a call that sets a property.
            next_reply(&mut client).await;
        }
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/M/A with level 11",
                "/M/A/B",
                "/M/A/B/C with level 13",
                "/M/A/B/C/D with level 14",
                "/M/E with level 15",
                "/M/F with level 16",
            ]
        );
    });
}

/// A signal can come before `GetManagedObjects` reads the property that the signal is about. The
/// value that it reads is at least as new. So it doesn't read the property again.
#[test]
#[timeout(15000)]
fn signals_can_come_before_a_property_is_read() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Counter::default()).await.unwrap();
        let iface = server.interface::<_, Counter>(CHILD_PATH).await.unwrap();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

        for has_value in [true, false] {
            let mut serving = pin!(serve(&call, &service));
            let times_read = {
                let counter = iface.get_mut().await;
                assert!(poll!(serving.as_mut()).is_pending());
                if has_value {
                    emit_level(100, &service).await.unwrap();
                } else {
                    let emitter = iface.signal_emitter();
                    counter.level_invalidate(emitter).await.unwrap();
                }

                counter.0.load(Ordering::Relaxed)
            };
            serving.await;
            assert_eq!(
                managed_objects(&mut client).await,
                [format!("{CHILD_PATH} with level {}", times_read + 1)]
            );
        }
    });
}

/// A property can change each time that a reply reads it. This doesn't keep the reply from being
/// sent. The reply lacks the property in the end.
#[test]
#[timeout(15000)]
fn properties_that_change_with_each_read_are_left_out() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server
            .at(CHILD_PATH, Restless(u8::MAX.into()))
            .await
            .unwrap();

        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());
        serve(&call, &service).await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org/zbus/Test/Child with no level"]
        );
    });
}

/// A signal can wait for a while until it's sent. If the program changes the property meanwhile,
/// without another signal, a call that comes after that gets the new value.
#[test]
#[timeout(15000)]
fn signals_from_before_a_call_do_not_count() {
    block_on(async {
        let configure = |builder: Builder<'static>| {
            let builder = builder.serve_at(PATH, fdo::ObjectManager).unwrap();

            builder.serve_at(CHILD_PATH, Dial(0)).unwrap()
        };
        let (service, unread) = with_full_socket(configure).await;
        let server = service.object_server();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

        // The first signal waits for the socket, and the second one for its turn.
        let mut first = pin!(emit_level(1, &service));
        let mut second = pin!(emit_level(2, &service));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        // No signal tells about this.
        dial.get_mut().await.0 = 3;
        let mut serving = pin!(serve(&call, &service));
        assert!(poll!(serving.as_mut()).is_pending());

        let mut client = read_by_client(unread).await;
        let (_, (), objects) = join!(
            async { try_join!(first, second).unwrap() },
            serving,
            managed_objects(&mut client)
        );
        assert_eq!(objects, ["/org/zbus/Test/Child with level 3"]);
    });
}

/// If a signal is cancelled while it's being sent, clients may never get it. So a message in the
/// making reads the property again.
#[test]
#[timeout(15000)]
fn cancelled_signals_do_not_count() {
    block_on(async {
        let configure = |builder: Builder<'static>| {
            let builder = builder.serve_at("/", fdo::ObjectManager).unwrap();
            let builder = builder.serve_at("/A", Dial(1)).unwrap();
            let builder = builder.serve_at("/A/B", Dial(2)).unwrap();

            builder.serve_at("/A/B/C", Empty).unwrap()
        };
        // Whoever sends a message waits.
        let (service, unread) = with_full_socket(configure).await;
        let server = service.object_server();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        // The call has read the levels of `A` and `B` when it waits for `C`.
        let dial = server.interface::<_, Dial>("/A").await.unwrap();
        let last = server.interface::<_, Empty>("/A/B/C").await.unwrap();
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = last.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());

            dial.get_mut().await.0 = 11;
            {
                let changed = dial.get().await;
                let emission = changed.level_changed(dial.signal_emitter());
                assert!(poll!(pin!(emission)).is_pending());
            }
            // No signal tells about this.
            dial.get_mut().await.0 = 21;

            assert!(poll!(pin!(server.at("/D", Dial(3)))).is_pending());
            let new = server.interface::<_, Dial>("/D").await.unwrap();
            new.get_mut().await.0 = 23;

            // These don't even get their turn.
            let _turn = server.turn().await;
            assert!(poll!(pin!(server.at("/E", Dial(4)))).is_pending());
            assert!(poll!(pin!(server.remove::<Dial, _>("/A/B"))).is_pending());
        }

        let mut client = read_by_client(unread).await;
        let ((), objects) = join!(serving, managed_objects(&mut client));
        assert_eq!(
            objects,
            [
                "/A with level 21",
                "/A/B",
                "/A/B/C",
                "/D with level 23",
                "/E with level 4",
            ]
        );
    });
}

/// The last value in a record is that of the last signal.
#[test]
#[timeout(15000)]
fn property_changes_are_recorded_in_the_order_they_are_sent_in() {
    block_on(async {
        let configure = |builder: Builder<'static>| builder.serve_at(CHILD_PATH, Dial(0)).unwrap();
        let (service, unread) = with_full_socket(configure).await;
        let top = ObjectPath::try_from(PATH).unwrap();
        let record = service.object_server().records.start(&top);

        // The first signal waits for the socket, and the second one for its turn.
        let mut first = pin!(emit_level(1, &service));
        let mut second = pin!(emit_level(2, &service));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        let _client = read_by_client(unread).await;
        let (second, first) = join!(second, first);
        first.unwrap();
        second.unwrap();

        let mut objects = dial_with(0);
        assert!(record.apply_to(&mut objects).is_empty());
        assert_eq!(objects, dial_with(2));
    });
}

/// The turn of a message about objects lasts until it's sent. A signal could otherwise come before
/// a reply to `GetManagedObjects` that doesn't agree with it.
#[test]
#[timeout(15000)]
fn turns_last_until_the_message_is_sent() {
    let get_managed_objects = &call("/", OBJECT_MANAGER, "GetManagedObjects", &());
    let set = &set(PATH, 1);
    block_on(async {
        for (message, needs_tree) in [
            ("PropertiesChanged", false),
            ("PropertiesChanged of a setter", true),
            ("InterfacesAdded", true),
            ("InterfacesRemoved", true),
            ("reply", false),
        ] {
            let configure = |builder: Builder<'static>| {
                let builder = builder.serve_at("/", fdo::ObjectManager).unwrap();

                builder.serve_at(PATH, Dial(0)).unwrap()
            };
            // Whoever sends a message waits.
            let (service, _unread) = with_full_socket(configure).await;
            let server = service.object_server();

            let mut sending = pin!(async {
                match message {
                    "PropertiesChanged" => emit_level(1, &service).await.unwrap(),
                    "PropertiesChanged of a setter" => serve(set, &service).await,
                    "InterfacesAdded" => _ = server.at(CHILD_PATH, Empty).await.unwrap(),
                    "InterfacesRemoved" => _ = server.remove::<Dial, _>(PATH).await.unwrap(),
                    _ => serve(get_managed_objects, &service).await,
                }
            });
            assert!(poll!(sending.as_mut()).is_pending());
            assert!(poll!(pin!(server.turn())).is_pending(), "{message}");
            // The others don't hold up changes to the object tree.
            let change = poll!(pin!(server.root().write()));
            assert_eq!(change.is_pending(), needs_tree, "{message}");
        }
    });
}

/// Whoever holds the object tree can wait for a turn. So no message waits for the tree during its
/// own turn.
#[test]
#[timeout(15000)]
fn turns_do_not_start_before_the_tree_is_free() {
    block_on(async {
        let (service, _client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();

        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());
        let mut serving = pin!(serve(&call, &service));
        {
            let _root = {
                let _locked = dial.get_mut().await;
                assert!(poll!(serving.as_mut()).is_pending());
                server.root().write().await
            };
            // This is through with the interface now.
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(poll!(pin!(server.turn())).is_ready());
            // A `PropertiesChanged` signal that the program emits itself doesn't need the tree.
            emit_level(2, &service).await.unwrap();
        }
        serving.await;
    });
}

/// `GetManagedObjects` fails if the `ObjectManager` goes away while the call waits for an
/// interface, or is replaced. Without an `ObjectManager`, no signal tells about new objects.
#[test]
#[timeout(15000)]
fn managed_objects_need_their_manager() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, Dial(0)).await.unwrap();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        for is_replaced in [false, true] {
            server.at("/", fdo::ObjectManager).await.unwrap();
            let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());
            let mut serving = pin!(serve(&call, &service));
            {
                let _locked = iface.get_mut().await;
                assert!(poll!(serving.as_mut()).is_pending());
                server.remove::<fdo::ObjectManager, _>("/").await.unwrap();
            }
            if is_replaced {
                server.at("/", fdo::ObjectManager).await.unwrap();
            }
            serving.await;
            let reply = next_reply(&mut client).await;
            assert_eq!(
                reply.header().error_name().unwrap(),
                "org.freedesktop.DBus.Error.UnknownInterface"
            );
        }
    });
}

/// An interface is dropped after the tree is unlocked. So its `Drop` can use the object server.
#[test]
#[timeout(15000)]
fn interfaces_are_dropped_after_the_tree_is_unlocked() {
    block_on(async {
        let (service, _client) = connect().await;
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
    block_on(async {
        let (service, _client) = connect().await;
        let server = service.object_server();
        server.at(PATH, Dial(0)).await.unwrap();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        let _locked = iface.get_mut().await;
        server.interface::<_, Dial>(PATH).await.unwrap();
        // The type of the interface has to match all the same.
        let result = server.interface::<_, Clock>(PATH).await;
        assert!(matches!(result, Err(Error::InterfaceNotFound)));
    });
}

/// An interface with a property that a call can set.
struct Dial(u8);

#[interface(name = "org.zbus.Dial")]
impl Dial {
    #[zbus(property)]
    fn level(&self) -> u8 {
        self.0
    }

    #[zbus(property)]
    fn set_level(&mut self, level: u8) {
        self.0 = level;
    }
}

/// An interface of the same name as [`Dial`]. The signals about its property lack the value.
struct Gauge(u8);

#[interface(name = "org.zbus.Dial")]
impl Gauge {
    #[zbus(property(emits_changed_signal = "invalidates"))]
    fn level(&self) -> u8 {
        self.0
    }

    #[zbus(property)]
    fn set_level(&mut self, level: u8) {
        self.0 = level;
    }
}

/// An interface of the same name as [`Dial`]. Its level is how often it was read.
#[derive(Default)]
struct Counter(AtomicU8);

#[interface(name = "org.zbus.Dial")]
impl Counter {
    #[zbus(property(emits_changed_signal = "invalidates"))]
    fn level(&self) -> u8 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// An interface of the same name as [`Dial`]. Its level is how many more times its getter signals
/// that the property changed.
struct Restless(AtomicU8);

#[interface(name = "org.zbus.Dial")]
impl Restless {
    #[zbus(property(emits_changed_signal = "invalidates"))]
    async fn level(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> fdo::Result<u8> {
        let left = self.0.load(Ordering::Relaxed);
        if left > 0 {
            self.0.store(left - 1, Ordering::Relaxed);
            self.level_invalidate(&emitter).await?;
        }

        Ok(left)
    }
}

/// An interface of the same name as [`Dial`].
struct Clock;

#[interface(name = "org.zbus.Dial")]
impl Clock {}

/// An interface without anything.
struct Empty;

#[interface(name = "org.zbus.Empty")]
impl Empty {}

/// An interface that counts how often it's dropped while the object tree isn't locked.
struct Leaving(ObjectServer, Arc<AtomicU8>);

#[interface(name = "org.zbus.Leaving")]
impl Leaving {}

impl Drop for Leaving {
    fn drop(&mut self) {
        if self.0.root().write().now_or_never().is_some() {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Run `test`.
fn block_on<F>(test: F) -> F::Output
where
    F: Future,
{
    // Once a poll of a task has taken many locks, Tokio makes it wait even for a lock that is free.
    // To a test that polls a future once, that looks like the wait that it tests.
    #[cfg(feature = "tokio")]
    let test = tokio::task::unconstrained(test);

    crate::block_on(test)
}

/// Two connected peers: a service, whose object server is running, and its client.
async fn connect() -> (Connection, MessageStream) {
    let (ours, theirs) = Channel::pair();
    let guid = Guid::generate();
    let service = Builder::authenticated_socket(ours, guid.clone())
        .unwrap()
        .p2p()
        .serve_at("/org/zbus/Empty", Empty)
        .unwrap();
    let client = Builder::authenticated_socket(theirs, guid).unwrap().p2p();

    let (service, client) = try_join!(service.build(), client.build()).unwrap();

    (service, client.into())
}

/// A service that `configure` configures. It can't send anything, because its peer, which this
/// returns along with it, doesn't read, and the socket is full.
async fn with_full_socket<F>(configure: F) -> (Connection, Channel)
where
    F: FnOnce(Builder<'static>) -> Builder<'static>,
{
    let (ours, theirs) = Channel::pair();
    let builder = Builder::authenticated_socket(ours, Guid::generate())
        .unwrap()
        .p2p();
    let service = configure(builder).build().await.unwrap();
    while poll!(pin!(emit_level(0, &service))).is_ready() {}

    (service, theirs)
}

/// The client that reads what a service sent to `unread`.
async fn read_by_client(unread: Channel) -> MessageStream {
    let client = Builder::authenticated_socket(unread, Guid::generate())
        .unwrap()
        .p2p();

    client.build().await.unwrap().into()
}

/// Serve `call` as `service` does, but not in a task of its own. So a poll of this ends where the
/// call has to wait.
async fn serve(call: &Message, service: &Connection) {
    let server = service.object_server();
    let hdr = call.header();
    let (path, name) = (hdr.path().unwrap(), hdr.interface().unwrap());
    let iface = server.root().read().await.interface_at(path, name).unwrap();

    if let Err(e) = server
        .dispatch_call_to_iface(iface.instance, service, call, &hdr)
        .await
    {
        service.reply_dbus_error(&hdr, e).await.unwrap();
    }
}

/// The objects of the next reply, each as a description of it. The reply has to be one to
/// `GetManagedObjects`.
async fn managed_objects(client: &mut MessageStream) -> Vec<String> {
    let reply = next_reply(client).await;
    let body = reply.body();
    let objects: HashMap<ObjectPath<'_>, _> = body.deserialize().unwrap();
    let mut objects: Vec<_> = objects
        .iter()
        .map(|(path, interfaces)| format!("{path}{}", with_level(interfaces)))
        .collect();
    objects.sort();

    objects
}

/// What a description of an object tells about its [`Dial`], if it has one.
fn with_level(interfaces: &HashMap<InterfaceName<'_>, HashMap<&str, Value<'_>>>) -> String {
    match interfaces
        .get("org.zbus.Dial")
        .map(|dial| dial.get("Level"))
    {
        Some(Some(level)) => format!(" with level {}", u8::try_from(level).unwrap()),
        Some(None) => " with no level".to_owned(),
        None => String::new(),
    }
}

/// The serial number of the call that the next reply answers.
async fn answered(client: &mut MessageStream) -> NonZeroU32 {
    let reply = next_reply(client).await;
    assert_eq!(reply.message_type(), Type::MethodReturn, "{reply:?}");

    reply.header().reply_serial().unwrap()
}

async fn next_reply(client: &mut MessageStream) -> Message {
    loop {
        let msg = client.try_next().await.unwrap().unwrap();
        // Signals can come before the reply.
        if msg.message_type() != Type::Signal {
            return msg;
        }
    }
}

/// What a message tells about a [`Dial`] at [`CHILD_PATH`] with `level`.
fn dial_with(level: u8) -> fdo::ManagedObjects {
    let properties = HashMap::from([("Level".to_owned(), level.into())]);
    let interfaces = HashMap::from([(Dial::name().into(), properties)]);

    HashMap::from([(CHILD_PATH.try_into().unwrap(), interfaces)])
}

/// Emit a signal that the level of the [`Dial`] at [`CHILD_PATH`] is `level`, without its emitter.
async fn emit_level(level: u8, service: &Connection) -> Result<()> {
    let changed = HashMap::from([("Level", Value::from(level))]);
    let args = ("org.zbus.Dial", changed, &[] as &[&str]);

    service
        .emit_signal(
            None::<()>,
            CHILD_PATH,
            PROPERTIES,
            "PropertiesChanged",
            &args,
        )
        .await
}

/// A call that sets the level of the [`Dial`] at `path`.
fn set(path: &str, level: u8) -> Message {
    let args = ("org.zbus.Dial", "Level", Value::from(level));

    call(path, PROPERTIES, "Set", &args)
}

/// A call of the method `member` of `interface` at `path`.
fn call<B>(path: &str, interface: &str, member: &str, body: &B) -> Message
where
    B: Serialize + DynamicType,
{
    Message::method_call(path, member)
        .unwrap()
        .interface(interface)
        .unwrap()
        .build(body)
        .unwrap()
}

const PATH: &str = "/org/zbus/Test";
const CHILD_PATH: &str = "/org/zbus/Test/Child";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
