//! The connection actor.
//!
//! One tokio task owns the `irc::Client` outright. Commands arrive on a channel
//! and events leave on another, so nothing outside this task ever touches the
//! client. That sidesteps the thread-safety questions entirely: there is no
//! shared mutable connection state to synchronise.
//!
//! The task also owns registration, because the `irc` crate's `identify()`
//! sends `CAP END` before `NICK`/`USER` and so closes capability negotiation
//! before SASL could run. See [`crate::conn::sasl`].

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use irc::client::data::ProxyType;
use irc::client::prelude::Config as IrcConfig;
use irc::client::Client;
use irc::proto::message::Tag;
use irc::proto::{Command as Irc, Message, Response};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

use crate::api::events::IrcEvent;
use crate::api::types::{
    AuthOutcome, ChannelListing, ChatMessage, ConfigError, ConnectionStatus, MemberView, ReplyRef,
    Route, ServerConfig, Target, WhoisInfo,
};
use crate::conn::diagnose;
use crate::conn::ratelimit::{ReceiveLimiter, SendLimiter};
use crate::conn::reconnect::Backoff;
use crate::conn::sasl::{Credentials, NotAttempted, SaslNegotiator, SaslOutcome};
use crate::dcc::offer::{parse_accept, parse_resume};
use crate::dcc::transfer::{self, Progress, TransferError, TransferEvent};
use crate::dcc::{safe_filename, DccOffer};
use crate::state::{limits, truncate, Session};
use crate::text::{format, reply};

/// How many channels a `LIST` keeps, and they are the busiest ones.
///
/// A directory is for choosing from, and nobody chooses from fifty thousand.
/// The cap is also what makes the answer bounded in memory on a network whose
/// full list is measured in megabytes.
pub const MAX_LIST_KEPT: usize = 100;

/// How many `LIST` replies the core will read before deciding the answer is
/// unreasonable and reporting what it has.
///
/// Not a limit anyone should reach: it exists so that a server which answers
/// `LIST` with an endless stream cannot hold a connection reading it for ever.
const MAX_LIST_REPLIES: u32 = 60_000;

/// How often a `LIST` still in progress reports what it has so far.
///
/// Often enough that a browser fills in while the answer is still arriving,
/// rarely enough that the interim reports are not themselves the flood.
const LIST_PROGRESS_EVERY: u32 = 2_000;

/// How many events may queue up before we start dropping them. Generous enough
/// to absorb a netsplit burst; bounded so a stalled UI cannot exhaust memory.
const EVENT_QUEUE: usize = 1024;

/// Cap on a single outgoing message, below the 512-byte IRC line limit with
/// room for the command envelope the server adds.
const MAX_MESSAGE_BYTES: usize = 400;

/// The longest line a server passes on, line ending included.
const MAX_LINE: usize = 512;

/// What to allow for our own `user@host`, which the server puts in front of a
/// message before passing it on and which we are not always told: ten or so for
/// the user, 63 for the host, and the `!` and `@`.
const USER_AND_HOST: usize = 80;

/// How long a connection must stay up before it counts as having worked. The
/// XMPP side's rule and its reason: a server that welcomes a client and drops it
/// at once succeeds every time by any lesser measure, and a backoff forgiven on
/// each welcome never grows.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// How long a `LIST` may go without a line before it is taken to be over.
const LIST_SILENCE: Duration = Duration::from_secs(45);

/// The most channels remembered for coming back to.
const MAX_REMEMBERED_CHANNELS: usize = 500;

/// How long capability negotiation may take before it is abandoned.
///
/// Matched to the grace the local server gives a client to register
/// (`REGISTRATION_GRACE`), because it is the same question asked from the other
/// end of the socket. Generous by design: it exists to catch a server that has
/// stopped answering, not to hurry a slow one.
const CAP_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(30);

/// How many times to try a connection that has never once worked.
///
/// Automatic reconnection earns its place for a connection that *was* working:
/// a tunnel, a handoff between Wi-Fi and cellular, a server bouncing. Resuming
/// those without being asked is the whole point.
///
/// A connection that has never registered is a different thing. A wrong
/// address, a firewall, a proxy that cannot reach the host — retrying those
/// every five minutes for ever is not persistence, it is a loop nobody asked
/// for that goes on producing "reconnecting" while the reason it failed sits
/// unread. So the first connection gets a few attempts, which covers a laptop
/// whose network is not up yet at launch, and then stops and waits to be
/// asked.
///
/// Three, with the default backoff, is roughly fourteen seconds of trying.
const MAX_ATTEMPTS_BEFORE_FIRST_SUCCESS: u32 = 3;

/// Requests from the UI into the actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientCommand {
    Join {
        channel: String,
        key: Option<String>,
    },
    Part {
        channel: String,
        reason: Option<String>,
    },
    /// Remove someone from a channel. The server decides whether we may; a
    /// refusal comes back as an [`IrcEvent::Error`].
    Kick {
        channel: String,
        nick: String,
        reason: Option<String>,
    },
    SendMessage {
        target: String,
        text: String,
    },
    SendAction {
        target: String,
        text: String,
    },
    /// A message that answers another. Sent with the quoted prefix from
    /// [`crate::text::reply`] always, and with `+draft/reply` as well when the
    /// server takes client tags and the original had an id.
    SendReply {
        target: String,
        text: String,
        reply: ReplyRef,
    },
    SetNick(String),
    /// Set a channel topic, or clear it with an empty string.
    SetTopic {
        channel: String,
        topic: String,
    },
    /// Ask the server what channels it has.
    ///
    /// One request at a time: a second while one is in flight is ignored
    /// rather than queued, because the answer is the same answer and asking
    /// twice would double a burst that is already the largest thing this
    /// connection ever receives.
    ListChannels,

    /// Ask the server about one nick. The answer arrives as
    /// [`IrcEvent::Whois`].
    ///
    /// One at a time, like [`ListChannels`](Self::ListChannels): a second
    /// request replaces the first, since a profile sheet only ever shows one
    /// person and the earlier answer would arrive for a sheet already closed.
    Whois {
        nick: String,
    },

    /// Ask to see when someone is online, and put them on the contact list.
    /// XMPP only.
    AddContact {
        jid: String,
        name: Option<String>,
    },

    /// Take someone off the contact list, which also ends both directions of
    /// seeing each other. XMPP only.
    RemoveContact {
        jid: String,
    },

    /// Say yes or no to someone who asked to see when we are online. XMPP only.
    AnswerSubscription {
        jid: String,
        accept: bool,
    },

    /// Tell everyone who can see us how we are: here, away, busy. XMPP only.
    ///
    /// The status text is whatever the user typed and is sent as typed; it is
    /// the one thing the client says about the user on its own account that the
    /// user wrote.
    SetAvailability {
        availability: crate::api::types::Availability,
        status: Option<String>,
    },

    /// Fetch what was said to us in one-to-one chats since `since_ms` (Unix
    /// milliseconds), from the server's archive. XMPP only.
    ///
    /// For the first login of a run, when this connection has seen nothing to
    /// catch up from. Once it has, it asks for what came after the last thing it
    /// saw and this is ignored. Bounded like a room's catch-up.
    CatchUpChats {
        since_ms: i64,
    },

    /// Replace the text of a message we sent. XMPP only.
    EditMessage {
        target: String,
        msgid: String,
        text: String,
    },

    /// Take back a message we sent. XMPP only.
    RetractMessage {
        target: String,
        msgid: String,
    },

    /// Stop waiting out the backoff and attempt the next connection now.
    ///
    /// Only meaningful while reconnecting; ignored at any other time, which is
    /// what makes it safe to fire from a button the user may hit just as the
    /// connection comes back on its own.
    ///
    /// Deliberately *not* a reset of the backoff. The delay measures how
    /// unhealthy the server has been, and an impatient click does not make it
    /// healthier — skipping the remaining wait is what was asked for, and
    /// pretending the earlier failures never happened is not. When the attempt
    /// does succeed the backoff resets on registration anyway, so nothing is
    /// lost by keeping it.
    Reconnect,
    /// Leave this machine by another way from now on, or not at all.
    ///
    /// If that changes anything the connection is dropped and dialled again the
    /// new way, keeping its handle and so everything the UI holds for it. If it
    /// changes nothing it is ignored, so it is safe to send on every settings
    /// change. File transfers running the old way are stopped.
    SetRoute(Route),
    /// Disconnect and stop reconnecting.
    Disconnect {
        reason: Option<String>,
    },

    /// Offer a file to someone, over DCC.
    ///
    /// The path is read by the core, not the UI: a file streamed from disk is
    /// never held whole in memory and never crosses the FFI boundary.
    SendFile {
        target: String,
        path: String,
    },

    /// Take up an offer that arrived, saving it into `directory`.
    ///
    /// Refers to the offer by the id it was announced with rather than by its
    /// contents, so the UI never hands back an address a stranger chose — the
    /// core answers only offers it parsed itself.
    AcceptFile {
        id: u64,
        directory: String,
    },

    /// Stop a transfer, or decline an offer that has not started.
    CancelTransfer {
        id: u64,
    },
}

/// How long to keep a connection open after saying `QUIT`.
const QUIT_LINGER: Duration = Duration::from_millis(750);

/// How long the TCP connection, the proxy and the TLS handshake may take between
/// them. The XMPP side's bound, for its reason: a proxy that accepts and never
/// answers would otherwise hold the attempt open for ever. For the dead, not the
/// slow; Tor circuits take a while.
const DIAL_TIMEOUT: Duration = Duration::from_secs(60);

/// How long after that the server may take to welcome us. Longer than the wait
/// for capabilities, and long enough for a server that looks up our hostname
/// and ident before it says anything.
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(90);

/// Give a `QUIT` the chance to leave.
///
/// `Sender::send` only queues. It is the stream that writes the queue out, so
/// returning straight after it drops the connection with the line still
/// unwritten: the reason someone typed never arrives, and everyone else in the
/// room is told the connection dropped. A server closes the link itself once
/// it has read the `QUIT`, which ends this at once; the bound is for the one
/// that does not.
async fn linger<S: futures_util::Stream + Unpin>(stream: &mut S) {
    let _ = timeout(QUIT_LINGER, async {
        while stream.next().await.is_some() {}
    })
    .await;
}

/// Errors that end a connection attempt.
#[derive(Debug, thiserror::Error)]
pub enum ConnectionError {
    #[error("invalid configuration: {0}")]
    Config(#[from] ConfigError),
    #[error("connection failed: {0}")]
    Irc(#[from] irc::error::Error),
    #[error("the client was shut down")]
    Shutdown,
    #[error("the connection is busy; try again")]
    Busy,
}

/// Why the inner connection loop returned.
enum Disposition {
    /// The user asked to disconnect; do not reconnect.
    UserQuit,
    /// The connection dropped; reconnect after backoff.
    Lost(String),
    /// The server turned us away for a reason no amount of retrying will
    /// change — it wants SASL and we have none to offer, or we are banned.
    /// Stop and wait to be asked, however many times this has worked before:
    /// a network that has just said no to a connection does not warm to the
    /// same one arriving every few seconds, and some answer that with a ban.
    Refused(String),
    /// The way out changed. Dial again at once, or hold; nothing went wrong.
    Rerouted,
}

/// What a command that arrives while there is no connection asks for.
enum Offline {
    /// The user asked to disconnect, or the UI went away.
    Quit,
    /// Try again now.
    Retry,
    /// The way out changed.
    Rerouted,
    /// Dealt with, or nothing that can be done offline.
    Nothing,
}

/// A handle for driving a connection from outside the actor.
#[derive(Debug, Clone)]
pub struct ConnectionHandle {
    commands: mpsc::Sender<ClientCommand>,
}

impl ConnectionHandle {
    /// A handle over a command channel.
    ///
    /// For [`crate::xmpp::actor`], which takes the same commands and is driven
    /// through the same handle, so the layer above need not know which protocol
    /// it is talking to.
    pub(crate) fn new(commands: mpsc::Sender<ClientCommand>) -> Self {
        Self { commands }
    }

    /// Queue a command, waiting if the queue is momentarily full.
    ///
    /// Fails only once the actor has stopped.
    pub async fn send(&self, command: ClientCommand) -> Result<(), ConnectionError> {
        self.commands
            .send(command)
            .await
            .map_err(|_| ConnectionError::Shutdown)
    }

    /// Queue a command without waiting.
    ///
    /// For callers outside an async context — notably the FFI layer, where
    /// blocking would tie up a worker thread for as long as the actor is busy.
    /// A full queue is reported rather than hidden, since it means the actor is
    /// badly backed up and the command genuinely did not happen.
    pub fn try_send(&self, command: ClientCommand) -> Result<(), ConnectionError> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ConnectionError::Busy,
                mpsc::error::TrySendError::Closed(_) => ConnectionError::Shutdown,
            })
    }

    /// True once the actor has stopped and no further commands will be acted on.
    pub fn is_closed(&self) -> bool {
        self.commands.is_closed()
    }
}

/// Start a connection actor, returning a handle and the event stream.
///
/// The actor runs until the connection is explicitly closed or the event
/// receiver is dropped.
pub fn spawn(config: ServerConfig) -> (ConnectionHandle, mpsc::Receiver<IrcEvent>) {
    let (command_tx, command_rx) = mpsc::channel(64);
    let (event_tx, event_rx) = mpsc::channel(EVENT_QUEUE);

    tokio::spawn(async move {
        Actor::new(config, event_tx).run(command_rx).await;
    });

    (
        ConnectionHandle {
            commands: command_tx,
        },
        event_rx,
    )
}

struct Actor {
    config: ServerConfig,
    events: mpsc::Sender<IrcEvent>,
    session: Session,
    recv_limiter: ReceiveLimiter,
    /// Events dropped because the UI was not keeping up.
    dropped_events: u64,
    /// Whether this connection has ever completed registration.
    ///
    /// The difference between "reconnect me automatically" and "tell me it did
    /// not work". Set once and never cleared: a network that worked this
    /// morning is one worth resuming this afternoon, however long it has been
    /// down in between.
    ever_registered: bool,
    /// Why no connection may be made, while that is so. See [`Route::Hold`].
    held: Option<String>,
    /// The channels to be in, and the key each needs. Starts as the configured
    /// list and follows what actually happens, so that a reconnect returns to the
    /// channels joined by hand and not to the ones left.
    wanted: Vec<(String, Option<Zeroizing<String>>)>,
    /// Keys given with a `JOIN` that has not been answered.
    keys: HashMap<String, Zeroizing<String>>,
    /// How many of the alternative nicks this connection has been through.
    nicks_tried: usize,
    /// Whether the nick we asked for was taken and is still wanted. Often it is
    /// our own previous connection holding it, which the server has yet to
    /// notice is gone. Over once we have it, or once the user picks another.
    regain: bool,
    /// When this connection was welcomed.
    welcomed: Option<Instant>,
    /// Something about who is where was discarded because the UI was behind, so
    /// what it shows may be wrong until it is told again.
    rosters_stale: bool,
    /// Offers and transfers, by the id they were announced with.
    transfers: Transfers,
    /// The `LIST` currently being answered, if any.
    ///
    /// `Some` from the moment the request goes out until the server says it
    /// has finished, and it is what makes the reply burst distinguishable from
    /// a flood: nothing else on this connection is both enormous and asked
    /// for.
    listing: Option<Listing>,
    /// The `WHOIS` currently being answered, if any. Its numerics arrive
    /// separately and are gathered here until the server ends the list.
    whois: Option<WhoisInfo>,
    /// Whether this connection's server granted `message-tags`, and so will
    /// pass a `+draft/reply` tag along rather than reject the line. Per
    /// connection: decided afresh by every negotiation.
    client_tags: bool,
}

/// A `LIST` in progress: the best of what has arrived, and how much has.
struct Listing {
    /// Kept sorted-and-truncated lazily rather than on every reply — see
    /// [`Listing::push`].
    kept: Vec<ChannelListing>,
    /// Replies seen, including the ones thrown away. Drives both the progress
    /// reports and the hard stop.
    seen: u32,
    /// True once anything has been discarded, so the UI can say so.
    truncated: bool,
    /// [`Self::seen`] at the last progress report.
    reported_at: u32,
    /// When the last line of it arrived, or when it was asked for.
    heard_at: Instant,
}

impl Default for Listing {
    fn default() -> Self {
        Self {
            kept: Vec::new(),
            seen: 0,
            truncated: false,
            reported_at: 0,
            heard_at: Instant::now(),
        }
    }
}

impl Listing {
    /// Take one reply, keeping the busiest [`MAX_LIST_KEPT`] of everything
    /// seen so far.
    ///
    /// Sorted only when the buffer has grown to twice the cap rather than on
    /// every reply: the answer arrives at thousands of lines a second, and
    /// sorting a hundred entries per line would be the expensive part of
    /// reading it. Amortised, this is one comparison-sort per cap-worth of
    /// replies.
    fn push(&mut self, entry: ChannelListing) {
        self.seen = self.seen.saturating_add(1);
        self.heard_at = Instant::now();
        self.kept.push(entry);
        if self.kept.len() >= MAX_LIST_KEPT * 2 {
            self.compact();
        }
    }

    fn compact(&mut self) {
        // Descending by population, then by name so that two equally busy
        // channels do not swap places between one report and the next.
        self.kept
            .sort_by(|a, b| b.users.cmp(&a.users).then_with(|| a.name.cmp(&b.name)));
        if self.kept.len() > MAX_LIST_KEPT {
            self.kept.truncate(MAX_LIST_KEPT);
            self.truncated = true;
        }
    }

    /// What to send the UI now.
    fn snapshot(&mut self) -> Vec<ChannelListing> {
        self.compact();
        self.kept.clone()
    }
}

/// Offers waiting for an answer, and transfers already running.
///
/// Kept on the actor rather than inside the transfer module because the ids
/// are the vocabulary the UI speaks: an offer is announced with one, accepted
/// by one, and cancelled by one. The transfers themselves run as their own
/// tasks and are only reachable from here through their cancel channel.
#[derive(Default)]
struct Transfers {
    next_id: u64,
    // See `MAX_PENDING_OFFERS` for how long an unanswered offer is kept.
    /// Announced, not yet answered. Holds the offer so accepting never has to
    /// take one back from the UI.
    offers: HashMap<u64, PendingOffer>,
    /// Running, and how to stop each one.
    running: HashMap<u64, mpsc::Sender<()>>,
    /// Downloads that have asked the sender to carry on from a partial file and
    /// are waiting to hear whether it will. Keyed by who they asked and the
    /// port of the offer, because that pair is all a `DCC ACCEPT` names — and
    /// nothing is acted on that does not match one of these, so an `ACCEPT`
    /// nobody was waiting for is simply dropped.
    resumes: HashMap<(String, u16), AwaitedResume>,
    /// Files we are serving, by the port we listen on, so a `DCC RESUME` that
    /// names a port can be matched to the one transfer it could mean.
    serving: HashMap<u16, Serving>,
}

/// The most offers held waiting for an answer. Far more than anyone answers at a
/// time; pressing download on one older than this does nothing.
const MAX_PENDING_OFFERS: usize = 256;

/// A `DCC RESUME` we sent and are waiting to see answered.
struct AwaitedResume {
    /// The offered name, which the answer has to repeat.
    filename: String,
    /// Where the answer goes: the position the sender agreed to start from.
    reply: oneshot::Sender<u64>,
}

/// A file we offered and are listening to serve.
struct Serving {
    /// Who the offer was made to: a person, or a channel.
    target: String,
    /// The name we offered it under.
    filename: String,
    size: u64,
    /// Where the transfer should start, which a resume request moves. Shared
    /// with the serving task, which reads it when the receiver connects.
    offset: Arc<AtomicU64>,
}

struct PendingOffer {
    /// The conversation it belongs to: the channel, or the sender for a
    /// private offer.
    channel: String,
    /// Who made it. Not the same as [`channel`] in a channel, and needed to
    /// address a resume request to the right person.
    from: String,
    offer: DccOffer,
}

impl Transfers {
    fn next(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1);
        self.next_id
    }

    /// Forget files that are no longer being served.
    ///
    /// The serving task holds the other end of each offset, so when it finishes
    /// — delivered, cancelled, timed out — it drops its share and ours is the
    /// only one left. Looked for when needed rather than reported, because the
    /// task has no way to tell the actor it is done.
    fn forget_finished(&mut self) {
        self.serving
            .retain(|_, serving| Arc::strong_count(&serving.offset) > 1);
    }
}

/// Whether a conversation target is a channel rather than a person.
fn is_channel_target(target: &str) -> bool {
    target.starts_with(['#', '&', '+', '!'])
}

impl Actor {
    fn new(config: ServerConfig, events: mpsc::Sender<IrcEvent>) -> Self {
        let session = Session::new(config.nickname.clone());
        let wanted = config
            .channels
            .iter()
            .map(|channel| {
                let key = config.channel_keys.get(&channel.to_lowercase()).cloned();
                (channel.clone(), key)
            })
            .collect();
        Self {
            config,
            events,
            session,
            recv_limiter: ReceiveLimiter::new(Instant::now()),
            dropped_events: 0,
            ever_registered: false,
            held: None,
            wanted,
            keys: HashMap::new(),
            nicks_tried: 0,
            regain: false,
            welcomed: None,
            rosters_stale: false,
            transfers: Transfers::default(),
            listing: None,
            whois: None,
            client_tags: false,
        }
    }

    /// Emit an event, dropping it if the UI has fallen behind.
    ///
    /// Dropping rather than awaiting matters: blocking here would stop us
    /// reading the socket, and the server would eventually ping-timeout us.
    fn emit(&mut self, event: IrcEvent) {
        let state = !matches!(event, IrcEvent::Message(_));
        if self.events.try_send(event).is_err() {
            self.rosters_stale |= state;
            self.dropped_events = self.dropped_events.saturating_add(1);
        }
    }

    fn status(&mut self, status: ConnectionStatus, detail: Option<String>) {
        self.emit(IrcEvent::Status { status, detail });
    }

    /// Put a failed attempt into words, naming the server it was about.
    ///
    /// Never `error.to_string()`: for the commonest failures the `irc` crate's
    /// own message is "an io error occurred", which tells the user nothing and
    /// drops the cause on the floor. See [`diagnose`].
    fn describe(&self, error: &ConnectionError) -> String {
        match error {
            ConnectionError::Irc(irc) => diagnose::explain(irc, &self.config),
            other => diagnose::chain(other),
        }
    }

    /// Reconnect loop. Returns when the user disconnects or the config is
    /// invalid, which is not worth retrying.
    async fn run(&mut self, mut commands: mpsc::Receiver<ClientCommand>) {
        let mut backoff = Backoff::default();

        loop {
            if let Some(reason) = self.held.clone() {
                self.status(ConnectionStatus::Disconnected, Some(reason));
                if !self.wait_to_be_asked(&mut commands).await {
                    return;
                }
                backoff.reset();
                continue;
            }

            if let Err(error) = self.config.validate() {
                self.emit(IrcEvent::Error {
                    message: error.to_string(),
                    fatal: true,
                });
                self.status(ConnectionStatus::Disconnected, Some(error.to_string()));
                return;
            }

            self.status(ConnectionStatus::Connecting, None);

            let mut outgoing = VecDeque::new();
            let disposition = match self.connect_once(&mut commands, &mut outgoing).await {
                Ok(disposition) => disposition,
                Err(error) => Disposition::Lost(self.describe(&error)),
            };
            if !matches!(disposition, Disposition::UserQuit) {
                self.after_connection(&mut outgoing, &mut backoff);
            }

            let (reason, refused) = match disposition {
                Disposition::UserQuit => {
                    self.status(ConnectionStatus::Disconnected, None);
                    return;
                }
                Disposition::Lost(reason) => (reason, false),
                Disposition::Refused(reason) => (reason, true),
                Disposition::Rerouted => {
                    self.session = Session::new(self.config.nickname.clone());
                    // The delays measured the old way out.
                    backoff.reset();
                    continue;
                }
            };

            // The session is per-connection; membership does not survive a drop.
            self.session = Session::new(self.config.nickname.clone());

            // Stop, rather than retry, when the server has refused us outright,
            // or when nothing has ever worked here and the patience above is
            // spent. The actor deliberately stays alive: exiting would close
            // the command channel and take the UI's own "Try again" with it,
            // which is the one thing the user is being asked to do.
            let out_of_patience =
                !self.ever_registered && backoff.attempt() >= MAX_ATTEMPTS_BEFORE_FIRST_SUCCESS;
            if refused || out_of_patience {
                self.status(ConnectionStatus::Disconnected, Some(reason));
                if !self.wait_to_be_asked(&mut commands).await {
                    return;
                }
                // Asked for by hand, so the delays start over rather than
                // resuming at the five minutes the last attempt had reached.
                backoff.reset();
                continue;
            }

            let delay = backoff.next_delay();
            self.status(
                ConnectionStatus::Reconnecting {
                    // Rounded up: truncating showed "reconnecting in 0s" for
                    // any sub-second wait, which reads as a broken countdown.
                    retry_in_secs: delay.as_secs() + u64::from(delay.subsec_nanos() > 0),
                    attempt: backoff.attempt(),
                },
                Some(reason),
            );

            // Stay responsive while waiting out the backoff. Exactly three
            // things end the wait early: giving up, being told to hurry, and
            // being given another way out.
            //
            // The loop matters. Without it any other command — a message typed
            // while offline — fell out of the `select!` and dropped straight
            // into the next connection attempt, skipping the rest of the delay
            // that the backoff exists to impose.
            let wake = sleep(delay);
            tokio::pin!(wake);
            loop {
                tokio::select! {
                    () = &mut wake => break,
                    command = commands.recv() => match self.offline(command) {
                        Offline::Quit => {
                            self.status(ConnectionStatus::Disconnected, None);
                            return;
                        }
                        Offline::Retry => break,
                        Offline::Rerouted => {
                            backoff.reset();
                            break;
                        }
                        Offline::Nothing => {}
                    }
                }
            }
        }
    }

    /// Stopped: do nothing until a command says to try again. False when the
    /// user is done with this connection.
    async fn wait_to_be_asked(&mut self, commands: &mut mpsc::Receiver<ClientCommand>) -> bool {
        loop {
            match self.offline(commands.recv().await) {
                Offline::Quit => {
                    self.status(ConnectionStatus::Disconnected, None);
                    return false;
                }
                // Also when held: `run` says again why nothing happens. Also
                // after a refusal: from another address the answer may differ.
                Offline::Retry | Offline::Rerouted => return true,
                Offline::Nothing => {}
            }
        }
    }

    /// Handle a command that arrived while there is no connection to use.
    ///
    /// What cannot be done is said, not swallowed. Dropping it in silence is how
    /// a message typed while reconnecting vanished: the composer had been
    /// cleared, and nothing anywhere said it had not been sent.
    fn offline(&mut self, command: Option<ClientCommand>) -> Offline {
        match command {
            None | Some(ClientCommand::Disconnect { .. }) => Offline::Quit,
            Some(ClientCommand::Reconnect) => Offline::Retry,
            Some(ClientCommand::SetRoute(route)) => {
                if self.set_route(route) {
                    Offline::Rerouted
                } else {
                    Offline::Nothing
                }
            }
            // A transfer has a connection of its own and may still be running.
            Some(ClientCommand::CancelTransfer { id }) => {
                self.cancel_transfer(id);
                Offline::Nothing
            }
            // Sent by the app and not by a person, and sent again once online.
            Some(ClientCommand::SetAvailability { .. } | ClientCommand::CatchUpChats { .. }) => {
                Offline::Nothing
            }
            Some(_) => {
                self.emit(IrcEvent::Error {
                    message: "Not connected, so that was not sent.".to_owned(),
                    fatal: false,
                });
                Offline::Nothing
            }
        }
    }

    /// Take on another way out. True if it differs from the one in use.
    fn set_route(&mut self, route: Route) -> bool {
        match route {
            Route::Hold { reason } => {
                if self.held.as_ref() == Some(&reason) {
                    return false;
                }
                self.held = Some(reason);
            }
            Route::Open { proxy, file_proxy } => {
                if self.held.is_none()
                    && self.config.proxy == proxy
                    && self.config.file_proxy == file_proxy
                {
                    return false;
                }
                self.config.proxy = proxy;
                self.config.file_proxy = file_proxy;
                // Held rather than ended when this network cannot go that way
                // (an onion address with no proxy): the next route may do.
                self.held = self.config.validate().err().map(|e| e.to_string());
            }
        }
        // Each runs on a connection of its own, made the old way.
        for (_, cancel) in self.transfers.running.drain() {
            let _ = cancel.try_send(());
        }
        true
    }

    /// Open the connection, listening for commands while it takes its time.
    ///
    /// The dial has no deadline of its own and used to be awaited alone, so a
    /// proxy that accepted and said nothing left the network at "Connecting" for
    /// ever, and a disconnect was only read once the dial had succeeded - by
    /// which time the server had been sent a nick and a password.
    async fn dial(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
    ) -> Result<Result<Client, Disposition>, ConnectionError> {
        let config = irc_config(&self.config);
        let mut dialling = Box::pin(Client::from_config(config));
        let deadline = sleep(DIAL_TIMEOUT);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                client = &mut dialling => return Ok(Ok(client?)),
                () = &mut deadline => {
                    return Ok(Err(Disposition::Lost(format!(
                        "{} did not answer within {} seconds.",
                        self.config.host,
                        DIAL_TIMEOUT.as_secs()
                    ))));
                }
                command = commands.recv() => match self.offline(command) {
                    Offline::Quit => return Ok(Err(Disposition::UserQuit)),
                    Offline::Rerouted => return Ok(Err(Disposition::Rerouted)),
                    // Already trying.
                    Offline::Retry | Offline::Nothing => {}
                },
            }
        }
    }

    /// One connection attempt, from TCP to disconnect.
    async fn connect_once(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
        outgoing: &mut VecDeque<Message>,
    ) -> Result<Disposition, ConnectionError> {
        let mut client = match self.dial(commands).await? {
            Ok(client) => client,
            Err(disposition) => return Ok(disposition),
        };
        let mut stream = client.stream()?;
        let sender = client.sender();

        self.status(ConnectionStatus::Registering, None);

        let mut sasl = SaslNegotiator::new(self.sasl_credentials());
        self.client_tags = false;
        let mut auth = AuthOutcome::Anonymous;
        let mut registered = false;
        // The server's parting words, when it has any. An `ERROR` line is
        // followed by the socket closing, and the close on its own says only
        // "connection closed by server" — which is what hackint's refusal to
        // take an unauthenticated connection looked like until this was kept.
        let mut farewell: Option<String> = None;

        // The registration burst is not rate limited: servers expect it
        // immediately, and throttling it looks like a stalled client.
        sender.send(sasl.start())?;
        if let Some(password) = &self.config.server_password {
            sender.send(Irc::PASS(password.as_str().to_owned()))?;
        }
        sender.send(Irc::NICK(self.config.nickname.clone()))?;
        sender.send(Irc::USER(
            self.config.username().to_owned(),
            "0".to_owned(),
            self.config.realname().to_owned(),
        ))?;

        let mut send_limiter = SendLimiter::new(Instant::now());

        // Capability negotiation is the one exchange here where the server sets
        // the pace and nothing bounds it: `CAP LS 302` goes out unconditionally
        // and a server that simply never answers it holds the connection at
        // "Registering" for as long as it cares to. This is that bound, and it
        // is the same 30 seconds the local server grants a client of its own.
        let negotiation_deadline = sleep(CAP_NEGOTIATION_TIMEOUT);
        tokio::pin!(negotiation_deadline);
        let registration_deadline = sleep(REGISTRATION_TIMEOUT);
        tokio::pin!(registration_deadline);

        loop {
            // Arm a timer only when something is waiting to go out, so a quiet
            // client never wakes up needlessly.
            let flush_in = (!outgoing.is_empty()).then(|| send_limiter.wait_time(Instant::now()));

            tokio::select! {
                biased;

                // Out of patience with negotiation. Close it and let
                // registration finish unauthenticated: the connection is not at
                // fault, the capability exchange is, and dropping the one over
                // the other would cost the user a working connection they could
                // have had. Disabled once negotiation ends, by whichever route,
                // so this fires at most once.
                () = &mut negotiation_deadline, if !sasl.is_finished() => {
                    let step = sasl.abandon();
                    for command in step.send {
                        sender.send(command)?;
                    }
                    if let Some(outcome) = step.outcome {
                        auth = self.auth_outcome(outcome);
                    }
                    self.client_tags = sasl.granted("message-tags");
                }

                // A server that was asked for its channels and went quiet. The
                // browser would otherwise wait for the rest for ever, and every
                // later request would be ignored as already running.
                () = async {
                    match self.listing.as_ref().map(|l| l.heard_at) {
                        Some(at) => tokio::time::sleep_until((at + LIST_SILENCE).into()).await,
                        None => std::future::pending().await,
                    }
                } => self.finish_listing(),

                // A server that took the connection and never welcomed us.
                // Nothing else notices: it may be answering our pings.
                () = &mut registration_deadline, if !registered => {
                    return Ok(Disposition::Lost(format!(
                        "{} took the connection and did not complete it within \
                         {} seconds.",
                        self.config.host,
                        REGISTRATION_TIMEOUT.as_secs()
                    )));
                }

                // Flush one queued command when the rate limiter allows.
                () = async {
                    match flush_in {
                        Some(delay) => sleep(delay).await,
                        // Never completes; keeps this branch inert.
                        None => std::future::pending().await,
                    }
                } => {
                    if send_limiter.acquire(Instant::now()).is_zero() {
                        if let Some(command) = outgoing.pop_front() {
                            sender.send(command)?;
                        }
                    }
                }

                command = commands.recv() => {
                    let Some(command) = command else {
                        // The handle was dropped; shut down cleanly.
                        let _ = sender.send(Irc::QUIT(None));
                        linger(&mut stream).await;
                        return Ok(Disposition::UserQuit);
                    };
                    if let ClientCommand::Disconnect { reason } = command {
                        let _ = sender.send(Irc::QUIT(Some(
                            reason.unwrap_or_else(|| "ddIRC".to_owned()),
                        )));
                        linger(&mut stream).await;
                        return Ok(Disposition::UserQuit);
                    }
                    if let ClientCommand::SetRoute(route) = command {
                        if self.set_route(route) {
                            let _ = sender.send(Irc::QUIT(Some("ddIRC".to_owned())));
                            linger(&mut stream).await;
                            return Ok(Disposition::Rerouted);
                        }
                        continue;
                    }
                    // The file commands are handled here rather than in
                    // `queue` because two of them are async — binding a port
                    // and asking the routing table for an address — and
                    // because only one of the three produces a protocol
                    // message at all.
                    match command {
                        ClientCommand::SendFile { target, path } => {
                            self.send_file(outgoing, target, path).await;
                        }
                        ClientCommand::AcceptFile { id, directory } => {
                            self.accept_file(outgoing, id, directory).await;
                        }
                        ClientCommand::CancelTransfer { id } => {
                            self.cancel_transfer(id);
                        }
                        other => self.queue(outgoing, other),
                    }
                }

                message = stream.next() => {
                    // A close that follows an `ERROR` is the server doing
                    // what it said, however the socket reports it: a clean
                    // end and a dropped TLS session are the same refusal.
                    let message = match (message, farewell.take()) {
                        (Some(Ok(message)), reason) => {
                            farewell = reason;
                            message
                        }
                        (None | Some(Err(_)), Some(reason)) => {
                            let explained = diagnose::explain_farewell(&reason, &self.config);
                            return Ok(if diagnose::is_refusal(&reason) {
                                Disposition::Refused(explained)
                            } else {
                                Disposition::Lost(explained)
                            });
                        }
                        (None, None) => {
                            return Ok(Disposition::Lost("connection closed by server".to_owned()));
                        }
                        (Some(Err(error)), None) => return Err(error.into()),
                    };
                    if let Irc::ERROR(reason) = &message.command {
                        farewell = Some(format::strip(reason));
                    }

                    // SASL runs before anything else and is never rate limited.
                    if !sasl.is_finished() {
                        let step = sasl.advance(&message);
                        for command in step.send {
                            sender.send(command)?;
                        }
                        if let Some(outcome) = step.outcome {
                            auth = self.auth_outcome(outcome);
                        }
                        self.client_tags = sasl.granted("message-tags");
                    }

                    // Who is here and what is so does not count against the flood
                    // limit. After a netsplit it is hundreds of lines at once,
                    // and discarding some left people in the list who had gone
                    // and out of it who were there, until the next reconnect.
                    if !is_state(&message.command, self.listing.is_some())
                        && !self.recv_limiter.admit(Instant::now())
                    {
                        continue;
                    }

                    // Welcomed with negotiation still open: a server that has
                    // never heard of `CAP`. Settled first, because what happens
                    // on being welcomed is decided by how it ended - with this
                    // left to its timeout, the NickServ password was not sent.
                    if matches!(message.command, Irc::Response(Response::RPL_WELCOME, _))
                        && !sasl.is_finished()
                    {
                        // Not answered with the `CAP END` it would like to send.
                        if let Some(outcome) = sasl.abandon().outcome {
                            auth = self.auth_outcome(outcome);
                        }
                    }

                    if let Some(refused) = refused_nick(&message.command) {
                        if registered {
                            self.emit(IrcEvent::Error { message: refused, fatal: false });
                        } else if let Some(nick) = alternative_nick(&self.config, self.nicks_tried) {
                            self.nicks_tried += 1;
                            sender.send(Irc::NICK(nick))?;
                        } else {
                            return Ok(Disposition::Lost(format!(
                                "{refused} None of the alternatives is free either."
                            )));
                        }
                        continue;
                    }

                    self.handle(&message, &mut registered, &auth, outgoing);
                }
            }

            // Report anything flood protection or a slow UI discarded.
            self.report_drops();
        }
    }

    /// Translate the SASL result into the outcome the UI shows, sending the
    /// NickServ fallback when SASL did not authenticate us.
    fn auth_outcome(&self, outcome: SaslOutcome) -> AuthOutcome {
        match outcome {
            SaslOutcome::Authenticated => AuthOutcome::Sasl,
            SaslOutcome::NotAttempted {
                reason: NotAttempted::NoCredentials,
            } => {
                if self.config.nickserv_password.is_some() {
                    AuthOutcome::NickServFallback {
                        reason: "no SASL credentials configured".to_owned(),
                    }
                } else {
                    AuthOutcome::Anonymous
                }
            }
            SaslOutcome::NotAttempted {
                reason: NotAttempted::Unsupported,
            } => AuthOutcome::NickServFallback {
                reason: "server does not offer SASL".to_owned(),
            },
            SaslOutcome::Rejected { reason } => AuthOutcome::NickServFallback { reason },
        }
    }

    fn sasl_credentials(&self) -> Option<Credentials> {
        let account = self.config.sasl_account.as_ref()?;
        let password = self.config.sasl_password.as_ref()?;
        Some(Credentials {
            account: account.clone(),
            password: password.clone(),
        })
    }

    /// Convert a UI command into protocol commands on the outgoing queue.
    fn queue(&mut self, outgoing: &mut VecDeque<Message>, command: ClientCommand) {
        match command {
            ClientCommand::Join { channel, key } => {
                if let Some(key) = &key {
                    if self.keys.len() < MAX_REMEMBERED_CHANNELS {
                        self.keys
                            .insert(channel.to_lowercase(), Zeroizing::new(key.clone()));
                    }
                }
                let command = match key {
                    Some(key) => Irc::JOIN(channel, Some(key), None),
                    None => Irc::JOIN(channel, None, None),
                };
                outgoing.push_back(Message::from(command));
            }
            ClientCommand::Part { channel, reason } => {
                outgoing.push_back(Message::from(Irc::PART(channel, reason)));
            }
            ClientCommand::Kick {
                channel,
                nick,
                reason,
            } => {
                // Two single words. Anything else in either is a second
                // argument or a second command, and neither is what was asked.
                let word = |s: &str| {
                    !s.is_empty() && !s.contains(|c: char| c.is_whitespace() || c.is_control())
                };
                if word(&channel) && word(&nick) {
                    let reason = reason
                        .map(|r| r.chars().filter(|c| !c.is_control()).collect::<String>())
                        .filter(|r| !r.is_empty());
                    outgoing.push_back(Message::from(Irc::KICK(channel, nick, reason)));
                }
            }
            ClientCommand::SendMessage { target, text } => {
                for line in sanitize_outgoing(&text, self.room_for(&target, false)) {
                    self.echo(&target, &line, false, None);
                    outgoing.push_back(Message::from(Irc::PRIVMSG(target.clone(), line)));
                }
            }
            ClientCommand::SendReply {
                target,
                text,
                reply,
            } => {
                let quoted =
                    reply::format_reply(&reply.nick, &reply::excerpt(&reply.excerpt), &text);
                // Only the first line carries the quote and the tag: the rest
                // of a long reply is its continuation, not a second reply.
                let tag = reply
                    .msgid
                    .clone()
                    .filter(|_| self.client_tags)
                    .map(|msgid| vec![Tag(REPLY_TAG.to_owned(), Some(msgid))]);
                for (i, line) in sanitize_outgoing(&quoted, self.room_for(&target, false))
                    .into_iter()
                    .enumerate()
                {
                    let first = i == 0;
                    let msgid = reply.msgid.as_deref().filter(|_| first);
                    self.echo(&target, &line, false, msgid);
                    outgoing.push_back(Message {
                        tags: if first { tag.clone() } else { None },
                        prefix: None,
                        command: Irc::PRIVMSG(target.clone(), line),
                    });
                }
            }
            ClientCommand::SendAction { target, text } => {
                for line in sanitize_outgoing(&text, self.room_for(&target, true)) {
                    self.echo(&target, &line, true, None);
                    outgoing.push_back(Message::from(Irc::PRIVMSG(
                        target.clone(),
                        format!("\u{01}ACTION {line}\u{01}"),
                    )));
                }
            }
            ClientCommand::ListChannels => {
                // Ignored while one is already running. See the variant.
                if self.listing.is_none() {
                    self.listing = Some(Listing::default());
                    outgoing.push_back(Message::from(Irc::LIST(None, None)));
                }
            }
            ClientCommand::Whois { nick } => {
                let nick = nick.trim().to_owned();
                // A nick is one word; anything else would be a second
                // argument to the server, or a second command.
                if !nick.is_empty() && !nick.contains(|c: char| c.is_whitespace() || c.is_control())
                {
                    self.whois = Some(WhoisInfo {
                        nick: nick.clone(),
                        ..WhoisInfo::default()
                    });
                    outgoing.push_back(Message::from(Irc::WHOIS(None, nick)));
                }
            }
            ClientCommand::SetNick(nick) => {
                self.regain = false;
                outgoing.push_back(Message::from(Irc::NICK(nick)));
            }
            ClientCommand::SetTopic { channel, topic } => {
                // A topic is one protocol line, so newlines are collapsed
                // rather than split the way a message would be — sending the
                // tail as a second TOPIC would silently overwrite the first.
                let flattened: String = topic
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .collect();
                let bounded = truncate(flattened.trim(), limits::MAX_TOPIC);
                outgoing.push_back(Message::from(Irc::TOPIC(channel, Some(bounded))));
            }
            // Nothing to hurry: the connection this arrived on is up. The
            // button that sends this is only offered while reconnecting, so
            // getting here at all means it raced the connection coming back.
            ClientCommand::Reconnect => {}
            // Handled before reaching the queue.
            ClientCommand::Disconnect { .. } | ClientCommand::SetRoute(_) => {}
            // Also handled before reaching the queue: two of the three are
            // async, and only one of them produces a protocol message at all.
            // Listed rather than caught by a wildcard, so that a command added
            // later cannot be silently dropped here.
            ClientCommand::SendFile { .. }
            | ClientCommand::AcceptFile { .. }
            | ClientCommand::CancelTransfer { .. } => {}
            // Contacts, presence and corrections are XMPP's. Said so rather
            // than ignored: a button that does nothing is the worse failure.
            ClientCommand::AddContact { .. }
            | ClientCommand::RemoveContact { .. }
            | ClientCommand::AnswerSubscription { .. }
            | ClientCommand::SetAvailability { .. }
            | ClientCommand::CatchUpChats { .. }
            | ClientCommand::EditMessage { .. }
            | ClientCommand::RetractMessage { .. } => {
                self.emit(IrcEvent::Error {
                    message: "That is not available on IRC.".to_owned(),
                    fatal: false,
                });
            }
        }
    }

    /// How many bytes of text fit in one message to `target`.
    ///
    /// Counted as the server will pass it on, which is longer than what we send:
    /// our whole address goes in front. Whatever is over the limit there is cut
    /// off for everybody else, and nothing says so.
    fn room_for(&self, target: &str, is_action: bool) -> usize {
        let around = ":".len()
            + self.session.nick().len()
            + USER_AND_HOST
            + " PRIVMSG ".len()
            + target.len()
            + " :".len()
            + "\r\n".len()
            + if is_action {
                "\u{01}ACTION \u{01}".len()
            } else {
                0
            };
        // The floor is for a target too long to be real.
        MAX_LINE.saturating_sub(around).clamp(64, MAX_MESSAGE_BYTES)
    }

    /// Emit one of our own messages back to the UI.
    ///
    /// IRC does not echo a client's own `PRIVMSG` back to it, so without this a
    /// user types a message and sees nothing — the conversation would show only
    /// the other side. (The IRCv3 `echo-message` capability would have the
    /// server do this, but it is far from universal, so we echo locally and do
    /// not request it. If it is ever requested, this must go, or every sent
    /// message will appear twice.)
    ///
    /// Echoed at queue time rather than after the rate limiter releases it, so
    /// the message appears immediately rather than up to a couple of seconds
    /// later.
    fn echo(&mut self, target: &str, line: &str, is_action: bool, reply_msgid: Option<&str>) {
        let nick = self.session.nick().to_owned();
        let sender_prefix = self
            .session
            .channel(target)
            .and_then(|c| c.member(&self.session.isupport.casemapping.normalize(&nick)))
            .and_then(|m| m.display_prefix(&self.session.isupport.prefixes))
            .map(|p| p.to_string());

        // A target we hold state for is a channel; anything else is a direct
        // message to that nick.
        let target = if self.session.channel(target).is_some() {
            Target::Channel(target.to_owned())
        } else {
            Target::Direct(target.to_owned())
        };

        let (reply_to, body) = if is_action {
            (None, line)
        } else {
            split_reply(line, reply_msgid)
        };
        self.emit(IrcEvent::Message(Box::new(ChatMessage {
            target,
            sender: nick,
            sender_prefix,
            spans: format::parse(body),
            is_self: true,
            // Quoting your own nick is not a mention of yourself.
            is_mention: false,
            is_action,
            is_notice: false,
            // Our own lines are not echoed back by the server, so there is no
            // id for them and the time is now.
            msgid: None,
            server_time_ms: None,
            reply_to,
        })));
    }

    fn report_drops(&mut self) {
        let flooded = self.recv_limiter.take_dropped();
        let backpressured = std::mem::take(&mut self.dropped_events);
        let total = flooded + backpressured;
        if total > 0 {
            // Sent directly: routing it through `emit` risks dropping the very
            // notice that explains the drops.
            let told = self.events.try_send(IrcEvent::MessagesDropped {
                channel: None,
                count: total,
            });
            if told.is_err() {
                // Full, which is why there is something to report. Said later.
                self.dropped_events = total;
            }
        }
        // Once the UI has caught up, give it the lists again: what was discarded
        // may have been somebody arriving or leaving.
        if self.rosters_stale && self.events.capacity() > self.events.max_capacity() / 2 {
            self.rosters_stale = false;
            let channels: Vec<String> = self.session.channels().map(|c| c.name.clone()).collect();
            for channel in channels {
                self.emit_member_list(&channel);
            }
        }
    }

    /// Dispatch one incoming message.
    fn handle(
        &mut self,
        message: &Message,
        registered: &mut bool,
        auth: &AuthOutcome,
        outgoing: &mut VecDeque<Message>,
    ) {
        let source = message.source_nickname().map(str::to_owned);

        if self.regain && matches!(message.command, Irc::QUIT(..) | Irc::NICK(..)) {
            let wanted = &self.config.nickname;
            if source
                .as_ref()
                .is_some_and(|nick| nick.eq_ignore_ascii_case(wanted))
            {
                // Asked for once. Somebody else may be quicker, and trying again
                // and again would be a fight over it.
                self.regain = false;
                outgoing.push_back(Message::from(Irc::NICK(wanted.clone())));
            }
        }

        match &message.command {
            Irc::Response(Response::RPL_WELCOME, args) => {
                *registered = true;
                // Forgiving the backoff waits until the connection has lasted.
                // See `STABLE_AFTER`.
                self.welcomed = Some(Instant::now());

                if let Some(nick) = args.first() {
                    self.session.set_nick(nick);
                }
                self.on_registered(auth, outgoing);
            }
            Irc::Response(Response::RPL_ISUPPORT, args) => {
                let before = self.session.isupport.network.clone();
                self.session.on_isupport(args);
                let after = self.session.isupport.network.clone();
                // Only on a change: ISUPPORT is sent over several lines, and
                // repeating the same name once per line is noise.
                if after != before {
                    if let Some(network) = after {
                        self.emit(IrcEvent::NetworkNamed { network });
                    }
                }
            }

            // 353: <nick> <symbol> <channel> :<names>
            Irc::Response(Response::RPL_NAMREPLY, args) => {
                if let (Some(channel), Some(names)) = (args.get(2), args.get(3)) {
                    self.session.on_names_reply(channel, names);
                }
            }
            // 366: <nick> <channel> :End of /NAMES list
            Irc::Response(Response::RPL_ENDOFNAMES, args) => {
                if let Some(channel) = args.get(1) {
                    self.session.on_end_of_names(channel);
                    self.emit_member_list(channel);
                }
            }
            // 321: <nick> Channel :Users  Name — the header, which some
            // servers omit entirely. Starting the collection here as well as
            // on the request means a stray one cannot leave the accumulator
            // holding half of a previous answer.
            Irc::Response(Response::RPL_LISTSTART, _) => {
                if let Some(listing) = self.listing.as_mut() {
                    *listing = Listing::default();
                }
            }
            // 322: <nick> <channel> <#visible> :<topic>
            Irc::Response(Response::RPL_LIST, args) => self.on_list_reply(args),
            // 263: <nick> <command> :try again later. In place of an answer, so
            // there is nothing more to wait for.
            Irc::Response(Response::RPL_TRYAGAIN, args) => {
                match args.get(1).map(String::as_str) {
                    Some("LIST") => self.finish_listing(),
                    Some("WHOIS") => self.whois = None,
                    _ => {}
                }
                self.emit(IrcEvent::Error {
                    message: args.last().map(|m| format::strip(m)).unwrap_or_default(),
                    fatal: false,
                });
            }
            // 323: <nick> :End of /LIST
            Irc::Response(Response::RPL_LISTEND, _) => self.finish_listing(),
            // 332: <nick> <channel> :<topic>
            Irc::Response(Response::RPL_TOPIC, args) => {
                if let (Some(channel), Some(topic)) = (args.get(1), args.get(2)) {
                    if self.session.channel(channel).is_none() {
                        return;
                    }
                    self.session.on_topic(channel, topic);
                    let (channel, topic) = (channel.clone(), format::strip(topic));
                    self.emit(IrcEvent::TopicChanged {
                        channel,
                        topic,
                        set_by: None,
                    });
                }
            }
            // The answer to a WHOIS we asked. Checked before the error arm
            // below, so "no such nick" is an answer about a person rather than
            // an error line in whatever conversation is on screen.
            Irc::Response(
                response @ (Response::RPL_WHOISUSER
                | Response::RPL_WHOISSERVER
                | Response::RPL_WHOISOPERATOR
                | Response::RPL_WHOISIDLE
                | Response::RPL_WHOISCHANNELS
                | Response::RPL_AWAY
                | Response::RPL_ENDOFWHOIS
                | Response::ERR_NOSUCHNICK),
                args,
            ) if self.is_whois_about(args) => self.on_whois_reply(*response, args),
            Irc::Raw(code, args)
                if (code == "330" || code == "671") && self.is_whois_about(args) =>
            {
                let Some(whois) = self.whois.as_mut() else {
                    return;
                };
                if code == "330" {
                    // 330: <me> <nick> <account> :is logged in as
                    whois.account = args.get(2).cloned();
                } else {
                    // 671: <me> <nick> :is using a secure connection
                    whois.secure = true;
                }
            }
            // 422 is "there is no message of the day", which is not an error.
            Irc::Response(Response::ERR_NOMOTD, _) => {}
            Irc::Response(response, args) if is_error_numeric(*response) => {
                let message = args
                    .last()
                    .cloned()
                    .unwrap_or_else(|| format!("{response:?}"));
                let message = if *response == Response::ERR_BADCHANNELKEY {
                    // Servers say "Cannot join channel (+k)", which tells nobody
                    // what to do about it.
                    "This channel needs its password: /join #channel password".to_owned()
                } else {
                    format::strip(&message)
                };
                // Which channel, when it is about one: "Cannot join channel (+k)"
                // says nothing to somebody whose reconnect just asked for twelve.
                let message = match args.get(1) {
                    Some(name)
                        if args.len() > 2 && is_channel_name(name) && !message.contains(name) =>
                    {
                        format!("{name}: {message}")
                    }
                    _ => message,
                };
                self.emit(IrcEvent::Error {
                    message,
                    fatal: false,
                });
            }

            // Only for a channel we are in; see `is_state`.
            Irc::TOPIC(channel, Some(topic)) if self.session.channel(channel).is_some() => {
                self.session.on_topic(channel, topic);
                self.emit(IrcEvent::TopicChanged {
                    channel: channel.clone(),
                    topic: format::strip(topic),
                    set_by: source,
                });
            }
            Irc::JOIN(channel, _, _) => {
                let Some(nick) = source else { return };
                if self.session.on_join(channel, &nick) {
                    let is_self = self.session.is_self(&nick);
                    if is_self {
                        self.remember(channel);
                    }
                    self.emit(IrcEvent::Joined {
                        channel: channel.clone(),
                        nick: nick.clone(),
                        is_self,
                    });
                    if is_self {
                        // Our own join is one of the two moments a whole
                        // roster is the right answer: there was nothing there
                        // before it, and `NAMES` is about to replace it anyway.
                        self.emit_member_list(channel);
                    } else {
                        self.emit_member_changed(channel, &nick, &nick);
                    }
                }
            }
            Irc::PART(channel, reason) => {
                let Some(nick) = source else { return };
                let is_self = self.session.is_self(&nick);
                // Taken before the removal, because afterwards there is
                // nothing left to ask how the roster spelled them.
                let filed_as = self
                    .session
                    .known_nick(&nick)
                    .unwrap_or_else(|| nick.clone());
                if self.session.on_part(channel, &nick) {
                    if is_self {
                        self.forget(channel);
                    }
                    self.emit(IrcEvent::Parted {
                        channel: channel.clone(),
                        nick,
                        is_self,
                        reason: reason.as_deref().map(format::strip),
                    });
                    // Our own part closes the conversation, roster and all, so
                    // there is nobody left to tell about it.
                    if !is_self {
                        self.emit_member_changed(channel, &filed_as, &filed_as);
                    }
                }
            }
            // Reported as the departure it is. A kick has no event of its own
            // because the UI's work is the same as for a `PART` — drop the row,
            // or close the conversation if it was us — and a second event
            // would be a second way for a client to be removed from a room and
            // not know it. Who did it and why ride in the reason, which is
            // where a person reading the room wants them anyway.
            Irc::KICK(channel, victim, reason) => {
                let is_self = self.session.is_self(victim);
                let filed_as = self
                    .session
                    .known_nick(victim)
                    .unwrap_or_else(|| victim.clone());
                if self.session.on_part(channel, victim) {
                    // Not rejoined on the next reconnect either: walking back in
                    // after being put out is how a kick becomes a ban.
                    if is_self {
                        self.forget(channel);
                    }
                    let by = source.as_deref().unwrap_or("the server");
                    let why = match reason.as_deref().map(format::strip) {
                        Some(why) if !why.is_empty() => format!("kicked by {by}: {why}"),
                        _ => format!("kicked by {by}"),
                    };
                    self.emit(IrcEvent::Parted {
                        channel: channel.clone(),
                        nick: victim.clone(),
                        is_self,
                        reason: Some(why),
                    });
                    if !is_self {
                        self.emit_member_changed(channel, &filed_as, &filed_as);
                    }
                }
            }
            Irc::QUIT(reason) => {
                let Some(nick) = source else { return };
                let reason = reason.as_deref().map(format::strip);
                let filed_as = self
                    .session
                    .known_nick(&nick)
                    .unwrap_or_else(|| nick.clone());
                for channel in self.session.on_quit(&nick) {
                    self.emit(IrcEvent::Quit {
                        channel: channel.clone(),
                        nick: nick.clone(),
                        reason: reason.clone(),
                    });
                    self.emit_member_changed(&channel, &filed_as, &filed_as);
                }
            }
            // Also sent about other people, by a server with `invite-notify`,
            // which is not ours to act on.
            Irc::INVITE(whom, channel) => {
                let Some(by) = source else { return };
                // What is read is what would be joined, so a name that would not
                // look like itself is turned away rather than tidied.
                let plain = |name: &str| {
                    name.chars().count() <= MAX_INVITE_NAME
                        && !name.chars().any(|c| {
                            format::is_forbidden(c)
                                || format::is_invisible(c)
                                || c.is_whitespace()
                                || c == ','
                        })
                };
                let sound = is_channel_name(channel) && plain(channel) && plain(&by);
                if sound && self.session.is_self(whom) {
                    self.emit(IrcEvent::Invited {
                        channel: channel.clone(),
                        by,
                    });
                }
            }
            Irc::NICK(new) => {
                let Some(old) = source else { return };
                let is_self = self.session.is_self(&old);
                let filed_as = self.session.known_nick(&old).unwrap_or_else(|| old.clone());
                let channels = self.session.on_nick_change(&old, new);
                // In no channel there is nowhere it would show, and our own name
                // has changed all the same.
                if is_self && channels.is_empty() {
                    self.emit(IrcEvent::NickChanged {
                        channel: String::new(),
                        old: old.clone(),
                        new: new.clone(),
                        is_self,
                    });
                }
                for channel in channels {
                    self.emit(IrcEvent::NickChanged {
                        channel: channel.clone(),
                        old: old.clone(),
                        new: new.clone(),
                        is_self,
                    });
                    // A rename moves them in the ordering as well as changing
                    // the label, which is why this is the same event an
                    // arrival uses rather than a rename of its own.
                    self.emit_member_changed(&channel, &filed_as, new);
                }
            }
            // Only sent by a server that offered `away-notify` and was taken
            // up on it — see `conn/sasl.rs`. Without the capability nobody is
            // ever told, which is why the away state used to be a field that
            // could not change.
            Irc::AWAY(message) => {
                let Some(nick) = source else { return };
                let away = message.is_some();
                let filed_as = self
                    .session
                    .known_nick(&nick)
                    .unwrap_or_else(|| nick.clone());
                for channel in self.session.set_away(&nick, away) {
                    self.emit_member_changed(&channel, &filed_as, &filed_as);
                }
            }
            // As the server wrote it; see `vendor/irc-proto/src/command.rs`.
            Irc::Raw(command, args) if command.eq_ignore_ascii_case("MODE") => {
                if let [channel, modes, params @ ..] = args.as_slice() {
                    self.on_mode(channel, modes, params, source);
                }
            }

            Irc::PRIVMSG(target, text) => self.on_chat(
                target,
                text,
                source,
                false,
                message.tags.as_deref(),
                outgoing,
            ),
            Irc::NOTICE(target, text) => self.on_chat(
                target,
                text,
                source,
                true,
                message.tags.as_deref(),
                outgoing,
            ),

            _ => {}
        }
    }

    /// Finish registration: authenticate via NickServ if SASL did not, then
    /// join the configured channels.
    fn on_registered(&mut self, auth: &AuthOutcome, outgoing: &mut VecDeque<Message>) {
        self.regain = self.nicks_tried > 0
            && !self
                .session
                .nick()
                .eq_ignore_ascii_case(&self.config.nickname);

        if matches!(auth, AuthOutcome::NickServFallback { .. }) {
            if let Some(password) = &self.config.nickserv_password {
                // Sent as a normal message so it is rate limited like any other.
                let line = Zeroizing::new(format!("IDENTIFY {}", password.as_str()));
                outgoing.push_back(Message::from(Irc::PRIVMSG(
                    "NickServ".to_owned(),
                    line.as_str().to_owned(),
                )));
            }
        }

        for (channel, key) in &self.wanted {
            let key = key.as_ref().map(|key| key.as_str().to_owned());
            outgoing.push_back(Message::from(Irc::JOIN(channel.clone(), key, None)));
        }

        // From here on, a lost connection is one worth resuming without
        // being asked. See `MAX_ATTEMPTS_BEFORE_FIRST_SUCCESS`.
        self.ever_registered = true;

        self.emit(IrcEvent::Registered {
            nick: self.session.nick().to_owned(),
            network: self.session.isupport.network.clone(),
            auth: auth.clone(),
        });
        self.status(ConnectionStatus::Connected, None);
    }

    /// We are in a channel, so a reconnect should come back to it.
    fn remember(&mut self, channel: &str) {
        let name = channel.to_lowercase();
        let key = self.keys.remove(&name);
        if let Some(known) = self
            .wanted
            .iter_mut()
            .find(|(wanted, _)| wanted.to_lowercase() == name)
        {
            // One given just now is the one that worked.
            if key.is_some() {
                known.1 = key;
            }
        } else if self.wanted.len() < MAX_REMEMBERED_CHANNELS {
            self.wanted.push((channel.to_owned(), key));
        }
    }

    /// We are no longer in a channel, by choice or by somebody else's.
    fn forget(&mut self, channel: &str) {
        let name = channel.to_lowercase();
        self.wanted
            .retain(|(wanted, _)| wanted.to_lowercase() != name);
    }

    /// The connection is gone. Settle what was waiting on it.
    fn after_connection(&mut self, outgoing: &mut VecDeque<Message>, backoff: &mut Backoff) {
        if self
            .welcomed
            .take()
            .is_some_and(|at| at.elapsed() >= STABLE_AFTER)
        {
            backoff.reset();
        }
        self.nicks_tried = 0;
        self.keys.clear();
        self.finish_listing();
        self.whois = None;
        // Shown as sent the moment they were typed, and paced out after. What is
        // left here never went.
        let unsent = outgoing
            .drain(..)
            .filter(|m| {
                matches!(&m.command, Irc::PRIVMSG(target, text)
                    if target != "NickServ" && (!text.starts_with('\u{01}')
                        || text.starts_with("\u{01}ACTION ")))
            })
            .count();
        if unsent > 0 {
            let lines = if unsent == 1 { "line" } else { "lines" };
            self.emit(IrcEvent::Error {
                message: format!(
                    "The connection was lost before the last {unsent} {lines} you wrote had been \
                     sent."
                ),
                fatal: false,
            });
        }
    }

    /// Whether a numeric is about the nick a pending `WHOIS` asked after.
    ///
    /// Every WHOIS numeric names the nick second, after our own. Matching on
    /// it, rather than on "a WHOIS is pending", is what keeps an `RPL_AWAY`
    /// that answers a message we sent from being filed as part of a profile.
    fn is_whois_about(&self, args: &[String]) -> bool {
        match (&self.whois, args.get(1)) {
            (Some(whois), Some(nick)) => self.session.same_nick(&whois.nick, nick),
            _ => false,
        }
    }

    /// One line of a `WHOIS` answer.
    fn on_whois_reply(&mut self, response: Response, args: &[String]) {
        let Some(whois) = self.whois.as_mut() else {
            return;
        };
        let arg = |i: usize| args.get(i).cloned();
        match response {
            // 311: <me> <nick> <user> <host> * :<realname>
            Response::RPL_WHOISUSER => {
                whois.found = true;
                whois.nick = arg(1).unwrap_or_default();
                whois.user = arg(2);
                whois.host = arg(3);
                whois.realname = args
                    .last()
                    .filter(|_| args.len() > 4)
                    .map(|r| format::strip(r));
            }
            // 312: <me> <nick> <server> :<info>
            Response::RPL_WHOISSERVER => {
                whois.server = arg(2);
                whois.server_info = arg(3).map(|i| format::strip(&i));
            }
            Response::RPL_WHOISOPERATOR => whois.operator = true,
            // 317: <me> <nick> <idle> [<signon>] :seconds idle
            Response::RPL_WHOISIDLE => {
                whois.idle_secs = arg(2).and_then(|n| n.parse().ok());
                whois.signon_secs = args
                    .get(3)
                    .filter(|_| args.len() > 4)
                    .and_then(|n| n.parse().ok());
            }
            // 319: <me> <nick> :<channels> — may arrive more than once.
            Response::RPL_WHOISCHANNELS => {
                if let Some(list) = args.get(2) {
                    // As many as anybody could be in, however long it goes on.
                    let room = MAX_REMEMBERED_CHANNELS.saturating_sub(whois.channels.len());
                    whois
                        .channels
                        .extend(list.split_whitespace().take(room).map(str::to_owned));
                }
            }
            // 301: <me> <nick> :<away message>
            Response::RPL_AWAY => whois.away = arg(2).map(|a| format::strip(&a)),
            // 401: <me> <nick> :No such nick/channel — the whole answer.
            Response::ERR_NOSUCHNICK => {
                whois.found = false;
                self.finish_whois();
            }
            // 318: <me> <nick> :End of /WHOIS list
            Response::RPL_ENDOFWHOIS => self.finish_whois(),
            _ => {}
        }
    }

    fn finish_whois(&mut self) {
        if let Some(whois) = self.whois.take() {
            self.emit(IrcEvent::Whois(Box::new(whois)));
        }
    }

    /// One `RPL_LIST` line.
    ///
    /// Ignored outright when no `LIST` is in flight. A server is free to send
    /// these unprompted, and an unprompted directory is not something the user
    /// asked to see.
    fn on_list_reply(&mut self, args: &[String]) {
        let Some(listing) = self.listing.as_mut() else {
            return;
        };
        // Past the point where reading more could be doing anyone a favour.
        if listing.seen >= MAX_LIST_REPLIES {
            listing.truncated = true;
            self.finish_listing();
            return;
        }

        let Some(name) = args.get(1) else { return };
        // A channel with no reported population is not an error — some servers
        // hide the count on secret channels — and zero is the honest reading.
        let users = args.get(2).and_then(|u| u.parse::<u32>().ok()).unwrap_or(0);
        let topic = args.get(3).map(|t| format::strip(t)).unwrap_or_default();

        listing.push(ChannelListing {
            name: name.clone(),
            users,
            topic: truncate(topic.trim(), limits::MAX_TOPIC),
        });

        // Report as it goes, so a browser fills in while the rest is still
        // arriving rather than sitting empty for the length of the answer.
        if listing.seen - listing.reported_at >= LIST_PROGRESS_EVERY {
            listing.reported_at = listing.seen;
            let channels = listing.snapshot();
            let truncated = listing.truncated;
            self.emit(IrcEvent::ChannelList {
                channels,
                done: false,
                truncated,
            });
        }
    }

    /// The server has finished, or we have stopped listening.
    ///
    /// Emits even when nothing was collected: "this server has no channels to
    /// show" is an answer, and a browser left spinning for ever is not.
    fn finish_listing(&mut self) {
        let Some(mut listing) = self.listing.take() else {
            return;
        };
        let channels = listing.snapshot();
        self.emit(IrcEvent::ChannelList {
            channels,
            done: true,
            truncated: listing.truncated,
        });
    }

    /// Apply a channel mode change.
    ///
    /// Given the letters and arguments as they were sent, because which letters
    /// take an argument is for the server's `CHANMODES` to say, and getting one
    /// wrong attributes every later argument to the wrong member.
    fn on_mode(&mut self, channel: &str, modes: &str, params: &[String], source: Option<String>) {
        let affected = self.session.on_mode(channel, modes, params);
        if !affected.is_empty() {
            self.emit(IrcEvent::ModeChanged {
                channel: channel.to_owned(),
                by: source,
                affected: affected.clone(),
            });
            // One event each rather than the whole roster. Being opped moves
            // someone to the top of the list, which is a move of one row —
            // and `affected` is already the nicks the roster spells them by,
            // since `on_mode` reads them off the members it changed.
            for nick in affected {
                self.emit_member_changed(channel, &nick, &nick);
            }
        }
    }

    /// Handle a CTCP request that is not ACTION.
    ///
    /// Three are recognised, all of them DCC. An offer (`SEND`) is *reported*:
    /// it emits an event and nothing else, not replying and not connecting.
    /// The other two belong to resuming a file and are answered only in the one
    /// situation each could mean something — see [`Self::on_resume_request`] and
    /// [`Self::on_resume_accepted`]. Everything else is dropped in silence,
    /// which is the existing policy and the reason this client cannot be made
    /// to report its version, its uptime or its timezone to anyone who asks.
    ///
    /// A NOTICE is never a request, so a `DCC` arriving in one is ignored:
    /// answering a NOTICE is how two clients get into a loop, and the reply to
    /// a CTCP request is itself a NOTICE.
    fn on_ctcp(
        &mut self,
        target: &str,
        body: &str,
        sender: &str,
        is_notice: bool,
        outgoing: &mut VecDeque<Message>,
    ) {
        if is_notice {
            return;
        }
        // Both only ever arrive addressed to us: a resume request is one person
        // talking to another about a transfer between them, and one made in a
        // channel is not that.
        if self.session.is_self(target) {
            if let Some(request) = parse_resume(body) {
                self.on_resume_request(sender, &request, outgoing);
                return;
            }
            if let Some(accepted) = parse_accept(body) {
                self.on_resume_accepted(sender, &accepted);
                return;
            }
        }
        let Some(offer) = crate::dcc::offer::parse_send(body) else {
            return;
        };

        // Routed to where the offer arrived: a channel, or the conversation
        // with whoever sent it. An offer shown somewhere other than where it
        // was made would leave no way to tell who is asking.
        let channel = if self.session.is_self(target) {
            sender.to_owned()
        } else {
            target.to_owned()
        };

        // Remembered here so that accepting can name the offer rather than
        // describe it. The UI never gets to hand an address back to the core —
        // it answers an offer the core parsed, or it answers nothing.
        let id = self.transfers.next();
        // Ids only go up, so the smallest is the oldest. Offers are written by
        // strangers and kept until answered, and with transfers switched off the
        // app never shows them, so nothing else would ever answer them.
        if self.transfers.offers.len() >= MAX_PENDING_OFFERS {
            if let Some(oldest) = self.transfers.offers.keys().min().copied() {
                self.transfers.offers.remove(&oldest);
            }
        }
        self.transfers.offers.insert(
            id,
            PendingOffer {
                channel: channel.clone(),
                from: sender.to_owned(),
                offer: offer.clone(),
            },
        );

        self.emit(IrcEvent::FileOffered {
            id,
            channel,
            from: sender.to_owned(),
            offer: Box::new(offer),
        });
    }

    /// Take up an offer that arrived.
    ///
    /// The transfer runs as its own task: a file takes minutes, and the IRC
    /// socket has to go on answering pings throughout.
    ///
    /// Async because it may need to *say* something first. If an earlier
    /// attempt at this file left a partial one behind, the sender is asked to
    /// carry on from where it stopped (`DCC RESUME`), and that is an IRC
    /// message — queued here, on the connection's own sender, like any other.
    /// The user pressing Accept is what makes this the user's doing rather than
    /// the client's: it is sent only now, never in answer to an offer arriving.
    async fn accept_file(&mut self, outgoing: &mut VecDeque<Message>, id: u64, directory: String) {
        let Some(pending) = self.transfers.offers.remove(&id) else {
            // Already answered, or left over from a previous connection.
            // Silence is right: nothing was promised and nothing is owed.
            return;
        };

        // Before the resume request below as well as before the dial: an offer
        // that may not be taken up gets nothing said to its sender either.
        let server_here = transfer::is_this_machine(&self.config.host);
        // Someone on this machine offering through a server on this machine: the
        // app's own local server. That never leaves it, so it is not proxied, as
        // the connection it arrived on is not. Everything else goes the way
        // files go - which the server being here does not change, because what
        // is here may be a bouncer, or a tunnel to somewhere else.
        let stays_here = server_here
            && self.config.proxy.is_none()
            && pending
                .offer
                .addr
                .is_some_and(|addr| addr.to_canonical().is_loopback());
        let proxy = self.config.file_route().filter(|_| !stays_here).cloned();
        if let Some(addr) = pending.offer.addr {
            let allowed = transfer::check_destination(addr, proxy.is_some(), server_here);
            if let Err(e) = allowed {
                self.emit(ended(id, pending.channel, pending.offer.filename, Err(e)));
                return;
            }
        }

        let path = std::path::Path::new(&directory).join(&pending.offer.filename);
        let Some(claim) = transfer::claim(&path) else {
            let filename = pending.offer.filename;
            let taken = TransferError::AlreadyDownloading(filename.clone());
            self.emit(ended(id, pending.channel, filename, Err(taken)));
            return;
        };

        let (cancel_tx, mut cancel_rx) = mpsc::channel(1);
        self.transfers.running.insert(id, cancel_tx);

        let events = self.events.clone();
        let channel = pending.channel;
        let filename = pending.offer.filename.clone();
        let from = pending.from.clone();
        let offer = pending.offer;
        let resume = self
            .ask_to_resume(
                outgoing,
                &pending.from,
                &offer,
                std::path::Path::new(&directory),
            )
            .await;

        tokio::spawn(async move {
            // Held until the file is finished with, however that comes about.
            let _claim = claim;
            let started = IrcEvent::FileTransferStarted {
                id,
                channel: channel.clone(),
                filename: filename.clone(),
                incoming: true,
                total: offer.size,
            };
            if events.send(started).await.is_err() {
                return;
            }

            // Hear whether the sender will carry on from the partial file. An
            // answer that does not come, or names a different place, means
            // starting again — never a failed transfer: the file is still
            // available, only the shortcut is not.
            let start_at = match resume {
                None => Ok(0),
                Some((answer, wanted)) => tokio::select! {
                    biased;
                    Some(()) = cancel_rx.recv() => Err(TransferError::Cancelled),
                    reply = timeout(transfer::RESUME_REPLY_TIMEOUT, answer) => {
                        Ok(match reply {
                            Ok(Ok(position)) if position == wanted => wanted,
                            _ => 0,
                        })
                    }
                },
            };

            let (progress, forwarder) = forward_progress(events.clone(), id);
            let result = match start_at {
                Ok(start_at) => {
                    transfer::accept(
                        &offer,
                        std::path::Path::new(&directory),
                        &from,
                        proxy.as_ref(),
                        start_at,
                        progress,
                        &mut cancel_rx,
                    )
                    .await
                }
                Err(e) => Err(e),
            };
            forwarder.abort();

            let _ = events
                .send(ended(
                    id,
                    channel,
                    filename,
                    result.map(|path| Some(path.to_string_lossy().into_owned())),
                ))
                .await;
        });
    }

    /// Ask the sender to carry on from a partial file, if there is one worth
    /// carrying on from. Returns the channel the answer will arrive on and the
    /// position that was asked for.
    ///
    /// Only for a normal offer. A reverse one has no port to name and no way to
    /// be resumed here, so it is fetched whole.
    async fn ask_to_resume(
        &mut self,
        outgoing: &mut VecDeque<Message>,
        from: &str,
        offer: &DccOffer,
        directory: &std::path::Path,
    ) -> Option<(oneshot::Receiver<u64>, u64)> {
        if offer.is_reverse() {
            return None;
        }
        let (port, size) = (offer.port?, offer.size?);
        let have = transfer::resumable_len(directory, &offer.filename, from, size).await?;
        if have >= size {
            // Nothing left to ask for; the transfer itself will say what is
            // wrong with a partial file as large as the whole.
            return None;
        }

        let (reply, answer) = oneshot::channel();
        self.transfers.resumes.insert(
            (from.to_ascii_lowercase(), port),
            AwaitedResume {
                filename: offer.filename.clone(),
                reply,
            },
        );
        outgoing.push_back(Message::from(Irc::PRIVMSG(
            from.to_owned(),
            format!(
                "\u{01}DCC RESUME {} {} {}\u{01}",
                transfer::quote_filename(&offer.filename),
                port,
                have
            ),
        )));
        Some((answer, have))
    }

    /// Someone asks us to carry on a file we are serving from where they have
    /// got to. Answered — and only answered — when it can only mean one thing:
    /// the offer we made, to them, for this port.
    ///
    /// Each check closes a way for a stranger to make this client do something
    /// it was not asked to do. The port has to be one we are listening on and
    /// the name the one we offered under; a request about somebody else's
    /// transfer is nothing to us. The person has to be the one the offer went
    /// to; an offer made to a channel is never resumed, because it has one
    /// offset and anyone there could otherwise move it under the person who
    /// is actually downloading. And the position has to be inside the file.
    /// Anything else is dropped without a word, which is what every other CTCP
    /// gets.
    fn on_resume_request(
        &mut self,
        sender: &str,
        request: &crate::dcc::ResumeMessage,
        outgoing: &mut VecDeque<Message>,
    ) {
        if request.token.is_some() || request.port == 0 {
            // The passive form, which this does not do.
            return;
        }
        self.transfers.forget_finished();
        let Some(serving) = self.transfers.serving.get(&request.port) else {
            return;
        };
        if safe_filename(&serving.filename).as_deref() != Some(request.filename.as_str()) {
            return;
        }
        if request.position == 0 || request.position >= serving.size {
            return;
        }
        if is_channel_target(&serving.target) || !serving.target.eq_ignore_ascii_case(sender) {
            return;
        }

        // Set before the answer goes out: the receiver connects only after it
        // has the answer, and the serving task reads this when it does.
        serving.offset.store(request.position, Ordering::Release);
        outgoing.push_back(Message::from(Irc::PRIVMSG(
            sender.to_owned(),
            format!(
                "\u{01}DCC ACCEPT {} {} {}\u{01}",
                transfer::quote_filename(&serving.filename),
                request.port,
                request.position
            ),
        )));
    }

    /// A sender agrees to carry on from where we asked. Acted on only if we
    /// asked: it must come from the person we asked, name the port we named,
    /// and repeat the file. An `ACCEPT` nobody was waiting for is ignored.
    fn on_resume_accepted(&mut self, sender: &str, accepted: &crate::dcc::ResumeMessage) {
        if accepted.token.is_some() || accepted.port == 0 {
            return;
        }
        let key = (sender.to_ascii_lowercase(), accepted.port);
        match self.transfers.resumes.get(&key) {
            Some(waiting) if waiting.filename == accepted.filename => {}
            _ => return,
        }
        if let Some(waiting) = self.transfers.resumes.remove(&key) {
            let _ = waiting.reply.send(accepted.position);
        }
    }

    /// Offer a file to someone, and serve it when they take it up.
    ///
    /// Async, and answered from the actor rather than from the spawned task,
    /// because the offer itself is an IRC message: it has to go out on the
    /// connection's own sender, in order, behind the same rate limiter as
    /// everything else. Only the serving is spawned.
    async fn send_file(&mut self, outgoing: &mut VecDeque<Message>, target: String, path: String) {
        let id = self.transfers.next();
        let filename = PathBuf::from(&path)
            .file_name()
            .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());

        // The rule this whole module exists to keep. Behind a proxy a normal
        // offer would publish the address the proxy is there to hide, and the
        // honest alternative — a reverse offer, where they listen and we dial
        // out through the proxy — is not built yet. Refusing is the only
        // remaining answer that does not quietly undo the setting.
        if self.config.proxy.is_some() {
            self.emit(ended(
                id,
                target,
                filename,
                Err(TransferError::WouldDiscloseAddressBySending),
            ));
            return;
        }

        let prepared = async {
            let size = tokio::fs::metadata(&path).await?.len();
            if size > transfer::MAX_TRANSFER_BYTES {
                return Err(TransferError::TooLarge(
                    transfer::MAX_TRANSFER_BYTES / (1024 * 1024 * 1024),
                ));
            }
            let advertised = transfer::routable_address(&self.config.host)
                .await
                .ok_or(TransferError::NoRoutableAddress)?;
            // The same rule for a server that is dialled without the proxy
            // because it is on this machine: an offer that stays here gives
            // nothing away, and any other does.
            if self.config.file_route().is_some()
                && !std::net::Ipv4Addr::from(advertised).is_loopback()
            {
                return Err(TransferError::WouldDiscloseAddressBySending);
            }
            let (listener, listening) = transfer::listen(advertised).await?;
            Ok::<_, TransferError>((size, advertised, listener, listening))
        }
        .await;

        let (size, advertised, listener, listening) = match prepared {
            Ok(parts) => parts,
            Err(e) => {
                self.emit(ended(id, target, filename, Err(e)));
                return;
            }
        };

        outgoing.push_back(Message::from(Irc::PRIVMSG(
            target.clone(),
            format!(
                "\u{01}DCC SEND {} {} {} {}\u{01}",
                transfer::quote_filename(&filename),
                advertised,
                listening.port,
                size
            ),
        )));

        self.emit(IrcEvent::FileTransferStarted {
            id,
            channel: target.clone(),
            filename: filename.clone(),
            incoming: false,
            total: Some(size),
        });

        let (cancel_tx, mut cancel_rx) = mpsc::channel(1);
        self.transfers.running.insert(id, cancel_tx);
        let events = self.events.clone();

        // Findable by port, so that a receiver asking to carry on from where it
        // got to can be matched to this file — and only this one. It starts at
        // zero, which is what a receiver that asks for nothing gets.
        let offset = Arc::new(AtomicU64::new(0));
        self.transfers.forget_finished();
        self.transfers.serving.insert(
            listening.port,
            Serving {
                target: target.clone(),
                filename: filename.clone(),
                size,
                offset: Arc::clone(&offset),
            },
        );

        tokio::spawn(async move {
            let (progress, forwarder) = forward_progress(events.clone(), id);
            let result = transfer::serve(
                listener,
                std::path::Path::new(&path),
                offset,
                progress,
                &mut cancel_rx,
            )
            .await;
            forwarder.abort();

            let _ = events
                .send(ended(id, target, filename, result.map(|_| None)))
                .await;
        });
    }

    /// Stop a transfer, or turn down an offer that never started.
    fn cancel_transfer(&mut self, id: u64) {
        // An offer declined before it began needs no task stopped and no event
        // sent. Nothing was ever said to the other side, which is exactly what
        // "reported, never answered" buys: declining is silent.
        self.transfers.offers.remove(&id);
        if let Some(cancel) = self.transfers.running.remove(&id) {
            let _ = cancel.try_send(());
        }
    }

    /// Handle a PRIVMSG or NOTICE.
    fn on_chat(
        &mut self,
        target: &str,
        text: &str,
        source: Option<String>,
        is_notice: bool,
        tags: Option<&[Tag]>,
        outgoing: &mut VecDeque<Message>,
    ) {
        let Some(sender) = source else { return };

        // CTCP ACTION is "\x01ACTION <text>\x01"; other CTCP requests are not
        // chat and are deliberately ignored rather than answered, so the client
        // cannot be used to leak version or timezone information.
        //
        // DCC is the one exception, and it is not an exception to that rule:
        // an offer is reported, never answered. Nothing is sent back and no
        // connection is made — the user decides, because accepting means
        // dialling an address a stranger chose.
        let trimmed = text.trim_matches('\u{01}');
        let is_ctcp = text.starts_with('\u{01}');
        let (body, is_action) = match trimmed.strip_prefix("ACTION ") {
            // Only inside the marks. "ACTION stations" is something people say.
            Some(rest) if is_ctcp => (rest, true),
            _ if is_ctcp => {
                self.on_ctcp(target, trimmed, &sender, is_notice, outgoing);
                return;
            }
            _ => (text, false),
        };

        let is_self = self.session.is_self(&sender);
        // A message addressed to us directly belongs to a conversation with the
        // sender, not with ourselves.
        let target = if self.session.is_self(target) {
            Target::Direct(sender.clone())
        } else {
            // "@#channel" is a message to that channel's operators, and belongs
            // in it rather than in a conversation of its own.
            let marks = &self.session.isupport.prefixes;
            let name = target.trim_start_matches(|c| marks.is_prefix_char(c));
            let name = if self.session.channel(name).is_some() {
                name
            } else {
                target
            };
            Target::Channel(name.to_owned())
        };

        let sender_prefix = self
            .session
            .channel(target.name())
            .and_then(|c| c.member(&self.session.isupport.casemapping.normalize(&sender)))
            .and_then(|m| m.display_prefix(&self.session.isupport.prefixes))
            .map(|p| p.to_string());

        let tag = |name: &str| {
            tags.unwrap_or_default()
                .iter()
                .find(|Tag(key, _)| key == name)
                .and_then(|Tag(_, value)| value.as_deref())
                .filter(|value| !value.is_empty())
        };
        let reply_msgid = tag(REPLY_TAG).or_else(|| tag("+reply"));
        // An action is never a reply: `/me` has no room for a quote.
        let (reply_to, body) = if is_action {
            (None, body)
        } else {
            split_reply(body, reply_msgid)
        };

        let message = ChatMessage {
            // Own messages never count as mentions of ourselves.
            is_mention: !is_self && self.session.is_mention(&format::strip(body)),
            target,
            sender,
            sender_prefix,
            spans: format::parse(body),
            is_self,
            is_action,
            is_notice,
            msgid: tag("msgid").map(|id| truncate(id, MAX_MSGID)),
            server_time_ms: tag("time").and_then(parse_server_time),
            reply_to,
        };
        self.emit(IrcEvent::Message(Box::new(message)));
    }

    /// One member of one channel, as the UI holds them.
    ///
    /// `None` when they are not in that channel, which is the ordinary answer
    /// for someone who has just left and the reason a departure carries no
    /// member at all.
    fn member_view(&self, channel: &str, nick: &str) -> Option<MemberView> {
        let prefixes = &self.session.isupport.prefixes;
        let key = self.session.isupport.casemapping.normalize(nick);
        let member = self.session.channel(channel)?.member(&key)?;
        Some(MemberView {
            nick: member.nick.clone(),
            prefix: member.display_prefix(prefixes).map(|p| p.to_string()),
            away: member.away,
            sort_key: member.sort_key(prefixes),
        })
    }

    /// Tell the UI about one person, in one channel.
    ///
    /// `previous` is the nick the roster has them filed under and `nick` the
    /// one to look up now — the same string except in a rename, which is the
    /// whole reason the two are separate.
    fn emit_member_changed(&mut self, channel: &str, previous: &str, nick: &str) {
        let member = self.member_view(channel, nick);
        // A channel we are not in has no roster to correct, and a departure
        // from one is not news. `member_view` returning `None` is meaningful
        // for someone who left a channel we *are* in, so the two are told
        // apart here rather than by the absence of a member.
        if member.is_none() && self.session.channel(channel).is_none() {
            return;
        }
        self.emit(IrcEvent::MemberChanged {
            channel: channel.to_owned(),
            previous: previous.to_owned(),
            member,
        });
    }

    fn emit_member_list(&mut self, channel: &str) {
        let Some(chan) = self.session.channel(channel) else {
            return;
        };
        let prefixes = &self.session.isupport.prefixes;
        let members: Vec<MemberView> = chan
            .sorted_members(prefixes)
            .into_iter()
            .map(|m| MemberView {
                nick: m.nick.clone(),
                prefix: m.display_prefix(prefixes).map(|p| p.to_string()),
                away: m.away,
                sort_key: m.sort_key(prefixes),
            })
            .collect();

        let channel = chan.name.clone();
        self.emit(IrcEvent::MemberList { channel, members });
    }
}

/// Split and bound an outgoing message.
///
/// Newlines are the important part: without splitting them, a message
/// containing CRLF would inject arbitrary commands into our own session.
fn sanitize_outgoing(text: &str, room: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for line in text.lines() {
        // Strip control characters a user could not have meant to send, but keep
        // formatting codes so deliberate styling still works.
        let cleaned: String = line
            .chars()
            .filter(|c| !matches!(*c, '\r' | '\n' | '\0'))
            .collect();
        // By bytes, because that is what a line is limited in: by characters, a
        // message in Persian or Chinese was two or three times too long and lost
        // its second half.
        let mut rest = cleaned.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(room);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let (part, after) = rest.split_at(end);
            lines.push(part.to_owned());
            rest = after;
        }
    }
    lines.retain(|line| !line.trim().is_empty());
    lines
}

/// Build the crate's config.
///
/// TLS is always on and `dangerously_accept_invalid_certs` is never set, so
/// there is no path through this code that skips certificate verification.
/// `cert_path` only ever *adds* a root to the platform's trust store, and
/// is unset outside tests.
/// `channels` and `nick_password` are deliberately left unset: the crate
/// would act on them at end-of-MOTD, and we want to control both ordering
/// and rate limiting ourselves.
///
/// The proxy, when there is one, wraps the socket *below* TLS: the crate
/// opens the SOCKS5 tunnel first and then performs the handshake through
/// it, against `server`. Verification and SNI are unchanged, so the proxy
/// carries ciphertext it cannot read and cannot substitute itself for the
/// server. And there is no direct-connection fallback anywhere on this
/// path — a proxy that cannot be reached is a connection that fails.
///
/// A free function rather than a method on [`Actor`] because the probe in
/// [`crate::conn::probe`] dials the same server the same way, and a second
/// copy of this would be a second place for TLS to be turned off by accident.
pub(crate) fn irc_config(config: &ServerConfig) -> IrcConfig {
    let proxy = config.proxy.as_ref();
    IrcConfig {
        server: Some(config.host.clone()),
        port: Some(config.port),
        use_tls: Some(true),
        nickname: Some(config.nickname.clone()),
        alt_nicks: config.alt_nicks.clone(),
        username: Some(config.username().to_owned()),
        realname: Some(config.realname().to_owned()),
        ping_time: Some(60),
        ping_timeout: Some(20),
        cert_path: config.extra_root_cert.clone(),
        proxy_type: Some(match proxy {
            Some(_) => ProxyType::Socks5,
            None => ProxyType::None,
        }),
        proxy_server: proxy.map(|p| p.host.clone()),
        proxy_port: proxy.map(|p| p.port),
        proxy_username: proxy.and_then(|p| p.username.clone()),
        // The crate's config field is a plain `String`, so this copy is not
        // zeroized on drop the way ours is. Unavoidable without vendoring
        // the crate, and the same is already true of the server password we
        // hand to `PASS`; noted rather than papered over.
        proxy_password: proxy.and_then(|p| p.password.as_ref().map(|s| s.to_string())),
        ..IrcConfig::default()
    }
}

/// The IRCv3 client tag that says which message a reply answers.
const REPLY_TAG: &str = "+draft/reply";

/// A cap on an id a server sends us, which we store and send back. Real ids
/// are a few dozen bytes; this only stops a hostile one being enormous.
const MAX_MSGID: usize = 128;

/// Take a reply's quoted prefix off `text`, if it has one, and put what is
/// known about the original together: the prefix says who and what, the tag
/// (when there was one) says exactly which.
fn split_reply<'a>(text: &'a str, tag_msgid: Option<&str>) -> (Option<ReplyRef>, &'a str) {
    let tag_msgid = tag_msgid.map(|id| truncate(id, MAX_MSGID));
    match reply::parse_reply(text) {
        Some((mut found, body)) => {
            found.msgid = tag_msgid;
            (Some(found), body)
        }
        // A tag with no prefix is still a reply -- some clients send only the
        // tag -- and the id alone is enough for the app to find the original.
        None => (
            tag_msgid.map(|msgid| ReplyRef {
                msgid: Some(msgid),
                ..ReplyRef::default()
            }),
            text,
        ),
    }
}

/// Read an IRCv3 `server-time` value: `YYYY-MM-DDThh:mm:ss.sssZ`, always UTC.
///
/// By hand rather than through a date crate because this is the only date the
/// protocol has and it has exactly one shape. Anything else is `None`, and the
/// app falls back to the time it received the line.
fn parse_server_time(value: &str) -> Option<i64> {
    let value = value.strip_suffix('Z')?;
    let (date, time) = value.split_once('T')?;
    let mut date = date.splitn(3, '-').map(str::parse::<i64>);
    let (year, month, day) = (date.next()?.ok()?, date.next()?.ok()?, date.next()?.ok()?);
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let mut clock = clock.splitn(3, ':').map(str::parse::<i64>);
    let (hour, minute, second) = (
        clock.next()?.ok()?,
        clock.next()?.ok()?,
        clock.next()?.ok()?,
    );
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
        || fraction.is_empty()
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    // The first three digits, padded on the right with zeros: "5" is 500 ms and
    // "12345" is 123. Folded digit by digit rather than by slicing a padded
    // string. The check above already says these are ASCII digits, which is
    // what makes a byte-index slice safe here, but that is a fact about code
    // some distance away: loosen it, and a timestamp a server chose becomes a
    // panic in the task that owns the connection. This has no index to get
    // wrong.
    let millis = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(3)
        .fold(0_i64, |acc, digit| {
            acc * 10 + i64::from(digit.saturating_sub(b'0'))
        });

    // Days since the epoch, from Howard Hinnant's `days_from_civil`.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + millis)
}

/// Whether a line says who is where or what is so, and so has to be applied
/// however many of them come at once. Everything else is subject to the flood
/// limit.
///
/// Named one by one because each has to be safe to let through: it changes
/// something with a cap of its own, or nothing when it is about a channel we
/// are not in. `listing` is whether we have asked for the channel list, which is
/// as long as the network is large; unasked for, it is noise.
fn is_state(command: &Irc, listing: bool) -> bool {
    match command {
        Irc::JOIN(..)
        | Irc::PART(..)
        | Irc::QUIT(..)
        | Irc::NICK(..)
        | Irc::KICK(..)
        | Irc::AWAY(..)
        | Irc::TOPIC(..)
        | Irc::ChannelMODE(..)
        | Irc::Response(
            Response::RPL_WELCOME
            | Response::RPL_ISUPPORT
            | Response::RPL_NAMREPLY
            | Response::RPL_ENDOFNAMES
            | Response::RPL_TOPIC,
            _,
        ) => true,
        Irc::Response(Response::RPL_LISTSTART | Response::RPL_LIST | Response::RPL_LISTEND, _) => {
            listing
        }
        Irc::Raw(command, _) => command.eq_ignore_ascii_case("MODE"),
        _ => false,
    }
}

/// The server's words for turning a nick down, if that is what this is.
///
/// 432 and 433 arrive as raw numerics on purpose; see the note in
/// `vendor/irc-proto/src/irc.rs`. 437 is also said about channels, which is not
/// this.
pub(crate) fn refused_nick(command: &Irc) -> Option<String> {
    let args = match command {
        Irc::Raw(code, args) if code == "432" || code == "433" => args,
        Irc::Response(Response::ERR_NICKCOLLISION, args) => args,
        Irc::Response(Response::ERR_UNAVAILRESOURCE, args)
            if !args.get(1).is_some_and(|name| is_channel_name(name)) =>
        {
            args
        }
        _ => return None,
    };
    let nick = args.get(1).map_or("", String::as_str);
    let why = args
        .last()
        .map(|why| format::strip(why))
        .unwrap_or_default();
    Some(format!("{nick}: {}.", why.trim_end_matches('.')))
}

/// The nick to ask for after `tried` alternatives have been turned down.
pub(crate) fn alternative_nick(config: &ServerConfig, tried: usize) -> Option<String> {
    config.alt_nicks.get(tried).cloned()
}

/// The longest channel name an invitation may carry. Servers allow 50 or 64;
/// this only stops one that would fill the screen.
const MAX_INVITE_NAME: usize = 200;

fn is_channel_name(name: &str) -> bool {
    name.starts_with(['#', '&', '+', '!'])
}

/// True for numerics that represent an error worth surfacing.
pub(crate) fn is_error_numeric(response: Response) -> bool {
    let code = response as u16;
    (400..600).contains(&code)
}

/// Forward a transfer's own progress onto the connection's event stream.
///
/// Two channels rather than one because the transfer module knows nothing
/// about `IrcEvent` — it reports bytes, and this puts an id on them. The
/// returned handle is aborted when the transfer ends, which is what stops the
/// forwarder rather than leaving a task per transfer alive for ever.
fn forward_progress(
    events: mpsc::Sender<IrcEvent>,
    id: u64,
) -> (Progress, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = mpsc::channel(32);
    let handle = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let mapped = match event {
                // The start is announced by the actor, which knows the
                // filename and the direction; the transfer's own `Started` is
                // the same news arriving later and carrying less of it.
                TransferEvent::Started { .. } => continue,
                TransferEvent::Progress { transferred } => {
                    IrcEvent::FileTransferProgress { id, transferred }
                }
            };
            // Dropped rather than awaited: a progress number nobody read is
            // worth nothing, and blocking here would stall the transfer it
            // describes.
            let _ = events.try_send(mapped);
        }
    });
    (Progress::new(tx), handle)
}

/// The one event both outcomes of a transfer produce.
fn ended(
    id: u64,
    channel: String,
    filename: String,
    result: Result<Option<String>, TransferError>,
) -> IrcEvent {
    match result {
        Ok(path) => IrcEvent::FileTransferEnded {
            id,
            channel,
            filename,
            path,
            error: None,
        },
        Err(e) => IrcEvent::FileTransferEnded {
            id,
            channel,
            filename,
            path: None,
            error: Some(e.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::api::types::ProxyConfig;

    #[test]
    fn outgoing_messages_cannot_inject_commands() {
        // The classic injection: a newline followed by a command.
        let lines = sanitize_outgoing("hello\r\nQUIT :owned", MAX_MESSAGE_BYTES);
        assert_eq!(lines, vec!["hello", "QUIT :owned"]);
        // Both are sent as message *content*, never as raw protocol, because
        // each becomes the parameter of its own PRIVMSG.
        assert!(lines.iter().all(|l| !l.contains('\r') && !l.contains('\n')));
    }

    #[test]
    fn outgoing_messages_are_chunked_to_fit_a_line() {
        let lines = sanitize_outgoing(&"x".repeat(1000), MAX_MESSAGE_BYTES);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.len() <= MAX_MESSAGE_BYTES));
        assert_eq!(lines.concat().chars().count(), 1000, "no content lost");
    }

    #[test]
    fn blank_lines_are_dropped() {
        assert!(sanitize_outgoing("   \n\n  ", MAX_MESSAGE_BYTES).is_empty());
        assert_eq!(
            sanitize_outgoing("a\n\nb", MAX_MESSAGE_BYTES),
            vec!["a", "b"]
        );
    }

    #[test]
    fn formatting_codes_survive_outgoing_sanitisation() {
        // Users may deliberately send bold; only control characters that would
        // break framing are removed.
        let lines = sanitize_outgoing("\u{02}bold\u{02}", MAX_MESSAGE_BYTES);
        assert_eq!(lines, vec!["\u{02}bold\u{02}"]);
    }

    #[test]
    fn multibyte_messages_split_on_character_boundaries() {
        let lines = sanitize_outgoing(&"世".repeat(500), MAX_MESSAGE_BYTES);
        assert!(lines.len() >= 2);
        // Reassembling must reproduce the original exactly.
        assert_eq!(lines.concat(), "世".repeat(500));
    }

    // ---------------------------------------------------------------------
    // The reconnect command.
    //
    // These drive the real `run` loop against a closed loopback port, so the
    // first attempt is refused immediately and the actor lands in its backoff
    // wait — which is the state the whole feature is about. No DNS, no socket
    // that stays open, and nothing that depends on the network.
    // ---------------------------------------------------------------------

    /// A port with nothing on it, so connecting is refused rather than hanging.
    ///
    /// Bound and dropped rather than picked out of the air: a hardcoded port is
    /// a test that fails on whichever machine happens to be using it.
    fn closed_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a free port");
        let port = listener.local_addr().expect("read the bound port").port();
        drop(listener);
        port
    }

    fn failing_actor() -> (ConnectionHandle, mpsc::Receiver<IrcEvent>) {
        spawn(ServerConfig {
            host: "127.0.0.1".to_owned(),
            port: closed_port(),
            nickname: "ddirc".to_owned(),
            ..Default::default()
        })
    }

    /// Wait for the actor to reach its backoff wait, returning the delay it
    /// announced.
    async fn wait_for_backoff(rx: &mut mpsc::Receiver<IrcEvent>) -> u64 {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("the actor should reach backoff")
                .expect("the actor should still be running");
            if let IrcEvent::Status {
                status: ConnectionStatus::Reconnecting { retry_in_secs, .. },
                ..
            } = event
            {
                return retry_in_secs;
            }
        }
    }

    /// Whether another connection attempt begins within `window`.
    async fn attempts_again(rx: &mut mpsc::Receiver<IrcEvent>, window: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + window;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Err(_) => return false,
                Ok(None) => return false,
                Ok(Some(IrcEvent::Status {
                    status: ConnectionStatus::Connecting,
                    ..
                })) => return true,
                Ok(Some(_)) => {}
            }
        }
    }

    /// Wait until the actor stops trying, returning the reason it gave.
    ///
    /// Distinguished from the backoff wait by the status: `Reconnecting` means
    /// it intends to try again, `Disconnected` means it has stopped and is
    /// waiting to be asked.
    async fn wait_for_giving_up(rx: &mut mpsc::Receiver<IrcEvent>) -> String {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .expect("the actor should give up")
                .expect("the actor should still be running");
            if let IrcEvent::Status {
                status: ConnectionStatus::Disconnected,
                detail,
            } = event
            {
                return detail.unwrap_or_default();
            }
        }
    }

    /// A connection that has never worked stops asking, rather than retrying a
    /// wrong address every five minutes for the rest of the session.
    #[tokio::test]
    async fn a_connection_that_never_worked_gives_up_and_waits() {
        // Held, not dropped: releasing the handle closes the command channel,
        // which ends the actor and would make this pass for the wrong reason.
        let (_handle, mut rx) = failing_actor();

        let reason = wait_for_giving_up(&mut rx).await;
        assert!(
            !reason.is_empty(),
            "giving up should say why, or the user has nothing to act on"
        );

        // And it must stay silent afterwards. This is the actual complaint:
        // attempts continuing without anybody asking for them.
        assert!(
            !attempts_again(&mut rx, Duration::from_secs(2)).await,
            "it must not keep trying once it has given up"
        );
    }

    /// Giving up must not take the way back with it.
    ///
    /// The actor stays alive on purpose: returning would close the command
    /// channel, and the UI's "Try again" button sends a command down it. A
    /// version of this that exited would look correct and leave the user with
    /// a button that does nothing.
    #[tokio::test]
    async fn giving_up_still_answers_the_retry_button() {
        let (handle, mut rx) = failing_actor();
        wait_for_giving_up(&mut rx).await;

        handle
            .send(ClientCommand::Reconnect)
            .await
            .expect("the actor must still be listening after giving up");

        assert!(
            attempts_again(&mut rx, Duration::from_secs(2)).await,
            "asking by hand should start another attempt"
        );
    }

    /// And it is still possible to close a session that has given up.
    #[tokio::test]
    async fn a_session_that_gave_up_can_still_be_disconnected() {
        let (handle, mut rx) = failing_actor();
        wait_for_giving_up(&mut rx).await;

        handle
            .send(ClientCommand::Disconnect { reason: None })
            .await
            .expect("the actor must still be listening");

        // The actor ends, which closes the event stream.
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "disconnect should end the actor");
    }

    #[tokio::test]
    async fn reconnect_cuts_the_wait_short() {
        let (handle, mut rx) = failing_actor();
        let delay = wait_for_backoff(&mut rx).await;
        assert!(delay >= 1, "the backoff should be at least a second");

        handle
            .send(ClientCommand::Reconnect)
            .await
            .expect("the actor should still be listening");

        // Far inside the announced delay: if this passes, the wait was woken
        // rather than merely having elapsed.
        assert!(
            attempts_again(&mut rx, Duration::from_millis(400)).await,
            "reconnect should start the next attempt immediately"
        );
    }

    #[tokio::test]
    async fn an_ordinary_command_does_not_cut_the_wait_short() {
        // The regression this pairs with: every command used to fall out of
        // the select and drop straight into the next attempt, so typing a
        // message while offline skipped the backoff entirely.
        let (handle, mut rx) = failing_actor();
        let delay = wait_for_backoff(&mut rx).await;
        assert!(delay >= 1);

        handle
            .send(ClientCommand::SendMessage {
                target: "#somewhere".to_owned(),
                text: "anyone there?".to_owned(),
            })
            .await
            .expect("the actor should still be listening");

        assert!(
            !attempts_again(&mut rx, Duration::from_millis(400)).await,
            "a message sent while offline must not trigger a reconnect"
        );
    }

    // ---------------------------------------------------------------------
    // The way out.
    //
    // A listener stands in for the server and another for the proxy, and what
    // is held is which of them gets a connection. Neither ever answers, so the
    // dial stays open and nothing depends on timing.
    // ---------------------------------------------------------------------

    async fn listening() -> (tokio::net::TcpListener, u16) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn socks(port: u16) -> ProxyConfig {
        ProxyConfig {
            host: "127.0.0.1".to_owned(),
            port,
            ..Default::default()
        }
    }

    fn through(port: u16) -> ClientCommand {
        ClientCommand::SetRoute(Route::Open {
            proxy: Some(socks(port)),
            file_proxy: None,
        })
    }

    fn hold() -> ClientCommand {
        ClientCommand::SetRoute(Route::Hold {
            reason: "Tor is starting.".to_owned(),
        })
    }

    async fn dialled(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
        tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .expect("should have been dialled")
            .unwrap()
            .0
    }

    /// Whether nothing dials `listener` for a while.
    async fn left_alone(listener: &tokio::net::TcpListener) -> bool {
        tokio::time::timeout(Duration::from_millis(1500), listener.accept())
            .await
            .is_err()
    }

    /// Whether the far end of `socket` goes away, whatever it says first.
    async fn is_cut(mut socket: tokio::net::TcpStream) -> bool {
        use tokio::io::AsyncReadExt;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut bytes = [0u8; 1024];
            while !matches!(socket.read(&mut bytes).await, Ok(0) | Err(_)) {}
        })
        .await
        .is_ok()
    }

    fn actor_for(
        port: u16,
        proxy: Option<ProxyConfig>,
    ) -> (ConnectionHandle, mpsc::Receiver<IrcEvent>) {
        spawn(ServerConfig {
            host: "127.0.0.1".to_owned(),
            port,
            nickname: "ddirc".to_owned(),
            proxy,
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn a_new_proxy_ends_the_direct_connection_and_is_dialled_instead() {
        let (server, server_port) = listening().await;
        let (proxy, proxy_port) = listening().await;
        let (handle, _rx) = actor_for(server_port, None);
        let direct = dialled(&server).await;

        handle.send(through(proxy_port)).await.unwrap();
        let _tunnel = dialled(&proxy).await;
        assert!(is_cut(direct).await, "the direct connection is still up");
        assert!(left_alone(&server).await, "it went direct again");
    }

    #[tokio::test]
    async fn the_same_route_again_changes_nothing() {
        let (server, _) = listening().await;
        let (proxy, proxy_port) = listening().await;
        let port = server.local_addr().unwrap().port();
        let (handle, _rx) = actor_for(port, Some(socks(proxy_port)));
        let _tunnel = dialled(&proxy).await;

        handle.send(through(proxy_port)).await.unwrap();
        assert!(left_alone(&proxy).await, "it reconnected for nothing");
    }

    #[tokio::test]
    async fn a_held_connection_closes_and_dials_nothing_until_given_a_route() {
        let (server, server_port) = listening().await;
        let (proxy, proxy_port) = listening().await;
        let (handle, mut rx) = actor_for(server_port, None);
        let direct = dialled(&server).await;

        handle.send(hold()).await.unwrap();
        assert_eq!(wait_for_giving_up(&mut rx).await, "Tor is starting.");
        assert!(is_cut(direct).await);

        // The retry button is not permission to go round the proxy.
        handle.send(ClientCommand::Reconnect).await.unwrap();
        assert!(left_alone(&server).await, "held, and it dialled");

        handle.send(through(proxy_port)).await.unwrap();
        let _tunnel = dialled(&proxy).await;
        assert!(left_alone(&server).await);
    }

    #[tokio::test]
    async fn a_new_route_revives_a_connection_that_had_given_up() {
        let (proxy, proxy_port) = listening().await;
        let (handle, mut rx) = failing_actor();
        wait_for_giving_up(&mut rx).await;
        handle.send(through(proxy_port)).await.unwrap();
        let _tunnel = dialled(&proxy).await;
    }

    #[tokio::test]
    async fn an_onion_address_without_a_proxy_is_held_and_not_ended() {
        let (proxy, proxy_port) = listening().await;
        let (handle, mut rx) = spawn(ServerConfig {
            host: "abcdefghij234567.onion".to_owned(),
            port: 6697,
            nickname: "ddirc".to_owned(),
            proxy: Some(socks(proxy_port)),
            ..Default::default()
        });
        let _tunnel = dialled(&proxy).await;
        handle
            .send(ClientCommand::SetRoute(Route::Open {
                proxy: None,
                file_proxy: None,
            }))
            .await
            .unwrap();
        wait_for_giving_up(&mut rx).await;
        handle.send(through(proxy_port)).await.unwrap();
        let _again = dialled(&proxy).await;
    }

    #[tokio::test]
    async fn a_message_typed_while_offline_is_reported_and_not_swallowed() {
        let (handle, mut rx) = failing_actor();
        wait_for_backoff(&mut rx).await;
        handle
            .send(ClientCommand::SendMessage {
                target: "#somewhere".to_owned(),
                text: "anyone there?".to_owned(),
            })
            .await
            .unwrap();
        let said = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = rx.recv().await {
                if let IrcEvent::Error { message, .. } = event {
                    if message.contains("not sent") {
                        return true;
                    }
                }
            }
            false
        })
        .await;
        assert_eq!(said, Ok(true));
    }

    /// One address that never answers must not keep a working one waiting. It did:
    /// for longer than `DIAL_TIMEOUT` on Android, so the server was never reached.
    #[tokio::test(start_paused = true)]
    async fn an_address_that_never_answers_does_not_hold_up_the_next() {
        use irc::client::dial::first;
        use std::io::{Error, ErrorKind};
        // Which attempt, how long it takes, and whether it works.
        async fn attempt(n: u8, millis: u64, works: bool) -> std::io::Result<u8> {
            sleep(Duration::from_millis(millis)).await;
            works
                .then_some(n)
                .ok_or_else(|| Error::new(ErrorKind::ConnectionRefused, n.to_string()))
        }
        let started = tokio::time::Instant::now();
        let dead = 1_000_000;

        let got = first([attempt(1, dead, false), attempt(2, 50, true)]).await;
        assert_eq!(got.expect("the second works"), 2);
        assert!(started.elapsed() < Duration::from_secs(1));

        // A first that is merely slow still has its chance once others are out.
        let got = first([attempt(1, 900, true), attempt(2, dead, false)]).await;
        assert_eq!(got.expect("the first works"), 1);

        // Refused at once is not waited for, and the first refusal is the one told.
        let started = tokio::time::Instant::now();
        let got = first([attempt(1, 0, false), attempt(2, 0, false)]).await;
        assert_eq!(got.expect_err("neither works").to_string(), "1");
        assert!(started.elapsed() < Duration::from_millis(50));

        let none = Vec::<std::future::Ready<std::io::Result<()>>>::new();
        assert!(first(none).await.is_err());
    }

    #[tokio::test]
    async fn disconnect_is_heard_while_still_dialling() {
        let (server, server_port) = listening().await;
        let (handle, mut rx) = actor_for(server_port, None);
        let dialling = dialled(&server).await;
        handle
            .send(ClientCommand::Disconnect { reason: None })
            .await
            .unwrap();
        assert!(is_cut(dialling).await);
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "the actor should have ended");
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_accepts_and_says_nothing_is_not_waited_for_for_ever() {
        let (server, server_port) = listening().await;
        let (_handle, mut rx) = actor_for(server_port, None);
        let _held_open = server.accept().await.unwrap();
        let said = tokio::time::timeout(DIAL_TIMEOUT * 3, async {
            while let Some(event) = rx.recv().await {
                if let IrcEvent::Status {
                    status: ConnectionStatus::Reconnecting { .. },
                    detail,
                } = event
                {
                    return detail.unwrap_or_default();
                }
            }
            String::new()
        })
        .await
        .expect("the dial should have a deadline");
        assert!(said.contains("did not answer"), "{said}");
    }

    #[tokio::test]
    async fn disconnect_still_ends_the_wait() {
        // The loop added around the select must not trap the actor in it.
        let (handle, mut rx) = failing_actor();
        wait_for_backoff(&mut rx).await;

        handle
            .send(ClientCommand::Disconnect { reason: None })
            .await
            .expect("the actor should still be listening");

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = rx.recv().await {
                if matches!(
                    event,
                    IrcEvent::Status {
                        status: ConnectionStatus::Disconnected,
                        ..
                    }
                ) {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(ended, Ok(true), "disconnect should stop the actor");
    }

    #[test]
    fn reconnect_puts_nothing_on_the_wire() {
        // It is an instruction to the actor, not a protocol command. Reaching
        // `queue` at all means it raced the connection coming back up.
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        actor.queue(&mut outgoing, ClientCommand::Reconnect);
        assert!(outgoing.is_empty());
    }

    // ---------------------------------------------------------------------
    // Transcript tests.
    //
    // These drive the real dispatch path with scripted server output, so the
    // whole message-handling layer is covered without a socket. Live testing
    // proved the TLS and registration path, but cannot serve as a regression
    // asset: it needs unfiltered egress and a cooperative server.
    // ---------------------------------------------------------------------

    /// Build an actor with no connection, plus the receiving end of its events.
    fn actor(channels: &[&str]) -> (Actor, mpsc::Receiver<IrcEvent>, VecDeque<Message>) {
        let (tx, rx) = mpsc::channel(256);
        let config = ServerConfig {
            host: "example.test".to_owned(),
            port: ServerConfig::DEFAULT_TLS_PORT,
            nickname: "ddirc".to_owned(),
            channels: channels.iter().map(|c| (*c).to_owned()).collect(),
            ..Default::default()
        };
        (Actor::new(config, tx), rx, VecDeque::new())
    }

    /// Feed one raw server line through the dispatcher.
    fn feed(actor: &mut Actor, outgoing: &mut VecDeque<Message>, raw: &str) {
        let message: Message = raw.parse().expect("transcript line should parse");
        let mut registered = true;
        actor.handle(&message, &mut registered, &AuthOutcome::Anonymous, outgoing);
    }

    fn drain(rx: &mut mpsc::Receiver<IrcEvent>) -> Vec<IrcEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    /// Bring the actor to a joined, populated channel.
    fn joined_channel(actor: &mut Actor, outgoing: &mut VecDeque<Message>) {
        feed(
            actor,
            outgoing,
            ":srv 005 ddirc PREFIX=(qaohv)~&@%+ CHANMODES=beI,k,l,imnpst :are supported",
        );
        feed(actor, outgoing, ":ddirc!u@h JOIN #test");
        feed(
            actor,
            outgoing,
            ":srv 353 ddirc = #test :@alice +bob ddirc carol",
        );
        feed(actor, outgoing, ":srv 366 ddirc #test :End of /NAMES list");
    }

    #[test]
    fn welcome_registers_and_queues_configured_joins() {
        let (mut actor, mut rx, mut outgoing) = actor(&["#rust", "#test"]);
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 001 ddirc :Welcome to the network",
        );

        let events = drain(&mut rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, IrcEvent::Registered { nick, .. } if nick == "ddirc")),
            "expected a Registered event, got {events:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            IrcEvent::Status {
                status: ConnectionStatus::Connected,
                ..
            }
        )));
        assert_eq!(
            outgoing
                .iter()
                .map(|m| m.command.clone())
                .collect::<VecDeque<_>>(),
            VecDeque::from(vec![
                Irc::JOIN("#rust".to_owned(), None, None),
                Irc::JOIN("#test".to_owned(), None, None),
            ])
        );
    }

    #[test]
    fn names_reply_produces_a_member_list_with_prefixes() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);

        let members = drain(&mut rx)
            .iter()
            .rev()
            .find_map(|e| match e {
                IrcEvent::MemberList { members, .. } => Some(members.clone()),
                _ => None,
            })
            .expect("expected a MemberList event");

        // Sorted by privilege, then name.
        let rendered: Vec<(String, Option<String>)> = members
            .iter()
            .map(|m| (m.nick.clone(), m.prefix.clone()))
            .collect();
        assert_eq!(
            rendered,
            vec![
                ("alice".to_owned(), Some("@".to_owned())),
                ("bob".to_owned(), Some("+".to_owned())),
                ("carol".to_owned(), None),
                ("ddirc".to_owned(), None),
            ]
        );
    }

    /// Every `MemberChanged` in `events`, as (previous, the member or `None`).
    fn changes(events: &[IrcEvent]) -> Vec<(String, Option<MemberView>)> {
        events
            .iter()
            .filter_map(|e| match e {
                IrcEvent::MemberChanged {
                    previous, member, ..
                } => Some((previous.clone(), member.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn someone_arriving_is_one_member_rather_than_a_roster() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(&mut actor, &mut outgoing, ":dave!u@h JOIN #test");

        let events = drain(&mut rx);
        let changed = changes(&events);
        assert_eq!(changed.len(), 1, "{events:?}");
        let (previous, member) = &changed[0];
        assert_eq!(previous, "dave");
        let member = member.as_ref().expect("an arrival carries the member");
        assert_eq!(member.nick, "dave");
        assert!(!member.away);
        // The roster is 883 people in a real channel; it is not sent because
        // one of them arrived.
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, IrcEvent::MemberList { .. })),
            "{events:?}"
        );
    }

    #[test]
    fn leaving_removes_exactly_one_row_and_quitting_removes_it_everywhere() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        feed(&mut actor, &mut outgoing, ":ddirc!u@h JOIN #second");
        feed(&mut actor, &mut outgoing, ":alice!u@h JOIN #second");
        drain(&mut rx);

        feed(&mut actor, &mut outgoing, ":bob!u@h PART #test");
        let changed = changes(&drain(&mut rx));
        assert_eq!(changed, vec![("bob".to_owned(), None)]);

        // A quit is the same shape, once per channel they shared with us.
        feed(&mut actor, &mut outgoing, ":alice!u@h QUIT :Ping timeout");
        let changed = changes(&drain(&mut rx));
        assert_eq!(changed.len(), 2, "{changed:?}");
        assert!(changed
            .iter()
            .all(|(prev, m)| prev == "alice" && m.is_none()));
    }

    #[test]
    fn a_kick_is_a_departure_that_says_who_and_why() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h KICK #test bob :too loud",
        );

        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                IrcEvent::Parted { channel, nick, is_self: false, reason }
                    if channel == "#test"
                        && nick == "bob"
                        && reason.as_deref() == Some("kicked by alice: too loud")
            )),
            "{events:?}"
        );
        assert_eq!(changes(&events), vec![("bob".to_owned(), None)]);

        // Being kicked is leaving, for us too: the room is no longer ours.
        feed(&mut actor, &mut outgoing, ":alice!u@h KICK #test ddirc");
        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                IrcEvent::Parted { is_self: true, reason, .. }
                    if reason.as_deref() == Some("kicked by alice")
            )),
            "{events:?}"
        );
    }

    #[test]
    fn a_configured_channel_is_joined_with_its_password() {
        let (tx, _rx) = mpsc::channel(256);
        let config = ServerConfig {
            nickname: "ddirc".to_owned(),
            channels: vec!["#Secret".to_owned(), "#open".to_owned()],
            channel_keys: HashMap::from([(
                "#secret".to_owned(),
                Zeroizing::new("letmein".to_owned()),
            )]),
            ..Default::default()
        };
        assert!(!format!("{config:?}").contains("letmein"));
        let mut actor = Actor::new(config, tx);
        let mut outgoing = VecDeque::new();
        feed(&mut actor, &mut outgoing, ":srv 001 ddirc :Welcome");
        let joins: Vec<_> = outgoing
            .into_iter()
            .filter_map(|m| match m.command {
                Irc::JOIN(channel, key, _) => Some((channel, key)),
                _ => None,
            })
            .collect();
        assert_eq!(
            joins,
            [
                ("#Secret".to_owned(), Some("letmein".to_owned())),
                ("#open".to_owned(), None)
            ]
        );
    }

    #[test]
    fn an_invitation_is_passed_on_and_not_followed() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(&mut actor, &mut outgoing, ":alice!u@h INVITE ddirc #secret");
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [IrcEvent::Invited { channel, by }] if channel == "#secret" && by == "alice"
        ));
        assert!(outgoing.is_empty());

        // About somebody else, not a channel, and two channels in one.
        for line in [
            ":alice!u@h INVITE bob #secret",
            ":alice!u@h INVITE ddirc bob",
            ":alice!u@h INVITE ddirc #a,#b",
            // Reads as something other than what it is.
            ":alice!u@h INVITE ddirc #\u{202e}terces",
            ":alice!u@h INVITE ddirc #sec\u{200b}ret",
            ":ali\u{2066}ce!u@h INVITE ddirc #secret",
        ] {
            feed(&mut actor, &mut outgoing, line);
            assert!(drain(&mut rx).is_empty(), "{line}");
        }
    }

    fn asked_for_nicks(outgoing: &mut VecDeque<Message>) -> Vec<String> {
        outgoing
            .drain(..)
            .filter_map(|m| match m.command {
                Irc::NICK(nick) => Some(nick),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_nick_we_wanted_is_taken_back_when_it_is_free() {
        for freed in [":DDirc!u@h QUIT :Ping timeout", ":ddirc!u@h NICK other"] {
            let (mut actor, _rx, mut outgoing) = actor(&[]);
            actor.nicks_tried = 1;
            feed(&mut actor, &mut outgoing, ":srv 001 ddirc_ :Welcome");
            feed(&mut actor, &mut outgoing, ":alice!u@h QUIT :bye");
            assert!(asked_for_nicks(&mut outgoing).is_empty());
            feed(&mut actor, &mut outgoing, freed);
            assert_eq!(asked_for_nicks(&mut outgoing), ["ddirc"], "{freed}");
            // Once.
            feed(&mut actor, &mut outgoing, freed);
            assert!(asked_for_nicks(&mut outgoing).is_empty());
        }
    }

    #[test]
    fn a_nick_chosen_since_is_kept() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        actor.nicks_tried = 1;
        feed(&mut actor, &mut outgoing, ":srv 001 ddirc_ :Welcome");
        actor.queue(&mut outgoing, ClientCommand::SetNick("newname".to_owned()));
        outgoing.clear();
        feed(&mut actor, &mut outgoing, ":ddirc!u@h QUIT :bye");
        assert!(asked_for_nicks(&mut outgoing).is_empty());
    }

    #[test]
    fn a_rename_names_the_row_it_replaces() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(&mut actor, &mut outgoing, ":alice!u@h NICK alicia");

        let changed = changes(&drain(&mut rx));
        assert_eq!(changed.len(), 1, "{changed:?}");
        let (previous, member) = &changed[0];
        // The old nick is what the UI has the row filed under; the new one is
        // what goes in its place, at whatever position it now sorts to.
        assert_eq!(previous, "alice");
        let member = member.as_ref().expect("a rename carries the member");
        assert_eq!(member.nick, "alicia");
        assert_eq!(member.prefix.as_deref(), Some("@"), "privileges follow");
    }

    #[test]
    fn a_departure_is_identified_by_the_spelling_the_roster_holds() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        // `NAMES` said `bob`; the PART prefix shouts it. Same person under
        // every casemapping, and the UI only knows the first spelling.
        feed(&mut actor, &mut outgoing, ":BOB!u@h PART #test");

        let changed = changes(&drain(&mut rx));
        assert_eq!(changed, vec![("bob".to_owned(), None)]);
    }

    #[test]
    fn away_reaches_every_channel_shared_with_the_person_who_went_away() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        feed(&mut actor, &mut outgoing, ":ddirc!u@h JOIN #second");
        feed(&mut actor, &mut outgoing, ":alice!u@h JOIN #second");
        drain(&mut rx);

        feed(&mut actor, &mut outgoing, ":alice!u@h AWAY :making tea");
        let changed = changes(&drain(&mut rx));
        assert_eq!(changed.len(), 2, "{changed:?}");
        assert!(changed
            .iter()
            .all(|(prev, m)| prev == "alice" && m.as_ref().is_some_and(|m| m.away)));

        // Back again, and told once more. A repeat of a state already held is
        // not news and is not sent — servers re-announce on reconnects.
        feed(&mut actor, &mut outgoing, ":alice!u@h AWAY");
        let changed = changes(&drain(&mut rx));
        assert_eq!(changed.len(), 2, "{changed:?}");
        assert!(changed
            .iter()
            .all(|(_, m)| m.as_ref().is_some_and(|m| !m.away)));

        feed(&mut actor, &mut outgoing, ":alice!u@h AWAY");
        assert!(changes(&drain(&mut rx)).is_empty(), "nothing changed");
    }

    #[test]
    fn the_sort_key_orders_a_roster_the_way_the_core_does() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);

        let members = drain(&mut rx)
            .iter()
            .rev()
            .find_map(|e| match e {
                IrcEvent::MemberList { members, .. } => Some(members.clone()),
                _ => None,
            })
            .expect("expected a MemberList event");

        // The whole point of carrying the key: sorting by it alone reproduces
        // the order, so the UI can place one arrival without a second copy of
        // the rule that produced this list.
        let mut by_key = members.clone();
        by_key.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
        assert_eq!(by_key, members);
        assert!(members.iter().all(|m| !m.sort_key.is_empty()));
    }

    #[test]
    fn channel_message_is_sanitised_and_attributed() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        // Bold formatting plus an embedded control character.
        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG #test :\u{02}hi\u{02} there\u{07}",
        );

        let message = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .expect("expected a Message event");

        assert_eq!(message.sender, "alice");
        assert_eq!(
            message.sender_prefix.as_deref(),
            Some("@"),
            "op prefix carried"
        );
        assert_eq!(message.target, Target::Channel("#test".to_owned()));
        assert!(!message.is_self && !message.is_action && !message.is_notice);

        let text: String = message.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "hi there", "control character stripped");
        assert!(
            message.spans.iter().any(|s| s.style.bold),
            "bold kept as style"
        );
    }

    #[test]
    fn mentions_are_flagged_but_never_for_our_own_messages() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG #test :ddirc: ping",
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG #test :ddircular saw",
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":ddirc!u@h PRIVMSG #test :ddirc said ddirc",
        );

        let flags: Vec<bool> = drain(&mut rx)
            .iter()
            .filter_map(|e| match e {
                IrcEvent::Message(m) => Some(m.is_mention),
                _ => None,
            })
            .collect();
        assert_eq!(
            flags,
            vec![true, false, false],
            "word-boundary mention, substring, then self-message"
        );
    }

    #[test]
    fn private_message_is_attributed_to_the_sender_not_ourselves() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(&mut actor, &mut outgoing, ":alice!u@h PRIVMSG ddirc :psst");

        let message = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .expect("expected a Message event");
        // The conversation is with alice, not with ourselves.
        assert_eq!(message.target, Target::Direct("alice".to_owned()));
    }

    #[test]
    fn a_dcc_offer_is_reported_and_never_answered() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG #test :\u{01}DCC SEND cat.jpg 2130706433 5001 4096\u{01}",
        );

        let events = drain(&mut rx);
        let offered = events
            .iter()
            .find_map(|e| match e {
                IrcEvent::FileOffered {
                    channel,
                    from,
                    offer,
                    ..
                } => Some((channel, from, offer)),
                _ => None,
            })
            .expect("expected a FileOffered event");

        assert_eq!(offered.0, "#test");
        assert_eq!(offered.1, "alice");
        assert_eq!(offered.2.filename, "cat.jpg");
        assert_eq!(offered.2.port, Some(5001));

        // The whole point: nothing was sent back, and no connection was made.
        // An offer is reported so the user can decide, not acted on.
        assert!(outgoing.is_empty(), "no reply was queued");
        // And it is not chat, so it does not appear as something someone said.
        assert!(
            !events.iter().any(|e| matches!(e, IrcEvent::Message(_))),
            "a DCC offer is not a chat line"
        );
    }

    #[test]
    fn a_dcc_offer_in_a_direct_message_belongs_to_the_sender() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC SEND f 1 2 3\u{01}",
        );

        let channel = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::FileOffered { channel, .. } => Some(channel),
                _ => None,
            })
            .expect("expected a FileOffered event");
        // Shown in the conversation with alice, not one named after us.
        assert_eq!(channel, "alice");
    }

    // ---- Resuming a file ------------------------------------------------

    /// A file we are "serving" to [`target`] on [`port`], held the way
    /// `send_file` holds one. The returned handle stands in for the serving
    /// task: while it is alive the transfer is, and dropping it ends it.
    fn serving(actor: &mut Actor, target: &str, port: u16, size: u64) -> Arc<AtomicU64> {
        let offset = Arc::new(AtomicU64::new(0));
        actor.transfers.serving.insert(
            port,
            Serving {
                target: target.to_owned(),
                filename: "cat.jpg".to_owned(),
                size,
                offset: Arc::clone(&offset),
            },
        );
        offset
    }

    fn sent_texts(outgoing: &VecDeque<Message>) -> Vec<String> {
        outgoing
            .iter()
            .filter_map(|m| match &m.command {
                Irc::PRIVMSG(to, text) => Some(format!("{to} {text}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_resume_for_a_file_we_are_serving_is_accepted_and_moves_the_start() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let offset = serving(&mut actor, "alice", 5001, 1000);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 400\u{01}",
        );

        assert_eq!(
            sent_texts(&outgoing),
            vec!["alice \u{01}DCC ACCEPT cat.jpg 5001 400\u{01}".to_owned()]
        );
        assert_eq!(offset.load(Ordering::Acquire), 400);
    }

    #[test]
    fn a_name_with_spaces_is_quoted_in_the_answer() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let offset = serving(&mut actor, "alice", 5001, 1000);
        actor.transfers.serving.get_mut(&5001).unwrap().filename = "my cat.jpg".to_owned();

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME \"my cat.jpg\" 5001 10\u{01}",
        );

        assert_eq!(
            sent_texts(&outgoing),
            vec!["alice \u{01}DCC ACCEPT \"my cat.jpg\" 5001 10\u{01}".to_owned()]
        );
        assert_eq!(offset.load(Ordering::Acquire), 10);
    }

    #[test]
    fn a_resume_nobody_could_mean_is_not_answered() {
        // Every way a request can fail to be about the offer we made. Each one
        // is dropped without a word, like any other CTCP we do not act on.
        for (label, raw) in [
            (
                "the wrong person",
                ":bob!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 400\u{01}",
            ),
            (
                "a port we are not serving",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5002 400\u{01}",
            ),
            (
                "a different file",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME dog.jpg 5001 400\u{01}",
            ),
            (
                "a start of nothing",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 0\u{01}",
            ),
            (
                "a start at the very end",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 1000\u{01}",
            ),
            (
                "a start past the end",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 99999\u{01}",
            ),
            (
                "the passive form",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 0 400 7\u{01}",
            ),
            (
                "a notice",
                ":alice!u@h NOTICE ddirc :\u{01}DCC RESUME cat.jpg 5001 400\u{01}",
            ),
            (
                "a channel",
                ":alice!u@h PRIVMSG #test :\u{01}DCC RESUME cat.jpg 5001 400\u{01}",
            ),
        ] {
            let (mut actor, _rx, mut outgoing) = actor(&["#test"]);
            let offset = serving(&mut actor, "alice", 5001, 1000);
            feed(&mut actor, &mut outgoing, raw);
            assert!(outgoing.is_empty(), "{label}: something was sent");
            assert_eq!(
                offset.load(Ordering::Acquire),
                0,
                "{label}: the start moved"
            );
        }
    }

    #[test]
    fn a_resume_for_a_transfer_that_is_over_is_not_answered() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let offset = serving(&mut actor, "alice", 5001, 1000);
        // The serving task finished: its share of the offset is gone.
        drop(offset);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 400\u{01}",
        );

        assert!(outgoing.is_empty());
        assert!(actor.transfers.serving.is_empty(), "and it is forgotten");
    }

    #[test]
    fn a_channel_offer_cannot_be_resumed() {
        // One offer, one listener, one offset: if any member of the channel
        // could move it, whoever asked last would decide where somebody else's
        // download starts.
        let (mut actor, _rx, mut outgoing) = actor(&["#test"]);
        let offset = serving(&mut actor, "#test", 5001, 1000);

        feed(
            &mut actor,
            &mut outgoing,
            ":carol!u@h PRIVMSG ddirc :\u{01}DCC RESUME cat.jpg 5001 250\u{01}",
        );

        assert!(outgoing.is_empty());
        assert_eq!(offset.load(Ordering::Acquire), 0);
    }

    fn awaiting(actor: &mut Actor, from: &str, port: u16) -> oneshot::Receiver<u64> {
        let (reply, answer) = oneshot::channel();
        actor.transfers.resumes.insert(
            (from.to_ascii_lowercase(), port),
            AwaitedResume {
                filename: "cat.jpg".to_owned(),
                reply,
            },
        );
        answer
    }

    #[test]
    fn an_accept_we_were_waiting_for_reaches_the_download() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let mut answer = awaiting(&mut actor, "Alice", 5001);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC ACCEPT cat.jpg 5001 400\u{01}",
        );

        assert_eq!(answer.try_recv().unwrap(), 400);
        assert!(actor.transfers.resumes.is_empty(), "answered once");
        assert!(outgoing.is_empty(), "an ACCEPT is never itself answered");
    }

    #[test]
    fn an_accept_nobody_asked_for_is_ignored() {
        for (label, raw) in [
            (
                "from someone else",
                ":bob!u@h PRIVMSG ddirc :\u{01}DCC ACCEPT cat.jpg 5001 400\u{01}",
            ),
            (
                "for another port",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC ACCEPT cat.jpg 5002 400\u{01}",
            ),
            (
                "for another file",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC ACCEPT dog.jpg 5001 400\u{01}",
            ),
            (
                "in a notice",
                ":alice!u@h NOTICE ddirc :\u{01}DCC ACCEPT cat.jpg 5001 400\u{01}",
            ),
            (
                "the passive form",
                ":alice!u@h PRIVMSG ddirc :\u{01}DCC ACCEPT cat.jpg 0 400 7\u{01}",
            ),
        ] {
            let (mut actor, _rx, mut outgoing) = actor(&[]);
            let mut answer = awaiting(&mut actor, "alice", 5001);
            feed(&mut actor, &mut outgoing, raw);
            assert!(answer.try_recv().is_err(), "{label}: it was delivered");
            assert_eq!(actor.transfers.resumes.len(), 1, "{label}: still waiting");
        }

        // And one with nothing waiting at all is simply nothing.
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC ACCEPT cat.jpg 5001 400\u{01}",
        );
        assert!(outgoing.is_empty());
        assert!(drain(&mut rx).is_empty());
    }

    fn offer_for(name: &str, port: Option<u16>, size: Option<u64>) -> DccOffer {
        DccOffer {
            filename: name.to_owned(),
            addr: port.map(|_| "127.0.0.1".parse().unwrap()),
            port,
            size,
            token: port.is_none().then_some(7),
        }
    }

    fn inbox_with_partial(name: &str, bytes: usize) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // One directory per call. Tests run on parallel threads of one process, and
        // several of them offer the same file name: with a path made of the process
        // and the name alone, each one's `remove_dir_all` above deleted the folder
        // another was about to write its partial file into, and whichever lost the
        // race failed with a missing directory or a partial file that "was not worth
        // resuming". It showed up now and then, locally and in CI.
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ddirc-resume-{}-{}-{}",
            std::process::id(),
            CALLS.fetch_add(1, Ordering::Relaxed),
            name.replace(['.', ' '], "_")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if bytes > 0 {
            std::fs::write(dir.join(format!("{name}.part")), vec![1u8; bytes]).unwrap();
            std::fs::write(
                dir.join(format!("{name}.part.from")),
                "ddirc-partial 1\nfrom=alice\nsize=1000\n",
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn unanswered_offers_do_not_pile_up_without_limit() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let total = MAX_PENDING_OFFERS + 50;
        for i in 0..total {
            feed(
                &mut actor,
                &mut outgoing,
                &format!(":a!a@h PRIVMSG ddirc :\u{01}DCC SEND f{i} 1 5000 10\u{01}"),
            );
            // After every one, not only at the end: below the limit nothing is
            // dropped, at it the count stops, and past it each new offer takes
            // exactly one place. A cap that is off by one, or that only starts
            // working after a while, shows here and not in a single final check.
            assert_eq!(
                actor.transfers.offers.len(),
                (i + 1).min(MAX_PENDING_OFFERS),
                "after offer {i}"
            );
        }

        // Ids count up from 1, so what is kept is exactly the newest run of them:
        // not merely some recent ones, and nothing older.
        let mut kept: Vec<u64> = actor.transfers.offers.keys().copied().collect();
        kept.sort_unstable();
        let newest = u64::try_from(total).unwrap();
        let oldest_kept = newest - u64::try_from(MAX_PENDING_OFFERS).unwrap() + 1;
        assert_eq!(kept, (oldest_kept..=newest).collect::<Vec<_>>());
    }

    /// Everything a codec makes of some bytes from the wire.
    fn decoded(bytes: &[u8]) -> Vec<Message> {
        use irc::proto::IrcCodec;
        use tokio_util::bytes::BytesMut;
        use tokio_util::codec::Decoder;
        let mut codec = IrcCodec::new("utf-8").unwrap();
        let mut buffer = BytesMut::from(bytes);
        std::iter::from_fn(|| {
            codec
                .decode(&mut buffer)
                .expect("must not end the connection")
        })
        .collect()
    }

    #[test]
    fn a_message_in_another_encoding_does_not_end_the_connection() {
        let messages = decoded(b":a!b@c PRIVMSG #test :caf\xe9\r\nPING :x\r\n");
        assert_eq!(messages.len(), 2);
        assert!(
            matches!(&messages[0].command, Irc::PRIVMSG(_, text) if text == "caf\u{fffd}"),
            "{:?}",
            messages[0]
        );
    }

    #[test]
    fn a_line_that_is_not_a_message_is_passed_over() {
        let messages = decoded(b":srv :nonsense\r\nPING :x\r\n");
        assert!(matches!(&messages[..], [ping] if matches!(ping.command, Irc::PING(..))));
    }

    #[test]
    fn a_refused_nick_is_left_for_us_to_deal_with() {
        for code in ["432", "433"] {
            let message = &decoded(format!(":s {code} me taken :In use.\r\n").as_bytes())[0];
            assert!(matches!(&message.command, Irc::Raw(c, _) if c == code));
            assert_eq!(
                refused_nick(&message.command).as_deref(),
                Some("taken: In use.")
            );
        }
        // Said about a channel, 437 is no business of the nick's.
        let message = &decoded(b":s 437 me #chan :Unavailable\r\n")[0];
        assert_eq!(refused_nick(&message.command), None);
    }

    #[test]
    fn a_long_message_fits_the_line_the_server_will_pass_on() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let target = "#".to_owned() + &"c".repeat(49);
        for text in ["سلام ".repeat(200), "世".repeat(500), "a".repeat(900)] {
            for is_action in [false, true] {
                outgoing.clear();
                let command = if is_action {
                    ClientCommand::SendAction {
                        target: target.clone(),
                        text: text.clone(),
                    }
                } else {
                    ClientCommand::SendMessage {
                        target: target.clone(),
                        text: text.clone(),
                    }
                };
                actor.queue(&mut outgoing, command);
                let mut whole = String::new();
                for message in &outgoing {
                    let relayed = format!(":ddirc!{}@{} {message}", "u".repeat(10), "h".repeat(63));
                    assert!(relayed.len() <= MAX_LINE, "{} bytes", relayed.len());
                    let Irc::PRIVMSG(_, body) = &message.command else {
                        panic!("{message:?}");
                    };
                    whole += body.trim_matches('\u{01}').trim_start_matches("ACTION ");
                }
                assert_eq!(whole.trim_end(), text.trim_end(), "nothing is lost");
            }
        }
    }

    /// The channels a reconnect would ask for, with their keys.
    fn rejoined(actor: &mut Actor) -> Vec<(String, Option<String>)> {
        let mut outgoing = VecDeque::new();
        actor.after_connection(&mut outgoing, &mut Backoff::default());
        actor.session = Session::new("ddirc");
        actor.on_registered(&AuthOutcome::Anonymous, &mut outgoing);
        outgoing
            .into_iter()
            .filter_map(|m| match m.command {
                Irc::JOIN(channel, key, _) => Some((channel, key)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_reconnect_returns_to_the_channels_it_was_really_in() {
        let (mut actor, _rx, mut outgoing) = actor(&["#saved", "#left", "#kicked"]);
        for channel in ["#saved", "#left", "#kicked"] {
            feed(
                &mut actor,
                &mut outgoing,
                &format!(":ddirc!u@h JOIN {channel}"),
            );
        }
        actor.queue(
            &mut outgoing,
            ClientCommand::Join {
                channel: "#Secret".to_owned(),
                key: Some("hunter2".to_owned()),
            },
        );
        // Asked for, and refused: not somewhere to come back to.
        actor.queue(
            &mut outgoing,
            ClientCommand::Join {
                channel: "#never".to_owned(),
                key: None,
            },
        );
        feed(&mut actor, &mut outgoing, ":ddirc!u@h JOIN #secret");
        feed(&mut actor, &mut outgoing, ":ddirc!u@h PART #left");
        feed(&mut actor, &mut outgoing, ":op!u@h KICK #kicked ddirc :out");

        assert_eq!(
            rejoined(&mut actor),
            vec![
                ("#saved".to_owned(), None),
                ("#secret".to_owned(), Some("hunter2".to_owned())),
            ]
        );
    }

    #[test]
    fn a_channel_not_reached_yet_is_still_asked_for() {
        let (mut actor, _rx, _) = actor(&["#saved"]);
        assert_eq!(rejoined(&mut actor), vec![("#saved".to_owned(), None)]);
    }

    #[test]
    fn a_connection_that_did_not_last_is_not_forgiven() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let mut backoff = Backoff::default();
        backoff.next_delay();
        feed(&mut actor, &mut outgoing, ":srv 001 ddirc :Welcome");
        actor.after_connection(&mut outgoing, &mut backoff);
        assert_eq!(backoff.attempt(), 1, "welcomed and dropped");

        actor.welcomed = Instant::now().checked_sub(STABLE_AFTER);
        actor.after_connection(&mut outgoing, &mut backoff);
        assert_eq!(backoff.attempt(), 0);
    }

    #[test]
    fn lines_that_never_left_are_reported() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        actor.queue(
            &mut outgoing,
            ClientCommand::SendMessage {
                target: "#test".to_owned(),
                text: "one\ntwo".to_owned(),
            },
        );
        drain(&mut rx);
        actor.after_connection(&mut outgoing, &mut Backoff::default());
        assert!(drain(&mut rx).iter().any(
            |e| matches!(e, IrcEvent::Error { message, .. } if message.contains("last 2 lines"))
        ));
        // Nothing waiting, nothing to say.
        actor.after_connection(&mut outgoing, &mut Backoff::default());
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn a_channel_list_does_not_outlive_its_connection_or_a_refusal() {
        for end in ["dropped", "263"] {
            let (mut actor, mut rx, mut outgoing) = actor(&[]);
            actor.queue(&mut outgoing, ClientCommand::ListChannels);
            if end == "263" {
                feed(&mut actor, &mut outgoing, ":srv 263 ddirc LIST :Try later");
            } else {
                actor.after_connection(&mut outgoing, &mut Backoff::default());
            }
            assert!(
                drain(&mut rx)
                    .iter()
                    .any(|e| matches!(e, IrcEvent::ChannelList { done: true, .. })),
                "{end}"
            );
            outgoing.clear();
            actor.queue(&mut outgoing, ClientCommand::ListChannels);
            assert_eq!(outgoing.len(), 1, "it can be asked for again");
        }
    }

    #[test]
    fn who_is_where_is_not_a_flood_and_all_else_can_be() {
        let state = |raw: &str| is_state(&raw.parse::<Message>().unwrap().command, false);
        for line in [
            ":a!b@c QUIT :*.net *.split",
            ":a!b@c JOIN #x",
            ":a!b@c PART #x",
            ":a!b@c NICK d",
            ":a!b@c KICK #x d",
            ":a!b@c MODE #x +o d",
            ":srv 353 me = #x :a b",
        ] {
            assert!(state(line), "{line}");
        }
        for line in [
            ":a!b@c PRIVMSG #x :hi",
            ":a!b@c NOTICE #x :hi",
            ":srv 404 me #x :Cannot send to channel",
            ":srv 319 me bob :#a #b #c",
            ":srv 322 me #a 1 :t",
            ":srv 999 me :whatever",
        ] {
            assert!(!state(line), "{line}");
        }
        let list = ":srv 322 me #a 1 :t".parse::<Message>().unwrap();
        assert!(is_state(&list.command, true), "asked for");
    }

    #[test]
    fn a_topic_for_a_channel_we_are_not_in_is_nothing() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        // Each would otherwise open a conversation, without limit.
        feed(&mut actor, &mut outgoing, ":a!b@c TOPIC #elsewhere :hello");
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 332 ddirc #elsewhere :hello",
        );
        assert!(drain(&mut rx).is_empty());
    }

    #[test]
    fn a_whois_answer_has_an_end() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        actor.queue(
            &mut outgoing,
            ClientCommand::Whois {
                nick: "bob".to_owned(),
            },
        );
        for n in 0..1000 {
            feed(
                &mut actor,
                &mut outgoing,
                &format!(":srv 319 ddirc bob :#a{n} #b{n}"),
            );
        }
        feed(&mut actor, &mut outgoing, ":srv 318 ddirc bob :End");
        let channels = drain(&mut rx).into_iter().find_map(|e| match e {
            IrcEvent::Whois(whois) => Some(whois.channels.len()),
            _ => None,
        });
        assert_eq!(channels, Some(MAX_REMEMBERED_CHANNELS));
    }

    #[test]
    fn a_roster_the_ui_missed_part_of_is_sent_again() {
        let (tx, mut rx) = mpsc::channel(8);
        let (mut actor, _, mut outgoing) = actor(&[]);
        actor.events = tx;
        joined_channel(&mut actor, &mut outgoing);
        for n in 0..20 {
            feed(&mut actor, &mut outgoing, &format!(":n{n}!u@h JOIN #test"));
        }
        // Still full: nothing can be said yet, and the count is kept.
        actor.report_drops();
        drain(&mut rx);
        actor.report_drops();
        let events = drain(&mut rx);
        assert!(events
            .iter()
            .any(|e| matches!(e, IrcEvent::MessagesDropped { count, .. } if *count > 0)));
        assert!(events.iter().any(|e| matches!(
            e,
            IrcEvent::MemberList { members, .. } if members.len() > 20
        )));
    }

    #[test]
    fn the_word_action_is_only_a_word() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(
            &mut actor,
            &mut outgoing,
            ":a!b@c PRIVMSG #x :ACTION stations",
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":a!b@c PRIVMSG #x :\u{01}ACTION waves\u{01}",
        );
        let said: Vec<_> = drain(&mut rx)
            .into_iter()
            .filter_map(|e| match e {
                IrcEvent::Message(m) => Some((m.is_action, m.spans[0].text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            said,
            vec![
                (false, "ACTION stations".to_owned()),
                (true, "waves".to_owned())
            ]
        );
    }

    #[test]
    fn small_things_arrive_whole() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        // Our own name changes with no channel to show it in.
        feed(&mut actor, &mut outgoing, ":ddirc!u@h NICK other");
        assert!(drain(&mut rx).iter().any(
            |e| matches!(e, IrcEvent::NickChanged { is_self: true, new, .. } if new == "other")
        ));
        feed(&mut actor, &mut outgoing, ":other!u@h NICK ddirc");

        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);
        // A message to the operators belongs in the channel, and a name in bold
        // is still a name.
        feed(
            &mut actor,
            &mut outgoing,
            ":a!b@c PRIVMSG @#test :dd\u{02}irc\u{02}: hi",
        );
        // Which channel would not have us.
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 473 ddirc #shut :Cannot join channel (+i)",
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 475 ddirc #locked :Cannot join channel (+k)",
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 422 ddirc :MOTD File is missing",
        );
        let events = drain(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e,
            IrcEvent::Message(m) if m.is_mention && m.target.name() == "#test"
        )));
        let errors: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                IrcEvent::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            errors,
            vec![
                "#shut: Cannot join channel (+i)",
                "#locked: This channel needs its password: /join #channel password",
            ]
        );
    }

    #[test]
    fn a_line_with_no_end_is_refused_rather_than_held() {
        use irc::proto::IrcCodec;
        use tokio_util::bytes::BytesMut;
        use tokio_util::codec::Decoder;

        // The whole of the memory attack: bytes and never a newline. Fed the way
        // a socket would, so the codec has to stop on its own partway.
        let mut codec = IrcCodec::new("utf-8").unwrap();
        let mut buffer = BytesMut::new();
        let mut refused = false;
        for _ in 0..128 {
            buffer.extend_from_slice(&[b'x'; 8 * 1024]);
            if codec.decode(&mut buffer).is_err() {
                refused = true;
                break;
            }
        }
        assert!(refused, "held a megabyte waiting for a newline");
        assert!(buffer.len() < 64 * 1024, "held {} bytes", buffer.len());

        // The same length with an ending on it is no better.
        let mut codec = IrcCodec::new("utf-8").unwrap();
        let mut buffer = BytesMut::from(format!("{}\r\n", "x".repeat(32 * 1024)).as_str());
        assert!(codec.decode(&mut buffer).is_err());
    }

    #[test]
    fn the_longest_legal_line_still_arrives() {
        use irc::proto::IrcCodec;
        use tokio_util::bytes::BytesMut;
        use tokio_util::codec::Decoder;

        // 8191 bytes of tags and 512 of message, which is what IRCv3 allows.
        let line = format!(
            "@tag={} :alice!a@host PRIVMSG #chat :{}\r\n",
            "t".repeat(8180),
            "m".repeat(460)
        );
        let mut codec = IrcCodec::new("utf-8").unwrap();
        let mut buffer = BytesMut::from(line.as_str());
        let message = codec.decode(&mut buffer).unwrap();
        assert!(message.is_some());
    }

    #[tokio::test]
    async fn accepting_an_offer_aimed_at_this_machine_is_refused_and_says_nothing() {
        // The actor's server is `example.test`, so loopback cannot be the sender.
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        let dir = inbox_with_partial("cat.jpg", 400);
        let mut offer = offer_for("cat.jpg", Some(5001), Some(1000));
        offer.addr = Some(std::net::IpAddr::from([127, 0, 0, 1]));
        actor.transfers.offers.insert(
            1,
            PendingOffer {
                channel: "#chat".to_owned(),
                from: "alice".to_owned(),
                offer,
            },
        );

        actor
            .accept_file(&mut outgoing, 1, dir.to_string_lossy().into_owned())
            .await;

        // The sender hears nothing, not even the resume request the partial file
        // would otherwise have prompted.
        assert!(outgoing.is_empty());
        assert!(actor.transfers.running.is_empty());
        match rx.try_recv() {
            Ok(IrcEvent::FileTransferEnded { id, error, .. }) => {
                assert_eq!(id, 1);
                assert!(error.unwrap().contains("Nothing was dialled"));
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn accepting_an_offer_with_a_partial_file_asks_the_sender_to_carry_on() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let dir = inbox_with_partial("cat.jpg", 400);

        let asked = actor
            .ask_to_resume(
                &mut outgoing,
                "Alice",
                &offer_for("cat.jpg", Some(5001), Some(1000)),
                &dir,
            )
            .await;

        let (_answer, wanted) = asked.expect("a partial file should be worth resuming");
        assert_eq!(wanted, 400);
        assert_eq!(
            sent_texts(&outgoing),
            vec!["Alice \u{01}DCC RESUME cat.jpg 5001 400\u{01}".to_owned()]
        );
        assert!(actor
            .transfers
            .resumes
            .contains_key(&("alice".to_owned(), 5001)));
    }

    #[tokio::test]
    async fn there_is_nothing_to_ask_when_nothing_is_worth_resuming() {
        for (label, partial, offer) in [
            (
                "no partial file",
                0usize,
                offer_for("a.bin", Some(5001), Some(1000)),
            ),
            (
                "a partial as large as the file",
                1000,
                offer_for("b.bin", Some(5001), Some(1000)),
            ),
            (
                "a partial larger than the file",
                2000,
                offer_for("c.bin", Some(5001), Some(1000)),
            ),
            (
                "an offer with no size",
                400,
                offer_for("d.bin", Some(5001), None),
            ),
            ("a reverse offer", 400, offer_for("e.bin", None, Some(1000))),
        ] {
            let (mut actor, _rx, mut outgoing) = actor(&[]);
            let dir = inbox_with_partial(&offer.filename, partial);
            let asked = actor
                .ask_to_resume(&mut outgoing, "alice", &offer, &dir)
                .await;
            assert!(asked.is_none(), "{label}: asked anyway");
            assert!(outgoing.is_empty(), "{label}: something was sent");
            assert!(
                actor.transfers.resumes.is_empty(),
                "{label}: waiting anyway"
            );
        }
    }

    #[tokio::test]
    async fn a_partial_file_somebody_else_started_is_not_asked_about() {
        // The partial belongs to alice's offer of exactly 1000 bytes. Asking a
        // different person for "the rest" of it, or asking for the rest of a
        // file of a different size, would splice two files together.
        for (label, from, offer) in [
            (
                "another sender",
                "mallory",
                offer_for("g.bin", Some(5001), Some(1000)),
            ),
            (
                "the same sender, a different size",
                "alice",
                offer_for("h.bin", Some(5001), Some(2000)),
            ),
        ] {
            let (mut actor, _rx, mut outgoing) = actor(&[]);
            let dir = inbox_with_partial(&offer.filename, 400);
            let asked = actor.ask_to_resume(&mut outgoing, from, &offer, &dir).await;
            assert!(asked.is_none(), "{label}: asked anyway");
            assert!(outgoing.is_empty(), "{label}: something was sent");
        }
    }

    #[tokio::test]
    async fn the_same_person_in_another_case_is_still_the_same_person() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        let dir = inbox_with_partial("i.bin", 400);
        let asked = actor
            .ask_to_resume(
                &mut outgoing,
                "ALICE",
                &offer_for("i.bin", Some(5001), Some(1000)),
                &dir,
            )
            .await;
        assert!(asked.is_some());
    }

    #[test]
    fn an_offer_arriving_is_still_never_answered_even_with_a_partial_file() {
        // Resuming is something Accept does. An offer arriving does nothing, and
        // that is the policy this whole module exists to keep.
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        let _dir = inbox_with_partial("cat.jpg", 400);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG ddirc :\u{01}DCC SEND cat.jpg 2130706433 5001 1000\u{01}",
        );

        assert!(outgoing.is_empty());
        assert!(drain(&mut rx)
            .iter()
            .any(|e| matches!(e, IrcEvent::FileOffered { .. })));
        assert!(actor.transfers.resumes.is_empty());
    }

    #[test]
    fn a_dcc_offer_in_a_notice_is_ignored() {
        // A NOTICE is never a request, and the reply to a CTCP request is
        // itself a NOTICE — answering one is how two clients start a loop.
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h NOTICE #test :\u{01}DCC SEND f 1 2 3\u{01}",
        );

        assert!(
            !drain(&mut rx)
                .iter()
                .any(|e| matches!(e, IrcEvent::FileOffered { .. })),
            "a DCC offer in a NOTICE is not an offer"
        );
    }

    #[test]
    fn a_dcc_offer_naming_a_path_is_dropped_rather_than_shown() {
        // `parse_send` refuses a filename that cannot be safely created, and
        // the actor does not paper over that with a blank one: an offer that
        // cannot be accepted is not shown as one that can.
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":mallory!u@h PRIVMSG #test :\u{01}DCC SEND \"..\" 1 2 3\u{01}",
        );

        assert!(
            !drain(&mut rx)
                .iter()
                .any(|e| matches!(e, IrcEvent::FileOffered { .. })),
            "an unusable filename is not an offer"
        );
    }

    #[test]
    fn ctcp_action_is_chat_but_other_ctcp_is_ignored() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h PRIVMSG #test :\u{01}ACTION waves\u{01}",
        );
        // A VERSION request must not be answered or shown; replying leaks
        // client and platform details to anyone who asks.
        feed(
            &mut actor,
            &mut outgoing,
            ":mallory!u@h PRIVMSG #test :\u{01}VERSION\u{01}",
        );

        let messages: Vec<ChatMessage> = drain(&mut rx)
            .into_iter()
            .filter_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .collect();

        assert_eq!(messages.len(), 1, "only the ACTION counts as chat");
        assert!(messages[0].is_action);
        let text: String = messages[0].spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "waves");
        assert!(outgoing.is_empty(), "no CTCP reply was queued");
    }

    /// The `irc` crate must not be built with its `ctcp` feature.
    ///
    /// This is a test about a manifest, which is unusual, and the reason is
    /// that the behaviour it guards cannot be reached from here. With `ctcp`
    /// enabled the crate answers CTCP itself, inside
    /// `ClientStream::poll_next`, using its own `Sender` — so the reply never
    /// touches the actor, never appears in `outgoing`, and the test above
    /// passes while the client is answering `VERSION`, `FINGER` and `TIME` to
    /// anyone who asks. `TIME` is the bad one: it is `Local::now()` as RFC
    /// 2822, which gives away the machine's clock and its UTC offset.
    ///
    /// Catching that needs either a live socket or the manifest. The manifest
    /// is cheaper, is hermetic, and fails with the reason attached.
    #[test]
    fn the_irc_crate_is_not_built_with_its_ctcp_auto_responder() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("ddirc-core sits inside the workspace")
            .join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest).expect("workspace manifest is readable");

        let line = text
            .lines()
            .find(|l| l.starts_with("irc = "))
            .expect("the workspace still declares the irc dependency");

        assert!(
            !line.contains("\"ctcp\""),
            "the `ctcp` feature is enabled on the irc crate. It does not mean \
             'understand CTCP', it means 'reply to CTCP automatically', and it \
             would make this client disclose its real name, its version and its \
             local time and timezone on request. See the note above it in \
             {}.",
            manifest.display(),
        );
    }

    #[test]
    fn mode_change_aligns_parameters_against_server_chanmodes() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        // "-l+o bob": `-l` carries no parameter, so `bob` belongs to `+o`. The
        // crate's own mode table gets this wrong and would op the wrong user.
        feed(&mut actor, &mut outgoing, ":alice!u@h MODE #test -l+o bob");

        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                IrcEvent::ModeChanged { affected, .. } if affected == &vec!["bob".to_owned()]
            )),
            "expected bob to be the affected member, got {events:?}"
        );

        // One member changed, so one member is sent — not the roster. Being
        // opped also moves bob up the ordering, which is why the same event
        // carries a sort key rather than a prefix alone.
        let bob = events
            .iter()
            .rev()
            .find_map(|e| match e {
                IrcEvent::MemberChanged {
                    member: Some(member),
                    ..
                } if member.nick == "bob" => Some(member.clone()),
                _ => None,
            })
            .expect("the opped member should be sent");
        assert_eq!(
            bob.prefix.as_deref(),
            Some("@"),
            "bob was opped, not the mask"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, IrcEvent::MemberList { .. })),
            "a privilege change is one row, not a whole roster: {events:?}"
        );
    }

    #[test]
    fn quit_is_reported_once_per_shared_channel() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        feed(&mut actor, &mut outgoing, ":ddirc!u@h JOIN #second");
        feed(&mut actor, &mut outgoing, ":alice!u@h JOIN #second");
        drain(&mut rx);

        feed(&mut actor, &mut outgoing, ":alice!u@h QUIT :Ping timeout");

        let mut channels: Vec<String> = drain(&mut rx)
            .into_iter()
            .filter_map(|e| match e {
                IrcEvent::Quit {
                    channel, reason, ..
                } => {
                    assert_eq!(reason.as_deref(), Some("Ping timeout"));
                    Some(channel)
                }
                _ => None,
            })
            .collect();
        channels.sort();
        assert_eq!(channels, vec!["#second", "#test"]);
    }

    #[test]
    fn nick_change_is_reported_and_privileges_follow() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(&mut actor, &mut outgoing, ":alice!u@h NICK alice2");

        let events = drain(&mut rx);
        assert!(events.iter().any(|e| matches!(
            e,
            IrcEvent::NickChanged { old, new, is_self: false, .. }
                if old == "alice" && new == "alice2"
        )));
        let chan = actor.session.channel("#test").unwrap();
        assert!(chan.member("alice2").unwrap().prefixes.contains(&'@'));
    }

    #[test]
    fn topic_is_stripped_of_control_codes() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        feed(
            &mut actor,
            &mut outgoing,
            ":alice!u@h TOPIC #test :\u{03}04red\u{0F} topic",
        );

        let topic = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::TopicChanged { topic, set_by, .. } => {
                    assert_eq!(set_by.as_deref(), Some("alice"));
                    Some(topic)
                }
                _ => None,
            })
            .expect("expected a TopicChanged event");
        assert_eq!(topic, "red topic");
    }

    #[test]
    fn network_name_is_reported_when_isupport_arrives() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);

        // ISUPPORT arrives after the welcome numeric, so the name is not known
        // at registration — it has to be reported when it actually shows up.
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 005 ddirc NETWORK=Snoonet :are supported",
        );
        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                IrcEvent::NetworkNamed { network } if network == "Snoonet"
            )),
            "got {events:?}"
        );

        // A second ISUPPORT line repeating the same name says nothing new.
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 005 ddirc NETWORK=Snoonet CHANTYPES=# :are supported",
        );
        assert!(
            !drain(&mut rx)
                .iter()
                .any(|e| matches!(e, IrcEvent::NetworkNamed { .. })),
            "the same name must not be re-announced per ISUPPORT line"
        );
    }

    #[test]
    fn topic_is_flattened_to_a_single_protocol_line() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);

        // A pasted multi-line topic must not become two TOPIC commands: the
        // second would silently overwrite the first, so the user would keep
        // only the tail of what they typed.
        actor.queue(
            &mut outgoing,
            ClientCommand::SetTopic {
                channel: "#test".to_owned(),
                topic: "  first line\r\nsecond line\u{0}  ".to_owned(),
            },
        );

        assert_eq!(
            outgoing.pop_front().map(|m| m.command),
            Some(Irc::TOPIC(
                "#test".to_owned(),
                Some("first line  second line".to_owned())
            ))
        );
        assert!(outgoing.is_empty());
    }

    #[test]
    fn topic_is_bounded_before_it_reaches_the_wire() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        actor.queue(
            &mut outgoing,
            ClientCommand::SetTopic {
                channel: "#test".to_owned(),
                topic: "t".repeat(limits::MAX_TOPIC * 2),
            },
        );

        let Some(Irc::TOPIC(_, Some(topic))) = outgoing.pop_front().map(|m| m.command) else {
            panic!("expected a TOPIC command");
        };
        assert_eq!(topic.chars().count(), limits::MAX_TOPIC);
    }

    #[test]
    fn error_numerics_surface_as_non_fatal_errors() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(
            &mut actor,
            &mut outgoing,
            ":srv 433 * ddirc :Nickname is already in use",
        );

        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(
                e,
                IrcEvent::Error { message, fatal: false } if message.contains("already in use")
            )),
            "got {events:?}"
        );
    }

    #[test]
    fn sent_messages_are_echoed_back_to_the_ui() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        actor.queue(
            &mut outgoing,
            ClientCommand::SendMessage {
                target: "#test".to_owned(),
                text: "hello everyone".to_owned(),
            },
        );

        // IRC never sends our own PRIVMSG back, so without the local echo the
        // sender would see nothing at all.
        let message = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .expect("own message should be echoed");

        assert!(
            message.is_self,
            "must be flagged as ours so the UI aligns it"
        );
        assert!(
            !message.is_mention,
            "own nick in own message is not a mention"
        );
        assert_eq!(message.sender, "ddirc");
        assert_eq!(message.target, Target::Channel("#test".to_owned()));
        let text: String = message.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "hello everyone");

        // The message must still actually be sent, not merely echoed.
        assert_eq!(
            outgoing.pop_front().map(|m| m.command),
            Some(Irc::PRIVMSG(
                "#test".to_owned(),
                "hello everyone".to_owned()
            ))
        );
    }

    #[test]
    fn echoed_action_is_marked_and_sent_as_ctcp() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        actor.queue(
            &mut outgoing,
            ClientCommand::SendAction {
                target: "#test".to_owned(),
                text: "waves".to_owned(),
            },
        );

        let message = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .expect("own action should be echoed");
        assert!(message.is_action && message.is_self);
        // The echo carries the bare text; the CTCP wrapper is wire-only.
        let text: String = message.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "waves");

        assert_eq!(
            outgoing.pop_front().map(|m| m.command),
            Some(Irc::PRIVMSG(
                "#test".to_owned(),
                "\u{01}ACTION waves\u{01}".to_owned()
            ))
        );
    }

    #[test]
    fn echo_to_a_non_channel_target_is_a_direct_message() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);

        actor.queue(
            &mut outgoing,
            ClientCommand::SendMessage {
                target: "alice".to_owned(),
                text: "psst".to_owned(),
            },
        );

        let message = drain(&mut rx)
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .expect("own DM should be echoed");
        assert_eq!(message.target, Target::Direct("alice".to_owned()));
    }

    #[test]
    fn a_join_for_an_unknown_channel_does_not_create_state() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        // We never joined #elsewhere, so a JOIN there is server noise or an
        // attempt to grow our state; it must be ignored.
        feed(&mut actor, &mut outgoing, ":stranger!u@h JOIN #elsewhere");

        assert!(actor.session.channel("#elsewhere").is_none());
        assert!(drain(&mut rx).is_empty(), "no event for an unknown channel");
    }

    #[test]
    fn error_numerics_are_recognised() {
        assert!(is_error_numeric(Response::ERR_NOSUCHNICK));
        assert!(is_error_numeric(Response::ERR_NICKNAMEINUSE));
        assert!(!is_error_numeric(Response::RPL_WELCOME));
        assert!(!is_error_numeric(Response::RPL_TOPIC));
    }

    // -------------------------------------------------------------- the LIST
    //
    // The directory is the one reply on this connection that arrives faster
    // than a person could have caused it, so most of what is worth pinning
    // here is about *bounding* it: what is kept, what is thrown away, and the
    // fact that none of it happens unless somebody asked.

    /// Send the request the way the UI does, so the actor is in the state a
    /// real answer would arrive into.
    fn start_listing(actor: &mut Actor, outgoing: &mut VecDeque<Message>) {
        actor.queue(outgoing, ClientCommand::ListChannels);
    }

    fn last_whois(rx: &mut mpsc::Receiver<IrcEvent>) -> Option<WhoisInfo> {
        drain(rx).into_iter().find_map(|event| match event {
            IrcEvent::Whois(info) => Some(*info),
            _ => None,
        })
    }

    #[test]
    fn a_whois_is_gathered_into_one_answer() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        actor.queue(
            &mut outgoing,
            ClientCommand::Whois {
                nick: "Alice".into(),
            },
        );
        assert!(outgoing.iter().any(|m| matches!(m.command, Irc::WHOIS(..))));

        for line in [
            ":s 311 me alice ~a example.org * :Alice Liddell",
            ":s 312 me alice irc.example.org :Example server",
            ":s 319 me alice :@#ops #chat",
            ":s 330 me alice alice_acct :is logged in as",
            ":s 671 me alice :is using a secure connection",
            ":s 317 me alice 42 1700000000 :seconds idle, signon time",
            ":s 301 me alice :lunch",
        ] {
            feed(&mut actor, &mut outgoing, line);
        }
        assert!(
            last_whois(&mut rx).is_none(),
            "nothing until the server says it is done"
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":s 318 me alice :End of /WHOIS list",
        );

        let whois = last_whois(&mut rx).expect("answered");
        assert!(whois.found);
        assert_eq!(whois.host.as_deref(), Some("example.org"));
        assert_eq!(whois.realname.as_deref(), Some("Alice Liddell"));
        assert_eq!(whois.server.as_deref(), Some("irc.example.org"));
        assert_eq!(whois.channels, ["@#ops", "#chat"]);
        assert_eq!(whois.account.as_deref(), Some("alice_acct"));
        assert!(whois.secure);
        assert_eq!(whois.idle_secs, Some(42));
        assert_eq!(whois.signon_secs, Some(1_700_000_000));
        assert_eq!(whois.away.as_deref(), Some("lunch"));
    }

    #[test]
    fn whois_for_nobody_is_an_answer_not_an_error() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        actor.queue(
            &mut outgoing,
            ClientCommand::Whois {
                nick: "ghost".into(),
            },
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":s 401 me ghost :No such nick/channel",
        );
        let events = drain(&mut rx);
        assert!(!events.iter().any(|e| matches!(e, IrcEvent::Error { .. })));
        let whois = events
            .into_iter()
            .find_map(|e| match e {
                IrcEvent::Whois(info) => Some(info),
                _ => None,
            })
            .expect("answered");
        assert!(!whois.found);
    }

    #[test]
    fn an_away_reply_with_no_whois_pending_is_left_alone() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(&mut actor, &mut outgoing, ":s 301 me bob :gone fishing");
        assert!(last_whois(&mut rx).is_none());
    }

    fn last_list(rx: &mut mpsc::Receiver<IrcEvent>) -> (Vec<ChannelListing>, bool, bool) {
        drain(rx)
            .into_iter()
            .filter_map(|event| match event {
                IrcEvent::ChannelList {
                    channels,
                    done,
                    truncated,
                } => Some((channels, done, truncated)),
                _ => None,
            })
            .next_back()
            .expect("a LIST should be answered")
    }

    #[test]
    fn asking_sends_one_list_and_ignores_a_second_ask() {
        let (mut actor, _rx, mut outgoing) = actor(&[]);
        start_listing(&mut actor, &mut outgoing);
        start_listing(&mut actor, &mut outgoing);

        // The answer to the second would be the answer to the first, and this
        // is the largest thing the connection ever receives.
        let asks = outgoing
            .iter()
            .filter(|c| matches!(c.command, Irc::LIST(..)))
            .count();
        assert_eq!(asks, 1, "a second ask while one is running is not sent");
    }

    #[test]
    fn a_directory_arrives_busiest_first() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        start_listing(&mut actor, &mut outgoing);

        feed(
            &mut actor,
            &mut outgoing,
            ":s 322 me #quiet 3 :a small room",
        );
        feed(
            &mut actor,
            &mut outgoing,
            ":s 322 me #busy 900 :the big one",
        );
        feed(&mut actor, &mut outgoing, ":s 322 me #middle 40 :");
        feed(&mut actor, &mut outgoing, ":s 323 me :End of /LIST");

        let (channels, done, truncated) = last_list(&mut rx);
        assert!(done, "the end of the list is the end of the list");
        assert!(!truncated, "three channels is not more than the cap");
        let names: Vec<&str> = channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["#busy", "#middle", "#quiet"]);
        assert_eq!(channels[0].users, 900);
        assert_eq!(channels[0].topic, "the big one");
    }

    /// The cap is what makes the answer bounded, and it has to keep the *best*
    /// of what it saw rather than the first that happened to arrive.
    #[test]
    fn a_long_directory_keeps_the_busiest_and_says_it_did() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        start_listing(&mut actor, &mut outgoing);

        // Populations ascending, so keeping the first N would be exactly wrong.
        for i in 0..(MAX_LIST_KEPT * 3) {
            feed(
                &mut actor,
                &mut outgoing,
                &format!(":s 322 me #c{i} {i} :room {i}"),
            );
        }
        feed(&mut actor, &mut outgoing, ":s 323 me :End of /LIST");

        let (channels, done, truncated) = last_list(&mut rx);
        assert!(done);
        assert!(truncated, "throwing some away has to be admitted");
        assert_eq!(channels.len(), MAX_LIST_KEPT);
        assert_eq!(
            channels[0].users as usize,
            MAX_LIST_KEPT * 3 - 1,
            "the busiest channel seen must survive the cap"
        );
    }

    /// A server that answers nothing at all still ends the wait.
    #[test]
    fn an_empty_directory_is_still_an_answer() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        start_listing(&mut actor, &mut outgoing);
        feed(&mut actor, &mut outgoing, ":s 323 me :End of /LIST");

        let (channels, done, _) = last_list(&mut rx);
        assert!(done, "a browser left spinning is worse than an empty one");
        assert!(channels.is_empty());
    }

    /// Nobody asked, so nobody is told.
    #[test]
    fn unprompted_list_replies_are_ignored() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        feed(
            &mut actor,
            &mut outgoing,
            ":s 322 me #whatever 5 :unasked for",
        );
        feed(&mut actor, &mut outgoing, ":s 323 me :End of /LIST");

        assert!(
            drain(&mut rx).is_empty(),
            "a directory nobody asked for is not news"
        );
    }

    /// The header restarts the collection, so a stray answer cannot leave the
    /// accumulator holding half of a previous one.
    #[test]
    fn the_list_header_starts_the_collection_over() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        start_listing(&mut actor, &mut outgoing);

        feed(&mut actor, &mut outgoing, ":s 322 me #stale 10 :left over");
        feed(&mut actor, &mut outgoing, ":s 321 me Channel :Users  Name");
        feed(
            &mut actor,
            &mut outgoing,
            ":s 322 me #fresh 5 :the real one",
        );
        feed(&mut actor, &mut outgoing, ":s 323 me :End of /LIST");

        let (channels, _, _) = last_list(&mut rx);
        let names: Vec<&str> = channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["#fresh"]);
    }

    fn messages(rx: &mut mpsc::Receiver<IrcEvent>) -> Vec<ChatMessage> {
        drain(rx)
            .into_iter()
            .filter_map(|e| match e {
                IrcEvent::Message(m) => Some(*m),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn tagged_messages_carry_their_id_and_server_time() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);
        feed(
            &mut actor,
            &mut outgoing,
            "@msgid=abc123;time=2026-09-30T12:34:56.789Z :alice!u@h PRIVMSG #test :hi",
        );
        let got = messages(&mut rx);
        assert_eq!(got[0].msgid.as_deref(), Some("abc123"));
        assert_eq!(got[0].server_time_ms, Some(1_790_771_696_789));
        assert_eq!(got[0].reply_to, None);
    }

    #[test]
    fn a_reply_is_read_from_its_tag_and_its_text() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);
        feed(
            &mut actor,
            &mut outgoing,
            "@+draft/reply=abc123 :bob!u@h PRIVMSG #test :alice: «hi» hello back",
        );
        let got = messages(&mut rx);
        let reply = got[0].reply_to.as_ref().expect("a reply");
        assert_eq!(reply.msgid.as_deref(), Some("abc123"));
        assert_eq!(reply.nick, "alice");
        assert_eq!(reply.excerpt, "hi");
        assert_eq!(format::strip(&format::encode(&got[0].spans)), "hello back");
    }

    #[test]
    fn a_reply_by_tag_alone_still_points_at_the_original() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);
        feed(
            &mut actor,
            &mut outgoing,
            "@+draft/reply=xyz :bob!u@h PRIVMSG #test :sure",
        );
        let reply = messages(&mut rx)[0].reply_to.clone().expect("a reply");
        assert_eq!(reply.msgid.as_deref(), Some("xyz"));
        assert!(reply.nick.is_empty());
    }

    #[test]
    fn a_reply_by_text_alone_works_on_any_network() {
        let (mut actor, mut rx, mut outgoing) = actor(&[]);
        joined_channel(&mut actor, &mut outgoing);
        drain(&mut rx);
        feed(
            &mut actor,
            &mut outgoing,
            ":bob!u@h PRIVMSG #test :alice: «the build…» fixed",
        );
        let reply = messages(&mut rx)[0].reply_to.clone().expect("a reply");
        assert_eq!(reply.msgid, None);
        assert_eq!(reply.excerpt, "the build…");
    }

    #[test]
    fn sending_a_reply_quotes_it_and_tags_it_only_when_allowed() {
        for client_tags in [false, true] {
            let (mut actor, mut rx, mut outgoing) = actor(&[]);
            joined_channel(&mut actor, &mut outgoing);
            drain(&mut rx);
            outgoing.clear();
            actor.client_tags = client_tags;
            actor.queue(
                &mut outgoing,
                ClientCommand::SendReply {
                    target: "#test".to_owned(),
                    text: "agreed".to_owned(),
                    reply: ReplyRef {
                        msgid: Some("abc".to_owned()),
                        nick: "alice".to_owned(),
                        excerpt: "ship it".to_owned(),
                    },
                },
            );
            let sent = outgoing.pop_front().expect("a line was queued");
            assert_eq!(
                sent.command,
                Irc::PRIVMSG("#test".to_owned(), "alice: «ship it» agreed".to_owned())
            );
            let expected_tags =
                client_tags.then(|| vec![Tag(REPLY_TAG.to_owned(), Some("abc".to_owned()))]);
            assert_eq!(sent.tags, expected_tags);

            // The echo shows the reply the way it will be read back.
            let echoed = messages(&mut rx);
            let reply = echoed[0].reply_to.as_ref().expect("echoed as a reply");
            assert_eq!(reply.msgid.as_deref(), Some("abc"));
            assert_eq!(format::strip(&format::encode(&echoed[0].spans)), "agreed");
        }
    }

    #[test]
    fn server_time_is_read_strictly() {
        assert_eq!(parse_server_time("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            parse_server_time("2000-03-01T00:00:00Z"),
            Some(951_868_800_000)
        );
        assert_eq!(
            parse_server_time("2026-09-30T12:34:56.7Z"),
            Some(1_790_771_696_700)
        );
        for bad in [
            "",
            "2026-09-30T12:34:56",
            "2026-13-01T00:00:00Z",
            "2026-09-30 12:34:56Z",
            "2026-09-30T25:00:00Z",
            "2026-09-30T12:34:56.Z",
            "2026-09-30T12:34:56.x1Z",
        ] {
            assert_eq!(parse_server_time(bad), None, "{bad:?}");
        }
    }

    // The fraction is a server's text and is read digit by digit, so what is
    // held here is the arithmetic - a short one is padded on the right, a long
    // one is cut, not rounded - and that nothing a server can put there panics.
    #[test]
    fn the_fraction_of_a_second_is_padded_or_cut_to_milliseconds() {
        let at = |fraction: &str| parse_server_time(&format!("1970-01-01T00:00:00.{fraction}Z"));
        assert_eq!(at("5"), Some(500));
        assert_eq!(at("05"), Some(50));
        assert_eq!(at("007"), Some(7));
        assert_eq!(at("123"), Some(123));
        assert_eq!(at("123456"), Some(123), "cut, not rounded");
        assert_eq!(at("9999999999"), Some(999));
        assert_eq!(at("000"), Some(0));
    }

    #[test]
    fn a_fraction_that_is_not_ascii_digits_is_refused_and_never_panics() {
        for bad in [
            // Arabic-Indic digits: digits to a person, and `is_numeric`, but not
            // to a parser that has to produce a number from bytes.
            "\u{661}\u{662}\u{663}",
            // A multi-byte character where the third digit would be.
            "12\u{e9}",
            "\u{e9}",
            // Emoji, and a combining mark after a digit.
            "1\u{1f600}",
            "1\u{301}",
        ] {
            assert_eq!(
                parse_server_time(&format!("2026-09-30T12:34:56.{bad}Z")),
                None,
                "{bad:?}"
            );
        }
    }
}
