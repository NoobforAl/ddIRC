// What the keyboard does on the main screen: complete a nick, bring back what
// was sent, and go between conversations and networks.

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/chat_state.dart';
import 'package:ddirc/src/model/composing.dart';
import 'package:ddirc/src/model/history.dart';
import 'package:ddirc/src/model/marks.dart';
import 'package:ddirc/src/model/people.dart';
import 'package:ddirc/src/model/profile.dart';
import 'package:ddirc/src/model/proxy.dart';
import 'package:ddirc/src/model/session.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/model/workspace.dart';
import 'package:ddirc/src/rust/api/types.dart' hide TextSpan;
import 'package:ddirc/src/rust/api/types.dart' as rust show TextSpan;
import 'package:ddirc/src/rust/frb_generated.dart';
import 'package:ddirc/src/theme.dart';
import 'package:ddirc/src/ui/shell/workspace_screen.dart';

class _FakeCore implements RustLibApi {
  int connections = 0;

  @override
  Future<BigInt> crateApiClientConnect({required ServerConfig config}) async =>
      BigInt.from(++connections);

  @override
  Stream<IrcEvent> crateApiClientEventStream({required BigInt id}) =>
      const Stream.empty();

  @override
  Future<void> crateApiClientSendMessage({
    required BigInt id,
    required String target,
    required String text,
  }) async {}

  @override
  Future<void> crateApiClientSetRoute({
    required BigInt id,
    required ConnectionRoute route,
  }) async {}

  @override
  Future<void> crateApiClientDisconnect({
    required BigInt id,
    String? reason,
  }) async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

ChatMessage _said(String nick) => ChatMessage(
  target: const Target.channel(name: '#one'),
  sender: nick,
  spans: const [
    rust.TextSpan(
      text: 'hello',
      style: SpanStyle(
        bold: false,
        italic: false,
        underline: false,
        strikethrough: false,
        monospace: false,
        inverse: false,
      ),
    ),
  ],
  isSelf: false,
  isMention: false,
  isAction: false,
  isNotice: false,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: _FakeCore()));
  setUp(() {
    SharedPreferences.setMockInitialValues({});
    MessageHistory.instance.resetForTest();
    ConversationStates.instance.resetForTest();
    Marks.instance.resetForTest();
    People.instance.resetForTest();
    SentLines.instance.resetForTest();
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('plugins.it_nomads.com/flutter_secure_storage'),
          (_) async => null,
        );
  });

  Future<Workspace> open(WidgetTester tester, {int networks = 1}) async {
    tester.view.physicalSize = const Size(1300, 900);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final settings = await AppSettings.load();
    final store = await ProfileStore.load();
    for (var i = 1; i <= networks; i++) {
      await store.save(
        Profile(
          id: 'p$i',
          name: 'net$i',
          host: 'irc$i.example.org',
          port: 6697,
          nickname: 'me',
        ),
      );
    }
    final proxies = await ProxySettings.load();
    final workspace = Workspace(
      profiles: store,
      settings: settings,
      proxies: proxies,
    );
    for (final profile in store.profiles) {
      await workspace.connect(profile);
      final session = workspace.sessionFor(profile.id)!
        ..receiveForTesting(
          const IrcEvent.status(status: ConnectionStatus.connected()),
        );
      for (final channel in ['#one', '#two', '#three']) {
        session
          ..receiveForTesting(
            IrcEvent.joined(channel: channel, nick: 'me', isSelf: true),
          )
          ..select(channel);
      }
      session.select('#one');
    }
    workspace.select('p1');
    await tester.pumpWidget(
      SettingsScope(
        settings: settings,
        child: ProfileScope(
          store: store,
          child: ProxyScope(
            settings: proxies,
            child: WorkspaceScope(
              workspace: workspace,
              child: MaterialApp(
                theme: Tokens.themeFor(Tokens.dark),
                home: const WorkspaceScreen(),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();
    return workspace;
  }

  void people(SessionModel session, List<String> nicks) {
    session.receiveForTesting(
      IrcEvent.memberList(
        channel: '#one',
        members: [
          for (final nick in nicks)
            MemberView(nick: nick, away: false, sortKey: nick),
        ],
      ),
    );
  }

  Future<void> press(
    WidgetTester tester,
    LogicalKeyboardKey key, {
    bool control = false,
    bool shift = false,
  }) async {
    if (control) await tester.sendKeyDownEvent(LogicalKeyboardKey.controlLeft);
    if (shift) await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
    await tester.sendKeyEvent(key);
    if (shift) await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
    if (control) await tester.sendKeyUpEvent(LogicalKeyboardKey.controlLeft);
    await tester.pumpAndSettle();
  }

  Finder box() => find.byType(TextField).last;
  String typed(WidgetTester tester) =>
      tester.widget<TextField>(box()).controller!.text;

  testWidgets('Tab goes through the nicks, whoever spoke last first', (
    tester,
  ) async {
    final session = (await open(tester)).active!;
    people(session, ['alan', 'Alice', 'albert', 'bob', 'me']);
    session.receiveForTesting(IrcEvent.message(message: _said('Alice')));
    await tester.pumpAndSettle();

    await tester.enterText(box(), 'al');
    final seen = <String>[];
    for (var i = 0; i < 4; i++) {
      await press(tester, LogicalKeyboardKey.tab);
      seen.add(typed(tester));
    }
    expect(seen, ['Alice: ', 'alan: ', 'albert: ', 'Alice: ']);
    await press(tester, LogicalKeyboardKey.tab, shift: true);
    expect(typed(tester), 'albert: ');

    await tester.enterText(box(), 'ask bo');
    await press(tester, LogicalKeyboardKey.tab);
    expect(typed(tester), 'ask bob ');
    await tester.enterText(box(), 'zzz');
    await press(tester, LogicalKeyboardKey.tab);
    expect(typed(tester), 'zzz');
  });

  testWidgets('Enter sends, and with Shift it does not', (tester) async {
    await open(tester);
    await tester.enterText(box(), 'one line');
    await press(tester, LogicalKeyboardKey.enter, shift: true);
    expect(typed(tester), startsWith('one line'));
    await press(tester, LogicalKeyboardKey.enter);
    expect(typed(tester), '');
    expect(SentLines.instance.of('p1', '#one').last, 'one line');
  });

  testWidgets('an invitation is still there after saying something', (
    tester,
  ) async {
    final session = (await open(tester)).active!
      ..receiveForTesting(
        const IrcEvent.invited(channel: '#secret', by: 'alice'),
      );
    await tester.pumpAndSettle();
    await tester.enterText(box(), 'in a moment');
    await press(tester, LogicalKeyboardKey.enter);
    expect(typed(tester), '');
    expect(session.notice?.message, 'alice invites you to #secret');
    session.dismissNotice();
    await tester.pumpAndSettle();
  });

  testWidgets('Up brings back what was sent, and never over something typed', (
    tester,
  ) async {
    await open(tester);
    for (final line in ['first', 'second']) {
      await tester.enterText(box(), line);
      await tester.testTextInput.receiveAction(TextInputAction.send);
      await tester.pumpAndSettle();
    }
    expect(typed(tester), '');
    await press(tester, LogicalKeyboardKey.arrowUp);
    expect(typed(tester), 'second');
    await press(tester, LogicalKeyboardKey.arrowUp);
    expect(typed(tester), 'first');
    await press(tester, LogicalKeyboardKey.arrowUp);
    expect(typed(tester), 'first');
    await press(tester, LogicalKeyboardKey.arrowDown);
    await press(tester, LogicalKeyboardKey.arrowDown);
    expect(typed(tester), '');

    await tester.enterText(box(), 'half a thought');
    // Flutter moves the caret in the text it last drew, so draw it.
    await tester.pump();
    await press(tester, LogicalKeyboardKey.arrowUp);
    expect(typed(tester), 'half a thought');
  });

  test('a line with a password in it is not brought back', () {
    final sent = SentLines.instance;
    for (final line in [
      '/join #team letmein',
      '/msg NickServ IDENTIFY hunter2',
      '/msg Q AUTH me hunter2',
      '/msg X@channels.undernet.org login me hunter2',
      '/msg bob identify hunter2',
      // In the wrong window.
      'identify hunter2',
      'NickServ IDENTIFY hunter2',
      'SET PASSWORD hunter2',
    ]) {
      sent.add('x', '#c', line);
    }
    // In the service's own conversation, whatever it looks like.
    for (final service in ['NickServ', 'authserv', 'Q', 'x', 'L']) {
      sent
        ..add('x', service, 'IDENTIFY hunter2')
        ..add('x', service, 'hunter2');
      expect(sent.of('x', service), isEmpty, reason: service);
    }
    sent
      ..add('x', '#c', '/join #open')
      ..add('x', '#c', '/msg bob hi');
    expect(sent.of('x', '#C'), ['/join #open', '/msg bob hi']);
    // A channel about servers is not a service.
    sent.add('x', '#serverhelp', 'hello');
    expect(sent.of('x', '#serverhelp'), ['hello']);
  });

  testWidgets('on a phone the button for the list shows unread elsewhere', (
    tester,
  ) async {
    final workspace = await open(tester, networks: 2);
    tester.view.physicalSize = const Size(400, 800);
    await tester.pumpAndSettle();
    expect(find.byTooltip('Channels'), findsOneWidget);

    workspace
        .sessionFor('p2')!
        .receiveForTesting(IrcEvent.message(message: _said('ada')));
    await tester.pumpAndSettle();
    expect(find.byTooltip('Channels, unread messages'), findsOneWidget);
  });

  testWidgets('Ctrl+Tab goes round the conversations', (tester) async {
    final session = (await open(tester)).active!;
    final seen = <String>[];
    for (var i = 0; i < 3; i++) {
      await press(tester, LogicalKeyboardKey.tab, control: true);
      seen.add(session.active!.name);
    }
    expect(seen, ['#two', '#three', '#one']);
    await press(tester, LogicalKeyboardKey.tab, control: true, shift: true);
    expect(session.active!.name, '#three');
  });

  testWidgets('Ctrl and a number picks a network, from the box too', (
    tester,
  ) async {
    final workspace = await open(tester, networks: 2);
    await tester.tap(box());
    await press(tester, LogicalKeyboardKey.digit2, control: true);
    expect(workspace.activeProfileId, 'p2');
    // The box that had the keyboard is gone. The keys still work.
    await press(tester, LogicalKeyboardKey.digit1, control: true);
    expect(workspace.activeProfileId, 'p1');
    await press(tester, LogicalKeyboardKey.digit7, control: true);
    expect(workspace.activeProfileId, 'p1');
  });
}
