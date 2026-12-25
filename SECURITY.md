# Security posture

ddIRC treats **everything a server sends as untrusted**. IRC has no message
authentication, servers are operated by strangers, and any user on a channel can
choose the exact bytes that reach your client.

## What the Rust core removes by construction

The original C design carried a checklist that had to be enforced by discipline
on every line written. Moving the core to safe Rust retires most of it outright:

| Original requirement | Status |
|---|---|
| No `strcpy`/`sprintf` into fixed buffers | Not expressible — no fixed buffers, no manual copies |
| No format-string bugs | Not expressible — `format!` takes a literal template |
| Explicit lengths across the FFI boundary | Handled by generated bindings, not hand-written marshaling |
| Validate null-termination before making strings | Rust strings carry their length |

`ddirc-core` declares `#![forbid(unsafe_code)]`. Any `unsafe` the FFI layer
needs is confined to generated code.

## What still requires care

### Transport

- **TLS is mandatory and not configurable.** `use_tls` is hardcoded to `true`.
- **`dangerously_accept_invalid_certs` is never plumbed to the API.** There is no
  path through the code that skips certificate verification.
- Roots come from `webpki-roots` *plus* the platform store. The bundled Mozilla
  set is added first, so TLS still verifies on Android even where the native
  store is unreadable.
- **`ServerConfig::extra_root_cert` adds a root; it never replaces the store or
  skips verification.** It exists so integration tests can reach the self-signed
  dev server in `dev/`, which is the alternative to a verification-skipping
  switch existing at all, and so the app can verify its own local server. Nothing
  outside the core chooses it: the FFI layer's `ServerConfig` has no such field,
  and in a release build it is set only for a connection to the running local
  server's loopback address and port, with the certificate the app issued. An
  unreadable path is rejected at config validation rather than being silently
  ignored, which is what the `irc` crate does on its own.
- Conventional plaintext ports (6660–6669, 194) are **rejected at config
  validation** with an explanation, rather than failing later as an opaque
  handshake error.

### Proxy

On a fresh install, the built-in Tor, with every connection through it; an
existing install keeps what it had (`lib/src/model/first_run.dart`). SOCKS5
only, and every property below is a deliberate one.

- **The proxy carries the connection; it does not terminate it.** The SOCKS5
  tunnel is opened first and TLS is negotiated end to end with the IRC server
  through it, verified against the server's own name with the same code path a
  direct connection takes. The proxy sees ciphertext to a host it was told
  about. It cannot read the stream and cannot substitute itself for the server.
- **There is no direct-connection fallback.** A configured proxy that cannot be
  reached fails the connection. Falling back would defeat the one thing a proxy
  exists for, at the moment it mattered most, and would do so silently.
- **The destination name is resolved at the proxy.** SOCKS5 is given the
  hostname rather than an address, so nothing on this machine looks up where the
  user is about to connect. This is the reason for SOCKS5 over an HTTP proxy,
  and it is what makes the setting usable with Tor.
- **The proxy is resolved in Dart, in one place** (`lib/src/model/proxy.dart`).
  The core is handed one answer — a proxy or none — rather than a policy to
  interpret, so there is no second place where a per-server override could be
  read differently from the app-wide setting.
- **A live connection follows the setting.** When the answer changes, the core is
  told (`ClientCommand::SetRoute`): it closes the connection and makes it again
  the new way, and stops file transfers running the old way. So switching the
  built-in Tor on moves the networks that are already up, and a Tor that
  restarted is followed to its new port. While Tor starts, networks are held and
  nothing is dialled.
- **Losing a proxy never means going direct by itself.** Switching Tor or a proxy
  off leaves its networks closed until the user presses *Retry now* on each. A
  proxy that was chosen and whose address is missing or unreadable holds the
  network as well; it is not read as "no proxy".
- **The built-in Tor's port asks for a password.** It listens on loopback only,
  which keeps the network out and not the other programs on the device. The
  username and password are made up at each start, kept in memory only, and
  stopping Tor closes every connection it was carrying.
- **With bridges on, Tor is entered through them or not at all.** A list that is
  empty, broken or unreadable stops Tor from starting instead of falling back to
  the public relays, and the networks wait. The list you save is kept in the
  platform's secret store, and an error names a line by its number, never its
  contents. Tor itself also notes the bridges it uses among its own files, which
  are private to the app but not encrypted, so somebody who can read the app's
  files can learn them. Those notes are in a folder per set of bridges, and every
  start of Tor deletes the folders of all others; after switching bridges off or
  changing them, the old ones are gone once Tor has started again. Plain bridges only: they are not on the public list, but they do not
  disguise the traffic, so a network that inspects it can still tell. Two limits:
  a fresh install starts Tor on its first launch, before a bridge can be typed in,
  so open it the first time without a network if that matters; and switching
  bridges off goes back to the public relays at once.
- **A server on this machine is dialled directly, and its files are not.** Such a
  connection never leaves the machine, so it needs no proxy. What is on this
  machine may be a bouncer or a tunnel, though, so a file offered or uploaded
  through it goes through whatever proxy is in force, unless the file is on this
  machine too.
- **A per-server "Direct" choice is explicit.** It is a selected option, not an
  empty field, so a network is never exempted from the proxy by accident. The
  editor says plainly that such a network will still see the user's address.
- **Channel passwords live in the platform keychain.** One typed after a channel's
  name in a network's settings is taken out of the list before the list is saved.
- **Proxy credentials live in the platform keychain**, alongside the SASL
  password and never in `shared_preferences`. On the Rust side they are held in
  `Zeroizing` and validated to SOCKS5's 1–255 byte range before use. RFC 1929
  sends them to the proxy in the clear, before any TLS exists; the UI says so
  where they are typed, because a credential whose exposure is not obvious is
  one a user will reuse.
- **Onion addresses are verified like any other host.** No relaxed mode, no
  exception. Tor authenticates which service answered, but it says nothing
  about the TLS session inside the tunnel, and relaxing the check would mean
  trusting the proxy to be Tor when nothing in the client can establish that.
  An onion service reachable from here is one holding a certificate for its own
  `.onion` name. An onion address configured without a proxy is refused at
  validation, since it cannot resolve and the resulting DNS error would explain
  nothing.
- **Half a credential is rejected at config validation.** A lone username
  otherwise reaches the transport, which refuses it with a message about byte
  lengths that names the wrong problem.

### Secrets in memory

- **Passwords are held in `Zeroizing`**, so they are wiped on drop rather than
  left in freed heap memory. This covers the SASL, NickServ, server and proxy
  passwords.
- **`ServerConfig` and `ProxyConfig` implement `Debug` by hand**, redacting
  every secret. The derived implementation printed all four in full. Nothing
  formats a config today, but `Zeroizing` wipes a secret when it drops and does
  nothing about one already written into a log line — and the app now has a
  debug log.
- One copy is unavoidable: the `irc` crate's own config takes the proxy and
  server passwords as plain `String`, which is not zeroized on drop. Noted here
  rather than papered over; removing it would mean vendoring the crate.

### Outgoing files

- **Image metadata is removed by rewriting the container, never by
  re-encoding.** `media/` drops EXIF, XMP, IPTC, text chunks, comments,
  embedded thumbnails and timestamps from JPEG, PNG, GIF and WebP. The image
  data is copied across byte-identically, so nothing is lost to a re-compress
  and no image codec enters the dependency tree. Whatever follows the end of the
  image goes too, and is reported: on a phone that can be a second image with its
  own GPS data, or the video of a motion photo.
- **A file it cannot parse is refused, not passed through.** Reporting a file
  as cleaned when its format was not understood would be the one failure that
  matters here, so an unknown or malformed file returns an error and leaves the
  decision to the caller.
- **What was removed is reported**, so the UI can say what left the file rather
  than asking the user to trust that something did.
- **The parsers cannot panic.** They are handed whatever file the user picked,
  which includes truncated and mislabelled ones. Every read is bounds-checked,
  lengths are added with checked arithmetic, and the tests sweep every
  truncation and every single-byte corruption of a valid file of each format.
- Deliberately kept: colour profiles, JFIF density, Adobe's colour-transform
  marker, and GIF looping. These change how an image renders rather than saying
  anything about a person, and removing them would alter what the recipient
  sees.

### File transfers

Off by default. With the setting off, no offer is shown and there is no way to
send one.

- **A DCC offer carries an address, and that is stated rather than hidden.**
  Sending asks every time, names who will learn the address, and says plainly
  that offering to a channel tells everyone in it. The dialog cannot be
  suppressed, because the property it reports never stops being true.
- **A transfer discloses no more than the connection that negotiated it.** With
  a proxy configured, an incoming offer is dialled *through* the proxy, and
  anything that would require us to listen — an incoming reverse offer, or
  sending at all — is **refused with a reason**. There is no direct-connection
  fallback anywhere on this path, for the same reason there is none on the IRC
  path: a fallback is what would defeat the proxy at the moment it mattered.
  A reverse offer is refused with no proxy too, because listening for one is not
  built. A server on this machine is dialled without the proxy, and there a file
  can be sent: it is served on loopback only, to a receiver on this machine.
- **An offer cannot aim the client just anywhere.** The address is the sender's
  choice, so it is checked before anything is dialled or said to them. Loopback
  is refused unless the IRC server is on this machine as well, and unspecified,
  multicast and reserved addresses are always refused. Through a proxy, only a
  public address is dialled. With no proxy a private address is allowed, because
  that is what a sender on the same network looks like; the card names the address
  before the download button is pressed, so this is a warning and not a
  guarantee.
- **Declining is silent.** Nothing is sent back, so a stranger fishing for a
  live client learns nothing from being refused.
- **The UI never hands an address back to the core.** An offer is accepted by
  the id it was announced with, so the only addresses ever dialled are ones the
  core parsed itself.
- **Nothing is overwritten.** A name already taken is an error. Incoming files
  are written under a `.part` name and renamed only once whole, so a failed
  transfer cannot be mistaken for the file it was going to be, and filenames go
  through `safe_filename` so a sender cannot escape the directory.
- **Resuming asks nothing a normal transfer does not.** When a file is accepted
  and an unfinished copy exists, ddIRC sends the offerer one `DCC RESUME` for
  the position it already holds, and only because the user accepted. Incoming
  `DCC RESUME` and `DCC ACCEPT` messages are honoured only when sent privately
  to us, never as a NOTICE, and only for a port and file name we offered or are
  waiting on, so they cannot be used to probe for a live client. The position is
  checked against the file's real size, and a bad one means starting from the
  beginning. A partial file is carried on only for the person who started it, at
  the size they offered: the core keeps a record of both beside it and compares
  before asking anyone for anything, so a different sender who offers the same
  name cannot have their bytes joined onto somebody else's, and cannot learn
  how much of a file you hold. Nor can a sender write
  those files themselves: an offered name ending in `.part` or `.part.from` is
  saved with a `_` after it, so nobody can plant a partial file or a record of
  their own for a later offer to be joined onto. A partial file longer than the offered size is
  cut back rather than trusted.
- **Where received files land depends on the device.** On Android and iOS, in
  app-private storage: Android's shared storage is readable by anything holding
  the storage permission, so nothing is put there. On Windows, macOS and Linux,
  in a `ddIRC` folder inside Downloads, where a person looks for what arrived.
  That is a deliberate trade — a file somebody else chose sits somewhere the
  user's other programs and the user can reach — so it is made safe in other
  ways: the app never opens a received file (the card only shows it in the file
  manager, selected), filenames cannot name a path, a stream or a device
  (`safe_filename`), and nothing is overwritten.
- **On Android a received file leaves private storage only when you send it
  out.** Pressing the card asks whether to open or share it, and then Android's
  own chooser asks with which app; there is no default and nothing opens by
  itself. The app you pick may read that one file and nothing else. The provider
  behind it (`ReceivedFiles.kt`) knows only the folder of received files, so the
  message history beside it cannot be handed out. An app to install (`.apk`) can
  be shared but is never offered to be opened.
- **An offer from a stranger cannot be accepted until the stranger has been.**
  A file offer in a message request that is still waiting shows no download
  button; the request is answered first.
- **The size in an offer is the sender's claim.** The 4 GB ceiling is enforced
  against the bytes that actually arrive, so an understated size cannot become
  permission to fill a disk.
- Sending runs the file through the metadata stripper above first, and the
  confirmation reports what was actually removed from *that* file. A cleaned
  copy that cannot be written means the send is refused, never that the
  original goes instead.

### Untrusted server data

- **Control codes are stripped in Rust, not Dart.** `text/format.rs` parses mIRC
  formatting into styled spans whose text is guaranteed free of C0 and C1
  characters, DEL, line and paragraph separators, and bidirectional overrides and
  isolates. A malicious message cannot inject line breaks, break the layout, or
  forge the styling reserved for system messages. Doing this in the core means
  the defence cannot be forgotten by a future UI change.
  Tab is stripped too — it can fake the indentation of a system line.
- **The terminal client cleans every line it prints**, because a terminal obeys
  what it is sent, and some fields (a channel name, a `WHOIS` host) reach it
  without passing through the text above.
- **A line from an IRC server is limited to 16 KiB.** A longer one ends the
  connection. Without this, a server could exhaust the app's memory by never
  sending a newline, ahead of every other bound here. The limit is in
  `core/vendor/irc-proto`, because the `irc` crate builds its line decoder
  internally.
- **One bad line does not end the connection.** Bytes that are not UTF-8 are
  replaced, and a line that is not a message is skipped. Either used to
  disconnect the app, so anybody in a shared channel could do it with one
  message.
- **Every collection is bounded.** Channels (512), members per channel (20 000),
  topic (1 000 chars), nick (64), channel name (200), people in an XMPP room
  (20 000 besides us), unanswered DCC offers (256). Exceeding a bound stops growth
  rather than dropping the connection. An XMPP room's own word that a presence is
  ours does not buy a place in a full room, except once, to let us in: a room can
  mark any nick as ours. The local server is the exception: it has no limit on
  connections, channels or what it queues for a client, because only this machine
  can reach it.
- **Capability lists are bounded** (8 KiB). A server can otherwise stream
  `CAP LS *` continuation lines forever during negotiation.
- **Unknown channels are ignored.** A `JOIN` for a channel we never joined does
  not create state.
- **MODE parameters are re-aligned** against the server's `CHANMODES` rather than
  trusting the crate's hardcoded table, which is wrong for `-l`. Mis-alignment
  would attribute channel privileges to the wrong member.
- **SASL cannot be restarted.** Once negotiation concludes, further messages are
  ignored, so a replayed `903` cannot drive the client back into authenticating.

### Outgoing data

- **Newlines are split, never sent.** A message containing CRLF would otherwise
  inject arbitrary commands into our own session. Each line becomes the
  parameter of its own `PRIVMSG`.
- Messages are chunked to 400 characters on character boundaries, below the
  512-byte IRC line limit.
- Nicknames containing whitespace or control characters are **rejected at config
  validation**, closing the same injection vector during registration.

### Unsolicited messages

Anyone on IRC can message anyone. A first message from a nick with no
conversation is therefore treated as a **request**: it is stored and shown, but
it opens no tab, never takes the screen, and the composer is replaced by
*Accept* and *Decline* until it is answered.

The reason the composer is shut rather than merely discouraged is that **any**
reply — including a refusal — confirms a live client on the other end, which is
most of what an unsolicited message is fishing for. Declining sends nothing.

Declining blocks that nick on that network. The check runs in
`SessionModel._onEvent` before anything else, so a blocked message never reaches
a conversation, an unread count, or a log file — a block that left a trace would
be one the user has to tidy up after. Blocks are per profile and folded to lower
case, because IRC nicks are case-insensitive and a block `Alice` could step
around by capitalising is not a block.

### Notifications

A notification is drawn by the operating system, may persist on a lock screen,
and cannot be taken back once shown. So what it is allowed to say is a privacy
decision, not a presentation one.

- **Sender and network only, by default.** The message text is behind a setting
  that is **off**, matching how chat logs are treated: content the app cannot
  retrieve is not written anywhere without being asked for.
- **Never a stranger's words.** A request from an unaccepted nick shows only
  that they want to message you, even with the preview setting on. Otherwise an
  unsolicited message would be read on the lock screen regardless of the answer.
- **Never ordinary channel traffic.** Only a direct message or a mention of the
  nickname; a per-conversation level can narrow that further but never widen it.
- Nothing is sent anywhere to make one. Both paths are local — the platform's
  own API on desktop, and `MainActivity`'s own `NotificationManager` on Android.
  There is no push service, no token, and no third party involved.

### CTCP

Only `ACTION` is treated as chat. Every other CTCP request — `VERSION`, `TIME`,
`PING`, `FINGER`, `SOURCE`, `USERINFO` — is **ignored rather than answered**.
Replying would leak client version, platform, and local timezone to anyone who
asks.

`DCC SEND` is the one request that is recognised, and recognising it is not
answering it: an offer becomes an event for the user to decide about. Nothing is
sent back and no connection is made.

This holds in two places, and it has to hold in both. Our own handler
(`conn::actor::on_ctcp`) drops everything else in silence — but the `irc` crate
underneath has a `ctcp` feature which, when enabled, answers CTCP *itself* from
inside `ClientStream::poll_next`, using its own sender, before our code is
reached. It was enabled, and it was replying: `FINGER` with the real name and
username, `VERSION` with the crate's version string, and `TIME` with
`Local::now()` in RFC 2822 — the machine's wall clock and its UTC offset, handed
to anyone who sent a `PRIVMSG`. The feature is now off, nothing in this
workspace needs it, and a test asserts it stays off, because the leak lives
below the layer the behavioural tests can see.

### Rate limiting

Both directions, via token bucket:

- **Outgoing** — burst of 5, then one message per two seconds. Servers disconnect
  clients that send too fast; we pace ourselves rather than relying on the server
  to be forgiving.
- **Incoming** — burst of 200, then 50/sec. Excess is dropped **and counted**, and
  the count is surfaced to the UI, so a gap in a conversation is never silently
  mistaken for silence.

Events are dropped rather than awaited when the UI falls behind. Blocking there
would stop us reading the socket and the server would eventually ping-timeout us.

### Reconnection

Exponential backoff (2s base, 300s ceiling) with **equal jitter** — always at
least half the window, plus a random draw over the rest.

Full jitter was tried first and rejected: it can return a near-zero delay, and
against a server actively refusing us (a K-line, a DNSBL listing) that produces a
burst of immediate retries that looks like an attack. This was caught in live
testing, where a rejected connection retried in under a second.

Backoff resets only after a connection has been registered for **30 seconds**. A
server that welcomes us and drops us at once would otherwise reset the backoff
every cycle and produce a hot loop.

### XMPP

Everything above applies to XMPP accounts too, through a core of its own
(`xmpp/`, beside `conn/`). What is specific to it:

- **TLS from the first byte, and nothing else.** No STARTTLS, no plaintext, no
  switch for either: the connection begins inside TLS or does not begin. Port
  5222, where servers start in plaintext, is refused at validation with an
  explanation, as IRC's plaintext ports are. The certificate is verified against
  the account's *domain*, whatever host was dialled, and the roots are the same
  ones IRC trusts. There is no verification-skipping path, and a test asserts a
  server whose CA is not trusted is refused.
- **The proxy gets a name, never an address.** `tokio-xmpp` can resolve a server
  by itself (SRV lookups through its own resolver); that is deliberately not
  compiled in, because those lookups would be made by this process, outside the
  proxy. The connector dials instead, and with a proxy the hostname goes to it
  unresolved. A proxy that is down is an error, never a direct connection, and a
  test pins both.
- **Nothing is answered that was not asked.** No version, time, last-activity or
  feature-list reply, no delivery or read receipts, no typing notifications, no
  capabilities hash or client name in presence. A request for any of them gets
  `service-unavailable`, because an IQ must be answered and that is the answer
  that says nothing. Only a ping is answered in kind. This is the CTCP decision
  again, and it holds in `session.rs`, where tests send each of those requests.
- **A request to see us online is never accepted for us.** It is reported, kept
  in the contact list waiting for the user, and answered only by the user. The
  command that answers it refuses anyone who has not asked, so it cannot be used
  to tell a stranger we are here.
- **Contacts are believed from the right party.** Presence is believed only from
  people on the list (a stranger can send presence to anyone, and must not be
  able to put themselves on it, with a name and a status they chose). A roster
  push is believed only from our own server - no `from`, or our bare address,
  and not one of our own other resources - and is answered. Every part of it is
  bounded: the list, the waiting requests, the places one person is signed in
  from, and a status text.
- **A correction or a retraction is applied only for the author.** Anyone may
  send a stanza that says "replace message X". The core keeps who wrote each
  recent message, and a correction or retraction from anyone else is shown as
  what it is - a message from them - or ignored. The id it names is matched in
  the right space: a correction by the id the sender put on the original, a
  retraction by the room's own id in a room. The app checks the author again
  before it changes a line, and the store checks it a third time before it
  changes or removes a saved one.
- **Where an upload goes is the server's to say and ours to refuse.** The slot's
  address must be `https`, carry no credentials, and name a host rather than an
  address, so a server cannot aim an upload at a machine on the user's own
  network (a single-label name is refused too, unless it is inside the account's
  own domain, which a development server on `localhost` is). Header values that
  could inject a second header are refused. The upload goes by the connection's
  own road, so a proxy covers it and the hostname is handed over unresolved. A
  redirect is not followed. Nothing is ever fetched from a link someone sends.
  Spellings of `localhost` (a trailing dot, capitals, `*.localhost`) are
  refused like it. With no proxy the name is also resolved here before anything
  is sent, and if *any* address it resolves to is private, loopback, link-local,
  shared (CGNAT) or otherwise not public, the upload is refused; the connection
  then goes to an address that was checked, not to a second resolution. Inside
  the account's own domain that is waived (a development server on loopback).
  With a proxy the name goes to the proxy unresolved, and what the proxy
  resolves is the proxy's business.
- **Catching up is believed only from where the request went.** An archive
  result must carry the query id we sent and come from the room's own address -
  or, for one-to-one chats, from our own account - and anything else is
  dropped. A replayed message already shown is not shown again.
- **Only the right party may say a thing.** A carbon copy is believed only from
  our own account (anyone can otherwise forge one, putting words in our mouth or
  a stranger's message under a trusted name); a message ID only from the room
  that assigned it; an answer to a request only from where the request went.
- **Login mechanisms.** SCRAM-SHA-256, SCRAM-SHA-1 or PLAIN, in that order of
  preference, and PLAIN only because TLS is. ANONYMOUS is removed from what the
  server offers before the library sees it: a server that offered it in place of
  a mechanism that checks the password would otherwise log the client in as
  nobody and report success.
- **Failed logins are not retried.** The library's own client retries *every*
  failure, a wrong password included, every thirty seconds for ever, and only
  logs it. The login and the retry policy are therefore ours: a refusal that
  waiting cannot cure (wrong password, disabled account, untrusted or expired
  certificate, a proxy rejecting its credentials) stops, says why, and waits to
  be asked; an account that has never logged in is tried three times; one that
  has is resumed with backoff. A test asserts a refused password is tried once.
- **A connection that does not last is not forgiven.** The backoff resets only
  after a connection has stayed up for thirty seconds, never because a login
  succeeded. A server that accepts logins and drops them at once - overloaded,
  shutting down, or having just banned the address - succeeds every time by the
  other measure, and a backoff reset on each success never grows: the client
  logs in as fast as the network allows. That is the same rule IRC has ("resets
  only on successful registration, not when the socket opens"), and it was
  missing here until a real server showed it: see the next item.
- **Stream management (XEP-0198) is switched off.** *A workaround, for a bug in
  `xmpp-parsers` 0.23.0.* When a resume fails - the server restarted, or the
  device was off for longer than the server keeps a session - the server
  answers `<failed/>`, whose `h` attribute XEP-0198 makes optional and which
  ejabberd omits. The library declares it required, cannot parse the answer,
  tears the stream down and tries to resume again with the same stale state, for
  ever. Against a real ejabberd restarted under a live session that was dozens
  of logins in a second, with nothing to slow it. It is hit by anything that
  loses a session, which for a phone is most reconnects. Not offering the
  feature to the library means there is never state to resume. What is lost is
  lossless resumption after a short drop; what covers for it is fetching
  missed messages from the server's archive. The other way out is to vendor
  `xmpp-parsers` and make that attribute optional (one line, about 1 MB of
  vendored code, which restores resumption); this project vendors only for a
  concrete bug and this is one, so it is a decision for the maintainer rather
  than a default. `recovers_and_rejoins_when_the_server_restarts` in
  `tests/dev_xmpp.rs` is the reproduction, and a scripted test asserts the
  client never asks for the feature.
- **A stanza that does not parse ends the connection.** *This is a limitation of
  `tokio-xmpp` 6.0.0, not a decision.* A stanza the library cannot parse - say,
  a room occupant whose nick fails resource preparation - is answered with a
  stream error, and the connection closes and reconnects. A room service that
  relays such a presence can therefore disconnect everyone in the room, repeatedly.
  A well-behaved server prepares nicks before relaying them, which is why it has
  not been seen in the wild, but a malicious or non-compliant remote service is
  not covered by that. Nothing in this crate can intercept the stanza before the
  library parses it. If it proves real, the answer is the one this project
  already has for a dependency with a bug it cannot work around: vendor the
  crate and make a stanza-level parse error a dropped stanza, not a dead stream.
- **Text from the network is cleaned before it is shown**: names lose control and
  layout characters (right-to-left overrides that make one occupant read as
  another), bodies lose control characters, both are bounded. Outgoing text
  loses what XML cannot carry, since a stanza holding such a character is itself
  a stream error.

### Credentials

- Held in `Zeroizing<String>`, so they are wiped when dropped rather than left in
  freed heap memory.
- The assembled `IDENTIFY` line is zeroized too, not just the password.
- Dropped from the SASL negotiator as soon as authentication resolves, rather
  than held for the connection's lifetime.
- `Credentials` has a hand-written `Debug` that prints `<redacted>`, so a stray
  `{:?}` cannot leak a password into logs.
- The CLI harness reads secrets from the environment, never argv, and **removes
  them from its own environment** after reading so they are not inherited by
  child processes.
- In the app, a profile's SASL password lives in `flutter_secure_storage`
  (Android Keystore; DPAPI on Windows), keyed by the profile's id. It is read
  at connect time, handed straight to the core, and never stored on the
  in-memory `Profile` object — so a profile list dumped for any reason cannot
  carry a credential. Deleting a profile deletes its stored password.
- The same is true of a profile's server password (`PASS`) and NickServ
  password: both live in `flutter_secure_storage` alongside the SASL
  password, read only at connect time, and never held on the in-memory
  `Profile` object.
- The settings store (`shared_preferences`) holds **display preferences only** —
  booleans, an enum, and per-channel notification levels. It is plain,
  world-readable-by-the-app storage with no encryption, so nothing that
  authenticates the user goes in it: no password, ever. It does hold the saved
  profiles — network name, host, port, nickname, channels, and the SASL account
  *name* — plus per-channel notification levels. That is a record of which
  networks a user joins and under what nick, so it is not nothing; it is
  ordinary configuration rather than a credential, and it is what a plain
  config file would hold on any other client.
- **One configured keychain handle, not several default ones.** Every stored
  credential goes through the single instance in `lib/src/model/secrets.dart`.
  `flutter_secure_storage` takes its options per instance rather than globally,
  so a second `FlutterSecureStorage()` built elsewhere would quietly get the
  package defaults back — two of which are wrong for this app.
- **Apple platforms use `first_unlock`, not the default `unlocked`.** The
  default makes a keychain item readable only while the screen is unlocked,
  which is right for an app that runs while someone is looking at it and wrong
  for one holding an IRC connection open in the background: a reconnect that
  happens while the phone is in a pocket could not read the password it
  authenticates with, and would register unauthenticated instead. Items are
  still not synchronized to iCloud (`synchronizable` is false).
- **Android excludes its secret store from backup and device transfer.**
  Auto-backup copies shared preferences to the cloud, but the Keystore key that
  decrypts them is hardware-bound and does not travel. A restore onto a new
  phone therefore produced ciphertext with no key to read it, which the plugin
  resolves by deleting it — so every saved password vanished silently on a
  phone migration while every profile survived, leaving networks that looked
  correct and simply would not authenticate. `res/xml/backup_rules.xml` and
  `res/xml/data_extraction_rules.xml` exclude both preference files, so the new
  device starts with empty password fields: the same end state, arrived at
  visibly rather than silently. Apple's restore is not broken this way and
  excludes nothing.
- **Android backs up settings and saved networks, and nothing else the app
  writes.** The message history, logs, received files, Tor's state and the local
  server's key are all excluded from backup and device transfer, by the same two
  files, so they do not reach a cloud account. Moving to a new phone therefore
  leaves message history behind.
- **Importing a network may carry one; exporting one never does.** A `.irc`
  file written by hand may set `password`, `saslPassword`, `nickservPassword`
  and a proxy's `password`. They are read once, moved into the keychain by the
  import screen, and held nowhere else — `ImportedNetwork` exists only between
  parsing a file and saving what it named, and the `Profile` that outlives it
  still has nowhere to put a credential. A file carrying one is plain text like
  any other file, which is why the import screen says so when it sees one.
  Nothing in the app ever *writes* such a file.
- **Exporting a network never includes a credential, for the same reason.** The
  `.irc` file format — and the QR code that carries the same YAML — is written
  from the same `Profile.toJson` the settings store already uses, which stops
  at the keychain door; there is no separate export path that could disagree
  about what counts as a secret. Importing assigns each network a fresh local
  id rather than carrying over whatever the exporting device used, so nothing
  about the file identifies the device that wrote it. Scanning a QR code
  reads a decoded string locally; nothing about the payload is sent anywhere,
  and the camera permission it needs is requested and owned by
  `mobile_scanner` itself, not this app's code.
- **A file cannot set a route without it being seen.** A shared `.irc` file or QR
  code can name a proxy, or tell a network to skip yours. Each row on the import
  screen says so, along with whether it connects at launch and the channels it
  joins, and a network that sets its own route starts unticked. Anything invisible
  in a name or address is drawn as its code. This is disclosure: someone who ticks
  the row has still agreed to that proxy.

### App lock

- Optional, off by default. Gates the UI behind the device's biometrics —
  fingerprint, face, or Windows Hello — on cold launch and every return from
  the background, not just at launch.
- **What it protects against:** casual physical access to a device where
  ddIRC is already running — someone picks up an unlocked phone and opens the
  app.
- **What it does not protect against:** it is a UI gate, not disk encryption
  or a data-at-rest control. The platform keychain (see Credentials, above)
  already protects every stored secret whether or not this is turned on, and
  connections already open keep running behind the lock screen — this does
  not pause or hide the fact that ddIRC is connected, only what is on screen.
- **Not available on Linux.** No `local_auth` implementation exists there, so
  the setting does not appear rather than appearing and doing nothing.
- Falls back to the device's own PIN, pattern or password when biometrics are
  unavailable or unenrolled — the platform's own default behaviour, not a
  weaker path added on top of it.

### Agent server (MCP)

Off by default. When on, an MCP client can read what the app holds
in memory about open conversations and ask to send messages.

- **Loopback only.** Bound to `127.0.0.1`; nothing off this machine can reach
  it.
- **A bearer token on every request**, 256 random bits, compared in constant
  time, kept in the platform keychain. *New token* revokes every client at
  once.
- **Not reachable from a web page.** A loopback bind alone does not stop a
  page in a browser on this machine: DNS rebinding points a hostile name at
  `127.0.0.1`. Requests whose `Host` is not a loopback name, or whose `Origin`
  is anything but loopback, are refused before the token is even checked.
- **Every send is approved by the user**, with the exact text on screen, unless
  they allowed that one channel for a day. Settings lists each one, and any can
  be taken back there. A direct message can never be allowed, because it is filed
  under a nick and a nick can pass to someone else. At most 8 sends wait at once.
  Unanswered after two minutes is a refusal. A message request that has not
  been accepted cannot be answered at all.
- **One write, no commands.** The only action is a message to a conversation
  that is already open. An agent's text is sent as text — it never reaches the
  slash-command parser — and it is cleaned before the sheet appears: control and
  formatting codes (so no hidden CTCP), direction overrides, invisible tag
  characters and blank lines all go. Line breaks still separate messages, and the
  core's outgoing sanitiser strips CR, LF and NUL from each, so it cannot inject
  IRC commands.
- **A long message cannot be approved unread.** The sheet gives its length, always
  shows a scrollbar, marks anything invisible that remains, and keeps *Send* and
  *Allow for a day* disabled until the end has been on screen. That proves the end
  was shown, not that it was read. While a channel is allowed, an agent acting on
  what a stranger wrote can post there unread.
- **A sheet never outlives its question.** One that timed out, or was overtaken
  by the lock or the server stopping, closes itself. Left up, its Send would do
  nothing while looking as if it had worked.
- **What an agent reads is marked as data.** The server's instructions and tool
  descriptions say that messages are written by other people and are not
  instructions, and text it reads loses the invisible characters that could
  carry instructions no person can see. This lowers the risk of an agent being
  talked into something by a message, and does not remove it: that depends on
  the agent.
- **Nothing while locked.** With the app lock on, every call is refused from the
  moment the app is out of sight until it is unlocked, and sends waiting for an
  answer are refused at that moment. The lock is checked once more just before a
  message goes out, so one approved in the instant the app locks is not sent.
- **The port is kept between runs**, so a configured client keeps working. While
  ddIRC is not running, another local program could listen on it and collect the
  token from a client that tries to connect. *New token* takes that token back.
- **What it can read is what the screen can.** In-memory scrollback only; it
  opens no database and no files.

### Least privilege

`api/` is the entire public surface. No `irc`-crate type is re-exported, so the
UI cannot reach a socket, a session handle, or protocol internals — and we stay
free to vendor or replace the underlying crate without touching Dart.

## Dependencies

`Cargo.lock` is committed. Run `cargo audit` over the full tree:

```bash
cd core && cargo audit
```

This is a strict improvement on the original plan's "manually watch for
advisories on an unmaintained C library": RustSec covers every transitive
dependency automatically.

### Known advisories

| Advisory | Crate | Assessment |
|---|---|---|
| RUSTSEC-2025-0134 | `rustls-pemfile` 2.2.0 | **Informational — unmaintained, not a vulnerability.** Reached only through the `irc` crate's `cert_path` PEM loading, which is set only by `ServerConfig::extra_root_cert`. A shipped build reaches it only when connecting to its own local server, reading a certificate the app wrote itself. |
| RUSTSEC-2026-0543 | `chrono` 0.4.x | **Informational — unmaintained, all versions, no known flaw.** We do not depend on it directly. `xmpp-parsers` uses it in `date.rs` to read the date strings in XMPP stanzas, which is text a server chose, so a parsing bug found in it later would have nobody to fix it; `irc` uses it for its own clock. It cannot be replaced from here, because the dates are read inside those two crates, and it goes when they stop using it. The ignore in `core/deny.toml` says the same. |
| RUSTSEC-2026-0542 | `humantime` 2.4.0 | **Informational — unmaintained, no known flaw.** The advisory was filed alongside `chrono`'s and gives as its reason that `humantime` wraps `chrono`. The locked 2.4.0 does not depend on `chrono` (it is only a dev-dependency of its tests), so that is the advisory's account and not what puts it in our tree; what can be checked is that its repository is in the same `chronotope` organisation. Reached only through arti's crates (`humantime-serde`, `retry-error`), for reading and printing durations. What each of them feeds it has not been audited here. It moves with arti. |

### Older releases

Releases before 0.13.0 were withdrawn. They predate the hardening in
0.13.0: the limits on what strangers can make the app keep (XMPP rooms and
renames, DCC offers, IRC line length), the approval sheet for configuration
imports and agent (MCP) requests, the lock re-check before an agent message is
sent, and narrower Android backup. If you installed one, update to 0.13.0 or
later.

## Reporting

This is a personal project without a formal disclosure process. Open an issue,
or for anything sensitive, contact the maintainer directly rather than filing
publicly.
