use std::{
    io::ErrorKind,
    iter,
    num::NonZeroUsize,
    os::unix::net::UnixStream,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use futures_lite::future::poll_once;
use futures_util::{
    StreamExt,
    future::{Either, join, select},
};
use ntest::timeout;
use test_log::test;

use super::{NameSignals, NameStatus, RegisteredName};
use crate::{
    Connection, Error, Guid, Message, MessageStream, OwnedMatchRule,
    connection::{
        Builder,
        socket::{Channel, ReadHalf},
        test_utils::{BIG_CAP, CAP, big_signal, ping, to_a_bus_over_a_half_of_your_own},
    },
    fdo::{ReleaseNameReply, RequestNameFlags, RequestNameReply},
    message::Sequence,
    names::WellKnownName,
    runtime::{
        Runtime,
        io::{Reader, UnixOps, registered, tests::stuck},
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

/// A close of a connection doesn't wait for a release of a name that waits for a bus that doesn't
/// read. It ends the release.
#[test]
#[timeout(15000)]
fn a_close_ends_a_release_that_waits_for_the_bus() {
    under_every_runtime(|runtime| async move {
        let (conn, bus, _) = to_a_bus_over_a_half_of_your_own(&runtime, Some(BIG_CAP), None).await;
        let name = owned(&conn).await;
        // The release has to write the rest of this message first.
        stuck(&runtime, pin!(conn.send(&big_signal())), &bus).await;

        let (released, closed) = join(conn.release_name(&name), conn.clone().close()).await;

        closed.unwrap();
        let Err(Error::InputOutput(e)) = &released else {
            panic!("the close didn't end the release: {released:?}");
        };
        assert_eq!(e.kind(), ErrorKind::NotConnected, "{e}");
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
        taken_in(&conn, &mut bus, &name_rule("NameAcquired", &name)).await;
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
                NameSignals::new(&conn, &name, earlier_flags, |rule| {
                    conn.add_match(rule, None)
                }),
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

/// A connection removes the match rules of the signals of a name that it watched the name through
/// once nothing can change the name any more: as it releases the name, as the bus refuses it the
/// name, as it loses a name that it asked not to queue for, and as it owns a name that it lets no
/// other connection take, whether the bus gave it the name at once or once it waited in the queue.
#[test]
#[timeout(15000)]
fn the_rules_of_a_name_go_once_nothing_can_change_it() {
    under_every_runtime(|runtime| async move {
        let queueing = RequestNameFlags::ALLOW_REPLACEMENT;
        let replaceable = RequestNameFlags::default();
        let unreplaceable = RequestNameFlags::empty();
        let (acquired, lost) = ("NameAcquired", "NameLost");
        let owned = || RequestNameReply::PrimaryOwner;
        for (flags, reply, signal, released, removed) in [
            (queueing, owned(), None, true, &[acquired, lost][..]),
            (
                replaceable,
                RequestNameReply::Exists,
                None,
                false,
                &[lost][..],
            ),
            (replaceable, owned(), Some(lost), false, &[lost][..]),
            (
                unreplaceable,
                RequestNameReply::InQueue,
                Some(acquired),
                false,
                &[acquired][..],
            ),
            (unreplaceable, owned(), None, false, &[acquired][..]),
        ] {
            let case = format!("{flags:?}, {reply:?}, {signal:?}, released: {released}");
            let (conn, mut bus) = a_bus(&runtime).await;
            let name = WellKnownName::from_static_str_unchecked("org.zbus.Watched");
            let taken = reply == RequestNameReply::Exists;
            let (requested, _) = join(
                conn.request_name_with_flags(name.clone(), flags),
                answer_request(&mut bus, reply),
            )
            .await;
            assert_eq!(requested.is_err(), taken, "{case}: {requested:?}");
            if let Some(member) = signal {
                let signal = name_signal(member, &name);
                Connection::from(&bus).send(&signal).await.unwrap();
            }
            if released {
                let (released, _) = join(conn.release_name(name.clone()), async {
                    let release = bus.next().await.unwrap().unwrap();
                    assert_eq!(release.header().member().unwrap(), "ReleaseName");
                    let reply = ReleaseNameReply::Released as u32;
                    let bus_conn = Connection::from(&bus);
                    bus_conn.reply(&release.header(), &reply).await.unwrap();
                })
                .await;
                assert!(released.unwrap(), "{case}");
            }

            // The task that watched the name removes them as it goes, which may be later.
            let mut gone = Vec::new();
            for _ in removed {
                let removal = answer(&mut bus, "RemoveMatch").await;
                gone.push(removal.body().deserialize::<String>().unwrap());
            }
            gone.sort();
            let removed: Vec<_> = removed
                .iter()
                .map(|member| name_rule(member, &name).to_string())
                .collect();
            assert_eq!(gone, removed, "{case}");
        }
    });
}

/// A request of a name whose second match rule the bus doesn't add fails, and removes the first
/// rule, which the bus added: that of the `NameAcquired` signals of the name, which the connection
/// adds first, where it may wait in the queue of the name, then that of its `NameLost` ones, where
/// it lets another connection take the name.
#[test]
#[timeout(15000)]
fn a_request_whose_second_rule_fails_removes_the_first() {
    under_every_runtime(|runtime| async move {
        let (conn, mut bus) = a_bus(&runtime).await;
        let name = WellKnownName::from_static_str_unchecked("org.zbus.Watched");
        let flags = RequestNameFlags::ALLOW_REPLACEMENT;
        let (requested, ()) = join(conn.request_name_with_flags(name.clone(), flags), async {
            answer(&mut bus, "AddMatch").await;
            let call = bus.next().await.unwrap().unwrap();
            assert_eq!(call.header().member().unwrap(), "AddMatch");
            let error = "org.freedesktop.DBus.Error.LimitsExceeded";
            Connection::from(&bus)
                .reply_error(&call.header(), error, &"Too many match rules")
                .await
                .unwrap();
        })
        .await;
        assert!(requested.is_err(), "{requested:?}");

        let removal = answer(&mut bus, "RemoveMatch").await;
        let removed = removal.body().deserialize::<String>().unwrap();
        assert_eq!(removed, name_rule("NameAcquired", &name).to_string());
    });
}

/// A build that fails on a name, which the bus answers has another owner, closes its connection,
/// though the bus answers no call after, such as the one that removes the rule of the `NameLost`
/// signals of the name, which the build lets go of: the bus finds the connection closed.
#[test]
#[timeout(15000)]
fn a_build_that_fails_on_a_name_closes_its_connection() {
    under_every_runtime(|runtime| async move {
        let (ours, theirs) = Channel::pair();
        let guid = Guid::generate();
        let mut bus = Builder::authenticated_socket(theirs, guid.clone())
            .on_runtime(&runtime)
            .p2p()
            .build_message_stream()
            .await
            .unwrap();

        let building = Builder::authenticated_socket(ours, guid)
            .on_runtime(&runtime)
            .name("org.zbus.Taken")
            .build();
        let answering = async {
            let mut calls = Vec::new();
            while let Some(Ok(call)) = bus.next().await {
                let member = call.header().member().unwrap().to_string();
                let bus_conn = Connection::from(&bus);
                match member.as_str() {
                    "AddMatch" => bus_conn.reply(&call.header(), &()).await.unwrap(),
                    "RequestName" => {
                        let reply = RequestNameReply::Exists as u32;
                        bus_conn.reply(&call.header(), &reply).await.unwrap();
                    }
                    _ => (),
                }
                calls.push(member);
            }

            calls
        };
        let (built, calls) = join(building, answering).await;

        assert!(matches!(built, Err(Error::NameTaken)), "{built:?}");
        assert_eq!(calls[..2], ["AddMatch", "RequestName"]);
    });
}

/// A build whose future is dropped as it requests a name closes its connection, as one that fails
/// then does, though the bus answers no call from the request on, such as the one that removes the
/// rule of the `NameLost` signals of the name, which the build lets go of: the bus finds the
/// connection closed, rather than have it keep the name that the build got before.
#[test]
#[timeout(15000)]
fn a_build_dropped_as_it_requests_a_name_closes_its_connection() {
    under_every_runtime(|runtime| async move {
        let (ours, theirs) = Channel::pair();
        let guid = Guid::generate();
        let mut bus = Builder::authenticated_socket(theirs, guid.clone())
            .on_runtime(&runtime)
            .p2p()
            .build_message_stream()
            .await
            .unwrap();

        {
            let building = pin!(
                Builder::authenticated_socket(ours, guid)
                    .on_runtime(&runtime)
                    .name("org.zbus.Granted")
                    .name("org.zbus.Withheld")
                    .build()
            );
            let answering = pin!(async {
                answer_request(&mut bus, RequestNameReply::PrimaryOwner).await;
                answer(&mut bus, "AddMatch").await;
                let request = bus.next().await.unwrap().unwrap();
                assert_eq!(request.header().member().unwrap(), "RequestName");
            });
            // The future of the build is dropped as the bus holds the reply to the request back.
            if let Either::Left((built, _)) = select(building, answering).await {
                panic!("The build ended before the request of the second name: {built:?}");
            }
        }

        let mut calls = Vec::new();
        while let Some(Ok(call)) = bus.next().await {
            calls.push(call.header().member().unwrap().to_string());
        }
        assert!(calls.iter().all(|call| call == "RemoveMatch"), "{calls:?}");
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

/// Waits for the streams for `rule` of `conn`, such as that of the task that watches a name, to
/// take in every signal that their queue holds, then for one more reply, which gives what took the
/// last of them the time to be done with it. The bus that `bus` plays answers the pings.
async fn taken_in(conn: &Connection, bus: &mut MessageStream, rule: &OwnedMatchRule) {
    while !conn.inner.subscriptions.lock().await[rule].1.is_empty() {
        ping(conn, bus, answer).await;
    }
    ping(conn, bus, answer).await;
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
