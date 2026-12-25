// Tests for the secrets a saved profile carries: the SASL password, this
// network's own proxy password, the server password (PASS) and the NickServ
// password. All four live in the platform keychain, never in the plain
// preferences file, and each keeps to the same null/empty/value contract:
// null on save leaves what is stored alone, empty clears it, anything else
// replaces it.
//
// The keychain itself is stubbed with a small in-memory fake rather than the
// no-op used elsewhere, because these tests care about what a write then a
// read actually round-trips to, not just that the calls do not throw.

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/profile.dart';

const _keychain = MethodChannel('plugins.it_nomads.com/flutter_secure_storage');

Profile _profile(String id) => Profile(
  id: id,
  name: id,
  host: '$id.example.org',
  port: 6697,
  nickname: 'ddirc',
);

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  final fakeKeychain = <String, String>{};
  final calls = <String>[];
  var broken = false;
  Completer<void>? stuck;

  setUp(() {
    fakeKeychain.clear();
    calls.clear();
    broken = false;
    stuck = null;
    SharedPreferences.setMockInitialValues({});
    binding.defaultBinaryMessenger.setMockMethodCallHandler(_keychain, (
      call,
    ) async {
      final args = call.arguments as Map<Object?, Object?>;
      final key = args['key'] as String?;
      calls.add('${call.method} $key');
      // Only the secret these tests are about: a save clears the unused ones on
      // the way, and would wait at those instead.
      if (key?.startsWith('server-pass.') ?? false) await stuck?.future;
      if (broken) throw PlatformException(code: 'locked');
      switch (call.method) {
        case 'read':
          return fakeKeychain[key];
        case 'write':
          fakeKeychain[key!] = args['value']! as String;
          return null;
        case 'delete':
          fakeKeychain.remove(key);
          return null;
        default:
          return null;
      }
    });
  });

  tearDown(() {
    binding.defaultBinaryMessenger.setMockMethodCallHandler(_keychain, null);
  });

  group('channel passwords', () {
    test('are kept in the keychain and nowhere else', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), channelKeys: {'#secret': 'letmein'});
      expect(await store.channelKeysFor('a'), {'#secret': 'letmein'});
      final prefs = await SharedPreferences.getInstance();
      for (final key in prefs.getKeys()) {
        expect('${prefs.get(key)}', isNot(contains('letmein')));
      }
      // Null leaves them, empty clears them.
      await store.save(_profile('a'));
      expect(await store.channelKeysFor('a'), isNotEmpty);
      await store.save(_profile('a'), channelKeys: {});
      expect(fakeKeychain, isEmpty);
    });

    test('go when the network does', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), channelKeys: {'#secret': 'letmein'});
      await store.remove('a');
      expect(fakeKeychain, isEmpty);
    });
  });

  group('saving', () {
    test('does not wait for the keychain to write the network', () async {
      final store = await ProfileStore.load();
      stuck = Completer<void>();
      final saving = store.save(_profile('a'), serverPassword: 'hunter2');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      // The app is closed here, with the keychain still asking.
      expect((await ProfileStore.load()).byId('a'), isNotNull);
      stuck!.complete();
      expect(await saving, isTrue);
    });

    test('says when a password was not kept, and keeps the rest', () async {
      final store = await ProfileStore.load();
      broken = true;
      expect(
        await store.save(_profile('a'), serverPassword: 'hunter2'),
        isFalse,
      );
      expect((await ProfileStore.load()).byId('a'), isNotNull);
    });

    test('an old password is not read once its replacement began', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'old');
      expect(await store.serverPasswordFor('a'), 'old');

      stuck = Completer<void>();
      final saving = store.save(_profile('a'), serverPassword: 'new');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      // Closed here: the profile is the new one, the keychain has the old word.
      final reopened = await ProfileStore.load();
      final held = stuck!;
      stuck = null;
      expect(fakeKeychain.values, contains('old'));
      expect(await reopened.serverPasswordFor('a'), isNull);

      held.complete();
      expect(await saving, isTrue);
      expect(await store.serverPasswordFor('a'), 'new');
      expect(await (await ProfileStore.load()).serverPasswordFor('a'), 'new');
    });

    test(
      'a password that would not be cleared is said, and not used',
      () async {
        final store = await ProfileStore.load();
        await store.save(_profile('a'), serverPassword: 'old');
        broken = true;
        expect(await store.save(_profile('a'), serverPassword: ''), isFalse);
        broken = false;
        expect(await store.serverPasswordFor('a'), isNull);
        expect(
          await (await ProfileStore.load()).serverPasswordFor('a'),
          isNull,
        );

        // Said again for as long as it is there.
        broken = true;
        expect(await store.save(_profile('a')), isFalse);
        broken = false;

        // And the next save clears it, without being asked to again.
        expect(await store.save(_profile('a')), isTrue);
        expect(fakeKeychain, isEmpty);
      },
    );

    test('of two saves at once the second wins, and is waited for', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'old');

      final gate = stuck = Completer<void>();
      final first = store.save(_profile('a'), serverPassword: 'first');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      // The first is waiting on the keychain. The second will be refused by it.
      stuck = null;
      final second = store.save(_profile('a'), serverPassword: 'second');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      expect(fakeKeychain.values, isNot(contains('second')));
      broken = true;
      gate.complete();
      await Future.wait([first, second]);
      broken = false;
      expect(await store.serverPasswordFor('a'), isNull);

      expect(await store.save(_profile('a'), serverPassword: 'third'), isTrue);
      expect(await store.serverPasswordFor('a'), 'third');
    });

    test('the first of two saves does not settle for the second', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'old');
      final one = stuck = Completer<void>();
      final first = store.save(_profile('a'), serverPassword: 'first');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      final two = stuck = Completer<void>();
      final second = store.save(_profile('a'), serverPassword: 'second');
      one.complete();
      expect(await first, isTrue);
      expect(fakeKeychain.values, contains('first'));
      // Closed or read here, 'first' belongs to a server already replaced.
      stuck = null;
      expect(await store.serverPasswordFor('a'), isNull);
      two.complete();
      expect(await second, isTrue);
      expect(await store.serverPasswordFor('a'), 'second');
    });

    test('a save without a password leaves one being stored alone', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'old');
      final gate = stuck = Completer<void>();
      final first = store.save(_profile('a'), serverPassword: 'typed');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      stuck = null;
      final second = store.save(_profile('a'));
      gate.complete();
      expect(await Future.wait([first, second]), [true, true]);
      expect(await store.serverPasswordFor('a'), 'typed');
    });

    test('removing waits for a save, so no password outlives it', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'old');
      final gate = stuck = Completer<void>();
      final saving = store.save(_profile('a'), serverPassword: 'late');
      await Future<void>.delayed(const Duration(milliseconds: 20));
      stuck = null;
      final removing = store.remove('a');
      gate.complete();
      await Future.wait([saving, removing]);
      expect(fakeKeychain, isEmpty);
    });

    test('a new network with no password asks the keychain nothing', () async {
      final store = await ProfileStore.load();
      expect(await store.save(_profile('a'), password: ''), isTrue);
      expect(calls, isEmpty);
    });
  });

  group('server password', () {
    test('round-trips through save', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'hunter2');
      expect(await store.serverPasswordFor('a'), 'hunter2');
    });

    test('null leaves a stored value untouched', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'hunter2');
      await store.save(_profile('a').copyWith(nickname: 'other'));
      expect(await store.serverPasswordFor('a'), 'hunter2');
    });

    test('empty string deletes it', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), serverPassword: 'hunter2');
      await store.save(_profile('a'), serverPassword: '');
      expect(await store.serverPasswordFor('a'), isNull);
    });
  });

  group('NickServ password', () {
    test('round-trips through save', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), nickservPassword: 'swordfish');
      expect(await store.nickservPasswordFor('a'), 'swordfish');
    });

    test('null leaves a stored value untouched', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), nickservPassword: 'swordfish');
      await store.save(_profile('a').copyWith(nickname: 'other'));
      expect(await store.nickservPasswordFor('a'), 'swordfish');
    });

    test('empty string deletes it', () async {
      final store = await ProfileStore.load();
      await store.save(_profile('a'), nickservPassword: 'swordfish');
      await store.save(_profile('a'), nickservPassword: '');
      expect(await store.nickservPasswordFor('a'), isNull);
    });
  });

  test('remove clears every secret prefix, not just SASL and proxy', () async {
    final store = await ProfileStore.load();
    await store.save(
      _profile('a'),
      password: 'sasl-pw',
      proxyPassword: 'proxy-pw',
      serverPassword: 'server-pw',
      nickservPassword: 'nickserv-pw',
    );

    await store.remove('a');

    expect(await store.passwordFor('a'), isNull);
    expect(await store.proxyPasswordFor('a'), isNull);
    expect(await store.serverPasswordFor('a'), isNull);
    expect(await store.nickservPasswordFor('a'), isNull);
  });

  group('Profile.toConfig', () {
    test('carries both secrets through to ServerConfig', () {
      final config = _profile(
        'a',
      ).toConfig(serverPassword: 'server-pw', nickservPassword: 'nickserv-pw');
      expect(config.serverPassword, 'server-pw');
      expect(config.nickservPassword, 'nickserv-pw');
    });

    test('normalizes an empty string to null for both', () {
      final config = _profile('a')
          .toConfig(serverPassword: '', nickservPassword: '');
      expect(config.serverPassword, isNull);
      expect(config.nickservPassword, isNull);
    });

    test('omitting both leaves them null', () {
      final config = _profile('a').toConfig();
      expect(config.serverPassword, isNull);
      expect(config.nickservPassword, isNull);
    });
  });
}
