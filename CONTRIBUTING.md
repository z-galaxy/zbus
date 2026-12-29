# Contributing to zbus

We welcome contributions from everyone in the form of suggestions, bug reports, pull requests, and
feedback. This document gives some guidance if you are thinking of helping us.

Please reach out here in a Github issue, or in the
[#zbus:matrix.org](https://matrix.to/#/#zbus:matrix.org) Matrix room if we can do anything to help
you contribute.

## Submitting bug reports and feature requests

You can create issues [here](https://github.com/z-galaxy/zbus/issues/new). When
reporting a bug or asking for help, please include enough details so that the people helping you
can reproduce the behavior you are seeing. For some tips on how to approach this, read about how to
produce a [Minimal, Complete, and Verifiable Example](https://stackoverflow.com/help/mcve).

When making a feature request, please make it clear what problem you intend to solve with the
feature, any ideas for how the crate in question could support solving that problem, any possible
alternatives, and any disadvantages.

## Submitting Pull Requests

If you're an external contributor, you must wait for a maintainer to agree to your change in an
issue before you open a pull request for it, bug fixes included. If there's no issue for the change
yet, [create one](#submitting-bug-reports-and-feature-requests); otherwise, comment on the existing
one. This saves you from spending time on a change that we can't accept, for example because it goes
against a deliberate design decision. Trivial fixes, such as for a typo, a broken link or an obvious
one-line bug, are exempt. If in doubt, ask in an issue first. Don't disclose a suspected security
vulnerability in an issue or a pull request, though: report it privately, as
[SECURITY.md](SECURITY.md) describes.

Same rules apply here as for bug reports and feature requests. Plus:

* We prefer atomic commits. Please read
  [this excellent blog post](https://www.aleksandrhovhannisyan.com/blog/atomic-git-commits/) for
  more information, including the rationale. For larger changes addressing several packages
  consider splitting your pull request, using a single commit for each package changed.
* Please follow the [guidelines for commit messages](#commit-messages) below.
* When addressesing review comments, fix the existing commits in the PR (rather than adding
  additional commits) and force push (as in `git push -f`) to your branch. You may find
  [`git-absorb`](https://github.com/tummychow/git-absorb) and
  [`git-revise`](https://github.com/mystor/git-revise) extremely useful, especially if you're not
  very familiar with interactive rebasing and modifying commits in git.
* An AI agent reviews pull requests on behalf of the maintainers and identifies itself in each
  review and comment. Treat its feedback as you would any other reviewer's. If you disagree with
  a finding, please reply and explain why.

### Commit messages

A commit message gives the reviewers, and whoever reads the history later, the context that the
diff can't. It consists of a summary line, a body and, where the commit fixes an issue, a reference
to it, separated by blank lines. For example:

```text
💣 zb: Check the length of a buffer before reading from it

Return an error when the buffer is empty. Previously, trying to read
its first byte caused a panic.

Fixes #1234
```

The summary line:

* Starts with an emoji, followed by a space. You can either use the
  [`gimoji`](https://github.com/zeenix/gimoji) CLI tool (which can be installed as a commit hook) or
  pick one directly from [here](https://zeenix.github.io/gimoji/) (please remember to copy the emoji
  itself and not the `:emoji-code:` string, by just clicking on it).
  **NOTE:** This is a curated list of emojis that have specific meanings. Please use one of the
  methods recommended here to select/fetch the most appropriate one. 🙏 Where possible, please
  choose the most specific emoji over a generic one. For example, use 💣 rather than 🐛 for the
  fix of a crash.
* Then names the packages being changed, followed by a colon and a space. Use either the package
  name or an abbreviation (for example, `zb` for `zbus`, `zm` for `zbus_macros` etc). If a commit
  touches multiple packages, separate them with a comma: for a commit changing the packages `zbus`
  and `zbus_macros`, the prefix is `zb,zm: `. A commit that changes no package, such as one to CI or
  the book, can name what it changes instead (`CI`, `book`).
* Then summarizes the change. The summary is a single sentence in the imperative ("Add", not "Added"
  or "Adds"), starts with a capital letter and has no period at the end. It describes the change
  itself, not the issue that it addresses or its benefits, which go in the body. The changelog is
  written from the summaries of the commits, so make yours precise.
* Is at most 72 characters long, emoji and prefix included. CI rejects a longer one, and counts most
  emojis as two or three characters.

The body:

* Explains what the commit changes and why, in plain prose. There's no need to explain how: the diff
  shows that. Think of it as an email to the other developers, or to yourself months from now. A PR
  description summarizes the PR as a whole, while each commit message describes its own commit.
* Is wrapped at 72 characters. CI rejects lines longer than 74 characters. Lines containing
  HTTP or HTTPS URLs are exempt, as are Git trailers with an email address.
* Says why, when the commit reverts another: the message that `git revert` writes only says which
  commit it reverts.

If the commit fixes an issue, add a line such as `Fixes #1234` in its own paragraph after the body
and before any Git trailers. GitHub closes the issue when the commit reaches the default branch.
The changelog entry includes the issue number.

### Code layout

Within a module, order items top-down, [as rustls does](https://github.com/rustls/rustls/blob/main/CONTRIBUTING.md#top-down-ordering-within-modules):
items depend on items defined *below* them, not above. In practice: the
public API sits near the top of the file, private helpers below the code
that calls them, simple `const`s below their users, and `#[cfg(test)] mod
tests` at the very bottom.

### Legal Notice

When contributing to this project, you **implicitly** declare that:

* you have authored 100% of the content,
* you have the necessary rights to the content, and
* you agree to providing the content under the [project's license](LICENSE).

## Running the test suite

We encourage you to check that the test suite passes locally before submitting a pull request with
your changes. If anything does not pass, typically it will be easier to iterate and fix it locally
than waiting for the CI servers to run tests for you.

```sh
# Run the full test suite, including doc test and compile-tests
cargo test --all-features
```

Also please ensure that code is formatted correctly by running:

```sh
cargo +nightly fmt --all
```

and clippy doesn't see anything wrong with the code:

```sh
cargo clippy --all-targets -- -D warnings
```

Please note that there are times when clippy is wrong and you know what you are doing. In such
cases, it's acceptable to tell clippy to
[ignore the specific error or warning in the code](https://github.com/rust-lang/rust-clippy#allowingdenying-lints).

If you intend to contribute often or think that's very likely, we recommend you setup the git hook
scripts contained within this repository. You can enable them with:

```sh
cp .githooks/* .git/hooks/
```

## Conduct

In all zbus-related forums, we follow the
[Rust Code of Conduct](https://www.rust-lang.org/conduct.html). For escalation or moderation issues
please contact Zeeshan (zeenix@z-gala.xyz) instead of the Rust moderation team.

