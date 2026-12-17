use std::{
    future::Future,
    num::NonZeroUsize,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures_core::stream::{self, FusedStream};
use ordered_stream::{OrderedStream, PollResult};
use zruntime::{EventListener, broadcast::Receiver as ActiveReceiver};

#[cfg(all(target_os = "linux", feature = "handover"))]
use zoter::{Store, Stored};

#[cfg(all(test, target_os = "linux", feature = "handover", feature = "p2p"))]
use crate::connection::Handover;
use crate::{
    AsyncDrop, Connection, MatchRule, OwnedMatchRule, Result,
    connection::ConnectionInner,
    log::warn,
    message::{Message, Sequence},
};

/// A [`stream::Stream`] implementation that yields [`Message`] items.
///
/// You can convert a [`Connection`] to this type and back to [`Connection`].
///
/// **NOTE**: You must ensure a `MessageStream` is continuously polled or you will experience hangs.
/// If you don't need to continuously poll the `MessageStream` but need to keep it around for later
/// use, keep the connection around and convert it into a `MessageStream` when needed. The
/// conversion is not an expensive operation so you don't need to worry about performance, unless
/// you do it very frequently. If you need to convert back and forth frequently, you may want to
/// consider keeping both a connection and stream around.
///
/// The stream ends once the connection is closed and everything already queued for it has been
/// yielded. That holds however the connection closed: a [`Connection::close`] of your own, the
/// remote peer going away, an I/O error on the socket, or the runtime taking away the task that
/// reads it.
///
/// With the `handover` feature, on Linux, the stream also ends once a hand-over of its connection
/// that doesn't go through it (`Connection::hand_over`, or `MessageStream::hand_over` on another
/// stream) stops the connection reading, after everything that the connection read before it
/// stopped and queued for the stream. Its `None` then comes with no error before it.
#[derive(Debug)]
#[must_use = "streams do nothing unless polled"]
pub struct MessageStream {
    inner: Inner,
    // Armed on a poll that found the queue empty and dropped once it fires, so that the next
    // such poll arms a fresh one.
    closed_listener: Option<EventListener>,
    // Whether this stream has already yielded its `None`. The channel below cannot be asked:
    // a cancelled reader never gets to close it, so it stays open past the stream's end.
    terminated: bool,
}

impl Clone for MessageStream {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            // A listener and an end belong to the stream that reached them; a clone arms its own
            // listener when it first needs one and runs to its own end.
            closed_listener: None,
            terminated: false,
        }
    }
}

impl MessageStream {
    /// Create a message stream for the given match rule.
    ///
    /// If `conn` is a bus connection and match rule is for a signal, the match rule will be
    /// registered with the bus and queued for deregistration when the stream and all its clones are
    /// dropped. If you'd like immediate deregistration, use [`AsyncDrop::async_drop`] on the last
    /// of them. The reason match rules are only registered with the bus for signals is that the
    /// D-Bus specification only allows signals to be broadcasted and unicast messages are always
    /// sent to their destination (regardless of any match rules registered by the destination) by
    /// the bus. Hence there is no need to register match rules for non-signal messages with the
    /// bus.
    ///
    /// Having said that, streams created by this method can still be very useful as it allows you
    /// to avoid needless task wakeups and simplify your stream consuming code.
    ///
    /// You can optionally also request the capacity of the underlying message queue through
    /// `max_queued`. If specified, the capacity is guaranteed to be at least `max_queued`. If not
    /// specified, a new queue gets the default capacity of 64, while a queue that the stream shares
    /// with other streams for the rule keeps its capacity, as does the queue of a rule that the
    /// connection took over in a hand-over, with the capacity that it had in the connection that
    /// handed it over. The capacity can also be changed later through
    /// [`MessageStream::set_max_queued`].
    ///
    /// # Example
    ///
    /// ```
    /// # // The example decodes the signal with the `NameOwnerChanged` type of the `DBusProxy`.
    /// # #[cfg(feature = "proxy")]
    /// use zbus::{AsyncDrop, Connection, MatchRule, MessageStream, fdo::NameOwnerChanged};
    /// # #[cfg(feature = "proxy")]
    /// use std::num::NonZeroUsize;
    /// # #[cfg(feature = "proxy")]
    /// use futures_util::{TryStreamExt, future::select, future::Either::{Left, Right}, pin_mut};
    ///
    /// # #[cfg(not(feature = "proxy"))]
    /// # fn main() {}
    /// # #[cfg(feature = "proxy")]
    /// # #[tokio::main]
    /// # async fn main() -> zbus::Result<()> {
    /// let conn = Connection::session().await?;
    /// let rule = MatchRule::builder()
    ///     .msg_type(zbus::message::Type::Signal)
    ///     .sender("org.freedesktop.DBus")
    ///     .interface("org.freedesktop.DBus")
    ///     .member("NameOwnerChanged")
    ///     .add_arg("org.freedesktop.zbus.MatchRuleStreamTest42")
    ///     .build()?;
    /// let mut stream = MessageStream::for_match_rule(
    ///     rule,
    ///     &conn,
    ///     // For such a specific match rule, we don't need a big queue.
    ///     Some(NonZeroUsize::new(1).unwrap()),
    /// ).await?;
    ///
    /// let rule_str = "type='signal',sender='org.freedesktop.DBus',\
    ///                 interface='org.freedesktop.DBus',member='NameOwnerChanged',\
    ///                 arg0='org.freedesktop.zbus.MatchRuleStreamTest42'";
    /// assert_eq!(
    ///     stream.match_rule().map(|r| r.to_string()).as_deref(),
    ///     Some(rule_str),
    /// );
    ///
    /// // We register 2 names, starting with the uninteresting one. If `stream` wasn't filtering
    /// // messages based on the match rule, we'd receive method return calls for each of these 2
    /// // calls first.
    /// //
    /// // Note that the `NameOwnerChanged` signal will not be sent by the bus for the first name
    /// // we register since we setup an arg filter.
    /// conn.request_name("org.freedesktop.zbus.MatchRuleStreamTest44")
    ///     .await?;
    /// conn.request_name("org.freedesktop.zbus.MatchRuleStreamTest42")
    ///     .await?;
    ///
    /// let msg = stream.try_next().await?.unwrap();
    /// let signal = NameOwnerChanged::from_message(msg).unwrap();
    /// assert_eq!(signal.args()?.name(), "org.freedesktop.zbus.MatchRuleStreamTest42");
    /// stream.async_drop().await;
    ///
    /// // Ensure the match rule is deregistered and this connection doesn't receive
    /// // `NameOwnerChanged` signals.
    /// let stream = MessageStream::from(&conn).try_filter_map(|msg| async move {
    ///     Ok(NameOwnerChanged::from_message(msg))
    /// });
    /// conn.release_name("org.freedesktop.zbus.MatchRuleStreamTest42").await?;
    ///
    /// pin_mut!(stream);
    /// let next = stream.try_next();
    /// pin_mut!(next);
    /// let timeout = tokio::time::sleep(std::time::Duration::from_millis(50));
    /// pin_mut!(timeout);
    /// match select(next, timeout).await {
    ///    Left((msg, _)) => unreachable!("unexpected message: {:?}", msg),
    ///    Right((_, _)) => (),
    /// }
    ///
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Caveats
    ///
    /// Since this method relies on [`MatchRule::matches`], it inherits its caveats.
    pub async fn for_match_rule<R>(
        rule: R,
        conn: &Connection,
        max_queued: Option<NonZeroUsize>,
    ) -> Result<Self>
    where
        R: TryInto<OwnedMatchRule>,
        R::Error: Into<crate::Error>,
    {
        let rule = rule.try_into().map_err(Into::into)?;
        let msg_receiver = conn.add_match(rule.clone(), max_queued).await?;

        Ok(Self::for_subscription_channel(
            msg_receiver,
            Some(rule),
            conn,
        ))
    }

    /// The associated match rule, if any.
    pub fn match_rule(&self) -> Option<MatchRule<'_>> {
        self.inner
            .match_rule
            .as_deref()
            .map(|rule| rule.inner().clone())
    }

    /// The maximum number of messages to queue for this stream.
    pub fn max_queued(&self) -> NonZeroUsize {
        self.inner.msg_receiver.capacity()
    }

    /// Set the maximum number of messages to queue for this stream.
    ///
    /// After this call, the capacity is guaranteed to be at least `max_queued`: if it is lower, it
    /// is raised to `max_queued`, and if it is already `max_queued` or more, it is left as it is.
    /// Unlike [`Connection::set_max_queued`], this never lowers the capacity and so never causes
    /// queued messages to be dropped.
    ///
    /// The queue is shared with the other streams that receive the same messages, so the capacity
    /// changes for all of them. For a stream created from a [`Connection`] without a match rule,
    /// that is the main queue of the connection, which [`Connection::max_queued`] reports. For a
    /// stream created by [`MessageStream::for_match_rule`], it is the queue of its match rule,
    /// which the streams created for an equal match rule on the same connection share.
    pub fn set_max_queued(&mut self, max_queued: NonZeroUsize) {
        if max_queued <= self.max_queued() {
            return;
        }
        self.inner.msg_receiver.set_capacity(max_queued);
    }

    /// Hand the connection of this stream over to the next instance of the program through
    /// `store`, the file descriptor store of systemd, as [`Connection::hand_over`] does, with the
    /// messages that this stream is yet to yield, and return what was stored.
    ///
    /// The next instance goes on with the connection through [`Builder::take_over`], and gets
    /// those messages first on the stream that [`Builder::build_message_stream`] builds along with
    /// it. [The module of the hand-over](crate::connection::handover) tells how it goes. This
    /// stream is to be one that has had every message of its connection, from the first, as the
    /// one that [`Builder::build_message_stream`] builds along with the connection has. Stop
    /// taking messages off it, and finish what you do with those that you took, before you call
    /// this.
    ///
    /// This method is only available on Linux, with the `handover` feature.
    ///
    /// This goes through the steps of [`Connection::hand_over`], whose documentation goes for it
    /// too: what it does to the connection, the calls that its object server has under way, a
    /// peer that closes its end, the cancellation of the hand-over and its errors. While it waits,
    /// for the object server and then for the connection to have stopped, it takes the messages
    /// queued on this stream off it, as a connection that waits for room in the stream to queue a
    /// message there neither reads on nor stops otherwise.
    ///
    /// The hand-over holds the messages that were queued on this stream and that it did not yield,
    /// as they are, along with the method calls that the object server didn't take, in the order
    /// that the connection read them, each for those that are yet to get it.
    ///
    /// The stream goes with the hand-over, whatever comes of it. A hand-over that fails, or whose
    /// future is dropped, even unpolled, takes what the stream was yet to yield along with it.
    /// Once such a hand-over has stopped the connection reading, every later hand-over of the
    /// connection fails, through a stream or through none, rather than hand it over without those
    /// messages.
    ///
    /// # The other streams of the connection
    ///
    /// The connection is to have no other stream without a match rule, a clone of this one
    /// included: such a stream has the messages that this one has, which the connection that goes
    /// on would give its stream once more. So this fails, before anything is done to the
    /// connection, which reads on, where the connection has another such stream. Streams for match
    /// rules, as those of proxies are, and the object server are no such streams: [Who gets each
    /// message](crate::connection::handover#who-gets-each-message) tells what the connection that
    /// goes on gets for them.
    ///
    /// A stream without a match rule made from the start of the hand-over until the connection
    /// stops reading, such as on another thread, can have messages that the hand-over holds too.
    /// The hand-over then fails once the connection stopped reading, with an error that says so,
    /// and so does every later hand-over of the connection. A stream made once the connection
    /// stopped reading gets nothing that the hand-over holds, and changes nothing.
    ///
    /// While it waits for the calls that the object server has under way, the connection reads on,
    /// and the hand-over takes what it queues on this stream off it: nothing bounds how much that
    /// is but the time that the hand-over waits.
    ///
    /// # Errors
    ///
    /// Those of [`Connection::hand_over`], and:
    ///
    /// * [`Error::Unsupported`], before anything is done to the connection, which reads on, for a
    ///   stream for a match rule ([`MessageStream::for_match_rule`]), which never had the messages
    ///   that did not match it, and where the connection has another stream without a match rule, a
    ///   clone of this one included, as told above.
    /// * [`Error::InputOutput`] of kind [`NotConnected`](std::io::ErrorKind::NotConnected), with
    ///   nothing taken out of the connection, if a hand-over through a stream stopped the
    ///   connection reading before, or if another stream without a match rule was made while this
    ///   hand-over, or one before it, stopped the connection reading, as told above. The connection
    ///   has stopped reading then, unless it ended before.
    ///
    /// [`Builder::build_message_stream`]: crate::connection::Builder::build_message_stream
    /// [`Builder::take_over`]: crate::connection::Builder::take_over
    /// [`Error::InputOutput`]: crate::Error::InputOutput
    /// [`Error::Unsupported`]: crate::Error::Unsupported
    #[cfg(all(target_os = "linux", feature = "handover"))]
    pub async fn hand_over(mut self, store: Store) -> Result<Stored> {
        let conn = Connection::from(&self);
        let queue = self.queue_to_hand_over()?;

        conn.store_hand_over(Some(queue), store).await
    }

    /// Hand the connection of this stream over, as [`MessageStream::hand_over`] does, but for the
    /// store, for a connection in this process to go on from where it stopped
    /// ([`Builder::handover`]).
    ///
    /// [`Builder::handover`]: crate::connection::Builder::handover
    #[cfg(all(test, target_os = "linux", feature = "handover", feature = "p2p"))]
    pub(crate) async fn take_handover(mut self) -> Result<Handover> {
        let conn = Connection::from(&self);
        let queue = self.queue_to_hand_over()?;

        conn.hand_over_through(Some(queue)).await
    }

    /// The queue of this stream, for the connection to be handed over through, unless the stream
    /// is one for a match rule, which never had the messages that did not match it.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    fn queue_to_hand_over(&mut self) -> Result<&mut ActiveReceiver<Result<Message>>> {
        if self.inner.match_rule.is_some() {
            return Err(crate::Error::Unsupported);
        }

        Ok(&mut self.inner.msg_receiver)
    }

    pub(crate) fn for_subscription_channel(
        msg_receiver: ActiveReceiver<Result<Message>>,
        rule: Option<OwnedMatchRule>,
        conn: &Connection,
    ) -> Self {
        let conn_inner = conn.inner.clone();
        // Without a match rule, this is the stream that `Builder::build_message_stream` builds
        // along with the connection, which is counted before anyone can hand the connection over.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let unfiltered = rule.is_none();
        #[cfg(all(target_os = "linux", feature = "handover"))]
        if unfiltered {
            conn_inner.unfiltered_stream_made();
        }
        #[cfg(all(target_os = "linux", feature = "handover"))]
        let held = !unfiltered && msg_receiver.overflow();

        Self {
            inner: Inner {
                conn_inner,
                msg_receiver,
                match_rule: rule.map(Arc::new),
                #[cfg(all(target_os = "linux", feature = "handover"))]
                unfiltered,
                #[cfg(all(target_os = "linux", feature = "handover"))]
                held,
            },
            closed_listener: None,
            terminated: false,
        }
    }
}

impl stream::Stream for MessageStream {
    type Item = Result<Message>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        match Pin::new(&mut this.inner.msg_receiver).poll_next(cx) {
            Poll::Ready(Some(item)) => {
                // The message may have been the last one queued.
                #[cfg(all(target_os = "linux", feature = "handover"))]
                this.inner.caught_up();

                return Poll::Ready(Some(item));
            }
            Poll::Ready(None) => {
                this.terminated = true;

                return Poll::Ready(None);
            }
            Poll::Pending => {
                #[cfg(all(target_os = "linux", feature = "handover"))]
                this.inner.caught_up();
            }
        }

        // Nothing is queued, so whether anything can still arrive is a question for the
        // connection. The socket reader closes this channel on its way out, but a runtime is
        // free to drop or abort the task it runs in, and then nobody ever does; the connection's
        // own closed flag is what says so in that case. Arming the listener before reading the
        // flag is what makes the pair race-free.
        if this.closed_listener.is_none() {
            this.closed_listener = Some(this.inner.conn_inner.closed_listener());
        }
        if !this.inner.conn_inner.is_closed() {
            let listener = this
                .closed_listener
                .as_mut()
                .expect("a listener was armed just above");
            if Pin::new(listener).poll(cx).is_pending() {
                return Poll::Pending;
            }
            // The listener has fired and is spent; the next poll that needs one arms it again.
            this.closed_listener = None;
        }

        match Pin::new(&mut this.inner.msg_receiver).poll_next(cx) {
            // A message can have landed while the connection was closing, so the queue has the
            // last word on when this stream ends.
            Poll::Ready(Some(item)) => Poll::Ready(Some(item)),
            Poll::Ready(None) | Poll::Pending => {
                this.terminated = true;

                Poll::Ready(None)
            }
        }
    }
}

impl OrderedStream for MessageStream {
    type Data = Result<Message>;
    type Ordering = Sequence;

    fn poll_next_before(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        before: Option<&Self::Ordering>,
    ) -> Poll<PollResult<Self::Ordering, Self::Data>> {
        let this = self.get_mut();

        match stream::Stream::poll_next(Pin::new(this), cx) {
            Poll::Pending if before.is_some() => {
                // Assume the provided Sequence in before was obtained from a Message
                // associated with our Connection (because that's the only supported use case).
                // Because there is only one socket-reader task, any messages that would have been
                // ordered before that message would have already been sitting in the broadcast
                // queue (and we would have seen Ready in our poll).  Because we didn't, we can
                // guarantee that we won't ever produce a message whose sequence is before that
                // provided value, and so we can return NoneBefore.
                //
                // This ensures that ordered_stream::Join will never return Pending while it
                // has a message buffered.
                Poll::Ready(PollResult::NoneBefore)
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(msg))) => Poll::Ready(PollResult::Item {
                ordering: msg.recv_position(),
                data: Ok(msg),
            }),
            Poll::Ready(Some(Err(e))) => Poll::Ready(PollResult::Item {
                ordering: Sequence::LAST,
                data: Err(e),
            }),
            Poll::Ready(None) => Poll::Ready(PollResult::Terminated),
        }
    }
}

impl FusedStream for MessageStream {
    fn is_terminated(&self) -> bool {
        self.terminated || self.inner.msg_receiver.is_terminated()
    }
}

impl From<Connection> for MessageStream {
    fn from(conn: Connection) -> Self {
        let conn_inner = conn.inner;
        // The stream is counted before it can get any message.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        conn_inner.unfiltered_stream_made();
        let msg_receiver = conn_inner.msg_receiver.activate_cloned();

        Self {
            inner: Inner {
                conn_inner,
                msg_receiver,
                match_rule: None,
                #[cfg(all(target_os = "linux", feature = "handover"))]
                unfiltered: true,
                #[cfg(all(target_os = "linux", feature = "handover"))]
                held: false,
            },
            closed_listener: None,
            terminated: false,
        }
    }
}

impl From<&Connection> for MessageStream {
    fn from(conn: &Connection) -> Self {
        Self::from(conn.clone())
    }
}

impl From<MessageStream> for Connection {
    fn from(stream: MessageStream) -> Connection {
        Connection::from(&stream)
    }
}

impl From<&MessageStream> for Connection {
    fn from(stream: &MessageStream) -> Connection {
        Connection {
            inner: stream.inner.conn_inner.clone(),
        }
    }
}

#[derive(Debug)]
struct Inner {
    conn_inner: Arc<ConnectionInner>,
    msg_receiver: ActiveReceiver<Result<Message>>,
    /// The match rule of the stream, which its clones share: the connection counts them as one
    /// stream for the rule, which the last of them to go takes away.
    match_rule: Option<Arc<OwnedMatchRule>>,
    /// Whether the stream is one without a match rule, which the connection counts, as a
    /// hand-over through another stream needs to know of it. `AsyncDrop` takes the match rule out
    /// of a stream that has one.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    unfiltered: bool,
    /// Whether the queue of the stream is one that holds the signals of a match rule that the
    /// connection took over, which lets go of its oldest signals once it's full, rather than hold
    /// the reader up, until its streams have caught up with it.
    #[cfg(all(target_os = "linux", feature = "handover"))]
    held: bool,
}

#[cfg(all(target_os = "linux", feature = "handover"))]
impl Inner {
    /// Note whether the streams of the queue have caught up with it, which the stream checks each
    /// time that it takes a message off the queue or finds none there, and as it goes: once they
    /// have taken every message off it, a queue that held the signals of a match rule that the
    /// connection took over holds the reader up when it's full, as any other does, from then on.
    fn caught_up(&mut self) {
        if self.held && self.msg_receiver.is_empty() {
            self.msg_receiver.set_overflow(false);
            self.held = false;
        }
    }
}

/// A clone of a stream without a match rule is another such stream of the connection, which a
/// hand-over through either of them counts. A clone of a stream for a match rule shares the
/// stream's hold of the rule.
impl Clone for Inner {
    fn clone(&self) -> Self {
        #[cfg(all(target_os = "linux", feature = "handover"))]
        if self.unfiltered {
            self.conn_inner.unfiltered_stream_made();
        }

        Self {
            conn_inner: self.conn_inner.clone(),
            msg_receiver: self.msg_receiver.clone(),
            match_rule: self.match_rule.clone(),
            #[cfg(all(target_os = "linux", feature = "handover"))]
            unfiltered: self.unfiltered,
            #[cfg(all(target_os = "linux", feature = "handover"))]
            held: self.held,
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // The messages that only this stream had yet to take go with its receiver, which may leave
        // the queue empty, its other streams caught up with it.
        #[cfg(all(target_os = "linux", feature = "handover"))]
        if self.held {
            let tail = self.msg_receiver.new_receiver();
            let _ = std::mem::replace(&mut self.msg_receiver, tail);
            self.caught_up();
        }
        #[cfg(all(target_os = "linux", feature = "handover"))]
        if self.unfiltered {
            self.conn_inner.unfiltered_stream_dropped();
        }
        let conn = Connection {
            inner: self.conn_inner.clone(),
        };

        if let Some(rule) = self.match_rule.take().and_then(Arc::into_inner) {
            conn.queue_remove_match(rule);
        }
    }
}

impl AsyncDrop for MessageStream {
    async fn async_drop(mut self) {
        let conn = Connection {
            inner: self.inner.conn_inner.clone(),
        };

        if let Some(rule) = self.inner.match_rule.take().and_then(Arc::into_inner)
            && let Err(e) = conn.remove_match(rule).await
        {
            warn!("Failed to remove match rule: {}", e);
        }
    }
}
