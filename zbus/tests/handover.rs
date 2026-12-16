//! A service on a bus hands its connection over, and the connection that takes over goes on
//! serving the same clients, under the same names, with nothing lost on the way.
//!
//! The tests run on the session bus, as a service that restarts does.

#![cfg(all(
    target_os = "linux",
    feature = "handover",
    feature = "service",
    any(feature = "default-rt", feature = "tokio")
))]

use std::{collections::HashMap, io, os::fd::OwnedFd};

use futures_util::StreamExt;
use ntest::timeout;
use test_log::test;
use zbus::{
    Connection, Error, MatchRule, MessageStream, block_on,
    connection::{Builder, Handover},
    interface,
    message::Type,
    names::OwnedUniqueName,
};
use zoter::{Restore, Save};

/// A service that owns a well-known name hands its connection over through
/// `Connection::hand_over`, and the record of the hand-over. The connection that takes over, with
/// the same name and interface, has the unique name of the one that was handed over, and the bus
/// has it as the owner of the well-known name still. A call that a client made before the
/// hand-over was answered once, one that it makes while no connection reads is answered by the
/// connection that takes over, and so are those that it makes after that.
#[test]
#[timeout(15000)]
fn a_service_is_handed_over_with_its_name() {
    block_on(async {
        let service = Builder::session()
            .name(NAME)
            .serve_at(PATH, Greeter)
            .build()
            .await
            .unwrap();
        let unique_name = service.unique_name().unwrap().clone();
        let client = Connection::session().await.unwrap();
        assert_eq!(greeting(&client, "before").await, "Hello before!");
        assert_eq!(owner(&client).await, unique_name);

        // The record of the hand-over, and duplicates of its descriptors, as the next instance of
        // the service gets them, once this one let go of the hand-over.
        let (record, fds) = {
            let handover = service.clone().hand_over().await.unwrap();

            assert!(service.is_closed(), "the connection is open still");
            assert_eq!(handover.unread_len(), 0);
            let mut record = vec![0; handover.saved_len().unwrap()];
            handover.save(&mut record).unwrap();
            let fds = handover
                .fds()
                .iter()
                .map(|fd| fd.try_clone_to_owned())
                .collect::<io::Result<Vec<OwnedFd>>>()
                .unwrap();

            (record, fds)
        };
        // The bus has the connection still, so the call waits for whoever takes it over.
        let calling = greeting(&client, "meanwhile");
        let taking_over = async {
            let handover = Handover::restore(&record, fds).unwrap();

            Builder::take_over(handover)
                .name(NAME)
                .serve_at(PATH, Greeter)
                .build()
                .await
                .unwrap()
        };
        let (answer, service) = futures_util::future::join(calling, taking_over).await;

        assert_eq!(answer, "Hello meanwhile!");
        assert_eq!(service.unique_name(), Some(&unique_name));
        assert_eq!(owner(&client).await, unique_name);
        assert_eq!(greeting(&client, "after").await, "Hello after!");
    });
}

/// A stream for a match rule, as the stream of the signals of a proxy is, yields the signals that
/// its connection read, and ends as the connection is handed over. The connection that takes over
/// removes the rule from the bus as it first sends, and a stream of its own adds it again: each
/// signal comes once.
#[test]
#[timeout(15000)]
fn a_signal_comes_once_to_a_connection_that_took_over() {
    block_on(async {
        let conn = Connection::session().await.unwrap();
        let emitter = Connection::session().await.unwrap();
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(emitter.unique_name().unwrap())
            .interface(NAME)
            .build()
            .unwrap();
        let mut signals = MessageStream::for_match_rule(rule.clone(), &conn, None)
            .await
            .unwrap();
        tick(&emitter, 1).await;
        assert_eq!(ticked(&mut signals).await, Some(1));

        let handover = conn.hand_over().await.unwrap();

        assert_eq!(ticked(&mut signals).await, None);
        let conn = Builder::take_over(handover).build().await.unwrap();
        let mut signals = MessageStream::for_match_rule(rule, &conn, None)
            .await
            .unwrap();
        for n in [2, 3] {
            tick(&emitter, n).await;
            assert_eq!(ticked(&mut signals).await, Some(n));
        }
    });
}

/// The match rules of a connection don't add up at the bus with each hand-over: those of its name
/// and of its stream for a match rule are the same after two hand-overs as before, as the
/// connection that takes over removes those of the one that was handed over before it adds its
/// own. The bus tells the rules of each connection, as the reference implementation and busd do:
/// on one that doesn't, such as dbus-broker, the test checks what the streams yield alone.
#[test]
#[timeout(15000)]
fn match_rules_dont_add_up_with_each_hand_over() {
    block_on(async {
        let client = Connection::session().await.unwrap();
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .interface(RULES_NAME)
            .build()
            .unwrap();
        let mut conn = Builder::session().name(RULES_NAME).build().await.unwrap();
        let mut signals = MessageStream::for_match_rule(rule.clone(), &conn, None)
            .await
            .unwrap();
        let unique_name = conn.unique_name().unwrap().clone();
        let rules = rules_of(&client, &unique_name).await;
        assert!(rules.as_ref().is_none_or(|rules| !rules.is_empty()));

        for _ in 0..2 {
            let handover = conn.hand_over().await.unwrap();
            assert!(
                signals.next().await.is_none(),
                "a stream outlived the hand-over"
            );
            conn = Builder::take_over(handover)
                .name(RULES_NAME)
                .build()
                .await
                .unwrap();
            signals = MessageStream::for_match_rule(rule.clone(), &conn, None)
                .await
                .unwrap();

            assert_eq!(rules_of(&client, &unique_name).await, rules);
        }
    });
}

/// The match rules that the bus has for the connection of `name`, sorted, as it tells them
/// (`GetAllMatchRules` of `org.freedesktop.DBus.Debug.Stats`), if it does: dbus-broker, for one,
/// has the method, but answers it with an error.
async fn rules_of(client: &Connection, name: &OwnedUniqueName) -> Option<Vec<String>> {
    let called = client
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus.Debug.Stats"),
            "GetAllMatchRules",
            &(),
        )
        .await;
    let reply = match called {
        Ok(reply) => reply,
        Err(Error::MethodError(..) | Error::FDO(_)) => return None,
        Err(e) => panic!("Failed to ask the bus for the match rules: {e}"),
    };
    let mut all: HashMap<String, Vec<String>> = reply.body().deserialize().unwrap();
    let mut rules = all.remove(name.as_str()).unwrap_or_default();
    rules.sort();

    Some(rules)
}

/// Has `emitter` emit a signal that carries `n`.
async fn tick(emitter: &Connection, n: u32) {
    emitter
        .emit_signal(None::<()>, PATH, NAME, "Tick", &n)
        .await
        .unwrap();
}

/// What the next signal of `signals` carries, if it yields one more.
async fn ticked(signals: &mut MessageStream) -> Option<u32> {
    let signal = signals.next().await?.unwrap();

    Some(signal.body().deserialize().unwrap())
}

/// What the service answers a call of `client` to its `Greet` method with, for `who`.
async fn greeting(client: &Connection, who: &str) -> String {
    client
        .call_method(Some(NAME), PATH, Some(NAME), "Greet", &who)
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

/// The unique name of the connection that the bus has as the owner of the name of the service.
async fn owner(client: &Connection) -> OwnedUniqueName {
    client
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &NAME,
        )
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

/// The interface of the service.
struct Greeter;

#[interface(name = "org.zbus.HandoverTest")]
impl Greeter {
    fn greet(&self, who: &str) -> String {
        format!("Hello {who}!")
    }
}

/// The well-known name of the service, and the name of its interface.
const NAME: &str = "org.zbus.HandoverTest";
const PATH: &str = "/org/zbus/HandoverTest";
/// The well-known name of the connection whose match rules are counted, which no other test owns.
const RULES_NAME: &str = "org.zbus.HandoverTest.Rules";
