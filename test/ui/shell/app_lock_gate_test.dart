// Tests for the lock gate itself, not the preference behind it (see
// app_lock_test.dart). `Biometrics` is injected as a fake throughout, so none
// of this touches a platform channel — local_auth 3.x is Pigeon-based and is
// not something a raw MethodChannel mock can stand in for the way
// flutter_secure_storage's can.
//
// Motion is switched off throughout, the same as boot_screen_test.dart and
// for the same reason: it makes frames deterministic and keeps the busy
// spinner's own animation from stopping `pumpAndSettle`.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

import 'package:ddirc/src/model/app_lock.dart';
import 'package:ddirc/src/model/biometrics.dart';
import 'package:ddirc/src/theme.dart';
import 'package:ddirc/src/ui/shell/app_lock_gate.dart';

const _child = 'the workspace';
const _locked = 'ddIRC is locked';

Future<AppLockSettings> _settings({required bool enabled}) {
  SharedPreferences.setMockInitialValues({'app_lock.enabled': enabled});
  return AppLockSettings.load();
}

Future<void> _pump(
  WidgetTester tester,
  AppLockSettings settings,
  Biometrics biometrics,
) async {
  await tester.pumpWidget(
    AppLockScope(
      settings: settings,
      child: MaterialApp(
        theme: Tokens.themeFor(Tokens.dark),
        home: Builder(
          builder: (context) => MediaQuery(
            data: MediaQuery.of(context).copyWith(disableAnimations: true),
            child: AppLockGate(
              biometrics: biometrics,
              child: const Text(_child),
            ),
          ),
        ),
      ),
    ),
  );
}

void main() {
  group('over the whole app', () {
    Future<GlobalKey<NavigatorState>> pumpApp(
      WidgetTester tester,
      AppLockSettings settings, {
      ValueNotifier<bool>? active,
    }) async {
      final navigator = GlobalKey<NavigatorState>();
      await tester.pumpWidget(
        AppLockScope(
          settings: settings,
          child: MaterialApp(
            navigatorKey: navigator,
            theme: Tokens.themeFor(Tokens.dark),
            builder: (context, child) => AppLockGate(
              active: active,
              biometrics: Biometrics.fake((_) async => false),
              child: child!,
            ),
            home: const Scaffold(body: Text(_child)),
          ),
        ),
      );
      return navigator;
    }

    testWidgets('a dialog left open is covered, and takes no typing', (
      tester,
    ) async {
      final active = ValueNotifier(false);
      final settings = await _settings(enabled: true);
      final navigator = await pumpApp(tester, settings, active: active);
      final typed = TextEditingController();
      var presses = 0;
      unawaited(
        showDialog<void>(
          context: navigator.currentContext!,
          builder: (_) => AlertDialog(
            content: TextField(controller: typed, autofocus: true),
            actions: [
              TextButton(onPressed: () => presses++, child: const Text('OK')),
            ],
          ),
        ),
      );
      await tester.pumpAndSettle();
      final ok = tester.getCenter(find.text('OK'));
      expect(FocusManager.instance.primaryFocus?.context, isNotNull);

      active.value = true;
      await tester.pumpAndSettle();
      expect(find.text(_locked), findsOneWidget);
      await tester.tapAt(ok);
      expect(presses, 0, reason: 'the lock is in front of the dialog');
      expect(
        find.descendant(
          of: find.byType(TextField),
          matching: find.byWidgetPredicate(
            (w) => w is EditableText && w.focusNode.hasFocus,
          ),
        ),
        findsNothing,
      );
      expect(find.semantics.byLabel('OK'), findsNothing);
    });

    testWidgets('nothing is locked before the app has started', (tester) async {
      final active = ValueNotifier(false);
      final settings = await _settings(enabled: true);
      await pumpApp(tester, settings, active: active);
      await tester.pumpAndSettle();
      expect(find.text(_locked), findsNothing);
      expect(settings.locked.value, isFalse);
      active.value = true;
      await tester.pump();
      expect(find.text(_locked), findsOneWidget);
      expect(settings.locked.value, isTrue);
    });
  });

  testWidgets('disabled: the child renders immediately, no lock ever shown', (
    tester,
  ) async {
    final settings = await _settings(enabled: false);
    await _pump(tester, settings, Biometrics.fake((_) async => true));
    await tester.pump();

    expect(find.text(_child), findsOneWidget);
    expect(find.text(_locked), findsNothing);
  });

  testWidgets('enabled: locks on first build, then a successful check '
      'reveals the child', (tester) async {
    final settings = await _settings(enabled: true);
    await _pump(tester, settings, Biometrics.fake((_) async => true));

    // The very first frame is already locked — the same "never a blank
    // moment" guarantee BootScreen makes for its own splash. The child stays
    // mounted underneath throughout: this is a UI overlay, not a swap, so
    // whatever it is doing keeps running behind the lock screen.
    expect(find.text(_locked), findsOneWidget);

    await tester.pumpAndSettle();
    expect(find.text(_locked), findsNothing);
    expect(find.text(_child), findsOneWidget);
  });

  testWidgets('a failed check leaves the lock up, and retry tries again', (
    tester,
  ) async {
    var attempts = 0;
    final settings = await _settings(enabled: true);
    await _pump(
      tester,
      settings,
      Biometrics.fake((_) async {
        attempts++;
        return false;
      }),
    );
    await tester.pumpAndSettle();

    expect(find.text(_locked), findsOneWidget);
    expect(attempts, 1);

    await tester.tap(find.text('Unlock'));
    await tester.pumpAndSettle();

    expect(attempts, 2);
    expect(find.text(_locked), findsOneWidget);
  });

  testWidgets(
    'returning from the background locks again, even though the child '
    'was already on screen',
    (tester) async {
      // The cold-launch check resolves on its own; the one triggered by
      // resuming is held open with a Completer, the same technique
      // boot_screen_test.dart uses to inspect a moment mid-flight — pumping
      // once flushes an already-scheduled future before the frame draws, so
      // without this the intermediate locked frame is never observable.
      var calls = 0;
      final resumeCheck = Completer<bool>();
      final settings = await _settings(enabled: true);
      await _pump(
        tester,
        settings,
        Biometrics.fake((_) async {
          calls++;
          return calls == 1 ? true : resumeCheck.future;
        }),
      );
      await tester.pumpAndSettle();
      expect(find.text(_child), findsOneWidget);

      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await tester.pump();

      expect(find.text(_locked), findsOneWidget);

      resumeCheck.complete(true);
      await tester.pumpAndSettle();
      expect(find.text(_locked), findsNothing);
      expect(find.text(_child), findsOneWidget);
    },
  );

  testWidgets(
    'a lifecycle blip caused by the prompt itself does not start a second '
    'check',
    (tester) async {
      var authCalls = 0;
      final settings = await _settings(enabled: true);
      await _pump(
        tester,
        settings,
        Biometrics.fake((_) async {
          authCalls++;
          // Simulates the OS's own biometric prompt nudging the app's
          // lifecycle mid-authentication — exactly what BiometricActivity
          // exists to absorb. Found on real Samsung hardware: showing the
          // prompt there pauses and resumes the hosting activity for real.
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.inactive,
          );
          tester.binding.handleAppLifecycleStateChanged(
            AppLifecycleState.resumed,
          );
          return true;
        }),
      );
      await tester.pumpAndSettle();

      expect(authCalls, 1);
      expect(find.text(_child), findsOneWidget);
      expect(find.text(_locked), findsNothing);
    },
  );

  testWidgets(
    'a lifecycle blip from a biometric check made elsewhere in the app '
    'does not lock this gate',
    (tester) async {
      // Reproduces the actual bug found on a real Samsung phone: turning
      // the switch on in AppLockSection makes its own, unrelated
      // confirmation check, which on that hardware blipped the app's
      // lifecycle exactly the way this gate's own checks do. This gate has
      // no local flag for a check it did not make itself — only
      // BiometricActivity, shared across every caller, can tell the two
      // apart.
      final settings = await _settings(enabled: true);
      await _pump(tester, settings, Biometrics.fake((_) async => true));
      await tester.pumpAndSettle();
      expect(find.text(_child), findsOneWidget);

      final elsewhere = Biometrics.fake((_) async {
        tester.binding.handleAppLifecycleStateChanged(
          AppLifecycleState.inactive,
        );
        tester.binding.handleAppLifecycleStateChanged(
          AppLifecycleState.resumed,
        );
        return true;
      });
      await elsewhere.authenticate('Confirm to turn on app lock');
      await tester.pumpAndSettle();

      expect(find.text(_locked), findsNothing);
      expect(find.text(_child), findsOneWidget);
    },
  );

  _styling();
}

/// The lock screen's text is styled by a [Material], not by each [Text]
/// defending itself.
///
/// This screen is a sibling of the workspace inside a [Stack], so nothing
/// above it provides a [DefaultTextStyle] unless it brings its own. Without
/// one, MaterialApp substitutes a debug fallback — 48px red monospace with a
/// double yellow underline — and the text on the lock screen quietly looks
/// like a crash. It was patched once by writing `TextDecoration.none` on the
/// two Text widgets that existed at the time, which fixed those two and left
/// the next one to rediscover the problem.
///
/// So the assertion is about the cause. Checking the rendered style would
/// pass just as well against the old per-Text patch; checking for the
/// Material is what fails if someone removes it.
void _styling() {
  testWidgets('the lock screen carries its own Material, so its text is not '
      'painted in the debug fallback style', (tester) async {
    final settings = await _settings(enabled: true);
    await _pump(tester, settings, Biometrics.fake((_) async => false));
    await tester.pumpAndSettle();

    expect(find.text(_locked), findsOneWidget);

    // Not merely "a Material exists somewhere" — one above this text.
    expect(
      find.ancestor(of: find.text(_locked), matching: find.byType(Material)),
      findsWidgets,
    );

    // And the fallback is genuinely gone rather than overridden field by
    // field: nothing on this screen asks for an underline of any colour.
    final style = DefaultTextStyle.of(tester.element(find.text(_locked))).style;
    expect(style.decoration ?? TextDecoration.none, TextDecoration.none);
    expect(style.fontSize, isNot(48.0));
  });

  testWidgets('and it still swallows taps meant for the workspace behind it', (
    tester,
  ) async {
    // The Material added for the text above is deliberately transparent, and
    // a transparent Material does not absorb hit tests. The ColoredBox around
    // it does, and that is the half that matters: a lock screen that let a
    // tap through would be a picture of a lock.
    final settings = await _settings(enabled: true);
    await _pump(tester, settings, Biometrics.fake((_) async => false));
    await tester.pumpAndSettle();

    // The child is still mounted underneath — this is an overlay, not a swap
    // — so it has a render object, and the question is simply whether a tap
    // aimed at the lock screen reaches it.
    final child = tester.renderObject(find.text(_child));
    final hits = tester.hitTestOnBinding(tester.getCenter(find.text(_locked)));

    expect(hits.path.map((entry) => entry.target), isNot(contains(child)));
  });
}
