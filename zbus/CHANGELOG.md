# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 5.19.2 - 2026-12-29

### 📦 Dependencies
- Bump zvariant to 5.15.2, for the security fixes in it.

### 📝 Documentation
- Document that the server of a peer-to-peer connection waits for its client's handshake for as long
  as the client takes.

### 🐛 Fixed
- Return an error from Message::from_bytes if there are no bytes, or if they end before the body
  starts. Previously, such bytes caused a panic.
- Reject a message with an unknown header field whose variant holds more than one value. The D-Bus
  specification only allows one.
- Set the position of each message that comes in over a connection::socket::Channel, or that another
  crate's implementation of connection::socket::ReadHalf makes. Previously, such a message was at
  position 0, so a join of a method call with a stream of signals could yield their messages in the
  wrong order.
- Leave file descriptors that come in along with the handshake for the message that they belong to.
  Previously, a message without file descriptors was an error if some came in for a message after
  it.
- End a connection and its streams if the task that reads its socket panics or is dropped.
  Previously, pending method calls, message streams and Connection::closed then waited indefinitely.
- Once a connection has ended, fail Connection::call_method, and the calls of a proxy that expect a
  reply, before the call is sent. Previously, the peer could still get the call, although it failed
  for its caller.
- Close the socket if an invalid message ends the connection. Previously, the socket stayed open
  until the program closed or dropped the connection, and the peer could wait indefinitely.
  Connection::close now also succeeds on a socket that isn't connected any more.
- Close the standard input of the child process when a unixexec: connection is closed. Previously,
  the input stayed open until the program dropped the connection.

### 🔒️ Security
- Have a Connection ignore well-formed messages of unknown types (GHSA-v9rf-3vmw-55xv). The D-Bus
  specification requires that. Previously, such a message ended the connection. This mostly concerns
  peer-to-peer connections. A bus only passes such messages on to monitors. Message::from_bytes
  still returns an error for such a message.
- Ignore most invalid messages from a bus. If such a message is a reply, the method call that its
  reply serial refers to fails. Previously, an invalid message ended the connection to the bus,
  although another peer had made it. The documentation of Connection::is_closed lists those that
  still do.
- Ignore header fields with unknown codes even if their types go beyond a limit of the D-Bus
  specification. Previously, the whole message was invalid.
- End the connection on a message of another version of the D-Bus protocol. Previously, zbus read it
  like a message of version 1.
- On platforms other than Unix, treat the type of a file descriptor (h) as that of a u32 in the
  signature of a message body. The value is the index of the file descriptor, which zbus can't
  receive there. Previously, a message with this type in its signature ended the connection. A Value
  that holds a file descriptor still can't be deserialized there.
- Check the object path and the names in the header of a received message. Previously, an invalid
  one caused a panic, and the connection could hang.
- End the connection on a message that comes in along with the handshake, with some of its file
  descriptors but not all of them. Previously, such a message caused a panic, and the connection
  hung.
- Return an error for a message whose lengths a 32-bit platform can't add up. Previously, such a
  message caused a panic.
- Return an error for a line feed without a carriage return in the handshake. Previously, it caused
  a panic. #2211
- Ignore NameOwnerChanged signals with wrong arguments in the stream of
  Proxy::receive_owner_changed, and when a stream of the signals of a well-known name is created.
  Previously, such a signal from the peer of a peer-to-peer connection caused a panic.
- Fail a handshake on a line longer than 16 KiB, on file descriptors that come before its end, and
  after the server rejects the client 6 times. Previously, there were no such limits.
- Reject a client that authenticates with EXTERNAL and leaves out its user ID, if the socket has no
  credentials and connection::Builder::user_id isn't set. Previously, the server let the client in.
- Grow the buffer of a received message as its bytes come in. Previously, the buffer had the whole
  length that the header gives as soon as the header was in.
- End the connection if the file descriptors of a message come in parts. Previously, the connection
  kept them all until it had the whole message.
- Stop reading a message after the last argument that a match rule needs. Previously, each match
  rule with arguments had zbus deserialize the whole body. MatchRule::matches now also returns true
  for a message that is invalid after that argument.

## 5.19.1 - 2026-12-28

### 📦 Dependencies
- Bump zvariant to 5.15.

### 🐛 Fixed
- Don't leak auto-created nodes when interface addition fails.
- Don't destroy objects still in use on interface removal.
- Prune empty ancestor nodes on interface removal. #1916

### 🔒️ Security
- Ignore header fields with unknown codes, as the D-Bus specification requires, rather than reject
  the message and stop reading from the connection (RUSTSEC-2026-0724). On a bus that passes these
  fields on, such as dbus-broker or dbus-daemon before 1.13, any peer that may send messages to a
  program could cut it off this way. Code 0, which isn't a valid one, is still an error. #2264
- Ignore unknown message flags. Previously, a single unknown flag could make zbus stop reading from
  the connection. dbus-broker and dbus-daemon (including 1.13 and later) both forward these flags.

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
