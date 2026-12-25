// Closing a conversation with a person. There was no way to: a channel can be
// left, and a direct message stayed in the list until the app was restarted.

import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/session.dart';
import 'package:ddirc/src/model/settings.dart';
import 'package:ddirc/src/model/transfer.dart';
import 'package:ddirc/src/rust/api/types.dart';

Future<SessionModel> _session() async {
  SharedPreferences.setMockInitialValues({});
  final settings = await AppSettings.load();
  settings.fileTransfers = true;
  return SessionModel(
    connectionId: BigInt.zero,
    profileId: 'p1',
    config: const ServerConfig(
      host: 'example.test',
      port: 6697,
      nickname: 'me',
      altNicks: [],
      channels: [],
    ),
    settings: settings,
    partialLookup: (_, _, _) async => null,
  )..receiveForTesting(
    const IrcEvent.joined(channel: '#one', nick: 'me', isSelf: true),
  );
}

void _offer(SessionModel s) => s.receiveForTesting(
  IrcEvent.fileOffered(
    id: BigInt.one,
    channel: 'ada',
    from: 'ada',
    offer: DccOffer(
      filename: 'report.pdf',
      host: '203.0.113.5',
      port: 5000,
      size: BigInt.from(2048),
      localNetwork: false,
    ),
  ),
);

List<String> _names(SessionModel s) => [
  for (final c in s.conversations) c.name,
];

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('takes it out of the list and goes to another', () async {
    final s = await _session();
    s.openDirect('ada');
    expect(s.active?.name, 'ada');

    expect(await s.closeDirect('ada'), isNull);
    expect(_names(s), ['#one']);
    expect(s.active?.name, '#one');

    s.openDirect('ada');
    expect(s.active?.name, 'ada', reason: 'closed is not blocked');
  });

  test('is not a way out of a channel', () async {
    final s = await _session();
    await s.closeDirect('#one');
    expect(_names(s), ['#one']);
  });

  test('/part does it too, where a server would only refuse', () async {
    final s = await _session()
      ..receiveForTesting(
        const IrcEvent.status(status: ConnectionStatus.connected()),
      );
    s.openDirect('ada');
    expect(await s.submit('/part'), isNull);
    expect(_names(s), ['#one']);
  });

  test('turns down a file nobody answered', () async {
    final s = await _session();
    s.openDirect('ada');
    _offer(s);
    final file = s.active!.lines.last.transfer!;
    expect(await s.closeDirect('ada'), isNull);
    expect(file.stage, TransferStage.declined);
  });

  test('waits for a file that is moving, which could not be stopped', () async {
    final s = await _session();
    s.openDirect('ada');
    _offer(s);
    s.receiveForTesting(
      IrcEvent.fileTransferStarted(
        id: BigInt.one,
        channel: 'ada',
        filename: 'report.pdf',
        incoming: true,
        total: BigInt.from(2048),
      ),
    );
    expect(await s.closeDirect('ada'), contains('cancel it first'));
    expect(_names(s), contains('ada'));
  });
}
