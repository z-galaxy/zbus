use std::{
    os::unix::net::UnixStream,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use futures_lite::future::poll_once;
use ntest::timeout;
use test_log::test;

use super::{NameStatus, RegisteredName};
use crate::{
    Connection,
    connection::{
        socket::ReadHalf,
        test_utils::{BIG_CAP, CAP, to_a_bus_over_a_half_of_your_own},
    },
    fdo::RequestNameFlags,
    names::WellKnownName,
    runtime::{
        Runtime,
        io::{Reader, UnixOps, registered},
        test_runtime::under_every_runtime,
    },
};

/// A release of a name whose future is dropped as it waits for the flush of a write half of
/// your own that can resume writes, which took the whole call, has let go of the name: a
/// request of the name goes to the bus, rather than find the name the connection's.
#[test]
#[timeout(15000)]
fn a_release_dropped_as_it_flushes_its_call_lets_go_of_the_name() {
    under_every_runtime(|runtime| async move {
        let (conn, bus, counts) =
            to_a_bus_over_a_half_of_your_own(&runtime, Some(BIG_CAP), None).await;
        let name = owned(&conn).await;
        counts.flushes_wait.store(true, Ordering::Relaxed);
        let flushed = counts.flushes.load(Ordering::Relaxed);
        {
            let mut releasing = pin!(conn.release_name(&name));
            while counts.flushes.load(Ordering::Relaxed) == flushed {
                let released = poll_once(releasing.as_mut()).await;
                assert!(
                    released.is_none(),
                    "the release didn't wait for the flush: {released:?}"
                );
                // For the runtime to see the socket writable, if it waits for that first.
                runtime.sleep(Duration::from_millis(1)).await;
            }
        }
        counts.flushes_wait.store(false, Ordering::Relaxed);

        assert_released(&runtime, &conn, bus, &name).await;
    });
}

/// A release of a name whose send fails midway, through a write half of your own that can
/// resume writes, lets go of the name, as the next send or flush writes the rest of its call.
#[test]
#[timeout(15000)]
fn a_release_that_fails_midway_lets_go_of_the_name() {
    under_every_runtime(|runtime| async move {
        // The second call to `sendmsg` fails, once the first took `CAP` bytes.
        let (conn, bus, _) = to_a_bus_over_a_half_of_your_own(&runtime, Some(CAP), Some(2)).await;
        let name = owned(&conn).await;

        let released = conn.release_name(&name).await;
        assert!(
            released.is_err(),
            "the release didn't fail on the write: {released:?}"
        );
        conn.flush().await.unwrap();

        assert_released(&runtime, &conn, bus, &name).await;
    });
}

/// The well-known name that the connection to a bus `conn` owns, as the test notes it, with no
/// call to the bus.
async fn owned(conn: &Connection) -> WellKnownName<'static> {
    let name = WellKnownName::from_static_str_unchecked("org.zbus.Released");
    conn.inner.registered_names.lock().await.insert(
        name.clone(),
        RegisteredName::new(RequestNameFlags::DO_NOT_QUEUE, NameStatus::Owner(None)),
    );

    name
}

/// Asserts that `conn` let go of `name`, so that a request of it goes to the bus, and that the
/// bus, which the test plays through `bus`, got the call that released it, whole.
async fn assert_released(
    runtime: &Runtime,
    conn: &Connection,
    bus: UnixStream,
    name: &WellKnownName<'static>,
) {
    let requested = poll_once(pin!(conn.request_name(name))).await;
    assert!(
        requested.is_none(),
        "the name was found the connection's: {requested:?}"
    );
    let mut bus = Reader::new(Arc::new(registered(runtime, bus, UnixOps).unwrap()));
    let call = bus.receive_message(0, &mut vec![], &mut vec![]).await;
    let call = call.unwrap();
    assert_eq!(call.header().member().unwrap(), "ReleaseName");
    assert_eq!(call.body().deserialize::<&str>().unwrap(), name.as_str());
}
