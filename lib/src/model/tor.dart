import 'dart:async';
import 'dart:io';

import 'package:flutter/widgets.dart';
import 'package:path_provider/path_provider.dart';
import 'package:shared_preferences/shared_preferences.dart';

import '../rust/api/tor.dart' as core;
import 'secrets.dart';

/// How far along the bundled Tor is, as the app says it.
///
/// The app's own type rather than the generated one, because it has a state
/// the core does not: **off**. The core can only describe a Tor that is
/// running, and "not running" is the state this spends most of its life in.
@immutable
class TorProgress {
  const TorProgress({
    required this.ready,
    required this.progress,
    required this.summary,
    this.blocked,
  });

  /// Not running at all.
  static const off = TorProgress(ready: false, progress: 0, summary: 'Off');

  /// Connections through it will now succeed.
  final bool ready;

  /// 0.0 to 1.0.
  final double progress;

  /// One line, from Tor, in its words.
  final String summary;

  /// Why it is stuck, when Tor knows — a censored network, no route out, a
  /// clock too far off for anything to verify. The only part of this a user
  /// can act on, so it is the part shown in full.
  final String? blocked;
}

/// The bundled Tor.
///
/// Finished as of 0.7: it bootstraps from cold in about fifteen seconds
/// and warm in under ten, and it is what a fresh install connects through.
///
/// Owns one question: is Tor running, and where. Everything about *using* it
/// is the proxy model's business, and deliberately so — this ends at a port
/// number, and [ProxySettings] decides whether anything goes through it.
///
/// That split is the whole reason bundling Tor was a small change. The app has
/// been able to reach Tor through a SOCKS5 proxy since the proxy setting
/// existed; what was missing was Tor. So this supplies one, on loopback,
/// speaking the protocol the app already speaks, and nothing downstream had to
/// learn a new way to connect.
class TorSettings extends ChangeNotifier {
  TorSettings._(this._prefs);

  static const _kEnabled = 'tor.enabled';
  static const _kBridges = 'tor.bridges';

  /// In the keychain and not beside the switch: a bridge is worth something only
  /// while nobody else knows this person uses it. Tor keeps notes of its own on
  /// the ones in use, which this cannot help; see `home` in `bridges.rs`.
  static const _bridgesKey = 'tor-bridges';

  final SharedPreferences? _prefs;

  bool _enabled = false;
  bool _usesBridges = false;
  core.TorEndpoint? _endpoint;
  bool _usable = false;
  TorProgress _progress = TorProgress.off;
  String? _failure;
  StreamSubscription<core.TorStatus>? _following;

  /// Whether this device has lost its network while Tor is running.
  ///
  /// Tor cannot say so itself. Its bootstrap status describes the directory
  /// and circuits it last had, and it only finds out they are unreachable
  /// when something tries to use them — so with the phone in airplane mode it
  /// went on reporting "Ready" for as long as nobody asked. The device knows,
  /// though: without a network there is no interface with an address. So
  /// while Tor runs, that is checked every few seconds, and [progress] says
  /// "waiting for the network" until one comes back. Nothing is restarted;
  /// Tor carries on by itself once there is somewhere to go.
  bool _offline = false;
  Timer? _watching;

  /// How the network is checked. Replaceable so a test can decide.
  @visibleForTesting
  static Future<bool> Function() hasNetwork = _anyInterface;

  /// How often it is checked while Tor runs.
  @visibleForTesting
  static Duration networkCheckEvery = const Duration(seconds: 4);

  static Future<bool> _anyInterface() async {
    try {
      final interfaces = await NetworkInterface.list(
        includeLoopback: false,
        includeLinkLocal: false,
      );
      return interfaces.any((i) => i.addresses.isNotEmpty);
    } catch (_) {
      // Not knowing is not the same as being offline. Say nothing.
      return true;
    }
  }

  /// What the user asked for. Off by default, like everything else here — a
  /// few hundred megabytes of directory consensus is not something to fetch
  /// on behalf of someone who never asked.
  bool get enabled => _enabled;

  /// The loopback port Tor is answering SOCKS5 on, or null if it is not up.
  int? get port => _endpoint?.port;

  /// The same port with the username and password it asks for, which are made up
  /// at each start. Never shown and never stored.
  core.TorEndpoint? get endpoint => _endpoint;

  /// Whether Tor has been able to carry connections since it was started.
  ///
  /// Once true it stays true until Tor stops, unlike [progress], which goes back
  /// to "waiting" when the device loses its network or the directory is being
  /// renewed. Connections already up may well survive that, and closing them
  /// because of it would turn every tunnel into a reconnect.
  bool get usable => _usable && running;

  /// Running, whatever state the bootstrap is in.
  bool get running => _endpoint != null;

  TorProgress get progress => _offline && running
      ? TorProgress(
          ready: false,
          progress: _progress.progress,
          summary: 'waiting for the network',
          blocked:
              'This device has no network connection. Tor carries on by '
              'itself as soon as it is back.',
        )
      : _progress;

  /// This device has no network while Tor is running. See [_offline].
  bool get offline => _offline && running;

  /// Why the last attempt to start failed, if it did. Cleared by a successful
  /// start, so a stale message cannot outlive the problem.
  String? get failure => _failure;

  /// Read the preference. Does **not** start Tor: at the point settings are
  /// loaded the native core is not up yet, and starting it needs the core.
  static Future<TorSettings> load() async {
    SharedPreferences? prefs;
    try {
      prefs = await SharedPreferences.getInstance();
    } catch (e) {
      debugPrint('Tor preference unavailable, starting off: $e');
    }
    final tor = TorSettings._(prefs);
    tor._enabled = prefs?.getBool(_kEnabled) ?? false;
    tor._usesBridges = prefs?.getBool(_kBridges) ?? false;
    return tor;
  }

  /// Start Tor if the user left it on. Called once, after the core is up and
  /// before anything auto-connects.
  ///
  /// Awaiting this matters: it returns as soon as the port is bound, which is
  /// long before Tor can carry anything, and a network dialled in that gap
  /// waits for the bootstrap rather than failing. What must not happen is a
  /// connection resolving its proxy before the port exists, because that is
  /// the one case that would look like "Tor is on" and travel direct.
  Future<void> startIfEnabled() async {
    if (!_enabled) {
      // A start would have cleared these. Not waited for: nothing depends on it,
      // and it must not hold up the launch.
      unawaited(_forgetOtherBridges());
      return;
    }
    await _inTurn(_start);
  }

  /// Starting and stopping, one after the other. The core answers a second start
  /// with the Tor it already has, so a start that overtook a stop would leave the
  /// old one running, with the old bridges or with none.
  Future<void> _turn = Future.value();

  Future<void> _inTurn(Future<void> Function() step) {
    final mine = _turn.then((_) => step());
    // One that failed must not take every later one with it.
    _turn = mine.then((_) {}, onError: (_) {});
    return mine;
  }

  /// Whether Tor is entered through bridges only. See `bridges.rs`.
  bool get usesBridges => _usesBridges;

  /// The bridges last saved, whether or not they are in use; empty if there are
  /// none or they cannot be read.
  Future<String> savedBridges() async {
    try {
      return await secrets.read(key: _bridgesKey) ?? '';
    } catch (e) {
      debugPrint('the saved bridges could not be read: ${e.runtimeType}');
      return '';
    }
  }

  /// Use the bridges in [text], one to a line, from now on. Restarts Tor if it
  /// is on. Returns why not, having changed nothing.
  Future<String?> useBridges(String text) async {
    final List<String> lines;
    try {
      lines = core.torParseBridges(text: text);
    } catch (e) {
      return '$e';
    }
    try {
      // The bridges first. The other way round, a failure between the two would
      // leave Tor told to use bridges it does not have.
      await secrets.write(key: _bridgesKey, value: lines.join('\n'));
      // And it has to have been kept: forgotten, the next launch would go in by
      // the public relays without a word.
      if (!(await _prefs?.setBool(_kBridges, true) ?? false)) {
        return 'That could not be saved, so the bridges are not in use.';
      }
    } catch (e) {
      debugPrint('the bridges could not be stored: ${e.runtimeType}');
      return 'The bridges could not be stored on this device, so they are not '
          'in use.';
    }
    _usesBridges = true;
    notifyListeners();
    await _restart();
    return null;
  }

  /// Go back to the public relays. The bridges stay saved for another time.
  Future<void> stopUsingBridges() async {
    if (!_usesBridges) return;
    _usesBridges = false;
    notifyListeners();
    await _prefs?.setBool(_kBridges, false);
    await _restart();
  }

  Future<void> _restart() async {
    if (_enabled) await _inTurn(_stop);
    // With Tor off as well. A start clears them too, and there may not be one.
    await _forgetOtherBridges();
    if (_enabled) await _inTurn(_start);
  }

  /// How long to leave between tries at what could not be deleted.
  @visibleForTesting
  static Duration forgetAgainAfter = const Duration(seconds: 1);

  static const _forgetTries = 30;

  /// Counts the times [_forgetOtherBridges] was called, so that an older one
  /// still trying gives way to a newer.
  int _forgetting = 0;

  /// Delete Tor's own notes on bridges no longer in use.
  ///
  /// Returns after the first try. If something was still there (Windows does not
  /// delete a file that is open) it goes on trying by itself, one turn at a time,
  /// so that Tor can be started in between. What is left after that is looked for
  /// again at the next launch.
  Future<void> _forgetOtherBridges() async {
    final mine = ++_forgetting;
    if (await _forgetOnce()) return;
    unawaited(() async {
      for (var tries = 1; tries < _forgetTries; tries++) {
        await Future<void>.delayed(forgetAgainAfter);
        if (mine != _forgetting || await _forgetOnce()) return;
      }
      debugPrint('notes on earlier bridges are still there after every try');
    }());
  }

  /// False when it is worth another try.
  Future<bool> _forgetOnce() async {
    var done = true;
    await _inTurn(() async {
      try {
        final saved = _usesBridges ? await savedBridges() : '';
        // Which ones are in use is not known, so neither is which to delete.
        if (_usesBridges && saved.isEmpty) return;
        final base = await getApplicationSupportDirectory();
        done = await core.torForgetOtherBridges(
          dataDir: base.path,
          bridges: saved.isEmpty ? null : saved.split('\n'),
        );
      } catch (e) {
        debugPrint('notes on earlier bridges were not looked for: $e');
      }
    });
    return done;
  }

  /// Turn it on or off. Writes through immediately.
  Future<void> setEnabled(bool value) async {
    if (value == _enabled && (!value || running)) return;
    _enabled = value;
    await _prefs?.setBool(_kEnabled, value);
    notifyListeners();
    await _inTurn(value ? _start : _stop);
  }

  Future<void> _start() async {
    // Switched off again while this waited its turn.
    if (!_enabled) return;
    _failure = null;
    _progress = const TorProgress(
      ready: false,
      progress: 0,
      summary: 'Starting Tor',
    );
    notifyListeners();

    List<String>? bridges;
    if (_usesBridges) {
      final saved = await savedBridges();
      if (saved.isEmpty) {
        // Not started without them. Whoever turned bridges on did it so that
        // nobody sees this device talk to a public relay.
        _endpoint = null;
        _failure =
            'Bridges are switched on, but the saved ones could not be read. Tor '
            'was not started without them. Paste them again, or switch bridges '
            'off.';
        _progress = TorProgress.off;
        notifyListeners();
        return;
      }
      bridges = saved.split('\n');
    }

    try {
      // Tor's own directory, inside the app's private storage. The consensus
      // it caches is public, but the guard list is not: it is a record of the
      // handful of relays this machine enters the network through, which is
      // exactly the thing worth keeping to itself.
      final base = await getApplicationSupportDirectory();
      _endpoint = await core.torStart(dataDir: base.path, bridges: bridges);
    } catch (e) {
      _endpoint = null;
      _failure = '$e';
      _progress = TorProgress.off;
      // Left switched on rather than silently flipped off: the user asked for
      // Tor, this failed to give it to them, and a switch that turns itself
      // off would hide that. Nothing connects through it while `port` is null.
      notifyListeners();
      return;
    }

    _watchNetwork();
    await _following?.cancel();
    _following = core.torStatusStream().listen((status) {
      if (status.ready) _usable = true;
      _progress = TorProgress(
        ready: status.ready,
        progress: status.progress,
        summary: status.summary,
        blocked: status.blocked,
      );
      notifyListeners();
    }, onError: (Object e) => debugPrint('Tor status stream ended: $e'));
    notifyListeners();
  }

  void _watchNetwork() {
    _watching?.cancel();
    _watching = Timer.periodic(networkCheckEvery, (_) => checkNetwork());
    unawaited(checkNetwork());
  }

  /// As though Tor had bound [port], without the native core behind it.
  @visibleForTesting
  void runningForTesting(int port, {bool ready = false}) {
    _endpoint = core.TorEndpoint(
      port: port,
      username: 'ddirc',
      password: 'pw-$port',
    );
    _usable = ready;
    notifyListeners();
  }

  /// As though Tor had stopped, or as though starting it had failed.
  @visibleForTesting
  void stoppedForTesting({String? failure}) {
    _endpoint = null;
    _usable = false;
    _failure = failure;
    notifyListeners();
  }

  /// Look once, now. The timer calls this; so can a test.
  @visibleForTesting
  Future<void> checkNetwork() async {
    final offline = !await hasNetwork();
    if (offline == _offline) return;
    _offline = offline;
    notifyListeners();
  }

  Future<void> _stop() async {
    _watching?.cancel();
    _watching = null;
    _offline = false;
    await _following?.cancel();
    _following = null;
    _endpoint = null;
    _usable = false;
    _progress = TorProgress.off;
    notifyListeners();
    try {
      await core.torStop();
    } catch (e) {
      debugPrint('Tor did not stop cleanly: $e');
    }
  }

  @override
  void dispose() {
    _forgetting++;
    _watching?.cancel();
    unawaited(_following?.cancel());
    super.dispose();
  }
}

/// Makes [TorSettings] available to the widget tree.
class TorScope extends InheritedNotifier<TorSettings> {
  const TorScope({super.key, required TorSettings tor, required super.child})
    : super(notifier: tor);

  static TorSettings of(BuildContext context) {
    final scope = context.dependOnInheritedWidgetOfExactType<TorScope>();
    assert(scope?.notifier != null, 'No TorScope above this widget');
    return scope!.notifier!;
  }
}
