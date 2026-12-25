import 'package:file_selector/file_selector.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../model/ircconfig.dart';
import '../../model/profile.dart';
import '../../model/proxy.dart';
import '../../model/session.dart';
import '../../model/tor.dart';
import '../../model/workspace.dart';
import '../../theme.dart';
import '../../version.dart';
import '../network/add_network_menu.dart';
import '../design/app_mark.dart';
import '../design/layout.dart';
import '../design/motion.dart';
import '../network/network_menu.dart';
import '../network/network_rail.dart';
import 'session_screen.dart';
import '../settings/app_settings_dialog.dart';
import '../settings/import_config_dialog.dart';
import '../settings/network_picker_dialog.dart';
import '../settings/qr_scan_dialog.dart';
import '../settings/settings_chrome.dart';
import '../settings/profile_editor_dialog.dart';
import '../design/touchable.dart';

/// The whole app: networks on the left, then the selected network's session.
///
/// One screen rather than a connect screen that pushes a session screen. With
/// several connections live at once there is no "the" session to push, and
/// popping back would have meant tearing one down.
class WorkspaceScreen extends StatefulWidget {
  const WorkspaceScreen({super.key});

  @override
  State<WorkspaceScreen> createState() => _WorkspaceScreenState();
}

class _WorkspaceScreenState extends State<WorkspaceScreen> {
  /// Where the keyboard is when it is nowhere in particular, so that switching
  /// works before anything has been clicked.
  final _keys = FocusNode(debugLabel: 'workspace', skipTraversal: true);

  @override
  void dispose() {
    _keys.dispose();
    super.dispose();
  }

  Map<ShortcutActivator, VoidCallback> _shortcuts(Workspace workspace) {
    void network(int index) {
      final profiles = workspace.profiles.profiles;
      if (index >= profiles.length) return;
      // Only to one that is up. Connecting is a decision, and a slip of a key is
      // not one.
      if (!workspace.isConnected(profiles[index].id)) return;
      if (workspace.activeProfileId == profiles[index].id) return;
      workspace.select(profiles[index].id);
      // The box that had the keyboard has gone with the network it was for.
      _keys.requestFocus();
    }

    return {
      const SingleActivator(LogicalKeyboardKey.tab, control: true): () =>
          workspace.active?.selectNext(),
      const SingleActivator(
        LogicalKeyboardKey.tab,
        control: true,
        shift: true,
      ): () =>
          workspace.active?.selectNext(backwards: true),
      for (final (index, key) in const [
        LogicalKeyboardKey.digit1,
        LogicalKeyboardKey.digit2,
        LogicalKeyboardKey.digit3,
        LogicalKeyboardKey.digit4,
        LogicalKeyboardKey.digit5,
        LogicalKeyboardKey.digit6,
        LogicalKeyboardKey.digit7,
        LogicalKeyboardKey.digit8,
        LogicalKeyboardKey.digit9,
      ].indexed) ...{
        SingleActivator(key, control: true): () => network(index),
        SingleActivator(key, meta: true): () => network(index),
      },
    };
  }

  @override
  Widget build(BuildContext context) {
    final workspace = WorkspaceScope.of(context);
    // Depend on the store as well, so adding or renaming a profile repaints
    // the rail even while no connection state has changed.
    ProfileScope.of(context);

    final session = workspace.active;

    return CallbackShortcuts(
      bindings: _shortcuts(workspace),
      child: Focus(
        focusNode: _keys,
        autofocus: true,
        child: _screen(context, workspace, session),
      ),
    );
  }

  Widget _screen(
    BuildContext context,
    Workspace workspace,
    SessionModel? session,
  ) {
    return Scaffold(
      body: SafeArea(
        // The one measurement in the app. Taken here, inside the safe area and
        // below the window frame, so it is the room the app actually has —
        // everything below reads the answer rather than measuring again and
        // reaching a slightly different one.
        child: LayoutBuilder(
          builder: (context, constraints) {
            final layout = Layout.forWidth(constraints.maxWidth);
            final rail = NetworkRail(
              workspace: workspace,
              onSelect: (profile) => _select(context, workspace, profile),
              onAddChoice: (c) => _addChoice(context, workspace, c),
              onBrowse: () => _browse(context, workspace),
              onMenu: (profile, at) => _menu(context, workspace, profile, at),
              onAppSettings: () => AppSettingsDialog.show(context),
            );

            return LayoutScope(
              layout: layout,
              child: Row(
                children: [
                  if (layout.channelsPinned) rail,
                  Expanded(
                    child: session == null
                        ? _Empty(
                            workspace: workspace,
                            layout: layout,
                            onAddChoice: (c) =>
                                _addChoice(context, workspace, c),
                            onBrowse: () => _browse(context, workspace),
                            onConnect: (p) => _select(context, workspace, p),
                            onMenu: (p, at) => _menu(context, workspace, p, at),
                            onAppSettings: () =>
                                AppSettingsDialog.show(context),
                          )
                        : SessionScreen(
                            // Rebuild the session subtree when the network
                            // changes, so scroll position and composer focus
                            // belong to one conversation rather than leaking
                            // across networks.
                            key: ValueKey(session.profileId),
                            session: session,
                            // Narrow: the rail has nowhere to stand, so it
                            // travels into the drawer with the channel list.
                            rail: layout.channelsPinned ? null : rail,
                          ),
                  ),
                ],
              ),
            );
          },
        ),
      ),
    );
  }

  /// Tapping a network selects it, or connects it if it is not up yet.
  static Future<void> _select(
    BuildContext context,
    Workspace workspace,
    Profile profile,
  ) async {
    if (workspace.isConnected(profile.id)) {
      workspace.select(profile.id);
      return;
    }
    await workspace.connect(profile);
  }

  /// Right-click or long-press on a network: change it, or be done with it.
  ///
  /// Both surfaces that list networks route through here, so the two ways of
  /// asking cannot answer differently.
  static Future<void> _menu(
    BuildContext context,
    Workspace workspace,
    Profile profile,
    Offset at,
  ) async {
    final action = await showNetworkMenu(context, profile, at);
    if (action == null || !context.mounted) return;

    switch (action) {
      case NetworkMenuAction.edit:
        await _edit(context, workspace, profile);
      case NetworkMenuAction.delete:
        if (!await ForgetNetworkDialog.show(context, profile)) return;
        if (!context.mounted) return;
        await forgetNetwork(context, profile);
    }
  }

  /// Pick one of the networks ddIRC ships knowing about, then edit it.
  ///
  /// The picker hands over an address and a channel list; the editor is still
  /// what creates the profile, so the nickname is asked for and the proxy is
  /// reviewed exactly as they are for a network typed in by hand. Nothing is
  /// saved or dialled by browsing.
  static Future<void> _browse(BuildContext context, Workspace workspace) async {
    final pick = await NetworkPickerDialog.show(context);
    if (pick == null || !context.mounted) return;
    await _edit(context, workspace, null, preset: pick);
  }

  /// What [showAddNetworkMenu] was asked for, dispatched to the flow it
  /// names.
  static Future<void> _addChoice(
    BuildContext context,
    Workspace workspace,
    AddNetworkChoice choice,
  ) => switch (choice) {
    AddNetworkChoice.byHand => _edit(context, workspace, null),
    AddNetworkChoice.scan => _scan(context),
    AddNetworkChoice.import => _import(context),
  };

  /// Read a `.irc` file and offer what it names for import.
  ///
  /// Parsing happens here rather than inside [ImportConfigDialog], so a file
  /// that turns out not to be a ddIRC config says so before a dialog opens
  /// with nothing in it to show.
  static Future<void> _import(BuildContext context) async {
    final file = await openFile(
      acceptedTypeGroups: const [
        XTypeGroup(label: 'ddIRC network config', extensions: ['irc']),
      ],
    );
    if (file == null || !context.mounted) return;

    final List<ImportedNetwork> networks;
    try {
      // Asked first, so that picking the wrong file does not read all of it.
      if (await file.length() > maxIrcConfigBytes) {
        throw const FormatException(
          'This file is too large to be a network config.',
        );
      }
      networks = parseIrcConfig(await file.readAsString());
    } catch (e) {
      if (context.mounted) await _importFailed(context, e);
      return;
    }

    if (context.mounted) await ImportConfigDialog.show(context, networks);
  }

  /// Scan a QR code and offer what it decodes to for import.
  ///
  /// Shares every line after the scan with [_import]: a QR code and a file
  /// are the same format the moment there is text to parse, so there is one
  /// parser and one review dialog for both.
  static Future<void> _scan(BuildContext context) async {
    final text = await QrScanDialog.show(context);
    if (text == null || !context.mounted) return;

    final List<ImportedNetwork> networks;
    try {
      networks = parseIrcConfig(text);
    } catch (e) {
      if (context.mounted) await _importFailed(context, e);
      return;
    }

    if (context.mounted) await ImportConfigDialog.show(context, networks);
  }

  static Future<void> _importFailed(BuildContext context, Object error) {
    return showSoftDialog<void>(
      context: context,
      builder: (_) => SettingsDialog(
        title: 'Could not import',
        children: [
          SettingsNote(text: '$error', isError: true),
          SettingsActions(
            children: [
              SettingsPrimaryButton(
                label: 'OK',
                onPressed: () => Navigator.of(context).pop(),
              ),
            ],
          ),
          const SizedBox(height: 8),
        ],
      ),
    );
  }

  static Future<void> _edit(
    BuildContext context,
    Workspace workspace,
    Profile? profile, {
    NetworkPick? preset,
  }) async {
    final result = await ProfileEditorDialog.show(
      context,
      profile: profile,
      preset: preset,
    );
    if (result != ProfileEditorResult.savedAndConnect) return;

    // The editor saved a profile; find it again by id rather than holding the
    // instance, since saving replaced it.
    final id = profile?.id;
    final saved = id == null
        ? workspace.profiles.profiles.last
        : workspace.profiles.byId(id);
    if (saved == null) return;

    if (workspace.isConnected(saved.id)) {
      workspace.select(saved.id);
    } else {
      await workspace.connect(saved);
    }
  }
}

/// Shown when nothing is connected.
class _Empty extends StatelessWidget {
  const _Empty({
    required this.workspace,
    required this.layout,
    required this.onAddChoice,
    required this.onBrowse,
    required this.onConnect,
    required this.onMenu,
    required this.onAppSettings,
  });

  final Workspace workspace;
  final Layout layout;
  final VoidCallback onBrowse;

  /// By hand, by QR code or by file — see [showAddNetworkMenu].
  final ValueChanged<AddNetworkChoice> onAddChoice;

  final ValueChanged<Profile> onConnect;
  final void Function(Profile profile, Offset at) onMenu;
  final VoidCallback onAppSettings;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final profiles = workspace.profiles.profiles;

    return Center(
      // Scrollable rather than centred and clipped: a phone in landscape has
      // barely a couple of hundred points of height, and a saved network that
      // cannot be reached is worse than a list that scrolls.
      child: SingleChildScrollView(
        padding: EdgeInsets.symmetric(
          horizontal: layout.gutter + 8,
          vertical: 24,
        ),
        child: ConstrainedBox(
          constraints: const BoxConstraints(maxWidth: 340),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              const Center(child: AppMark(size: 44)),
              const SizedBox(height: 14),
              Row(
                mainAxisAlignment: MainAxisAlignment.center,
                crossAxisAlignment: CrossAxisAlignment.center,
                children: [
                  Text(
                    'ddIRC',
                    style: TextStyle(
                      fontSize: 26,
                      fontWeight: FontWeight.w600,
                      color: t.text,
                      letterSpacing: -0.5,
                    ),
                  ),
                ],
              ),
              const SizedBox(height: 4),
              Text(
                'Version $appVersion',
                textAlign: TextAlign.center,
                style: TextStyle(fontSize: 11.5, color: t.faint),
              ),
              const SizedBox(height: 6),
              Row(
                mainAxisAlignment: MainAxisAlignment.center,
                children: [
                  Icon(Icons.lock_outline, size: 12, color: t.muted),
                  const SizedBox(width: 5),
                  // Flexible because the column is capped at 340 points and
                  // this line has no say in the reader's text scale.
                  Flexible(
                    child: Text(
                      'Every connection uses TLS.',
                      style: TextStyle(fontSize: 12.5, color: t.muted),
                    ),
                  ),
                ],
              ),
              const _TorLine(),
              const SizedBox(height: 26),
              if (profiles.isEmpty)
                Padding(
                  padding: const EdgeInsets.only(bottom: 12),
                  child: Text(
                    'No networks yet. ddIRC already knows where the ones '
                    'still worth joining are.',
                    textAlign: TextAlign.center,
                    style: TextStyle(
                      color: t.faint,
                      fontSize: 13,
                      height: 1.45,
                    ),
                  ),
                )
              else ...[
                for (final profile in profiles)
                  _ProfileRow(
                    profile: profile,
                    connecting: workspace.isConnecting(profile.id),
                    failure: workspace.failureFor(profile.id),
                    onTap: () => onConnect(profile),
                    onMenu: (at) => onMenu(profile, at),
                  ),
                const SizedBox(height: 14),
              ],
              // Browse leads, because on a fresh install it is the only one
              // of the two that can be answered by someone who does not
              // already know a server address by heart.
              TextButton.icon(
                onPressed: onBrowse,
                // The same globe the rail uses for this, and not the one the
                // channel list uses for browsing channels.
                icon: const Icon(Icons.public, size: 17),
                label: const Text('Browse networks'),
                style: TextButton.styleFrom(
                  foregroundColor: t.accent,
                  padding: const EdgeInsets.symmetric(vertical: 13),
                  textStyle: const TextStyle(
                    fontSize: 13.5,
                    fontWeight: FontWeight.w600,
                  ),
                ),
              ),
              // The other three ways a network arrives, behind one button
              // rather than three: by hand, by QR code, or off a `.irc`
              // file. All three end up at the same review step Browse does,
              // so nothing here is saved by itself. A `Builder` reads the
              // point to open the menu at from its own position at the
              // moment of the tap, the same trick the rail's Add button
              // uses — see `NetworkRail`.
              // The `Center` is what makes "its left edge" mean the button's.
              // This column stretches its children, so without it the
              // button's box is the full width of the column while its label
              // sits in the middle, and a menu lined up with that box opened
              // well to the left of the button and over the one below it.
              Center(
                child: Builder(
                  builder: (context) => TextButton.icon(
                    onPressed: () async {
                      final box = context.findRenderObject()! as RenderBox;
                      // Under the button, lined up with its left edge, not on
                      // its centre: from the centre the menu opened wherever
                      // it happened to fit, which read as unrelated to what
                      // had been pressed.
                      final at = box.localToGlobal(Offset(0, box.size.height));
                      final choice = await showAddNetworkMenu(context, at);
                      if (choice != null) onAddChoice(choice);
                    },
                    icon: const Icon(Icons.add, size: 16),
                    label: Text(
                      profiles.isEmpty
                          ? 'Add a network'
                          : 'Add another network',
                    ),
                    style: TextButton.styleFrom(
                      foregroundColor: t.muted,
                      padding: const EdgeInsets.symmetric(vertical: 11),
                      textStyle: const TextStyle(fontSize: 12.5),
                    ),
                  ),
                ),
              ),
              // App settings live in the rail, and on a narrow screen the rail
              // is inside a drawer that only exists once something is
              // connected. Without this there is no route to settings at all
              // on a phone with no networks — which is the state every new
              // install starts in.
              if (!layout.channelsPinned)
                TextButton.icon(
                  onPressed: onAppSettings,
                  icon: const Icon(Icons.settings_outlined, size: 16),
                  label: const Text('App settings'),
                  style: TextButton.styleFrom(
                    foregroundColor: t.muted,
                    padding: const EdgeInsets.symmetric(vertical: 11),
                    textStyle: const TextStyle(fontSize: 12.5),
                  ),
                ),
            ],
          ),
        ),
      ),
    );
  }
}

/// Try again, on a row that failed.
///
/// A button rather than "click the row again": after a failure the row is
/// carrying an error message, and clicking an error is not an obvious way to
/// ask for a second attempt. The icon turns as it is pressed, so the retry is
/// acknowledged before the connection has anything to report.
class _RetryButton extends StatefulWidget {
  const _RetryButton({super.key, required this.onTap});

  final VoidCallback onTap;

  @override
  State<_RetryButton> createState() => _RetryButtonState();
}

class _RetryButtonState extends State<_RetryButton>
    with SingleTickerProviderStateMixin {
  late final AnimationController _turn = AnimationController(
    vsync: this,
    duration: const Duration(milliseconds: 500),
  );

  @override
  void dispose() {
    _turn.dispose();
    super.dispose();
  }

  void _retry() {
    if (!context.motion.disabled) _turn.forward(from: 0);
    widget.onTap();
  }

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Touchable(
      onTap: _retry,
      borderRadius: BorderRadius.circular(Tokens.radiusS),
      builder: (context, touch) => AnimatedContainer(
        duration: context.motion.fast,
        curve: Motion.curve,
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 4),
        decoration: BoxDecoration(
          color: t.surfaceHover.withValues(alpha: touch.wash),
          borderRadius: BorderRadius.circular(Tokens.radiusS),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            RotationTransition(
              turns: CurvedAnimation(parent: _turn, curve: Motion.curve),
              child: Icon(Icons.refresh, size: 14, color: t.accent),
            ),
            const SizedBox(width: 5),
            Text(
              'Retry',
              style: TextStyle(
                color: t.accent,
                fontSize: 12,
                fontWeight: FontWeight.w600,
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _ProfileRow extends StatelessWidget {
  const _ProfileRow({
    required this.profile,
    required this.connecting,
    required this.failure,
    required this.onTap,
    required this.onMenu,
  });

  final Profile profile;
  final bool connecting;
  final String? failure;
  final VoidCallback onTap;
  final ValueChanged<Offset> onMenu;

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    return Padding(
      padding: const EdgeInsets.only(bottom: 8),
      child: Touchable(
        // A network already dialling is not a second target; it stops
        // reporting hover so it stops looking like one.
        onTap: connecting ? null : onTap,
        // Editing and deleting stay available on a row that is mid-dial —
        // a network that will not connect is exactly the one you want to
        // change, and the row refusing a left click must not take the menu
        // with it.
        onContextMenu: onMenu,
        borderRadius: BorderRadius.circular(Tokens.radiusM),
        builder: (context, touch) => AnimatedContainer(
          duration: context.motion.fast,
          curve: Motion.curve,
          padding: const EdgeInsets.symmetric(horizontal: 14, vertical: 12),
          decoration: BoxDecoration(
            color: t.surfaceHover.withValues(alpha: touch.wash),
            borderRadius: BorderRadius.circular(Tokens.radiusM),
            border: Border.all(
              color: failure != null ? t.bad.withValues(alpha: 0.4) : t.rule,
              width: Tokens.hairline,
            ),
          ),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(
                children: [
                  Expanded(
                    child: Text(
                      profile.name,
                      overflow: TextOverflow.ellipsis,
                      style: TextStyle(
                        color: t.text,
                        fontSize: 13.5,
                        fontWeight: FontWeight.w600,
                      ),
                    ),
                  ),
                  // Nickname, unless the row has something more urgent to
                  // say. Switched rather than swapped, so a connection that
                  // fails does not blink between three unrelated states.
                  AnimatedSwitcher(
                    duration: context.motion.normal,
                    switchInCurve: Motion.curve,
                    switchOutCurve: Motion.exit,
                    transitionBuilder: Motion.scaleFade,
                    child: connecting
                        ? Row(
                            key: const ValueKey('connecting'),
                            mainAxisSize: MainAxisSize.min,
                            children: [
                              Spinner(color: t.warn, size: 12),
                              const SizedBox(width: 7),
                              Text(
                                'Connecting…',
                                style: TextStyle(color: t.muted, fontSize: 12),
                              ),
                            ],
                          )
                        : failure != null
                        ? _RetryButton(
                            key: const ValueKey('retry'),
                            onTap: onTap,
                          )
                        : Text(
                            profile.nickname,
                            key: const ValueKey('nick'),
                            style: TextStyle(color: t.muted, fontSize: 12),
                          ),
                  ),
                ],
              ),
              const SizedBox(height: 2),
              Text(
                profile.isXmpp
                    ? profile.serverName
                    : '${profile.host}:${profile.port}',
                style: TextStyle(color: t.faint, fontSize: 11.5),
              ),
              // The reason a network would not connect belongs with that
              // network, not in a banner that outlives the attempt.
              Reveal(
                child: failure == null
                    ? null
                    : Padding(
                        padding: const EdgeInsets.only(top: 6),
                        child: Text(
                          failure!,
                          style: TextStyle(
                            color: t.bad,
                            fontSize: 11.5,
                            height: 1.35,
                          ),
                        ),
                      ),
              ),
            ],
          ),
        ),
      ),
    );
  }
}

/// Whether connections will go through Tor, said on the welcome screen where
/// a fresh install first looks — because on a fresh install they will, and
/// someone ought to be told before the first network is chosen rather than
/// discover it from a bootstrap bar. Nothing is shown when the route is off.
class _TorLine extends StatelessWidget {
  const _TorLine();

  @override
  Widget build(BuildContext context) {
    final t = context.tokens;
    final proxies = ProxyScope.maybeOf(context);
    if (proxies?.route != ProxyRoute.builtIn) return const SizedBox.shrink();
    final tor = TorScope.of(context);
    final progress = tor.progress;
    final String status;
    if (tor.failure != null) {
      status = 'Tor could not start — see App settings';
    } else if (tor.offline) {
      status = 'Tor is waiting for the network';
    } else if (progress.ready) {
      status = 'Connections go through Tor';
    } else {
      status = 'Connecting to Tor… ${(progress.progress * 100).round()}%';
    }
    return Padding(
      padding: const EdgeInsets.only(top: 4),
      child: Row(
        mainAxisAlignment: MainAxisAlignment.center,
        children: [
          Icon(
            Icons.shield_outlined,
            size: 12,
            color: tor.failure != null
                ? t.bad
                : progress.ready
                ? t.ok
                : t.muted,
          ),
          const SizedBox(width: 5),
          Flexible(
            child: Text(
              status,
              style: TextStyle(fontSize: 12.5, color: t.muted),
            ),
          ),
        ],
      ),
    );
  }
}
