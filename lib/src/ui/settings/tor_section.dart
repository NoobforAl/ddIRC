import 'dart:async' show unawaited;

import 'package:flutter/material.dart';

import '../../model/proxy.dart';
import '../../model/tor.dart';
import '../../theme.dart';
import 'settings_chrome.dart';

/// The bundled Tor, as shown in App settings.
///
/// One switch, not two. Starting Tor and routing through it are separate
/// operations underneath, but there is no reason to want one without the
/// other: a Tor running that nothing goes through is a few hundred megabytes
/// of directory data and a set of guards, in exchange for nothing.
///
/// It sits above the proxy section because it is the answer most people
/// reaching for that section actually want, and because leaving it below
/// would mean the first thing offered is a form asking for an address they do
/// not have.
class TorSection extends StatefulWidget {
  const TorSection({super.key});

  @override
  State<TorSection> createState() => _TorSectionState();
}

class _TorSectionState extends State<TorSection> {
  bool _busy = false;

  Future<void> _set(TorSettings tor, ProxySettings proxies, bool on) async {
    setState(() => _busy = true);
    // Tor first when turning on, so the port exists before anything is
    // pointed at it; the proxy first when turning off, so nothing is left
    // pointed at a port that has stopped answering. Either order works —
    // `resolveProxy` refuses the gap rather than connecting around it — but
    // there is no reason to open a gap that does not have to exist.
    if (on) {
      await tor.setEnabled(true);
      await proxies.useBuiltIn(true);
    } else {
      await proxies.useBuiltIn(false);
      await tor.setEnabled(false);
    }
    if (mounted) setState(() => _busy = false);
  }

  @override
  Widget build(BuildContext context) {
    final tor = TorScope.of(context);
    final proxies = ProxyScope.of(context);
    final on = proxies.route == ProxyRoute.builtIn;
    final progress = tor.progress;

    return SettingsSection(
      label: 'Tor',
      children: [
        SettingsSwitch(
          label: 'Route everything through the built-in Tor',
          description:
              'Tor is inside the app — there is nothing to install and '
              'nothing else to run. The first start has to fetch a directory '
              'of the network, which takes a while; after that it is quick. '
              'While this is on it is the only way out: every network goes '
              'through it, including any set to Direct or to its own proxy.',
          value: on,
          onChanged: _busy ? (_) {} : (v) => _set(tor, proxies, v),
        ),
        if (on) ...[
          SettingsReadout(
            label: 'Status',
            value: torStatusLine(
              offline: tor.offline,
              running: tor.running,
              progress: progress,
            ),
          ),
          // A bar as well as the words, because this is the one wait in the
          // app long enough that "is it doing anything" is a real question.
          if (tor.running && !progress.ready && !tor.offline)
            _BootstrapBar(value: progress.progress),
          SettingsReadout(
            label: 'Address',
            value: tor.port == null ? 'None yet' : '127.0.0.1:${tor.port}',
          ),
          // Not "every network set to App default", which is what the proxy
          // below applies to. This one takes the lot, and saying so here is
          // cheaper than someone discovering it from a network that stopped
          // connecting directly the way they had set it to.
          const SettingsReadout(
            label: 'Applies to',
            value: 'Every network, with no exceptions',
          ),
          // Said plainly rather than left to be inferred from a connection
          // that never completes. Until Tor is ready there is no proxy to go
          // through, and the app will not go around it.
          if (!progress.ready)
            SettingsNote(
              text: tor.running
                  ? 'Networks will not connect until this finishes. ddIRC '
                        'will not fall back to a direct connection.'
                  : 'Tor is switched on but not running, so nothing will '
                        'connect. It will not fall back to a direct '
                        'connection.',
              isError: !tor.running,
            ),
          if (progress.blocked != null)
            SettingsNote(text: progress.blocked!, isError: true),
          if (tor.failure != null)
            SettingsNote(text: tor.failure!, isError: true),
        ],
        // Offered with Tor off as well. Somebody who needs one needs it before
        // Tor is started for the first time, not after.
        _Bridges(tor: tor),
      ],
    );
  }
}

/// Entering Tor through relays that are not on the public list.
class _Bridges extends StatefulWidget {
  const _Bridges({required this.tor});

  final TorSettings tor;

  @override
  State<_Bridges> createState() => _BridgesState();
}

class _BridgesState extends State<_Bridges> {
  final _lines = TextEditingController();

  /// Switched on here and nothing saved yet, so not in use.
  bool _open = false;
  bool _busy = false;
  String? _error;
  int _attempt = 0;

  @override
  void initState() {
    super.initState();
    _lines.addListener(_edited);
    if (widget.tor.usesBridges) unawaited(_fill());
  }

  @override
  void dispose() {
    _lines.dispose();
    super.dispose();
  }

  /// What was refused, so that what is wrong with it is not said of a line typed
  /// after it.
  String? _refused;

  void _edited() {
    if (_error != null && _lines.text != _refused) {
      setState(() => _error = null);
    }
  }

  Future<void> _fill() async {
    final saved = await widget.tor.savedBridges();
    if (mounted && _lines.text.isEmpty) _lines.text = saved;
  }

  Future<void> _switch(bool on) async {
    setState(() {
      _open = on;
      _error = null;
    });
    if (on) {
      await _fill();
    } else {
      await _run(() async {
        await widget.tor.stopUsingBridges();
        return null;
      });
    }
  }

  Future<void> _use() => _run(() => widget.tor.useBridges(_lines.text));

  Future<void> _run(Future<String?> Function() step) async {
    setState(() => _busy = true);
    final error = await step();
    if (!mounted) return;
    setState(() {
      _busy = false;
      _error = error;
      _refused = _lines.text;
      if (error != null) _attempt++;
    });
  }

  @override
  Widget build(BuildContext context) {
    final using = widget.tor.usesBridges;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        SettingsSwitch(
          label: 'Use bridges',
          description:
              'A bridge is a way into Tor that is not on the public list, for '
              'when Tor is blocked or you would rather not be seen using it. '
              'With this on, Tor is entered through your bridges and nothing '
              'else. ddIRC takes plain bridges only: they do not disguise the '
              'traffic, so a network that looks closely can still recognise '
              'and block it. obfs4 and Snowflake bridges do not work here. '
              'Without a bridge saved, Tor has already used the public list '
              'if it was ever on.',
          value: using || _open,
          onChanged: _busy ? (_) {} : _switch,
        ),
        if (using || _open) ...[
          Padding(
            padding: const EdgeInsets.fromLTRB(18, 0, 18, 8),
            child: SettingsField(
              controller: _lines,
              hint: 'One per line: address:port fingerprint',
              maxLines: 4,
              enabled: !_busy,
              error: _error,
              shakeTick: _attempt,
            ),
          ),
          SettingsNote(
            text: using
                ? 'In use. A change takes effect when you save it, and Tor '
                      'starts again.'
                : 'Not in use yet. Paste the bridges you were given and save '
                      'them.',
          ),
          SettingsActions(
            children: [
              SettingsSecondaryButton(
                label: _busy ? 'Saving…' : 'Save bridges',
                onPressed: _busy ? null : _use,
              ),
            ],
          ),
        ],
      ],
    );
  }
}

/// What the Status row says.
///
/// Once Tor is ready this is just "Ready". The core's summary at that point is
/// the directory's own wording — "directory is usable, fresh until 2026-11-17
/// 08:00:00 UTC, and valid until ..." — which says nothing a person can act
/// on, wraps to four lines on a phone, and carries timestamps in a zone they
/// did not pick. While Tor is still starting the summary is what says which
/// step it is on, so it stays there, beside the percentage.
///
/// A function rather than inline so a test can ask it the question directly:
/// the page it sits on cannot be built in a widget test, because the proxy
/// section beside it asks the core for the Tor port.
@visibleForTesting
String torStatusLine({
  required bool offline,
  required bool running,
  required TorProgress progress,
}) {
  if (offline) return 'Waiting for the network';
  if (!running) return 'Not running';
  if (progress.ready) return 'Ready';
  return '${(progress.progress * 100).round()}% — ${progress.summary}';
}

/// The bootstrap, as a hairline.
///
/// Deliberately thin and in the muted colour rather than the accent: this is
/// a wait being reported, not an achievement.
class _BootstrapBar extends StatelessWidget {
  const _BootstrapBar({required this.value});

  final double value;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Padding(
      padding: const EdgeInsets.fromLTRB(18, 2, 18, 10),
      child: ClipRRect(
        borderRadius: BorderRadius.circular(Tokens.pill),
        child: LinearProgressIndicator(
          value: value.clamp(0.0, 1.0),
          minHeight: 3,
          backgroundColor: t.surfaceHover,
          valueColor: AlwaysStoppedAnimation(t.muted),
        ),
      ),
    );
  }
}
