// The parts of a conversation screen that are short of room: the strip of tabs
// and the list of commands, with text at twice its size and on a phone turned
// on its side. And the tab's close button, which on a touch screen was there to
// be hit without being there to be seen.

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/chat_state.dart';
import 'package:ddirc/src/model/history.dart';
import 'package:ddirc/src/model/marks.dart';
import 'package:ddirc/src/model/people.dart';
import 'package:ddirc/src/model/profile.dart';
import 'package:ddirc/src/model/session.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/rust/api/types.dart' as rust;
import 'package:ddirc/src/theme.dart';
import 'package:ddirc/src/ui/chat/conversation_tabs.dart';
import 'package:ddirc/src/ui/people/person_sheet.dart';
import 'package:ddirc/src/ui/shell/session_screen.dart';

Future<SessionModel> _session({bool xmpp = false}) async {
  SharedPreferences.setMockInitialValues({});
  final s = SessionModel(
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
  s.receiveForTesting(
    const rust.IrcEvent.status(status: rust.ConnectionStatus.connected()),
  );
  for (final channel in ['#one', '#two']) {
    s.receiveForTesting(
      rust.IrcEvent.joined(channel: channel, nick: 'me', isSelf: true),
    );
    s.select(channel);
  }
  return s;
}

Widget _app(SessionModel s, Widget home, {ProfileStore? store}) {
  final app = MaterialApp(theme: Tokens.themeFor(Tokens.dark), home: home);
  return SettingsScope(
    settings: s.settings,
    child: store == null ? app : ProfileScope(store: store, child: app),
  );
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  setUp(() {
    MessageHistory.instance.resetForTest();
    ConversationStates.instance.resetForTest();
    Marks.instance.resetForTest();
    People.instance.resetForTest();
  });

  testWidgets('a hidden close button cannot be pressed', (tester) async {
    final s = await _session();
    final closed = <String>[];
    final chosen = <String>[];
    await tester.pumpWidget(
      _app(
        s,
        Scaffold(
          body: ConversationTabs(
            session: s,
            onSelect: chosen.add,
            onClose: closed.add,
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();
    final buttons = find.byIcon(Icons.close);
    expect(buttons, findsNWidgets(2));

    // #two is open and shows its button; #one's is there and invisible.
    await tester.tapAt(tester.getCenter(buttons.first));
    expect(closed, isEmpty);
    expect(chosen, ['#one'], reason: 'it is a tap on the tab');
    await tester.tapAt(tester.getCenter(buttons.last));
    expect(closed, ['#two']);
    await tester.pumpAndSettle();
  });

  testWidgets('tabs and commands fit a phone on its side at twice the size', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(760, 360);
    tester.view.devicePixelRatio = 1;
    tester.platformDispatcher.textScaleFactorTestValue = 2;
    addTearDown(tester.view.reset);
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);

    final s = await _session();
    await tester.pumpWidget(
      _app(s, SessionScreen(session: s), store: await ProfileStore.load()),
    );
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);

    final tab = find.descendant(
      of: find.byType(ConversationTabs),
      matching: find.text('#one'),
    );
    expect(
      tester.getSize(find.byType(ConversationTabs)).height,
      greaterThanOrEqualTo(tester.getSize(tab).height),
    );

    await tester.enterText(find.byType(TextField).last, '/');
    await tester.pumpAndSettle();
    expect(tester.takeException(), isNull);
    expect(find.text('/join'), findsOneWidget);
    await tester.pump(const Duration(seconds: 1));
  });

  testWidgets('an XMPP contact is not asked about', (tester) async {
    final s = await _session(xmpp: true);
    await tester.pumpWidget(
      _app(
        s,
        Scaffold(
          body: PersonSheet(session: s, nick: 'bob@example.org'),
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(find.text('On the server'.toUpperCase()), findsNothing);
    expect(find.text('On the server'), findsNothing);
    expect(find.text('Asking the server…'), findsNothing);
  });
}
