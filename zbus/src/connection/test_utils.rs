//! Helpers that the tests of several modules of the connection share.

use std::{
    io,
    os::{fd::BorrowedFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use futures_util::future::join;

use crate::{
    Connection, Guid, Message, MessageStream, OwnedMatchRule, Result,
    connection::{
        Builder,
        socket::{BoxedSplit, ReadHalf, Split, WriteHalf},
    },
    runtime::{
        Runtime,
        io::{Reader, RegisteredIo, UnixOps, registered},
    },
};

/// A peer-to-peer connection over one end of a unix socket pair, on `runtime`, through a write
/// half of your own, and the other end of the pair. The half can resume writes if `cap` is
/// some, and then takes at most that many bytes in each call to `sendmsg`. It fails the call
/// numbered `fail_at`, if any.
pub(crate) async fn over_a_half_of_your_own(
    runtime: &Runtime,
    cap: Option<usize>,
    fail_at: Option<usize>,
) -> (Connection, UnixStream, Arc<Counts>) {
    let (split, theirs, counts) = halves_of_your_own(runtime, cap, fail_at);
    let conn = Builder::authenticated_socket(split, Guid::generate())
        .on_runtime(runtime)
        .p2p()
        .build()
        .await
        .unwrap();

    (conn, theirs, counts)
}

/// As `over_a_half_of_your_own`, but a connection to a bus, which the test plays through the
/// other end of the pair, with no handshake and no call to the bus.
pub(crate) async fn to_a_bus_over_a_half_of_your_own(
    runtime: &Runtime,
    cap: Option<usize>,
    fail_at: Option<usize>,
) -> (Connection, UnixStream, Arc<Counts>) {
    let (split, theirs, counts) = halves_of_your_own(runtime, cap, fail_at);
    let conn = Builder::authenticated_socket(split, Guid::generate())
        .on_runtime(runtime)
        .build()
        .await
        .unwrap();
    assert!(conn.is_bus());

    (conn, theirs, counts)
}

/// What was asked of an [`OfYourOwn`], and whether its flushes wait.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    /// How many sends it was handed whole.
    pub(crate) whole: AtomicUsize,
    /// How many times it was flushed.
    pub(crate) flushes: AtomicUsize,
    /// Whether a flush waits for good, as that of a half that holds on to what it took while
    /// its peer doesn't read, while the test has it so.
    pub(crate) flushes_wait: AtomicBool,
}

/// The most that a write half of your own that can resume writes takes in a call to `sendmsg`.
pub(crate) const CAP: usize = 16;
/// The most that a write half of your own that can resume writes takes in a call to `sendmsg`
/// for a send of a message longer than the socket holds, which would take tens of thousands of
/// calls of `CAP` bytes. It still takes such a message in several calls.
pub(crate) const BIG_CAP: usize = 64 * 1024;

/// Waits for the streams for `rule` of `conn`, such as that of the task that watches a name, to
/// take in every signal that their queue holds, then for one more reply, which gives what took the
/// last of them the time to be done with it. The bus that `bus` plays answers the pings through
/// `answer`, which takes the next call off the bus as the tests of the caller do.
pub(crate) async fn taken_in<A>(
    conn: &Connection,
    bus: &mut MessageStream,
    rule: &OwnedMatchRule,
    answer: A,
) where
    A: AsyncFn(&mut MessageStream, &str) -> Message,
{
    while !conn.inner.subscriptions.lock().await[rule].1.is_empty() {
        ping(conn, bus, &answer).await;
    }
    ping(conn, bus, answer).await;
}

/// Has `conn` call the bus that `bus` plays, which answers through `answer`, and waits for the
/// reply, which comes in after whatever the bus sent before.
pub(crate) async fn ping<A>(conn: &Connection, bus: &mut MessageStream, answer: A)
where
    A: AsyncFnOnce(&mut MessageStream, &str) -> Message,
{
    let (pinged, _) = join(
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus.Peer"),
            "Ping",
            &(),
        ),
        answer(bus, "Ping"),
    )
    .await;
    pinged.unwrap();
}

/// The halves of one end of a unix socket pair, on `runtime`, whose write half is of your own,
/// as `over_a_half_of_your_own` takes them, and the other end of the pair.
fn halves_of_your_own(
    runtime: &Runtime,
    cap: Option<usize>,
    fail_at: Option<usize>,
) -> (BoxedSplit, UnixStream, Arc<Counts>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    let socket = Arc::new(registered(runtime, ours, UnixOps).unwrap());
    let counts = Arc::new(Counts::default());
    let half = OfYourOwn {
        socket: socket.clone(),
        cap,
        calls: 0,
        fail_at,
        counts: counts.clone(),
    };
    let split = Split::new(
        Box::new(Reader::new(socket)) as Box<dyn ReadHalf>,
        Box::new(half) as Box<dyn WriteHalf>,
    );

    (split, theirs, counts)
}

/// A write half of your own, over a unix socket that zbus drives.
#[derive(Debug)]
struct OfYourOwn {
    socket: Arc<RegisteredIo<UnixOps>>,
    /// The most that it takes in each call to `sendmsg`, if it can resume writes, which has it
    /// fail if it is handed a whole message.
    cap: Option<usize>,
    /// How many calls to `sendmsg` were made.
    calls: usize,
    /// The call to `sendmsg` that fails, if any.
    fail_at: Option<usize>,
    counts: Arc<Counts>,
}

#[async_trait::async_trait]
impl WriteHalf for OfYourOwn {
    async fn send_message(&mut self, msg: &Message) -> Result<()> {
        assert!(
            self.cap.is_none(),
            "a half that can resume writes was handed {msg:?}"
        );
        self.counts.whole.fetch_add(1, Ordering::Relaxed);

        WriteHalf::send_message(&mut self.socket, msg).await
    }

    async fn send_messages(&mut self, msgs: &[Message]) -> Result<()> {
        assert!(
            self.cap.is_none(),
            "a half that can resume writes was handed {msgs:?}"
        );
        self.counts.whole.fetch_add(1, Ordering::Relaxed);

        WriteHalf::send_messages(&mut self.socket, msgs).await
    }

    async fn sendmsg(&mut self, buffer: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<usize> {
        self.calls += 1;
        if self.fail_at == Some(self.calls) {
            return Err(io::Error::other("the test failed this write"));
        }
        let len = buffer.len().min(self.cap.unwrap_or(usize::MAX));

        WriteHalf::sendmsg(&mut self.socket, &buffer[..len], fds).await
    }

    async fn flush(&mut self) -> io::Result<()> {
        self.counts.flushes.fetch_add(1, Ordering::Relaxed);
        if self.counts.flushes_wait.load(Ordering::Relaxed) {
            std::future::pending::<()>().await;
        }

        Ok(())
    }

    async fn close(&mut self) -> io::Result<()> {
        WriteHalf::close(&mut self.socket).await
    }

    fn can_pass_unix_fd(&self) -> bool {
        true
    }

    fn can_resume_writes(&self) -> bool {
        self.cap.is_some()
    }
}
