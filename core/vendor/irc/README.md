# `irc` 1.1.0, changed where it opens a connection

The published crate, unmodified except for the edits listed here. The connection
is opened inside the crate, so none of it can be done from outside.

- `src/client/dial.rs` is new, and `src/client/conn.rs` uses it when there is no
  proxy: a server's addresses are tried a quarter of a second apart, and the
  first to answer is kept. They were tried one after another, each for as long as
  the system waits, so a server whose IPv6 address goes nowhere was reached after
  20 seconds on Windows and, with our limit of 60 on the attempt, not at all on
  Android. `ddirc-core` uses the same function for XMPP.
- `src/client/conn.rs`: certificates are read with `rustls-pki-types`, which
  `rustls` brings along, and not with `rustls-pemfile`, which is unmaintained
  (RUSTSEC-2025-0134). `Cargo.toml` no longer names it.
- `Cargo.toml` has lost the examples and what only they and the tests needed, and
  silences warnings, as Cargo does by itself for a crate from the registry.

Licensed under MPL-2.0 (see `LICENSE.md`), like the original at
<https://github.com/aatxe/irc>. The change is kept in this directory as source,
as the licence asks of a modified file.

Delete this directory and its line in `core/Cargo.toml`'s `[patch.crates-io]`
together when a release of the crate does both, and give the XMPP side a dialler
of its own. The test in `ddirc-core/src/conn/actor.rs` is
`an_address_that_never_answers_does_not_hold_up_the_next`.
