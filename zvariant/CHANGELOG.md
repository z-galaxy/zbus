# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 5.15.3 - 2026-12-31

### 📦 Dependencies
- Bump zvariant_utils to 4.2.2.

### 🔒️ Security
- Return an error if a structure in the GVariant format has no room for its framing offsets.
  Previously, this could cause a panic.
- Return an error on 32-bit platforms if a framing offset in the GVariant format overflows when it's
  added to the start of a structure or of a dictionary entry. Previously, this could cause a panic.
- Limit a signature that has maybes to 64 nested containers in total. Previously, very many nested
  maybes in a signature overflowed the stack and aborted the process. The limit also holds for the
  signature of an empty maybe or array.
- Return an error if a Value in a format such as YAML or TOML has no value. Previously, this caused
  a panic. In JSON and other formats, it only did so if the Value was in a tagged or an untagged
  enum.
- Return an error for a null in CBOR, or a None or a Some in RON, as the value of a Value.
  Previously, this caused a panic. With the gvariant feature, these still give a Maybe if the
  signature is that of a maybe.

## 5.15.2 - 2026-12-29

### 📦 Dependencies
- Bump zvariant_utils to 4.2.1.

### 🐛 Fixed
- Check the object path in a deserialized Value. Previously, an invalid one was accepted.

### 🔒️ Security
- Share the signature of a deserialized Value among the containers in it. Previously, each container
  held a copy of its own signature. In a value of many small containers, the copies took more memory
  than the rest of the value.
- Allocate exactly enough room for the fields of a deserialized Structure. Previously, it had room
  for at least 4 fields.
- Return Error::IncorrectType if a Structure has fewer fields than the type that it's converted to:
  a tuple, or a type with the Value or OwnedValue derive macro. Previously, this caused a panic.
- Return an error for the length of a string or an array that a 32-bit platform can't add to its
  position. Previously, it caused a panic.
- Keep the bytes of a FilePath that isn't UTF-8 when it's converted on Unix. Previously, the
  conversion to a &Path panicked, and that to a PathBuf replaced the bytes.
- On platforms other than Unix, replace invalid UTF-8 when a FilePath is converted to an OsString.
  Previously, this was undefined behavior. The conversion to a &Path still panics on invalid UTF-8
  there.
- Deserialize a string that Value can't borrow, such as one with an escape sequence in JSON.
  Previously, it overflowed the stack.

## 5.15.1 - 2026-10-16

### 📝 Documentation
- Point at zbus 6, which this crate is merged into.

### ⚙️ Other
- 📦️ Mark the crate deprecated in its package metadata.
- 💬 Name the expected signature in as_value errors.

### ✅ Testing
- Don't assume little-endian host in dict_value test.

## 5.15.0 - 2026-08-18

### CI
- 💚 Work around nightly rustfmt macro mangling.

### Deprecated
- 🗑️ Deprecate GVariant support in zvariant.

### Documentation
- 📝 Point GVariant users to the zgvariant crate.

### Fixed
- 🐛 Support zvariant_utils/gvariant being enabled externally. #1910

### Removed
- 🔥 Remove the gvariant fuzz target.
- 🔥 Remove gvariant benches, ostree tests and test data.

## 5.14.0 - 2026-08-09

### Changed
- ♻️ Use zcheapstr for the Str type.
- ♻️ Remove unnecessary clones.

### Dependencies
- ➕ Add zcheapstr dependency. It's actually just a split.

### Fixed
- 🐛 insert tail padding to fixed-sized dictionary entry.
- 🐛 insert tail padding to fixed-sized struct.

### Testing
- ✅ Add test case for `a{uy}` encoding.
- ✅ Add test case for `(uy)` encoding.

## 5.13.1 - 2026-07-17

### Other
- 🚨 Use Option::filter instead of a manual match.

## 5.13.0 - 2026-07-07

### Dependencies
- ⬆️ Update libfuzzer-sys to v0.4.13 (#1815).

### Fixed
- 🐛 Don't double-wrap variant-typed fields in as_value. #1819

### Testing
- ✅ Cover nested a{sv}-in-a{sv} in nested_dict_value test.
- ✅ Add test case for `amb` encoding (GVariant only).

## 5.12.0 - 2026-05-27

### Dependencies
- ⬆️ Bump zvariant_utils requirement to 3.4.

### Documentation
- 📝 Document D-Bus FD encoding on `Fd`.
- 📝 Show catch-all enum variant in docs.

### Other
- 🦺 Add 2 debug asserts.

### Performance
- ⚡️ Use Fields::get(i) for O(1) field signature lookup.

## 5.11.0 - 2026-05-03

### Added
- ✨ Support nested dictionaries in *Dict derives. #312

### Fixed
- 🐛 Accept ObjectPath/Signature as map identifier keys.

## 5.10.1 - 2026-04-26

### Documentation
- 📝 Configure docs.rs to build for all supported targets.

## 5.10.0 - 2026-02-22

### Added
- ✨ Implement Basic for more types. #1681

### Changed
- 🚚 Rename an internal macro.

### Dependencies
- ⬆️ Update libfuzzer-sys to v0.4.12 (#1709).

### Fixed
- 🐛 Encode bool as single byte in GVariant.

### Testing
- ✅ Add test case for bool encoding.

## 5.9.2 - 2026-01-18

### Other
- ⏪️ Revert "🐛 zv: Don't impl Type for dicts with non-basic keys".

## 5.9.1 - 2026-01-10

### Other
- 🤖 release-plz: Fix formatting of CHANGELOG files.
- 🤖 release-plz: Use the default header in changelog.

## 5.9.0 - 2026-01-09

### Added
- ✨ Implement `TryFrom<&Value>` for tuples.
- ✨ Add signature! macro for compile-time validation. #984

### Changed
- 🎨 Format all files (rust 1.85).
- ♻️ Use signature! macro in tests.

### Dependencies
- ⬆️ Update endi to v1.1.1 (#1583).

### Fixed
- 🐛 Don't impl Type for dicts with non-basic keys. #1637

### Other
- 🧱 Fix all clippy warnings (rust 1.85).
- 🧑‍💻 Bump rust version to 1.85.
- 🚸 Implement `to_string_lossy` for `FilePath`.

### Testing
- ✅ Remove unused imports from tests.
