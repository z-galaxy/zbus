#[cfg(feature = "object-manager")]
use std::collections::HashMap;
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

#[cfg(feature = "object-manager")]
use futures_util::join;
use futures_util::{FutureExt, StreamExt, TryStreamExt, poll, try_join};
use ntest::timeout;
use serde::Serialize;
use test_log::test;
use zruntime::sync::Event;

#[cfg(feature = "object-manager")]
use super::SignalEmitter;
use super::{Interface, InterfaceRef};
use crate::{
    Connection, Error, Guid, Message, MessageStream, ObjectServer, Result,
    connection::{Builder, socket::Channel},
    fdo,
    message::{Flags, Type},
    runtime::{Runtime, test_runtime::under_every_runtime},
    wire,
};
#[cfg(feature = "object-manager")]
use crate::{ObjectPath, Variant, names::InterfaceName};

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
        let (service, mut client) = connect(&runtime, |builder| {
            #[cfg(feature = "object-manager")]
            let builder = builder.serve_at("/", fdo::ObjectManager);

            builder.serve_at(PATH, Dial(0))
        })
        .await;
        let server = service.object_server();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        for call in [
            call(PATH, INTROSPECTABLE, "Introspect", &()),
            call("/", INTROSPECTABLE, "Introspect", &()),
            #[cfg(feature = "object-manager")]
            call("/", OBJECT_MANAGER, "GetManagedObjects", &()),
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

/// The reply to `GetManagedObjects` agrees with the signals before it. Clients may ignore these.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn managed_objects_agree_with_earlier_signals() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at("/M", fdo::ObjectManager)
                .serve_at("/M/A", Dial(1))
                .serve_at("/M/A/B", Dial(2))
                .serve_at("/M/A/B/C", Dial(3))
                .serve_at("/M/A/B/C/D", Dial(4))
                .serve_at("/M/A/B/C/D/E", Dial(5))
                .serve_at("/M/F", Dial(6))
                .serve_at("/M/G", InTurn)
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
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
                assert!(server.at(path, Dial(level)).await.unwrap().is_none());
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
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn managed_objects_have_earlier_property_changes() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at("/A", Dial(1))
                .serve_at("/A/B", Dial(2))
                .serve_at("/A/B/C", Gauge(3))
                .serve_at("/A/B/C/D", Dial(4))
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        // The call has read the properties of `A` to `C` when it waits for `D`.
        let removed = server.interface::<_, Dial>("/A/B").await.unwrap();
        let iface = server.interface::<_, Dial>("/A/B/C/D").await.unwrap();
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            for level in [10, 11] {
                serve(&set("/A", level), &service).await;
            }
            // An interface can have a signal of the same name. It tells nothing about the property.
            let changed = HashMap::from([("Level", Variant::from(12u8))]);
            let args = ("org.zbus.Dial", changed, &[] as &[&str]);
            let emitter = SignalEmitter::new(&service, "/A").unwrap();
            let other = emitter.emit("org.zbus.Dial", "PropertiesChanged", &args);
            other.await.unwrap();
            server.remove::<Dial, _>("/A/B").await.unwrap();
            // It isn't the interface of the object anymore.
            let emitter = removed.signal_emitter();
            removed.get().await.level_changed(emitter).await.unwrap();
            serve(&set("/A/B/C", 13), &service).await;
            server.at("/E", Dial(5)).await.unwrap();
            serve(&set("/E", 15), &service).await;
            server.at("/F", Gauge(6)).await.unwrap();
            serve(&set("/F", 16), &service).await;
            // The call still waits for the interface that was there before.
            server.remove::<Dial, _>("/A/B/C/D").await.unwrap();
            server.at("/A/B/C/D", Gauge(4)).await.unwrap();
            serve(&set("/A/B/C/D", 14), &service).await;
        }
        serving.await;
        for _ in 0..6 {
            // The reply to a call that sets a property.
            next_reply(&mut client).await.unwrap();
        }
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/A with level 11",
                "/A/B",
                "/A/B/C with level 13",
                "/A/B/C/D with level 14",
                "/E with level 15",
                "/F with level 16",
            ]
        );
    });
}

/// A signal can come before `GetManagedObjects` reads the property that the signal is about. The
/// value that it reads is at least as new. So it doesn't read the property again.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn signals_can_come_before_a_property_is_read() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Counter::default())
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let iface = server.interface::<_, Counter>(PATH).await.unwrap();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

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
                managed_objects(&mut client).await.last().unwrap(),
                &format!("{PATH} with level {}", times_read + 1)
            );
        }
    });
}

/// A property can change each time that a reply reads it. This doesn't keep the reply from being
/// sent. The reply lacks the property in the end.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn properties_that_change_with_each_read_are_left_out() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Restless(u8::MAX.into()))
        };
        let (service, mut client) = connect(&runtime, configure).await;

        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());
        serve(&call, &service).await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org", "/org/zbus", "/org/zbus/Test with no level"]
        );
    });
}

/// A signal can wait for a while until it's sent. If the program changes the property meanwhile,
/// without another signal, a call that comes after that gets the new value.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn signals_from_before_a_call_do_not_count() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Dial(0))
        };
        let (service, unread) = with_full_socket(&runtime, configure).await;
        let server = service.object_server();
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        // The first signal waits for the socket, and the second one for its turn.
        let mut first = pin!(emit_level(1, &service));
        let mut second = pin!(emit_level(2, &service));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        // No signal tells about this.
        dial.get_mut().await.0 = 3;
        let mut serving = pin!(serve(&call, &service));
        assert!(poll!(serving.as_mut()).is_pending());

        let mut client = read_by_client(unread, &runtime).await;
        let (_, (), objects) = join!(
            async { try_join!(first, second).unwrap() },
            serving,
            managed_objects(&mut client)
        );
        assert_eq!(
            objects,
            ["/org", "/org/zbus", "/org/zbus/Test with level 3"]
        );
    });
}

/// If a signal is cancelled while it's being sent, clients may never get it. So a message in the
/// making reads the property again.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn cancelled_signals_do_not_count() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at("/A", Dial(1))
                .serve_at("/A/B", Dial(2))
                .serve_at_fallback("/A/B/C", Dial(3))
                .serve_at("/A/B/C/D", Dial(4))
                .serve_at("/A/B/C/D", Spawning)
        };
        // Whoever sends a message waits.
        let (service, unread) = with_full_socket(&runtime, configure).await;
        let server = service.object_server();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        // The call has read all levels when it waits for the last interface.
        let dial = server.interface::<_, Dial>("/A").await.unwrap();
        let last = server.interface::<_, Spawning>("/A/B/C/D").await.unwrap();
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

            assert!(poll!(pin!(server.at("/E", Dial(5)))).is_pending());
            let new = server.interface::<_, Dial>("/E").await.unwrap();
            new.get_mut().await.0 = 25;

            // These don't even get their turn.
            let _turn = server.turn().await;
            assert!(poll!(pin!(server.at("/F", Dial(6)))).is_pending());
            assert!(poll!(pin!(server.remove::<Dial, _>("/A/B"))).is_pending());
            // This leaves the object to the fallback.
            assert!(poll!(pin!(server.remove::<Dial, _>("/A/B/C/D"))).is_pending());
        }

        let mut client = read_by_client(unread, &runtime).await;
        let ((), objects) = join!(serving, managed_objects(&mut client));
        assert_eq!(
            objects,
            [
                "/A with level 21",
                "/A/B",
                "/A/B/C with level 3",
                "/A/B/C/D with level 3",
                "/E with level 25",
                "/F with level 6",
            ]
        );
    });
}

/// The last value in a record is that of the last signal.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn property_changes_are_recorded_in_the_order_they_are_sent_in() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Dial(0));
        let (service, unread) = with_full_socket(&runtime, configure).await;
        let top = ObjectPath::try_from("/").unwrap();
        let record = service.object_server().records.start(&top);

        // The first signal waits for the socket, and the second one for its turn.
        let mut first = pin!(emit_level(1, &service));
        let mut second = pin!(emit_level(2, &service));
        assert!(poll!(first.as_mut()).is_pending());
        assert!(poll!(second.as_mut()).is_pending());
        let _client = read_by_client(unread, &runtime).await;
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
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn turns_last_until_the_message_is_sent() {
    let get_managed_objects = &call("/", OBJECT_MANAGER, "GetManagedObjects", &());
    let set = &set(PATH, 1);
    under_every_runtime(|runtime| async move {
        for (message, needs_tree) in [
            ("PropertiesChanged", false),
            ("PropertiesChanged of a setter", true),
            ("InterfacesAdded", true),
            ("InterfacesRemoved", true),
            ("reply", false),
        ] {
            let configure = |builder: Builder<'static>| {
                builder
                    .serve_at("/", fdo::ObjectManager)
                    .serve_at(PATH, Dial(0))
            };
            // Whoever sends a message waits.
            let (service, _unread) = with_full_socket(&runtime, configure).await;
            let server = service.object_server();

            let mut sending = pin!(async {
                match message {
                    "PropertiesChanged" => emit_level(1, &service).await.unwrap(),
                    "PropertiesChanged of a setter" => serve(set, &service).await,
                    "InterfacesAdded" => _ = server.at(CHILD_PATH, InTurn).await.unwrap(),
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
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn turns_do_not_start_before_the_tree_is_free() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Dial(0))
        };
        let (service, _client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();

        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());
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
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn managed_objects_need_their_manager() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Dial(0));
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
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
            let reply = next_reply(&mut client).await.unwrap();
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
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Dial(0));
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

/// An interface with a property that a call can set.
struct Dial(u8);

#[crate::interface(name = "org.zbus.Dial")]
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
#[cfg(feature = "object-manager")]
struct Gauge(u8);

#[cfg(feature = "object-manager")]
#[crate::interface(name = "org.zbus.Dial")]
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
#[cfg(feature = "object-manager")]
#[derive(Default)]
struct Counter(AtomicU8);

#[cfg(feature = "object-manager")]
#[crate::interface(name = "org.zbus.Dial")]
impl Counter {
    #[zbus(property(emits_changed_signal = "invalidates"))]
    fn level(&self) -> u8 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// An interface of the same name as [`Dial`]. Its level is how many more times its getter signals
/// that the property changed.
#[cfg(feature = "object-manager")]
struct Restless(AtomicU8);

#[cfg(feature = "object-manager")]
#[crate::interface(name = "org.zbus.Dial")]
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

/// A service that `configure` configures. It can't send anything, because its peer, which this
/// returns along with it, doesn't read, and the socket is full.
#[cfg(feature = "object-manager")]
async fn with_full_socket<F>(runtime: &Runtime, configure: F) -> (Connection, Channel)
where
    F: FnOnce(Builder<'static>) -> Builder<'static>,
{
    let (ours, theirs) = Channel::pair();
    let builder = Builder::authenticated_socket(ours, Guid::generate())
        .on_runtime(runtime)
        .p2p();
    let service = configure(builder).build().await.unwrap();
    while poll!(pin!(emit_level(0, &service))).is_ready() {}

    (service, theirs)
}

/// The client that reads what a service sent to `unread`.
#[cfg(feature = "object-manager")]
async fn read_by_client(unread: Channel, runtime: &Runtime) -> MessageStream {
    Builder::authenticated_socket(unread, Guid::generate())
        .on_runtime(runtime)
        .p2p()
        .build_message_stream()
        .await
        .unwrap()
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

/// The objects of the next reply, each as a description of it. The reply has to be one to
/// `GetManagedObjects`.
#[cfg(feature = "object-manager")]
async fn managed_objects(client: &mut MessageStream) -> Vec<String> {
    let reply = next_reply(client).await.unwrap();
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
#[cfg(feature = "object-manager")]
fn with_level(interfaces: &HashMap<InterfaceName<'_>, HashMap<&str, Variant<'_>>>) -> String {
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
async fn answered(client: &mut MessageStream) -> Result<NonZeroU32> {
    let reply = next_reply(client).await?;
    assert_eq!(reply.message_type(), Type::MethodReturn, "{reply:?}");

    Ok(reply.header().reply_serial().unwrap())
}

/// What a message tells about a [`Dial`] at [`PATH`] with `level`.
#[cfg(feature = "object-manager")]
fn dial_with(level: u8) -> fdo::ManagedObjects {
    let properties = HashMap::from([("Level".to_owned(), level.into())]);
    let interfaces = HashMap::from([(Dial::name().into(), properties)]);

    HashMap::from([(PATH.try_into().unwrap(), interfaces)])
}

/// Emit a signal that the level of the [`Dial`] at [`PATH`] is `level`, without its emitter.
#[cfg(feature = "object-manager")]
async fn emit_level(level: u8, service: &Connection) -> Result<()> {
    let changed = HashMap::from([("Level", Variant::from(level))]);
    let args = ("org.zbus.Dial", changed, &[] as &[&str]);

    service
        .emit_signal(None::<()>, PATH, PROPERTIES, "PropertiesChanged", &args)
        .await
}

/// A call that sets the level of the [`Dial`] at `path`.
#[cfg(feature = "object-manager")]
fn set(path: &str, level: u8) -> Message {
    let args = ("org.zbus.Dial", "Level", Variant::from(level));

    call(path, PROPERTIES, "Set", &args)
}

async fn next_reply(client: &mut MessageStream) -> Result<Message> {
    loop {
        let msg = client.try_next().await?.unwrap();
        // The `ObjectManager` sends signals.
        if msg.message_type() != Type::Signal {
            return Ok(msg);
        }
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
