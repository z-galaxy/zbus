use futures_util::try_join;
use ntest::timeout;
use test_log::test;

use crate::{
    Connection, Error, Guid, MessageStream, block_on,
    connection::{Builder, socket::Channel},
    interface,
};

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

const PATH: &str = "/org/zbus/Test";
