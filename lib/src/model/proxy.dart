import 'dart:convert';

import 'package:flutter/widgets.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../rust/api/types.dart' as core;
import 'profile.dart';
import 'secrets.dart';
import 'tor.dart';

/// Where a server gets its proxy from.
///
/// The app has one proxy setting; a server may take it, refuse it, or bring its
/// own. Global-as-default is the arrangement every other client uses and the
/// least surprising of the two the design note weighed: a single setting covers
/// the common case of "put everything through Tor", and the override exists
/// because a LAN server or a private bouncer is often reachable only directly.
///
/// The alternative — a global proxy that admits no exceptions — was rejected
/// because it makes one network's requirements silently break every other
/// network, with no way to see why. [direct] is deliberately an explicit
/// choice, spelled out in the UI, rather than something a blank field does by
/// accident: turning a proxy off for one server should take saying so.
///
/// All three are overridden by [ProxyRoute.builtIn]. That is the one exception
/// to everything above, and it is deliberate: bundled Tor is not an address
/// this app happens to be pointed at, it is an answer to "does anything I do
/// leave this machine in the clear", and a per-network opt-out would make that
/// answer "mostly". See [ProxySettings.overridesProfiles].
enum ProxyMode {
  /// Whatever the app is set to. The default, and what every existing profile
  /// is read back as.
  followDefault('App default'),

  /// Never proxy this server, whatever the app-wide proxy is set to. Yields to
  /// built-in Tor, which nothing is allowed to route around.
  direct('Direct'),

  /// This server's own proxy.
  custom('Custom');

  const ProxyMode(this.label);

  final String label;

  static ProxyMode byName(Object? name) => ProxyMode.values.firstWhere(
    (m) => m.name == name,
    orElse: () => ProxyMode.followDefault,
  );
}

/// Where the app-wide proxy comes from.
///
/// The three answers are genuinely different things rather than three ways of
/// writing an address, which is why this is an enum and not a nullable field.
/// [builtIn] has no address to type and no credential to store; [manual] has
/// both; [off] is a decision, and one worth being able to see.
enum ProxyRoute {
  /// Connections go direct.
  off('Off'),

  /// The Tor that ships inside the app, on a loopback port it chose. What a
  /// fresh install uses; see `FirstRun`.
  builtIn('Built-in Tor'),

  /// A SOCKS5 proxy the user runs — their own Tor on 9050, an SSH tunnel, a
  /// company proxy. This is what the setting has always been.
  manual('My own proxy');

  const ProxyRoute(this.label);

  final String label;

  static ProxyRoute byName(Object? name) => ProxyRoute.values.firstWhere(
    (r) => r.name == name,
    orElse: () => ProxyRoute.off,
  );
}

/// A proxy was asked for and is not there.
///
/// Thrown rather than resolved to null, and that distinction is the point.
/// Null means *direct*, which is a legitimate answer for a profile set to
/// connect directly — and if a missing proxy also resolved to null, a user who
/// turned Tor on and watched it fail to start would be connected in clear,
/// over exactly the route they had just said not to use.
///
/// The app promises no proxy fallback. This is where that promise is kept.
class ProxyUnavailable implements Exception {
  const ProxyUnavailable(this.message);

  final String message;

  @override
  String toString() => message;
}

/// Whether this host is this machine.
///
/// Deliberately a short list of literals rather than a parse of every form
/// loopback can take. It is used to decide that a connection needs no proxy,
/// and the cost of the two mistakes is not symmetric: a host wrongly called
/// loopback would connect in the clear, while one wrongly not called loopback
/// merely fails to connect through a proxy that cannot reach it. So the test
/// errs towards saying no.
bool isLoopback(String host) => switch (host.toLowerCase()) {
  '127.0.0.1' || '::1' || '[::1]' || 'localhost' => true,
  _ => false,
};

/// A SOCKS5 proxy, as configured. The password is not here — it lives in the
/// platform keychain, exactly like the SASL one.
@immutable
class ProxyEndpoint {
  const ProxyEndpoint({required this.host, required this.port, this.username});

  final String host;
  final int port;
  final String? username;

  bool get usesAuth => (username ?? '').isNotEmpty;

  /// `host:port`, as it would be typed.
  String get label => '$host:$port';

  Map<String, Object?> toJson() => {
    'host': host,
    'port': port,
    'username': username,
  };

  static ProxyEndpoint? fromJson(Object? json) {
    if (json is! Map) return null;
    final host = json['host'];
    final port = json['port'];
    if (host is! String || port is! int) return null;
    final username = json['username'];
    return ProxyEndpoint(
      host: host,
      port: port,
      username: username is String && username.isNotEmpty ? username : null,
    );
  }

  @override
  bool operator ==(Object other) =>
      other is ProxyEndpoint &&
      other.host == host &&
      other.port == port &&
      other.username == username;

  @override
  int get hashCode => Object.hash(host, port, username);
}

/// The app-wide proxy, and the password that belongs to it.
///
/// Its own model rather than a few more fields on `AppSettings`, because
/// `AppSettings` says of itself that none of it reaches the network — and this
/// decides where every byte goes. It is also the only preference here with a
/// secret attached, which means two stores rather than one.
class ProxySettings extends ChangeNotifier {
  ProxySettings._(this._prefs, this._secrets, this._tor);

  static const _kEnabled = 'proxy.enabled';
  static const _kRoute = 'proxy.route.v1';
  static const _kEndpoint = 'proxy.endpoint.v1';
  static const _kBeforeTor = 'proxy.route.before-tor';
  static const _secretKey = 'proxy.app-default';

  final SharedPreferences? _prefs;
  final FlutterSecureStorage _secrets;

  /// Where [ProxyRoute.builtIn] gets its port from.
  ///
  /// Optional so the model can be built without one — the tests do, and so
  /// would any host with no Tor in it. A null Tor means the built-in route is
  /// never available, which [ProxyUnavailable] then reports honestly instead
  /// of quietly connecting direct.
  final TorSettings? _tor;

  ProxyRoute _route = ProxyRoute.off;
  ProxyEndpoint? _endpoint;

  /// Where connections go. Off by default: a proxy nobody asked for is a
  /// proxy that will not be running.
  ProxyRoute get route => _route;

  /// Whether anything at all is in force. Kept for the callers that only want
  /// that much, and for the preference an older version of the app wrote.
  bool get enabled => _route != ProxyRoute.off;

  /// The manual address, whether or not it is the route in use — so switching
  /// to Tor and back does not mean typing it again.
  ProxyEndpoint? get endpoint => _endpoint;

  /// The proxy actually in force, or null for a direct connection.
  ///
  /// Null for [ProxyRoute.builtIn] while Tor is still starting, which is *not*
  /// the same as direct — see [waiting], and see [resolveProxy], which refuses
  /// rather than resolving that gap to a direct connection.
  ProxyEndpoint? get active => switch (_route) {
    ProxyRoute.off => null,
    ProxyRoute.manual => _endpoint,
    ProxyRoute.builtIn => switch (_tor?.port) {
      final int port => ProxyEndpoint(host: '127.0.0.1', port: port),
      null => null,
    },
  };

  /// Whether this route ignores what individual networks asked for.
  ///
  /// True for [ProxyRoute.builtIn] and nothing else. A manual proxy is a
  /// default, and a network that says "Direct" or brings its own address means
  /// it. Built-in Tor is not a default: someone who switched it on wants their
  /// address off the wire, and a single network quietly exempting itself would
  /// put it back there — announced to that server as a NOTICE, in a WHOIS
  /// reply, and in whatever the network logs. There is no per-network way to
  /// want that a little.
  bool get overridesProfiles => _route == ProxyRoute.builtIn;

  /// A proxy is wanted and is not there. Nothing may connect.
  bool get waiting => _route == ProxyRoute.builtIn && active == null;

  /// Tor has a port and cannot carry anything yet.
  bool get torStarting =>
      _route == ProxyRoute.builtIn && (_tor?.running ?? false) && !_tor!.usable;

  /// Tor is wanted and running, and this device has no network.
  bool get torOffline =>
      _route == ProxyRoute.builtIn && (_tor?.offline ?? false);

  /// Tor is wanted and could not be started.
  bool get torFailed =>
      _route == ProxyRoute.builtIn && waiting && _tor?.failure != null;

  /// The user's own proxy is in force and its address could not be read.
  bool get addressLost => _route == ProxyRoute.manual && _endpoint == null;

  static Future<ProxySettings> load({TorSettings? tor}) async {
    SharedPreferences? prefs;
    try {
      prefs = await SharedPreferences.getInstance();
    } catch (e) {
      debugPrint('proxy settings unavailable, starting direct: $e');
    }
    final settings = ProxySettings._(prefs, secrets, tor);
    settings._read();
    // The address of the built-in route appears and disappears with Tor, so
    // anything reading `active` has to be told when that happens.
    tor?.addListener(settings.notifyListeners);
    return settings;
  }

  void _read() {
    final prefs = _prefs;
    if (prefs == null) return;
    final stored = prefs.getString(_kRoute);
    // Before there was a route there was a bool, and a setting saved by that
    // version has to keep working: a proxy that switched itself off on upgrade
    // would send the next connection somewhere the user did not choose.
    _route = stored != null
        ? ProxyRoute.byName(stored)
        : (prefs.getBool(_kEnabled) ?? false)
        ? ProxyRoute.manual
        : ProxyRoute.off;

    final raw = prefs.getString(_kEndpoint);
    if (raw != null) {
      try {
        _endpoint = ProxyEndpoint.fromJson(jsonDecode(raw));
      } catch (e) {
        debugPrint('proxy address could not be read, ignoring it: $e');
      }
    }
    // A manual route with nothing behind it is left as it is. It used to be
    // treated as off, which is the one thing it must not be: the user chose a
    // proxy, the address did not survive on disk, and every network went out
    // directly without a word. See [addressLost].
  }

  /// Switch to the bundled Tor, or away from it.
  ///
  /// Separate from [save] because there is nothing to type and nothing to
  /// validate — the address is whichever port Tor bound — and running the
  /// address form for a route that has no address would be theatre.
  Future<void> useBuiltIn(bool value) async {
    final before = _route;
    if (value) {
      _route = ProxyRoute.builtIn;
    } else {
      // Back to where the setting was before Tor: not straight to off, which
      // would discard a proxy the user configured, and not to the saved address
      // either if they had stopped using it. With no record - Tor was on before
      // this was kept - having an address is the best evidence there is.
      final stored = _prefs?.getString(_kBeforeTor);
      _route = stored != null
          ? ProxyRoute.byName(stored)
          : (_endpoint != null ? ProxyRoute.manual : ProxyRoute.off);
    }
    notifyListeners();
    if (value && before != ProxyRoute.builtIn) {
      await _prefs?.setString(_kBeforeTor, before.name);
    }
    await _writeRoute();
  }

  Future<void> _writeRoute() async {
    await _prefs?.setString(_kRoute, _route.name);
    // Kept in step for a downgrade, which would otherwise read a route it does
    // not know beside a bool that contradicts it.
    await _prefs?.setBool(_kEnabled, _route != ProxyRoute.off);
  }

  /// Replace the app-wide proxy.
  ///
  /// `password` follows the same three-way convention as the profile store:
  /// null leaves the stored one alone, empty clears it, anything else replaces
  /// it. Editing the port must not silently drop a credential.
  Future<void> save({
    required bool enabled,
    ProxyEndpoint? endpoint,
    String? password,
  }) async {
    _endpoint = endpoint;
    _route = (enabled && endpoint != null) ? ProxyRoute.manual : ProxyRoute.off;
    notifyListeners();

    if (password != null) await _writeSecret(password);
    // No username means no password can be sent, so an orphan is dead weight
    // in the keychain and nothing else.
    if (!(endpoint?.usesAuth ?? false)) await _writeSecret('');

    await _writeRoute();
    if (endpoint == null) {
      await _prefs?.remove(_kEndpoint);
    } else {
      await _prefs?.setString(_kEndpoint, jsonEncode(endpoint.toJson()));
    }
  }

  /// The stored password, or null. Read at connect time and not retained.
  Future<String?> password() async {
    try {
      return await _secrets.read(key: _secretKey);
    } catch (e) {
      debugPrint('could not read the stored proxy credential: $e');
      return null;
    }
  }

  Future<void> _writeSecret(String value) async {
    try {
      if (value.isEmpty) {
        await _secrets.delete(key: _secretKey);
      } else {
        await _secrets.write(key: _secretKey, value: value);
      }
    } catch (e) {
      debugPrint('could not store the proxy credential: $e');
    }
  }
}

/// The proxy a profile actually connects through, ready for the core.
///
/// One function, because the two halves of the answer come from different
/// places — which endpoint, and whose password — and getting them from
/// different places at different call sites is how a profile ends up dialling
/// its own proxy with the app-wide credential.
///
/// Returns null for a direct connection, which the core reads as exactly that.
///
/// Throws [ProxyUnavailable] when a proxy was asked for and is not there —
/// which today means the bundled Tor is switched on but has not come up.
/// Returning null there would be the one bug in this file worth fearing: the
/// connection would succeed, in clear, over the route the user had just said
/// not to use, and nothing on screen would look wrong.
Future<core.ProxyConfig?> resolveProxy(
  Profile profile,
  ProxySettings settings,
  ProfileStore profiles,
) async {
  // A server on this machine, before anything else.
  //
  // Not a hole in the rule below, because there is nothing here for the rule
  // to protect: a loopback connection never reaches a network, so there is no
  // address for anyone to learn and nobody in between to learn it. Sending it
  // through Tor would not conceal anything — it would leave the machine, ask
  // an exit relay for `127.0.0.1`, and reach that relay's own loopback or
  // nothing at all. The app's own IRC server is exactly this case.
  if (isLoopback(profile.host)) return null;

  return _wayOut(profile, settings, profiles);
}

/// Which way a network should go now, for a connection that may already be up.
///
/// [resolveProxy] with the answers it cannot give: "not yet" and "not at all"
/// are [core.ConnectionRoute_Hold], so that a live connection can be told
/// either. Adds the proxy for files, which is not always the connection's own.
Future<core.ConnectionRoute> resolveRoute(
  Profile profile,
  ProxySettings settings,
  ProfileStore profiles,
) async {
  final here = isLoopback(profile.host);
  if (settings.torStarting && !here) {
    // Tor would take the connection and keep it waiting, and the time that
    // takes would be counted against the server: an account gave up for good
    // because Tor was slow to start.
    return const core.ConnectionRoute.hold(
      reason: 'Waiting for Tor to start. It connects by itself after that.',
    );
  }
  final core.ProxyConfig? proxy;
  try {
    proxy = await _wayOut(profile, settings, profiles);
  } on ProxyUnavailable catch (e) {
    if (!here) return core.ConnectionRoute.hold(reason: e.message);
    // The server is on this machine and stays reachable. Its files are not to
    // go out directly for want of a proxy, so they are given one that refuses.
    return const core.ConnectionRoute.open(
      fileProxy: core.ProxyConfig(host: '127.0.0.1', port: 1),
    );
  }
  return here
      ? core.ConnectionRoute.open(fileProxy: proxy)
      : core.ConnectionRoute.open(proxy: proxy);
}

/// The proxy between this network and the rest of the world, wherever its server
/// is.
Future<core.ProxyConfig?> _wayOut(
  Profile profile,
  ProxySettings settings,
  ProfileStore profiles,
) async {
  // Built-in Tor first, and without consulting the profile at all.
  //
  // This is the whole of the override, and it is one branch on purpose: every
  // line below reads a per-network preference, and there is no reading of one
  // that can put a connection outside Tor while Tor is on. A network set to
  // "Direct" is not asking to leak — it is asking not to use the *app-wide
  // address*, which is a different question and one that stops being asked
  // here.
  if (settings.overridesProfiles) {
    final tor = settings.active;
    if (tor == null) {
      throw const ProxyUnavailable(
        'Built-in Tor is switched on but is not running, so there is nothing '
        'to connect through. Connecting directly would go around it, which is '
        'not something ddIRC will do on its own — check Tor in App settings.',
      );
    }
    // The username and password are what Tor made up when it started, so that
    // nothing else on this device can use its port.
    final endpoint = settings._tor?.endpoint;
    return core.ProxyConfig(
      host: tor.host,
      port: tor.port,
      username: endpoint?.username,
      password: endpoint?.password,
    );
  }

  final (endpoint, password) = switch (profile.proxyMode) {
    ProxyMode.direct => (null, null),
    ProxyMode.custom => (
      profile.proxy,
      profile.proxy?.usesAuth ?? false
          ? await profiles.proxyPasswordFor(profile.id)
          : null,
    ),
    ProxyMode.followDefault => (
      settings.active,
      settings.active?.usesAuth ?? false ? await settings.password() : null,
    ),
  };

  if (endpoint == null) {
    // A proxy was chosen and there is no address for it - one that could not be
    // read back, or a file that named the mode and not the proxy.
    if (profile.proxyMode == ProxyMode.custom) {
      throw const ProxyUnavailable(
        'This network is set to its own proxy, and no address is saved for it. '
        'Enter it again in the network settings, or choose Direct there.',
      );
    }
    if (profile.proxyMode == ProxyMode.followDefault && settings.addressLost) {
      throw const ProxyUnavailable(
        'The app is set to use your own proxy, and its address could not be '
        'read. Enter it again in App settings.',
      );
    }
    return null;
  }
  return core.ProxyConfig(
    host: endpoint.host,
    port: endpoint.port,
    username: endpoint.username,
    password: password,
  );
}

/// `host:port` for a proxy a live connection is actually using.
///
/// Mirrors [ProxyEndpoint.label] for the core's own type, so the same address
/// is written the same way wherever it is shown.
extension ProxyConfigLabel on core.ProxyConfig {
  String get label => '$host:$port';
}

/// How one network is reaching its server, for the rail's tooltip.
///
/// Takes the proxy from the config the connection was *opened with*, not from
/// the current settings. Those can be changed while a connection is up, and
/// the gap between what is configured and what is actually in force is exactly
/// what this exists to expose.
///
/// Says which either way, including when the answer is "directly". A label
/// that only appears when a proxy is in use tells you nothing by its absence,
/// and the failure worth catching here is believing a connection is proxied
/// when it is not.
String networkTooltip(
  String name,
  core.ProxyConfig? proxy, {
  bool live = true,
}) {
  // Nothing has been reached yet, so there is no route to report. What an
  // unconnected profile *would* use is the profile editor's business.
  if (!live) return name;
  return '$name\n${proxy == null ? 'Connected directly' : 'Through ${proxy.label}'}';
}

/// Makes [ProxySettings] available to the widget tree.
class ProxyScope extends InheritedNotifier<ProxySettings> {
  const ProxyScope({
    super.key,
    required ProxySettings settings,
    required super.child,
  }) : super(notifier: settings);

  static ProxySettings of(BuildContext context) {
    final scope = context.dependOnInheritedWidgetOfExactType<ProxyScope>();
    assert(scope?.notifier != null, 'No ProxyScope above this widget');
    return scope!.notifier!;
  }

  /// The settings if there are any above [context], for widgets that are
  /// also shown on their own (in a dialog, in a test) and can do without.
  static ProxySettings? maybeOf(BuildContext context) =>
      context.dependOnInheritedWidgetOfExactType<ProxyScope>()?.notifier;
}
