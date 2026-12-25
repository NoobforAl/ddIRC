//! The Dart-facing client API.
//!
//! This is the entire surface Flutter can reach. It is deliberately small:
//! connect, subscribe, a handful of commands, disconnect. No socket, session
//! handle, or protocol internal is reachable from Dart.
//!
//! Connections are addressed by an opaque `id` rather than by passing a Rust
//! object across the boundary, which keeps ownership unambiguous — the Rust
//! side owns every connection, and Dart holds only a number.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use ddirc_core::api::events::IrcEvent as CoreEvent;
use ddirc_core::conn::actor::{self, ClientCommand, ConnectionHandle};
use flutter_rust_bridge::frb;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;

use crate::api::types::{
    Availability, CleanOutcome, ConnectionRoute, IrcEvent, ProbeReport, ReplyRef, ServerConfig,
    XmppConfig,
};
use crate::frb_generated::StreamSink;

/// The runtime the connection actors live on.
///
/// Owned here rather than by the core so the core stays usable from any host —
/// the CLI harness supplies its own runtime via `#[tokio::main]`.
#[allow(
    clippy::expect_used,
    reason = "without threads there is no app to carry on with, and a panic here reaches Dart as \
              an error it shows"
)]
pub(crate) fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("ddirc-net")
            .enable_all()
            .build()
            .expect("failed to start the ddIRC network runtime")
    })
}

struct Connection {
    handle: ConnectionHandle,
    /// Taken by the first `event_stream` subscriber.
    ///
    /// Events produced between `connect` and the subscription are buffered by
    /// the channel, so none are lost to the gap.
    events: Option<mpsc::Receiver<CoreEvent>>,
}

fn connections() -> &'static Mutex<HashMap<u64, Connection>> {
    static CONNECTIONS: OnceLock<Mutex<HashMap<u64, Connection>>> = OnceLock::new();
    CONNECTIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Run `f` against a live connection.
///
/// A poisoned lock is recovered from rather than propagated: a panic in one
/// connection must not make every other connection permanently unusable.
fn with_connection<T>(
    id: u64,
    f: impl FnOnce(&mut Connection) -> Result<T, String>,
) -> Result<T, String> {
    let mut guard = connections()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let connection = guard.get_mut(&id).ok_or("no such connection")?;
    f(connection)
}

/// An extra trust root for talking to the dev server, in debug builds only.
///
/// The dev server in `dev/` is real ergo with a real, self-signed certificate,
/// and nothing on the machine trusts it. Until now the only way to reach it
/// from the app was to launch the whole thing with `SSL_CERT_FILE` set, which
/// is awkward enough that it mostly did not happen.
///
/// This *adds* a root; it does not skip verification. That distinction is the
/// entire point. A bypass would mean the debug build no longer exercises the
/// code path the release build takes, so a certificate bug would survive every
/// day of local testing and surface only in production — and a bypass is one
/// stray `cfg` from being the thing that ships. Adding a root leaves the
/// handshake, the chain building and the hostname check all running exactly as
/// they do in release; the dev server is trusted because its certificate now
/// genuinely verifies, not because nothing was checked.
///
/// Three things must be true for it to apply: a debug build (this function
/// does not exist otherwise — it is `cfg`'d out, not merely unreachable),
/// `DDIRC_DEV_CA` set on purpose, and the file present. A path that is set but
/// missing is left in place so `validate` refuses it by name, because a typo
/// that silently reverted to the platform roots would look exactly like the
/// dev server being broken.
///
/// Android has no way to hand an app an environment variable, so a debug
/// build there also looks for `dev-ca.pem` in the app's own files directory —
/// put there on purpose, with `adb` and `run-as`, which only works on a
/// debuggable build in the first place. See `dev/README.md`.
#[cfg(debug_assertions)]
fn dev_root_cert() -> Option<String> {
    let path = std::env::var("DDIRC_DEV_CA")
        .ok()
        .filter(|p| !p.is_empty())
        .or_else(android_dev_ca)?;
    // On stderr rather than swallowed: weakened trust, however narrowly,
    // should never be something you have to go looking for.
    eprintln!("ddIRC [debug]: trusting extra root certificate from {path}");
    Some(path)
}

/// `files/dev-ca.pem` under this app's private data directory, when it is
/// there. The package name comes from the process's own command line, which
/// on Android is the package; nothing here is configurable from outside.
#[cfg(all(debug_assertions, target_os = "android"))]
fn android_dev_ca() -> Option<String> {
    let cmdline = std::fs::read("/proc/self/cmdline").ok()?;
    let package = cmdline.split(|b| *b == 0).next()?;
    let package = std::str::from_utf8(package).ok()?.split(':').next()?;
    let path = format!("/data/user/0/{package}/files/dev-ca.pem");
    std::path::Path::new(&path).is_file().then_some(path)
}

#[cfg(all(debug_assertions, not(target_os = "android")))]
fn android_dev_ca() -> Option<String> {
    None
}

/// Open a connection and return its id.
///
/// The configuration is validated up front, so a bad host, a plaintext port, or
/// half-supplied SASL credentials fail here with a clear message rather than as
/// an opaque error later.
/// Settle the trust anchors for a configuration on its way in from Dart.
///
/// Shared by [`connect`] and [`test_connection`] rather than written twice: a
/// test that trusted a different set of roots from the connection it is
/// standing in for would be answering a question nobody asked.
fn prepare(config: ServerConfig) -> ddirc_core::api::types::ServerConfig {
    #[allow(unused_mut, reason = "only a debug build changes it")]
    let mut config: ddirc_core::api::types::ServerConfig = config.into();
    #[cfg(debug_assertions)]
    {
        config.extra_root_cert = dev_root_cert();
    }
    // The local server, if this connection is to it. In release builds too,
    // unlike the dev-server anchor above — but it is the narrower grant of the
    // two: the path was written by this process, and it applies only to the
    // loopback port this process bound a moment ago. Checked second so it wins
    // over `DDIRC_DEV_CA`, which is about a different server entirely.
    if let Some(anchor) = crate::api::server::anchor_for(&config.host, config.port) {
        config.extra_root_cert = Some(anchor);
    }
    config
}

/// Connect, register, report what happened, and hang up.
///
/// For the "Test connection" button in the network editor: the same journey a
/// real connection makes — proxy, TLS, capability negotiation, SASL,
/// registration — run once so a wrong port or a refused password is reported
/// where it was typed, rather than as a session that quietly sits at
/// "Reconnecting".
///
/// Nothing is remembered: no connection id is created, no channel is joined,
/// and no NickServ password is sent. The `Err` side is already a sentence for
/// the user.
pub async fn test_connection(config: ServerConfig) -> Result<ProbeReport, String> {
    let config = prepare(config);
    // On the network runtime rather than the FFI worker thread, which is where
    // every other connection in this process lives.
    runtime()
        .spawn(async move { ddirc_core::conn::probe::probe(config).await })
        .await
        .map_err(|_| "the connection test could not be started".to_owned())?
        .map(ProbeReport::from)
}

pub fn connect(config: ServerConfig) -> Result<u64, String> {
    let config = prepare(config);
    config.validate().map_err(|e| e.to_string())?;

    // `actor::spawn` calls `tokio::spawn`, which needs a runtime in scope.
    let guard = runtime().enter();
    let (handle, events) = actor::spawn(config);
    drop(guard);

    Ok(register(handle, events))
}

/// Settle the trust anchors for an XMPP account on its way in from Dart.
///
/// Shared by [`connect_xmpp`] and [`test_connection_xmpp`], for the reason
/// [`prepare`] is shared on the IRC side.
fn prepare_xmpp(config: XmppConfig) -> ddirc_core::xmpp::config::XmppConfig {
    #[allow(unused_mut, reason = "only a debug build changes it")]
    let mut config: ddirc_core::xmpp::config::XmppConfig = config.into();
    // The same debug-only extra root as for IRC, for the same reason: a dev
    // server's certificate genuinely verifies rather than verification being
    // skipped. See `dev_root_cert`.
    #[cfg(debug_assertions)]
    {
        config.extra_root_cert = dev_root_cert();
    }
    config
}

/// Log in to an XMPP account, report, and hang up.
///
/// For the "Test connection" button in the account editor: the same journey a
/// real connection makes up to and including the login, so a wrong password or
/// an unreachable server is reported where it was typed. The session is never
/// opened - no resource is bound and no presence sent - so a test does not
/// announce the account to anyone. The `Err` side is already a sentence for
/// the user.
pub async fn test_connection_xmpp(config: XmppConfig) -> Result<ProbeReport, String> {
    let config = prepare_xmpp(config);
    runtime()
        .spawn(async move { ddirc_core::xmpp::probe::probe(config).await })
        .await
        .map_err(|_| "the connection test could not be started".to_owned())?
        .map(ProbeReport::from)
}

/// Open a connection to an XMPP account and return its id.
///
/// The id is the same kind of id [`connect`] returns, and everything below -
/// `event_stream`, `join`, `send_message`, `disconnect` - takes it the same
/// way, because the XMPP actor takes the same commands and reports the same
/// events. The caller chooses the protocol once, here.
///
/// Validated up front, so a bad address, the plaintext-start port 5222 or a
/// blank password fail here with a sentence rather than as an opaque error
/// later.
pub fn connect_xmpp(config: XmppConfig) -> Result<u64, String> {
    let config = prepare_xmpp(config);
    config.validate().map_err(|e| e.to_string())?;

    let guard = runtime().enter();
    let (handle, events) = ddirc_core::xmpp::actor::spawn(config);
    drop(guard);

    Ok(register(handle, events))
}

/// Remember a connection and give it an id.
fn register(handle: ConnectionHandle, events: mpsc::Receiver<CoreEvent>) -> u64 {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    connections()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            id,
            Connection {
                handle,
                events: Some(events),
            },
        );
    id
}

/// Subscribe to a connection's events. In Dart this returns a `Stream`.
///
/// Only one subscription per connection is possible; the UI should fan out from
/// the single stream rather than subscribing twice.
pub fn event_stream(id: u64, sink: StreamSink<IrcEvent>) -> Result<(), String> {
    let mut events = with_connection(id, |connection| {
        connection
            .events
            .take()
            .ok_or_else(|| "already subscribed".to_owned())
    })?;

    // The sink may be held indefinitely and written from a spawned task, which
    // is exactly the shape the actor produces.
    runtime().spawn(async move {
        while let Some(event) = events.recv().await {
            // A closed sink means Dart dropped the subscription; stop quietly.
            if sink.add(IrcEvent::from(event)).is_err() {
                break;
            }
        }
    });
    Ok(())
}

/// Queue a command for a connection.
///
/// Non-blocking: blocking here would tie up an FFI worker thread for as long as
/// the actor is busy. A full queue means the actor is badly backed up, which is
/// reported rather than hidden — the command genuinely did not happen.
fn send(id: u64, command: ClientCommand) -> Result<(), String> {
    with_connection(id, |connection| {
        connection
            .handle
            .try_send(command)
            .map_err(|e| e.to_string())
    })
}

pub fn join(id: u64, channel: String, key: Option<String>) -> Result<(), String> {
    send(
        id,
        ClientCommand::Join {
            channel,
            key: key.filter(|k| !k.is_empty()),
        },
    )
}

/// Ask the server what channels it has.
///
/// The answer arrives on the event stream as one or more
/// `IrcEvent::ChannelList`, the last of them marked done — not as a return
/// value, because on a large network it takes seconds and tens of thousands of
/// lines, and a call that blocked for that would be a call nobody could put
/// behind a button.
pub fn list_channels(id: u64) -> Result<(), String> {
    send(id, ClientCommand::ListChannels)
}

pub fn part(id: u64, channel: String, reason: Option<String>) -> Result<(), String> {
    send(id, ClientCommand::Part { channel, reason })
}

/// Remove someone from a channel. Whether we may is the server's decision.
pub fn kick(id: u64, channel: String, nick: String, reason: Option<String>) -> Result<(), String> {
    send(
        id,
        ClientCommand::Kick {
            channel,
            nick,
            reason,
        },
    )
}

pub fn send_message(id: u64, target: String, text: String) -> Result<(), String> {
    send(id, ClientCommand::SendMessage { target, text })
}

/// Send `text` as a reply to `reply`. See `ddirc_core::text::reply` for how
/// it reads on the wire, with a tag and without.
pub fn send_reply(id: u64, target: String, text: String, reply: ReplyRef) -> Result<(), String> {
    send(
        id,
        ClientCommand::SendReply {
            target,
            text,
            reply: reply.into(),
        },
    )
}

pub fn send_action(id: u64, target: String, text: String) -> Result<(), String> {
    send(id, ClientCommand::SendAction { target, text })
}

pub fn set_nick(id: u64, nick: String) -> Result<(), String> {
    send(id, ClientCommand::SetNick(nick))
}

/// Ask the server about one nick. The answer arrives on the event stream as
/// `IrcEvent::Whois`, once the server has finished sending it.
pub fn whois(id: u64, nick: String) -> Result<(), String> {
    send(id, ClientCommand::Whois { nick })
}

/// Set a channel topic. An empty string clears it.
pub fn set_topic(id: u64, channel: String, topic: String) -> Result<(), String> {
    send(id, ClientCommand::SetTopic { channel, topic })
}

/// Offer a file to someone, over DCC.
///
/// `path` is read by the core, so the bytes never cross this boundary: a file
/// is streamed from disk to the socket, and a large one costs no more memory
/// than a small one.
///
/// Fails immediately, as a `FileTransferEnded` event carrying a reason, if a
/// proxy is configured — a normal DCC offer names the address the proxy exists
/// to hide, and there is no safe way to make one from behind Tor. See
/// `dcc::transfer`.
pub fn send_file(id: u64, target: String, path: String) -> Result<(), String> {
    send(id, ClientCommand::SendFile { target, path })
}

/// Take up an offer, saving it into `directory`.
///
/// `transfer_id` is the id the offer arrived with. Deliberately not the offer
/// itself: the core answers offers it parsed, so nothing the sender wrote can
/// be handed back to it as an address to dial.
pub fn accept_file(id: u64, transfer_id: u64, directory: String) -> Result<(), String> {
    send(
        id,
        ClientCommand::AcceptFile {
            id: transfer_id,
            directory,
        },
    )
}

/// Stop a running transfer, or decline an offer that never started.
///
/// Declining is silent: nothing was ever sent to whoever offered, which is
/// what "reported, never answered" buys.
pub fn cancel_transfer(id: u64, transfer_id: u64) -> Result<(), String> {
    send(id, ClientCommand::CancelTransfer { id: transfer_id })
}

/// Ask to see when `jid` is online, and put them on the contact list. XMPP only.
pub fn add_contact(id: u64, jid: String, name: Option<String>) -> Result<(), String> {
    send(
        id,
        ClientCommand::AddContact {
            jid,
            name: name.filter(|n| !n.trim().is_empty()),
        },
    )
}

/// Take `jid` off the contact list. XMPP only.
pub fn remove_contact(id: u64, jid: String) -> Result<(), String> {
    send(id, ClientCommand::RemoveContact { jid })
}

/// Say yes or no to someone who asked to see when we are online. XMPP only.
///
/// The core answers only a request it reported: a yes to anyone else is
/// refused, so this cannot be used to tell a stranger we are here.
pub fn answer_subscription(id: u64, jid: String, accept: bool) -> Result<(), String> {
    send(id, ClientCommand::AnswerSubscription { jid, accept })
}

/// Say how we are: here, away, busy. XMPP only.
pub fn set_availability(
    id: u64,
    availability: Availability,
    status: Option<String>,
) -> Result<(), String> {
    send(
        id,
        ClientCommand::SetAvailability {
            availability: availability.into(),
            status: status.filter(|s| !s.trim().is_empty()),
        },
    )
}

/// Replace the text of a message we sent. XMPP only.
pub fn edit_message(id: u64, target: String, msgid: String, text: String) -> Result<(), String> {
    send(
        id,
        ClientCommand::EditMessage {
            target,
            msgid,
            text,
        },
    )
}

/// Take back a message we sent. XMPP only.
pub fn retract_message(id: u64, target: String, msgid: String) -> Result<(), String> {
    send(id, ClientCommand::RetractMessage { target, msgid })
}

/// Fetch chats from the server's archive since a time, in Unix milliseconds.
/// XMPP only; ignored when the connection already knows where to resume.
pub fn catch_up_chats(id: u64, since_ms: i64) -> Result<(), String> {
    send(id, ClientCommand::CatchUpChats { since_ms })
}

/// Stop waiting out the reconnect backoff and try again now.
///
/// Does nothing unless the connection is actually waiting, so it is safe to
/// call from a button the user may press at the moment the connection returns
/// on its own. The connection, its id and its scrollback all survive — this
/// wakes the existing actor rather than replacing it.
pub fn reconnect(id: u64) -> Result<(), String> {
    send(id, ClientCommand::Reconnect)
}

/// Change which way a connection leaves this machine, or hold it.
///
/// The connection is dropped and made again the new way, and its id and
/// scrollback survive. Ignored when it changes nothing, so it is safe to call
/// on every settings change.
pub fn set_route(id: u64, route: ConnectionRoute) -> Result<(), String> {
    send(id, ClientCommand::SetRoute(route.into()))
}

/// Disconnect and release the connection.
///
/// Idempotent: disconnecting an unknown or already-closed connection succeeds,
/// so the UI does not have to track whether teardown already happened.
pub fn disconnect(id: u64, reason: Option<String>) -> Result<(), String> {
    let connection = connections()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&id);

    let Some(connection) = connection else {
        return Ok(());
    };
    // Best effort: the connection is already removed from the registry, so even
    // if the actor is gone the caller is correctly left with nothing to close.
    let _ = connection
        .handle
        .try_send(ClientCommand::Disconnect { reason });
    Ok(())
}

/// Remove everything an image carries beyond the picture.
///
/// EXIF, XMP, IPTC, text chunks, comments, embedded thumbnails and timestamps,
/// from JPEG, PNG, GIF and WebP. The container is rewritten and the image data
/// copied across untouched, so the pixels are byte-identical — nothing is lost
/// to a re-compress.
///
/// Not a `Result`: a file that is not an image is not a failure, only a file
/// nothing was removed from, and the caller may still want to send it. See
/// [`CleanOutcome`].
///
/// Synchronous, and on a worker thread rather than the UI isolate, because it
/// walks the whole file. A large photograph is a few milliseconds; a 128 MB
/// file is not, and blocking the interface for it would be visible.
pub fn clean_media(bytes: Vec<u8>) -> CleanOutcome {
    ddirc_core::media::strip(&bytes).into()
}

/// The default port for IRC over TLS, so Dart does not hardcode it.
#[frb(sync)]
pub fn default_tls_port() -> u16 {
    ddirc_core::api::types::ServerConfig::DEFAULT_TLS_PORT
}

/// The port Tor's SOCKS listener uses, offered as the proxy form's default.
#[frb(sync)]
pub fn tor_socks_port() -> u16 {
    ddirc_core::api::types::ProxyConfig::TOR_SOCKS_PORT
}
