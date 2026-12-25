//! Data transfer objects for the Dart boundary.
//!
//! These deliberately mirror `ddirc_core`'s types rather than re-exporting
//! them. The core stays free of any Flutter or `flutter_rust_bridge` awareness,
//! nothing from the `irc` crate can leak into Dart, and the shapes here can be
//! tuned for Dart ergonomics without disturbing the core.

use std::collections::HashMap;

use ddirc_core::api::{events, types};
use ddirc_core::dcc;
use ddirc_core::media;
use ddirc_core::text::format;

/// Styling for a run of message text.
#[derive(Debug, Clone)]
pub struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub monospace: bool,
    pub inverse: bool,
    /// mIRC colour index, if any.
    pub fg: Option<u8>,
    pub bg: Option<u8>,
}

/// A run of message text sharing one style.
///
/// The text is guaranteed free of control characters: the core strips them
/// before this type is ever built.
#[derive(Debug, Clone)]
pub struct TextSpan {
    pub text: String,
    pub style: SpanStyle,
}

/// Connection lifecycle, for the status dot.
#[derive(Debug, Clone)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Registering,
    Connected,
    Reconnecting { retry_in_secs: u64, attempt: u32 },
}

/// How authentication resolved.
#[derive(Debug, Clone)]
pub enum AuthOutcome {
    /// Authenticated before joining anything.
    Sasl,
    /// Weaker: authenticated after connecting, so we were briefly present
    /// unauthenticated. Worth surfacing to the user.
    NickServFallback {
        reason: String,
    },
    Anonymous,
}

/// A channel member.
#[derive(Debug, Clone)]
pub struct MemberView {
    pub nick: String,
    /// Highest-privilege prefix, e.g. `@` or `+`.
    pub prefix: Option<String>,
    pub away: bool,
    /// Where this member belongs in the list, as an opaque string to compare.
    ///
    /// Carried so the UI can place one arriving nick without owning a second
    /// copy of the ordering rule. Never displayed; its contents are not a
    /// promise, only that comparing two of them gives the core's own order.
    pub sort_key: String,
}

/// One channel in the server's directory.
#[derive(Debug, Clone)]
pub struct ChannelListing {
    pub name: String,
    /// How many people are in it, as the server reported.
    pub users: u32,
    /// Already stripped of formatting codes; empty when there is none.
    pub topic: String,
}

/// What the server says about one nick. See `ddirc_core::api::types::WhoisInfo`.
#[derive(Debug, Clone)]
pub struct WhoisInfo {
    pub nick: String,
    /// False when the server said there is no such nick.
    pub found: bool,
    pub user: Option<String>,
    pub host: Option<String>,
    pub realname: Option<String>,
    pub server: Option<String>,
    pub server_info: Option<String>,
    pub account: Option<String>,
    pub channels: Vec<String>,
    pub idle_secs: Option<u64>,
    /// Seconds since the Unix epoch.
    pub signon_secs: Option<u64>,
    pub away: Option<String>,
    pub operator: bool,
    pub secure: bool,
}

impl From<types::WhoisInfo> for WhoisInfo {
    fn from(w: types::WhoisInfo) -> Self {
        Self {
            nick: w.nick,
            found: w.found,
            user: w.user,
            host: w.host,
            realname: w.realname,
            server: w.server,
            server_info: w.server_info,
            account: w.account,
            channels: w.channels,
            idle_secs: w.idle_secs,
            signon_secs: w.signon_secs,
            away: w.away,
            operator: w.operator,
            secure: w.secure,
        }
    }
}

/// Where a message was addressed.
#[derive(Debug, Clone)]
pub enum Target {
    Channel { name: String },
    Direct { nick: String },
}

/// A chat message, already sanitised.
#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub target: Target,
    pub sender: String,
    pub sender_prefix: Option<String>,
    pub spans: Vec<TextSpan>,
    /// True if we sent it, so the UI can align it opposite.
    pub is_self: bool,
    /// True if our nick was mentioned, for the highlight tint.
    pub is_mention: bool,
    pub is_action: bool,
    pub is_notice: bool,
    /// The server's id for this message, when it tags them.
    pub msgid: Option<String>,
    /// When the server says it was sent, in ms since the epoch. Prefer it over
    /// receipt time when present.
    pub server_time_ms: Option<i64>,
    /// What this answers, if it is a reply.
    pub reply_to: Option<ReplyRef>,
}

/// Whether a contact is there, as far as they have said. XMPP only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Offline,
    Available,
    Away,
    Dnd,
    ExtendedAway,
}

impl From<types::Availability> for Availability {
    fn from(a: types::Availability) -> Self {
        match a {
            types::Availability::Offline => Self::Offline,
            types::Availability::Available => Self::Available,
            types::Availability::Away => Self::Away,
            types::Availability::Dnd => Self::Dnd,
            types::Availability::ExtendedAway => Self::ExtendedAway,
        }
    }
}

impl From<Availability> for types::Availability {
    fn from(a: Availability) -> Self {
        match a {
            Availability::Offline => Self::Offline,
            Availability::Available => Self::Available,
            Availability::Away => Self::Away,
            Availability::Dnd => Self::Dnd,
            Availability::ExtendedAway => Self::ExtendedAway,
        }
    }
}

/// Who sees whose presence between us and a contact. XMPP only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subscription {
    /// Neither of us sees the other.
    Unlinked,
    /// We see them.
    To,
    /// They see us.
    From,
    Both,
}

impl From<types::Subscription> for Subscription {
    fn from(s: types::Subscription) -> Self {
        match s {
            types::Subscription::None => Self::Unlinked,
            types::Subscription::To => Self::To,
            types::Subscription::From => Self::From,
            types::Subscription::Both => Self::Both,
        }
    }
}

/// One person on the contact list. XMPP only.
#[derive(Debug, Clone)]
pub struct ContactView {
    pub jid: String,
    pub name: Option<String>,
    pub subscription: Subscription,
    /// We asked to see them and they have not answered.
    pub asked: bool,
    pub availability: Availability,
    pub status: String,
}

impl From<types::ContactView> for ContactView {
    fn from(c: types::ContactView) -> Self {
        Self {
            jid: c.jid,
            name: c.name,
            subscription: c.subscription.into(),
            asked: c.asked,
            availability: c.availability.into(),
            status: c.status,
        }
    }
}

/// What a reply answers. See `ddirc_core::text::reply`.
///
/// Any of it can be missing: a reply by tag alone has an id and nothing else,
/// and one by text alone has everything but the id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyRef {
    pub msgid: Option<String>,
    pub nick: String,
    pub excerpt: String,
}

impl From<types::ReplyRef> for ReplyRef {
    fn from(reply: types::ReplyRef) -> Self {
        Self {
            msgid: reply.msgid,
            nick: reply.nick,
            excerpt: reply.excerpt,
        }
    }
}

impl From<ReplyRef> for types::ReplyRef {
    fn from(reply: ReplyRef) -> Self {
        Self {
            msgid: reply.msgid,
            nick: reply.nick,
            excerpt: reply.excerpt,
        }
    }
}

/// Something that happened on a connection.
#[derive(Debug, Clone)]
pub enum IrcEvent {
    Status {
        status: ConnectionStatus,
        detail: Option<String>,
    },
    Registered {
        nick: String,
        network: Option<String>,
        auth: AuthOutcome,
    },
    NetworkNamed {
        network: String,
    },
    Message {
        message: ChatMessage,
    },
    Joined {
        channel: String,
        nick: String,
        is_self: bool,
    },
    Parted {
        channel: String,
        nick: String,
        is_self: bool,
        reason: Option<String>,
    },
    /// Somebody asks us into a channel.
    Invited {
        channel: String,
        by: String,
    },
    Quit {
        channel: String,
        nick: String,
        reason: Option<String>,
    },
    NickChanged {
        channel: String,
        old: String,
        new: String,
        is_self: bool,
    },
    TopicChanged {
        channel: String,
        topic: String,
        set_by: Option<String>,
    },
    /// The whole roster, for the two moments that need one: the end of a
    /// `NAMES` burst, and our own join.
    MemberList {
        channel: String,
        members: Vec<MemberView>,
    },
    /// One person arrived, left, was renamed, was opped, or went away.
    ///
    /// Applied to the roster the UI already holds: find the row filed under
    /// `previous`, and put `member` where it now belongs — or remove it, when
    /// `member` is null because they are gone.
    MemberChanged {
        channel: String,
        previous: String,
        member: Option<MemberView>,
    },
    ModeChanged {
        channel: String,
        by: Option<String>,
        affected: Vec<String>,
    },
    /// Messages discarded by flood protection or UI backpressure. Surfaced so a
    /// gap in a conversation is never silently mistaken for silence.
    MessagesDropped {
        channel: Option<String>,
        count: u64,
    },
    /// Someone offered to send a file, over DCC.
    ///
    /// Reported, never answered — nothing has been sent back and no
    /// connection has been made. Accepting means dialling an address a
    /// stranger chose, and that is the user's call.
    FileOffered {
        /// Names the offer for as long as it is worth answering. Passed back
        /// to accept or decline it, so the UI refers to an offer the core
        /// parsed rather than handing an address back across this boundary.
        id: u64,
        /// Where it arrived: a channel, or the sender's nick for a direct
        /// message.
        channel: String,
        from: String,
        offer: DccOffer,
    },
    /// Bytes are about to move: an offer was accepted, in one direction or the
    /// other. Carries everything a progress row needs, so nothing after it has
    /// to repeat itself.
    FileTransferStarted {
        id: u64,
        channel: String,
        filename: String,
        /// True when the file is arriving, false when it is leaving.
        incoming: bool,
        total: Option<u64>,
    },
    /// How far it has got. Dropped rather than queued when the UI is behind.
    FileTransferProgress {
        id: u64,
        transferred: u64,
    },
    /// It finished, one way or the other. `error` is `None` on success, and
    /// `path` is where an arriving file was saved.
    FileTransferEnded {
        id: u64,
        channel: String,
        filename: String,
        path: Option<String>,
        error: Option<String>,
    },
    /// What the server has, in answer to `list_channels`.
    ///
    /// Sent more than once for one request: each carries the busiest channels
    /// seen so far, so the list is replaced rather than appended to. `done`
    /// marks the last.
    ChannelList {
        channels: Vec<ChannelListing>,
        done: bool,
        /// True when there was more than the core kept, so the UI can say it
        /// is showing the busiest rather than all of them.
        truncated: bool,
    },
    /// The answer to `whois`.
    Whois(WhoisInfo),

    /// Someone on the contact list appeared or changed. An upsert, keyed by the
    /// address. XMPP only.
    Contact(ContactView),
    /// Someone left the contact list. XMPP only.
    ContactRemoved {
        jid: String,
    },
    /// Someone asks to see when we are online. Reported, never answered for the
    /// user: answer it with `answer_subscription`. XMPP only.
    SubscriptionRequest {
        jid: String,
    },
    /// A message already shown was corrected by its author. `msgid` is the id
    /// the line was shown under. XMPP only.
    MessageEdited {
        target: Target,
        msgid: String,
        sender: String,
        message: ChatMessage,
    },
    /// A message already shown was taken back by its author, and is to be
    /// removed. XMPP only.
    MessageRetracted {
        target: Target,
        msgid: String,
        sender: String,
    },
    /// The server takes file uploads, up to this many bytes. XMPP only.
    UploadAvailable {
        max_bytes: Option<u64>,
    },

    Error {
        message: String,
        fatal: bool,
    },
}

/// A file someone has offered to send.
///
/// The filename has already been reduced to something safe to create — no
/// directory separators, no `..`, no control characters — so it cannot name a
/// path outside wherever the app decides to put it. Everything else here is
/// the sender's claim and nothing more: `size` in particular is a number they
/// wrote, not a fact about a file.
#[derive(Debug, Clone)]
pub struct DccOffer {
    /// Safe to use as a name. Not necessarily what the sender typed.
    pub filename: String,

    /// Where to connect, as text. Absent for a reverse offer, where the
    /// sender is asking us to listen instead because they have no address to
    /// give out — behind NAT, or behind Tor.
    pub host: Option<String>,

    /// The port to connect to. Absent for a reverse offer.
    pub port: Option<u16>,

    /// How large the sender says it is.
    pub size: Option<u64>,

    /// Identifies a reverse offer when accepting it. Present exactly when
    /// this is one.
    pub token: Option<u64>,

    /// Whether [`Self::host`] is on a private network. Decided here so Dart does
    /// not hold a second copy of the address ranges: the card warns on this, and
    /// the core is what enforces the rule.
    pub local_network: bool,
}

/// A SOCKS5 proxy to dial through.
///
/// SOCKS5 only, which is what the transport supports and also what Tor's local
/// listener speaks. The tunnel carries the connection; TLS is still negotiated
/// end to end with the IRC server through it, so the proxy sees ciphertext to a
/// host it was told about and nothing more.
///
/// Dart resolves the app-wide setting against any per-server override before
/// building this, so `ServerConfig::proxy` is an answer rather than a policy.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    /// SOCKS5 username/password auth (RFC 1929). Both or neither.
    ///
    /// Sent to the proxy in the clear, before any TLS exists — it proves who
    /// you are to the proxy and protects nothing else.
    pub username: Option<String>,
    pub password: Option<String>,
}

/// How to reach a server.
///
/// TLS is not configurable — every connection uses it. Passwords arrive as
/// plain strings from Dart and are moved into zeroizing storage on the Rust
/// side immediately.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub nickname: String,
    pub alt_nicks: Vec<String>,
    pub username: Option<String>,
    pub realname: Option<String>,
    pub channels: Vec<String>,
    /// The passwords of those that have one, by channel name.
    pub channel_keys: Option<HashMap<String, String>>,
    pub sasl_account: Option<String>,
    pub sasl_password: Option<String>,
    pub nickserv_password: Option<String>,
    pub server_password: Option<String>,
    /// Dial through this proxy rather than connecting directly. There is no
    /// fallback: if it is set and unreachable, the connection fails.
    pub proxy: Option<ProxyConfig>,
    /// The proxy for files when the server itself is dialled without one,
    /// because it is on this machine and a proxy is in force everywhere else.
    pub file_proxy: Option<ProxyConfig>,
}

/// Which way a connection leaves this machine, changed while it is running.
#[derive(Debug, Clone)]
pub enum ConnectionRoute {
    /// Through `proxy`, or directly when it is null.
    Open {
        proxy: Option<ProxyConfig>,
        file_proxy: Option<ProxyConfig>,
    },
    /// Close the connection and make no other until told otherwise. The reason
    /// is shown to the user as the connection's status.
    Hold { reason: String },
}

impl From<ConnectionRoute> for ddirc_core::api::types::Route {
    fn from(route: ConnectionRoute) -> Self {
        match route {
            ConnectionRoute::Open { proxy, file_proxy } => Self::Open {
                proxy: proxy.map(Into::into),
                file_proxy: file_proxy.map(Into::into),
            },
            ConnectionRoute::Hold { reason } => Self::Hold { reason },
        }
    }
}

/// How to reach an XMPP account.
///
/// Separate from [`ServerConfig`] rather than a variant of it, because they
/// describe different things: an IRC network is a host and a nick, an XMPP
/// account is an address whose server is usually worked out from it. TLS is not
/// configurable here either. The password arrives as a plain string from Dart
/// and is moved into zeroizing storage on the Rust side immediately.
#[derive(Debug, Clone)]
pub struct XmppConfig {
    /// The account, as `name@example.org`.
    pub jid: String,
    pub password: String,
    /// Where to dial when that is not the address's own domain. TLS is still
    /// verified against the domain in `jid`.
    pub host: Option<String>,
    pub port: Option<u16>,
    /// Rooms to join once online, as `room@conference.example.org`.
    pub rooms: Vec<String>,
    /// The nick to use in rooms. Defaults to the part of the address before
    /// the `@`.
    pub nickname: Option<String>,
    /// Dial through this proxy rather than connecting directly. There is no
    /// fallback: if it is set and unreachable, the connection fails.
    pub proxy: Option<ProxyConfig>,
    /// The proxy for files when the server itself is dialled without one,
    /// because it is on this machine and a proxy is in force everywhere else.
    pub file_proxy: Option<ProxyConfig>,
}

/// What a connection test found, when it worked.
///
/// A failure is not one of these: it is the `Err` side of the call, and it is
/// already a sentence for the user rather than a code to be interpreted here.
#[derive(Debug, Clone)]
pub struct ProbeReport {
    /// The nickname the server actually gave us, which is not always the one
    /// that was asked for.
    pub nickname: String,
    /// How the server introduced itself, when it named itself at all.
    pub server: Option<String>,
    /// Whether the configured credentials were accepted.
    pub auth: AuthOutcome,
    /// How long the whole exchange took.
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------
// Conversions from the core's types.
// ---------------------------------------------------------------------------

impl From<ddirc_core::conn::probe::ProbeReport> for ProbeReport {
    fn from(report: ddirc_core::conn::probe::ProbeReport) -> Self {
        Self {
            nickname: report.nickname,
            server: report.server,
            auth: report.auth.into(),
            elapsed_ms: report.elapsed_ms,
        }
    }
}

impl From<format::SpanStyle> for SpanStyle {
    fn from(style: format::SpanStyle) -> Self {
        Self {
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            strikethrough: style.strikethrough,
            monospace: style.monospace,
            inverse: style.inverse,
            fg: style.fg,
            bg: style.bg,
        }
    }
}

impl From<format::TextSpan> for TextSpan {
    fn from(span: format::TextSpan) -> Self {
        Self {
            text: span.text,
            style: span.style.into(),
        }
    }
}

/// The one conversion that runs the other way.
///
/// Everything else here flows core → Dart, because everything else originates
/// on the wire. Stored history is the exception: it comes back *from* Dart on
/// its way into the message store, where it is re-encoded into the same mIRC
/// codes it arrived in so that reloading goes through the ordinary parser.
impl From<TextSpan> for format::TextSpan {
    fn from(span: TextSpan) -> Self {
        Self {
            text: span.text,
            style: format::SpanStyle {
                bold: span.style.bold,
                italic: span.style.italic,
                underline: span.style.underline,
                strikethrough: span.style.strikethrough,
                monospace: span.style.monospace,
                inverse: span.style.inverse,
                fg: span.style.fg,
                bg: span.style.bg,
            },
        }
    }
}

impl From<types::ConnectionStatus> for ConnectionStatus {
    fn from(status: types::ConnectionStatus) -> Self {
        match status {
            types::ConnectionStatus::Disconnected => Self::Disconnected,
            types::ConnectionStatus::Connecting => Self::Connecting,
            types::ConnectionStatus::Registering => Self::Registering,
            types::ConnectionStatus::Connected => Self::Connected,
            types::ConnectionStatus::Reconnecting {
                retry_in_secs,
                attempt,
            } => Self::Reconnecting {
                retry_in_secs,
                attempt,
            },
        }
    }
}

impl From<types::AuthOutcome> for AuthOutcome {
    fn from(auth: types::AuthOutcome) -> Self {
        match auth {
            types::AuthOutcome::Sasl => Self::Sasl,
            types::AuthOutcome::NickServFallback { reason } => Self::NickServFallback { reason },
            types::AuthOutcome::Anonymous => Self::Anonymous,
        }
    }
}

impl From<types::ChannelListing> for ChannelListing {
    fn from(listing: types::ChannelListing) -> Self {
        Self {
            name: listing.name,
            users: listing.users,
            topic: listing.topic,
        }
    }
}

impl From<types::MemberView> for MemberView {
    fn from(member: types::MemberView) -> Self {
        Self {
            nick: member.nick,
            prefix: member.prefix,
            away: member.away,
            sort_key: member.sort_key,
        }
    }
}

impl From<types::Target> for Target {
    fn from(target: types::Target) -> Self {
        match target {
            types::Target::Channel(name) => Self::Channel { name },
            types::Target::Direct(nick) => Self::Direct { nick },
        }
    }
}

impl From<types::ChatMessage> for ChatMessage {
    fn from(message: types::ChatMessage) -> Self {
        Self {
            target: message.target.into(),
            sender: message.sender,
            sender_prefix: message.sender_prefix,
            spans: message.spans.into_iter().map(Into::into).collect(),
            is_self: message.is_self,
            is_mention: message.is_mention,
            is_action: message.is_action,
            is_notice: message.is_notice,
            msgid: message.msgid,
            server_time_ms: message.server_time_ms,
            reply_to: message.reply_to.map(Into::into),
        }
    }
}

impl From<events::IrcEvent> for IrcEvent {
    fn from(event: events::IrcEvent) -> Self {
        match event {
            events::IrcEvent::Status { status, detail } => Self::Status {
                status: status.into(),
                detail,
            },
            events::IrcEvent::Registered {
                nick,
                network,
                auth,
            } => Self::Registered {
                nick,
                network,
                auth: auth.into(),
            },
            events::IrcEvent::NetworkNamed { network } => Self::NetworkNamed { network },
            events::IrcEvent::Message(message) => Self::Message {
                message: (*message).into(),
            },
            events::IrcEvent::Joined {
                channel,
                nick,
                is_self,
            } => Self::Joined {
                channel,
                nick,
                is_self,
            },
            events::IrcEvent::Parted {
                channel,
                nick,
                is_self,
                reason,
            } => Self::Parted {
                channel,
                nick,
                is_self,
                reason,
            },
            events::IrcEvent::Invited { channel, by } => Self::Invited { channel, by },
            events::IrcEvent::Quit {
                channel,
                nick,
                reason,
            } => Self::Quit {
                channel,
                nick,
                reason,
            },
            events::IrcEvent::NickChanged {
                channel,
                old,
                new,
                is_self,
            } => Self::NickChanged {
                channel,
                old,
                new,
                is_self,
            },
            events::IrcEvent::TopicChanged {
                channel,
                topic,
                set_by,
            } => Self::TopicChanged {
                channel,
                topic,
                set_by,
            },
            events::IrcEvent::MemberList { channel, members } => Self::MemberList {
                channel,
                members: members.into_iter().map(Into::into).collect(),
            },
            events::IrcEvent::MemberChanged {
                channel,
                previous,
                member,
            } => Self::MemberChanged {
                channel,
                previous,
                member: member.map(Into::into),
            },
            events::IrcEvent::ModeChanged {
                channel,
                by,
                affected,
            } => Self::ModeChanged {
                channel,
                by,
                affected,
            },
            events::IrcEvent::MessagesDropped { channel, count } => {
                Self::MessagesDropped { channel, count }
            }
            events::IrcEvent::Contact(contact) => Self::Contact((*contact).into()),
            events::IrcEvent::ContactRemoved { jid } => Self::ContactRemoved { jid },
            events::IrcEvent::SubscriptionRequest { jid } => Self::SubscriptionRequest { jid },
            events::IrcEvent::MessageEdited {
                target,
                msgid,
                sender,
                message,
            } => Self::MessageEdited {
                target: target.into(),
                msgid,
                sender,
                message: (*message).into(),
            },
            events::IrcEvent::MessageRetracted {
                target,
                msgid,
                sender,
            } => Self::MessageRetracted {
                target: target.into(),
                msgid,
                sender,
            },
            events::IrcEvent::UploadAvailable { max_bytes } => Self::UploadAvailable { max_bytes },
            events::IrcEvent::ChannelList {
                channels,
                done,
                truncated,
            } => Self::ChannelList {
                channels: channels.into_iter().map(Into::into).collect(),
                done,
                truncated,
            },
            events::IrcEvent::Whois(info) => Self::Whois((*info).into()),
            events::IrcEvent::FileOffered {
                id,
                channel,
                from,
                offer,
            } => Self::FileOffered {
                id,
                channel,
                from,
                offer: (*offer).into(),
            },
            events::IrcEvent::FileTransferStarted {
                id,
                channel,
                filename,
                incoming,
                total,
            } => Self::FileTransferStarted {
                id,
                channel,
                filename,
                incoming,
                total,
            },
            events::IrcEvent::FileTransferProgress { id, transferred } => {
                Self::FileTransferProgress { id, transferred }
            }
            events::IrcEvent::FileTransferEnded {
                id,
                channel,
                filename,
                path,
                error,
            } => Self::FileTransferEnded {
                id,
                channel,
                filename,
                path,
                error,
            },
            events::IrcEvent::Error { message, fatal } => Self::Error { message, fatal },
        }
    }
}

impl From<dcc::DccOffer> for DccOffer {
    fn from(offer: dcc::DccOffer) -> Self {
        let local_network = offer.destination() == Some(dcc::Destination::LocalNetwork);
        Self {
            local_network,
            filename: offer.filename,
            // Rendered here rather than on the far side: Dart has no address
            // type, and formatting an `IpAddr` in two places is how the two
            // spellings of an IPv6 address drift apart.
            host: offer.addr.map(|a| a.to_string()),
            port: offer.port,
            size: offer.size,
            token: offer.token,
        }
    }
}

impl From<ServerConfig> for types::ServerConfig {
    fn from(config: ServerConfig) -> Self {
        /// Move a Dart-supplied secret into zeroizing storage, dropping empties
        /// so a blank text field is not mistaken for a real password.
        fn secret(value: Option<String>) -> Option<zeroize::Zeroizing<String>> {
            value.filter(|v| !v.is_empty()).map(zeroize::Zeroizing::new)
        }

        Self {
            host: config.host,
            port: config.port,
            nickname: config.nickname,
            alt_nicks: config.alt_nicks,
            username: config.username.filter(|v| !v.is_empty()),
            realname: config.realname.filter(|v| !v.is_empty()),
            channels: config.channels,
            channel_keys: config
                .channel_keys
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, key)| !key.is_empty())
                .map(|(channel, key)| (channel.to_lowercase(), zeroize::Zeroizing::new(key)))
                .collect(),
            sasl_account: config.sasl_account.filter(|v| !v.is_empty()),
            sasl_password: secret(config.sasl_password),
            nickserv_password: secret(config.nickserv_password),
            server_password: secret(config.server_password),
            // Not exposed to Dart on purpose: trusting an extra certificate is
            // a test-only affordance, and an app-settable one would be a way to
            // talk the client into trusting an attacker's certificate.
            extra_root_cert: None,
            proxy: config.proxy.map(Into::into),
            file_proxy: config.file_proxy.map(Into::into),
        }
    }
}

impl From<XmppConfig> for ddirc_core::xmpp::config::XmppConfig {
    fn from(config: XmppConfig) -> Self {
        Self {
            jid: config.jid,
            password: zeroize::Zeroizing::new(config.password),
            host: config.host.filter(|v| !v.trim().is_empty()),
            port: config.port.filter(|p| *p != 0),
            rooms: config.rooms,
            nickname: config.nickname.filter(|v| !v.trim().is_empty()),
            // Not exposed to Dart, for the reason it is not on `ServerConfig`.
            extra_root_cert: None,
            proxy: config.proxy.map(Into::into),
            file_proxy: config.file_proxy.map(Into::into),
        }
    }
}

impl From<ProxyConfig> for types::ProxyConfig {
    fn from(proxy: ProxyConfig) -> Self {
        Self {
            host: proxy.host,
            port: proxy.port,
            // Empty is the same as absent here. A blank field in the settings
            // form must not read as a one-character credential, which SOCKS5
            // would happily encode and the proxy would then reject.
            username: proxy.username.filter(|v| !v.is_empty()),
            password: proxy
                .password
                .filter(|v| !v.is_empty())
                .map(zeroize::Zeroizing::new),
        }
    }
}

// ---------------------------------------------------------------------------
// Removing metadata from an outgoing file.
// ---------------------------------------------------------------------------

/// One thing taken out of a file.
#[derive(Debug, Clone)]
pub struct RemovedItem {
    /// What it was: `"EXIF"`, `"XMP"`, `"comment"`, and so on.
    pub what: String,
    pub bytes: u64,
}

/// What happened when a file was cleaned.
///
/// Four outcomes rather than a `Result`, because the caller has a different
/// decision to make in each: only one of them produces new bytes, and only one
/// of them is a reason to stop.
#[derive(Debug, Clone)]
pub enum CleanOutcome {
    /// Metadata was found and removed. `bytes` is the file to send.
    Cleaned {
        bytes: Vec<u8>,
        /// `"JPEG"`, `"PNG"`, `"GIF"` or `"WebP"`.
        kind: String,
        removed: Vec<RemovedItem>,
    },
    /// A supported image that had nothing to remove — a screenshot, usually.
    ///
    /// Deliberately not `Cleaned` with an empty list: the honest thing to tell
    /// someone is "there was nothing in it", not "it has been cleaned", which
    /// sounds like work was done and invites trust in the wrong place. The
    /// original bytes are unchanged, so none are sent back across the bridge.
    AlreadyClean { kind: String },
    /// Not an image this can rewrite. Not an error: the caller may still want
    /// to send it, and now knows it was not cleaned.
    NotAnImage,
    /// A supported format that did not parse. Worth separating from
    /// `NotAnImage`, because this one probably means a damaged file.
    Malformed { detail: String },
}

/// Remove everything an image carries beyond the picture.
///
/// Rewrites the container; the image data is copied across untouched, so the
/// pixels are byte-identical and nothing is lost to a re-compress.
impl From<Result<media::Stripped, media::StripError>> for CleanOutcome {
    fn from(result: Result<media::Stripped, media::StripError>) -> Self {
        match result {
            Ok(stripped) if stripped.was_already_clean() => Self::AlreadyClean {
                kind: stripped.kind.as_str().to_owned(),
            },
            Ok(stripped) => Self::Cleaned {
                kind: stripped.kind.as_str().to_owned(),
                removed: stripped
                    .removed
                    .iter()
                    .map(|r| RemovedItem {
                        what: r.what.to_owned(),
                        bytes: r.bytes as u64,
                    })
                    .collect(),
                bytes: stripped.bytes,
            },
            Err(media::StripError::Unsupported | media::StripError::Empty) => Self::NotAnImage,
            Err(e) => Self::Malformed {
                detail: e.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-pixel PNG carrying a text chunk, built by hand.
    fn png(with_text: bool) -> Vec<u8> {
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = (data.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0; 4]);
            out
        }
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend_from_slice(&chunk(b"IHDR", &[0; 13]));
        if with_text {
            out.extend_from_slice(&chunk(b"tEXt", b"Software\0Private Editor"));
        }
        out.extend_from_slice(&chunk(b"IDAT", b"px"));
        out.extend_from_slice(&chunk(b"IEND", b""));
        out
    }

    #[test]
    fn a_file_with_metadata_comes_back_cleaned_and_says_what_went() {
        let outcome = CleanOutcome::from(media::strip(&png(true)));
        let CleanOutcome::Cleaned {
            bytes,
            kind,
            removed,
        } = outcome
        else {
            panic!("expected Cleaned, got {outcome:?}");
        };
        assert_eq!(kind, "PNG");
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].what, "text");
        assert!(removed[0].bytes > 0);
        assert!(!bytes.windows(7).any(|w| w == b"Private"));
    }

    #[test]
    fn a_file_with_nothing_in_it_is_not_reported_as_cleaned() {
        // "Cleaned, removed nothing" sounds like work was done. "There was
        // nothing in it" is what actually happened, and the two invite very
        // different amounts of trust.
        let outcome = CleanOutcome::from(media::strip(&png(false)));
        assert!(
            matches!(outcome, CleanOutcome::AlreadyClean { ref kind } if kind == "PNG"),
            "{outcome:?}"
        );
    }

    #[test]
    fn something_that_is_not_an_image_is_not_an_error() {
        // The caller may still want to send it. It just has to know that
        // nothing was removed from it.
        for not_an_image in [&b"%PDF-1.7"[..], &b""[..], &b"hello"[..]] {
            let outcome = CleanOutcome::from(media::strip(not_an_image));
            assert!(matches!(outcome, CleanOutcome::NotAnImage), "{outcome:?}");
        }
    }

    #[test]
    fn a_damaged_image_is_told_apart_from_a_non_image() {
        // This one probably means a truncated download rather than a file
        // picked by mistake, and the user can act on the difference.
        let truncated = &png(true)[..20];
        let outcome = CleanOutcome::from(media::strip(truncated));
        assert!(
            matches!(outcome, CleanOutcome::Malformed { .. }),
            "{outcome:?}"
        );
    }
}
