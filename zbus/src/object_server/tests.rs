use std::{num::NonZeroU32, time::Duration};

use event_listener::Event;
use futures_util::{TryStreamExt, try_join};
use ntest::timeout;
use serde::Serialize;
use test_log::test;
use zvariant::DynamicType;

use super::{Interface, InterfaceRef};
use crate::{
    Connection, Guid, Message, MessageStream, Result,
    connection::{Builder, socket::Channel},
    fdo::ObjectManager,
    message::Type,
    utils::block_on,
};

/// The server only serves the calls of all interfaces sequentially while it's told to.
#[test]
#[timeout(15000)]
fn all_calls_are_served_sequentially_on_request() {
    block_on(async {
        let (service, mut client) = connect(|builder| {
            builder
                .serve_at("/", ObjectManager)?
                .serve_at(PATH, Spawning)
        })
        .await;
        let server = service.object_server();
        let iface = server.interface::<_, Spawning>(PATH).await.unwrap();

        for sequentially in [false, true, false] {
            server.serve_calls_sequentially(sequentially);

            for call in [
                call(PATH, "org.zbus.Spawning", "Wait", &()),
                call("/", OBJECT_MANAGER, "GetManagedObjects", &()),
                call(PATH, INTROSPECTABLE, "Introspect", &()),
                call(PATH, PROPERTIES, "GetAll", &"org.zbus.Spawning"),
            ] {
                check_next_call(call, &iface, sequentially, &mut client).await;
            }
        }
    });
}

/// What the builder is told applies to the object server that it sets up, and to one that the
/// connection only gets later.
#[test]
#[timeout(15000)]
fn builder_has_calls_served_sequentially() {
    block_on(async {
        for later in [false, true] {
            let (service, mut client) = connect(|builder| {
                let builder = builder.serve_calls_sequentially(true);

                if later {
                    Ok(builder)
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
            let iface = server.interface::<_, Spawning>(PATH).await.unwrap();

            let call = call(PATH, "org.zbus.Spawning", "Wait", &());
            check_next_call(call, &iface, true, &mut client).await;
        }
    });
}

/// An object server that outlives its connection has no calls to serve.
#[test]
#[timeout(15000)]
fn option_can_be_set_without_connection() {
    block_on(async {
        let (service, _client) = connect(|builder| builder.serve_at(PATH, Spawning)).await;
        let server = service.object_server().clone();
        service.graceful_shutdown().await;

        server.serve_calls_sequentially(true);
    });
}

/// `spawn = false` only covers the calls of its own interface, and not those of the standard ones.
#[test]
#[timeout(15000)]
fn spawn_setting_only_covers_its_own_interface() {
    block_on(async {
        let (service, mut client) = connect(|builder| builder.serve_at(PATH, InTurn)).await;
        let server = service.object_server();
        let iface = server.interface::<_, InTurn>(PATH).await.unwrap();

        let own = call(PATH, "org.zbus.InTurn", "Wait", &());
        check_next_call(own, &iface, true, &mut client).await;
        let standard = call(PATH, PROPERTIES, "GetAll", &"org.zbus.InTurn");
        check_next_call(standard, &iface, false, &mut client).await;
    });
}

/// The builder and the object server of the blocking API change the setting of the async ones.
#[cfg(feature = "blocking-api")]
#[test]
#[timeout(15000)]
fn blocking_api_has_calls_served_sequentially() {
    let (ours, _theirs) = Channel::pair();
    let service =
        crate::blocking::connection::Builder::authenticated_socket(ours, Guid::generate())
            .unwrap()
            .p2p()
            // Has `build` create the object server, as that needs Tokio's context if zbus uses it.
            .serve_at("/org/zbus", Spawning)
            .unwrap()
            .serve_calls_sequentially(true)
            .build()
            .unwrap();
    let sequentially = &service.inner().inner.serves_calls_sequentially;
    assert!(sequentially.load(super::Ordering::Relaxed));

    service.object_server().serve_calls_sequentially(false);
    assert!(!sequentially.load(super::Ordering::Relaxed));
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

/// Two connected peers: that of the service, which `configure` configures, and that of its client.
async fn connect<F>(configure: F) -> (Connection, MessageStream)
where
    F: FnOnce(Builder<'static>) -> Result<Builder<'static>>,
{
    let (ours, theirs) = Channel::pair();
    let guid = Guid::generate();
    let service = Builder::authenticated_socket(ours, guid.clone())
        .unwrap()
        .p2p();
    let service = configure(service).unwrap().build();
    let client = Builder::authenticated_socket(theirs, guid)
        .unwrap()
        .p2p()
        .build();
    let (service, client) = try_join!(service, client).unwrap();

    (service, MessageStream::from(client))
}

/// Check that the call after `call` waits for it if calls are served `sequentially`, and doesn't
/// otherwise. `call` has to be one that waits for the lock of `iface`.
async fn check_next_call<I>(
    call: Message,
    iface: &InterfaceRef<I>,
    sequentially: bool,
    client: &mut MessageStream,
) where
    I: Interface,
{
    let next = self::call(PATH, "org.freedesktop.DBus.Peer", "Ping", &());
    let [serial, next_serial] = [&call, &next].map(|msg| msg.primary_header().serial_num());
    {
        let _locked = iface.get_mut().await;
        let conn = Connection::from(&*client);
        conn.send(&call).await.unwrap();
        conn.send(&next).await.unwrap();
        if sequentially {
            let early = crate::timeout::timeout(answered(client), WAIT).await;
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
    B: Serialize + DynamicType,
{
    Message::method_call(path, member)
        .and_then(|call| call.interface(interface))
        .and_then(|call| call.build(body))
        .unwrap()
}

const PATH: &str = "/org/zbus/Test";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// How long to wait for an early reply while the interface is locked.
const WAIT: Duration = Duration::from_millis(50);
