// Getting into channels and putting people out of them: what each way of asking
// tells the core. The browser and the notice are here too, because what matters
// about them is the same thing.

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/session.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/rust/api/types.dart';
import 'package:ddirc/src/rust/frb_generated.dart';
import 'package:ddirc/src/theme.dart';
import 'package:ddirc/src/ui/chat/notice_bar.dart';
import 'package:ddirc/src/ui/settings/channel_browser_dialog.dart';

class _FakeCore implements RustLibApi {
  final told = <String>[];

  @override
  Future<void> crateApiClientJoin({
    required BigInt id,
    required String channel,
    String? key,
  }) async => told.add('join $channel key=$key');

  @override
  Future<void> crateApiClientKick({
    required BigInt id,
    required String channel,
    required String nick,
    String? reason,
  }) async => told.add('kick $channel $nick reason=$reason');

  @override
  Future<void> crateApiClientListChannels({required BigInt id}) async {}

  @override
  Future<void> crateApiClientDisconnect({
    required BigInt id,
    String? reason,
  }) async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final core = _FakeCore();
  setUpAll(() => RustLib.initMock(api: core));
  setUp(() {
    core.told.clear();
    SharedPreferences.setMockInitialValues({});
  });

  Future<SessionModel> session() async {
    final s = SessionModel(
      connectionId: BigInt.zero,
      profileId: 'p1',
      config: const ServerConfig(
        host: 'irc.example.org',
        port: 6697,
        nickname: 'me',
        altNicks: [],
        channels: [],
      ),
      settings: await AppSettings.load(),
    );
    s.receiveForTesting(
      const IrcEvent.status(status: ConnectionStatus.connected()),
    );
    return s;
  }

  void enter(SessionModel s, String channel) {
    s
      ..receiveForTesting(
        IrcEvent.joined(channel: channel, nick: 'me', isSelf: true),
      )
      ..select(channel);
  }

  test('/join takes a password after the name', () async {
    final s = await session();
    expect(await s.submit('/join #open'), isNull);
    expect(await s.submit('/join #secret  letmein'), isNull);
    expect(core.told, ['join #open key=null', 'join #secret key=letmein']);
  });

  test('/kick names someone, and may say why', () async {
    final s = await session();
    expect(await s.submit('/kick bob'), 'not in a channel');
    enter(s, '#room');
    expect(await s.submit('/kick'), contains('usage: /kick <nick>'));
    expect(await s.submit('/kick bob'), isNull);
    expect(await s.submit('/kick bob far too loud'), isNull);
    expect(core.told, [
      'kick #room bob reason=null',
      'kick #room bob reason=far too loud',
    ]);
  });

  testWidgets('an invitation waits to be accepted', (tester) async {
    final s = await session();
    s.receiveForTesting(
      const IrcEvent.invited(channel: '#secret', by: 'alice'),
    );
    expect(core.told, isEmpty);
    await tester.pumpWidget(
      MaterialApp(
        theme: Tokens.themeFor(Tokens.dark),
        home: Scaffold(
          body: NoticeBar(notice: s.notice!, onDismiss: s.dismissNotice),
        ),
      ),
    );
    expect(find.text('alice invites you to #secret'), findsOneWidget);
    await tester.tap(find.text('Join'));
    await tester.pump();
    expect(core.told, ['join #secret key=null']);
    expect(s.notice, isNull);
  });

  test('an invitation shows what would mislead', () async {
    final s = await session();
    s.receiveForTesting(
      const IrcEvent.invited(channel: '#a\u202Eb', by: 'alice'),
    );
    expect(s.notice!.message, 'alice invites you to #a⟦U+202E⟧b');
    s.dismissNotice();
  });

  test('somebody blocked cannot invite', () async {
    final s = await session();
    s.settings.block('p1', 'alice');
    s.receiveForTesting(
      const IrcEvent.invited(channel: '#secret', by: 'alice'),
    );
    expect(s.notice, isNull);
  });

  testWidgets('the browser joins a name the server did not list', (
    tester,
  ) async {
    final s = await session();
    await tester.pumpWidget(
      MaterialApp(
        theme: Tokens.themeFor(Tokens.dark),
        home: Scaffold(
          body: Builder(
            builder: (context) => TextButton(
              onPressed: () => ChannelBrowserDialog.show(context, s),
              child: const Text('open'),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.text('open'));
    // Not settled: the browser spins until the server answers.
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));
    await tester.enterText(find.byType(EditableText), 'two words');
    await tester.pump();
    expect(find.textContaining('Join #'), findsNothing);
    await tester.enterText(find.byType(EditableText), 'hidden');
    await tester.pump();
    await tester.tap(find.text('Join #hidden'));
    await tester.pump(const Duration(seconds: 1));
    expect(core.told, ['join #hidden key=null']);
    s.dispose();
    await tester.pump(const Duration(minutes: 2));
  });
}
