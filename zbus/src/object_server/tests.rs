use std::{
    num::NonZeroU32,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    },
};

use futures_util::{FutureExt, TryStreamExt, poll, try_join};
use ntest::timeout;
use serde::Serialize;
use test_log::test;
use zvariant::DynamicType;

use crate::{
    Connection, Error, Guid, Message, MessageStream, ObjectServer, block_on,
    connection::{Builder, socket::Channel},
    interface,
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
        server.at(PATH, Dial).await.unwrap();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        for call in [
            call(PATH, INTROSPECTABLE, "Introspect", &()),
            call("/", INTROSPECTABLE, "Introspect", &()),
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
        server.at(PATH, Dial).await.unwrap();
        let iface = server.interface::<_, Dial>(PATH).await.unwrap();

        let _locked = iface.get_mut().await;
        server.interface::<_, Dial>(PATH).await.unwrap();
        // The type of the interface has to match all the same.
        let result = server.interface::<_, Clock>(PATH).await;
        assert!(matches!(result, Err(Error::InterfaceNotFound)));
    });
}

/// An interface of the same name as [`Clock`].
struct Dial;

#[interface(name = "org.zbus.Dial")]
impl Dial {}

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
