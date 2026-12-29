//! The well-known names that a connection requests of the bus, and the tasks that watch the
//! signals of the bus that tell how their ownership changes.

use std::{
    pin::Pin,
    task::{Context, Poll},
};

use futures_core::Stream;
use zruntime::sync::broadcast::Receiver;

use super::{Connection, WeakConnection};
use crate::{
    Error, MatchRule, ObjectPath, OwnedMatchRule, Result,
    fdo::{ReleaseNameReply, RequestNameFlags, RequestNameReply},
    log::{Instrument, info, info_span, trace, warn},
    message::{self, Flags, Message},
    names::{BusName, InterfaceName, MemberName, WellKnownName},
    runtime::Task,
    utils::next,
};

impl Connection {
    /// Register a well-known name for this connection.
    ///
    /// When connecting to a bus, the name is requested from the bus. In case of p2p connection, the
    /// name (if requested) is used for self-identification.
    ///
    /// You can request multiple names for the same connection. Use [`Connection::release_name`] for
    /// deregistering names registered through this method.
    ///
    /// Note that exclusive ownership without queueing is requested (using
    /// [`RequestNameFlags::REPLACE_EXISTING`] and [`RequestNameFlags::DO_NOT_QUEUE`] flags) since
    /// that is the most typical case. If that is not what you want, you should use
    /// [`Connection::request_name_with_flags`] instead (but make sure then that name is requested
    /// **after** you've set up your service implementation with the `ObjectServer`).
    ///
    /// # Caveats
    ///
    /// The associated `ObjectServer` will only handle method calls destined for the unique name of
    /// this connection or any of the registered well-known names. If no well-known name is
    /// registered, the method calls destined to all well-known names will be handled.
    ///
    /// Since names registered through any other means than `Connection` or
    /// [`Builder`](super::Builder) API are not known to the connection, method calls destined to
    /// those names will only be handled by the associated `ObjectServer` if none of the names are
    /// registered through `Connection*` API. Simply put, either register all the names through
    /// `Connection*` API or none of them.
    ///
    /// # Errors
    ///
    /// Fails with `zbus::Error::NameTaken` if another peer owns the name and doesn't allow
    /// replacement. While the connection waits in the queue of the name, where an earlier request
    /// of the name put it ([`RequestNameReply::InQueue`]), this returns `Ok(())` without asking the
    /// bus.
    pub async fn request_name<'w, W>(&self, well_known_name: W) -> Result<()>
    where
        W: TryInto<WellKnownName<'w>>,
        W::Error: Into<Error>,
    {
        self.request_name_with_flags(well_known_name, RequestNameFlags::default())
            .await
            .map(|_| ())
    }

    /// Register a well-known name for this connection.
    ///
    /// This is the same as [`Connection::request_name`] but allows to specify the flags to use when
    /// requesting the name.
    /// If the [`RequestNameFlags::DO_NOT_QUEUE`] flag is not specified and request ends up in
    /// the queue, you can use `fdo::NameAcquiredStream` (requires the `proxy` feature) to be
    /// notified when the name is acquired. A queued name request can be cancelled using
    /// [`Connection::release_name`].
    ///
    /// If the [`RequestNameFlags::ALLOW_REPLACEMENT`] flag is specified, the requested name can
    /// be lost if another peer requests the same name. You can use `fdo::NameLostStream`
    /// (requires the `proxy` feature) to be notified when the name is lost. If another peer
    /// replaces the connection as the owner, the bus puts the connection back in the queue of the
    /// name, unless it specified [`RequestNameFlags::DO_NOT_QUEUE`], and gives it the name again
    /// once its turn comes.
    ///
    /// While the connection waits in the queue of a name where its request put it, a further
    /// request for the name returns [`RequestNameReply::InQueue`] without asking the bus, whatever
    /// its flags. Where the bus put it back there instead, a further request for the name goes to
    /// the bus, such as one that takes the name back with [`RequestNameFlags::REPLACE_EXISTING`].
    /// If the bus answers [`RequestNameReply::InQueue`] to it, later requests return that without
    /// asking the bus, until the connection gets the name.
    ///
    /// On a request with [`RequestNameFlags::DO_NOT_QUEUE`] of a name that the bus put the
    /// connection back in the queue of, the bus takes the connection out of the queue, unless it
    /// gives the connection the name, so the name is deregistered as the call of the request goes
    /// out. Such a request that fails after that, or whose future is dropped then, leaves the name
    /// deregistered, though the bus may still have the connection in its queue, or have given it
    /// the name: [`Connection::release_name`] then returns `Ok(false)` for it without asking the
    /// bus, and a further request for the name asks the bus again.
    ///
    /// # Example
    ///
    /// ```
    /// # // The example waits for name acquisition and loss through the `DBusProxy` signals.
    /// # #[cfg(feature = "proxy")]
    /// # zbus::block_on(async {
    /// use zbus::{Connection, fdo::{DBusProxy, RequestNameFlags, RequestNameReply}};
    /// use futures_util::stream::StreamExt;
    ///
    /// let name = "org.freedesktop.zbus.QueuedNameTest";
    /// let conn1 = Connection::session().await?;
    /// // This should just work right away.
    /// conn1.request_name_with_flags(name, RequestNameFlags::DO_NOT_QUEUE).await?;
    ///
    /// let conn2 = Connection::session().await?;
    /// // A second request from the another connection will fail with `DO_NOT_QUEUE` flag, which is
    /// // implicit with `request_name` method.
    /// assert!(conn2.request_name(name).await.is_err());
    ///
    /// // Now let's try w/o `DO_NOT_QUEUE` and we should be queued.
    /// let reply = conn2
    ///     .request_name_with_flags(name, RequestNameFlags::ALLOW_REPLACEMENT)
    ///     .await?;
    /// assert_eq!(reply, RequestNameReply::InQueue);
    /// // Another request should just give us the same response.
    /// let reply = conn2
    ///     // The flags on subsequent requests will however be ignored.
    ///     .request_name_with_flags(name, RequestNameFlags::empty())
    ///     .await?;
    /// assert_eq!(reply, RequestNameReply::InQueue);
    /// let mut acquired_stream = DBusProxy::new(&conn2)
    ///     .await?
    ///     .receive_name_acquired()
    ///     .await?;
    /// assert!(conn1.release_name(name).await?);
    /// // This would have waited forever if `conn1` hadn't just release the name.
    /// let acquired = acquired_stream.next().await.unwrap();
    /// assert_eq!(acquired.args().unwrap().name, name);
    ///
    /// // conn2 made the mistake of being too nice and allowed name replacemnt, so conn1 should be
    /// // able to take it back.
    /// let mut lost_stream = DBusProxy::new(&conn2)
    ///     .await?
    ///     .receive_name_lost()
    ///     .await?;
    /// conn1.request_name(name).await?;
    /// let lost = lost_stream.next().await.unwrap();
    /// assert_eq!(lost.args().unwrap().name, name);
    ///
    /// # Ok::<(), zbus::Error>(())
    /// # }).unwrap();
    /// ```
    ///
    /// # Caveats
    ///
    /// * Same as that of [`Connection::request_name`].
    /// * If you wish to track changes to name ownership after this call, make sure that the
    ///   `fdo::NameAcquiredStream` and/or `fdo::NameLostStream` instance(s) (requiring the `proxy`
    ///   feature) are created **before** calling this method. Otherwise, you may loose the signal
    ///   if it's emitted after this call but just before the stream instance get created.
    /// * Release a name that you requested through the connection with
    ///   [`Connection::release_name`]. A release through the `ReleaseName` method of the bus, such
    ///   as with `fdo::DBusProxy::release_name`, reaches the connection as a `NameLost` signal at
    ///   most, which it can't tell from a replacement. So unless the request had both
    ///   [`RequestNameFlags::ALLOW_REPLACEMENT`] and [`RequestNameFlags::DO_NOT_QUEUE`], as that of
    ///   [`Connection::request_name`] has, the connection goes on taking the name for its own, or
    ///   for one that it waits in the queue of.
    pub async fn request_name_with_flags<'w, W>(
        &self,
        well_known_name: W,
        flags: RequestNameFlags,
    ) -> Result<RequestNameReply>
    where
        W: TryInto<WellKnownName<'w>>,
        W::Error: Into<Error>,
    {
        let well_known_name = well_known_name.try_into().map_err(Into::into)?;

        // Warn if requesting a name before setting up the object server, as this can cause
        // method calls to be lost.
        #[cfg(feature = "service")]
        if self.is_bus() && self.inner.object_server.get().is_none() {
            warn!(
                "Requesting name `{well_known_name}` before setting up the object server. \
                Method calls arriving before interfaces are registered may be lost. \
                Consider using `connection::Builder::serve_at()` and `::name()` instead.",
            );
        }
        let _requesting = self.inner.name_requests.lock().await;
        let had = self.name_status(&well_known_name).await;
        match had {
            Some(NameStatus::Owner) => return Ok(RequestNameReply::AlreadyOwner),
            Some(NameStatus::Queued) => return Ok(RequestNameReply::InQueue),
            // The bus answers, and the name goes by its answer from then on, as one that the
            // connection didn't have would.
            Some(NameStatus::Requeued) | None => (),
        }

        if !self.is_bus() {
            self.inner.registered_names.lock().await.insert(
                well_known_name.to_owned(),
                RegisteredName::new(flags, NameStatus::Owner, message::Sequence::default(), None),
            );

            return Ok(RequestNameReply::PrimaryOwner);
        }

        // Taken from before the call on, so that the task that watches the name misses none of
        // the signals that come in after the reply.
        let signals = NameSignals::new(self, &well_known_name, flags, |rule| {
            self.add_match(rule, None)
        })
        .await?;
        let body = (well_known_name.clone(), flags);
        let request = self.bus_call("RequestName", Flags::empty(), &body)?;
        let requesting = self.register_for_reply(&request)?;
        if had == Some(NameStatus::Requeued) && flags.contains(RequestNameFlags::DO_NOT_QUEUE) {
            // The bus takes the connection out of the queue of a name that it put the connection
            // back in the queue of, on a request that asks not to queue, or gives it the name,
            // which the next replacement then takes from it for good: either way, the name goes as
            // the call goes out, as for a release (`Connection::release_name`).
            self.write_until_closing(async |half| {
                self.inner
                    .registered_names
                    .lock()
                    .await
                    .remove(well_known_name.as_str());

                half.send_message(&request).await
            })
            .await?;
        } else {
            // Any other request of a name that the bus put the connection back in the queue of
            // leaves the name as it is until the answer comes in, as the bus keeps the connection
            // in the queue, or gives it the name, which a `NameAcquired` signal tells the task that
            // watches the name of.
            self.send(&request).await?;
        }
        let reply = self.wait_for_reply(requesting).await?;
        // The signals that came in before the reply tell of an ownership that the reply
        // supersedes.
        let replied_at = reply.recv_position();
        let reply = reply.body().deserialize::<RequestNameReply>()?;
        let status = match reply {
            RequestNameReply::InQueue => NameStatus::Queued,
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => NameStatus::Owner,
            // Only a request with `DO_NOT_QUEUE` gets this answer, on which the bus takes the
            // connection out of the queue of the name, where it waited in it: the connection let
            // go of such a name already, as the call went out.
            RequestNameReply::Exists => return Err(Error::NameTaken),
        };
        // Held from before the task that watches the name starts until the name is in, so that it
        // finds it there, and that a hand-over that takes the names under the lock finds the task
        // counted. The name takes the place of the one that the bus put back in the queue, if
        // any, and of the task that watched that one.
        let mut names = self.inner.registered_names.lock().await;
        let watch = self.watch_name(&well_known_name, flags, status, signals, replied_at);
        names.insert(
            well_known_name.to_owned(),
            RegisteredName::new(flags, status, replied_at, watch),
        );

        Ok(reply)
    }

    /// Deregister a previously registered well-known name for this service on the bus.
    ///
    /// Use this method to deregister a well-known name, registered through
    /// [`Connection::request_name`].
    ///
    /// Unless an error is encountered, returns `Ok(true)` if name was previously registered with
    /// the bus through `self` and it has now been successfully deregistered, `Ok(false)` if name
    /// was not previously registered or already deregistered.
    pub async fn release_name<'w, W>(&self, well_known_name: W) -> Result<bool>
    where
        W: TryInto<WellKnownName<'w>>,
        W::Error: Into<Error>,
    {
        let well_known_name: WellKnownName<'w> = well_known_name.try_into().map_err(Into::into)?;
        let _releasing = self.inner.name_requests.lock().await;
        // FIXME: Should be possible to avoid cloning/allocation here
        let well_known_name = well_known_name.to_owned();
        let names = &self.inner.registered_names;
        if !names.lock().await.contains_key(&well_known_name) {
            return Ok(false);
        }

        if !self.is_bus() {
            names.lock().await.remove(&well_known_name);

            return Ok(true);
        }

        let release = self.bus_call("ReleaseName", Flags::empty(), &well_known_name)?;
        let releasing = self.register_for_reply(&release)?;
        {
            // The connection lets go of the name, and of its watcher, if any, before the call
            // goes out to the bus, under the lock that a send takes to write and a hand-over takes
            // the names under. So a hand-over either finds the name gone, and the call among what
            // the connection wrote or has left to write, or the name there, and takes the write
            // half, for want of which the call then fails. The name is gone however the send ends,
            // as one that fails midway, or whose future is dropped as it waits for the socket or
            // for a flush, leaves the rest of the call for the next send or flush to write. Where
            // it wrote nothing of the call, the bus still has the name that the connection let go
            // of, and a request of the name gets it back.
            self.write_until_closing(async |half| {
                names.lock().await.remove(&well_known_name);

                half.send_message(&release).await
            })
            .await?;
        }

        self.wait_for_reply(releasing)
            .await?
            .body()
            .deserialize::<ReleaseNameReply>()
            .map(|r| r == ReleaseNameReply::Released)
    }

    /// The status of `name`, a well-known name of the connection, if the connection has the name.
    pub(super) async fn name_status(&self, name: &WellKnownName<'_>) -> Option<NameStatus> {
        self.inner
            .registered_names
            .lock()
            .await
            .get(name.as_str())
            .map(|registered| registered.status)
    }

    /// Watch `name`, a well-known name of the connection that it requested with `flags`, from
    /// `status` on, for the signals that change its status, out of `signals`, and give the task
    /// that does, for the registry to hold along with the name, unless no signal can change its
    /// status: the connection owns the name once a `NameAcquired` signal comes in, and loses it on
    /// a `NameLost` one, where it lets another connection take the name
    /// ([`RequestNameFlags::ALLOW_REPLACEMENT`]). A connection that loses a name waits in its queue
    /// from then on, as the bus puts it back there ([`NameStatus::Requeued`]), unless it requested
    /// the name with [`RequestNameFlags::DO_NOT_QUEUE`], which takes the name out of the registry.
    /// The task reads both streams of `signals`, whatever the status, and goes by the latest signal
    /// that came in, which tells what the status is from then on ([`NameSignals::poll_next`]).
    /// Called under the lock of the registry, which the caller puts the name in, with `replied_at`
    /// as its reply position ([`RegisteredName::replied_at`]), before it lets go of the lock, so
    /// that the task finds the name there. The task changes no other registration of the name,
    /// such as one that took the place of its own.
    pub(super) fn watch_name(
        &self,
        name: &WellKnownName<'_>,
        flags: RequestNameFlags,
        mut status: NameStatus,
        mut signals: NameSignals,
        replied_at: message::Sequence,
    ) -> Option<Task<()>> {
        if !status.can_change(flags) {
            return None;
        }
        let weak_conn = WeakConnection::from(self);
        let name = name.to_owned();
        let task_name = format!("watch_name{{name={name}}}");
        let span = info_span!("watch_name", name = %name);
        // Counted from here on, for a hand-over to wait for, whether the task ever runs or not.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let watch = self.inner.name_watches.start();
        let watching = async move {
            #[cfg(all(target_os = "linux", feature = "handover"))]
            let _watch = watch;
            // A signal that came in before this tells of an ownership that what came in then
            // supersedes: the reply to the request of the name at first, and then the latest
            // signal that the task took in, after which the other stream may still yield one that
            // came in earlier.
            let mut from = replied_at;
            while status.can_change(flags) {
                let signal = match next(&mut signals).await {
                    Some(Ok(signal)) => signal,
                    Some(Err(e)) => {
                        warn!("Failed to read the signals of name `{name}`: {e}");

                        continue;
                    }
                    // The signals end as the connection goes, and the name with it, or once the
                    // connection stopped reading for a hand-over, or came to the end of the input,
                    // and they yielded each signal that the connection read: a hand-over then
                    // holds the name as this task leaves it in the registry, for the connection
                    // that takes over to watch from there.
                    None => {
                        trace!("The signals of name `{name}` ended");

                        break;
                    }
                };
                let position = signal.recv_position();
                if position < from {
                    continue;
                }
                let Some(conn) = weak_conn.upgrade() else {
                    break;
                };
                let mut names = conn.inner.registered_names.lock().await;
                // Released in the meantime, or registered anew, which a task of its own watches:
                // this one may still run once let go of, as where its poll is under way on another
                // thread as its registration goes.
                let Some(registered) = names
                    .get_mut(&name)
                    .filter(|registered| registered.replied_at == replied_at)
                else {
                    break;
                };
                // The signal tells what the status is from here on, whatever it was: where the two
                // streams yielded their signals in another order than they came in, the earlier
                // ones were left out above.
                let acquired = signal
                    .header()
                    .member()
                    .is_some_and(|member| member == "NameAcquired");
                status = if acquired {
                    if status != NameStatus::Owner {
                        info!("Acquired name `{name}`");
                    }

                    NameStatus::Owner
                } else if flags.contains(RequestNameFlags::DO_NOT_QUEUE) {
                    info!("Lost name `{name}`");
                    names.remove(&name);

                    break;
                } else {
                    if status == NameStatus::Owner {
                        info!("Lost name `{name}`, waiting to reacquire it");
                    }

                    NameStatus::Requeued
                };
                registered.status = status;
                from = position;
            }
        };

        Some(self.runtime().spawn(task_name, watching.instrument(span)))
    }

    /// A call to `member`, a method of the bus, with `flags` and `body`.
    pub(super) fn bus_call<B>(
        &self,
        member: &'static str,
        flags: Flags,
        body: &B,
    ) -> Result<Message>
    where
        B: serde::ser::Serialize + crate::DynamicType,
    {
        // TODO: Use constants for the name, the path and the interface of the bus.
        self.method_call_builder(
            Some(BusName::WellKnown(
                WellKnownName::from_static_str_unchecked("org.freedesktop.DBus"),
            )),
            ObjectPath::from_static_str_unchecked("/org/freedesktop/DBus"),
            Some(InterfaceName::from_static_str_unchecked(
                "org.freedesktop.DBus",
            )),
            MemberName::from_static_str_unchecked(member),
            flags,
        )
        .build(body)
    }
}

/// A well-known name that the connection requested ([`Connection::request_name_with_flags`]), with
/// whether it owns the name or waits in its queue.
#[derive(Debug)]
pub(super) struct RegisteredName {
    /// The flags that the name was requested with, which a hand-over of the connection carries
    /// over along with the name.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub(super) flags: RequestNameFlags,
    pub(super) status: NameStatus,
    /// The position of the reply to the request that registered the name, which identifies this
    /// registration: a task that watched an earlier one may still run, and checks it before it
    /// changes the registry ([`Connection::watch_name`]). A name that the connection took over,
    /// or has on a peer-to-peer connection, has the default one.
    replied_at: message::Sequence,
    /// The task that watches the name for the signals that change its status, if any can
    /// ([`Connection::watch_name`]), held for the name to end it as it goes, which removes the
    /// rules of those signals.
    _watch: Option<Task<()>>,
}

impl RegisteredName {
    pub(super) fn new(
        flags: RequestNameFlags,
        status: NameStatus,
        replied_at: message::Sequence,
        watch: Option<Task<()>>,
    ) -> Self {
        #[cfg(not(all(target_os = "linux", feature = "handover")))]
        let _ = flags;

        Self {
            #[cfg(all(target_os = "linux", feature = "handover"))]
            flags,
            status,
            replied_at,
            _watch: watch,
        }
    }
}

/// Whether the connection owns a well-known name of its, or waits in the queue of the name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NameStatus {
    /// The connection owns the name: a request of the name gets
    /// [`RequestNameReply::AlreadyOwner`] from then on, with no call to the bus.
    Owner,
    /// The connection waits in the queue of the name, where its request put it: a request of the
    /// name gets [`RequestNameReply::InQueue`] from then on, with no call to the bus, whatever its
    /// flags.
    Queued,
    /// The connection waits in the queue of the name, where the bus put it back as another
    /// connection replaced it as the owner: a request of the name goes to the bus, which may give
    /// the name back to the connection, or take it out of the queue.
    Requeued,
}

impl NameStatus {
    /// Whether a signal of the bus can change this status of a name that the connection requested
    /// with `flags`: a `NameAcquired` one, where the connection waits in the queue of the name, or
    /// a `NameLost` one, where it owns the name and lets another connection take it
    /// ([`RequestNameFlags::ALLOW_REPLACEMENT`]).
    pub(super) fn can_change(self, flags: RequestNameFlags) -> bool {
        self != Self::Owner || flags.contains(RequestNameFlags::ALLOW_REPLACEMENT)
    }
}

/// The streams of the signals of the bus that can change the status of a well-known name of the
/// connection ([`Connection::watch_name`]), through the match rules of those signals, which go
/// with the streams.
pub(super) struct NameSignals {
    /// The `NameAcquired` signals of the name.
    acquired: Option<RuleStream>,
    /// The `NameLost` signals of the name.
    lost: Option<RuleStream>,
}

impl NameSignals {
    /// The streams for `name`, which `conn` requests with `flags`, out of those that `stream` gives
    /// for their rules ([`NameSignals::rules`]).
    pub(super) async fn new<S, F>(
        conn: &Connection,
        name: &WellKnownName<'_>,
        flags: RequestNameFlags,
        stream: S,
    ) -> Result<Self>
    where
        S: Fn(OwnedMatchRule) -> F,
        F: Future<Output = Result<Receiver<Result<Message>>>>,
    {
        let [acquired, lost] = Self::rules(name, flags)?;
        // Opened in order: where opening the second fails, dropping the first queues the removal of
        // its rule.
        let acquired = RuleStream::open(conn, acquired, &stream).await?;
        let lost = RuleStream::open(conn, lost, &stream).await?;

        Ok(Self { acquired, lost })
    }

    /// The match rules of the streams for `name`, which the connection requests with `flags`: that
    /// of the `NameAcquired` signals of the name, unless the connection never waits in the queue of
    /// the name ([`RequestNameFlags::DO_NOT_QUEUE`]), and that of its `NameLost` signals, where the
    /// connection lets another connection take the name ([`RequestNameFlags::ALLOW_REPLACEMENT`]).
    pub(super) fn rules(
        name: &WellKnownName<'_>,
        flags: RequestNameFlags,
    ) -> Result<[Option<OwnedMatchRule>; 2]> {
        let acquired = if flags.contains(RequestNameFlags::DO_NOT_QUEUE) {
            None
        } else {
            Some(name_signal_rule("NameAcquired", name)?)
        };
        let lost = if flags.contains(RequestNameFlags::ALLOW_REPLACEMENT) {
            Some(name_signal_rule("NameLost", name)?)
        } else {
            None
        };

        Ok([acquired, lost])
    }
}

impl Stream for NameSignals {
    type Item = Result<Message>;

    /// The next signal that either stream yields, or `None` once both ended. Both are read,
    /// whatever the status of the name, so that neither holds the reader of the connection up with
    /// signals that nobody takes, such as the `NameAcquired` signal of a request that the bus
    /// answers with the name, in a queue that a stream of the program for the same rule made with
    /// room for one signal. Each stream yields its signals in the order that they came in, but the
    /// two may yield theirs in another order between them.
    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut pending = false;
        for signals in [&mut this.acquired, &mut this.lost] {
            let Some(stream) = signals else {
                continue;
            };
            match Pin::new(&mut stream.receiver).poll_next(cx) {
                // Not to be polled again.
                Poll::Ready(None) => *signals = None,
                Poll::Ready(signal) => return Poll::Ready(signal),
                Poll::Pending => pending = true,
            }
        }

        if pending {
            Poll::Pending
        } else {
            Poll::Ready(None)
        }
    }
}

/// A stream of the signals of a match rule of a connection that removes the rule as it goes, as a
/// `MessageStream` does. Unlike one, it holds the connection weakly, as the tasks that watch the
/// names of the connection read such streams, and the connection holds those tasks.
struct RuleStream {
    receiver: Receiver<Result<Message>>,
    rule: OwnedMatchRule,
    conn: WeakConnection,
}

impl RuleStream {
    /// The stream of `conn` for `rule`, if there is a rule, out of the receiver that `stream` gives
    /// for it.
    async fn open<S, F>(
        conn: &Connection,
        rule: Option<OwnedMatchRule>,
        stream: &S,
    ) -> Result<Option<Self>>
    where
        S: Fn(OwnedMatchRule) -> F,
        F: Future<Output = Result<Receiver<Result<Message>>>>,
    {
        let Some(rule) = rule else {
            return Ok(None);
        };
        let receiver = stream(rule.clone()).await?;

        Ok(Some(Self {
            receiver,
            rule,
            conn: WeakConnection::from(conn),
        }))
    }
}

impl Drop for RuleStream {
    fn drop(&mut self) {
        // A connection that is gone took its rules with it.
        if let Some(conn) = self.conn.upgrade() {
            conn.queue_remove_match(self.rule.clone());
        }
    }
}

/// The match rule of the `member` signals of the bus, `NameAcquired` or `NameLost`, of the
/// well-known name `name`.
pub(super) fn name_signal_rule(
    member: &'static str,
    name: &WellKnownName<'_>,
) -> Result<OwnedMatchRule> {
    let rule = MatchRule::fdo_signal_builder(member)
        .arg(0, name.as_ref())
        .build()?;

    Ok(rule.into())
}

#[cfg(all(test, unix, feature = "p2p"))]
mod tests;
