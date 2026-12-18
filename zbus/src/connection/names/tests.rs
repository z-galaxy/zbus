use std::{
    iter,
    num::NonZeroUsize,
    os::unix::net::UnixStream,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use futures_lite::future::poll_once;
use futures_util::{StreamExt, future::join};
use ntest::timeout;
use test_log::test;

use super::{NameSignals, NameStatus, RegisteredName};
use crate::{
    Connection, Guid, Message, MessageStream, OwnedMatchRule,
    connection::{
        Builder,
        socket::{Channel, ReadHalf},
        test_utils::{BIG_CAP, CAP, ping, taken_in, to_a_bus_over_a_half_of_your_own},
    },
    fdo::{RequestNameFlags, RequestNameReply},
    message::Sequence,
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

/// A connection with no unique name, as one that its program authenticated, which doesn't say
/// hello to the bus, watches its names as any other: it acquires a name that it waits in the
/// queue of once the bus gives it the name, so that a request of the name gets `AlreadyOwner`
/// from then on, with no call to the bus, where it got `InQueue` before, and waits in the queue
/// again once another connection replaces it as the owner, which it lets do.
#[test]
#[timeout(15000)]
fn a_connection_with_no_unique_name_acquires_and_loses_a_name() {
    under_every_runtime(|runtime| async move {
        let (conn, mut bus) = a_bus(&runtime).await;
        let name = WellKnownName::from_static_str_unchecked("org.zbus.Queued");
        let flags = RequestNameFlags::ALLOW_REPLACEMENT;
        let (requested, _) = join(
            conn.request_name_with_flags(name.clone(), flags),
            answer_request(&mut bus, RequestNameReply::InQueue),
        )
        .await;
        assert_eq!(requested.unwrap(), RequestNameReply::InQueue);
        let bus_conn = Connection::from(&bus);

        // The connection got to the head of the queue.
        bus_conn
            .send(&name_signal("NameAcquired", &name))
            .await
            .unwrap();
        loop {
            match conn.request_name_with_flags(name.clone(), flags).await {
                Ok(RequestNameReply::AlreadyOwner) => break,
                requested => {
                    assert_eq!(requested.unwrap(), RequestNameReply::InQueue);
                    ping(&conn, &mut bus, answer).await;
                }
            }
        }

        // Another connection replaced it as the owner.
        bus_conn
            .send(&name_signal("NameLost", &name))
            .await
            .unwrap();
        while conn.name_status(&name).await == Some(NameStatus::Owner) {
            ping(&conn, &mut bus, answer).await;
        }
        assert_eq!(conn.name_status(&name).await, Some(NameStatus::Requeued));
    });
}

/// A `NameAcquired` signal of a name that came in before the `NameLost` signal that put the
/// connection back in the queue of the name, as the one that a bus sends after its reply to the
/// request of the name, tells of an ownership that the `NameLost` one supersedes, so the
/// connection stays in the queue, until a later one.
#[test]
#[timeout(15000)]
fn a_name_acquired_before_it_was_lost_is_left_out() {
    under_every_runtime(|runtime| async move {
        let (conn, mut bus) = a_bus(&runtime).await;
        let bus_conn = Connection::from(&bus);
        let name = WellKnownName::from_static_str_unchecked("org.zbus.Requeued");
        let flags = RequestNameFlags::ALLOW_REPLACEMENT;
        let (requested, _) = join(conn.request_name_with_flags(name.clone(), flags), async {
            answer_request(&mut bus, RequestNameReply::PrimaryOwner).await;
            // The connection owns the name already, so the task that watches it leaves this one
            // out.
            bus_conn
                .send(&name_signal("NameAcquired", &name))
                .await
                .unwrap();
        })
        .await;
        assert_eq!(requested.unwrap(), RequestNameReply::PrimaryOwner);

        bus_conn
            .send(&name_signal("NameLost", &name))
            .await
            .unwrap();
        while conn.name_status(&name).await == Some(NameStatus::Owner) {
            ping(&conn, &mut bus, answer).await;
        }
        taken_in(&conn, &mut bus, &name_rule("NameAcquired", &name), answer).await;
        assert_eq!(
            conn.name_status(&name).await,
            Some(NameStatus::Requeued),
            "the name was taken for acquired"
        );

        bus_conn
            .send(&name_signal("NameAcquired", &name))
            .await
            .unwrap();
        while conn.name_status(&name).await != Some(NameStatus::Owner) {
            ping(&conn, &mut bus, answer).await;
        }
    });
}

/// The task that watches a name goes by the latest of its signals that came in, whichever of its
/// two streams yields its signal first. One that waits for the registry, which the test holds,
/// with a `NameAcquired` signal in hand, which tells it what it knows already, finds two more in
/// the queues of its streams once it gets the registry: a `NameLost` signal and a `NameAcquired`
/// one after it, which the streams yield in the other order, or the other way round, and the name
/// ends up as the latter of the two has it either way.
#[test]
#[timeout(15000)]
fn a_name_goes_by_its_latest_signal_whichever_stream_yields_it_first() {
    under_every_runtime(|runtime| async move {
        let flags = RequestNameFlags::ALLOW_REPLACEMENT;
        for (members, status) in [
            (["NameLost", "NameAcquired"], NameStatus::Owner),
            (["NameAcquired", "NameLost"], NameStatus::Requeued),
        ] {
            let (conn, mut bus) = a_bus(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Watched");
            let (requested, _) = join(
                conn.request_name_with_flags(name.clone(), flags),
                answer_request(&mut bus, RequestNameReply::PrimaryOwner),
            )
            .await;
            assert_eq!(requested.unwrap(), RequestNameReply::PrimaryOwner);

            {
                let _held = conn.inner.registered_names.lock().await;
                for member in iter::once("NameAcquired").chain(members) {
                    let signal = name_signal(member, &name);
                    bus_conn.send(&signal).await.unwrap();
                }
                // Once the connection read all three.
                ping(&conn, &mut bus, answer).await;
            }
            // The task ends once it took all three in, as the streams end with the connection,
            // which the bus closes: a task that took a signal off its stream may not have changed
            // the registry yet.
            let watch = {
                let mut names = conn.inner.registered_names.lock().await;
                names.get_mut(&name).unwrap()._watch.take().unwrap()
            };
            bus_conn.close().await.unwrap();
            watch.await.unwrap();

            assert_eq!(conn.name_status(&name).await, Some(status), "{members:?}");
        }
    });
}

/// A task that watched a name as an earlier request registered it changes no registration of the
/// name that took the place of that one. Such a task may still run once its registration is gone,
/// as where its poll is under way on another thread then: a `NameLost` signal that it takes in
/// leaves a name that the connection owns as it is, whether the earlier request let the connection
/// wait in the queue once it lost the name or not. The later request lets no other connection take
/// the name, so no task watches the name under it.
#[test]
#[timeout(15000)]
fn a_task_that_watched_a_name_changes_no_registration_that_took_its_place() {
    under_every_runtime(|runtime| async move {
        let allowed = RequestNameFlags::ALLOW_REPLACEMENT;
        for (name, earlier_flags) in [
            ("org.zbus.Requeued", allowed),
            ("org.zbus.Dropped", allowed | RequestNameFlags::DO_NOT_QUEUE),
        ] {
            let (conn, mut bus) = a_bus(&runtime).await;
            let bus_conn = Connection::from(&bus);
            let name = WellKnownName::from_static_str_unchecked(name);
            // The task that watched the name as the connection owned it, under a registration that
            // the registry no longer holds.
            let (signals, _) = join(
                NameSignals::new(&name, earlier_flags, |rule| conn.add_match(rule, None)),
                async {
                    let num_rules = if earlier_flags.contains(RequestNameFlags::DO_NOT_QUEUE) {
                        1
                    } else {
                        2
                    };
                    for _ in 0..num_rules {
                        answer(&mut bus, "AddMatch").await;
                    }
                },
            )
            .await;
            let owner = NameStatus::Owner;
            let earlier = conn
                .watch_name(
                    &name,
                    earlier_flags,
                    owner,
                    signals.unwrap(),
                    Sequence::default(),
                )
                .unwrap();
            let (requested, _) = join(
                conn.request_name_with_flags(name.clone(), RequestNameFlags::DO_NOT_QUEUE),
                answer_request(&mut bus, RequestNameReply::PrimaryOwner),
            )
            .await;
            assert_eq!(requested.unwrap(), RequestNameReply::PrimaryOwner);

            bus_conn
                .send(&name_signal("NameLost", &name))
                .await
                .unwrap();
            // The earlier task ends as it takes the signal in.
            earlier.await.unwrap();
            assert_eq!(conn.name_status(&name).await, Some(NameStatus::Owner));
        }
    });
}

/// A stream that the program makes for the rule of the `NameAcquired` signals of a name, with room
/// for one signal, holds the end of the connection up no more than any other stream: once the
/// program read the signal that the request of the name brought, and let go of the stream, the
/// connection closes as the bus goes, though it watches the name still, which it lets another
/// connection take.
#[test]
#[timeout(15000)]
fn a_stream_for_the_signals_of_a_name_with_room_for_one_holds_no_close_up() {
    under_every_runtime(|runtime| async move {
        let (conn, mut bus) = a_bus(&runtime).await;
        let bus_conn = Connection::from(&bus);
        let name = WellKnownName::from_static_str_unchecked("org.zbus.Owned");
        {
            let rule = name_rule("NameAcquired", &name);
            let (stream, _) = join(
                MessageStream::for_match_rule(rule, &conn, Some(NonZeroUsize::MIN)),
                answer(&mut bus, "AddMatch"),
            )
            .await;
            let mut stream = stream.unwrap();
            let flags = RequestNameFlags::ALLOW_REPLACEMENT;
            let (requested, _) = join(conn.request_name_with_flags(name.clone(), flags), async {
                // That of the rule of the `NameLost` signals of the name: the connection has that
                // of the `NameAcquired` ones already.
                answer(&mut bus, "AddMatch").await;
                let request = bus.next().await.unwrap().unwrap();
                assert_eq!(request.header().member().unwrap(), "RequestName");
                // As dbus-daemon sends them.
                let signal = name_signal("NameAcquired", &name);
                bus_conn.send(&signal).await.unwrap();
                let reply = RequestNameReply::PrimaryOwner as u32;
                bus_conn.reply(&request.header(), &reply).await.unwrap();
            })
            .await;
            assert_eq!(requested.unwrap(), RequestNameReply::PrimaryOwner);
            let acquired = stream.next().await.unwrap().unwrap();
            assert_eq!(acquired.header().member().unwrap(), "NameAcquired");
        }

        bus_conn.close().await.unwrap();

        conn.closed().await;
    });
}

/// The well-known name that the connection to a bus `conn` owns, as the test notes it, with no
/// call to the bus.
async fn owned(conn: &Connection) -> WellKnownName<'static> {
    let name = WellKnownName::from_static_str_unchecked("org.zbus.Released");
    conn.inner.registered_names.lock().await.insert(
        name.clone(),
        RegisteredName::new(
            RequestNameFlags::DO_NOT_QUEUE,
            NameStatus::Owner,
            Sequence::default(),
            None,
        ),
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

/// A connection to a bus, over one end of a channel pair, on `runtime`, and the stream of the
/// messages of the bus that a peer-to-peer connection over the other end plays. The connection is
/// one that its program authenticated, so it has no unique name, as it doesn't say hello to the
/// bus.
async fn a_bus(runtime: &Runtime) -> (Connection, MessageStream) {
    let (ours, theirs) = Channel::pair();
    let guid = Guid::generate();

    futures_util::try_join!(
        Builder::authenticated_socket(ours, guid.clone())
            .on_runtime(runtime)
            .build(),
        Builder::authenticated_socket(theirs, guid)
            .on_runtime(runtime)
            .p2p()
            .build_message_stream(),
    )
    .unwrap()
}

/// Has the bus that `bus` plays answer the calls that it gets up to the request of a name, which
/// add the match rules of the signals of the name, and that request, with `reply`.
async fn answer_request(bus: &mut MessageStream, reply: RequestNameReply) {
    loop {
        let call = bus.next().await.unwrap().unwrap();
        let member = call.header().member().unwrap().to_string();
        let bus_conn = Connection::from(&*bus);
        if member == "AddMatch" {
            bus_conn.reply(&call.header(), &()).await.unwrap();

            continue;
        }
        assert_eq!(member, "RequestName");
        bus_conn
            .reply(&call.header(), &(reply as u32))
            .await
            .unwrap();

        return;
    }
}

/// Takes the next message that the bus that `bus` plays gets, a call to its method `member`, and
/// answers it. Gives the call.
async fn answer(bus: &mut MessageStream, member: &str) -> Message {
    let call = bus.next().await.unwrap().unwrap();
    assert_eq!(call.header().member().unwrap(), member);
    Connection::from(&*bus)
        .reply(&call.header(), &())
        .await
        .unwrap();

    call
}

/// The match rule of the signal `member` of the bus about `name`.
fn name_rule(member: &'static str, name: &WellKnownName<'_>) -> OwnedMatchRule {
    super::name_signal_rule(member, name).unwrap()
}

/// The signal `member` of the bus about `name`.
fn name_signal(member: &str, name: &WellKnownName<'_>) -> Message {
    Message::signal("/org/freedesktop/DBus", "org.freedesktop.DBus", member)
        // The name of the bus, which its signals come from.
        .sender("org.freedesktop.DBus")
        .build(name)
        .unwrap()
}
