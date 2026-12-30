# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## 6.2.1 - 2026-12-31

### 📦 Dependencies
- Require zbus 6.12.

### 🐛 Fixed
- Refuse signatures with GVariant's maybe type (`m`), even if the program also uses zgvariant.
  Previously, zbus_xml accepted the type in such a program.

## 6.2.0 - 2026-12-26

### ♻️ Changed
- Report what is wrong with malformed markup, such as "unterminated comment" or "malformed
  attribute", where the parser only said "malformed markup" before.

### 🐛 Fixed
- Accept a doctype with an unpaired quote or `[` in a comment or a processing instruction of its
  internal subset, such as `<!-- Don't -->`. Reject one where such a comment or processing
  instruction never ends, or that has a `[` elsewhere in the subset, outside of a literal.
- Reject markup declarations outside of a doctype, such as `<!ELEMENT node ANY>`, rather than skip
  them.
- Reject a form feed after an attribute, as it isn't whitespace in XML. One that follows the name of
  an element is now part of the name.
- Reject character references with an uppercase `X`, such as `&#X41;`, which XML doesn't have.

### ⚡️ Performance
- Parse introspection XML in about half the time.

## 6.1.0 - 2026-11-30

### 🔒️ Security
- Reject documents nested deeper than 128 elements, rather than 1024, as dropping or formatting
  the tree of such a document could overflow the stack. #2183

## 6.0.0 - 2026-10-16

The book's [Upgrading to zbus 6.0](https://z-galaxy.github.io/zbus/upgrading-to-6.html) chapter
is the complete list of this release's breaking changes; the Breaking group below holds only some
of them.

### ✨ Added
- Add accessor for all children.

### 💥 Breaking
- Return Iterators to access Interface elements.
- Borrow strings from the introspection document. #9
- Unify the error types.

### ♻️ Changed
- Change Interface to store a single list of child elements.
- Use root wire types in XML handling.
- Port the in-tree callers to zbus::wire.
- Move zvariant into zbus as the wire module.
- Move zbus_names into zbus as the names module.

### 📦 Dependencies
- Bump the MSRV to 1.89.
- Drop the serde dependency.

### 📝 Documentation
- Document the wire and names modules.

### 🔥 Removed
- Drop the serde leftovers of the quick-xml parser.
- Drop pre-6.0 deprecated APIs. #1915

### ✅ Testing
- Test that interface members keep document order.

## 5.2.1 - 2026-07-17

### Other
- Updated the following local packages: zvariant, zbus_names.

## 5.2.0 - 2026-07-07

### Added
- ✨ Support the Telepathy introspection extensions. #255
- ✨ Add a parser that builds the introspection tree.

### Changed
- ♻️ Port parsing and writing to the bespoke parser.

### Dependencies
- ➖ Drop the quick-xml dependency.

### Deprecated
- 🗑️ Deprecate the quick-xml error variants.

### Documentation
- 📝 Tidy the error module docs.

### Other
- 🧐 Add real-world introspection test data and benchmarks.

### Testing
- ✅ Test the parser.
- ✅ Add regression test for bare struct arg signatures.

## 5.1.1 - 2026-04-26

### Documentation
- 📝 Configure docs.rs to build for all supported targets.

### Other
- 🤖 Fix formatting of CHANGELOG files.
- 🤖 Use the default header in changelog.

## 5.1.0 - 2026-01-09

### Changed
- 🚚 Update name of Github space from dbus2 to z-galaxy.

### Dependencies
- ⬆️ Update quick-xml to 0.38.

### Fixed
- 🩹 Don't use workspace for local deps.
- 🐛 Raise XML parsing buffer size.

### Other
- 🧑‍💻 Use workspace dependencies.

### Removed
- ➖ Drop `static_assertions` dep.
