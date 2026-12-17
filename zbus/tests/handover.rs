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

use std::{
    collections::HashMap,
    os::fd::OwnedFd,
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use futures_util::StreamExt;
use ntest::timeout;
use test_log::test;
use zbus::{
    Connection, Error, MatchRule, MessageStream, block_on, connection::Builder, interface,
    message::Type, names::OwnedUniqueName, object_server::Interface,
};
use zoter::{
    Restored, Store,
    testing::{self, Manager},
};

/// A service that restarts through the file descriptor store of systemd, which a fake service
/// manager keeps here, hands its connection over to the store (`Connection::hand_over`), and the
/// next instance goes on with it (`Builder::take_over`), under the unique name of the connection
/// that was handed over, which the bus has as the owner of the name of the service still. A call
/// that a client made before the hand-over was answered once, one that it makes while no
/// connection reads is answered by the connection that takes over, and so are those that it makes
/// after that. The interface goes on counting them from the count of the one that was handed over,
/// and the bus has the same match rules for the connection as before, where it tells them, but for
/// that of the `NameAcquired` signals of the name (`but_acquired`).
#[test]
#[timeout(15000)]
fn a_service_restarts_through_the_store() {
    block_on(async {
        let manager = Manager::new().unwrap();
        let client = Connection::session().await.unwrap();
        let service = start(&manager, STORE_NAME).await;
        let unique_name = service.unique_name().unwrap().clone();
        assert_eq!(
            greeting(&client, STORE_NAME, "before").await,
            "Hello before!"
        );
        let rules = rules_of(&client, &unique_name).await;

        let stored = service.clone().hand_over(store_of(&manager)).await.unwrap();

        assert_eq!(stored.items(), 1);
        assert!(service.is_closed(), "the connection is open still");
        // The bus has the connection still, so the call waits for whoever takes it over.
        let calling = greeting(&client, STORE_NAME, "meanwhile");
        let (answer, service) =
            futures_util::future::join(calling, start(&manager, STORE_NAME)).await;
        assert_eq!(answer, "Hello meanwhile!");
        assert_eq!(service.unique_name(), Some(&unique_name));
        assert_eq!(owner(&client, STORE_NAME).await, unique_name);
        assert_eq!(rules_of(&client, &unique_name).await, but_acquired(rules));
        assert_eq!(greeting(&client, STORE_NAME, "after").await, "Hello after!");
        assert_eq!(greeted(&client, STORE_NAME).await, 3);
    });
}

/// The next instance of a service connects afresh, under a unique name of its own, where what the
/// previous one handed over to the store can't be taken over, as a record that a later version of
/// zbus saved may not be. The bus has the connection that was handed over as the owner of the name
/// of the service until it finds the connection gone, as the service let no other connection take
/// the name, so the next instance waits for that. Its interface counts afresh.
#[test]
#[timeout(15000)]
fn a_service_that_cant_be_taken_over_connects_afresh() {
    block_on(async {
        let manager = Manager::new().unwrap();
        let client = Connection::session().await.unwrap();
        let service = Builder::session()
            .name(AFRESH_NAME)
            .allow_name_replacements(false)
            .serve_at(PATH, Greeter::default())
            .build()
            .await
            .unwrap();
        let unique_name = service.unique_name().unwrap().clone();
        service.hand_over(store_of(&manager)).await.unwrap();
        // The socket of the connection, the first descriptor of the item, goes back to the store
        // with no record, which no version of zbus takes over, and stays open for a moment more
        // than the store keeps it.
        let (socket, kept) = {
            let mut restored = taken_over(&manager).unwrap();
            let mut items = restored.take_items();
            let (_record, fds) = items
                .next()
                .unwrap()
                .restore::<(Vec<u8>, Vec<OwnedFd>)>()
                .unwrap();
            let socket = fds.into_iter().next().unwrap();
            let kept = socket.try_clone().unwrap();

            (socket, kept)
        };
        store_of(&manager)
            .hand_over(&[][..], [(0, socket)])
            .unwrap();
        thread::spawn(move || {
            let _kept = kept;
            thread::sleep(Duration::from_millis(500));
        });

        let service = start(&manager, AFRESH_NAME).await;

        let new_name = service.unique_name().unwrap().clone();
        assert_ne!(new_name, unique_name);
        assert_eq!(owner(&client, AFRESH_NAME).await, new_name);
        assert_eq!(
            greeting(&client, AFRESH_NAME, "after").await,
            "Hello after!"
        );
        assert_eq!(greeted(&client, AFRESH_NAME).await, 1);
    });
}

/// A stream for a match rule, as the stream of the signals of a proxy is, yields the signals that
/// its connection read, and ends as the connection is handed over. The bus keeps the rule, and the
/// connection that takes over holds the signals that come in for it, while no connection reads and
/// after, until a stream of its own for the rule yields them, ahead of those that come in later:
/// each signal comes once.
#[test]
#[timeout(15000)]
fn a_signal_comes_once_to_a_connection_that_took_over() {
    block_on(async {
        let manager = Manager::new().unwrap();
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

        conn.hand_over(store_of(&manager)).await.unwrap();

        assert_eq!(ticked(&mut signals).await, None);
        tick(&emitter, 2).await;
        let conn = Builder::session()
            .take_over(taken_over(&manager))
            .build()
            .await
            .unwrap();
        tick(&emitter, 3).await;
        let mut signals = MessageStream::for_match_rule(rule, &conn, None)
            .await
            .unwrap();
        tick(&emitter, 4).await;
        for n in 2..=4 {
            assert_eq!(ticked(&mut signals).await, Some(n));
        }
    });
}

/// The match rules of a connection don't add up at the bus with each hand-over: those of its name
/// and of its stream for a match rule are the same after each of two hand-overs as before, with no
/// copy to spare, but for that of the `NameAcquired` signals of its name (`but_acquired`), once
/// the bus took in what the connection that was handed over left to write (`caught_up`). The
/// bus tells the rules of each connection, as the reference implementation and busd do: on one
/// that doesn't, such as dbus-broker, the test only checks that the stream of the connection that
/// was handed over ends.
#[test]
#[timeout(15000)]
fn match_rules_dont_add_up_with_each_hand_over() {
    block_on(async {
        let manager = Manager::new().unwrap();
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
        let rules = but_acquired(rules);

        for _ in 0..2 {
            conn.hand_over(store_of(&manager)).await.unwrap();
            assert!(
                signals.next().await.is_none(),
                "a stream outlived the hand-over"
            );
            conn = Builder::session()
                .take_over(taken_over(&manager))
                .name(RULES_NAME)
                .build()
                .await
                .unwrap();
            signals = MessageStream::for_match_rule(rule.clone(), &conn, None)
                .await
                .unwrap();
            // The removals of the rules that no stream held are among what the connection that was
            // handed over left to write, which the connection that took over writes on a task of
            // its own: the build makes no call to the bus that would wait for them.
            caught_up(&conn).await;

            assert_eq!(rules_of(&client, &unique_name).await, rules);
        }
    });
}

/// An interface whose methods that save and resume its state have the names of the methods of
/// `Interface` that call them goes on from the count of the interface that was handed over, with
/// `Interface` in scope, as it is here, and its method that resumes taking `&self`.
#[test]
#[timeout(15000)]
fn state_methods_may_have_the_names_of_those_of_interface() {
    block_on(async {
        let manager = Manager::new().unwrap();
        let service = Builder::session()
            .serve_at(PATH, Counter::default())
            .build()
            .await
            .unwrap();
        let unique_name = service.unique_name().unwrap().clone();
        let client = Connection::session().await.unwrap();
        assert_eq!(counted(&client, &unique_name).await, 1);

        service.hand_over(store_of(&manager)).await.unwrap();
        let _service = Builder::session()
            .take_over(taken_over(&manager))
            .serve_at(PATH, Counter::default())
            .build()
            .await
            .unwrap();

        assert_eq!(counted(&client, &unique_name).await, 2);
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

/// Wait for the bus to take in what `conn` sent it so far, and what the connection that it took
/// over left it to write, which it writes first: the bus takes in the messages of a connection in
/// the order that they come in, so it has taken those in once it answers a call of the connection.
async fn caught_up(conn: &Connection) {
    conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetId",
        &(),
    )
    .await
    .unwrap();
}

/// `rules`, as `rules_of` gives them, but for that of the `NameAcquired` signals of the name of the
/// connection: the connection leaves the rule at the bus once it owns the name, with no stream for
/// it, which the hand-over removes, as it does each rule that no stream holds, and the connection
/// that takes over has the name with no call to the bus.
fn but_acquired(rules: Option<Vec<String>>) -> Option<Vec<String>> {
    rules.map(|mut rules| {
        rules.retain(|rule| !rule.contains("member='NameAcquired'"));

        rules
    })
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

/// An instance of the service that owns `name`, which goes on from what the previous instance
/// handed over to the store that `manager` keeps, if anything, and connects to the session bus
/// otherwise.
async fn start(manager: &Manager, name: &str) -> Connection {
    Builder::session()
        .take_over(taken_over(manager))
        .name(name)
        .serve_at(PATH, Greeter::default())
        .build()
        .await
        .unwrap()
}

/// What the previous instance of the service that `manager` runs handed over to its store, if
/// anything, as the next instance takes it over.
fn taken_over(manager: &Manager) -> Option<Restored> {
    let mut passed = manager.passed().unwrap();

    store_of(manager).take_over(&mut passed).unwrap()
}

/// The store of the service that `manager` runs.
fn store_of(manager: &Manager) -> Store {
    testing::store(manager.notify_socket(), "service", manager.store_max()).unwrap()
}

/// What the service that owns `name` answers a call of `client` to its `Greet` method with, for
/// `who`.
async fn greeting(client: &Connection, name: &str, who: &str) -> String {
    client
        .call_method(Some(name), PATH, Some(NAME), "Greet", &who)
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

/// How many greetings the service that owns `name` gave, as it answers a call of `client` to its
/// `Greeted` method.
async fn greeted(client: &Connection, name: &str) -> u64 {
    client
        .call_method(Some(name), PATH, Some(NAME), "Greeted", &())
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

/// The unique name of the connection that the bus has as the owner of `name`.
async fn owner(client: &Connection, name: &str) -> OwnedUniqueName {
    client
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &name,
        )
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

/// How many calls the `Counter` of the connection `name` had, as it answers one more of `client`,
/// which it counts.
async fn counted(client: &Connection, name: &OwnedUniqueName) -> u64 {
    client
        .call_method(
            Some(name),
            PATH,
            Some(<Counter as Interface>::name()),
            "Count",
            &(),
        )
        .await
        .unwrap()
        .body()
        .deserialize()
        .unwrap()
}

/// The interface of the service, which counts the greetings that it gave, and goes on from the
/// count of the interface that was handed over.
#[derive(Default)]
struct Greeter {
    greeted: u64,
}

#[interface(name = "org.zbus.HandoverTest")]
impl Greeter {
    fn greet(&mut self, who: &str) -> String {
        self.greeted += 1;

        format!("Hello {who}!")
    }

    fn greeted(&self) -> u64 {
        self.greeted
    }

    #[zbus(save)]
    fn save(&self) -> u64 {
        self.greeted
    }

    #[zbus(resume)]
    fn resume(&mut self, greeted: u64) {
        self.greeted = greeted;
    }
}

/// An interface that counts the calls to it, and goes on from the count of the interface that was
/// handed over, through methods that have the names of the methods of `Interface` that call them.
/// The one that resumes takes `&self`: a method call of it on the `&mut self` of
/// `Interface::resume_state` would find that method instead, where `Interface` is in scope.
#[derive(Default)]
struct Counter {
    count: AtomicU64,
}

#[interface(name = "org.zbus.HandoverTest.Counter")]
impl Counter {
    /// The number of calls to this method, this one included.
    fn count(&self) -> u64 {
        self.count.fetch_add(1, Ordering::Relaxed) + 1
    }

    #[zbus(save)]
    fn save_state(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    #[zbus(resume)]
    fn resume_state(&self, count: u64) {
        self.count.store(count, Ordering::Relaxed);
    }
}

/// The well-known name of the service, and the name of its interface.
const NAME: &str = "org.zbus.HandoverTest";
const PATH: &str = "/org/zbus/HandoverTest";
/// The well-known name of the connection whose match rules are counted, which no other test owns.
const RULES_NAME: &str = "org.zbus.HandoverTest.Rules";
/// The well-known names of the services that restart through the store, which no other test owns.
const STORE_NAME: &str = "org.zbus.HandoverTest.Store";
const AFRESH_NAME: &str = "org.zbus.HandoverTest.Afresh";
