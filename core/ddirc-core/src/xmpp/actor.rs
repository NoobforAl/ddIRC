//! The XMPP connection actor.
//!
//! One tokio task owns the stream outright, exactly as on the IRC side:
//! commands arrive on a channel, events leave on another, and nothing outside
//! the task touches the connection. What the protocol *means* is in
//! [`crate::xmpp::session`], which has no I/O; this is the part that has it.
//!
//! # Why the library's own client is not used
//!
//! `tokio-xmpp` offers a `Client` that logs in and reconnects by itself. Its
//! reconnection is `loop { try to log in; on failure, sleep, double the sleep,
//! try again }`, with a comment in the source asking whether authentication
//! errors "should probably be fatal". Here they must be: a wrong password
//! retried every thirty seconds for ever is a locked account, and the person
//! is never told because the library only logs it. So the login, and the
//! decision about when to try again, are ours - the library supplies the stream
//! that survives a dropped connection with nothing lost (XEP-0198), and we tell
//! it how to make a new one.
//!
//! That policy is the IRC side's: a connection that has never worked is tried a
//! few times and then left alone, one that has is resumed with backoff, and a
//! refusal that waiting cannot cure stops and says so.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use sasl::common::Credentials;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::sleep;
use tokio_xmpp::connect::ServerConnector;
use tokio_xmpp::jid::Jid;
use tokio_xmpp::parsers::ns;
use tokio_xmpp::stanzastream::{Connection, Event, StanzaStream, StreamEvent};
use tokio_xmpp::xmlstream::{StreamHeader, Timeouts};
use tokio_xmpp::{Error, Stanza};
use zeroize::Zeroizing;

use crate::api::events::IrcEvent;
use crate::api::types::{ConnectionStatus, Route};
use crate::conn::actor::{ClientCommand, ConnectionHandle};
use crate::conn::ratelimit::{ReceiveLimiter, SendLimiter};
use crate::conn::reconnect::Backoff;
use crate::xmpp::auth;
use crate::xmpp::config::XmppConfig;
use crate::xmpp::connector::DirectTlsConnector;
use crate::xmpp::diagnose::{self, Diagnosis};
use crate::xmpp::session::{Effects, Session, UploadJob};
use crate::xmpp::upload;

/// How many events may queue up before we start dropping them.
const EVENT_QUEUE: usize = 1024;

/// How many stanzas the library may hold in each direction before it makes the
/// sender wait.
const STREAM_QUEUE: usize = 16;

/// How many times to try an account that has never once logged in.
///
/// The IRC side's reasoning applies unchanged: resuming a connection that was
/// working is the point of reconnecting, and retrying one that never worked is
/// a loop nobody asked for. See `MAX_ATTEMPTS_BEFORE_FIRST_SUCCESS` there.
const MAX_ATTEMPTS_BEFORE_FIRST_SUCCESS: u32 = 3;

/// How long a stream may be silent before the library asks the server whether
/// it is still there, and how long it waits for the answer.
///
/// Shorter than the library's five minutes each, which would let a connection
/// that died with the network look healthy for ten. A phone changes network
/// all the time; two minutes to notice is long enough.
const TIMEOUTS: Timeouts = Timeouts {
    read_timeout: Duration::from_secs(90),
    response_timeout: Duration::from_secs(30),
};

/// How often dropped incoming messages are reported, at most.
const DROP_REPORT_EVERY: Duration = Duration::from_secs(5);

/// How long a connection must stay up before it counts as having worked.
///
/// The backoff is forgiven only after this, never merely because a login
/// succeeded. A server that accepts a login and drops the connection at once -
/// because it is overloaded, because it is shutting down, because it has just
/// banned the address - succeeds every time by that measure, and a backoff
/// reset on each success would never grow: the client would log in as fast as
/// the network allowed, which against a server in trouble is an attack. This is
/// the IRC side's rule ("backoff resets only on successful registration, not
/// when the socket opens") taken one step further, because here even a
/// completed login proves nothing about the connection that follows it.
const STABLE_AFTER: Duration = Duration::from_secs(30);

/// Whether the connection made at `last_up` was gone too soon to forgive.
fn flapped(last_up: Option<Instant>, now: Instant) -> bool {
    last_up.is_some_and(|up| now.saturating_duration_since(up) < STABLE_AFTER)
}

/// Start a connection actor, returning a handle and the event stream.
///
/// The same shape as [`crate::conn::actor::spawn`]. The actor runs until the
/// connection is explicitly closed or the event receiver is dropped.
pub fn spawn(config: XmppConfig) -> (ConnectionHandle, mpsc::Receiver<IrcEvent>) {
    let (command_tx, command_rx) = mpsc::channel(64);
    let (event_tx, event_rx) = mpsc::channel(EVENT_QUEUE);

    tokio::spawn(async move {
        Actor::new(config, event_tx).run(command_rx).await;
    });

    (ConnectionHandle::new(command_tx), event_rx)
}

/// What an upload task tells the actor, since it cannot emit events itself.
#[derive(Debug)]
enum UploadReport {
    Progress {
        ticket: u64,
        sent: u64,
    },
    Finished {
        ticket: u64,
        result: Result<(), String>,
    },
}

/// What an upload the user stopped reports as its reason.
///
/// The words DCC's own cancel uses, because the app tells a transfer the user
/// stopped from one that failed by exactly this string (`FileTransfer.
/// cancelledError` in `lib/src/model/transfer.dart`). Anything else - a full
/// stop, a capital - would show a card the user cancelled as a failure and raise
/// an error for it.
const CANCELLED: &str = "cancelled";

/// How much more must be sent before progress is reported again. A report per
/// chunk would be thousands of events for a large file, about a number nobody
/// reads that fast.
const PROGRESS_EVERY: u64 = 64 * 1024;

/// The files on their way out.
///
/// The bytes travel on a connection of their own, to a web server and not to the
/// XMPP server, so an upload runs as a task beside the stream and reports back
/// to it. Nothing here decides *whether* a file may be sent; the session did,
/// and handed over a checked slot.
struct Uploads {
    connector: DirectTlsConnector,
    /// Files waiting for a slot: where they are, and how large they were said
    /// to be when the slot was asked for.
    staged: HashMap<u64, (PathBuf, u64)>,
    running: HashMap<u64, tokio::task::AbortHandle>,
    reports: mpsc::UnboundedSender<UploadReport>,
}

impl Uploads {
    fn new(connector: DirectTlsConnector, reports: mpsc::UnboundedSender<UploadReport>) -> Self {
        Self {
            connector,
            staged: HashMap::new(),
            running: HashMap::new(),
            reports,
        }
    }

    /// A slot has been granted: send the file.
    fn start(&mut self, job: UploadJob) {
        let Some((path, size)) = self.staged.remove(&job.ticket) else {
            return;
        };
        let connector = self.connector.clone();
        let reports = self.reports.clone();
        let ticket = job.ticket;
        let task = tokio::spawn(async move {
            let result = send_file(&connector, &job, &path, size, &reports).await;
            let _ = reports.send(UploadReport::Finished {
                ticket,
                result: result.map_err(|e| e.to_string()),
            });
        });
        self.running.insert(ticket, task.abort_handle());
    }

    /// Every one there is, waiting or running.
    fn all(&self) -> Vec<u64> {
        self.staged
            .keys()
            .chain(self.running.keys())
            .copied()
            .collect()
    }

    /// Stop one, wherever it has got to. True if there was one to stop.
    fn cancel(&mut self, ticket: u64) -> bool {
        let staged = self.staged.remove(&ticket).is_some();
        let running = self.running.remove(&ticket).map(|h| h.abort()).is_some();
        staged || running
    }
}

impl Drop for Uploads {
    /// A connection that is closed takes its uploads with it: a file still
    /// going out after the user disconnected is a thing nobody would expect.
    fn drop(&mut self) {
        for handle in self.running.values() {
            handle.abort();
        }
    }
}

/// Connect to the upload address, and send the file to it.
async fn send_file(
    connector: &DirectTlsConnector,
    job: &UploadJob,
    path: &std::path::Path,
    size: u64,
    reports: &mpsc::UnboundedSender<UploadReport>,
) -> Result<(), upload::UploadError> {
    let host = job.slot.put.host_str().unwrap_or_default();
    let port = job.slot.put.port_or_known_default().unwrap_or(443);
    let stream = connector
        .https_stream(host, port)
        .await
        .map_err(upload::UploadError::Connection)?;
    let ticket = job.ticket;
    let mut reported = 0u64;
    upload::put(stream, &job.slot, path, size, job.content_type, |sent| {
        if sent == size || sent - reported >= PROGRESS_EVERY {
            reported = sent;
            let _ = reports.send(UploadReport::Progress { ticket, sent });
        }
    })
    .await
}

/// What the login task tells the actor, since it cannot emit events itself.
#[derive(Debug)]
enum Report {
    Attempt(u32),
    Failed {
        diagnosis: Diagnosis,
        /// When the next attempt is, and which one it will be. `None` means
        /// there will not be one.
        retry: Option<(Duration, u32)>,
    },
}

/// State the login task and the actor both need.
struct Shared {
    /// Whether this connection has ever logged in. Set once, never cleared: an
    /// account that worked this morning is worth resuming this afternoon.
    ever_online: Arc<AtomicBool>,
    backoff: Mutex<Backoff>,
    /// When the last connection was handed to the stream, or `None` before the
    /// first. See [`STABLE_AFTER`].
    last_up: Mutex<Option<Instant>>,
    /// Wakes a login task that is waiting out its backoff.
    retry_now: Notify,
}

/// Why a login attempt did not produce a stream.
pub(crate) enum LoginError {
    Xmpp(Error),
    NoMechanism(BTreeSet<String>),
}

impl From<Error> for LoginError {
    fn from(error: Error) -> Self {
        Self::Xmpp(error)
    }
}

/// Connect, secure, and authenticate. The resource is not bound: the stream
/// does that.
///
/// What `tokio-xmpp` does internally, except that the mechanisms offered to
/// the library are the ones [`auth::acceptable`] allows, and a server offering
/// none is an error that says what it offered.
pub(crate) async fn login(
    connector: &DirectTlsConnector,
    jid: &Jid,
    password: &str,
) -> Result<
    (
        tokio_xmpp::parsers::stream_features::StreamFeatures,
        tokio_xmpp::stanzastream::XmppStream,
    ),
    LoginError,
> {
    let (pending, binding) = connector.connect(jid, ns::JABBER_CLIENT, TIMEOUTS).await?;
    let (features, stream) = pending.recv_features().await.map_err(Error::from)?;

    let mechanisms = auth::acceptable(&features.sasl_mechanisms);
    if mechanisms.is_empty() {
        return Err(LoginError::NoMechanism(features.sasl_mechanisms));
    }
    let username = jid
        .node()
        .map(|n| n.as_str().to_owned())
        .unwrap_or_default();
    let credentials = Credentials::default()
        .with_username(username)
        .with_password(password)
        .with_channel_binding(binding);
    let stream = tokio_xmpp::client_login(stream, mechanisms, credentials).await?;
    let stream = stream
        .send_header(StreamHeader {
            to: Some(Cow::Borrowed(jid.domain().as_str())),
            from: None,
            id: None,
        })
        .await
        .map_err(Error::Io)?;
    let (mut features, stream) = stream.recv_features().await.map_err(Error::from)?;

    // The library is told the server does not offer stream management, so it
    // never enables it. This is a workaround, and it is here because of a bug
    // found against a real server.
    //
    // Stream management (XEP-0198) lets a dropped connection be resumed with
    // nothing lost. When resuming fails - the server restarted, or the phone was
    // off for longer than the server keeps a session - the server answers
    // `<failed/>`, and XEP-0198 makes its `h` attribute optional. `xmpp-parsers`
    // 0.23.0 declares it required (`#[xml(attribute)]` on an `Option<u32>`,
    // where `max` two fields up has `attribute(default)`), so ejabberd's answer
    // does not parse, the stream is torn down, and the library tries to resume
    // again with the same stale state, for ever. Without stream management there
    // is no state to resume. What is lost is lossless resumption; what covers
    // for it is fetching missed messages from the server's archive.
    //
    // Delete this line when `xmpp-parsers` accepts a `<failed/>` with no `h`.
    // The test `recovers_and_rejoins_when_the_server_restarts` in
    // `tests/dev_xmpp.rs` is the reproduction, and checking whether it still
    // passes with this removed is how to know.
    features.stream_management = None;

    Ok((features, stream.box_stream()))
}

/// What logging in takes: who, with what, and where.
struct Account {
    connector: DirectTlsConnector,
    jid: Jid,
    password: Arc<Zeroizing<String>>,
    /// The server's name, for explaining a failure.
    server: String,
}

/// Log in, and keep trying until it works or it should stop.
///
/// Run by the stream whenever it needs a connection: once at the start, and
/// again each time one is lost. It either hands over a connection, or - when
/// trying again cannot help - reports why and waits to be told to stop. It does
/// not drop the channel it was given, because the stream treats that as a
/// crash.
async fn keep_trying(
    account: Account,
    shared: Arc<Shared>,
    reports: mpsc::UnboundedSender<Report>,
    mut slot: oneshot::Sender<Connection>,
    mut over: watch::Receiver<()>,
) {
    // A replacement for a connection that was only just made is not the first
    // try of anything: whatever dropped it is likely to drop this one, so wait
    // as a failure would, and grow the wait if it keeps happening. A connection
    // that stayed up long enough earns the slate being wiped.
    let previous = shared.last_up.lock().ok().and_then(|up| *up);
    if previous.is_some() {
        if flapped(previous, Instant::now()) {
            let delay = shared
                .backoff
                .lock()
                .map_or(Duration::from_secs(30), |mut backoff| backoff.next_delay());
            let _ = reports.send(Report::Failed {
                diagnosis: Diagnosis {
                    message: "The server dropped the connection straight after \
                              accepting it."
                        .to_owned(),
                    fatal: false,
                },
                retry: Some((delay, 1)),
            });
            tokio::select! {
                () = sleep(delay) => {}
                () = shared.retry_now.notified() => {}
                () = abandoned(&mut slot, &mut over) => return shelve(slot),
            }
        } else if let Ok(mut backoff) = shared.backoff.lock() {
            backoff.reset();
        }
    }

    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let _ = reports.send(Report::Attempt(attempt));
        let outcome = tokio::select! {
            outcome = login(&account.connector, &account.jid, &account.password) => outcome,
            // The stream was closed while we were connecting.
            () = abandoned(&mut slot, &mut over) => return shelve(slot),
        };
        let error = match outcome {
            Ok((features, stream)) => {
                if let Ok(mut up) = shared.last_up.lock() {
                    *up = Some(Instant::now());
                }
                // If nobody is listening any more there is nothing to do with it.
                let _ = slot.send(Connection {
                    stream,
                    features,
                    identity: account.jid,
                });
                return;
            }
            Err(error) => error,
        };

        let diagnosis = match &error {
            LoginError::Xmpp(e) => diagnose::explain(e, &account.server),
            LoginError::NoMechanism(offered) => diagnose::no_acceptable_mechanism(offered),
        };
        let gave_up = !diagnosis.fatal
            && !shared.ever_online.load(Ordering::Relaxed)
            && attempt >= MAX_ATTEMPTS_BEFORE_FIRST_SUCCESS;
        if diagnosis.fatal || gave_up {
            let diagnosis = if gave_up {
                Diagnosis {
                    message: format!("{} Gave up after {attempt} attempts.", diagnosis.message),
                    fatal: true,
                }
            } else {
                diagnosis
            };
            let _ = reports.send(Report::Failed {
                diagnosis,
                retry: None,
            });
            return shelve(slot);
        }

        let delay = shared
            .backoff
            .lock()
            .map_or(Duration::from_secs(30), |mut backoff| backoff.next_delay());
        let _ = reports.send(Report::Failed {
            diagnosis,
            retry: Some((delay, attempt + 1)),
        });
        tokio::select! {
            () = sleep(delay) => {}
            () = shared.retry_now.notified() => {}
            () = abandoned(&mut slot, &mut over) => return shelve(slot),
        }
    }
}

/// Resolves once nobody wants the connection being made for `slot` any more.
///
/// `slot` alone does not say so. The library only looks up from a slot it is
/// waiting on when the slot answers, so closing a stream that is still
/// connecting neither closes the slot nor cancels anything: an account
/// disconnected while it was dialling went on dialling, and logged in. `over`
/// is the actor's own word for it, given by dropping the other end.
async fn abandoned(slot: &mut oneshot::Sender<Connection>, over: &mut watch::Receiver<()>) {
    tokio::select! {
        () = slot.closed() => {}
        _ = over.changed() => {}
    }
}

/// Leave a slot unanswered for good.
///
/// Dropping it is how the library is told that a connection cannot be made, and
/// its answer to that is to panic. So the one small task waiting on it is left
/// waiting, holding nothing: the socket went with the attempt, and the password
/// with the actor.
#[allow(
    clippy::mem_forget,
    reason = "running its destructor is the panic this avoids"
)]
fn shelve(slot: oneshot::Sender<Connection>) {
    std::mem::forget(slot);
}

/// How one run of the connection ended.
enum Ended {
    /// The user asked to disconnect, or the UI went away.
    Quit,
    /// It stopped for a reason retrying will not change. Waits to be asked.
    Stopped,
    /// The way out changed. Dial again at once, or hold; nothing went wrong.
    Rerouted,
}

struct Actor {
    config: XmppConfig,
    events: mpsc::Sender<IrcEvent>,
    recv_limiter: ReceiveLimiter,
    send_limiter: SendLimiter,
    /// Events dropped because the UI was not keeping up.
    dropped_events: u64,
    last_drop_report: Instant,
    /// Why no connection may be made, while that is so. See [`Route::Hold`].
    held: Option<String>,
    /// See [`Shared::ever_online`]. Here because a change of route ends one run
    /// and starts another, and the account has worked all the same.
    ever_online: Arc<AtomicBool>,
}

impl Actor {
    fn new(config: XmppConfig, events: mpsc::Sender<IrcEvent>) -> Self {
        let now = Instant::now();
        Self {
            config,
            events,
            recv_limiter: ReceiveLimiter::new(now),
            send_limiter: SendLimiter::new(now),
            dropped_events: 0,
            last_drop_report: now,
            held: None,
            ever_online: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Take on another way out. True if it differs from the one in use. The IRC
    /// side's rule, for the same command.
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
                self.held = self.config.validate().err().map(|e| e.to_string());
            }
        }
        true
    }

    /// Hand an event to the UI. False once nobody is listening.
    fn emit(&mut self, event: IrcEvent) -> bool {
        match self.events.try_send(event) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped_events += 1;
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    fn status(&mut self, status: ConnectionStatus, detail: Option<String>) -> bool {
        self.emit(IrcEvent::Status { status, detail })
    }

    fn fatal(&mut self, message: String) {
        self.emit(IrcEvent::Error {
            message: message.clone(),
            fatal: true,
        });
        self.status(ConnectionStatus::Disconnected, Some(message));
    }

    async fn run(mut self, mut commands: mpsc::Receiver<ClientCommand>) {
        if let Err(error) = self.config.validate() {
            self.fatal(error.to_string());
            return;
        }
        // Kept across a change of route, so the new connection knows which rooms
        // it was in and where to catch up from, as it would after a dropped one.
        let mut session = None;
        loop {
            if let Some(reason) = self.held.clone() {
                if !self.status(ConnectionStatus::Disconnected, Some(reason))
                    || !self.wait_to_be_asked(&mut commands).await
                {
                    return;
                }
                continue;
            }
            match self.connect_once(&mut commands, &mut session).await {
                Ended::Quit => return,
                Ended::Rerouted => {}
                Ended::Stopped => {
                    session = None;
                    self.ever_online.store(false, Ordering::Relaxed);
                    if !self.wait_to_be_asked(&mut commands).await {
                        return;
                    }
                }
            }
        }
    }

    /// Stopped: do nothing until a command says to try again, as the IRC side
    /// does after a refusal. False when the user is done with this connection.
    async fn wait_to_be_asked(&mut self, commands: &mut mpsc::Receiver<ClientCommand>) -> bool {
        loop {
            match commands.recv().await {
                Some(ClientCommand::Reconnect) => return true,
                Some(ClientCommand::Disconnect { .. }) | None => return false,
                Some(ClientCommand::SetRoute(route)) => {
                    if self.set_route(route) {
                        return true;
                    }
                }
                // Sent by the app and not by a person, and sent again once online.
                Some(
                    ClientCommand::SetAvailability { .. } | ClientCommand::CatchUpChats { .. },
                ) => {}
                Some(_) => {
                    if !self.emit(IrcEvent::Error {
                        message: "Not connected, so that was not sent.".to_owned(),
                        fatal: false,
                    }) {
                        return false;
                    }
                }
            }
        }
    }

    /// One connection, from the first attempt until it ends for good.
    async fn connect_once(
        &mut self,
        commands: &mut mpsc::Receiver<ClientCommand>,
        kept: &mut Option<Session>,
    ) -> Ended {
        if !self.status(ConnectionStatus::Connecting, None) {
            return Ended::Quit;
        }
        let connector = match DirectTlsConnector::new(&self.config) {
            Ok(connector) => connector,
            Err(error) => {
                self.fatal(error.to_string());
                return Ended::Stopped;
            }
        };
        let Some(mut session) = kept.take().or_else(|| Session::new(&self.config)) else {
            self.fatal("The account address is not valid.".to_owned());
            return Ended::Stopped;
        };
        let Ok(jid) = self.config.bare_jid().map(Jid::from) else {
            self.fatal("The account address is not valid.".to_owned());
            return Ended::Stopped;
        };
        let server = self.config.dial_host().unwrap_or_default();

        let shared = Arc::new(Shared {
            ever_online: self.ever_online.clone(),
            backoff: Mutex::new(Backoff::default()),
            last_up: Mutex::new(None),
            retry_now: Notify::new(),
        });
        let (report_tx, mut reports) = mpsc::unbounded_channel();
        let (upload_tx, mut upload_reports) = mpsc::unbounded_channel();
        let mut uploads = Uploads::new(connector.clone(), upload_tx);

        // The library keeps what it is given to reconnect with for as long as it
        // likes, so it is given something that stops working when we are done.
        let password = Arc::new(self.config.password.clone());
        let lent = Arc::downgrade(&password);
        let (alive, over) = watch::channel(());
        let mut stream = {
            let shared = shared.clone();
            StanzaStream::new(
                Box::new(move |_, slot| {
                    let Some(password) = lent.upgrade() else {
                        return shelve(slot);
                    };
                    let account = Account {
                        connector: connector.clone(),
                        jid: jid.clone(),
                        password,
                        server: server.clone(),
                    };
                    tokio::spawn(keep_trying(
                        account,
                        shared.clone(),
                        report_tx.clone(),
                        slot,
                        over.clone(),
                    ));
                }),
                STREAM_QUEUE,
            )
        };

        // Messages waiting for the send limiter. Everything else goes straight
        // out: a presence or a query is not what a server's flood protection is
        // about, and holding one back behind a paragraph of chat would stall
        // joining a room.
        let mut paced: VecDeque<Stanza> = VecDeque::new();
        // Whether there is a connection to say goodbye on.
        let mut online = false;

        let ended = loop {
            if self.events.is_closed() {
                break Ended::Quit;
            }
            self.report_drops();
            let wait = (!paced.is_empty()).then(|| self.send_limiter.wait_time(Instant::now()));

            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else { break Ended::Quit };
                    match command {
                        ClientCommand::Disconnect { .. } => {
                            self.status(ConnectionStatus::Disconnected, None);
                            break Ended::Quit;
                        }
                        ClientCommand::Reconnect => shared.retry_now.notify_one(),
                        ClientCommand::SetRoute(route) => {
                            if self.set_route(route) {
                                // Each upload is on a connection of its own, made
                                // the old way.
                                for id in uploads.all() {
                                    uploads.cancel(id);
                                    let fx = session.upload_finished(id, Err(CANCELLED.to_owned()));
                                    self.apply(fx, &stream, &mut paced, &mut uploads).await;
                                }
                                break Ended::Rerouted;
                            }
                        }
                        ClientCommand::SendFile { target, path } => {
                            let fx = self.begin_upload(&mut session, &mut uploads, &target, &path).await;
                            self.apply(fx, &stream, &mut paced, &mut uploads).await;
                        }
                        ClientCommand::CancelTransfer { id } => {
                            if uploads.cancel(id) {
                                let fx = session.upload_finished(id, Err(CANCELLED.to_owned()));
                                self.apply(fx, &stream, &mut paced, &mut uploads).await;
                            }
                        }
                        other => {
                            let fx = session.on_command(other);
                            self.apply(fx, &stream, &mut paced, &mut uploads).await;
                        }
                    }
                }
                event = stream.next() => {
                    let Some(event) = event else {
                        self.status(ConnectionStatus::Disconnected, None);
                        break Ended::Stopped;
                    };
                    match event {
                        Event::Stream(StreamEvent::Reset { bound_jid, .. }) => {
                            // Not the place to forgive the backoff: a login that
                            // succeeds says nothing about whether the connection
                            // lasts. See `STABLE_AFTER`.
                            shared.ever_online.store(true, Ordering::Relaxed);
                            online = true;
                            self.status(ConnectionStatus::Connected, None);
                            if let Ok(bound) = bound_jid.try_into_full() {
                                let fx = session.on_online(&bound);
                                self.apply(fx, &stream, &mut paced, &mut uploads).await;
                            }
                        }
                        Event::Stream(StreamEvent::Suspended) => {
                            online = false;
                            self.status(
                                ConnectionStatus::Reconnecting { retry_in_secs: 0, attempt: 1 },
                                Some("The connection was lost; resuming.".to_owned()),
                            );
                        }
                        Event::Stream(StreamEvent::Resumed) => {
                            online = true;
                            self.status(ConnectionStatus::Connected, None);
                        }
                        Event::Stanza(stanza) => {
                            // Only chat counts against the flood limit; a burst
                            // of presence at the start of a busy room is not a
                            // flood and the roster depends on all of it.
                            if matches!(stanza, Stanza::Message(_))
                                && !self.recv_limiter.admit(Instant::now())
                            {
                                continue;
                            }
                            let fx = session.on_stanza(stanza);
                            self.apply(fx, &stream, &mut paced, &mut uploads).await;
                        }
                    }
                }
                report = upload_reports.recv() => {
                    match report {
                        Some(UploadReport::Progress { ticket, sent }) => {
                            self.emit(IrcEvent::FileTransferProgress {
                                id: ticket,
                                transferred: sent,
                            });
                        }
                        Some(UploadReport::Finished { ticket, result }) => {
                            uploads.running.remove(&ticket);
                            let fx = session.upload_finished(ticket, result);
                            self.apply(fx, &stream, &mut paced, &mut uploads).await;
                        }
                        None => {}
                    }
                }
                report = reports.recv() => {
                    let Some(report) = report else { continue };
                    if let Some(ended) = self.on_report(report) {
                        break ended;
                    }
                }
                () = sleep(wait.unwrap_or_default()), if wait.is_some() => {
                    self.release(&stream, &mut paced).await;
                }
            }
        };

        // Ends an attempt still being made, socket and all.
        drop(alive);
        drop(password);
        // Closing says goodbye properly. Only with somebody to say it to: with
        // no connection there is nothing for it to wait on, and it would wait.
        if online {
            tokio::time::timeout(Duration::from_secs(5), stream.close())
                .await
                .ok();
        }
        if matches!(ended, Ended::Rerouted) {
            *kept = Some(session);
        }
        ended
    }

    /// Act on something the login task reported. `Some` ends the connection.
    fn on_report(&mut self, report: Report) -> Option<Ended> {
        match report {
            Report::Attempt(1) => None,
            Report::Attempt(_) => {
                self.status(ConnectionStatus::Connecting, None);
                None
            }
            Report::Failed { diagnosis, retry } => {
                self.emit(IrcEvent::Error {
                    message: diagnosis.message.clone(),
                    fatal: diagnosis.fatal,
                });
                match retry {
                    Some((delay, attempt)) if !diagnosis.fatal => {
                        self.status(
                            ConnectionStatus::Reconnecting {
                                retry_in_secs: delay.as_secs().max(1),
                                attempt,
                            },
                            Some(diagnosis.message),
                        );
                        None
                    }
                    _ => {
                        self.status(ConnectionStatus::Disconnected, Some(diagnosis.message));
                        Some(Ended::Stopped)
                    }
                }
            }
        }
    }

    /// Start sharing a file: read what is needed to ask for a slot, and ask.
    ///
    /// Done here and not in the session because the session has no file system:
    /// it is told the name and the size, and decides. The file is held by path
    /// until a slot is granted and read from disk as it is sent, never held
    /// whole in memory.
    async fn begin_upload(
        &mut self,
        session: &mut Session,
        uploads: &mut Uploads,
        target: &str,
        path: &str,
    ) -> Effects {
        let refuse = |message: &str| {
            let mut fx = Effects::default();
            fx.events.push(IrcEvent::Error {
                message: message.to_owned(),
                fatal: false,
            });
            fx
        };
        let metadata = match tokio::fs::metadata(path).await {
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => return refuse("That is not a file."),
            Err(_) => return refuse("Could not read that file."),
        };
        let name = std::path::Path::new(path)
            .file_name()
            .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
        let (ticket, fx) = session.begin_upload(target, &name, metadata.len());
        if let Some(ticket) = ticket {
            uploads
                .staged
                .insert(ticket, (PathBuf::from(path), metadata.len()));
        }
        fx
    }

    /// Carry out what the session decided.
    async fn apply(
        &mut self,
        fx: Effects,
        stream: &StanzaStream,
        paced: &mut VecDeque<Stanza>,
        uploads: &mut Uploads,
    ) {
        for job in fx.uploads {
            uploads.start(job);
        }
        for event in fx.events {
            // An upload that has ended, however it ended, has nothing left to
            // wait for or to run: the session dropped its ticket, and keeping
            // ours would leak one entry for every slot a server refused.
            if let IrcEvent::FileTransferEnded { id, .. } = &event {
                uploads.staged.remove(id);
                if let Some(handle) = uploads.running.remove(id) {
                    handle.abort();
                }
            }
            self.emit(event);
        }
        for stanza in fx.send {
            if matches!(stanza, Stanza::Message(_)) {
                paced.push_back(stanza);
            } else {
                stream.send(Box::new(stanza)).await;
            }
        }
        self.release(stream, paced).await;
    }

    /// Send as many waiting messages as the limiter allows.
    async fn release(&mut self, stream: &StanzaStream, paced: &mut VecDeque<Stanza>) {
        while !paced.is_empty() {
            if !self.send_limiter.acquire(Instant::now()).is_zero() {
                return;
            }
            if let Some(stanza) = paced.pop_front() {
                stream.send(Box::new(stanza)).await;
            }
        }
    }

    fn report_drops(&mut self) {
        if self.last_drop_report.elapsed() < DROP_REPORT_EVERY {
            return;
        }
        let total = self.recv_limiter.take_dropped() + std::mem::take(&mut self.dropped_events);
        self.last_drop_report = Instant::now();
        if total > 0 {
            self.emit(IrcEvent::MessagesDropped {
                channel: None,
                count: total,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::ProxyConfig;

    #[test]
    fn stopping_an_upload_says_what_stopping_a_dcc_transfer_says() {
        assert_eq!(
            CANCELLED,
            crate::dcc::transfer::TransferError::Cancelled.to_string()
        );
    }

    #[test]
    fn the_first_connection_has_nothing_to_have_flapped() {
        assert!(!flapped(None, Instant::now()));
    }

    #[test]
    fn a_connection_that_was_just_made_and_is_already_gone_flapped() {
        let up = Instant::now();
        assert!(flapped(Some(up), up));
        assert!(flapped(Some(up), up + Duration::from_secs(5)));
        assert!(flapped(
            Some(up),
            up + STABLE_AFTER.saturating_sub(Duration::from_millis(1))
        ));
    }

    #[test]
    fn one_that_lasted_is_forgiven() {
        let up = Instant::now();
        assert!(!flapped(Some(up), up + STABLE_AFTER));
        assert!(!flapped(Some(up), up + Duration::from_secs(3600)));
    }

    #[test]
    fn a_clock_that_runs_backwards_does_not_panic() {
        let up = Instant::now() + Duration::from_secs(10);
        // `now` earlier than `up`: saturates to no time at all, which is flapping.
        assert!(flapped(Some(up), Instant::now()));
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

    fn account(port: u16) -> XmppConfig {
        XmppConfig {
            jid: "alice@example.org".to_owned(),
            password: "hunter2".to_owned().into(),
            host: Some("127.0.0.1".to_owned()),
            port: Some(port),
            rooms: Vec::new(),
            nickname: None,
            extra_root_cert: None,
            proxy: None,
            file_proxy: None,
        }
    }

    async fn wait_until_stopped(rx: &mut mpsc::Receiver<IrcEvent>) -> String {
        tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(event) = rx.recv().await {
                if let IrcEvent::Status {
                    status: ConnectionStatus::Disconnected,
                    detail,
                } = event
                {
                    return detail.unwrap_or_default();
                }
            }
            panic!("the actor ended");
        })
        .await
        .expect("the actor should say it stopped")
    }

    #[tokio::test]
    async fn a_new_proxy_ends_the_direct_connection_and_is_dialled_instead() {
        let (server, server_port) = listening().await;
        let (proxy, proxy_port) = listening().await;
        let (handle, _rx) = spawn(account(server_port));
        let direct = dialled(&server).await;

        handle.send(through(proxy_port)).await.unwrap();
        let _tunnel = dialled(&proxy).await;
        assert!(is_cut(direct).await, "the direct connection is still up");
        assert!(left_alone(&server).await, "it went direct again");

        handle.send(through(proxy_port)).await.unwrap();
        assert!(left_alone(&proxy).await, "it reconnected for nothing");
    }

    #[tokio::test]
    async fn disconnect_ends_a_login_that_is_still_being_made() {
        let (server, server_port) = listening().await;
        let (handle, mut rx) = spawn(account(server_port));
        let dialling = dialled(&server).await;
        handle
            .send(ClientCommand::Disconnect { reason: None })
            .await
            .unwrap();
        assert!(is_cut(dialling).await, "it would still have logged in");
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(ended.is_ok(), "the actor should have ended");
        assert!(left_alone(&server).await);
    }

    #[tokio::test]
    async fn a_held_connection_closes_and_dials_nothing_until_given_a_route() {
        let (server, server_port) = listening().await;
        let (proxy, proxy_port) = listening().await;
        let (handle, mut rx) = spawn(account(server_port));
        let direct = dialled(&server).await;

        handle.send(hold()).await.unwrap();
        assert_eq!(wait_until_stopped(&mut rx).await, "Tor is starting.");
        assert!(is_cut(direct).await);
        handle.send(ClientCommand::Reconnect).await.unwrap();
        assert!(left_alone(&server).await, "held, and it dialled");

        handle.send(through(proxy_port)).await.unwrap();
        let _tunnel = dialled(&proxy).await;
        assert!(left_alone(&server).await);
    }
}
