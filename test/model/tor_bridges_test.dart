// Bridges, for somebody who would rather not be seen using Tor. The promise that
// matters is that Tor never starts without them once they are switched on: not
// when they cannot be read, not when a change overtakes a start.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/proxy.dart';
import 'package:ddirc/src/model/tor.dart';
import 'package:ddirc/src/rust/api/tor.dart' as core;
import 'package:ddirc/src/rust/frb_generated.dart';
import 'package:ddirc/src/theme.dart';
import 'package:ddirc/src/ui/settings/settings_chrome.dart';
import 'package:ddirc/src/ui/settings/tor_section.dart';

const _keychain = MethodChannel('plugins.it_nomads.com/flutter_secure_storage');
const _paths = MethodChannel('plugins.flutter.io/path_provider');

const _bridge = '192.0.2.10:443 0123456789ABCDEF0123456789ABCDEF01234567';

/// Tor as the core has it: one at a time, and a second start is answered with
/// the one that is running.
class _FakeCore implements RustLibApi {
  final starts = <List<String>?>[];
  bool running = false;

  /// What was kept each time the rest was to be forgotten.
  final kept = <List<String>?>[];

  /// How many tries find a file still open.
  int stuckFor = 0;

  @override
  Future<bool> crateApiTorTorForgetOtherBridges({
    required String dataDir,
    List<String>? bridges,
  }) async {
    kept.add(bridges);
    return stuckFor-- <= 0;
  }

  @override
  Future<core.TorEndpoint> crateApiTorTorStart({
    required String dataDir,
    List<String>? bridges,
  }) async {
    await Future<void>.delayed(const Duration(milliseconds: 1));
    if (!running) starts.add(bridges);
    running = true;
    return const core.TorEndpoint(port: 9050, username: 'u', password: 'p');
  }

  @override
  Future<void> crateApiTorTorStop() async {
    await Future<void>.delayed(const Duration(milliseconds: 1));
    running = false;
  }

  @override
  Stream<core.TorStatus> crateApiTorTorStatusStream() => const Stream.empty();

  @override
  List<String> crateApiTorTorParseBridges({required String text}) {
    if (text.startsWith('obfs4')) {
      throw const FormatException('Line 1 needs an extra program');
    }
    return text.split('\n');
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  final fake = _FakeCore();
  late Map<String, String> keychain;
  late bool keychainWorks;

  setUpAll(() => RustLib.initMock(api: fake));

  setUp(() {
    fake
      ..starts.clear()
      ..kept.clear()
      ..stuckFor = 0
      ..running = false;
    keychain = {};
    keychainWorks = true;
    SharedPreferences.setMockInitialValues({});
    TorSettings.hasNetwork = () async => true;
    TorSettings.forgetAgainAfter = const Duration(milliseconds: 1);
    binding.defaultBinaryMessenger
      ..setMockMethodCallHandler(_paths, (_) async => '.')
      ..setMockMethodCallHandler(_keychain, (call) async {
        if (!keychainWorks) throw PlatformException(code: 'locked');
        final args = (call.arguments as Map).cast<String, Object?>();
        final key = args['key'] as String?;
        switch (call.method) {
          case 'read':
            return keychain[key];
          case 'write':
            keychain[key!] = args['value']! as String;
        }
        return null;
      });
  });

  tearDown(() {
    binding.defaultBinaryMessenger
      ..setMockMethodCallHandler(_paths, null)
      ..setMockMethodCallHandler(_keychain, null);
  });

  Future<TorSettings> load() async {
    final tor = await TorSettings.load();
    addTearDown(tor.dispose);
    return tor;
  }

  test('saved bridges are what Tor starts with, now and next time', () async {
    final tor = await load();
    expect(await tor.useBridges(_bridge), isNull);
    expect(fake.starts, isEmpty, reason: 'Tor is off, and stays off');

    await tor.setEnabled(true);
    expect(fake.starts, [
      [_bridge],
    ]);

    fake.running = false;
    final next = await load();
    await next.startIfEnabled();
    expect(fake.starts.last, [_bridge]);
  });

  test('changing them starts Tor again, and so does going without', () async {
    final tor = await load();
    await tor.setEnabled(true);
    await tor.useBridges(_bridge);
    await tor.stopUsingBridges();
    expect(fake.starts, [
      null,
      [_bridge],
      null,
    ]);
    expect(await tor.savedBridges(), _bridge, reason: 'kept for another time');
  });

  test('what Tor noted about old bridges goes even with Tor off', () async {
    final tor = await load();
    await tor.useBridges(_bridge);
    await tor.stopUsingBridges();
    expect(fake.kept, [
      [_bridge],
      null,
    ]);
    expect(fake.starts, isEmpty);
  });

  test(
    'notes that could not be deleted are tried again, then left be',
    () async {
      final tor = await load();
      await tor.useBridges(_bridge);
      fake.kept.clear();
      fake.stuckFor = 2;
      await tor.stopUsingBridges();
      await Future<void>.delayed(const Duration(milliseconds: 200));
      expect(fake.kept, [null, null, null]);

      fake.kept.clear();
      fake.stuckFor = 1000;
      await tor.useBridges(_bridge);
      await Future<void>.delayed(const Duration(seconds: 1));
      expect(fake.kept, hasLength(30));
    },
  );

  test('a launch with Tor off finishes what was interrupted', () async {
    final tor = await load();
    await tor.startIfEnabled();
    await pumpEventQueue();
    expect(fake.kept, [null]);
    expect(fake.starts, isEmpty);
  });

  test('nothing is deleted while the bridges in use are not known', () async {
    final tor = await load();
    await tor.useBridges(_bridge);
    fake.kept.clear();
    keychainWorks = false;
    final next = await load();
    await next.startIfEnabled();
    await pumpEventQueue();
    expect(fake.kept, isEmpty);
  });

  test('a start already under way does not win over a change', () async {
    final tor = await load();
    final starting = tor.setEnabled(true);
    final changing = tor.useBridges(_bridge);
    await Future.wait([starting, changing]);
    expect(fake.running, isTrue);
    expect(fake.starts.last, [_bridge]);
  });

  test('bridges that cannot be read mean no Tor, not a Tor without', () async {
    final tor = await load();
    await tor.useBridges(_bridge);
    keychainWorks = false;
    await tor.setEnabled(true);
    expect(fake.starts, isEmpty);
    expect(tor.running, isFalse);
    expect(tor.failure, contains('not started without them'));

    keychainWorks = true;
    keychain.clear();
    final next = await load();
    await next.startIfEnabled();
    expect(fake.starts, isEmpty);
    expect(next.failure, isNotNull);
  });

  test('a bridge that is no use changes nothing', () async {
    final tor = await load();
    expect(await tor.useBridges('obfs4 1.2.3.4:5'), contains('extra program'));
    expect(tor.usesBridges, isFalse);
    expect(keychain, isEmpty);

    keychainWorks = false;
    expect(await tor.useBridges(_bridge), contains('could not be stored'));
    expect(tor.usesBridges, isFalse);
  });

  test('the bridges are in the keychain and not in the preferences', () async {
    final tor = await load();
    await tor.useBridges(_bridge);
    final prefs = await SharedPreferences.getInstance();
    for (final key in prefs.getKeys()) {
      expect('${prefs.get(key)}', isNot(contains('192.0.2.10')));
    }
    expect(keychain.values, [_bridge]);
  });

  testWidgets('can be set before Tor is ever switched on', (tester) async {
    final tor = await load();
    final proxies = await ProxySettings.load(tor: tor);
    await tester.pumpWidget(
      ProxyScope(
        settings: proxies,
        child: TorScope(
          tor: tor,
          child: MaterialApp(
            theme: Tokens.themeFor(Tokens.dark),
            home: const Scaffold(
              body: SingleChildScrollView(child: TorSection()),
            ),
          ),
        ),
      ),
    );
    expect(find.text('Save bridges'), findsNothing);
    await tester.tap(find.byType(SettingsSwitch).last);
    await tester.pumpAndSettle();
    expect(find.textContaining('Not in use yet'), findsOneWidget);
    expect(tor.usesBridges, isFalse);

    await tester.enterText(find.byType(TextField), 'obfs4 1.2.3.4:5');
    await tester.tap(find.text('Save bridges'));
    await tester.pumpAndSettle();
    expect(find.textContaining('extra program'), findsOneWidget);

    await tester.enterText(find.byType(TextField), _bridge);
    await tester.pump();
    expect(
      find.textContaining('extra program'),
      findsNothing,
      reason: 'it was about the line before',
    );
    await tester.tap(find.text('Save bridges'));
    await tester.pumpAndSettle();
    expect(tor.usesBridges, isTrue);
    expect(find.textContaining('In use.'), findsOneWidget);
    expect(fake.starts, isEmpty);
  });
}
