//! The well-known names that a connection requests of the bus, and the tasks that watch the
//! signals of the bus that tell how their ownership changes.

use zruntime::broadcast::Receiver;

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
    /// (requires the `proxy` feature) to be notified when the name is lost.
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
        let status = self
            .inner
            .registered_names
            .lock()
            .await
            .get(&well_known_name)
            .map(|registered| match registered.status {
                NameStatus::Owner(_) => RequestNameReply::AlreadyOwner,
                NameStatus::Queued(_) => RequestNameReply::InQueue,
            });
        if let Some(status) = status {
            return Ok(status);
        }

        if !self.is_bus() {
            self.inner.registered_names.lock().await.insert(
                well_known_name.to_owned(),
                RegisteredName::new(flags, NameStatus::Owner(None)),
            );

            return Ok(RequestNameReply::PrimaryOwner);
        }

        let acquired_stream = self
            .add_match(name_signal_rule("NameAcquired", &well_known_name)?, None)
            .await?;
        let lost_stream = self
            .add_match(name_signal_rule("NameLost", &well_known_name)?, None)
            .await?;
        let reply = self
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "RequestName",
                &(well_known_name.clone(), flags),
            )
            .await?;
        // The signals that came in before the reply tell of an ownership that the reply
        // supersedes, such as those that a connection that took over held for the rules of the
        // name since the hand-over, which the streams yield first.
        let replied_at = reply.recv_position();
        let reply = reply.body().deserialize::<RequestNameReply>()?;
        let acquired_stream = match reply {
            RequestNameReply::InQueue => Some(acquired_stream),
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => None,
            RequestNameReply::Exists => return Err(Error::NameTaken),
        };
        let lost_stream = flags
            .contains(RequestNameFlags::ALLOW_REPLACEMENT)
            .then_some(lost_stream);
        // Held from before the tasks that watch the name start until the name is in, so that they
        // find it there, and that a hand-over that takes the names under the lock finds the tasks
        // counted.
        let mut names = self.inner.registered_names.lock().await;
        let status = self.watch_name(&well_known_name, acquired_stream, lost_stream, replied_at);
        names.insert(
            well_known_name.to_owned(),
            RegisteredName::new(flags, status),
        );

        Ok(reply)
    }

    /// Watch `name`, a well-known name of the connection, for the signals that tell how its
    /// ownership changes, and give its status. Where `acquired` is given, the connection waits in
    /// the queue of the name, and owns it once `acquired` yields a `NameAcquired` signal of it.
    /// Otherwise, it owns the name. Where `lost` is given, as for a name that the connection lets
    /// another connection take, the connection no longer has the name once `lost` yields a
    /// `NameLost` signal of it. Those that came in before `from` are left out.
    pub(super) fn watch_name(
        &self,
        name: &WellKnownName<'_>,
        acquired: Option<Receiver<Result<Message>>>,
        lost: Option<Receiver<Result<Message>>>,
        from: message::Sequence,
    ) -> NameStatus {
        let lost_task_name = format!("monitor_name_lost{{name={name}}}");
        let lost_task_name_span = info_span!("monitor_name_lost", name = %name);
        let name_lost_fut = lost.map(|mut lost_stream| {
            let weak_conn = WeakConnection::from(self);
            let well_known_name = name.to_owned();
            // Counted from here on, for a hand-over to wait for, whether the task ever runs or not.
            #[cfg(all(target_os = "linux", feature = "handover"))]
            let watch = self.inner.name_watches.start();

            async move {
                #[cfg(all(target_os = "linux", feature = "handover"))]
                let _watch = watch;
                loop {
                    let signal = next(&mut lost_stream).await;
                    if let Some(Ok(signal)) = &signal
                        && signal.recv_position() < from
                    {
                        continue;
                    }
                    let inner = match weak_conn.upgrade() {
                        Some(conn) => conn.inner,
                        None => break,
                    };

                    match signal {
                        Some(signal) => match signal {
                            Ok(_) => {
                                info!(
                                    "Connection `{}` lost name `{}`",
                                    // SAFETY: This is bus connection so unique name can't be
                                    // None.
                                    inner.unique_name.get().unwrap(),
                                    well_known_name
                                );
                                inner.registered_names.lock().await.remove(&well_known_name);

                                break;
                            }
                            Err(e) => warn!("Failed to parse `NameLost` signal: {}", e),
                        },
                        None => {
                            trace!("`NameLost` signal stream closed");
                            // The stream ends as the connection goes, and the name with it, or
                            // once the connection stopped reading for a hand-over and the stream
                            // yielded each signal that the connection read: the hand-over then
                            // holds the name as this task leaves it in the registry, for the
                            // connection that takes over to watch from there.
                            break;
                        }
                    }
                }
            }
            .instrument(lost_task_name_span)
        });
        let Some(mut acquired_stream) = acquired else {
            let task = name_lost_fut.map(|fut| self.runtime().spawn(lost_task_name, fut));

            return NameStatus::Owner(task);
        };
        let weak_conn = WeakConnection::from(self);
        let well_known_name = name.to_owned();
        let task_name = format!("monitor_name_acquired{{name={well_known_name}}}");
        let task_name_span = info_span!("monitor_name_acquired", name = %well_known_name);
        // As for the other task, which this one spawns, if it does, once it is counted itself.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let watch = self.inner.name_watches.start();
        let task = self.runtime().spawn(
            task_name,
            async move {
                #[cfg(all(target_os = "linux", feature = "handover"))]
                let _watch = watch;
                loop {
                    let signal = next(&mut acquired_stream).await;
                    if let Some(Ok(signal)) = &signal
                        && signal.recv_position() < from
                    {
                        continue;
                    }
                    let inner = match weak_conn.upgrade() {
                        Some(conn) => conn.inner,
                        None => break,
                    };
                    match signal {
                        Some(signal) => match signal {
                            Ok(_) => {
                                let mut names = inner.registered_names.lock().await;
                                if let Some(registered) = names.get_mut(&well_known_name) {
                                    let task = name_lost_fut
                                        .map(|fut| inner.runtime.spawn(lost_task_name, fut));
                                    registered.status = NameStatus::Owner(task);

                                    break;
                                }
                                // else the name was released in the meantime. :shrug:
                            }
                            Err(e) => warn!("Failed to parse `NameAcquired` signal: {}", e),
                        },
                        None => {
                            trace!("`NameAcquired` signal stream closed");
                            // As for the `NameLost` stream, above.
                            break;
                        }
                    }
                }
            }
            .instrument(task_name_span),
        );

        NameStatus::Queued(task)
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

        let release = self
            .method_call_builder(
                Some(BusName::WellKnown(
                    WellKnownName::from_static_str_unchecked("org.freedesktop.DBus"),
                )),
                ObjectPath::from_static_str_unchecked("/org/freedesktop/DBus"),
                Some(InterfaceName::from_static_str_unchecked(
                    "org.freedesktop.DBus",
                )),
                MemberName::from_static_str_unchecked("ReleaseName"),
                Flags::empty(),
            )
            .build(&well_known_name)?;
        let releasing = self
            .inner
            .pending_method_calls
            .register_call(release.primary_header().serial_num())?;
        // As for any other call (`Connection::send_method_call`).
        #[cfg(all(target_os = "linux", feature = "handover"))]
        self.inner.socket_status.stop.ensure_reading()?;
        self.inner.socket_status.activity_event.notify(usize::MAX);
        {
            // The connection lets go of the name, and of the tasks that watch it, before the call
            // goes out to the bus, under the lock that a send takes to write and a hand-over takes
            // the names under. So a hand-over either finds the name gone, and the call among what
            // the connection wrote or has left to write, or the name there, and takes the write
            // half, for want of which the call then fails. The name is gone however the send ends,
            // as one that fails midway, or whose future is dropped as it waits for the socket or
            // for a flush, leaves the rest of the call for the next send or flush to write. Where
            // it wrote nothing of the call, the bus still has the name that the connection let go
            // of, and a request of the name gets it back.
            let mut write = self.inner.socket_write.lock().await;
            names.lock().await.remove(&well_known_name);
            write.send_message(&release).await?;
        }

        self.wait_for_reply(releasing)
            .await?
            .body()
            .deserialize::<ReleaseNameReply>()
            .map(|r| r == ReleaseNameReply::Released)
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
}

impl RegisteredName {
    pub(super) fn new(flags: RequestNameFlags, status: NameStatus) -> Self {
        #[cfg(not(all(target_os = "linux", feature = "handover")))]
        let _ = flags;

        Self {
            #[cfg(all(target_os = "linux", feature = "handover"))]
            flags,
            status,
        }
    }
}

#[derive(Debug)]
pub(super) enum NameStatus {
    // The task waits for name lost signal if owner allows replacement.
    Owner(#[allow(unused)] Option<Task<()>>),
    // The task waits for name acquisition signal.
    Queued(#[allow(unused)] Task<()>),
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
