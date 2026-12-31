use std::{
    collections::HashMap,
    io,
    num::NonZeroU32,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use futures_util::{FutureExt, StreamExt, TryStreamExt, join, poll, try_join};
use ntest::timeout;
use serde::Serialize;
use test_log::test;
use zruntime::sync::Event;

use super::{Interface, InterfaceRef, SignalEmitter};
#[cfg(feature = "object-manager")]
use super::{Records, Scope};
#[cfg(feature = "object-manager")]
use crate::ObjectPath;
use crate::{
    Connection, Error, Guid, Message, MessageStream, ObjectServer, Result, Variant,
    connection::{Builder, socket::Channel},
    fdo,
    message::{Flags, Type},
    names::InterfaceName,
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
        let (service, mut client) = connect(&runtime, |builder| {
            #[cfg(feature = "object-manager")]
            let builder = builder.serve_at("/", fdo::ObjectManager);

            builder.serve_at(PATH, Dial(0))
        })
        .await;
        let server = service.object_server();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        for call in [
            call(PATH, PROPERTIES, "Get", &("org.zbus.Dial", "Level")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Dial"),
            set(PATH, 1),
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

/// The getters and setters of properties can use the object server.
#[test]
#[timeout(15000)]
fn properties_can_use_the_object_server() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Nesting);
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        // The signals of an `ObjectManager` have the properties of the new objects.
        #[cfg(feature = "object-manager")]
        server.at("/", fdo::ObjectManager).await.unwrap();
        server.at("/org/zbus/Other", Nesting).await.unwrap();

        let value = Variant::from(1u32);
        for call in [
            call(PATH, PROPERTIES, "Get", &("org.zbus.Nesting", "Value")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Nesting"),
            call(
                PATH,
                PROPERTIES,
                "Set",
                &("org.zbus.Nesting", "Value", value),
            ),
            #[cfg(feature = "object-manager")]
            call("/", OBJECT_MANAGER, "GetManagedObjects", &()),
        ] {
            let serial = call.primary_header().serial_num();
            Connection::from(&client).send(&call).await.unwrap();
            assert_eq!(answered(&mut client).await.unwrap(), serial);
        }
    });
}

/// A `PropertiesChanged` signal only follows a setter if its interface still serves the object. A
/// client would otherwise mistake the old interface's value for the new one.
#[test]
#[timeout(15000)]
fn replaced_interfaces_send_no_property_changes() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at_fallback(PATH, Dial(0));
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();

        for (path, level) in [(PATH, 1), (CHILD_PATH, 2)] {
            serve(&set(path, level), &service).await;
            let expected = format!("{path} changed with level {level}");
            assert_eq!(signals(&mut client).await, [expected]);
        }

        // The interface is replaced while the call waits for it.
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();
        let call = set(PATH, 3);
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(server.remove::<Dial, _>(PATH).await.unwrap());
            assert!(server.at(PATH, Clock).await.unwrap().is_none());
        }
        serving.await;
        assert!(signals(&mut client).await.is_empty());

        // The setter replaces its interface itself. It can still signal the level of the new one.
        serve(&set(PATH, 4), &service).await;
        assert_eq!(
            signals(&mut client).await,
            [format!("{PATH} changed with level 4")]
        );
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        assert_eq!(dial.get().await.0, 4);

        // The interface is unregistered while the signal waits for its turn.
        let call = set(PATH, 5);
        let mut removing = pin!(server.remove::<Dial, _>(PATH));
        let mut serving = pin!(serve(&call, &service));
        {
            let _turn = server.turn().await;
            assert!(poll!(removing.as_mut()).is_pending());
            assert!(poll!(serving.as_mut()).is_pending());
        }
        let (removed, ()) = join!(removing, serving);
        assert!(removed.unwrap());
        assert_eq!(dial.get().await.0, 5);
        assert!(signals(&mut client).await.is_empty());
    });
}

/// A signal about a property waits for nothing but its turn. A later one could otherwise overtake
/// it, and a client would end up with the older value.
#[test]
#[timeout(15000)]
fn property_changes_are_signalled_in_their_order() {
    under_every_runtime(|runtime| async move {
        for blocked in [
            "PropertiesChanged",
            #[cfg(feature = "object-manager")]
            "InterfacesRemoved",
        ] {
            let configure = |builder: Builder<'static>| {
                #[cfg(feature = "object-manager")]
                let builder = builder.serve_at("/", fdo::ObjectManager);

                builder
                    .serve_at(PATH, Slider(0.into()))
                    .serve_at(CHILD_PATH, InTurn)
            };
            let (service, unread) = with_full_socket(&runtime, configure).await;
            let server = service.object_server();
            let iface = server.interface::<_, Slider>(PATH).await.unwrap();
            let call = set(PATH, 1);

            let mut setting = pin!(serve(&call, &service));
            let mut sending = pin!(async {
                match blocked {
                    "PropertiesChanged" => emit_level(0, &service).await.unwrap(),
                    _ => _ = server.remove::<InTurn, _>(CHILD_PATH).await.unwrap(),
                }
            });
            {
                let _locked = iface.get_mut().await;
                assert!(poll!(setting.as_mut()).is_pending());
                // This waits for the socket.
                assert!(poll!(sending.as_mut()).is_pending());
            }
            // The setter runs. Its signal waits, and so does the one after it.
            assert!(poll!(setting.as_mut()).is_pending());
            let slider = iface.get().await;
            assert_eq!(slider.0.swap(2, Ordering::Relaxed), 1);
            let mut changing = pin!(slider.level_changed(iface.signal_emitter()));
            assert!(poll!(changing.as_mut()).is_pending());

            let mut client = read_by_client(unread, &runtime).await;
            let (result, (), ()) = join!(changing, setting, sending);
            result.unwrap();
            let signals = signals(&mut client).await;
            assert_eq!(
                signals[signals.len() - 2..],
                [1, 2].map(|level| format!("{PATH} changed with level {level}"))
            );
        }
    });
}

/// While a call waits to read a property, another interface can take the place of the one that it
/// waits for. The reply then has the value of that other one.
#[test]
#[timeout(15000)]
fn properties_come_from_the_interface_that_is_there_in_the_end() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at_fallback(PATH, Dial(0));
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();

        for call in [
            call(CHILD_PATH, PROPERTIES, "Get", &("org.zbus.Dial", "Level")),
            call(CHILD_PATH, PROPERTIES, "GetAll", &"org.zbus.Dial"),
        ] {
            for (change, expected) in [
                ("override the fallback", Some(1)),
                ("replace", Some(2)),
                ("unregister", None),
            ] {
                let iface = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
                let mut serving = pin!(serve(&call, &service));
                {
                    let _locked = iface.get_mut().await;
                    assert!(poll!(serving.as_mut()).is_pending());
                    match change {
                        "override the fallback" => {}
                        "replace" => _ = server.remove::<Dial, _>(CHILD_PATH).await.unwrap(),
                        _ => {
                            server.remove::<Dial, _>(CHILD_PATH).await.unwrap();
                            server.remove::<Dial, _>(PATH).await.unwrap();
                        }
                    }
                    if let Some(level) = expected {
                        server.at(CHILD_PATH, Dial(level)).await.unwrap();
                    }
                }
                serving.await;

                let reply = next_reply(&mut client).await.unwrap();
                let body = reply.body();
                let level = match (
                    reply.message_type(),
                    call.header().member().unwrap().as_str(),
                ) {
                    (Type::MethodReturn, "Get") => Some(body.deserialize().unwrap()),
                    (Type::MethodReturn, _) => {
                        let mut values: HashMap<&str, Variant<'_>> = body.deserialize().unwrap();
                        values.remove("Level")
                    }
                    _ => {
                        let error = "org.freedesktop.DBus.Error.UnknownObject";
                        assert_eq!(reply.header().error_name().unwrap(), error);
                        None
                    }
                };
                assert_eq!(level, expected.map(Variant::from), "{change}");
            }
            server.at_fallback(PATH, Dial(0)).await.unwrap();
        }
    });
}

/// A getter can replace its own interface. If it does so each time, its calls fail in the end. They
/// would otherwise go on forever.
#[test]
#[timeout(15000)]
fn getters_cannot_keep_replacing_their_own_interface() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(PATH, Fleeting);
        let (service, mut client) = connect(&runtime, configure).await;

        for call in [
            call(PATH, PROPERTIES, "Get", &("org.zbus.Fleeting", "Value")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Fleeting"),
        ] {
            serve(&call, &service).await;
            let reply = next_reply(&mut client).await.unwrap();
            assert_eq!(
                reply.header().error_name().unwrap(),
                "org.freedesktop.DBus.Error.Failed"
            );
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

        // The `ObjectManager` reads the property too, to signal its value.
        let mut registration = pin!(server.at("/org", fdo::ObjectManager));
        let mut serving = pin!(serve(&call, &service));
        let times_read = {
            let counter = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            assert!(poll!(serving.as_mut()).is_pending());

            counter.0.load(Ordering::Relaxed)
        };
        registration.await.unwrap();
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await.last().unwrap(),
            &format!("{PATH} with level {}", times_read + 2)
        );
    });
}

/// A new `ObjectManager` reports objects that were there before. A reply to `GetManagedObjects` can
/// already have their properties. So the call doesn't read these again.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn objects_stay_the_same_under_a_new_object_manager() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Counter::default())
                .serve_at(PATH, Spawning)
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let counter = server.interface::<_, Counter>(PATH).await.unwrap();
        let times_read = counter.get().await.0.load(Ordering::Relaxed);
        let last = server.interface::<_, Spawning>(PATH).await.unwrap();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        let mut serving = pin!(serve(&call, &service));
        let mut registration = pin!(server.at("/org", fdo::ObjectManager));
        {
            let _locked = last.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(poll!(registration.as_mut()).is_pending());
        }
        serving.await;
        registration.await.unwrap();
        assert_eq!(
            managed_objects(&mut client).await.last().unwrap(),
            &format!("{PATH} with level {}", times_read + 1)
        );
    });
}

/// `GetManagedObjects` reads the properties of a new object itself, even if the `ObjectManager` is
/// about to report that object. What the `ObjectManager` read before the call can be out of date.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn managed_objects_have_properties_from_after_the_call() {
    under_every_runtime(|runtime| async move {
        let configure =
            |builder: Builder<'static>| builder.serve_at(PATH, Dial(0)).serve_at(PATH, Spawning);
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        let other = server.interface::<_, Spawning>(PATH).await.unwrap();
        let mut registration = pin!(server.at("/", fdo::ObjectManager));
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = other.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            // No signal tells about this.
            dial.get_mut().await.0 = 1;
            assert!(poll!(serving.as_mut()).is_pending());
        }
        registration.await.unwrap();
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org", "/org/zbus", "/org/zbus/Test with level 1"]
        );
    });
}

/// The reply to `GetManagedObjects` has all objects that are there, along with their properties.
/// The signal about a new one can be yet to come. It never comes if the registration is cancelled.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn managed_objects_include_those_yet_to_be_signalled() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Dial(1))
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        let mut serving = pin!(serve(&call, &service));
        let mut registration = pin!(server.at(CHILD_PATH, Mirror));
        {
            let _locked = dial.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(poll!(registration.as_mut()).is_pending());
            // This one is cancelled.
            assert!(poll!(pin!(server.at("/org/zbus/Other", Mirror))).is_pending());
        }
        serving.await;
        registration.await.unwrap();
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/org",
                "/org/zbus",
                "/org/zbus/Other with level 1",
                "/org/zbus/Test with level 1",
                "/org/zbus/Test/Child with level 1",
            ]
        );
        assert_eq!(
            signals(&mut client).await,
            ["/org/zbus/Test/Child added with level 1"]
        );
    });
}

/// A message about an object has no older properties than the message before it, even if no signal
/// tells that these changed. Clients take the properties from the last message.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn later_messages_have_no_older_properties() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at(PATH, Blank)
                .serve_at(PATH, Dial(0))
                .serve_at(PATH, Spawning)
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());
        // The properties of these are read in this order.
        let first = server.interface::<_, Blank>(PATH).await.unwrap();
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        let last = server.interface::<_, Spawning>(PATH).await.unwrap();

        // The `ObjectManager` reads the level before the call does. The reply is sent first.
        let mut registration = pin!(server.at("/", fdo::ObjectManager));
        {
            let _locked = last.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            dial.get_mut().await.0 = 1;
        }
        serve(&call, &service).await;
        registration.await.unwrap();
        let objects = managed_objects(&mut client).await;
        assert_eq!(
            objects,
            ["/org", "/org/zbus", "/org/zbus/Test with level 1"]
        );
        assert_eq!(
            signals(&mut client).await,
            ["/org/zbus/Test added with level 1"]
        );

        // The call reads the level before the `ObjectManager` does. The signal is sent first.
        server.remove::<fdo::ObjectManager, _>("/").await.unwrap();
        let mut registration = pin!(server.at("/", fdo::ObjectManager));
        let mut serving = pin!(serve(&call, &service));
        {
            let _last = last.get_mut().await;
            {
                let _first = first.get_mut().await;
                assert!(poll!(registration.as_mut()).is_pending());
            }
            assert!(poll!(serving.as_mut()).is_pending());
            dial.get_mut().await.0 = 2;
        }
        registration.await.unwrap();
        assert_eq!(
            signals(&mut client).await.last().unwrap(),
            "/org/zbus/Test added with level 2"
        );
        dial.get_mut().await.0 = 3;
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org", "/org/zbus", "/org/zbus/Test with level 3"]
        );
    });
}

/// A property can change each time that a message reads it. This doesn't keep the message from
/// being sent. The message lacks the property in the end, as the value can be older than that of
/// another message.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn properties_that_change_with_each_read_are_left_out() {
    under_every_runtime(|runtime| async move {
        for is_signalled in [true, false] {
            let configure = |builder: Builder<'static>| {
                if is_signalled {
                    builder.serve_at(PATH, Restless(u8::MAX.into()))
                } else {
                    builder.serve_at(PATH, Contradicted::default())
                }
            };
            let (service, mut client) = connect(&runtime, configure).await;

            let server = service.object_server();
            server.at("/", fdo::ObjectManager).await.unwrap();
            assert_eq!(
                signals(&mut client).await.last().unwrap(),
                "/org/zbus/Test added with no level"
            );

            let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());
            serve(&call, &service).await;
            assert_eq!(
                managed_objects(&mut client).await,
                ["/org", "/org/zbus", "/org/zbus/Test with no level"]
            );
        }
    });
}

/// An `InterfacesAdded` signal can lack a property that kept changing. A reply to
/// `GetManagedObjects` after it still has the property if the call can read it.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn replies_can_have_what_signals_lack() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at("/A", Dial(1))
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let dial = server.interface::<_, Dial>("/A").await.unwrap();
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = dial.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            server.at("/B", Restless(10.into())).await.unwrap();
        }
        assert_eq!(
            signals(&mut client).await.last().unwrap(),
            "/B added with no level"
        );
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/A with level 1", "/B with level 0"]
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

/// The same goes for the signal of a setter.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn signals_of_setters_from_before_a_call_do_not_count() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at(PATH, Slider(0.into()))
                .serve_at(PATH, Spawning)
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        // The properties of these are read in this order.
        let slider = server.interface::<_, Slider>(PATH).await.unwrap();
        let last = server.interface::<_, Spawning>(PATH).await.unwrap();
        let set = set(PATH, 1);
        let call = call("/", OBJECT_MANAGER, "GetManagedObjects", &());

        let mut setting = pin!(serve(&set, &service));
        let mut serving = pin!(serve(&call, &service));
        {
            let _last = last.get_mut().await;
            {
                let _turn = server.turn().await;
                // The setter runs, and its signal waits for its turn.
                assert!(poll!(setting.as_mut()).is_pending());
                assert_eq!(slider.get().await.0.swap(2, Ordering::Relaxed), 1);
            }
            // The call reads the new level before the signal is sent.
            assert!(poll!(serving.as_mut()).is_pending());
            setting.await;
        }
        serving.await;
        // The reply to the call that set the level.
        next_reply(&mut client).await.unwrap();
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org", "/org/zbus", "/org/zbus/Test with level 2"]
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

            assert!(poll!(pin!(server.remove::<Dial, _>("/A/B"))).is_pending());
            // This leaves the object to the fallback.
            assert!(poll!(pin!(server.remove::<Dial, _>("/A/B/C/D"))).is_pending());

            // These don't even get their turn. So nothing changes.
            let _turn = server.turn().await;
            assert!(poll!(pin!(server.at("/F", Dial(6)))).is_pending());
            assert!(poll!(pin!(server.remove::<Dial, _>("/A"))).is_pending());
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
            ]
        );
    });
}

/// Clients can get a signal even if its sending is cancelled. So a message in the making has no
/// older properties than such a signal.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn cancelled_signals_can_still_arrive() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at(PATH, Blank)
                .serve_at(PATH, Dial(0))
                .serve_at(PATH, Spawning)
        };
        // Whoever sends a message waits.
        let (service, unread) = with_full_socket(&runtime, configure).await;
        let server = service.object_server();
        let call = call("/org/zbus", OBJECT_MANAGER, "GetManagedObjects", &());
        // The properties of these are read in this order.
        let first = server.interface::<_, Blank>(PATH).await.unwrap();
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        let last = server.interface::<_, Spawning>(PATH).await.unwrap();

        let mut registration = Box::pin(server.at("/org/zbus", fdo::ObjectManager));
        let mut serving = pin!(serve(&call, &service));
        {
            let _last = last.get_mut().await;
            {
                let _first = first.get_mut().await;
                assert!(poll!(registration.as_mut()).is_pending());
            }
            // This reads the level before the `ObjectManager` does.
            assert!(poll!(serving.as_mut()).is_pending());
            dial.get_mut().await.0 = 1;
        }
        // The signal about the object has the new level. Its sending is cancelled.
        assert!(poll!(registration).is_pending());

        let mut client = read_by_client(unread, &runtime).await;
        let ((), objects) = join!(serving, managed_objects(&mut client));
        assert_eq!(objects, ["/org/zbus/Test with level 1"]);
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
        let record = service.object_server().records.start(dial_scope());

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

/// If another message about an object had other properties, a message has to read them again. It
/// can't tell which ones are newer. So it leaves out its own if it can't read them again.
#[cfg(feature = "object-manager")]
#[test]
fn properties_that_differ_from_those_of_another_message_are_read_again() {
    let records = Records::default();
    let record = records.start(dial_scope());
    for (others, is_outdated) in [
        (vec![], false),
        (vec![0, 0], false),
        (vec![1], true),
        (vec![1, 1], true),
        (vec![0, 1], true),
        // The first of these can be newer than the second.
        (vec![1, 0], true),
    ] {
        for level in &others {
            records.managed_objects(&dial_with(*level));
        }
        let mut objects = dial_with(0);
        let outdated = record.apply_to(&mut objects);
        assert_eq!(!outdated.is_empty(), is_outdated, "{others:?}");
        assert_eq!(objects != dial_with(0), is_outdated, "{others:?}");
    }
}

/// The turn of a message about objects lasts until it's sent. A signal could otherwise come before
/// a reply to `GetManagedObjects` that doesn't agree with it. The objects don't change meanwhile
/// either.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn turns_last_until_the_message_is_sent() {
    let get_managed_objects = &call("/", OBJECT_MANAGER, "GetManagedObjects", &());
    let set = &set(PATH, 1);
    under_every_runtime(|runtime| async move {
        for message in [
            "PropertiesChanged",
            "PropertiesChanged of a setter",
            "InterfacesAdded",
            "InterfacesRemoved",
            "reply",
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
            let other = "/org/zbus/Other";
            assert!(poll!(pin!(server.at(other, InTurn))).is_pending());
            assert!(server.interface::<_, InTurn>(other).await.is_err());
        }
    });
}

/// An `InterfacesAdded` signal only depends on what is sent about the interfaces that it's about.
#[cfg(feature = "object-manager")]
#[test]
fn new_objects_do_not_depend_on_their_other_interfaces() {
    let records = Records::default();
    let record = records.start(Scope::Interfaces(
        PATH.try_into().unwrap(),
        vec![InTurn::name()],
    ));
    let path = ObjectPath::try_from(PATH).unwrap();
    records.managed_objects(&dial_with(1));
    records.interface_removed(&path, &Dial::name());

    let mut objects = dial_with(0);
    assert!(record.apply_to(&mut objects).is_empty());
    assert_eq!(objects, dial_with(0));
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

/// While the registration of an object waits for an interface, whoever holds that interface can
/// register and unregister objects. The `ObjectManager` then only reports what is still there.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn objects_can_change_while_a_registration_waits_for_an_interface() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at_fallback(PATH, Dial(0));
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();

        // The interface is replaced while the `ObjectManager` reads its properties.
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();
        let mut registration = pin!(server.at("/", fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            server.at("/org/zbus/Other", Dial(1)).await.unwrap();
            assert!(server.remove::<Dial, _>(PATH).await.unwrap());
            server.at_fallback(PATH, Dial(2)).await.unwrap();
        }
        assert!(registration.await.unwrap().is_none());
        assert_eq!(
            signals(&mut client).await,
            [
                "/org added",
                "/org/zbus added",
                "/org/zbus/Other added with level 1",
                "/org/zbus/Test removed",
                "/org/zbus/Test added with level 2",
            ]
        );

        // The interface also serves the new object. That object goes away meanwhile.
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();
        let mut registration = pin!(server.at(CHILD_PATH, InTurn));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            assert!(server.remove::<InTurn, _>(CHILD_PATH).await.unwrap());
        }
        assert!(registration.await.unwrap().is_none());
        assert_eq!(
            signals(&mut client).await,
            [format!("{CHILD_PATH} removed")]
        );

        // The `ObjectManager` goes away meanwhile.
        let mut registration = pin!(server.at(CHILD_PATH, InTurn));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            assert!(!server.remove::<fdo::ObjectManager, _>("/").await.unwrap());
        }
        assert!(registration.await.unwrap().is_none());
        assert!(signals(&mut client).await.is_empty());

        // The `ObjectManager` is replaced meanwhile. Only the new one reports the object.
        server.at("/", fdo::ObjectManager).await.unwrap();
        signals(&mut client).await;
        let other = "/org/zbus/Test/Other";
        let mut registration = pin!(server.at(other, InTurn));
        let mut replacement = pin!(server.at("/", fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            assert!(!server.remove::<fdo::ObjectManager, _>("/").await.unwrap());
            assert!(poll!(replacement.as_mut()).is_pending());
        }
        try_join!(registration, replacement).unwrap();
        let mut signals = signals(&mut client).await;
        signals.retain(|signal| signal.starts_with(other));
        assert_eq!(signals, [format!("{other} added with level 2")]);
    });
}

/// A new `ObjectManager` also reports the objects without interfaces, such as the parents of
/// others, unless they go away before their turn.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn objects_without_interfaces_are_reported_if_they_stay() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| builder.serve_at(CHILD_PATH, Dial(0));
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let staying = "/org/zbus/Test/Child/A/B";
        let leaving = "/org/zbus/Test/Child/A/B/C/D";
        server.at(staying, InTurn).await.unwrap();
        server.at(leaving, InTurn).await.unwrap();

        let iface = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            // Its parent goes away with it.
            assert!(server.remove::<InTurn, _>(leaving).await.unwrap());
        }
        assert!(registration.await.unwrap().is_none());
        assert_eq!(
            signals(&mut client).await,
            [
                "/org/zbus/Test/Child/A/B/C/D removed",
                "/org/zbus/Test/Child added with level 0",
                "/org/zbus/Test/Child/A added",
                "/org/zbus/Test/Child/A/B added",
            ]
        );
    });
}

/// An `InterfacesAdded` signal agrees with the `PropertiesChanged` signals before it. Clients may
/// ignore these.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn new_objects_have_earlier_property_changes() {
    under_every_runtime(|runtime| async move {
        let configure =
            |builder: Builder<'static>| builder.serve_at(PATH, Dial(0)).serve_at(PATH, Spawning);
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        let other = server.interface::<_, Spawning>(PATH).await.unwrap();
        let emitter = dial.signal_emitter();

        for (change, signalled, reported) in [
            ("a call", "level 1", "level 1"),
            ("the program", "level 2", "level 2"),
            ("the program without an emitter", "level 3", "level 3"),
            ("a call that only invalidates", "no level", "level 4"),
        ] {
            if change == "a call that only invalidates" {
                server.remove::<Dial, _>(PATH).await.unwrap();
                server.at(PATH, Gauge(0)).await.unwrap();
            }
            // The `ObjectManager` reads the level of the object. It then waits for the other
            // interface.
            let mut registration = pin!(server.at("/", fdo::ObjectManager));
            {
                let _locked = other.get_mut().await;
                assert!(poll!(registration.as_mut()).is_pending());
                match change {
                    "a call" => serve(&set(PATH, 1), &service).await,
                    "the program" => {
                        dial.get_mut().await.0 = 2;
                        dial.get().await.level_changed(emitter).await.unwrap();
                    }
                    "the program without an emitter" => emit_level(3, &service).await.unwrap(),
                    _ => serve(&set(PATH, 4), &service).await,
                }
            }
            registration.await.unwrap();
            assert_eq!(
                signals(&mut client).await,
                [
                    "/org added".to_owned(),
                    "/org/zbus added".to_owned(),
                    format!("{PATH} changed with {signalled}"),
                    format!("{PATH} added with {reported}"),
                ]
            );
            server.remove::<fdo::ObjectManager, _>("/").await.unwrap();
        }
    });
}

/// If another interface takes the place of a new one before its registration is through, the
/// registration doesn't wait for that other one. Whoever registers the new one can hold it.
#[cfg(feature = "object-manager")]
#[test]
#[timeout(15000)]
fn registrations_do_not_wait_for_replacements() {
    under_every_runtime(|runtime| async move {
        let configure = |builder: Builder<'static>| {
            builder
                .serve_at("/", fdo::ObjectManager)
                .serve_at_fallback(PATH, Dial(0))
                .serve_at_fallback(PATH, Spawning)
        };
        let (service, mut client) = connect(&runtime, configure).await;
        let server = service.object_server();
        let fallback = server.interface::<_, Dial>(PATH).await.unwrap();
        let other = server.interface::<_, Spawning>(PATH).await.unwrap();
        signals(&mut client).await;

        let _held = fallback.get_mut().await;
        let mut registration = pin!(server.at(CHILD_PATH, Gauge(1)));
        let mut removal = pin!(server.remove::<Gauge, _>(CHILD_PATH));
        {
            let _locked = other.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            // The registration has to read the level again.
            serve(&set(CHILD_PATH, 2), &service).await;
            // Without this, the object would be gone along with its interface.
            server.at(CHILD_PATH, InTurn).await.unwrap();
            assert!(poll!(removal.as_mut()).is_pending());
        }
        registration.await.unwrap();
        assert_eq!(
            signals(&mut client).await,
            [
                format!("{CHILD_PATH} changed with no level"),
                format!("{CHILD_PATH} added"),
                // Without the replaced interface.
                format!("{CHILD_PATH} added"),
            ]
        );
    });
}

/// Nobody drops an interface during their turn. So its `Drop` can use the object server.
#[test]
#[timeout(15000)]
fn interfaces_are_dropped_after_the_turn() {
    under_every_runtime(|runtime| async move {
        let (service, _client) = connect(&runtime, |builder| builder).await;
        let server = service.object_server();
        let drops = Arc::new(AtomicU8::new(0));
        let leaving = || Leaving(server.clone(), drops.clone());

        server.at(PATH, leaving()).await.unwrap();
        server.remove::<Leaving, _>(PATH).await.unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        // The registration of an `ObjectManager` has the last reference to the interface.
        #[cfg(feature = "object-manager")]
        {
            server.at(PATH, Dial(0)).await.unwrap();
            server.at(PATH, leaving()).await.unwrap();
            let dial = server.interface::<_, Dial>(PATH).await.unwrap();
            let mut registration = pin!(server.at("/", fdo::ObjectManager));
            {
                let _locked = dial.get_mut().await;
                assert!(poll!(registration.as_mut()).is_pending());
                server.remove::<Leaving, _>(PATH).await.unwrap();
                assert_eq!(drops.load(Ordering::Relaxed), 1);
            }
            registration.await.unwrap();
            assert_eq!(drops.load(Ordering::Relaxed), 2);
        }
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

/// An interface without anything.
#[cfg(feature = "object-manager")]
struct Blank;

#[cfg(feature = "object-manager")]
#[crate::interface(name = "org.zbus.Blank")]
impl Blank {}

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

/// An interface of the same name as [`Dial`]. Others can read its level while a call sets it.
struct Slider(AtomicU8);

#[crate::interface(name = "org.zbus.Dial")]
impl Slider {
    #[zbus(property)]
    fn level(&self) -> u8 {
        self.0.load(Ordering::Relaxed)
    }

    #[zbus(property)]
    fn set_level(&self, level: u8) {
        self.0.store(level, Ordering::Relaxed);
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

/// An interface of the same name as [`Dial`]. Its level is that of the one at [`PATH`]. So its
/// getter waits while that one is locked.
#[cfg(feature = "object-manager")]
struct Mirror;

#[cfg(feature = "object-manager")]
#[crate::interface(name = "org.zbus.Dial")]
impl Mirror {
    #[zbus(property)]
    async fn level(&self, #[zbus(object_server)] server: &ObjectServer) -> fdo::Result<u8> {
        let dial = server.interface::<_, Dial>(PATH).await?;
        let dial = dial.get().await;

        Ok(dial.0)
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

/// An interface of the same name as [`Dial`]. Whenever its level is read, it changes without a
/// signal, and other messages have the new level.
#[cfg(feature = "object-manager")]
#[derive(Default)]
struct Contradicted(AtomicU8);

#[cfg(feature = "object-manager")]
#[crate::interface(name = "org.zbus.Dial")]
impl Contradicted {
    #[zbus(property)]
    fn level(&self, #[zbus(object_server)] server: &ObjectServer) -> u8 {
        let level = self.0.fetch_add(1, Ordering::Relaxed);
        let properties = HashMap::from([("Level".to_owned(), (level + 1).into())]);
        let path = ObjectPath::try_from(PATH).unwrap();
        server.records.managed_objects(&dial_with(level + 1));
        server
            .records
            .interface_reported(&path, &Dial::name(), Some(&properties));

        level
    }
}

/// An interface of the same name as [`Dial`]. Setting its property replaces it with one.
struct Clock;

#[crate::interface(name = "org.zbus.Dial")]
impl Clock {
    #[zbus(property)]
    fn level(&self) -> u8 {
        0
    }

    #[zbus(property)]
    async fn set_level(
        &mut self,
        level: u8,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        server.remove::<Self, _>(emitter.path()).await?;
        server.at(emitter.path(), Dial(level)).await?;

        Ok(Dial(level).level_changed(&emitter).await?)
    }
}

/// An interface whose property uses the object server.
struct Nesting;

#[crate::interface(name = "org.zbus.Nesting")]
impl Nesting {
    #[zbus(property)]
    async fn value(&self, #[zbus(object_server)] server: &ObjectServer) -> fdo::Result<u32> {
        server.at(CHILD_PATH, InTurn).await?;
        server.interface::<_, InTurn>(CHILD_PATH).await?;
        server.remove::<InTurn, _>(CHILD_PATH).await?;

        Ok(1)
    }

    #[zbus(property)]
    async fn set_value(
        &mut self,
        _value: u32,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<()> {
        self.value(server).await.map(|_| ())
    }
}

/// An interface whose getter replaces it with another one of the same type.
struct Fleeting;

#[crate::interface(name = "org.zbus.Fleeting")]
impl Fleeting {
    #[zbus(property)]
    async fn value(&self, #[zbus(object_server)] server: &ObjectServer) -> fdo::Result<u32> {
        server.remove::<Self, _>(PATH).await?;
        server.at(PATH, Self).await?;

        Ok(1)
    }
}

/// An interface that counts how often it's dropped while nobody has a turn.
struct Leaving(ObjectServer, Arc<AtomicU8>);

#[crate::interface(name = "org.zbus.Leaving")]
impl Leaving {}

impl Drop for Leaving {
    fn drop(&mut self) {
        if self.0.turn().now_or_never().is_some() {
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
    let iface = server.interface_at(path, name).unwrap();

    server
        .dispatch_call_to_iface(iface.instance, service, call, &hdr)
        .await
        .unwrap();
}

/// The signals that `client` has yet to read, each as a description of what it tells about which
/// object.
async fn signals(client: &mut MessageStream) -> Vec<String> {
    let ping = call(PATH, "org.freedesktop.DBus.Peer", "Ping", &());
    let serial = ping.primary_header().serial_num();
    Connection::from(&*client).send(&ping).await.unwrap();
    let mut signals = Vec::new();
    loop {
        let msg = client.try_next().await.unwrap().unwrap();
        let hdr = msg.header();
        if hdr.reply_serial() == Some(serial) {
            return signals;
        }
        if msg.message_type() != Type::Signal {
            continue;
        }
        let body = msg.body();
        signals.push(match hdr.member().unwrap().as_str() {
            #[cfg(feature = "object-manager")]
            "InterfacesAdded" => {
                let (path, interfaces): (ObjectPath<'_>, HashMap<_, _>) =
                    body.deserialize().unwrap();
                format!("{path} added{}", with_level(&interfaces))
            }
            #[cfg(feature = "object-manager")]
            "InterfacesRemoved" => {
                let (path, _): (ObjectPath<'_>, Vec<InterfaceName<'_>>) =
                    body.deserialize().unwrap();
                format!("{path} removed")
            }
            "PropertiesChanged" => {
                let (interface, properties, _): (_, _, Vec<&str>) = body.deserialize().unwrap();
                let level = with_level(&HashMap::from([(interface, properties)]));
                format!("{} changed{level}", hdr.path().unwrap())
            }
            member => format!("{} sent `{member}`", hdr.path().unwrap()),
        });
    }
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

/// What a message about the [`Dial`] at [`PATH`] depends on.
#[cfg(feature = "object-manager")]
fn dial_scope() -> Scope {
    Scope::Interfaces(PATH.try_into().unwrap(), vec![Dial::name()])
}

/// Emit a signal that the level of the [`Dial`] at [`PATH`] is `level`, without its emitter.
async fn emit_level(level: u8, service: &Connection) -> Result<()> {
    let changed = HashMap::from([("Level", Variant::from(level))]);
    let args = ("org.zbus.Dial", changed, &[] as &[&str]);

    service
        .emit_signal(None::<()>, PATH, PROPERTIES, "PropertiesChanged", &args)
        .await
}

/// A call that sets the level of the [`Dial`] at `path`.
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
