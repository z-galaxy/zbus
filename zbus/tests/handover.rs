//! A service on a bus restarts through the file descriptor store of systemd, which hands its
//! connection over to its next instance, and the connection that takes over goes on serving the
//! same clients, under the same names, with nothing lost on the way.
//!
//! The tests run on the session bus, as a service that restarts does. Each test is the service
//! manager, through `zoter::testing::Manager`, and the test binary is the service too: a test runs
//! itself as each instance of its service, with `ROLE` set, in a process of its own, as systemd
//! runs a service, and the service takes its store with `Store::from_env` or `Store::from_passed`.
//!
//! Each test bounds its own part in time, with ntest's `timeout` on a function of its own that it
//! calls, rather than on the test, which would have each instance run on a thread of ntest's: an
//! instance takes its store from the environment, which no other thread may read or write
//! meanwhile, so it runs on the thread that libtest runs the test on, whose only other thread,
//! libtest's own, waits for the test to end.

#![cfg(all(
    target_os = "linux",
    feature = "handover",
    feature = "proxy",
    any(feature = "default-rt", feature = "tokio")
))]

use std::{
    collections::HashMap,
    env,
    fs::File,
    io::{self, Read},
    iter,
    os::{fd::OwnedFd, unix::net::UnixStream},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use futures_util::StreamExt;
use ntest::timeout;
use test_log::test;
use zbus::{
    Connection, Error, block_on,
    connection::{Builder, handover::Store},
    fdo::{DBusProxy, NameOwnerChangedStream},
    interface,
    names::OwnedUniqueName,
    object_server::Interface,
};
use zoter::testing::Manager;

/// A service that restarts through the file descriptor store of systemd, which a fake service
/// manager keeps here, hands its connection over to the store (`Connection::hand_over`) as it
/// stops, and its next instance goes on with it (`Builder::take_over`), under the unique name of
/// the connection that was handed over, which the bus has as the owner of the name of the service
/// still, and takes the hand-over out of the store. A call that a client made before the hand-over
/// was answered once, one that it makes while no instance runs is answered by the next instance,
/// and so are those that it makes after that. The interface goes on counting them from the count
/// of the one that was handed over, and the bus has the same match rules for the connection as
/// before, where it tells them, none of them for the `NameAcquired` signals of the name, as the
/// build asks not to queue for it: the next instance removes them, then adds back the one that it
/// needs to watch the name. The first instance takes its store from the environment
/// (`Store::from_env`), and the second takes what systemd passed it itself, a socket of its own
/// among them, which it keeps, and gives it to `Store::from_passed`.
#[test]
fn a_service_restarts_through_the_store() {
    if serves() {
        return;
    }

    restart_through_the_store();
}

/// The part of `a_service_restarts_through_the_store` that the test runs itself.
#[timeout(30000)]
fn restart_through_the_store() {
    block_on(async {
        let mut manager = Manager::new().unwrap();
        let client = Connection::session().await.unwrap();
        let mut owners = owners_of(&client, STORE_NAME).await;
        let test = "a_service_restarts_through_the_store";
        let service = Service::greeter(STORE_NAME);
        let first = service.start(&manager, test);
        let unique_name = new_owner(&mut owners, None).await;
        assert_eq!(
            greeting(&client, STORE_NAME, "before").await,
            "Hello before!"
        );
        let rules = rules_of(&client, &unique_name).await;
        assert_none_acquired(&rules);

        stop(first);

        assert_eq!(manager.stored_names(), ["service/state", "service/fds"]);
        let (own_socket, _peer) = UnixStream::pair().unwrap();
        manager.add_socket(OWN_SOCKET, own_socket.into());
        let service = Service {
            from_passed: true,
            ..service
        };
        // The bus has the connection still, so the call waits for whoever takes it over.
        let calling = greeting(&client, STORE_NAME, "meanwhile");
        let starting = async { service.start(&manager, test) };
        let (answer, second) = futures_util::future::join(calling, starting).await;
        assert_eq!(answer, "Hello meanwhile!");
        manager.barrier(WAIT).unwrap();
        assert!(manager.stored_names().is_empty());
        assert_eq!(manager.take_removed(), ["service/fds", "service/state"]);
        assert_eq!(owner(&client, STORE_NAME).await, unique_name);
        assert_eq!(rules_of(&client, &unique_name).await, rules);
        assert_eq!(greeting(&client, STORE_NAME, "after").await, "Hello after!");
        assert_eq!(greeted(&client, STORE_NAME).await, 3);
        stop(second);
    });
}

/// The next instance of a service connects afresh, under a unique name of its own, where what the
/// previous one handed over to the store can't be taken over: where it can't be taken out of the
/// store, as a state that isn't one of a hand-over, or the file descriptors of a hand-over without
/// its state, where the hand-over holds no connection, and where the record of the connection
/// can't be read, as one that a later version of zbus saved may not be. The bus has the connection
/// that was handed over as the owner of the name of the service until it finds the connection
/// gone, which the test keeps for a moment after the next instance took over, as the service lets
/// no other connection take the name, so the next instance waits for that. Its interface counts
/// afresh.
#[test]
fn a_service_that_cant_be_taken_over_connects_afresh() {
    if serves() {
        return;
    }

    restart_onto_what_cant_be_taken_over();
}

/// The part of `a_service_that_cant_be_taken_over_connects_afresh` that the test runs itself.
#[timeout(30000)]
fn restart_onto_what_cant_be_taken_over() {
    block_on(async {
        let client = Connection::session().await.unwrap();
        // What the store holds in place of the hand-over in each case, with the socket of the
        // connection that was handed over in all but the last. No record of a hand-over is empty,
        // as that of a file descriptor alone is.
        type PutBack = fn(&Manager, OwnedFd);
        let cases: [(&str, PutBack); 4] = [
            (AFRESH_NAMES[0], |manager, socket| {
                manager.replace_store(vec![(format!("{KEY}/state"), socket)]);
            }),
            (AFRESH_NAMES[1], |manager, socket| {
                zoter_store(manager)
                    .hand_over(&[][..], [(0, socket)])
                    .unwrap();
            }),
            (AFRESH_NAMES[2], |manager, socket| {
                manager.replace_store(vec![(format!("{KEY}/fds"), socket)]);
            }),
            (AFRESH_NAMES[3], |manager, _socket| {
                zoter_store(manager)
                    .hand_over(&[][..], iter::empty::<(u64, OwnedFd)>())
                    .unwrap();
            }),
        ];
        for (name, put_back) in cases {
            let manager = Manager::new().unwrap();
            let mut owners = owners_of(&client, name).await;
            let test = "a_service_that_cant_be_taken_over_connects_afresh";
            let service = Service {
                exclusive: true,
                ..Service::greeter(name)
            };
            let first = service.start(&manager, test);
            let unique_name = new_owner(&mut owners, None).await;
            stop(first);
            // The socket of the connection, the first file descriptor of the one item of the
            // hand-over, goes back to the store.
            let socket = {
                let mut passed = manager.passed().unwrap();
                let mut restored = zoter_store(&manager)
                    .take_over(&mut passed)
                    .unwrap()
                    .unwrap();
                let mut items = restored.take_items();
                let (_record, fds) = items
                    .next()
                    .unwrap()
                    .restore::<(Vec<u8>, Vec<OwnedFd>)>()
                    .unwrap();

                fds.into_iter().next().unwrap()
            };
            // `take_over` asks the manager to remove the hand-over from the store, and tells it
            // that the service has started (`READY=1`), which the manager deals with on a thread
            // of its own. The barrier waits until it has, so that none of those removals takes
            // out the socket that goes back, and the notifications so far are dropped, so that
            // the `READY=1` that `wait_for` waits for below is the next instance's.
            manager.barrier(WAIT).unwrap();
            let _ = manager.take_notifications();
            let second = {
                // The test keeps the socket open too, for a moment after the next instance took
                // over, or tried to, and went on to request the name, so that the bus has the
                // connection that was handed over own the name meanwhile.
                let _kept = socket.try_clone().unwrap();
                put_back(&manager, socket);

                let second = service.start(&manager, test);

                manager.wait_for("READY=1", WAIT).unwrap();
                thread::sleep(Duration::from_millis(500));

                second
            };

            let new_name = new_owner(&mut owners, Some(&unique_name)).await;
            assert_ne!(new_name, unique_name, "{name}");
            assert_eq!(greeting(&client, name, "after").await, "Hello after!");
            assert_eq!(greeted(&client, name).await, 1, "{name}");
            stop(second);
        }
    });
}

/// An interface whose methods that save and resume its state have the names of the methods of
/// `Interface` that call them goes on from the count of the interface that was handed over, with
/// `Interface` in scope, as it is here, and its method that resumes taking `&self`.
#[test]
fn state_methods_may_have_the_names_of_those_of_interface() {
    if serves() {
        return;
    }

    restart_with_state_methods_of_those_names();
}

/// The part of `state_methods_may_have_the_names_of_those_of_interface` that the test runs itself.
#[timeout(30000)]
fn restart_with_state_methods_of_those_names() {
    block_on(async {
        let manager = Manager::new().unwrap();
        let client = Connection::session().await.unwrap();
        let mut owners = owners_of(&client, COUNTER_NAME).await;
        let test = "state_methods_may_have_the_names_of_those_of_interface";
        let service = Service {
            counter: true,
            ..Service::greeter(COUNTER_NAME)
        };
        let first = service.start(&manager, test);
        new_owner(&mut owners, None).await;
        assert_eq!(counted(&client).await, 1);

        stop(first);
        let second = service.start(&manager, test);

        assert_eq!(counted(&client).await, 2);
        stop(second);
    });
}

/// A program that no service manager runs, where `$NOTIFY_SOCKET` is empty, as where it is unset,
/// has no store, and the environment is left as it was, with what it tells of file descriptors
/// passed to another process. The program runs in a process of its own, as no test may change the
/// environment of a process that runs other tests.
#[test]
fn a_program_without_a_service_manager_has_no_store() {
    if env::var_os(ROLE).is_some() {
        // SAFETY: The program runs in a process of its own, whose only other thread, libtest's,
        // waits for the test to end and reads or writes no environment meanwhile, and where
        // nothing took the file descriptors that the environment tells of, which are those of
        // another process.
        let store = unsafe { Store::from_env(KEY) }.unwrap();
        assert!(store.is_none(), "{store:?}");
        assert_eq!(env::var("LISTEN_PID").unwrap(), "1");
        assert_eq!(env::var("LISTEN_FDS").unwrap(), "1");
        let (socket, _peer) = UnixStream::pair().unwrap();
        let mut passed = vec![(format!("{KEY}/state"), socket.into())];
        let store = Store::from_passed(KEY, &mut passed).unwrap();
        assert!(store.is_none(), "{store:?}");
        assert_eq!(passed.len(), 1);

        return;
    }

    run_without_a_service_manager();
}

/// The part of `a_program_without_a_service_manager_has_no_store` that the test runs itself.
#[timeout(30000)]
fn run_without_a_service_manager() {
    let status = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "a_program_without_a_service_manager_has_no_store",
            "--nocapture",
        ])
        .env(ROLE, "program")
        .env("NOTIFY_SOCKET", "")
        .env("LISTEN_PID", "1")
        .env("LISTEN_FDS", "1")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

/// A program that a service manager runs, whose environment tells of a file descriptor that it
/// passed and that isn't open, as one that the program closed, fails to take its store with the
/// I/O error of that file descriptor, and takes no file descriptor that the store opens in its
/// place, and the environment no longer tells of it. The program runs in a process of its own, as
/// in `a_program_without_a_service_manager_has_no_store`, with no file descriptor 3.
#[test]
fn a_passed_file_descriptor_that_isnt_open_fails_the_store() {
    if env::var_os(ROLE).is_some() {
        // SAFETY: The call reads and writes no memory, and does nothing to the file descriptor,
        // which isn't open, as the test checks.
        let flags = unsafe { libc::fcntl(3, libc::F_GETFD) };
        let error = io::Error::last_os_error();
        assert_eq!((flags, error.raw_os_error()), (-1, Some(libc::EBADF)));
        // SAFETY: As in `a_program_without_a_service_manager_has_no_store`, but for the file
        // descriptor that the environment tells of, which nothing owns, as it isn't open.
        let store = unsafe { Store::from_env(KEY) };
        let Err(Error::Handover(e)) = &store else {
            panic!("expected `Error::Handover`, got {store:?}");
        };
        assert_eq!(e.raw_os_error(), Some(libc::EBADF), "{e:?}");
        for var in ["LISTEN_PID", "LISTEN_FDS"] {
            assert!(env::var_os(var).is_none(), "${var} is still set");
        }

        return;
    }

    run_with_a_passed_file_descriptor_that_isnt_open();
}

/// The part of `a_passed_file_descriptor_that_isnt_open_fails_the_store` that the test runs
/// itself.
#[timeout(30000)]
fn run_with_a_passed_file_descriptor_that_isnt_open() {
    let manager = Manager::new().unwrap();
    // The shell runs the program in its place, as `Manager::command` does, with file descriptor 3
    // closed, which `$LISTEN_FDS` tells of.
    let status = Command::new("sh")
        .args([
            "-c",
            r#"LISTEN_PID=$$ exec "$0" --exact "$1" --nocapture 3<&-"#,
        ])
        .arg(env::current_exe().unwrap())
        .arg("a_passed_file_descriptor_that_isnt_open_fails_the_store")
        .env(ROLE, "program")
        .env("NOTIFY_SOCKET", manager.notify_socket())
        .env("FDSTORE", manager.store_max().to_string())
        .env("LISTEN_FDS", "1")
        .env_remove("LISTEN_FDNAMES")
        .env_remove("LISTEN_PIDFDID")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

/// A program that a service manager runs, and that has as many file descriptors open as its soft
/// limit lets it, takes its store all the same, as the store raises the limit before it opens file
/// descriptors of its own. The program runs in a process of its own, as in
/// `a_program_without_a_service_manager_has_no_store`, as the limit is that of the process.
#[test]
fn a_program_that_used_up_its_soft_limit_of_file_descriptors_takes_its_store() {
    if env::var_os(ROLE).is_some() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is the `rlimit` that the call writes.
        let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert_eq!(ret, 0, "{}", io::Error::last_os_error());
        // A soft limit below the hard one, as the 1024 of systemd is below `LimitNOFILE=`, and
        // one that leaves room under the hard one, however low that is.
        limit.rlim_cur = (limit.rlim_max / 2).min(256);
        // SAFETY: `limit` is the `rlimit` that the call reads.
        let ret = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
        assert_eq!(ret, 0, "{}", io::Error::last_os_error());
        let mut files = vec![];
        let error = loop {
            match File::open("/dev/null") {
                Ok(file) => files.push(file),
                Err(e) => break e,
            }
        };
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE), "{error:?}");
        // SAFETY: As in `a_program_without_a_service_manager_has_no_store`, but for the
        // environment, which tells of no file descriptor.
        let store = unsafe { Store::from_env(KEY) }.unwrap();
        assert!(store.is_some(), "{store:?}");

        return;
    }

    run_with_a_used_up_soft_limit_of_file_descriptors();
}

/// The part of `a_program_that_used_up_its_soft_limit_of_file_descriptors_takes_its_store` that
/// the test runs itself.
#[timeout(30000)]
fn run_with_a_used_up_soft_limit_of_file_descriptors() {
    let manager = Manager::new().unwrap();
    let status = manager
        .command(env::current_exe().unwrap())
        .unwrap()
        .args([
            "--exact",
            "a_program_that_used_up_its_soft_limit_of_file_descriptors_takes_its_store",
            "--nocapture",
        ])
        .env(ROLE, "program")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}

/// A service that a test runs, which serves `Greeter` at `PATH`, or `Counter` if `counter`, under
/// `name`.
#[derive(Clone, Copy, Debug)]
struct Service {
    name: &'static str,
    counter: bool,
    /// Whether the service lets no other connection take its name.
    exclusive: bool,
    /// Whether the service takes what systemd passed it itself, and gives it to
    /// `Store::from_passed`, rather than take it with `Store::from_env`.
    from_passed: bool,
}

impl Service {
    /// The service that serves `Greeter` under `name`, as any connection would.
    fn greeter(name: &'static str) -> Self {
        Self {
            name,
            counter: false,
            exclusive: false,
            from_passed: false,
        }
    }

    /// Start an instance of the service, as `manager` does: the test binary, which runs `test`
    /// alone, which serves as the instance (`serves`), as the environment tells it.
    fn start(&self, manager: &Manager, test: &str) -> Child {
        let mut command = manager.command(env::current_exe().unwrap()).unwrap();
        command
            .args(["--exact", test, "--nocapture"])
            .env(ROLE, "service")
            .env(NAME_VAR, self.name)
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
        for (var, set) in [
            (COUNTER_VAR, self.counter),
            (EXCLUSIVE_VAR, self.exclusive),
            (FROM_PASSED_VAR, self.from_passed),
        ] {
            if set {
                command.env(var, "1");
            }
        }

        command.spawn().unwrap()
    }
}

/// Serve as an instance of the service, where the environment tells the process to, and say
/// whether it did: go on with the connection that the previous instance handed over to the store,
/// if any, and hand it over to the next instance once the standard input ends, as the test stops
/// this one.
fn serves() -> bool {
    if env::var_os(ROLE).is_none() {
        return false;
    }
    let mut store = if env::var_os(FROM_PASSED_VAR).is_some() {
        // SAFETY: The service runs in a process of its own, whose only other thread, libtest's,
        // waits for the test to end and reads or writes no environment meanwhile, and where
        // nothing took the file descriptors that the manager passed.
        let mut passed = unsafe { zoter::Passed::from_env() }.unwrap().into_vec();
        let store = Store::from_passed(KEY, &mut passed).unwrap();
        // The socket of the service's own is left to it.
        let names: Vec<_> = passed.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, [OWN_SOCKET]);

        store
    } else {
        // SAFETY: As above.
        unsafe { Store::from_env(KEY) }.unwrap()
    };
    assert!(store.is_some(), "no store");
    let name = env::var(NAME_VAR).unwrap();
    // A thread waits for the standard input to end, so that the connection serves its clients
    // meanwhile.
    let (stop, stopped) = tokio::sync::oneshot::channel();
    thread::spawn(move || {
        io::stdin().read_to_end(&mut Vec::new()).unwrap();
        let _ = stop.send(());
    });

    block_on(async move {
        let builder = Builder::session()
            .take_over(store.as_mut())
            .name(name.as_str())
            .allow_name_replacements(env::var_os(EXCLUSIVE_VAR).is_none());
        let builder = if env::var_os(COUNTER_VAR).is_some() {
            builder.serve_at(PATH, Counter::default())
        } else {
            builder.serve_at(PATH, Greeter::default())
        };
        let conn = builder.build().await.unwrap();

        stopped.await.unwrap();
        conn.clone().hand_over(store.unwrap()).await.unwrap();

        assert!(conn.is_closed(), "the connection is open still");
    });

    true
}

/// Stop an instance of the service, and check that it exits successfully. Waiting for it closes
/// its standard input, which has it hand over.
fn stop(mut instance: Child) {
    let status = instance.wait().unwrap();
    assert!(status.success(), "{status}");
}

/// The store of the service that `manager` runs, as zoter has it, for the test to take a hand-over
/// out of it and to put one in.
fn zoter_store(manager: &Manager) -> zoter::Store {
    zoter::testing::store(manager.notify_socket(), KEY, manager.store_max()).unwrap()
}

/// The stream of the changes of the owner of `name`, which `client` gets from now on.
async fn owners_of(client: &Connection, name: &str) -> NameOwnerChangedStream {
    DBusProxy::new(client)
        .await
        .unwrap()
        .receive_name_owner_changed_with_args(&[(0, name)])
        .await
        .unwrap()
}

/// The next owner of the name of `owners` that isn't `previous_owner`.
async fn new_owner(
    owners: &mut NameOwnerChangedStream,
    previous_owner: Option<&OwnedUniqueName>,
) -> OwnedUniqueName {
    loop {
        let changed = owners.next().await.unwrap();
        let args = changed.args().unwrap();
        if let Some(owner) = args.new_owner().as_ref()
            && previous_owner.is_none_or(|previous| owner != previous)
        {
            return owner.to_owned().into();
        }
    }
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

/// Asserts that `rules`, as `rules_of` gives them, have none for the `NameAcquired` signals of a
/// name: a connection doesn't watch those of a name that it asked not to queue for, as a build
/// does.
fn assert_none_acquired(rules: &Option<Vec<String>>) {
    let acquired = rules
        .iter()
        .flatten()
        .find(|rule| rule.contains("member='NameAcquired'"));
    assert!(acquired.is_none(), "{acquired:?}");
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

/// How many calls the `Counter` of the service that owns `COUNTER_NAME` had, as it answers one
/// more of `client`, which it counts.
async fn counted(client: &Connection) -> u64 {
    client
        .call_method(
            Some(COUNTER_NAME),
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

/// The name of the interface of the service.
const NAME: &str = "org.zbus.HandoverTest";
const PATH: &str = "/org/zbus/HandoverTest";
/// The well-known names of the services that restart through the store, which no other test owns.
const STORE_NAME: &str = "org.zbus.HandoverTest.Store";
const AFRESH_NAMES: [&str; 4] = [
    "org.zbus.HandoverTest.Afresh.Store",
    "org.zbus.HandoverTest.Afresh.Record",
    "org.zbus.HandoverTest.Afresh.Fds",
    "org.zbus.HandoverTest.Afresh.Empty",
];
const COUNTER_NAME: &str = "org.zbus.HandoverTest.Counter";
/// The key of the store that the services hand over under.
const KEY: &str = "service";
/// The name of the socket of the service's own, which systemd passes it along with the hand-over.
const OWN_SOCKET: &str = "service.socket";
/// What tells the test binary to serve as an instance of a service, and how.
const ROLE: &str = "ZBUS_TEST_ROLE";
const NAME_VAR: &str = "ZBUS_TEST_NAME";
const COUNTER_VAR: &str = "ZBUS_TEST_COUNTER";
const EXCLUSIVE_VAR: &str = "ZBUS_TEST_EXCLUSIVE";
const FROM_PASSED_VAR: &str = "ZBUS_TEST_FROM_PASSED";
/// How long the test waits for what should come soon, rather than hang if it never does.
const WAIT: Duration = Duration::from_secs(10);
