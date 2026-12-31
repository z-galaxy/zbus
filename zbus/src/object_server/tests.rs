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

use super::{Interface, Records, Scope, SignalEmitter};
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
            call(PATH, PROPERTIES, "Get", &("org.zbus.Dial", "Level")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Dial"),
            set(PATH, 1),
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

/// The getters and setters of properties can use the object server.
#[test]
#[timeout(15000)]
fn properties_can_use_the_object_server() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, Nesting).await.unwrap();
        // The signals of an `ObjectManager` have the properties of the new objects.
        server.at("/", fdo::ObjectManager).await.unwrap();
        server.at("/org/zbus/Other", Nesting).await.unwrap();

        let value = Value::from(1u32);
        for call in [
            call(PATH, PROPERTIES, "Get", &("org.zbus.Nesting", "Value")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Nesting"),
            call(
                PATH,
                PROPERTIES,
                "Set",
                &("org.zbus.Nesting", "Value", value),
            ),
            call("/", OBJECT_MANAGER, "GetManagedObjects", &()),
        ] {
            let serial = call.primary_header().serial_num();
            Connection::from(&client).send(&call).await.unwrap();
            assert_eq!(answered(&mut client).await, serial);
        }
    });
}

/// A `PropertiesChanged` signal only follows a setter if its interface still serves the object. A
/// client would otherwise mistake the old interface's value for the new one.
#[test]
#[timeout(15000)]
fn replaced_interfaces_send_no_property_changes() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, Dial(0)).await.unwrap();

        serve(&set(PATH, 1), &service).await;
        assert_eq!(
            signals(&mut client).await,
            [format!("{PATH} changed with level 1")]
        );

        // The interface is replaced while the call waits for it.
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();
        let call = set(PATH, 2);
        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(server.remove::<Dial, _>(PATH).await.unwrap());
            assert!(server.at(PATH, Clock).await.unwrap());
        }
        serving.await;
        assert!(signals(&mut client).await.is_empty());

        // The setter replaces its interface itself. It can still signal the level of the new one.
        serve(&set(PATH, 3), &service).await;
        assert_eq!(
            signals(&mut client).await,
            [format!("{PATH} changed with level 3")]
        );
        let dial = server.interface::<_, Dial>(PATH).await.unwrap();
        assert_eq!(dial.get().await.0, 3);

        // The interface is unregistered while the signal waits for its turn.
        let call = set(PATH, 4);
        let mut removing = pin!(server.remove::<Dial, _>(PATH));
        let mut serving = pin!(serve(&call, &service));
        {
            let _turn = server.turn().await;
            assert!(poll!(removing.as_mut()).is_pending());
            assert!(poll!(serving.as_mut()).is_pending());
        }
        let (removed, ()) = join!(removing, serving);
        assert!(removed.unwrap());
        assert_eq!(dial.get().await.0, 4);
        assert!(signals(&mut client).await.is_empty());
    });
}

/// A signal about a property waits for nothing but its turn. A later one could otherwise overtake
/// it, and a client would end up with the older value.
#[test]
#[timeout(15000)]
fn property_changes_are_signalled_in_their_order() {
    block_on(async {
        for blocked in ["PropertiesChanged", "InterfacesRemoved"] {
            let configure = |builder: Builder<'static>| {
                let builder = builder.serve_at("/", fdo::ObjectManager).unwrap();
                let builder = builder.serve_at(PATH, Slider(0.into())).unwrap();

                builder.serve_at(CHILD_PATH, Empty).unwrap()
            };
            let (service, unread) = with_full_socket(configure).await;
            let server = service.object_server();
            let iface = server.interface::<_, Slider>(PATH).await.unwrap();
            let call = set(PATH, 1);

            let mut setting = pin!(serve(&call, &service));
            let mut sending = pin!(async {
                match blocked {
                    "PropertiesChanged" => emit_level(0, &service).await.unwrap(),
                    _ => _ = server.remove::<Empty, _>(CHILD_PATH).await.unwrap(),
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

            let mut client = read_by_client(unread).await;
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

/// While a call waits to read a property, another interface can take the place of the one that it
/// waits for. The reply then has the value of that other one.
#[test]
#[timeout(15000)]
fn properties_come_from_the_interface_that_is_there_in_the_end() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();

        for call in [
            call(PATH, PROPERTIES, "Get", &("org.zbus.Dial", "Level")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Dial"),
        ] {
            for (change, expected) in [("replace", Some(1)), ("unregister", None)] {
                server.at(PATH, Dial(0)).await.unwrap();
                let iface = server.interface::<_, Dial>(PATH).await.unwrap();
                let mut serving = pin!(serve(&call, &service));
                {
                    let _locked = iface.get_mut().await;
                    assert!(poll!(serving.as_mut()).is_pending());
                    server.remove::<Dial, _>(PATH).await.unwrap();
                    if let Some(level) = expected {
                        server.at(PATH, Dial(level)).await.unwrap();
                    }
                }
                serving.await;

                let reply = next_reply(&mut client).await;
                let body = reply.body();
                let level = match (
                    reply.message_type(),
                    call.header().member().unwrap().as_str(),
                ) {
                    (Type::MethodReturn, "Get") => Some(body.deserialize().unwrap()),
                    (Type::MethodReturn, _) => {
                        let mut values: HashMap<&str, Value<'_>> = body.deserialize().unwrap();
                        values.remove("Level")
                    }
                    _ => {
                        let error = "org.freedesktop.DBus.Error.UnknownObject";
                        assert_eq!(reply.header().error_name().unwrap(), error);
                        None
                    }
                };
                assert_eq!(level, expected.map(Value::from), "{change}");
                if expected.is_some() {
                    server.remove::<Dial, _>(PATH).await.unwrap();
                }
            }
        }
    });
}

/// A getter can replace its own interface. If it does so each time, its calls fail in the end. They
/// would otherwise go on forever.
#[test]
#[timeout(15000)]
fn getters_cannot_keep_replacing_their_own_interface() {
    block_on(async {
        let (service, mut client) = connect().await;
        service.object_server().at(PATH, Fleeting).await.unwrap();

        for call in [
            call(PATH, PROPERTIES, "Get", &("org.zbus.Fleeting", "Value")),
            call(PATH, PROPERTIES, "GetAll", &"org.zbus.Fleeting"),
        ] {
            serve(&call, &service).await;
            let reply = next_reply(&mut client).await;
            assert_eq!(
                reply.header().error_name().unwrap(),
                "org.freedesktop.DBus.Error.Failed"
            );
        }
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

        // The `ObjectManager` reads the property too, to signal its value.
        let mut registration = pin!(server.at("/", fdo::ObjectManager));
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
            managed_objects(&mut client).await,
            [format!("{CHILD_PATH} with level {}", times_read + 2)]
        );
    });
}

/// A new `ObjectManager` reports objects that were there before. A reply to `GetManagedObjects` can
/// already have their properties. So the call doesn't read these again.
#[test]
#[timeout(15000)]
fn objects_stay_the_same_under_a_new_object_manager() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Counter::default()).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();
        let counter = server.interface::<_, Counter>(CHILD_PATH).await.unwrap();
        let times_read = counter.get().await.0.load(Ordering::Relaxed);
        let last = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

        let mut serving = pin!(serve(&call, &service));
        let mut registration = pin!(server.at("/", fdo::ObjectManager));
        {
            let _locked = last.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(poll!(registration.as_mut()).is_pending());
        }
        serving.await;
        registration.await.unwrap();
        assert_eq!(
            managed_objects(&mut client).await,
            [format!("{CHILD_PATH} with level {}", times_read + 1)]
        );
    });
}

/// `GetManagedObjects` reads the properties of a new object itself, even if the `ObjectManager` is
/// about to report that object. What the `ObjectManager` read before the call can be out of date.
#[test]
#[timeout(15000)]
fn managed_objects_have_properties_from_after_the_call() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let other = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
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
            ["/org/zbus/Test/Child with level 1"]
        );
    });
}

/// The reply to `GetManagedObjects` has all objects that are there, along with their properties.
/// The signal about a new one can be yet to come. It never comes if the registration is cancelled.
#[test]
#[timeout(15000)]
fn managed_objects_include_those_yet_to_be_signalled() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Dial(1)).await.unwrap();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

        let mut serving = pin!(serve(&call, &service));
        let mut registration = pin!(server.at("/org/zbus/Test/Other", Mirror));
        {
            let _locked = dial.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            assert!(poll!(registration.as_mut()).is_pending());
            // This one is cancelled.
            assert!(poll!(pin!(server.at("/org/zbus/Test/Third", Mirror))).is_pending());
        }
        serving.await;
        registration.await.unwrap();
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/org/zbus/Test/Child with level 1",
                "/org/zbus/Test/Other with level 1",
                "/org/zbus/Test/Third with level 1",
            ]
        );
        assert_eq!(
            signals(&mut client).await,
            ["/org/zbus/Test/Other added with level 1"]
        );
    });
}

/// A message about an object has no older properties than the message before it, even if no signal
/// tells that these changed. Clients take the properties from the last message.
#[test]
#[timeout(15000)]
fn later_messages_have_no_older_properties() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());
        // The properties of these are read in this order.
        server.at(CHILD_PATH, Blank).await.unwrap();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();
        let first = server.interface::<_, Blank>(CHILD_PATH).await.unwrap();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let last = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();

        // The `ObjectManager` reads the level before the call does. The reply is sent first.
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        {
            let _locked = last.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            dial.get_mut().await.0 = 1;
        }
        serve(&call, &service).await;
        registration.await.unwrap();
        let objects = managed_objects(&mut client).await;
        assert_eq!(objects, ["/org/zbus/Test/Child with level 1"]);
        assert_eq!(
            signals(&mut client).await,
            ["/org/zbus/Test/Child added with level 1"]
        );

        // The call reads the level before the `ObjectManager` does. The signal is sent first.
        server.remove::<fdo::ObjectManager, _>(PATH).await.unwrap();
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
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
            signals(&mut client).await,
            ["/org/zbus/Test/Child added with level 2"]
        );
        dial.get_mut().await.0 = 3;
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org/zbus/Test/Child with level 3"]
        );
    });
}

/// A property can change each time that a message reads it. This doesn't keep the message from
/// being sent. The message lacks the property in the end, as the value can be older than that of
/// another message.
#[test]
#[timeout(15000)]
fn properties_that_change_with_each_read_are_left_out() {
    block_on(async {
        for is_signalled in [true, false] {
            let (service, mut client) = connect().await;
            let server = service.object_server();
            if is_signalled {
                server
                    .at(CHILD_PATH, Restless(u8::MAX.into()))
                    .await
                    .unwrap();
            } else {
                server
                    .at(CHILD_PATH, Contradicted::default())
                    .await
                    .unwrap();
            }

            server.at(PATH, fdo::ObjectManager).await.unwrap();
            assert_eq!(
                signals(&mut client).await.last().unwrap(),
                "/org/zbus/Test/Child added with no level"
            );

            let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());
            serve(&call, &service).await;
            assert_eq!(
                managed_objects(&mut client).await,
                ["/org/zbus/Test/Child with no level"]
            );
        }
    });
}

/// An `InterfacesAdded` signal can lack a property that kept changing. A reply to
/// `GetManagedObjects` after it still has the property if the call can read it.
#[test]
#[timeout(15000)]
fn replies_can_have_what_signals_lack() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Dial(1)).await.unwrap();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

        let mut serving = pin!(serve(&call, &service));
        {
            let _locked = dial.get_mut().await;
            assert!(poll!(serving.as_mut()).is_pending());
            server
                .at("/org/zbus/Test/Other", Restless(10.into()))
                .await
                .unwrap();
        }
        assert_eq!(
            signals(&mut client).await.last().unwrap(),
            "/org/zbus/Test/Other added with no level"
        );
        serving.await;
        assert_eq!(
            managed_objects(&mut client).await,
            [
                "/org/zbus/Test/Child with level 1",
                "/org/zbus/Test/Other with level 0"
            ]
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

/// The same goes for the signal of a setter.
#[test]
#[timeout(15000)]
fn signals_of_setters_from_before_a_call_do_not_count() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(PATH, fdo::ObjectManager).await.unwrap();
        server.at(CHILD_PATH, Slider(0.into())).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();
        // The properties of these are read in this order.
        let slider = server.interface::<_, Slider>(CHILD_PATH).await.unwrap();
        let last = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();
        let set = set(CHILD_PATH, 1);
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());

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
        next_reply(&mut client).await;
        assert_eq!(
            managed_objects(&mut client).await,
            ["/org/zbus/Test/Child with level 2"]
        );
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

            assert!(poll!(pin!(server.remove::<Dial, _>("/A/B"))).is_pending());

            // These don't even get their turn. So nothing changes.
            let _turn = server.turn().await;
            assert!(poll!(pin!(server.at("/E", Dial(4)))).is_pending());
            assert!(poll!(pin!(server.remove::<Dial, _>("/A"))).is_pending());
        }

        let mut client = read_by_client(unread).await;
        let ((), objects) = join!(serving, managed_objects(&mut client));
        assert_eq!(
            objects,
            ["/A with level 21", "/A/B", "/A/B/C", "/D with level 23"]
        );
    });
}

/// Clients can get a signal even if its sending is cancelled. So a message in the making has no
/// older properties than such a signal.
#[test]
#[timeout(15000)]
fn cancelled_signals_can_still_arrive() {
    block_on(async {
        let configure = |builder: Builder<'static>| {
            let builder = builder.serve_at(CHILD_PATH, Blank).unwrap();
            let builder = builder.serve_at(CHILD_PATH, Dial(0)).unwrap();

            builder.serve_at(CHILD_PATH, Empty).unwrap()
        };
        // Whoever sends a message waits.
        let (service, unread) = with_full_socket(configure).await;
        let server = service.object_server();
        let call = call(PATH, OBJECT_MANAGER, "GetManagedObjects", &());
        // The properties of these are read in this order.
        let first = server.interface::<_, Blank>(CHILD_PATH).await.unwrap();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let last = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();

        let mut registration = Box::pin(server.at(PATH, fdo::ObjectManager));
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

        let mut client = read_by_client(unread).await;
        let ((), objects) = join!(serving, managed_objects(&mut client));
        assert_eq!(objects, ["/org/zbus/Test/Child with level 1"]);
    });
}

/// The last value in a record is that of the last signal.
#[test]
#[timeout(15000)]
fn property_changes_are_recorded_in_the_order_they_are_sent_in() {
    block_on(async {
        let configure = |builder: Builder<'static>| builder.serve_at(CHILD_PATH, Dial(0)).unwrap();
        let (service, unread) = with_full_socket(configure).await;
        let record = service.object_server().records.start(dial_scope());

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

/// If another message about an object had other properties, a message has to read them again. It
/// can't tell which ones are newer. So it leaves out its own if it can't read them again.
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
#[test]
#[timeout(15000)]
fn turns_last_until_the_message_is_sent() {
    let get_managed_objects = &call("/", OBJECT_MANAGER, "GetManagedObjects", &());
    let set = &set(PATH, 1);
    block_on(async {
        for message in [
            "PropertiesChanged",
            "PropertiesChanged of a setter",
            "InterfacesAdded",
            "InterfacesRemoved",
            "reply",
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
            let other = "/org/zbus/Other";
            assert!(poll!(pin!(server.at(other, Empty))).is_pending());
            assert!(server.interface::<_, Empty>(other).await.is_err());
        }
    });
}

/// An `InterfacesAdded` signal only depends on what is sent about the interfaces that it's about.
#[test]
fn new_objects_do_not_depend_on_their_other_interfaces() {
    let records = Records::default();
    let path = ObjectPath::try_from(CHILD_PATH).unwrap();
    let scope = Scope::Interfaces(path.clone().into(), vec![Empty::name()]);
    let record = records.start(scope);
    records.managed_objects(&dial_with(1));
    records.interface_removed(&path, &Dial::name());

    let mut objects = dial_with(0);
    assert!(record.apply_to(&mut objects).is_empty());
    assert_eq!(objects, dial_with(0));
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

/// While the registration of an `ObjectManager` waits for an interface, whoever holds that
/// interface can register and unregister objects. The `ObjectManager` then only reports what is
/// still there.
#[test]
#[timeout(15000)]
fn objects_can_change_while_a_registration_waits_for_an_interface() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();

        // The interface is replaced meanwhile.
        let iface = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            server.at("/org/zbus/Test/Other", Dial(1)).await.unwrap();
            assert!(server.remove::<Dial, _>(CHILD_PATH).await.unwrap());
            server.at(CHILD_PATH, Dial(2)).await.unwrap();
        }
        assert!(registration.await.unwrap());
        assert_eq!(
            signals(&mut client).await,
            [
                "/org/zbus/Test/Other added with level 1",
                "/org/zbus/Test/Child removed",
                "/org/zbus/Test/Child added with level 2",
            ]
        );
        server
            .remove::<Dial, _>("/org/zbus/Test/Other")
            .await
            .unwrap();
        server.remove::<fdo::ObjectManager, _>(PATH).await.unwrap();
        signals(&mut client).await;

        // An object goes away meanwhile, along with its parent. Another one stays, along with its
        // parent. Neither parent has interfaces.
        let staying = "/org/zbus/Test/Child/A/B";
        let leaving = "/org/zbus/Test/Child/A/B/C/D";
        server.at(staying, Empty).await.unwrap();
        server.at(leaving, Empty).await.unwrap();
        let iface = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            assert!(server.remove::<Empty, _>(leaving).await.unwrap());
        }
        assert!(registration.await.unwrap());
        assert_eq!(
            signals(&mut client).await,
            [
                "/org/zbus/Test/Child/A/B/C/D removed",
                "/org/zbus/Test/Child added with level 2",
                "/org/zbus/Test/Child/A added",
                "/org/zbus/Test/Child/A/B added",
            ]
        );
        server.remove::<fdo::ObjectManager, _>(PATH).await.unwrap();
        assert!(server.remove::<Empty, _>(staying).await.unwrap());

        // The `ObjectManager` goes away meanwhile.
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            server.remove::<fdo::ObjectManager, _>(PATH).await.unwrap();
        }
        assert!(registration.await.unwrap());
        assert!(signals(&mut client).await.is_empty());

        // The `ObjectManager` is replaced meanwhile. Only the new one reports the object.
        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        let mut replacement = pin!(server.at(PATH, fdo::ObjectManager));
        {
            let _locked = iface.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            server.remove::<fdo::ObjectManager, _>(PATH).await.unwrap();
            assert!(poll!(replacement.as_mut()).is_pending());
        }
        try_join!(registration, replacement).unwrap();
        assert_eq!(
            signals(&mut client).await,
            ["/org/zbus/Test/Child added with level 2"]
        );
    });
}

/// An `InterfacesAdded` signal agrees with the `PropertiesChanged` signals before it. Clients may
/// ignore these.
#[test]
#[timeout(15000)]
fn new_objects_have_earlier_property_changes() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();
        let dial = server.interface::<_, Dial>(CHILD_PATH).await.unwrap();
        let other = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();
        let emitter = dial.signal_emitter();

        for (change, signalled, reported) in [
            ("a call", "level 1", "level 1"),
            ("the program", "level 2", "level 2"),
            ("the program without an emitter", "level 3", "level 3"),
            ("a call that only invalidates", "no level", "level 4"),
        ] {
            if change == "a call that only invalidates" {
                server.remove::<Dial, _>(CHILD_PATH).await.unwrap();
                server.at(CHILD_PATH, Gauge(0)).await.unwrap();
            }
            // The `ObjectManager` reads the level of the object. It then waits for the other
            // interface.
            let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
            {
                let _locked = other.get_mut().await;
                assert!(poll!(registration.as_mut()).is_pending());
                match change {
                    "a call" => serve(&set(CHILD_PATH, 1), &service).await,
                    "the program" => {
                        dial.get_mut().await.0 = 2;
                        dial.get().await.level_changed(emitter).await.unwrap();
                    }
                    "the program without an emitter" => emit_level(3, &service).await.unwrap(),
                    _ => serve(&set(CHILD_PATH, 4), &service).await,
                }
            }
            registration.await.unwrap();
            assert_eq!(
                signals(&mut client).await,
                [
                    format!("{CHILD_PATH} changed with {signalled}"),
                    format!("{CHILD_PATH} added with {reported}"),
                ]
            );
            server.remove::<fdo::ObjectManager, _>(PATH).await.unwrap();
        }
    });
}

/// If another interface takes the place of one that a new `ObjectManager` is about to report, the
/// registration doesn't wait for that other one. Whoever registers the `ObjectManager` can hold it.
#[test]
#[timeout(15000)]
fn registrations_do_not_wait_for_replacements() {
    block_on(async {
        let (service, mut client) = connect().await;
        let server = service.object_server();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();
        server.at(CHILD_PATH, Empty).await.unwrap();
        let other = server.interface::<_, Empty>(CHILD_PATH).await.unwrap();

        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        let gauge = {
            let _locked = other.get_mut().await;
            assert!(poll!(registration.as_mut()).is_pending());
            server.remove::<Dial, _>(CHILD_PATH).await.unwrap();
            server.at(CHILD_PATH, Gauge(1)).await.unwrap();
            // The level that the `ObjectManager` reported is now out of date.
            serve(&set(CHILD_PATH, 2), &service).await;

            server.interface::<_, Gauge>(CHILD_PATH).await.unwrap()
        };
        let _held = gauge.get_mut().await;
        registration.await.unwrap();
        assert_eq!(
            signals(&mut client).await,
            [
                format!("{CHILD_PATH} removed"),
                format!("{CHILD_PATH} added with level 1"),
                format!("{CHILD_PATH} changed with no level"),
                // Without the interface that was replaced.
                format!("{CHILD_PATH} added"),
            ]
        );
    });
}

/// The registration of an `ObjectManager` keeps the connection until all objects are reported.
#[test]
#[timeout(15000)]
fn registrations_keep_the_connection() {
    block_on(async {
        let (service, _client) = connect().await;
        let server = service.object_server().clone();
        server.at(CHILD_PATH, Dial(0)).await.unwrap();
        server.at("/org/zbus/Test/Child/A", Empty).await.unwrap();
        let path = CHILD_PATH.try_into().unwrap();
        let iface = server.interface_at(&path, &Dial::name()).unwrap();

        let mut registration = pin!(server.at(PATH, fdo::ObjectManager));
        {
            // The last other handle of the connection goes away while the registration waits.
            let _service = service;
            let _locked = iface.instance.write().await;
            assert!(poll!(registration.as_mut()).is_pending());
        }
        assert!(registration.await.unwrap());
    });
}

/// Registrations and removals keep the connection while they wait for their turn. Their signals
/// need it.
#[test]
#[timeout(15000)]
fn changes_keep_the_connection_while_they_wait() {
    block_on(async {
        for is_removal in [false, true] {
            let configure = |builder: Builder<'static>| {
                let builder = builder.serve_at(PATH, fdo::ObjectManager).unwrap();

                builder.serve_at(CHILD_PATH, Dial(0)).unwrap()
            };
            let (service, unread) = with_full_socket(configure).await;
            let server = service.object_server().clone();

            let mut changing = pin!(async {
                if is_removal {
                    server.remove::<Dial, _>(CHILD_PATH).await
                } else {
                    server.at(CHILD_PATH, Empty).await
                }
            });
            {
                // The last other handle of the connection goes away during the turn of this signal.
                let service = service;
                let mut signalling = pin!(emit_level(1, &service));
                assert!(poll!(signalling.as_mut()).is_pending());
                assert!(poll!(changing.as_mut()).is_pending());
            }
            let _client = read_by_client(unread).await;
            assert!(changing.await.unwrap());

            // The connection is gone now. This object needs no signals. So it can still change.
            let other = "/org/zbus/Other";
            assert!(server.at(other, Empty).await.unwrap());
            assert!(server.remove::<Empty, _>(other).await.unwrap());
        }
    });
}

/// Nobody drops an interface during their turn. So its `Drop` can use the object server.
#[test]
#[timeout(15000)]
fn interfaces_are_dropped_after_the_turn() {
    block_on(async {
        let (service, _client) = connect().await;
        let server = service.object_server();
        let drops = Arc::new(AtomicU8::new(0));
        let leaving = || Leaving(server.clone(), drops.clone());

        server.at(PATH, leaving()).await.unwrap();
        server.remove::<Leaving, _>(PATH).await.unwrap();
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        // The registration of an `ObjectManager` has the last reference to the interface.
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

/// An interface of the same name as [`Dial`]. Others can read its level while a call sets it.
struct Slider(AtomicU8);

#[interface(name = "org.zbus.Dial")]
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

/// An interface of the same name as [`Dial`]. Its level is that of the one at [`CHILD_PATH`]. So
/// its getter waits while that one is locked.
struct Mirror;

#[interface(name = "org.zbus.Dial")]
impl Mirror {
    #[zbus(property)]
    async fn level(&self, #[zbus(object_server)] server: &ObjectServer) -> fdo::Result<u8> {
        let dial = server.interface::<_, Dial>(CHILD_PATH).await?;
        let dial = dial.get().await;

        Ok(dial.0)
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

/// An interface of the same name as [`Dial`]. Whenever its level is read, it changes without a
/// signal, and other messages have the new level.
#[derive(Default)]
struct Contradicted(AtomicU8);

#[interface(name = "org.zbus.Dial")]
impl Contradicted {
    #[zbus(property)]
    fn level(&self, #[zbus(object_server)] server: &ObjectServer) -> u8 {
        let level = self.0.fetch_add(1, Ordering::Relaxed);
        let properties = HashMap::from([("Level".to_owned(), (level + 1).into())]);
        let path = ObjectPath::try_from(CHILD_PATH).unwrap();
        server.records.managed_objects(&dial_with(level + 1));
        server
            .records
            .interface_reported(&path, &Dial::name(), Some(&properties));

        level
    }
}

/// An interface of the same name as [`Dial`]. Setting its property replaces it with one.
struct Clock;

#[interface(name = "org.zbus.Dial")]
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

/// An interface without anything.
struct Empty;

#[interface(name = "org.zbus.Empty")]
impl Empty {}

/// Another interface without anything.
struct Blank;

#[interface(name = "org.zbus.Blank")]
impl Blank {}

/// An interface whose property uses the object server.
struct Nesting;

#[interface(name = "org.zbus.Nesting")]
impl Nesting {
    #[zbus(property)]
    async fn value(&self, #[zbus(object_server)] server: &ObjectServer) -> fdo::Result<u32> {
        server.at(CHILD_PATH, Empty).await?;
        server.interface::<_, Empty>(CHILD_PATH).await?;
        server.remove::<Empty, _>(CHILD_PATH).await?;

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

#[interface(name = "org.zbus.Fleeting")]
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

#[interface(name = "org.zbus.Leaving")]
impl Leaving {}

impl Drop for Leaving {
    fn drop(&mut self) {
        if self.0.turn().now_or_never().is_some() {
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
    let iface = server.interface_at(path, name).unwrap();

    if let Err(e) = server
        .dispatch_call_to_iface(iface.instance, service, call, &hdr)
        .await
    {
        service.reply_dbus_error(&hdr, e).await.unwrap();
    }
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
            "InterfacesAdded" => {
                let (path, interfaces): (ObjectPath<'_>, HashMap<_, _>) =
                    body.deserialize().unwrap();
                format!("{path} added{}", with_level(&interfaces))
            }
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

/// What a message about the [`Dial`] at [`CHILD_PATH`] depends on.
fn dial_scope() -> Scope {
    Scope::Interfaces(CHILD_PATH.try_into().unwrap(), vec![Dial::name()])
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
