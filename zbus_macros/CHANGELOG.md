# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 6.12.0 - 2026-12-31

### 📦 Dependencies
- Update zbus_utils to 6.3.0.

### 📝 Documentation
- Document that the `PropertiesChanged` signal only follows a property setter that succeeds, and not
  if the interface was unregistered or replaced meanwhile.

### 🐛 Fixed
- Convert a struct with braces but no fields, such as `struct Foo {}`, to a zero byte, and from any
  byte, in the code that the `Variant` and `OwnedVariant` derive macros generate. Previously, the
  conversion to a `Variant` panicked.
- Report an error for a tuple struct without fields, such as `struct Foo();`, in these macros.
  Previously, they panicked.
- Refuse GVariant's maybe type (`m`) in the `signature` macro, and in the `signature` attribute of
  the `Type`, `SerializeDict` and `DeserializeDict` derive macros, even if the program also uses the
  macros of zgvariant. Previously, these macros accepted the type in such a program.

## 6.11.1 - 2026-12-30

### 🐛 Fixed
- Leave it to zbus to send the error for invalid arguments of a method call, in the code that the
  `interface` macro generates. zbus 6.11.1 sends no such error if the call expects no reply. Earlier
  versions still do.

## 6.11.0 - 2026-12-29

### 📝 Documentation
- Document that `spawn = false` doesn't cover the standard interfaces, such as
  `org.freedesktop.DBus.Properties`. The new `ObjectServer::serve_calls_sequentially` of zbus covers
  all interfaces.

## 6.10.0 - 2026-12-29

### 📦 Dependencies
- Update zbus_utils to 6.2.1.

## 6.9.0 - 2026-12-26

No changes since 6.8.0: released alongside zbus 6.9.0, as the two are kept at the same version.

## 6.8.0 - 2026-12-19

### ✨ Added
- Add the `save` and `resume` attributes of the methods of `#[interface]`, which carry the state of
  an interface over a hand-over of its connection (the handover feature of zbus, on Linux).

## 6.7.0 - 2026-12-17

### 📝 Documentation
- Write the docs of the interface macro's proxy attributes as plain doc comments, so that they read
  the same in every build. #2116

## 6.6.0 - 2026-11-30

No changes since 6.5.0: released alongside zbus 6.6.0, as the two are kept at the same version.

## 6.5.0 - 2026-11-20

### ✨ Added
- Let a variant of a derived DBusError hold its description in a Box<str>, as well as a String.

### 🐛 Fixed
- Pass a D-Bus error of another domain on to a method's caller under its own name, not as
  org.freedesktop.zbus.Error.

## 6.4.0 - 2026-11-20

No changes since 6.3.0: released alongside zbus 6.4.0, as the two are kept at the same version.

## 6.3.0 - 2026-11-13

### ♻️ Changed
- Generate object and plain property getters in separate code paths.

### 🐛 Fixed
- Prefix the interface dispatch locals. #208
- Support raw identifiers as names of `object` properties.
- Report an invalid `object` proxy type as an error, not a panic.
- Give proxies from `object` methods the caller's destination.

## 6.2.1 - 2026-11-01

No changes since 6.2.0: released alongside zbus 6.2.1, as the two are kept at the same version.

## 6.2.0 - 2026-10-29

### 🐛 Fixed
- Accept setter args with lifetime parameters again.
- Accept references to unsized types as interface args again. #2076

## 6.1.0 - 2026-10-22

### 🐛 Fixed
- Reply InvalidArgs to arguments that don't deserialize.

## 6.0.0 - 2026-10-16

The book's [Upgrading to zbus 6.0](https://z-galaxy.github.io/zbus/upgrading-to-6.html) chapter
is the complete list of this release's breaking changes; the Breaking group below holds only some
of them.

### ✨ Added
- Defer message builder errors to build().
- Defer proxy builder errors to build().
- Use Serde and Type for interface properties.
- Use Serde and Type for proxy properties.
- Gate the D-Bus API behind the comms feature.

### 💥 Breaking
- Declare AsyncDrop without async-trait.
- Make MethodFlags a bitflags type.
- Make message::Flags a bitflags type.
- Make RequestNameFlags a bitflags type.
- Stop generating blocking proxies.
- Drop the properties cache from proxies without properties.
- Drop the format from the wire Context.
- Unify the error types.

### ♻️ Changed
- Rename DispatchResult2 to DispatchResult.
- Rename Value to Variant. #1947
- Generate a proxy method's flags as a list of constants.
- Name the proxy type override proxy_type_name.
- Write introspection doc comments through a helper.
- Create the reply builder once in the derived create_reply.
- Match the error name once in the derived From<zbus::Error>.
- Convert method handler errors in one place.
- Use root wire types in generated interfaces and proxies.
- Add `service` feature. #1135
- Add `proxy` feature.
- Rename zvariant_utils to zbus_utils.
- Tidy the imports the crate merge left behind.
- Move the zvariant derives into zbus_macros.
- Port the in-tree callers to zbus::wire.
- Move zvariant into zbus as the wire module.

### 📦 Dependencies
- Bump the MSRV to 1.89.
- Drop the async-io dev-dependency.
- Drop proc-macro-crate (#1365).

### 📝 Documentation
- Document the fields and getters of signal args structs.
- Don't mention GVariant in the dict derive docs.
- Use the zbus attribute spelling in the wire derive docs.
- Document the built-in runtime.
- Document the wire and names modules.
- Document the signals trait generated by `#[interface]`.
- Point GVariant users to the zgvariant crate.

### 🐛 Fixed
- Carry any D-Bus error in `zbus::Error`.
- Let property handlers fail with any `DBusError`. #313
- Honour the crate attribute in the remaining codegen.
- Honour the crate attribute in property setter codegen.
- Resolve the crate path in signature!.

### ⚙️ Other
- ✏️ Fix typos in the interface macro docs.
- 🚨 Collapse nested `if`s into let chains.
- 🚨 Use `MAX` rather than the deprecated `max_value()` in examples.

### ⚡️ Performance
- Don't require an owned value for property setters.

### 🔥 Removed
- Drop pre-6.0 deprecated APIs. #1915
- Remove GVariant support.

## 5.19.0 - 2026-08-09

### Dependencies
- ⬆️ Bump syn to 3.0.

## 5.16.0 - 2026-05-27

### Documentation
- 📝 Document the `Interface` impl methods generated by `#[interface]`. #1542

## 5.15.0 - 2026-04-26

### Changed
- ♻️ Port Interface and dispatch sites to DispatchResult2.

### Documentation
- 📝 Configure docs.rs to build for all supported targets.

### Fixed
- 🥅 Map Error::FDO to concrete variants in DBusError derive. #992

## 5.14.0 - 2026-02-22

- New release to go with zbus 5.14.0

## 5.13.1 - 2026-01-11

### Fixed
- 🐛 Allow `out_args` with multiple names for non-tuple types.

### Other
- 🤖 release-plz: Fix formatting of CHANGELOG files.
- 🤖 release-plz: Use the default header in changelog.

## 5.13.0 - 2026-01-09

### Added
- ✨ add special handling for ao DBus signatures. #332
- ✨ Add crate attribute for custom crate paths.

### Changed
- 🎨 Format all files (rust 1.85).
- ♻️ Replace panic with proper Error in introspect_add_output_args.
- ♻️ rename parameters / variables.

### Fixed
- 🐛 zbus_macros shouldn't set features on zbus.
- 🐛 Apply out_args to single outputs in introspection XML. #1599
- 🐛 ignore r# prefix in parameter names. #158
- 🐛 ignore r# prefix in method names. #214

### Other
- 🧱 Fix all clippy warnings (rust 1.85).
- 🧑‍💻 Bump rust version to 1.85.
