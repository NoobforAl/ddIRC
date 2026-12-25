// What the keyboard can fetch back into the message box: nicknames, and what
// was sent before. Kept out of the widget so that both can be checked without
// one.

import 'package:flutter/foundation.dart';

import 'session.dart';

/// What was sent in each conversation, for the Up key.
///
/// In memory only, and gone with the app: a list on disk of everything typed
/// would be message history for people who have turned that off.
class SentLines {
  SentLines._();

  static final instance = SentLines._();

  @visibleForTesting
  void resetForTest() => _lines.clear();

  static const _most = 50;

  final Map<String, List<String>> _lines = {};

  String _key(String profileId, String conversation) =>
      '$profileId ${conversation.toLowerCase()}';

  /// Oldest first.
  List<String> of(String profileId, String conversation) =>
      List.unmodifiable(_lines[_key(profileId, conversation)] ?? const []);

  void add(String profileId, String conversation, String text) {
    if (_mayHoldPassword(conversation, text)) return;
    final lines = _lines.putIfAbsent(_key(profileId, conversation), () => [])
      ..remove(text)
      ..add(text);
    if (lines.length > _most) lines.removeAt(0);
  }

  /// Whether [text] may have a password in it, which is not something for one
  /// press of a key to put on screen.
  ///
  /// Everything said to a service that takes them, in its own conversation or by
  /// `/msg`; a channel joined with one; and what reads like logging in wherever
  /// it was said, since the wrong window is where that goes wrong. Too much is
  /// left out rather than too little: the cost is typing a line again.
  static bool _mayHoldPassword(String conversation, String text) {
    final words = text.trim().split(RegExp(r'\s+'));
    var to = conversation;
    var said = words;
    switch (words.first.toLowerCase()) {
      case '/join':
        return words.length > 2;
      case '/msg' when words.length > 1:
        to = words[1];
        said = words.sublist(2);
    }
    if (_service.hasMatch(to)) return true;
    final start = said.take(3).join(' ').toLowerCase();
    return _loggingIn.hasMatch(start);
  }

  /// NickServ and its relatives, AuthServ, and the one-letter ones of QuakeNet
  /// and Undernet, also written `Q@CServe.quakenet.org`.
  static final _service = RegExp(
    r'^([^#&+!@]*(serv|auth)[^@]*|[qlxw])(@.*)?$',
    caseSensitive: false,
  );

  static final _loggingIn = RegExp(
    r'^(\S*serv )?(identify|id|register|login|auth|ghost|recover|regain'
    r'|release|setpass|set password|set pass|newpass|pass)\b',
  );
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
