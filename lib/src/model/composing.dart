// What the keyboard can fetch back into the message box: nicknames, and what
// was sent before. Kept out of the widget so that both can be checked without
// one.

import 'session.dart';

/// What was sent in each conversation, for the Up key.
///
/// In memory only, and gone with the app: a list on disk of everything typed
/// would be message history for people who have turned that off.
class SentLines {
  SentLines._();

  static final instance = SentLines._();

  static const _most = 50;

  final Map<String, List<String>> _lines = {};

  String _key(String profileId, String conversation) =>
      '$profileId ${conversation.toLowerCase()}';

  /// Oldest first.
  List<String> of(String profileId, String conversation) =>
      List.unmodifiable(_lines[_key(profileId, conversation)] ?? const []);

  void add(String profileId, String conversation, String text) {
    if (_holdsPassword(text)) return;
    final lines = _lines.putIfAbsent(_key(profileId, conversation), () => [])
      ..remove(text)
      ..add(text);
    if (lines.length > _most) lines.removeAt(0);
  }

  /// `/join #team secret`, and whatever is said to the services that take
  /// passwords. Not something for one press of a key to put on screen.
  static bool _holdsPassword(String text) => RegExp(
    r'^\s*/(join\s+\S+\s+\S|msg\s+\S*(serv|auth)\S*\s|msg\s+[ql]\s)',
    caseSensitive: false,
  ).hasMatch(text);
}

/// The people in [conversation] whose nick starts with [prefix]: whoever spoke
/// last first, since that is who is being answered, then the rest by name.
List<String> nicksStartingWith(Conversation conversation, String prefix) {
  final wanted = prefix.toLowerCase();
  final here = {
    for (final member in conversation.members)
      if (member.nick.toLowerCase().startsWith(wanted))
        member.nick.toLowerCase(): member.nick,
  };
  final found = <String>[];
  for (final line in conversation.lines.reversed) {
    if (here.isEmpty) break;
    final message = line.message;
    if (message == null || message.isSelf) continue;
    final nick = here.remove(message.sender.toLowerCase());
    if (nick != null) found.add(nick);
  }
  final rest = here.keys.toList()..sort();
  return [...found, for (final key in rest) here[key]!];
}
