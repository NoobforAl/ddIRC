// What becomes of something typed while there is no connection to send it on.
//
// It used to be accepted, shown nowhere and dropped, so each test here is about
// one of the two things that must be true instead: the user is told, and what
// they typed is still theirs.

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/chat_state.dart';
import 'package:ddirc/src/model/history.dart';
import 'package:ddirc/src/model/marks.dart';
import 'package:ddirc/src/model/notice.dart';
import 'package:ddirc/src/model/profile.dart';
import 'package:ddirc/src/model/session.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/rust/api/types.dart' as rust;
import 'package:ddirc/src/rust/frb_generated.dart';
import 'package:ddirc/src/theme.dart';
import 'package:ddirc/src/ui/shell/session_screen.dart';

class _FakeCore implements RustLibApi {
  final sent = <String>[];
  final joins = <String>[];
  bool busy = false;

  @override
  Future<void> crateApiClientSendMessage({
    required BigInt id,
    required String target,
    required String text,
  }) async {
    if (busy) throw Exception('too busy');
    sent.add(text);
  }

  @override
  Future<void> crateApiClientJoin({
    required BigInt id,
    required String channel,
    String? key,
  }) async => joins.add(channel);

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Future<SessionModel> _session({bool xmpp = false}) async {
  SharedPreferences.setMockInitialValues({});
  return SessionModel(
    connectionId: BigInt.zero,
    profileId: 'p1',
    config: const rust.ServerConfig(
      host: 'irc.example.org',
      port: 6697,
      nickname: 'me',
      altNicks: [],
      channels: [],
    ),
    settings: await AppSettings.load(),
    isXmpp: xmpp,
  );
}

void _status(SessionModel s, rust.ConnectionStatus status) =>
    s.receiveForTesting(rust.IrcEvent.status(status: status));

void _joined(SessionModel s, String channel) => s.receiveForTesting(
  rust.IrcEvent.joined(channel: channel, nick: 'me', isSelf: true),
);

final _reconnecting = rust.ConnectionStatus.reconnecting(
  retryInSecs: BigInt.from(30),
  attempt: 2,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late _FakeCore core;

  setUpAll(() {
    core = _FakeCore();
    RustLib.initMock(api: core);
  });

  setUp(() {
    core.sent.clear();
    core.joins.clear();
    core.busy = false;
    MessageHistory.instance.resetForTest();
    ConversationStates.instance.resetForTest();
    Marks.instance.resetForTest();
  });

  test('IRC refuses it while there is no connection', () async {
    final s = await _session();
    _joined(s, '#one');
    _status(s, _reconnecting);
    expect(await s.submit('hello'), contains('Not connected'));
    expect(await s.submit('/topic hello'), contains('Not connected'));
    expect(await s.submit('/query bob'), isNull, reason: 'asks nobody');
    expect(core.sent, isEmpty);
  });

  test('an XMPP account that is reconnecting keeps it to send', () async {
    final s = await _session(xmpp: true);
    _joined(s, 'room@conference.example.org');
    _status(s, _reconnecting);
    expect(await s.submit('hello'), isNull);
    _status(s, const rust.ConnectionStatus.disconnected());
    expect(await s.submit('hello'), contains('Not connected'));
    expect(core.sent, ['hello']);
  });

  test('a core that will not take it is an answer, not a crash', () async {
    final s = await _session();
    _joined(s, '#one');
    _status(s, const rust.ConnectionStatus.connected());
    core.busy = true;
    expect(await s.submit('hello'), isNotNull);
  });

  test('a channel on screen that we are not in can be joined', () async {
    final s = await _session();
    _joined(s, '#one');
    await s.joinChannel('#one');
    expect(core.joins, isEmpty, reason: 'already in it');

    // Back after a drop, and #one has not let us in.
    s.receiveForTesting(
      const rust.IrcEvent.registered(
        nick: 'me',
        auth: rust.AuthOutcome.anonymous(),
      ),
    );
    await s.joinChannel('#one');
    expect(core.joins, ['#one']);
  });

  testWidgets('what was typed goes back in the box', (tester) async {
    tester.view.physicalSize = const Size(1400, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);

    final s = await _session();
    _joined(s, '#one');
    s.select('#one');
    _status(s, const rust.ConnectionStatus.disconnected());
    await tester.pumpWidget(
      SettingsScope(
        settings: s.settings,
        child: ProfileScope(
          store: await ProfileStore.load(),
          child: MaterialApp(
            theme: Tokens.themeFor(Tokens.dark),
            home: SessionScreen(session: s),
          ),
        ),
      ),
    );
    await tester.pump(const Duration(seconds: 1));

    await tester.enterText(find.byType(TextField).last, 'do not lose this');
    await tester.testTextInput.receiveAction(TextInputAction.send);
    await tester.pump(const Duration(seconds: 1));

    expect(core.sent, isEmpty);
    expect(find.text('do not lose this'), findsOneWidget);
    expect(find.textContaining('Not connected'), findsWidgets);
    expect(
      ConversationStates.instance.draftOf('p1', '#one'),
      'do not lose this',
    );
    // Let the notice, and the draft's write, come due.
    await tester.pump(noticeLifetime);
  });
}
