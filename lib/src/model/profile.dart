import 'dart:async';
import 'dart:convert';

import 'package:flutter/widgets.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';

import 'secrets.dart';

import 'package:shared_preferences/shared_preferences.dart';

import '../rust/api/types.dart';
import 'proxy.dart';

/// What a saved account speaks.
///
/// Stored by name, and read back as [irc] for anything it does not recognise,
/// which includes every profile saved before XMPP existed: those are IRC, and
/// must stay exactly what they were.
enum NetworkProtocol {
  irc,
  xmpp;

  static NetworkProtocol byName(Object? name) => name == 'xmpp' ? xmpp : irc;
}

/// The part of an account address after the `@`, which is the server it lives
/// on. Anything after a `/` is a resource and not part of the address.
String jidDomain(String jid) => jid.trim().split('/').first.split('@').last;

/// What is wrong with an account address, in words, or null if nothing is.
///
/// Deliberately shallow: it catches the mistakes a person makes typing one -
/// a missing name, a space, a stray resource - and leaves the rest to the core,
/// which validates properly and says so before it dials. An address with a
/// resource (`name@example.org/phone`) is refused rather than trimmed, because
/// the resource is the server's to assign and silently dropping it would hide
/// that the user expected something different.
String? jidProblem(String jid) {
  const shape = 'An account address looks like name@example.org.';
  final text = jid.trim();
  if (text.isEmpty) return 'Enter your account address — $shape';
  if (RegExp(r'\s').hasMatch(text)) return 'An address has no spaces. $shape';
  if (text.contains('/')) {
    return 'Leave off anything after a "/" — the server chooses that part.';
  }
  final parts = text.split('@');
  if (parts.length != 2 || parts.any((p) => p.isEmpty)) return shape;
  return null;
}

/// What is wrong with a room address, or null. The same depth as [jidProblem].
///
/// A room is an address like any other, which is also why a `#channel` is not
/// one: the people most likely to type that are people who have used IRC, and
/// telling them what a room looks like here is kinder than a rejected join.
String? roomProblem(String room) {
  final text = room.trim();
  final shape =
      '"$text" is not a room address. Rooms look like '
      'room@conference.example.org.';
  if (text.isEmpty || RegExp(r'[\s#/]').hasMatch(text)) return shape;
  final parts = text.split('@');
  if (parts.length != 2 || parts.any((p) => p.isEmpty)) return shape;
  return null;
}

/// A saved server, ready to connect to.
///
/// Everything here except the SASL password is ordinary configuration and is
/// stored as such. The password never lives on this object beyond the moment
/// it is being read from or written to secure storage — see [ProfileStore].
@immutable
class Profile {
  const Profile({
    required this.id,
    required this.name,
    required this.host,
    required this.port,
    required this.nickname,
    this.altNicks = const [],
    this.channels = const [],
    this.saslAccount,
    this.proxyMode = ProxyMode.followDefault,
    this.proxy,
    this.autoConnect = false,
    this.personaId,
    this.protocol = NetworkProtocol.irc,
  });

  /// Stable across renames, because it keys both the stored password and the
  /// per-channel notification settings.
  final String id;

  /// What the user calls this network. Defaults to the host.
  final String name;

  /// Which protocol this account speaks.
  ///
  /// The fields below are shared, and read differently for XMPP rather than
  /// duplicated: [nickname] holds the account address (`name@example.org`),
  /// [channels] the rooms to join, and [host] and [port] are an optional
  /// override of where to dial, with an empty [host] meaning "the server the
  /// address names". Keeping one shape means the rail, the store, the session
  /// and the `.irc` file all keep working without knowing about the second
  /// protocol.
  final NetworkProtocol protocol;

  final String host;
  final int port;
  final String nickname;
  final List<String> altNicks;
  final List<String> channels;
  final String? saslAccount;

  /// Where this server's proxy comes from. Defaults to the app-wide setting,
  /// which is also what a profile saved before proxies existed reads back as.
  final ProxyMode proxyMode;

  /// This server's own proxy. Only consulted when [proxyMode] is
  /// [ProxyMode.custom]; kept when it is not, so switching away and back does
  /// not mean typing the address again.
  final ProxyEndpoint? proxy;

  /// Connect this network when the app starts.
  ///
  /// Off, and off for every profile saved before this existed. Launching into
  /// connections nobody asked for is the kind of default that has to be opted
  /// into rather than out of.
  final bool autoConnect;

  /// Which of the user's identities this network connects as, or null to use
  /// the fixed [nickname] typed here.
  ///
  /// When set, the app connects under a random per-network nick belonging to
  /// that identity rather than [nickname] — the whole point being that the
  /// same person looks like nobody in particular, and like nobody they are on
  /// any other network. Resolved at connect time, because the nick lives in
  /// the history store and only exists once that is open. See `Personas`.
  final String? personaId;

  bool get isXmpp => protocol == NetworkProtocol.xmpp;

  /// Whether this network hides behind one of the user's identities.
  ///
  /// Never for XMPP: an identity is a random per-network IRC nick, and an XMPP
  /// account is an address someone gave you, not a handle you mint.
  bool get usesPersona => personaId != null && !isXmpp;

  bool get usesSasl => (saslAccount ?? '').isNotEmpty;

  /// Whether this profile has a password in the keychain: an IRC network's
  /// SASL password, or an XMPP account's, which is stored in the same place.
  ///
  /// The distinction matters in [ProfileStore.save], which drops a password
  /// nothing can use. For IRC that is a password with no SASL account; for
  /// XMPP there is no such companion field, and the password is the whole
  /// point.
  bool get usesPassword => isXmpp || usesSasl;

  /// The server this account lives on: the host for IRC, and for XMPP either
  /// the override or the domain of the address.
  String get serverName =>
      isXmpp && host.trim().isEmpty ? jidDomain(nickname) : host;

  /// Whether this profile needs its own proxy password in the keychain.
  bool get usesProxyAuth =>
      proxyMode == ProxyMode.custom && (proxy?.usesAuth ?? false);

  /// The two-letter mark shown on the network rail.
  ///
  /// Initials of the name, so `Libera.Chat` reads `LC` and `snoonet` reads
  /// `SN` — distinguishable at a glance without an icon set.
  String get initials {
    final words = name
        .split(RegExp(r'[\s._-]+'))
        .where((w) => w.isNotEmpty)
        .toList();
    if (words.isEmpty) return '?';
    if (words.length == 1) {
      final word = words.first;
      return (word.length == 1 ? word : word.substring(0, 2)).toUpperCase();
    }
    return (words[0][0] + words[1][0]).toUpperCase();
  }

  Profile copyWith({
    String? name,
    String? host,
    int? port,
    String? nickname,
    List<String>? altNicks,
    List<String>? channels,
    String? saslAccount,
    ProxyMode? proxyMode,
    ProxyEndpoint? proxy,
    bool? autoConnect,
    Object? personaId = _keep,
    NetworkProtocol? protocol,
  }) {
    return Profile(
      id: id,
      protocol: protocol ?? this.protocol,
      name: name ?? this.name,
      host: host ?? this.host,
      port: port ?? this.port,
      nickname: nickname ?? this.nickname,
      altNicks: altNicks ?? this.altNicks,
      channels: channels ?? this.channels,
      saslAccount: saslAccount ?? this.saslAccount,
      proxyMode: proxyMode ?? this.proxyMode,
      proxy: proxy ?? this.proxy,
      autoConnect: autoConnect ?? this.autoConnect,
      // A sentinel, not `?? this`, because clearing the identity — going back
      // to a fixed nick — means passing null, and a plain `??` could never
      // tell that apart from "leave it alone".
      personaId: identical(personaId, _keep)
          ? this.personaId
          : personaId as String?,
    );
  }

  /// The "leave this field as it is" marker for [copyWith], for the one field
  /// whose null is a real value.
  static const _keep = Object();

  /// Build the config the core connects with.
  ///
  /// Every secret is passed in rather than stored, so it exists only for the
  /// duration of the connect call — the core zeroizes it once used.
  ///
  /// `proxy` is already resolved: `resolveProxy` settles this profile's mode
  /// against the app-wide setting first, so what arrives here is the single
  /// answer and not a policy for the core to interpret.
  ServerConfig toConfig({
    String? saslPassword,
    String? serverPassword,
    String? nickservPassword,
    Map<String, String>? channelKeys,
    ProxyConfig? proxy,
    ProxyConfig? fileProxy,
    String? nicknameOverride,
  }) {
    // An identity's nick replaces the one typed here, and takes its own
    // fallbacks with it: the configured [altNicks] are the user's other real
    // handles, and reaching for one of those the moment the random nick is
    // taken would undo the anonymity the identity is for.
    final nick = nicknameOverride ?? nickname;
    final fallback = nicknameOverride != null
        ? ['${nick}_', '${nick}1']
        : (altNicks.isEmpty ? ['${nickname}_'] : altNicks);
    return ServerConfig(
      host: host,
      port: port,
      nickname: nick,
      altNicks: fallback,
      channels: channels,
      channelKeys: channelKeys,
      saslAccount: (saslAccount ?? '').isEmpty ? null : saslAccount,
      saslPassword: (saslPassword ?? '').isEmpty ? null : saslPassword,
      serverPassword: (serverPassword ?? '').isEmpty ? null : serverPassword,
      nickservPassword: (nickservPassword ?? '').isEmpty
          ? null
          : nickservPassword,
      proxy: proxy,
      fileProxy: fileProxy,
    );
  }

  /// Build the config the core connects to an XMPP account with.
  ///
  /// The same rule as [toConfig]: the password is passed in rather than
  /// stored, so it exists only for the length of the call.
  XmppConfig toXmppConfig({
    String? password,
    ProxyConfig? proxy,
    ProxyConfig? fileProxy,
  }) {
    return XmppConfig(
      jid: nickname.trim(),
      password: password ?? '',
      // Blank means "the server the address names", and the default port is
      // only sent when something else was chosen: the core knows it already.
      host: host.trim().isEmpty ? null : host.trim(),
      port: port == xmppDefaultPort ? null : port,
      rooms: channels,
      proxy: proxy,
      fileProxy: fileProxy,
    );
  }

  /// An IRC-shaped config that stands for this account in the places that only
  /// need to show where a session is connected: the log, the rail, the server
  /// settings. Never sent to the core.
  ///
  /// The session model keeps a [ServerConfig] for a few things - the host to
  /// name in messages, the proxy to badge - and an XMPP account has the same
  /// answers to give, so it is described in the shape they already read.
  ServerConfig toDisplayConfig({ProxyConfig? proxy, ProxyConfig? fileProxy}) =>
      ServerConfig(
        host: serverName,
        port: port,
        nickname: nickname,
        altNicks: const [],
        channels: channels,
        proxy: proxy,
        fileProxy: fileProxy,
      );

  /// The port XMPP servers offer TLS from the first byte on (XEP-0368).
  static const xmppDefaultPort = 5223;

  Map<String, Object?> toJson() => {
    'id': id,
    'protocol': protocol.name,
    'name': name,
    'host': host,
    'port': port,
    'nickname': nickname,
    'altNicks': altNicks,
    'channels': channels,
    'saslAccount': saslAccount,
    'proxyMode': proxyMode.name,
    'proxy': proxy?.toJson(),
    'autoConnect': autoConnect,
    'personaId': personaId,
  };

  static Profile? fromJson(Map<String, Object?> json) {
    final protocol = NetworkProtocol.byName(json['protocol']);
    final id = json['id'];
    final nickname = json['nickname'];
    // An XMPP account is its address, and the server is worked out from that:
    // a file that names none, or no port, is complete, and is read as "the
    // server the address names" on the standard port. An IRC network needs
    // both, as it always has.
    final host = json['host'] ?? (protocol == NetworkProtocol.xmpp ? '' : null);
    final port =
        json['port'] ??
        (protocol == NetworkProtocol.xmpp ? xmppDefaultPort : null);
    // A malformed entry is dropped rather than crashing the app on launch:
    // one bad record must not cost the user every other profile.
    if (id is! String || host is! String || nickname is! String) return null;
    if (port is! int) return null;

    return Profile(
      id: id,
      protocol: protocol,
      name: json['name'] is String
          ? json['name']! as String
          // An XMPP account may have no host of its own, and the address is
          // the next best thing to call it.
          : (host.isEmpty ? nickname : host),
      host: host,
      port: port,
      nickname: nickname,
      altNicks: _strings(json['altNicks']),
      channels: _strings(json['channels']),
      saslAccount: json['saslAccount'] is String
          ? json['saslAccount']! as String
          : null,
      // Absent on every profile saved before proxies existed, which is
      // exactly the default: follow the app, which is off.
      proxyMode: ProxyMode.byName(json['proxyMode']),
      proxy: ProxyEndpoint.fromJson(json['proxy']),
      // Anything but a stored `true` is false, so a profile from before this
      // existed - or one with a corrupted value - stays off.
      autoConnect: json['autoConnect'] == true,
      // Absent on every network saved before identities existed, which reads
      // back as null: a fixed nick, exactly as it was.
      personaId: json['personaId'] is String
          ? json['personaId']! as String
          : null,
    );
  }

  static List<String> _strings(Object? value) => value is List
      ? value.whereType<String>().toList(growable: false)
      : const [];
}

/// The saved profiles, and the passwords that belong to them.
///
/// Two stores, deliberately: configuration in `shared_preferences`, which is
/// plain, and secrets in `flutter_secure_storage`, which is the platform
/// keychain. Nothing that authenticates the user is ever written to the former.
class ProfileStore extends ChangeNotifier {
  ProfileStore._(this._prefs, this._secrets);

  static const _kProfiles = 'profiles.v1';
  static const _secretPrefix = 'sasl.';
  static const _proxySecretPrefix = 'proxy.server.';
  static const _serverPassPrefix = 'server-pass.';
  static const _nickservPrefix = 'nickserv.';
  static const _channelKeysPrefix = 'channel-keys.';

  /// The names, never the values, of secrets in [_unsettled].
  static const _kUnsettled = 'profiles.unsettledSecrets';

  /// Stored secrets that were to be replaced or cleared, until the keychain has
  /// said that it was done.
  ///
  /// The profile and its secrets live in two places that cannot be written as
  /// one. If the app is closed in between, or the keychain refuses, the old
  /// password is still there beside what may be a new server. One named here is
  /// not read, so it is never sent to a server it was not given for.
  final Set<String> _unsettled = {};

  /// The save that last had something to say about each secret, while it is
  /// still being carried out. Only that one may call the secret settled.
  final Map<String, Object> _changing = {};

  /// The keychain work under way for each profile. One piece at a time, in the
  /// order it was asked for: of two saves in a row the second has to win.
  final Map<String, Future<void>> _keychainWork = {};

  Future<void> _inTurn(String id, Future<void> Function() work) {
    final before = _keychainWork[id];
    final mine = before == null ? work() : before.then((_) => work());
    // What waits behind this one runs whether or not this one failed.
    final settled = mine.then<void>((_) {}, onError: (_) {});
    _keychainWork[id] = settled;
    unawaited(
      settled.then((_) {
        if (identical(_keychainWork[id], settled)) {
          unawaited(_keychainWork.remove(id));
        }
      }),
    );
    return mine;
  }

  final SharedPreferences? _prefs;
  final FlutterSecureStorage _secrets;

  List<Profile> _profiles = const [];

  List<Profile> get profiles => List.unmodifiable(_profiles);
  bool get isEmpty => _profiles.isEmpty;

  static Future<ProfileStore> load() async {
    SharedPreferences? prefs;
    try {
      prefs = await SharedPreferences.getInstance();
    } catch (e) {
      debugPrint('profiles unavailable, starting empty: $e');
    }
    final store = ProfileStore._(prefs, secrets);
    store._read();
    return store;
  }

  void _read() {
    _unsettled.addAll(_prefs?.getStringList(_kUnsettled) ?? const []);
    final raw = _prefs?.getString(_kProfiles);
    if (raw == null) return;
    try {
      final decoded = jsonDecode(raw);
      if (decoded is! List) return;
      _profiles = decoded
          .whereType<Map<String, Object?>>()
          .map(Profile.fromJson)
          .whereType<Profile>()
          .toList();
    } catch (e) {
      debugPrint('profiles could not be read, starting empty: $e');
    }
  }

  Future<void> _write() async {
    await _prefs?.setString(
      _kProfiles,
      jsonEncode(_profiles.map((p) => p.toJson()).toList()),
    );
  }

  Future<void> _writeUnsettled() async {
    await _prefs?.setStringList(_kUnsettled, _unsettled.toList());
  }

  Profile? byId(String id) {
    for (final profile in _profiles) {
      if (profile.id == id) return profile;
    }
    return null;
  }

  /// Add or replace a profile, optionally rewriting its stored secrets.
  ///
  /// `channelKeys` are the passwords of the profile's channels, by lower-case
  /// name, all of them at once.
  ///
  /// Each of `password`, `proxyPassword`, `serverPassword`, `nickservPassword`
  /// and `channelKeys` distinguishes three cases: null leaves whatever is
  /// stored alone (so editing a profile does not silently wipe a credential),
  /// an empty string clears it, and anything else replaces it.
  ///
  /// The profile is written first. The keychain can take its time, or ask for a
  /// passphrase, and an app that was closed meanwhile came back without the
  /// network at all.
  ///
  /// Answers whether every secret was stored, or cleared, as asked. The profile
  /// is saved either way, and whoever asked has to say so: a password that
  /// silently was not kept is a login that fails later for no visible reason,
  /// and one that was not cleared is still on the device.
  Future<bool> save(
    Profile profile, {
    String? password,
    String? proxyPassword,
    String? serverPassword,
    String? nickservPassword,
    Map<String, String>? channelKeys,
  }) async {
    final index = _profiles.indexWhere((p) => p.id == profile.id);
    // Nothing is stored under an id that did not exist until now, so there is
    // nothing to clear. Not worth asking a keychain that may be locked.
    final isNew = index == -1;
    final before = isNew ? null : _profiles[index];

    final changes = <({String prefix, String key, String value, bool known})>[];
    for (final (prefix, given, usable, wasUsed) in [
      // A profile with nothing that can use a password - an IRC network with no
      // SASL account - cannot use one; drop any that a previous configuration
      // left behind rather than keeping an orphan. The same goes for a proxy
      // that no longer authenticates, or is no longer this profile's own. The
      // server password and NickServ password have no such companion field to
      // check against — each stands on its own — so there is nothing to
      // auto-clear for either.
      (
        _secretPrefix,
        password,
        profile.usesPassword,
        before?.usesPassword ?? false,
      ),
      (
        _proxySecretPrefix,
        proxyPassword,
        profile.usesProxyAuth,
        before?.usesProxyAuth ?? false,
      ),
      (_serverPassPrefix, serverPassword, true, false),
      (_nickservPrefix, nickservPassword, true, false),
      (
        _channelKeysPrefix,
        channelKeys == null
            ? null
            : channelKeys.isEmpty
            ? ''
            : jsonEncode(channelKeys),
        true,
        false,
      ),
    ]) {
      final key = '$prefix${profile.id}';
      // One that could not be cleared last time is tried again. Not one that a
      // save still under way is about to store.
      final left = _unsettled.contains(key) && !_changing.containsKey(key);
      final value = usable ? given ?? (left ? '' : null) : '';
      if (value == null || (isNew && value.isEmpty)) continue;
      changes.add((
        prefix: prefix,
        key: key,
        value: value,
        // Whether there may be something there, so that failing is worth a
        // word. A device with no keychain fails to clear what never was there
        // on every save.
        known: given != null || wasUsed || left,
      ));
    }

    // Before the profile, in memory and on disk both.
    final turn = Object();
    for (final change in changes.where((c) => c.known)) {
      _changing[change.key] = turn;
      if (!isNew) _unsettled.add(change.key);
    }
    final marked = isNew ? Future<void>.value() : _writeUnsettled();
    if (index == -1) {
      _profiles = [..._profiles, profile];
    } else {
      _profiles = [..._profiles]..[index] = profile;
    }
    notifyListeners();
    var kept = true;
    try {
      await marked;
      await _write();
      await _inTurn(profile.id, () async {
        for (final change in changes) {
          final done = await _writeSecret(
            change.prefix,
            profile.id,
            change.value,
          );
          if (!done) {
            if (change.known) kept = false;
          } else if (identical(_changing[change.key], turn)) {
            _unsettled.remove(change.key);
          }
        }
        if (changes.isNotEmpty) await _writeUnsettled();
      });
    } finally {
      _changing.removeWhere((_, by) => identical(by, turn));
    }
    return kept;
  }

  Future<void> remove(String id) async {
    _profiles = _profiles.where((p) => p.id != id).toList();
    notifyListeners();
    // After whatever a save is still storing, or that would outlive this.
    await _inTurn(id, () async {
      await _writeSecret(_secretPrefix, id, '');
      await _writeSecret(_proxySecretPrefix, id, '');
      await _writeSecret(_serverPassPrefix, id, '');
      await _writeSecret(_nickservPrefix, id, '');
      await _writeSecret(_channelKeysPrefix, id, '');
    });
    await _write();
  }

  /// The stored SASL password, or null. Read at connect time and not retained.
  Future<String?> passwordFor(String id) => _readSecret(_secretPrefix, id);

  /// The stored password for this profile's own proxy, or null.
  Future<String?> proxyPasswordFor(String id) =>
      _readSecret(_proxySecretPrefix, id);

  /// The stored server password (sent as `PASS`), or null.
  Future<String?> serverPasswordFor(String id) =>
      _readSecret(_serverPassPrefix, id);

  /// The stored NickServ password, or null.
  Future<String?> nickservPasswordFor(String id) =>
      _readSecret(_nickservPrefix, id);

  /// The stored channel passwords, by lower-case name. Empty when there are none.
  Future<Map<String, String>> channelKeysFor(String id) async {
    final stored = await _readSecret(_channelKeysPrefix, id);
    if (stored == null) return const {};
    try {
      final decoded = jsonDecode(stored);
      return {
        if (decoded is Map<String, Object?>)
          for (final MapEntry(:key, :value) in decoded.entries)
            if (value is String) key: value,
      };
    } on FormatException {
      // Not echoed: what could not be read is somebody's passwords.
      debugPrint('stored channel passwords could not be read');
      return const {};
    }
  }

  Future<String?> _readSecret(String prefix, String id) async {
    if (_unsettled.contains('$prefix$id')) return null;
    try {
      final value = await _secrets.read(key: '$prefix$id');
      // It may have begun to change while the keychain was answering.
      return _unsettled.contains('$prefix$id') ? null : value;
    } catch (e) {
      debugPrint('could not read stored credential: $e');
      return null;
    }
  }

  Future<bool> _writeSecret(String prefix, String id, String value) async {
    final key = '$prefix$id';
    try {
      if (value.isEmpty) {
        await _secrets.delete(key: key);
      } else {
        await _secrets.write(key: key, value: value);
      }
      return true;
    } catch (e) {
      // Failing to store a password must not lose the profile itself; the
      // user is told at the point of failure by the editor.
      debugPrint('could not store credential: $e');
      return false;
    }
  }

  /// Identifier for a new profile.
  ///
  /// Derived from the clock and the list length rather than a UUID package:
  /// it only has to be unique within one user's own profile list.
  static String newId() =>
      'p${DateTime.now().microsecondsSinceEpoch.toRadixString(36)}';
}

/// Makes [ProfileStore] available to the widget tree.
class ProfileScope extends InheritedNotifier<ProfileStore> {
  const ProfileScope({
    super.key,
    required ProfileStore store,
    required super.child,
  }) : super(notifier: store);

  static ProfileStore of(BuildContext context) {
    final scope = context.dependOnInheritedWidgetOfExactType<ProfileScope>();
    assert(scope?.notifier != null, 'No ProfileScope above this widget');
    return scope!.notifier!;
  }
}
