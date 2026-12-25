// Live connections and the route the settings ask for.
//
// What is recorded here is what the core is told. The failure this exists for is
// silent - a network that goes on connecting directly while the settings page
// says Tor - so each test reads the last word the connection was given.

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/profile.dart';
import 'package:ddirc/src/model/proxy.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/model/tor.dart';
import 'package:ddirc/src/model/workspace.dart';
import 'package:ddirc/src/rust/api/types.dart';
import 'package:ddirc/src/rust/frb_generated.dart';

class _FakeCore implements RustLibApi {
  final configs = <ServerConfig>[];
  final routes = <ConnectionRoute>[];
  int retries = 0;
  bool refuse = false;

  /// Something to happen while the keychain is being read.
  void Function()? whileReading;

  @override
  Future<BigInt> crateApiClientConnect({required ServerConfig config}) async {
    configs.add(config);
    return BigInt.from(configs.length);
  }

  @override
  Stream<IrcEvent> crateApiClientEventStream({required BigInt id}) =>
      const Stream.empty();

  @override
  Future<void> crateApiClientSetRoute({
    required BigInt id,
    required ConnectionRoute route,
  }) async {
    if (refuse) throw Exception('the connection is busy');
    routes.add(route);
  }

  @override
  Future<void> crateApiClientReconnect({required BigInt id}) async => retries++;

  @override
  Future<void> crateApiClientDisconnect({
    required BigInt id,
    String? reason,
  }) async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

const _keychain = MethodChannel('plugins.it_nomads.com/flutter_secure_storage');
const _mine = ProxyEndpoint(host: 'proxy.example.org', port: 1080);

Profile _network({
  String host = 'irc.example.org',
  ProxyMode mode = ProxyMode.followDefault,
}) => Profile(
  id: 'p1',
  name: 'Example',
  host: host,
  port: 6697,
  nickname: 'ddirc',
  proxyMode: mode,
);

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  final core = _FakeCore();
  late TorSettings tor;
  late ProxySettings proxies;
  late ProfileStore profiles;
  late Workspace workspace;

  setUpAll(() => RustLib.initMock(api: core));

  setUp(() async {
    core.configs.clear();
    core.routes.clear();
    core.retries = 0;
    core.refuse = false;
    core.whileReading = null;
    SharedPreferences.setMockInitialValues({});
    binding.defaultBinaryMessenger.setMockMethodCallHandler(_keychain, (
      call,
    ) async {
      final meanwhile = core.whileReading;
      core.whileReading = null;
      meanwhile?.call();
      return null;
    });
    tor = await TorSettings.load();
    proxies = await ProxySettings.load(tor: tor);
    profiles = await ProfileStore.load();
    workspace = Workspace(
      profiles: profiles,
      settings: await AppSettings.load(),
      proxies: proxies,
    );
  });

  tearDown(() {
    workspace.dispose();
    binding.defaultBinaryMessenger.setMockMethodCallHandler(_keychain, null);
  });

  Future<void> settle() =>
      Future<void>.delayed(const Duration(milliseconds: 20));

  Future<void> torOn({int port = 9999, bool ready = true}) async {
    tor.runningForTesting(port, ready: ready);
    await proxies.useBuiltIn(true);
    await settle();
  }

  Future<void> torOff() async {
    await proxies.useBuiltIn(false);
    tor.stoppedForTesting();
    await settle();
  }

  int? portOf(ConnectionRoute route) =>
      (route as ConnectionRoute_Open).proxy?.port;

  test('switching Tor on moves a network that is already up', () async {
    await workspace.connect(_network());
    expect(core.configs.single.proxy, isNull);
    expect(core.routes, isEmpty, reason: 'nothing has changed yet');

    await torOn();
    final route = core.routes.single as ConnectionRoute_Open;
    expect(route.proxy?.port, 9999);
    expect(route.proxy?.password, 'pw-9999', reason: "this start's password");
    expect(workspace.sessionFor('p1')!.proxy?.port, 9999);
  });

  test('a network set to Direct is moved as well', () async {
    await workspace.connect(_network(mode: ProxyMode.direct));
    await torOn();
    expect(portOf(core.routes.last), 9999);
  });

  test('while Tor starts the network waits, then goes through it', () async {
    await workspace.connect(_network());
    await torOn(ready: false);
    expect(core.routes.single, isA<ConnectionRoute_Hold>());

    tor.runningForTesting(9999, ready: true);
    await settle();
    expect(portOf(core.routes.last), 9999);
  });

  test('a network opened while Tor starts waits too', () async {
    await torOn(ready: false);
    await workspace.connect(_network());
    expect(core.configs.single.proxy?.port, 9999, reason: 'never direct');
    expect(core.routes.last, isA<ConnectionRoute_Hold>());
  });

  test('a Tor that restarted is followed to its new port', () async {
    await torOn();
    await workspace.connect(_network());
    tor.stoppedForTesting();
    await settle();
    expect(core.routes.last, isA<ConnectionRoute_Hold>());

    tor.runningForTesting(8888, ready: true);
    await settle();
    expect(portOf(core.routes.last), 8888);
  });

  test('switching Tor off holds the network until it is asked for', () async {
    await torOn();
    await workspace.connect(_network());
    await torOff();
    final held = core.routes.last as ConnectionRoute_Hold;
    expect(held.reason, contains('Tor was switched off'));
    expect(core.routes.whereType<ConnectionRoute_Open>(), isEmpty);

    // Something unrelated changing is not the user asking.
    tor.stoppedForTesting();
    await settle();
    expect(core.routes.whereType<ConnectionRoute_Open>(), isEmpty);

    await workspace.reconnect(_network());
    expect(portOf(core.routes.last), isNull);
    expect(core.retries, 1);
    expect(workspace.sessionFor('p1')!.proxy, isNull);
  });

  test('switching Tor back on needs no asking', () async {
    await torOn();
    await workspace.connect(_network());
    await torOff();
    await torOn(port: 7777);
    expect(portOf(core.routes.last), 7777);
  });

  test('asking while Tor is still starting does not go round it', () async {
    await torOn(ready: false);
    await workspace.connect(_network());
    await workspace.reconnect(_network());
    expect(core.routes.whereType<ConnectionRoute_Open>(), isEmpty);
  });

  test('a proxy no longer used holds the network as well', () async {
    await proxies.save(enabled: true, endpoint: _mine);
    await workspace.connect(_network());
    await proxies.save(enabled: false, endpoint: _mine);
    await settle();
    expect(
      (core.routes.single as ConnectionRoute_Hold).reason,
      contains('proxy'),
    );
  });

  test('a server on this machine stays direct and its files do not', () async {
    await workspace.connect(_network(host: '127.0.0.1'));
    await torOn(ready: false);
    var route = core.routes.last as ConnectionRoute_Open;
    expect(route.proxy, isNull);
    expect(route.fileProxy?.port, 9999);
    expect(workspace.sessionFor('p1')!.usesProxy, isTrue);

    // With no Tor to go through, they go nowhere.
    tor.stoppedForTesting(failure: 'no port');
    await settle();
    route = core.routes.last as ConnectionRoute_Open;
    expect(route.proxy, isNull);
    expect(route.fileProxy, isNotNull);

    await torOff();
    expect((core.routes.last as ConnectionRoute_Open).fileProxy, isNull);
  });

  test(
    'a connection that cannot be told is closed, not left as it was',
    () async {
      await workspace.connect(_network());
      core.refuse = true;
      await torOn();
      expect(workspace.sessionFor('p1'), isNull);
      expect(workspace.failureFor('p1'), isNotNull);
    },
  );

  test(
    'editing the host does not make a live connection a local one',
    () async {
      await proxies.save(enabled: true, endpoint: _mine);
      await profiles.save(_network());
      await workspace.connect(_network());
      // The connection is still to the old host, wherever the next one goes.
      await profiles.save(_network(host: 'localhost'));
      await proxies.save(
        enabled: true,
        endpoint: const ProxyEndpoint(host: 'proxy.example.org', port: 1081),
      );
      await settle();
      expect(portOf(core.routes.last), 1081);
    },
  );

  test('Tor switched on while connecting is not too late', () async {
    core.whileReading = () {
      tor.runningForTesting(9999, ready: true);
      unawaited(proxies.useBuiltIn(true));
    };
    await workspace.connect(_network());
    expect(core.configs.single.proxy?.port, 9999);
  });

  test('changes in quick succession end where the settings do', () async {
    await workspace.connect(_network());
    for (var port = 7001; port <= 7005; port++) {
      tor.runningForTesting(port, ready: true);
      unawaited(proxies.useBuiltIn(true));
      await Future<void>.delayed(Duration.zero);
    }
    await settle();
    expect(portOf(core.routes.last), 7005);
  });
}
