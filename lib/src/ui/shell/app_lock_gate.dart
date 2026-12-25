import 'dart:async';

import 'package:flutter/foundation.dart' show ValueListenable;
import 'package:flutter/material.dart';

import '../../model/app_lock.dart';
import '../../model/biometrics.dart';
import '../../theme.dart';
import '../design/app_mark.dart';
import '../design/motion.dart';

/// Sits over everything the app shows, dialogs included. Locks when the app has
/// started — a cold launch — and again every time it returns from the
/// background, for as long as [AppLockSettings.enabled] says to.
///
/// A UI gate only: connections already open keep running behind it. This
/// protects a device someone else has picked up, not data at rest — the
/// platform keychain already does that regardless of this switch.
///
/// Deliberately does not use [lib/src/ui/platform/presence.dart]'s `AppPresence`: that
/// class also treats a desktop window losing focus as "backgrounded", which
/// would re-lock on a plain alt-tab. This only cares about the raw lifecycle
/// transition — actually leaving and returning to the app.
class AppLockGate extends StatefulWidget {
  const AppLockGate({
    super.key,
    required this.child,
    this.active,
    this.biometrics,
  });

  final Widget child;

  /// Whether there is anything to lock yet; from the start if not given. While
  /// false nothing is covered, so a start that failed can be tried again.
  final ValueListenable<bool>? active;

  /// For tests: bypasses `local_auth` entirely.
  @visibleForTesting
  final Biometrics? biometrics;

  @override
  State<AppLockGate> createState() => _AppLockGateState();
}

class _AppLockGateState extends State<AppLockGate> with WidgetsBindingObserver {
  late final Biometrics _bio = widget.biometrics ?? Biometrics();

  AppLockSettings? _lock;
  bool _locked = false;
  bool _authenticating = false;
  bool _primed = false;

  bool get _active => widget.active?.value ?? true;
  AppLifecycleState _lifecycle = AppLifecycleState.resumed;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    widget.active?.addListener(_prime);
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    // Cached rather than looked up again in the lifecycle callback below,
    // which runs outside the build phase this scope lookup expects.
    _lock = AppLockScope.of(context);
    _prime();
  }

  /// The first lock, once.
  void _prime() {
    if (_primed || !_active) return;
    _primed = true;
    _lockIfEnabled();
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    final wasResumed = _lifecycle == AppLifecycleState.resumed;
    _lifecycle = state;
    // Ask first, unconditionally: a check made elsewhere in the app (the
    // confirmation `AppLockSection` shows when the switch is first turned
    // on, say) can blip the lifecycle exactly the way this widget's own
    // checks can, and BiometricActivity is what recognises either as an
    // echo rather than a real return. See its own doc comment for why this
    // cannot be a private flag on this State.
    final isEcho = BiometricActivity.noteLifecycleChange(wasResumed, state);
    if (BiometricActivity.checking || isEcho) return;
    if (state == AppLifecycleState.resumed && !wasResumed) _lockIfEnabled();
    // Locked from the moment it is out of sight, and not only from the return.
    // Until the return, the agent server would go on answering questions about a
    // phone left in a pocket. Asking for a fingerprint waits for the return, since
    // no one is there to give one.
    if (state == AppLifecycleState.hidden ||
        state == AppLifecycleState.paused) {
      _coverIfEnabled();
    }
  }

  void _coverIfEnabled() {
    if (!_active || _lock?.enabled != true || _locked) return;
    setState(() => _locked = true);
    _lock?.locked.value = true;
  }

  void _lockIfEnabled() {
    if (!_active || _lock?.enabled != true) return;
    setState(() => _locked = true);
    _lock?.locked.value = true;
    unawaited(_unlock());
  }

  Future<void> _unlock() async {
    if (_authenticating) return;
    setState(() => _authenticating = true);
    final ok = await _bio.authenticate('Unlock ddIRC');
    if (!mounted) return;
    setState(() {
      _authenticating = false;
      if (ok) _locked = false;
    });
    if (ok) _lock?.locked.value = false;
  }

  @override
  void dispose() {
    widget.active?.removeListener(_prime);
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Stack(
      children: [
        // Covered is not enough: a keyboard goes on typing into a field it had
        // focus in, and a screen reader reads out what it cannot see is hidden.
        ExcludeFocus(
          excluding: _locked,
          child: ExcludeSemantics(excluding: _locked, child: widget.child),
        ),
        // Keyed rather than swapped for null on every busy-state change, so
        // the fade-and-scale in `Appear` plays once on the way in and once on
        // the way out — not every time a check starts or finishes.
        Appear(
          child: _locked
              ? _LockScreen(
                  key: const ValueKey('lock'),
                  busy: _authenticating,
                  onRetry: _unlock,
                )
              : null,
        ),
      ],
    );
  }
}

/// The app is locked. Filled in behind whatever was already on screen, so the
/// window never goes blank while a fingerprint reader is being asked.
class _LockScreen extends StatelessWidget {
  const _LockScreen({super.key, required this.busy, required this.onRetry});

  final bool busy;
  final VoidCallback onRetry;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;

    // Two layers, and each is doing one job the other cannot.
    //
    // [ColoredBox] paints the background and, because its hit-test behaviour
    // is opaque, swallows every tap that would otherwise reach the workspace
    // still mounted behind this. That second part is the whole point of a
    // lock screen and is not negotiable.
    //
    // [Material] is here for the text. This screen is a sibling of the
    // workspace inside a [Stack], not a child of it, so the workspace's own
    // Material is in the other branch and nothing above this provides a
    // [DefaultTextStyle]. Without one, MaterialApp falls back to a debug
    // style — 48px red monospace with a double yellow underline, labelled
    // in the framework as "consider putting your text in a Material" — and
    // every [Text] here has to override it field by field to look right. Two
    // of them used to carry a `decoration: TextDecoration.none` for exactly
    // that reason: a symptom patched twice, where the cause was one missing
    // widget, and a patch the next piece of text added to this screen would
    // have had to remember for itself.
    //
    // [MaterialType.transparency] because the background is already painted
    // and a second opaque layer would only paint it again — and because a
    // transparent Material deliberately does not absorb hit tests, leaving
    // that job with the ColoredBox that already does it correctly.
    return ColoredBox(
      color: t.bg,
      child: Material(
        type: MaterialType.transparency,
        child: Center(
          child: Padding(
            padding: const EdgeInsets.all(28),
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                _BadgedMark(color: t.muted),
                const SizedBox(height: 22),
                Text(
                  'ddIRC is locked',
                  style: TextStyle(
                    color: t.text,
                    fontSize: 16,
                    fontWeight: FontWeight.w600,
                    letterSpacing: -0.2,
                  ),
                ),
                const SizedBox(height: 8),
                Text(
                  'Unlock with your fingerprint, face or device passcode to '
                  'get back in.',
                  textAlign: TextAlign.center,
                  style: TextStyle(color: t.faint, fontSize: 12, height: 1.4),
                ),
                const SizedBox(height: 26),
                _UnlockButton(busy: busy, onPressed: busy ? null : onRetry),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

/// [AppMark] with a small lock badge over its corner, the same way the
/// network rail badges a mark with a status pip — a second small shape
/// anchored to the first, not a second icon competing with it.
class _BadgedMark extends StatelessWidget {
  const _BadgedMark({required this.color});

  final Color color;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Stack(
      clipBehavior: Clip.none,
      children: [
        const AppMark(size: 56),
        Positioned(
          bottom: -3,
          right: -3,
          child: Container(
            padding: const EdgeInsets.all(3),
            decoration: BoxDecoration(color: t.bg, shape: BoxShape.circle),
            child: Container(
              padding: const EdgeInsets.all(4),
              decoration: BoxDecoration(
                color: t.surface,
                shape: BoxShape.circle,
                border: Border.all(color: t.rule, width: Tokens.hairline),
              ),
              child: Icon(Icons.lock_rounded, size: 12, color: color),
            ),
          ),
        ),
      ],
    );
  }
}

/// The one action on this screen, so it carries the weight a filled button
/// does elsewhere — [SettingsPrimaryButton]'s style, plus the icon that
/// button never needed.
class _UnlockButton extends StatelessWidget {
  const _UnlockButton({required this.busy, required this.onPressed});

  final bool busy;
  final VoidCallback? onPressed;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return FilledButton.icon(
      onPressed: onPressed,
      icon: busy
          ? Spinner(color: t.onAccent, size: 14)
          : const Icon(Icons.fingerprint, size: 18),
      label: Text(busy ? 'Waiting…' : 'Unlock'),
      style: FilledButton.styleFrom(
        backgroundColor: t.accent,
        foregroundColor: t.onAccent,
        disabledBackgroundColor: t.surfaceHover,
        disabledForegroundColor: t.faint,
        elevation: 0,
        padding: const EdgeInsets.symmetric(horizontal: 22, vertical: 13),
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(Tokens.radiusM),
        ),
        textStyle: const TextStyle(fontSize: 13.5, fontWeight: FontWeight.w600),
      ),
    );
  }
}
