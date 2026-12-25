# `irc-proto` 1.1.0, changed where it ends a connection

The published crate, unmodified except for the edits listed here. The first is in
`src/line.rs`, which refuses a line longer than `MAX_LINE_BYTES`. Upstream has no limit, so a server could exhaust the
client's memory by never sending a newline. The `irc` crate builds this codec
inside its own connection type, so it cannot be wrapped from outside.

Four more change what the client does with a line, each for the same reason: the
`irc` crate acts on the result before anything of ours sees it.

- `src/line.rs`: bytes that are not UTF-8 are replaced. They were an error, and
  an error ends the connection.
- `src/irc.rs`: a line that is not a message is skipped, for the same reason.
- `src/irc.rs`: 432 and 433 are delivered as raw numerics. The `irc` crate answers
  them by itself, with an alternative nick or by disconnecting, even when they
  are about a `/nick` typed an hour after connecting.
- `src/command.rs`: a channel `MODE` with modes in it is delivered raw, because
  the table here of which modes take an argument loses some.

One further edit in the same file as the limit, and not a change of behaviour: `LineCodec::new`
reads its `label` argument only when the crate's `encoding` feature is on, and this
build has it off, so the parameter was reported unused on every build. It is now
taken with a `let _ = label;` behind the same `cfg`. The signature is untouched,
because the `irc` crate calls it.

Licensed under MPL-2.0 (see `LICENSE.md`), like the original at
<https://github.com/aatxe/irc>. The change is kept in this directory as source,
as the licence asks of a modified file.

Delete this directory and its line in `core/Cargo.toml`'s `[patch.crates-io]`
together when a release of the crate does all of this itself. Tests in
`ddirc-core/src/conn/actor.rs` fail if any of it goes away without a replacement:
`a_line_with_no_end_is_refused_rather_than_held`,
`a_message_in_another_encoding_does_not_end_the_connection`,
`a_line_that_is_not_a_message_is_passed_over` and
`a_refused_nick_is_left_for_us_to_deal_with`.
