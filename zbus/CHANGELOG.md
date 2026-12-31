# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 6.12.0 - 2026-12-31

### ✨ Added
- Add `Signature::contains_gvariant_type`. It tells whether a signature has a type that only
  GVariant has: the maybe type (`m`) or the unit type (`()`). Without the `gvariant` feature of
  zbus_utils, which zgvariant enables, it always returns `false`.

### ♻️ Changed
- Don't check in `MatchRule::matches` that the arguments of the message are valid. A rule can now
  match a message with an invalid argument, such as a boolean of 2. A string without the null byte
  that ends it no longer matches. Use `message::Body::validate` to check a whole body.
- Serve a new object below an `fdo::ObjectManager` while the properties for its `InterfacesAdded`
  signal are still being read. So clients can now call the object shortly before this signal, and
  the reply to `GetManagedObjects` can already have it. `PropertiesChanged` signals of the object
  can also come first. If they're sent through a `SignalEmitter` or `Connection::emit_signal`, no
  value in `InterfacesAdded` is older than theirs. If the interface is unregistered before the
  signal, clients only get `InterfacesRemoved`. The same goes for the signals about the objects
  below a new `fdo::ObjectManager`.
- Have `GetManagedObjects` fail with `UnknownInterface` if its `fdo::ObjectManager` is unregistered
  or replaced before the reply.
- Have `Get` and `GetAll` fail with `UnknownObject` or `UnknownInterface` if the interface is
  unregistered while they read its properties. If the interface is replaced meanwhile, they now read
  those of the new one. If it's replaced during each of ten such attempts, they fail with `Failed`.
- Leave a property out of `InterfacesAdded` signals and replies to `GetManagedObjects` if its value
  can still be out of date after ten attempts to read it. For example, `PropertiesChanged` signals
  can keep invalidating it. Such a reply can also lack the properties of the newest objects if
  objects keep being added meanwhile. Clients can then get them with `Get`.
- Leave out the automatic `PropertiesChanged` signal after a `Set` call if the interface was
  unregistered or replaced meanwhile.
- Have `ObjectServer::at` and `ObjectServer::remove` wait if a message about objects, such as a
  `PropertiesChanged` signal, is just being sent.
- Don't wait in `ObjectServer::remove` for running property getters and setters of the interface.
  They can now still be running after `remove` returned, as the methods of the interface always
  could. The interface is only dropped once they have returned.

### 📦 Dependencies
- Update zbus_utils to 6.3.0. If your program also uses zgvariant, update that too, once its next
  version is out.

### 🗑️ Deprecated
- Deprecate `Signature::contains_maybe`. Use `Signature::contains_gvariant_type` instead.

### 📝 Documentation
- Document that encoding a string doesn't check it for null bytes. A message bus disconnects a
  program that sends a string with a null byte.
- Correct when `ObjectServer::at` and `ObjectServer::remove` can deadlock because of an
  `fdo::ObjectManager`. They wait for each interface that it has to announce because of the call. So
  a method that makes such a call can deadlock if its own interface is one of these, or if one of
  these waits for its interface. An interface can make all such calls if its methods and property
  setters all take `&self`, and nothing calls `InterfaceRef::get_mut` on it. If it uses a lock for
  its state, it must not hold the lock during such a call. Previously, the documentation said that a
  `&self` method always can.

### 🐛 Fixed
- Convert a struct with braces but no fields, such as `struct Foo {}`, to a `Variant` without a
  panic, if it has the `Variant` or `OwnedVariant` derive macro. It's now converted to a zero byte,
  and from any byte, as `Serialize` and `Deserialize` do it. Previously, it was converted from any
  structure. Such a struct now also converts from a `Variant` that borrows from a received message.
- Report an error for a tuple struct without fields, such as `struct Foo();`, in the `Variant` and
  `OwnedVariant` derive macros. Previously, they panicked.
- Deserialize the empty body of a message as a tuple struct without fields. Previously,
  `message::Body::deserialize` returned an error for that, although such a struct can be sent as a
  body.
- Return an error from `message::Builder::build` if the body has a tuple struct without fields
  inside of another type, such as a `Vec`. D-Bus has no structures without fields, and a message bus
  disconnects a program that sends one. Previously, zbus built the message. The same is true for a
  `Signature` value that has such a structure in it.
- Refuse GVariant's maybe type (`m`) in more places if the program also uses zgvariant: in the
  signature of a received message, in the signatures that `message::Body::validate` finds in a body,
  and in a `Variant` from a format such as JSON. zbus already refused to encode and decode values of
  this type.
- Leave the null byte out of the error for a string that has one. Previously, the text of the error
  repeated it. So on a peer-to-peer connection, a client that sent such a string in a method call
  got an error without a text. If the string isn't UTF-8 either, the error is now `Error::Utf8`.
- Let property getters and setters register and unregister objects. Previously, such a getter or
  setter never returned. The documentation of `ObjectServer::at` tells when this can still deadlock.
- Return from `ObjectServer::interface` without waiting for a running `&mut self` method of the
  interface. Previously, such a method waited forever if it looked up its own interface. #1430
- Let the `Drop` of an interface block on the `ObjectServer`, for example to unregister another
  object. Previously, it waited forever if `ObjectServer::remove` dropped the interface.
- Never reply to `GetManagedObjects` with an older value of a property than a signal before the
  reply had. Previously, this could happen if the property changed during the call. This covers the
  `InterfacesAdded` signals of the `ObjectServer`, and `PropertiesChanged` signals that are sent
  through a `SignalEmitter` or `Connection::emit_signal`.

### ⚡️ Performance
- Deserialize an `a{sv}` or `av` in 20 to 30% less time, and serialize it in 5 to 10% less.
- Deserialize ASCII strings in a single pass over their bytes. An array of strings of up to 60 bytes
  takes about 30% less time, or about 40% less with link-time optimization.
- Check strings that aren't ASCII faster in `message::Body::validate`. This takes about 18% less
  time for an array of German strings, and about 8% less for one of Chinese strings.
- Check messages against match rules faster. Rules with arguments gain the most: for a
  `NameOwnerChanged` signal and rules with an `arg0`, this takes 75 to 80% less time.
- Use about 4 KiB less memory for each match rule on 64-bit platforms.

### 🔒️ Security
- Fix deadlocks after which no object of an `ObjectServer` answered. They could happen if a method
  registered or unregistered an object while something else waited for the interface of that method.
  This could be a property call, `Introspect`, `GetManagedObjects`, or another task that looked up
  the interface or registered an `fdo::ObjectManager` above it. The methods of an interface were
  only safe if all of them, and all of its property setters, took `&self`, and nothing called
  `InterfaceRef::get_mut` on the interface.

## 6.11.1 - 2026-12-30

### 📦 Dependencies
- Update zbus_utils to 6.2.2.

### 🐛 Fixed
- Serve the method calls that a bus sends without a destination again. The IBus daemon calls input
  method engines this way, so none of them worked on zbus 6.11.0. As in 6.10, a match rule with a
  `destination` matches any message without a destination again. So a `MessageStream` for such a
  rule also yields broadcast signals again. #2291
- Send no error for a method call with `message::Flags::NO_REPLY_EXPECTED` if the `ObjectServer`
  can't run the method, for example because it doesn't exist.
- Return an I/O error of kind `NotConnected` if an interface is registered, looked up or
  unregistered with an `ObjectServer` whose connection is gone. Previously, this caused a panic.
  Without the `object-manager` feature, only a lookup did.
- Serialize and deserialize enum variants that hold a struct, such as `Add(Item)`, or another enum
  with data, and arrays of two or more variants that hold data. Previously, serializing these
  usually failed or caused a panic, and in rare cases gave a wrong encoding. Deserializing such
  arrays failed.
- Refuse to serialize an enum variant that holds a `String` with the signature `(u(s))`, if a
  program writes that by hand. zbus couldn't deserialize it. Such a variant has the signature
  `(us)`. If a peer needs `(u(s))`, have the variant hold a `(String,)` instead.
- Align a unit variant as a structure if its enum also has variants that hold data. Such an enum
  needs a signature written by hand, such as `(ut)`. Previously, zbus couldn't deserialize an array
  of these unit variants that it had serialized itself. Their encoding only changes where they don't
  start at a multiple of 8 bytes.
- Count nested containers as the D-Bus specification does. All structures of an enum variant now
  count, so zbus no longer accepts values that are nested too deep. In `message::Builder::build` and
  `message::Body::deserialize_ignore_signature`, the list of the arguments no longer counts as a
  structure, so these accept arguments that are nested up to the limits.
- Return `Error::ExcessData` for a signature of more than 255 bytes, or a string of 4 GiB or more.
  Previously, serializing one caused a panic.
- Refuse a variant whose signature isn't a single type, as the D-Bus specification requires.
  Previously, zbus read the signature `yy` as `(yy)`, and `wire::as_variant::Serialize` serialized
  `()` as a variant without a type.
- Return an error if a value doesn't fit the signature that it's serialized with. Previously, a
  struct with fields as `y`, a tuple as a dict, and an `Option` without the `option-as-array`
  feature caused a panic. A file descriptor as `(h)` was serialized as its number in the process,
  and a unit variant as `(s)` as its index.
- Deserialize a `Vec` of a type that reads a fixed number of array elements, such as
  `struct Address([u8; 4])` with the signature `ay`. Previously, this failed. If an array has more
  elements than such a type reads, zbus now skips the rest of them. Previously, it read what follows
  the array at the wrong offset.
- Deserialize a variant as a type that skips its signature by reading it as `()`. Previously, zbus
  read what follows the variant from the wrong place, or panicked.
- Write byte arrays in full in `wire::to_writer`. Previously, bytes could be missing without an
  error if the writer took fewer of them than it got. This concerned types that serialize their
  bytes in one go, such as `FilePath` and those of serde_bytes.
- Keep a structure that holds a single variant as it is in a `Variant`. Previously, `Variant::new`
  and the conversions of containers into a `Variant` took its signature, `(v)`, for `v`.
- Keep all entries of a dictionary with signatures as its keys in a `Dict` or a `Variant`.
  Previously, most of them were lost.
- Compare a `Signature` with a string that isn't ASCII without a panic. Also tell `(ii)` from
  `xiiy`, and `a(ii)` from `aii`.
- Deserialize an `OwnedVariant` with `serde_json::from_value` and `serde_json::from_reader`. Also
  deserialize a `Variant` from packed CBOR, and from UTF-8 bytes in place of a string or an object
  path. Previously, these failed.
- Go by the names of the two fields when deserializing a `Variant` from a format such as JSON.
  Previously, zbus took the first one for the signature and the second one for the value. A value
  that comes before its signature is now an error. Other fields are ignored.
- Check the signature in `wire::as_variant::Deserialize` as soon as it's read. So if it comes before
  the value, the error for a value of another type now names the signature. The two fields can still
  come in either order. Also take the fields from packed CBOR, and by the names that zvariant gave
  them up to 4.2.
- Return an error if a `Variant` in such a format has no value, a `None` or a `Some` of RON as its
  value, or a structure with too few fields. Previously, the first two could cause a panic, and the
  last one gave a structure that didn't match its signature.

## 6.11.0 - 2026-12-29

### ✨ Added
- Add an option to serve method calls one at a time, in the order in which they arrive:
  `ObjectServer::serve_calls_sequentially` and `connection::Builder::serve_calls_sequentially`.
  `ObjectServer::serves_calls_sequentially` tells whether it's on. The option covers all interfaces,
  including the standard ones, such as `org.freedesktop.DBus.Properties`. It also limits how many
  calls zbus keeps in memory. Turn it on for a peer-to-peer connection whose peer you don't trust.
  With the option on, don't make D-Bus method calls over the same connection from your interfaces.
  Such a call may never get its reply. #1596
- Add `match_rule::Builder::path_arg`, `match_rule::Builder::add_path_arg` and
  `MatchRule::path_args`. They take and give any string as the value of an `argNpath` key, not only
  valid object paths.
- Convert an `ObjectPath` or an `OwnedObjectPath` into a `Str`, and a `Str` into an `ObjectPath`.

### 📦 Dependencies
- Update zocket to 0.3.
- Update zruntime to 0.3.1 and zoter to 0.3.1.

### 🗑️ Deprecated
- Deprecate `match_rule::Builder::arg_path`, `match_rule::Builder::add_arg_path` and
  `MatchRule::arg_paths`, which only deal with valid object paths. Use
  `match_rule::Builder::path_arg`, `match_rule::Builder::add_path_arg` and `MatchRule::path_args`
  instead. The new builder methods accept any string, even if it isn't a valid object path.
  `MatchRule::arg_paths` leaves out the values that aren't valid object paths.

### 🐛 Fixed
- Don't match the path `/a/bc` with the match rule `path_namespace='/a/b'`.
- Accept any string as the value of an `argNpath` key in a match rule, as the D-Bus specification
  does. An example is `arg0path='/aa/bb/'`. Previously, `MatchRule::try_from` returned an error if
  the value wasn't a valid object path.
- Have the `argNpath` keys of a match rule match strings too. They now also match if the argument or
  the value of the key ends with a `/` and is a prefix of the other. For example,
  `arg0path='/aa/bb/'` matches `/aa/bb/cc` and `/aa/`. Previously, these keys only matched an object
  path equal to their value. So a `MessageStream` missed signals that the bus had sent for its rule.
- Have the `arg0namespace` key of a match rule only match strings. Previously, it could also match
  an argument of another type, such as an array of bytes.
- Don't match messages without a destination, such as broadcast signals, with a match rule that has
  a `destination`. dbus-broker sends broadcast signals for such a rule. A `MessageStream` now leaves
  them out. On a peer-to-peer connection, it also leaves out other messages without a destination.
- Return an error for a match rule string that has both `path` and `path_namespace`. The D-Bus
  specification doesn't allow that. Previously, only the last of the two counted.
- Return an error for a match rule string that has a key such as `arg0pathfoo` or `arg+1`.
  Previously, zbus took these for `arg0path` and `arg1`.
- Have `match_rule::Builder::add_arg` add the argument after the `argN` key with the highest index.
  Previously, it could replace an argument. For example, `builder.arg(1, "a").add_arg("b")` left out
  `a`. `match_rule::Builder::add_arg_path` had the same problem. It only counts the `argNpath` keys,
  as the new `match_rule::Builder::add_path_arg` does.
- Wait for room in the socket to send a message with file descriptors on Apple platforms and NetBSD.
  Previously, such a send failed with `EMSGSIZE` if the peer was slow to read. It still does if the
  low-water mark of the socket (`SO_SNDLOWAT`) is too small for the file descriptors.

### 🔒️ Security
- Close a connection without waiting for its peer to read. `Connection::close`, or an invalid
  message that ends the connection, now also ends the sends that wait for the socket. Such a send
  tries once more, and fails with an I/O error of kind `NotConnected` if it still has to wait.
  Previously, the close waited behind such a send for as long as the peer didn't read.

## 6.10.0 - 2026-12-29

### ✨ Added
- Add Message::has_unknown_header_fields. It tells whether a message has header fields whose codes
  zbus doesn't know.

### 📦 Dependencies
- Update zbus_utils to 6.2.1.
- Update zruntime to 0.3.

### 📝 Documentation
- Document that the server of a peer-to-peer connection waits for its client's handshake for as long
  as the client takes.

### 🐛 Fixed
- Check the object path in a deserialized Variant. Previously, an invalid one was accepted.
- Reject a message with an unknown header field whose variant holds more than one value. The D-Bus
  specification only allows one.
- End the connection on a message of another version of the D-Bus protocol that comes in over a
  connection::socket::Channel, or that another crate's implementation of
  connection::socket::ReadHalf makes. The D-Bus specification requires that. Previously, such a
  message was read like one of version 1.
- Set the position of each message that another crate's implementation of
  connection::socket::ReadHalf makes. Previously, such a message was at position 0, so a join of a
  method call with a stream of signals could yield their messages in the wrong order.
- Close the socket if an invalid message ends the connection. Previously, the socket stayed open
  until the program closed or dropped the connection, and the peer could wait indefinitely.
  Connection::close now also succeeds on a socket that isn't connected any more.

### 🔒️ Security
- Have a Connection ignore well-formed messages of unknown types (GHSA-v9rf-3vmw-55xv). The D-Bus
  specification requires that. Previously, such a message ended the connection. This mostly concerns
  peer-to-peer connections. A bus only passes such messages on to monitors.
  PrimaryHeader::parse_with_len and Message::from_parts still return an error for such a message.
- Ignore most invalid messages from a bus. If such a message is a reply, the method call that its
  reply serial refers to fails. Previously, an invalid message ended the connection to the bus,
  although another peer had made it. The documentation of Connection::is_closed lists those that
  still do.
- Ignore header fields with unknown codes even if their types go beyond a limit of the D-Bus
  specification. Previously, the whole message was invalid.
- On platforms other than Unix, treat the type of a file descriptor (h) as that of a u32, in the
  signature of a message body and in a Variant. The value is the index of the file descriptor, which
  zbus can't receive there. Previously, a message with this type in its signature ended the
  connection.
- Ignore NameOwnerChanged signals with wrong arguments in the stream of
  Proxy::receive_owner_changed, and when a stream of the signals of a well-known name is created.
  Previously, such a signal from the peer of a peer-to-peer connection caused a panic.
- Return Error::IncorrectType if a Structure has fewer fields than the type that it's converted to:
  a tuple, or a type with the Variant or OwnedVariant derive macro. Previously, this caused a panic.
- Return an error for a property value that is wrapped in more variants than its type allows.
  Previously, this caused a panic with some types, such as an untagged enum.
- Return an error for the length of a string that a 32-bit platform can't add to its position.
  Previously, it caused a panic.
- Fail a handshake on a line longer than 16 KiB, on file descriptors that come before its end, and
  after the server rejects the client 6 times. Previously, there were no such limits.
- Reject a client that authenticates with EXTERNAL and leaves out its user ID, if the socket has no
  credentials and connection::Builder::user_id isn't set. Previously, the server let the client in.
- Grow the buffer of a received message as its bytes come in. Previously, the buffer had the whole
  length that the header gives as soon as the header was in.
- Share the signature of a deserialized Variant among the containers in it. Previously, each
  container held a copy of its own signature. In a value of many small containers, the copies took
  more memory than the rest of the value.
- Allocate exactly enough room for the fields of a deserialized Structure. Previously, it had room
  for at least 4 fields.
- Stop reading a message after the last argument that a match rule needs. Previously, each match
  rule with arguments had zbus deserialize the whole body. MatchRule::matches now also returns true
  for a message that is invalid after that argument.

## 6.9.0 - 2026-12-26

### ✨ Added
- Implement FromStr for the owned names, such as OwnedBusName, for OwnedObjectPath and for
  OwnedMatchRule, so that `"/org/zbus".parse::<OwnedObjectPath>()` works.

### 🐛 Fixed
- Fail with Error::ExcessData where an Option is read from an array of more than one element, with
  the option-as-array feature, rather than take the first element and misread what follows.

### 🔒️ Security
- Ignore header fields with unknown codes, as the D-Bus specification requires, rather than reject
  the message and stop reading from the connection. On a bus that passes these fields on, such as
  dbus-broker or dbus-daemon before 1.13, any peer that may send messages to a program could cut it
  off this way: a service kept its name, but answered no more calls, and a client's pending calls
  failed and its streams ended. Code 0, which isn't a valid one, is still an error. #2123
- Check the values of the ignored fields in Body::validate, along with the body, for programs that
  pass messages on.

## 6.8.0 - 2026-12-19

### ✨ Added
- Carry the states of interfaces over a hand-over: the method that `#[zbus(save)]` marks returns
  the state of an interface, and the one that `#[zbus(resume)]` marks takes it in the next instance
  of the service, where the builder serves an interface of the same name at the same path
  (Builder::serve_at). An interface added once the connection is built starts afresh.

### 💥 Breaking
- Hand connections over through the file descriptor store that systemd (254 or later) keeps for a
  service, so that a D-Bus service can restart without dropping its clients: Connection::hand_over
  takes the connection::handover::Store that Store::from_env or Store::from_passed gives, and
  Builder::take_over, now a method of the builder, borrows it (`take_over(store.as_mut())`), and
  goes on with the connection that was handed over, or connects afresh where it can't.
- Remove Handover and ChannelHandover, and with them the hand-overs within a process and those of a
  connection over a socket that zbus doesn't drive. ReadHalf::can_take_unread and
  ReadHalf::take_unread are hidden, as a hand-over no longer calls them on a half of your own.
- Remove MessageStream::hand_over: a hand-over carries over the method calls that the object server
  didn't take, and Builder::build_message_stream fails with Error::Unsupported on a builder of
  Builder::take_over.
- Keep zoter's types out of the API: Error::Handover holds an io::Error rather than zoter's Error,
  which no longer converts into an Error.
- Refuse the hand-overs of zbus 6.7 and earlier, whose records have another major version: a
  service that restarts from those onto this release connects afresh.

### ♻️ Changed
- Have the handover feature turn on service.
- Have the tracing feature turn on zoter's logging.
- Carry the well-known names of a connection over a hand-over, as the connection has them, rather
  than request them again: a name that another peer took during the restart stays lost, or has the
  connection wait in its queue where its request allowed that (without DO_NOT_QUEUE).
- Have a hand-over remove the match rules that zbus added at the bus for the connection, rather than
  leave them to add up with each restart, towards the limit of rules that the bus allows a
  connection. The connection that takes over adds those of its streams and proxies again, and the
  signals that come in for them meanwhile are lost. The rules that the program added itself,
  through fdo::DBusProxy::add_match_rule, stay with the bus, for the program to remove.
- Have the connection that takes over start writing what the one that was handed over left
  unwritten as soon as it is built, rather than with its first send, so it needs no
  Connection::flush. What was left still goes out ahead of anything that the connection sends.

### 📦 Dependencies
- Update zoter to 0.3, which the handover feature pulls in on Linux.
- Update windows-sys to 0.101.

### 📝 Documentation
- Correct the docs of Connection::request_name on when it fails.

### 🐛 Fixed
- Keep a name that the bus puts the connection back in the queue of, as where another peer takes a
  name that the connection requested without DO_NOT_QUEUE, rather than forget it: the connection
  owns the name again once the bus gives it back, and Connection::release_name takes it out of the
  queue.
- Don't panic as a connection with no unique name, such as one built on
  Builder::authenticated_socket, loses a name while zbus logs at the info level.
- Remove the match rules of the NameAcquired and NameLost signals of a requested name once nothing
  needs them, as where the connection releases the name, the bus refuses it or the connection loses
  it for good, rather than keep them for as long as the connection lives.
- Remove the match rule of a MessageStream only once the stream and all its clones are gone, rather
  than as each goes, which ended the others and took the rule away from the next stream for it.
- Add a match rule to the bus again for the next stream for it where its removal, as the last
  stream for it went, failed or was given up on, rather than leave that stream without its signals.
- Fail Builder::build_message_stream at once, with Error::Failure, where the queue of its stream
  can't hold the replies to the calls that request its names, rather than wait for good.

### ⚡️ Performance
- Add the match rule of the NameAcquired signals of a name only where its request lets the
  connection wait in its queue, and that of its NameLost signals only where it lets another
  connection take it: a request with the default flags, as Connection::request_name and
  Builder::name make, adds one rule rather than two, and a build makes one call fewer per name.

## 6.7.0 - 2026-12-17

### ✨ Added
- Add UniqueName::is_bus, which tells the bus's own name, org.freedesktop.DBus, from the unique
  names of its peers.
- Tell the process ID of the peer of a unix socket on Apple's platforms, FreeBSD 13 and later,
  NetBSD and OpenBSD, and the credentials of the peer on tvOS, watchOS and visionOS too.

### 📦 Dependencies
- Drop the direct dependencies on rustix and socket2: zbus makes its system calls through std and
  libc, and passes file descriptors and asks for the credentials of a peer through zocket 0.2, a new
  dependency on unix. #2205
- Require zruntime 0.2.5, which doesn't depend on them either.
- Build the core feature without libc and rustix.

### 📝 Documentation
- Write the docs that depend on features as plain doc comments, so that they read the same in every
  build. #2116
- Trim the README down to what newcomers need.

### 🐛 Fixed
- Make received file descriptors close-on-exec, atomically where the platform can, and right after
  the read elsewhere, such as on Apple's platforms.
- Send with MSG_NOSIGNAL on Apple's platforms too, from macOS 11 and iOS 14 on, so that a send to a
  peer that closed its end fails, rather than raise SIGPIPE.
- Fail the message whose file descriptors the kernel dropped, which could take those of a later
  message, and don't hand its connection over.
- Fail ConnectionCredentials::from_socket on Linux and Android for a socket that holds no
  credentials of a peer, such as one that isn't connected or a datagram socket that connect(2)
  connected, rather than tell a user ID of 4294967295.
- Decode percent-escapes in the paths, abstract names and directories of unix addresses, the path
  and arguments of unixexec ones, and the host and family of TCP ones, so that a literal `%` in
  them is written `%25` now. #2140

### ⚡️ Performance
- Upgrade the object server's reference to the connection once for each method call, not twice.
  #2139

### 🔒️ Security
- Fail the handshake, rather than panic, on a line that a peer starts with a line feed.

### ✅ Testing
- Make the tests' system calls through std, libc, Tokio and zocket, rather than rustix and socket2.
- Have the unixexec tests' stdio bridge connect to the session bus. #2138

## 6.6.0 - 2026-11-30

### ✨ Added
- Add the core feature, the D-Bus API that needs no connection, for programs that do their own I/O.
- Add the core-p2p feature, with Guid::generate.
- Add ConnectionCredentials::from_socket, the credentials of a unix socket's peer, which needs no
  runtime, with comms or core-p2p.
- Expose connection::handshake, the commands of the auth protocol.
- Add PrimaryHeader::parse_with_len, to tell a message's length.
- Add Message::from_parts, a message of its bytes, which takes the FDs that its header counts from
  those that wait.
- Make Body::validate available without bus-impl.
- Add fdo::machine_id, the ID of the machine, with core.
- Make connection::Builder::build_message_stream and ConnectionCredentials::of_peer available
  without bus-impl.

### 📦 Dependencies
- Build syn only for zbus_macros, on the host, rather than for the target of zbus as well.

### 🗑️ Deprecated
- Deprecate the bus-impl feature, whose API buses implement themselves.
- Deprecate connection::Builder::unique_name.
- Deprecate connection::Builder::validate_bodies in favour of Body::validate.
- Deprecate Connection::set_unique_name.
- Deprecate Message::with_sender.
- Deprecate Message::from_bytes in favour of from_parts, which is safe.

### 📝 Documentation
- List the process-token lookup of a Windows peer as blocking work.
- Document the memory that a Variant takes for each value it holds.
- Document the limits that the wire format enforces.

### 🐛 Fixed
- Deserialize each number of a Variant as the type of its signature, from formats such as JSON too.
- Name the string, not the signature, when a Variant refuses one.
- Tell a body of one structure, `(su)`, from a body of its fields, `su`, in a received message.
- Refuse a received message whose header fields are longer than 64 MiB, the most that the
  specification allows an array.
- Check the lengths of a received message against their limits before adding them up, which
  overflowed on 32-bit targets.
- Refuse to serialize or deserialize an array longer than 64 MiB, the most that the specification
  allows, and to build a message with one, its header fields included.
- Refuse header fields longer than 64 MiB in the deprecated Message::from_bytes and
  Message::with_sender, and messages longer than 128 MiB in from_bytes.

### ⚡️ Performance
- Parse the header of each received message once. #2175
- Move a deserialized Variant into an OwnedVariant, not copy it. #2175
- Hold an `ay` in a Variant as bytes rather than a Variant of each. #2175

### 🔥 Removed
- Drop the NSS lookup of peers' groups on Linux < 4.13 and Android, where their credentials now
  leave the groups out.

### 🔒️ Security
- Don't overflow the stack on a string that a Variant can't borrow, such as a signature that a peer
  sets a Variant property to.
- Check each field's type before reading it in Header::deserialize. #2175

### ✅ Testing
- Move the peer-credentials benchmark to the `connection` target.

## 6.5.0 - 2026-11-20

### 🐛 Fixed
- Pass a D-Bus error of another domain on to a method's caller under its own name, not as
  org.freedesktop.zbus.Error.
- Don't send calls made once a dropped reader closed the connection.

## 6.4.0 - 2026-11-20

### ✨ Added
- Add Connection::hand_over, with the object server taking part.
- Add ResponseDispatchNotifier::followed_by, for work after a response that a hand-over waits for.
- Pass both ends of a channel on to another process, through ChannelHandover.
- Add Error::Handover for zoter errors, so `?` works on them.
- Take each message over for those that are yet to get it.
- Add Message::error_for_serial to reply without the call header.

### 📦 Dependencies
- Update zcheapstr to 1.3, whose Str decodes any string and is (de)serialized as a plain string in
  every format.
- Update zoter to 0.2, which the handover feature now builds on: a service that calls zoter itself
  needs 0.2 too.
- Update jiff to 1.0: the jiff feature implements Type and Basic for the types of jiff 1.0, among
  them ZonedDateTime, which is jiff 0.2's Zoned renamed.

### 📝 Documentation
- Warn against waiting for a block_on on another thread.

### 🐛 Fixed
- Serialize names, GUIDs and owned paths and rules as plain strings, so that RON reads them back.
- Decode a MatchRule from a string that isn't lent.
- Decode an ObjectPath from a string that isn't lent. #2151
- Fail a hand-over through a stream that is not the only one. #2137

### ⚡️ Performance
- Decode an owned name, GUID or path with one allocation, not two.
- Borrow the string of a name or GUID decoded from a message.
- Hand over a connection with no object server at less cost.

## 6.3.0 - 2026-11-13

### ✨ Added
- Hand a connection over with MessageStream::hand_over, with the new handover feature, on Linux.
- Take a connection over with Builder::take_over.
- Save and restore a Handover through zoter's traits.
- Add Connection::prepare_hand_over, for sends that don't wait.
- Add ReadHalf::can_take_unread and ReadHalf::take_unread.
- Add WriteHalf::can_resume_writes, for halves of your own.
- Resume cut-off sends, adding Connection::flush and unwritten_len.
- Look up the credentials of the peer of a unix socket.
- Add fallback interfaces to the object server. #2112
- Support jiff as an alternate time crate.

### ♻️ Changed
- Write the sockets that zbus drives from the connection itself.
- Make Builder::build_message_stream available with the handover feature too.
- Keep a long message that Reader reads in the reader itself.

### 📝 Documentation
- Describe the ConnectionStats counters as the specification does.
- Document when a lazily started object server misses calls.

### 🐛 Fixed
- Convert a slice of Fds into an Array. #1730
- Escape the bytes of a displayed byte string. #1813
- Use the specified names of the ConnectionStats FD entries. #2126
- Close a connection before its streams end.
- End a connection over a unix socket or a channel on UnexpectedEof.
- Fail MessageStream::for_match_rule if the reader ends meanwhile.
- Fail a method call before it is sent once the reader ended.
- Make the default receive_message cancel-safe and count its fds.
- Leave the process descriptor out where the kernel has none.
- Look up all of the groups of a user, however many.
- Give each group of the peer of a unix socket once.
- Take the credentials of a peer in another PID namespace.
- Send a message with fds in a write of its own.

### ⚡️ Performance
- Keep the credentials that the server handshake looked up.
- Take the groups of a peer from its socket on Linux.

### ✅ Testing
- Speed up the tests of big sends through a half of your own.
- Subscribe before registering the fallback in a fallback test.
- Keep ReadinessFirst's readiness waits across polls.

## 6.2.1 - 2026-11-01

### 🐛 Fixed
- Check message bodies without an `if let` guard.

### ✅ Testing
- Benchmark taking a burst of signals off a connection's socket.
- Benchmark checking a body of dicts of variants.

## 6.2.0 - 2026-10-29

### ✨ Added
- Add Connection::send_all. #2078
- Add WriteHalf::send_messages.

### ♻️ Changed
- Hand several buffers to each send of a runtime's socket.

### 🐛 Fixed
- Limit nesting for each signature, and count dict entries. #2087
- Reject a received message whose path field isn't an object path.
- Accept references to unsized types as interface args again. #2076

### ⚙️ Other
- 🦺 Reject a header with an unended string or a repeated field.
- 🦺 Let a connection check the body of each message it receives.
- 🦺 Add Body::validate, for a bus to check bodies with.
- 🦺 Check a received message as a whole, not only its fields.

### ⚡️ Performance
- Call the read half itself rather than through its Box.
- Read ahead of each message on the sockets that zbus drives. #2085
- Allocate a received message once, at its exact length.
- Leave the maybe type of GVariant to the signature parser.
- Add Message::with_sender, for a bus to set senders with.
- Leave room for None in where a header field lies.
- Parse message headers with winnow rather than serde. #2080
- Read the header fields of a message without checking them again.

### ✅ Testing
- Hold deserializing to the nesting that Body::validate allows.
- Benchmark parsing and checking short signatures.
- Fuzz the parser of message headers against serde.
- Benchmark decoding a received message.

## 6.1.0 - 2026-10-22

### ✨ Added
- Support the eavesdrop key of match rules.

### 💥 Breaking
- Go back to a HashMap for the interfaces of fdo::ManagedObjects, which 6.0.0 turned into a
  BTreeMap, to match the InterfacesAdded signal and PropertiesProxy::get_all. #2064

### 🐛 Fixed
- Escape apostrophes in match rule strings.
- Parse match rule strings as the specification has them.
- Reply InvalidArgs to arguments that don't deserialize.

### ⚡️ Performance
- Don't copy the string of an OwnedMatchRule to deserialize it.

## 6.0.0 - 2026-10-16

The book's [Upgrading to zbus 6.0](https://z-galaxy.github.io/zbus/upgrading-to-6.html) chapter
is the complete list of this release's breaking changes; the Breaking group below holds only some
of them.

### ✨ Added
- Run connections on Tokio on WASI.
- Add spawn_process to traits::Runtime.
- Add connect_tcp and connect_unix to traits::Runtime.
- Add a flush hook to WriteHalf.
- Make block_on part of the public API.
- Do every socket's I/O through the connection's runtime.
- Make a build with neither backend valid.
- Accept any runtime through Builder::runtime.
- Add the traits through which a runtime serves a connection.
- Add FilePath::as_c_str.
- Mark the builders and their setters as must_use.
- Defer connection builder errors to build().
- Defer message builder errors to build().
- Defer proxy builder errors to build().
- Defer match rule builder errors to build().
- Accept more typed values in name and path conversions.
- Add Structure::builder.
- Expose common wire types at the crate root.
- Use Serde and Type for interface properties.
- Use Serde and Type for proxy properties.
- Gate the D-Bus API behind the comms feature.
- Add ConnectionCredentials::into_process_fd.
- Support conversion from/to BTreeMap for Variant and OwnedVariant.

### 💥 Breaking
- Declare AsyncDrop without async-trait.
- Drop the From<hex::FromHexError> impl of Error.
- Take std socket types in Builder::unix_stream and tcp_stream, and drop
  Builder::async_io_unix_stream and async_io_tcp_stream.
- Drop the unused lifetime of StructureSeed.
- Return StartServiceReply from start_service_by_name.
- Drop the VSOCK transport.
- Drop the enumflags2 feature.
- Make MethodFlags a bitflags type.
- Make message::Flags a bitflags type.
- Make RequestNameFlags a bitflags type.
- Take and give queue sizes as NonZeroUsize.
- Hand out listeners of zbus's own types.
- Replace the `async-io` feature and crates with `default-rt`: zruntime's runtime, one per
  thread that calls block_on and driven by that thread.
- Remove the blocking API.
- Stop generating blocking proxies.
- Drop the properties cache from proxies without properties.
- Drop the format from the wire Context.
- Drop the Format dispatch from Signature.
- Unify the error types.

### 👷 CI
- Measure the single-thread benchmarks by CPU simulation.

### ♻️ Changed
- Rename DispatchResult2 to DispatchResult.
- Convert Interest to zruntime's in a private function.
- Poll the runtime-less block_on's future without futures-lite.
- Race a timeout's future and its sleep without futures-lite.
- Take the next item of a stream without futures-lite.
- Rename Value to Variant. #1947
- Register sockets with Tokio on Windows through its own stream.
- Make the unixexec and ibus features non-default.
- Connect to an address without cloning it.
- Remove redundant downcast checks.
- Take the blocking-work thread from zruntime.
- Take the async locks from zruntime.
- Run transport helper processes on the connection's runtime.
- Hand blocking work to the runtime when it is asked for.
- Connect every transport on the connection's runtime.
- Dispatch every runtime arm through the trait.
- Take a connection's tasks and timers from one runtime.
- Rename the `abstractions` module to `runtime`.
- Rename Body::deserialize_unchecked.
- Make `tracing` an optional feature. #331
- Put the service-side ObjectManager behind a feature.
- Put the ibus transport behind a feature.
- Put the unixexec transport behind a feature.
- Keep the signal path non-generic.
- Keep the method call path non-generic.
- Build signature mismatch errors out of line.
- Write introspection doc comments through a helper.
- Convert method handler errors in one place.
- Build replies in one non-generic step.
- Write message bodies through a trait object.
- Use the root wire API in callers and examples.
- Add `service` feature. #1135
- Add `proxy` feature.
- Declare the standard interface proxies separately.
- Convert property values in memory.
- Remove no-op `async-fs` cargo feature. #1287
- Gate integration tests in modules.
- Rename zvariant_utils to zbus_utils.
- Tidy the imports the crate merge left behind.
- Move the zvariant derives into zbus_macros.
- Port the in-tree callers to zbus::wire.
- Move zvariant into zbus as the wire module.
- Move zbus_names into zbus as the names module.
- Reach the bus name types through the re-export.
- Deduplicate the default-interface name checks.

### 📦 Dependencies
- Bump the MSRV to 1.89.
- Update tokio to v1.53.3 (#2028).
- Drop futures-lite from the library's dependencies.
- Drop the Tokio features nothing uses.
- Drop the async-recursion dependency.
- Move to zruntime's broadcast channel.
- Build on zruntime's Event instead of event-listener.
- Drop the async-lock feature and crate.
- Drop proc-macro-crate (#1365).

### 🗑️ Deprecated
- Add deprecated zvariant aliases for the wire module.

### 📝 Documentation
- Document the public items of fdo, proxy and the error types.
- Document the public items of connection and address.
- Document the public items of names, message and match_rule.
- Document the public items of the wire module.
- Say how the set_max_queued methods treat a smaller size.
- Say what block_on runs on with the tokio feature.
- List the object-manager feature in the README.
- Document the support of WASI. #1452
- Point the book at the runtime traits' docs.
- Move the example Socket implementation to the trait's docs.
- Document the runtime trait's connects and helper process.
- Document the fields of `Error::Connection`.
- Document the built-in runtime.
- Point synchronous programs at zbus::block_on.
- Document the runtime and socket changes of 6.0.
- Document the `proxy` and `service` features.
- Add usage example to ObjectManager docs.
- Update the book for zbus 6.0.
- Document the wire and names modules.
- Make two intra-doc links feature-independent.

### 🐛 Fixed
- Fail where WASI has no default bus address or machine ID.
- Make `PropertyStream` yield changes if service starts later.
- Convert `Message` to `Error::FDO` for matching method errors.
- End a connection whose socket reader task is gone.
- Accept a map in as_value::Deserialize.
- Carry any D-Bus error in `zbus::Error`.
- Let property handlers fail with any `DBusError`. #313
- Make `ObjectServer::at` hand back the interface on conflict. #235
- Fix a small build issue for unix targets.
- Reject non-basic dictionary keys. #1637
- Don't leak auto-created nodes when interface addition fails.
- Don't destroy objects still in use on interface removal.
- Prune empty ancestor nodes on interface removal. #1916
- Validate names in Variant and OwnedVariant conversions.
- Check the Optional null sentinel before converting.

### ⚙️ Other
- 🚨 Warn about undocumented public items.
- 📦️ Describe the wire format in the package metadata.
- ✏️ Fix the proxy name in the README example.
- 💣 Ask for no process ID on WASI.
- 🛂 Authenticate as the user `Builder::user_id` names on WASI.
- 🔌 Have no unix-domain connect on WASI.
- 🔌 Do a connection's socket I/O on WASI.
- 🧵 Run blocking work on the calling thread on WASI.
- ✏️ Fix a typo in the AuthMechanism docs.
- 🧑‍💻 Convert lifetime-free newtypes from Values of any lifetime.
- 💬 Reword the `Error::Connection` message.
- 🦺 Replace unsafe downcast API w/ std's.
- 🧵 Use a single-threaded Tokio runtime in block_on by default.
- 🚨 Collapse nested `if`s into let chains.
- 🚨 Use `MAX` rather than the deprecated `max_value()` in examples.
- 🚨 Box the recursive connect calls instead of using async-recursion.
- 💬 Don't name the Tokio runtime flavour in block_on's panic message.
- 🚨 Fix clippy warnings in tests.
- 🏷️ Use String as owned name NoneType.
- 🏷️ Implement Basic for scalar representations.
- 🚨 Fix clippy drain_collect lints.

### ⚡️ Performance
- Pipeline the whole client-side handshake.
- Collect an exited helper process without a blocking worker.
- Serialize the message header in one pass.
- Serialize message bodies in one pass.
- Box the address in Error::Connection.
- Sort interfaces by name in managed objects.
- Don't require an owned value for property setters.

### 🔥 Removed
- Drop the xdg-dbus-proxy workarounds. #781
- Drop pre-6.0 deprecated APIs. #1915
- Remove GVariant support, which lives on in the zgvariant crate.

### 🔒️ Security
- Make FilePath to std conversions sound & lossless. #1906

### ✅ Testing
- Test a flags type defined with bitflags.
- Test `PropertyStream` of a service that starts later.
- Let criterion choose the benchmarks' time and sample count.
- Time only the operation in the per-pair runtime benchmarks.
- Run the concurrent calls benchmark's ends on their own threads.
- Benchmark what a connection costs on its runtime.
- Don't assume little-endian host in dict_value test.
- Prove a one-thread runtime runs a connection with no zbus thread.
- Pass the unixexec test where systemd-stdio-bridge is absent.
- Test that a message rejects a maybe body signature.
- Cover Serde property conversion.
- Test message streams with each runtime.
- Test additive TCP builder signatures.
- Test additive Unix builder signatures.

## 5.19.0 - 2026-08-09

### Added
- ✨ Add Builder::async_io_unix_stream and async_io_tcp_stream.
- ✨ Make the tokio and async-io features additive.

### Changed
- ♻️ Remove unnecessary clones.

### Deprecated
- 🗑️ Deprecate unix_stream/tcp_stream when tokio is disabled.

### Documentation
- 📝 Document the tokio and async-io runtime selection.

### Fixed
- 🥅 throw Error::Connection on connection failure.
- 🥅 Add new error variant Error::Connection.

### Other
- ✏️ Fix a typo in the executor docs.

### Testing
- ✅ Test runtime selection with both backends enabled.
- ✅ add tests for Error::Connection.

## 5.18.0 - 2026-07-17

### Added
- ✨ Add Connection::closed() and is_closed() API.

### Documentation
- 📝 Document ObjectManager-ancestor deadlock in ObjectServer::at.

### Other
- 🚨 Replace manual match-and-return with the ? operator.

### Testing
- ✅ Test registering an interface from a &mut self callback.

## 5.17.0 - 2026-07-07

### Changed
- ♻️ Move pending method call to separate module.

### Other
- 🧐 Add concurrent method-call benchmark.

### Performance
- ⚡️ Route method replies directly by serial.

## 5.16.0 - 2026-05-27

### Changed
- 🔧 Restrict vsock features to Linux targets.

### Documentation
- 📝 Replace docs.rs all-features with explicit feature list.

### Fixed
- 🚑️ Fix sendmsg for iOS and other apple OS.

### Other
- 🔊 warn on GetAll error during property cache init. #1325

## 5.15.0 - 2026-04-26

### Added
- ✨ Introduce DispatchResult2 with fdo::Result for dispatch futures.
- ✨ Add Builder::build_message_stream.

### Changed
- ♻️ Port Interface and dispatch sites to DispatchResult2.

### Deprecated
- 🗑️ Deprecate DispatchResult in favour of DispatchResult2.

### Documentation
- 📝 Configure docs.rs to build for all supported targets.

### Testing
- ✅ Cover D-Bus error name preservation on property setters.
- ✅ Explicitly choose host endianess in a test.

## 5.14.0 - 2026-02-22

### Added
- ✨ Add helper for IBus connection creation. #964
- 🚸 Add Display trait to D-Bus name request reply types.

### Changed
- 🔧 Extend process module run() to all Unix platforms.

### Fixed
- 🐛 Do not use SendFlags::NOSIGNAL on Redox.

### Other
- 📦️ Add async-recursion for Unix targets.
- 🚨 silence unused import on windows.
- 🚨 silence unused warning on windows test.

## 5.13.2 - 2026-01-19

### Fixed
- 🐛 fix regression on windows build. #1686
- 🐛 Correct Peer interface to work on any arbitrary object path.

## 5.13.1 - 2026-01-11

### Fixed
- 🐛 Implement `get_machine_id()` for *BSD platforms.

## 5.13.0 - 2026-01-09

### Added
- ✨ Add crate attribute for custom crate paths.

### Changed
- 🎨 Format all files (rust 1.85).

### Fixed
- 🚑️ Send on unix sockets w/ `MSG_NOSIGNAL` flag enabled. #1657
- 🐛 Fix `get_machine_id` for macOS.

### Other
- 🧱 Fix all clippy warnings (rust 1.85).
- 🧑‍💻 Bump rust version to 1.85.
- 🔊 lower trace/instrument verbosity.

### Testing
- ✅ Add introspection test for out_args with single output.
- ✅ Remove unused imports from tests.
