// What counts as read: a message in the open conversation, but only while that
// conversation is really in front of somebody.
//
// Each network keeps a conversation open, and all but one of them are behind
// another. Those used to be marked read as they arrived, with no badge and no
// notification, so the messages missed were the ones nobody knew about.

import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/chat_state.dart';
import 'package:ddirc/src/model/history.dart';
import 'package:ddirc/src/model/marks.dart';
import 'package:ddirc/src/model/session.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/rust/api/types.dart' as rust;
import 'package:ddirc/src/rust/frb_generated.dart';

class _FakeCore implements RustLibApi {
  @override
  Future<void> crateApiClientPart({
    required BigInt id,
    required String channel,
    String? reason,
  }) async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

const _plain = rust.SpanStyle(
  bold: false,
  italic: false,
  underline: false,
  strikethrough: false,
  monospace: false,
  inverse: false,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  var inView = true;
  late List<String> read;
  late SessionModel s;

  void joined(String channel) => s.receiveForTesting(
    rust.IrcEvent.joined(channel: channel, nick: 'me', isSelf: true),
  );
  void said(String channel) => s.receiveForTesting(
    rust.IrcEvent.message(
      message: rust.ChatMessage(
        target: rust.Target.channel(name: channel),
        sender: 'bob',
        spans: const [rust.TextSpan(text: 'hi', style: _plain)],
        isSelf: false,
        isMention: false,
        isAction: false,
        isNotice: false,
      ),
    ),
  );
  void parted(String channel, {String? reason}) => s.receiveForTesting(
    rust.IrcEvent.parted(
      channel: channel,
      nick: 'me',
      isSelf: true,
      reason: reason,
    ),
  );
  Conversation named(String name) =>
      s.conversations.firstWhere((c) => c.name == name);

  setUpAll(() => RustLib.initMock(api: _FakeCore()));

  setUp(() async {
    MessageHistory.instance.resetForTest();
    ConversationStates.instance.resetForTest();
    Marks.instance.resetForTest();
    SharedPreferences.setMockInitialValues({});
    inView = true;
    read = [];
    s = SessionModel(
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
      onRead: (c) => read.add(c.name),
      inView: () => inView,
    );
    joined('#one');
    joined('#two');
    s.select('#one');
    read.clear();
  });

  tearDown(() => s.dismissNotice());

  test('the open conversation is read only while it is in view', () {
    said('#one');
    expect(named('#one').unread, 0);

    inView = false;
    said('#one');
    expect(named('#one').unread, 1);
    expect(s.isViewing(named('#one')), isFalse, reason: 'so it can notify');

    inView = true;
    s.lookedAt();
    expect(named('#one').unread, 0);
    expect(named('#one').unreadMarker, isNotNull, reason: 'where to start');
    expect(read, ['#one'], reason: 'so its notification is taken back');
  });

  test('the conversation that takes the place of a closed one is read', () {
    // Both open as tabs.
    s.select('#two');
    s.select('#one');
    read.clear();
    said('#two');
    expect(named('#two').unread, 1);
    s.closeTab('#one');
    expect(s.active?.name, '#two');
    expect(read, ['#two']);

    s.select('#one');
    said('#two');
    read.clear();
    parted('#one');
    expect(s.active?.name, '#two');
    expect(named('#two').unread, 0);
    expect(read, ['#two']);
  });

  test('being put out of a channel is said, and leaving one is not', () async {
    parted('#two', reason: 'kicked by op: spam');
    expect(s.notice?.message, contains('#two'));
    expect(s.notice?.message, contains('kicked by op: spam'));
    s.dismissNotice();

    await s.leave('#one');
    parted('#one');
    expect(s.notice, isNull);
  });
}
