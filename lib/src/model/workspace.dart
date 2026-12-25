import 'dart:async';

import 'package:flutter/widgets.dart';

import '../rust/api/client.dart' as core;
import '../rust/api/types.dart';
import 'errors.dart';
import 'log.dart';
import 'personas.dart';
import 'profile.dart';
import 'proxy.dart';
import 'session.dart';
import 'settings.dart';

/// Every network the user is connected to at once.
///
/// The Rust core already keys connections by id and runs each in its own actor,
/// so several at a time costs nothing structurally — this class is only the
/// bookkeeping the UI needs: which profiles are live, which one is in front,
/// and how much unread each is holding.
///
/// Also keeps every live connection on the route the settings ask for. A
/// connection is given its route when it opens and reconnects by itself for as
/// long as it lives, so without this, a network opened before Tor was switched
/// on went on reconnecting directly, for hours, under a settings page that said
/// everything went through Tor.
class Workspace extends ChangeNotifier {
  Workspace({
    required this.profiles,
    required this.settings,
    required this.proxies,
    this.onLine,
    this.onRead,
    this.inFront,
  }) {
    // Tor's comings and goings arrive this way too: [ProxySettings] forwards
    // them.
    proxies.addListener(_routesChanged);
  }

  final ProfileStore profiles;
  final AppSettings settings;

  /// Passed down to every session, with the session added so a listener can
  /// tell which network a line arrived on.
  ///
  /// Injected from above rather than acted on here. What is done with a line —
  /// deciding whether it is worth a notification, wording one, raising it on
  /// whichever platform this is — needs to know things a model has no business
  /// knowing, starting with whether the window is in front. So this class
  /// carries the hook and none of the judgement.
  final void Function(SessionModel, Conversation, ChatLine)? onLine;

  /// The same, for a conversation being opened and therefore seen.
  final void Function(SessionModel, Conversation)? onRead;

  /// Whether somebody is looking at the app at all: in front, and not locked.
  /// Given from above for the reason [onLine] is.
  final bool Function()? inFront;

  bool get _inFront => inFront?.call() ?? true;

  /// The app came back to the front, or was unlocked. What is on screen now has
  /// been seen.
  void lookedAt() {
    if (_inFront) active?.lookedAt();
  }

  /// Networks whose server has let them in, as against ones still trying.
  int get onlineCount => _sessions.values
      .where((s) => s.status is ConnectionStatus_Connected)
      .length;

  /// The app-wide proxy, listened to for as long as this lives.
  final ProxySettings proxies;

  /// What each live connection was last told about its way out.
  final Map<String, _Routed> _routed = {};
  bool _routesDirty = false;

  final Map<String, SessionModel> _sessions = {};
  final Map<String, String> _failures = {};
  final Set<String> _connecting = {};
  String? _active;
  bool _startedAutomatic = false;
  bool _closed = false;

  /// Live sessions, in the order their profiles are saved, so the rail does
  /// not reshuffle as connections come and go.
  List<SessionModel> get sessions => [
    for (final profile in profiles.profiles)
      if (_sessions[profile.id] != null) _sessions[profile.id]!,
  ];

  SessionModel? get active => _active == null ? null : _sessions[_active];
  String? get activeProfileId => _active;

  SessionModel? sessionFor(String profileId) => _sessions[profileId];

  /// The badge numbers the rail last repainted with, per profile.
  ///
  /// The workspace forwards a session's news so the rail can show it, and the
  /// rail reads exactly two numbers off a session: unread, and mentions. So
  /// those two are what a forward is *for*, and anything else the session
  /// changed is news only to the screen already listening to it directly.
  ///
  /// This matters most in the ordinary case. A message arriving in the
  /// conversation you are reading leaves both numbers at zero — it is already
  /// read — so forwarding it repainted every network mark, the profile list
  /// and the whole session subtree to show nothing that had changed.
  ///
  /// With them, whether it is connected at all, which is what the tray and the
  /// background notification count.
  final Map<String, (int, int, bool)> _badges = {};

  /// Held so it can be removed again. `addListener(notifyListeners)` could be
  /// undone by name; a closure cannot.
  final Map<String, VoidCallback> _forwarders = {};

  /// Forward this session's news to the workspace, but only the part of it
  /// the workspace draws.
  VoidCallback _watch(String profileId, SessionModel session) {
    (int, int, bool) read() => (
      session.totalUnread,
      session.totalMentions,
      session.status is ConnectionStatus_Connected,
    );

    void forward() {
      final badge = read();
      if (_badges[profileId] == badge) return;
      _badges[profileId] = badge;
      notifyListeners();
    }

    _badges[profileId] = read();
    _forwarders[profileId] = forward;
    session.addListener(forward);
    return forward;
  }

  void _unwatch(String profileId, SessionModel session) {
    final forward = _forwarders.remove(profileId);
    if (forward != null) session.removeListener(forward);
    _badges.remove(profileId);
  }

  bool isConnecting(String profileId) => _connecting.contains(profileId);
  bool isConnected(String profileId) => _sessions.containsKey(profileId);

  /// Why the last connection attempt for this profile failed, if it did.
  String? failureFor(String profileId) => _failures[profileId];

  int unreadFor(String profileId) => _sessions[profileId]?.totalUnread ?? 0;

  /// Unread on every network together, for the one mark a phone has room for.
  int get unreadAnywhere =>
      _sessions.values.fold(0, (sum, session) => sum + session.totalUnread);

  int mentionsFor(String profileId) => _sessions[profileId]?.totalMentions ?? 0;

  void select(String profileId) {
    if (!_sessions.containsKey(profileId)) return;
    _active = profileId;
    lookedAt();
    notifyListeners();
  }

  /// Connect every profile marked to connect at launch.
  ///
  /// All at once and none of them awaited: a network that is slow or refusing
  /// connections must not hold up the others, and none of them may hold up the
  /// first frame. Failures land in [failureFor] like any other, so a server
  /// that is down at launch is reported where the user would look anyway
  /// rather than interrupting a startup they did not ask to be part of.
  ///
  /// Which network you land on is decided here rather than by whichever
  /// connection wins the race — otherwise the window you open into would
  /// depend on how fast each server answered that morning. The first marked
  /// profile in saved order takes the selection; if it fails, whichever else
  /// arrives first is shown, so a launch that connected *something* never
  /// lands on an empty screen.
  ///
  /// Runs once per launch, however many times it is called.
  Future<void> connectAutomatic() async {
    if (_startedAutomatic) return;
    _startedAutomatic = true;

    final marked = automatic;
    if (marked.isEmpty) return;

    for (final profile in marked) {
      unawaited(connect(profile, focus: profile.id == marked.first.id));
    }
  }

  /// The profiles [connectAutomatic] will open, in the order it opens them.
  ///
  /// Separated so the ordering — the part with a decision in it — can be
  /// tested. The connecting itself crosses the FFI and cannot run in a widget
  /// test.
  @visibleForTesting
  List<Profile> get automatic => [
    for (final profile in profiles.profiles)
      if (profile.autoConnect) profile,
  ];

  /// Whether [connectAutomatic] has already run this launch.
  @visibleForTesting
  bool get startedAutomatic => _startedAutomatic;

  /// Connect a saved profile, or bring it to the front if it is already up.
  ///
  /// Returns an error to show inline, or null on success.
  ///
  /// `focus` is false only for connections the user did not just ask for — the
  /// ones made on their behalf at launch. Those still take the selection when
  /// nothing else holds it.
  Future<String?> connect(Profile profile, {bool focus = true}) async {
    if (_sessions.containsKey(profile.id)) {
      select(profile.id);
      return null;
    }
    if (_connecting.contains(profile.id)) return null;

    _connecting.add(profile.id);
    _failures.remove(profile.id);
    notifyListeners();

    try {
      // Read the secrets here and hand them straight to the core, which
      // zeroizes each after it is used. None of them are ever held on the
      // profile.
      final password = profile.usesPassword
          ? await profiles.passwordFor(profile.id)
          : null;
      // Everything else that has to be waited for, before the route is settled.
      //
      // The server password and NickServ password are read whatever the profile
      // says - a missing key is just a fast null, and neither has a companion
      // field to gate the read on the way SASL's account does. An XMPP account
      // has neither, nor a persona, so for one none of it is read.
      final irc = !profile.isXmpp;
      final serverPassword = irc
          ? await profiles.serverPasswordFor(profile.id)
          : null;
      final nickservPassword = irc
          ? await profiles.nickservPasswordFor(profile.id)
          : null;
      final channelKeys = irc && profile.channels.isNotEmpty
          ? await profiles.channelKeysFor(profile.id)
          : null;
      // An identity's nick stands in for the one typed on the profile. Minted
      // once and remembered per network, so a reconnect is the same handle;
      // resolved here rather than on the profile because it lives in the
      // store.
      final personaNick = irc && profile.usesPersona
          ? await Personas.instance.nickFor(profile.personaId!, profile.id)
          : null;

      // Settled here, once, rather than inside the core: the choice between
      // the app-wide proxy and this server's own is the app's to make, and
      // the core is better off being handed an answer.
      //
      // Last, and with nothing waited for between it and the dial. Reading the
      // keychain takes a while, and a network whose route was settled before
      // that dialled directly although Tor had been switched on by then.
      final (builtIn, proxy, route) = await _whileUnchanged(
        () async => (
          proxies.route == ProxyRoute.builtIn,
          await resolveProxy(profile, proxies, profiles),
          // The same answer with the proxy for files in it. A hold is not one
          // of the possible starts; it is applied below, once there is a
          // connection to apply it to.
          await resolveRoute(profile, proxies, profiles),
        ),
      );
      final fileProxy = route is ConnectionRoute_Open ? route.fileProxy : null;
      if (proxy != null) {
        AppLog.instance.debug(
          '[${profile.serverName}] connecting through SOCKS5 '
          '${proxy.host}:${proxy.port}',
        );
      }

      final BigInt id;
      final ServerConfig config;
      if (profile.isXmpp) {
        id = await core.connectXmpp(
          config: profile.toXmppConfig(
            password: password,
            proxy: proxy,
            fileProxy: fileProxy,
          ),
        );
        config = profile.toDisplayConfig(proxy: proxy, fileProxy: fileProxy);
      } else {
        config = profile.toConfig(
          saslPassword: password,
          serverPassword: serverPassword,
          nickservPassword: nickservPassword,
          channelKeys: channelKeys,
          proxy: proxy,
          fileProxy: fileProxy,
          nicknameOverride: personaNick,
        );
        id = await core.connect(config: config);
      }

      late final SessionModel session;
      session = SessionModel(
        connectionId: id,
        profileId: profile.id,
        config: config,
        settings: settings,
        isXmpp: profile.isXmpp,
        onLine: onLine == null
            ? null
            : (conversation, line) => onLine!(session, conversation, line),
        onRead: onRead == null
            ? null
            : (conversation) => onRead!(session, conversation),
        inView: () => _active == profile.id && _inFront,
      )..start();
      // One listener per session, forwarded so the whole workspace repaints
      // when any network has news — that is what the rail badges read, and
      // [_watch] keeps the forward to exactly that.
      _watch(profile.id, session);

      _sessions[profile.id] = session;
      _routed[profile.id] = _Routed(
        profile,
        ConnectionRoute_Open(proxy: proxy, fileProxy: fileProxy),
        viaTor: builtIn,
      );
      // Tor may still be starting, and the settings may have changed while the
      // keychain was being read.
      await _reroute(profile.id);
      if (_sessions[profile.id] != session) return _failures[profile.id];
      if (focus || _active == null) _active = profile.id;
      return null;
    } catch (e) {
      final message = describeError(e);
      _failures[profile.id] = message;
      AppLog.instance.debug(
        '[${profile.serverName}] could not connect: $message',
      );
      return message;
    } finally {
      _connecting.remove(profile.id);
      notifyListeners();
    }
  }

  /// Disconnect one network and close its conversations.
  void disconnect(String profileId) {
    final session = _sessions.remove(profileId);
    if (session == null) return;
    _routed.remove(profileId);
    _unwatch(profileId, session);
    session.dispose();

    if (_active == profileId) {
      // Fall back to whatever else is still connected, so disconnecting one
      // network never leaves the user staring at nothing while others are up.
      _active = _sessions.keys.isEmpty ? null : _sessions.keys.last;
      lookedAt();
    }
    notifyListeners();
  }

  /// Stop waiting out the backoff and try again now.
  ///
  /// This used to tear the connection down and build a new one, because the
  /// core had no way to be told to hurry. That worked, but it threw the
  /// scrollback away every time — the user pressed retry and lost the
  /// conversation they were retrying to get back to.
  ///
  /// The core now takes a reconnect command, so the actor counting down is
  /// woken in place and everything it holds survives. A profile with no live
  /// session still falls back to dialling from scratch: there is no actor to
  /// wake, which is the case after a fatal error stopped the connection for
  /// good.
  Future<String?> reconnect(Profile profile) async {
    final session = _sessions[profile.id];
    if (session == null) return connect(profile);
    // Pressing the button is what a network waiting after Tor was switched off
    // is waiting for.
    await _reroute(profile.id, asked: true);
    if (_sessions[profile.id] == session) await session.retryNow();
    return null;
  }

  /// The settings say something else about where connections go.
  ///
  /// Gathered rather than acted on one by one: Tor reports its progress through
  /// the same listener, dozens of times while it starts.
  void _routesChanged() {
    _changes++;
    if (_routesDirty || _closed) return;
    _routesDirty = true;
    scheduleMicrotask(() {
      _routesDirty = false;
      for (final id in _sessions.keys.toList()) {
        unawaited(_reroute(id));
      }
    });
  }

  /// How often the proxy settings have changed.
  int _changes = 0;

  /// Do [work] again for as long as the settings change under it.
  ///
  /// Finding a route reads the keychain, and an answer the settings have moved
  /// on from is not a slightly old one: it can be a direct connection from
  /// before Tor was switched on.
  Future<T> _whileUnchanged<T>(Future<T> Function() work) async {
    while (true) {
      final before = _changes;
      final answer = await work();
      if (before == _changes) return answer;
    }
  }

  /// Bring one live connection into line with the settings.
  ///
  /// [asked] is true when the user has just pressed the button on this very
  /// network, which is the only thing that lets a connection lose the proxy it
  /// had. Everything else that could take it away - Tor switched off, a proxy
  /// no longer used - leaves the network closed and waiting. Someone who used
  /// Tor for a network did not say, by turning Tor off, that the network may
  /// now see their address.
  ///
  /// One at a time per connection, in the order asked for. Each reads the
  /// settings when its turn comes, so the last one always leaves the connection
  /// where the settings are; two at once could reach the core in either order
  /// and leave it where they were.
  Future<void> _reroute(String profileId, {bool asked = false}) async {
    final routed = _routed[profileId];
    if (routed == null) return;
    final turn = routed.queue.then((_) => _settle(profileId, routed, asked));
    routed.queue = turn;
    await turn;
  }

  Future<void> _settle(String profileId, _Routed routed, bool asked) async {
    final session = _sessions[profileId];
    if (session == null || _routed[profileId] != routed) return;
    // Read again: it may have been edited since it was connected. The app's own
    // server is not always in the store, hence the one it was connected with.
    //
    // Except for the host. The connection is to the one it was made to, and
    // going by the edited one let a network be taken for a server on this
    // machine, which needs no proxy, while it was still talking to another.
    final profile = (profiles.byId(profileId) ?? routed.profile).copyWith(
      host: routed.profile.host,
    );
    var (builtIn, route) = await _whileUnchanged(() async {
      final builtIn = proxies.route == ProxyRoute.builtIn;
      if (builtIn) routed.viaTor = true;
      return (builtIn, await resolveRoute(profile, proxies, profiles));
    });
    // Closed in the meantime.
    if (_routed[profileId] != routed) return;

    if (route is ConnectionRoute_Open && !asked && !isLoopback(profile.host)) {
      final to = route.proxy == null
          ? 'directly'
          : 'through ${route.proxy!.label}';
      if (routed.viaTor && !builtIn) {
        route = ConnectionRoute.hold(
          reason: 'Tor was switched off. Press Retry now to connect $to.',
        );
      } else if (routed.open.proxy != null && route.proxy == null) {
        route = ConnectionRoute.hold(
          reason: 'The proxy was switched off. Press Retry now to connect $to.',
        );
      }
    }
    if (route == routed.told) return;

    try {
      await core.setRoute(id: session.connectionId, route: route);
    } catch (e) {
      if (_routed[profileId] != routed) return;
      // It could not be told, so it cannot be left up on the old route.
      final message = describeError(e);
      disconnect(profileId);
      _failures[profileId] = message;
      notifyListeners();
      return;
    }
    if (_routed[profileId] != routed) return;
    routed.told = route;
    if (route is ConnectionRoute_Open) {
      routed.open = route;
      routed.viaTor = builtIn;
      session.routeChanged(route.proxy, route.fileProxy);
    }
  }

  /// Called when a profile is deleted: its connection must not outlive it.
  void forget(String profileId) {
    disconnect(profileId);
    _failures.remove(profileId);
  }

  /// Close every live connection, telling each server why.
  ///
  /// Separate from [dispose], and safe to call twice, because quitting closes
  /// the connections first and tears the window down second — and the teardown
  /// runs the widget tree's own dispose on its way out, which arrives back
  /// here. Disposing a [ChangeNotifier] twice throws; saying goodbye twice
  /// should not.
  void closeAll() {
    if (_closed) return;
    _closed = true;
    proxies.removeListener(_routesChanged);
    for (final entry in _sessions.entries) {
      final session = entry.value;
      _unwatch(entry.key, session);
      // Sends a QUIT, so the servers hear it from us rather than finding out
      // when the socket dies two minutes later.
      session.dispose();
    }
    _sessions.clear();
    _routed.clear();
  }

  @override
  void dispose() {
    closeAll();
    super.dispose();
  }
}

/// What one live connection has been told about its way out.
class _Routed {
  _Routed(this.profile, ConnectionRoute_Open route, {required this.viaTor})
    : open = route,
      told = route;

  /// The profile it was connected with.
  final Profile profile;

  /// The last route it was given to connect by.
  ConnectionRoute_Open open;

  /// The last thing it was told, which may have been to wait.
  ConnectionRoute told;

  /// Whether built-in Tor has been in force since it was last given a route.
  bool viaTor;

  /// The changes still being carried out. Never completes with an error.
  Future<void> queue = Future.value();
}

/// Makes the [Workspace] available to the widget tree.
class WorkspaceScope extends InheritedNotifier<Workspace> {
  const WorkspaceScope({
    super.key,
    required Workspace workspace,
    required super.child,
  }) : super(notifier: workspace);

  /// For a widget that can do without: a conversation shown on its own.
  static Workspace? maybeOf(BuildContext context) =>
      context.dependOnInheritedWidgetOfExactType<WorkspaceScope>()?.notifier;

  static Workspace of(BuildContext context) {
    final scope = context.dependOnInheritedWidgetOfExactType<WorkspaceScope>();
    assert(scope?.notifier != null, 'No WorkspaceScope above this widget');
    return scope!.notifier!;
  }
}
