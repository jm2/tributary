# Background playback

Issue: [#436](https://github.com/jm2/tributary/issues/436).

Tributary can keep playing after its window is closed, with an icon in the system tray (the
menu bar on macOS) that brings the window back. This is opt-in: **Preferences → Background
Playback → Show in System Tray** (**Show in Menu Bar** on macOS) is off by default, and while it
is off closing the window quits Tributary exactly as before.

## Behaviour

With the switch on and an icon showing:

- **Closing the window** (its close button, `Ctrl+W` / `Cmd+W`, Alt+F4, the window manager) saves
  the window geometry and pane positions, hides the window and any window over it (the equalizer),
  and holds the `GApplication` so it keeps running. Playback, MPRIS / SMTC / Now Playing, Last.fm
  and Chromecast carry on unchanged.
- **The icon** shows or hides the window when clicked, where the platform has a click (Linux and
  Windows). Its menu has *Show Tributary* / *Hide Tributary*, *Play* / *Pause*, *Previous*,
  *Next* and *Quit Tributary*. The transport items click the header's own buttons, so they do
  exactly what those do, and do nothing once shutdown has started.
- **Launching Tributary again**, opening a file with it, or **MPRIS `Raise`** presents the
  hidden window. Showing the window brings back the windows hidden with it and releases the
  hold.
- **Quitting**, from the main menu or `Ctrl+Q` / `Cmd+Q` (`app.quit`), the icon's menu,
  **MPRIS `Quit`**, or SIGTERM / SIGINT, runs the full shutdown: the icon is removed, the hold
  is released, and the window's existing close drain flushes library writes and signs out of
  servers before the window closes. The quit action marks the close as a quit
  (`ui::background::request_quit`) before it closes the window, so the close request does not
  hide it.

The window is never left hidden with no way back:

- A close request hides the window only while an icon is actually showing. Until the icon has
  been accepted, or if showing it failed, closing quits.
- If the icon goes away while the window is hidden (the tray host exits, or the switch is turned
  off), the window is shown again.
- Turning the switch off while the window shows just removes the icon.

MPRIS has always advertised `CanRaise` and `CanQuit` (souvlaki sets both). Before this change
Tributary ignored the two calls; it now honours them whether or not the switch is on.

## Code

- `src/tray/` is free of GTK. `mod.rs` holds the menu model (`menu_entries`), the commands the
  icon sends (`TrayRequest`, with an optional activation token), and `start`, which picks the
  platform backend. Each backend returns a `TrayIcon`; dropping it removes the icon.
- `src/ui/background.rs` is the GTK side. `Background` decides each close request
  (`close_action`), hides and shows the window, keeps the hold, follows the tray host, and acts on
  the icon's requests on the main thread. `preferences_group` builds the Preferences switch.
- `src/ui/window.rs` creates the `Background` in `build_window`, passes it the header's playback
  buttons, and routes the close request through `Background::close_requested`. The quit path
  itself (`begin_shutdown`) is unchanged; a separate refactor commit split it out of the close
  handler first.

The pure decisions (`close_action`, `icon_wanted`, `row_state`, the menu model, token
sanitising) have unit tests. Widget tests drive a real window with a fake `TrayBackend`, covering
hide-and-quit, a desktop without a tray, a refused icon, and the Preferences switch. The tray
host monitor is tested against a fake bus. No test uses a real D-Bus session, notification area
or status bar.

## Platforms

### Linux: StatusNotifierItem

The icon is a [StatusNotifierItem] with a [DBusMenu] menu, the protocol that KDE Plasma,
Cinnamon, Xfce, Waybar and GNOME's AppIndicator extension show. The
crate is [ksni] 0.4 (Unlicense), a pure-Rust implementation over zbus 6. There is no GTK 3 and no
libappindicator / libayatana-appindicator, which would pull GTK 3 into a GTK 4 process.

- **Name on the bus.** The item is registered under the connection's unique name
  (`disable_dbus_name(true)`), not a well-known `org.kde.StatusNotifierItem-<pid>-<n>` name, so
  Tributary owns no new bus name. Hosts call the item back on that unique name.
- **Icon.** The item names the app icon, `io.github.jm2.tributary`, which the desktop finds in the
  installed icon theme. It also carries the bundled 24, 32 and 48 px PNGs as pixmaps, for hosts
  that can't find the icon by name, as in a build run from the source tree.
- **Clicks.** Activating the item (normally a left click) shows or hides the window; the host's
  context menu is the DBusMenu. ksni passes on the XDG activation token the host sends, if any,
  and Tributary sets it as the window's startup ID before presenting it, so Wayland compositors
  raise the window. ksni waits up to 20 ms for a token that a host sends just after the click,
  as KDE can. Tokens over 256 bytes or with non-printable characters are dropped.
- **Is there a tray?** A tray needs both an owner of `org.kde.StatusNotifierWatcher` and a host
  registered with it: the watcher only collects icons, and the host, often a separate process
  such as the panel, shows them. Tributary follows both: `NameOwnerChanged` for the watcher, and
  its `StatusNotifierHostRegistered` and `StatusNotifierHostUnregistered` signals, each of which
  only prompts it to ask again (`NameHasOwner`, then `IsStatusNotifierHostRegistered`, read
  uncached as ksni does). The watch starts only once the switch is on or Preferences is opened.
  Without a tray, the switch can't be turned on, and its subtitle says the desktop doesn't show
  tray icons and suggests the AppIndicator extension for GNOME. If a tray appears later (an
  extension is enabled, a panel restarts, or the panel starts after Tributary at login) the
  switch can be turned on, and if it is already on, saved from an earlier session, the icon is
  shown without a restart. If the tray goes away, even while the watcher stays, the icon is
  dropped and a hidden window is shown.
- **Runtime.** ksni is built with its `zruntime` feature, and the watcher monitor with zbus's
  `default-rt`: zbus's own runtime, [zruntime], the one the Secret Service keyring uses too. Every
  D-Bus user is on zbus 6.12 or later, which fixes RUSTSEC-2026-0724 (a message with an unknown
  header field could stop zbus reading its connection), RUSTSEC-2026-0740 (one message could cut
  a program off from the bus or use up its memory), and RUSTSEC-2026-0752 (a deadlock could stop a
  D-Bus service from answering calls), and only one zbus is built. zbus 6.10+ runs its connections
  on zruntime 0.3, while ksni and the keyring's secret-service crate still use zruntime 0.2 for
  their own tasks and blocking calls, so both are built until they move. Nothing enables ksni's or
  zbus's `tokio` feature: with it, zbus would put connections made inside Tokio on Tokio, the
  keyring's blocking-pool calls included. The item is served from zruntime's helper thread, never
  the GTK main thread; menu updates go through one coalescing thread named `tributary-tray`, so a
  slow host can't hold up the window.

### Windows: notification area

The icon uses `Shell_NotifyIconW` from `windows-sys`, which Tributary already depends on: no new
crate. It belongs to a hidden window on a thread of its own with its own message loop, so the
popup menu's modal loop never stalls the GTK main loop. The icon is the one embedded in
`tributary.exe` (resource 1, from `build.rs`), with the stock application icon as a fallback.

- `NOTIFYICON_VERSION_4`: a left click or Enter on the focused icon shows or hides the window; a
  right click or the menu key opens the menu at the pointer, or at the icon when opened from the
  keyboard.
- When Explorer restarts it broadcasts `TaskbarCreated`; the icon is added again. If that add
  fails, the window is told at once and the add is retried (see Failure modes).
- Menu labels escape `&` so a translation can't create a stray mnemonic.
- Windows decides where new icons go; it usually puts them in the overflow menu by the clock
  until the user drags them out.

### macOS: menu bar

The icon is an `NSStatusItem` with an `NSMenu`, through [objc2], [objc2-app-kit] and
[objc2-foundation] (MIT, Apache-2.0 or Zlib). `objc2` was already in the build for the Core
Audio device code; the other two come from the same project and add only bindings. AppKit objects
belong to the main thread, which is where GTK's macOS backend runs the `NSApplication` loop, so
the item is created, updated and removed there. The image is the system's `music.note` symbol as
a template image, so it follows the menu bar's light and dark appearance; macOS 10.15 and older,
which lack symbols, show "Tributary" instead. Clicking the icon opens its menu, the usual
menu bar behaviour, rather than toggling the window. The Dock icon stays while Tributary runs.

### Android

There's no switch: Android already keeps Tributary playing in the background, and
`preferences_group` returns no group.

## Failure modes

| Situation | What happens |
|-----------|--------------|
| No `StatusNotifierWatcher` (stock GNOME), or a watcher with no host | The switch is insensitive with an explanation; closing quits. |
| The watcher or its host appears later | With the switch already on, the icon is shown and closing then hides. With it off, the switch can now be turned on. |
| The watcher, or its last host, goes away while hidden | The icon is dropped and the window is shown. |
| The watcher rejects the item, or Explorer refuses the icon | Logged; the subtitle says the icon couldn't be shown; closing quits. Turning the switch off and on, or a host change, tries again. |
| Explorer restarts and refuses the icon it had | The icon stops counting as shown at once: a hidden window is shown, the subtitle says the icon couldn't be shown, and closing quits. The add is retried every 2 s, five times, and again at the next Explorer restart; once it succeeds, closing hides again. |
| The session bus can't be reached | Treated as no watcher. |
| The switch is turned off while hidden | Can't happen from Preferences, which needs the window; if the icon goes for any reason the window is shown. |
| A quit while the window is hidden | The normal shutdown runs on the hidden window, then the process exits. |
| SIGTERM / SIGINT (logout, `kill`) while hidden | As above. A second signal still exits at once. |

## Flatpak

The manifest adds one finish argument:

```yaml
- --talk-name=org.kde.StatusNotifierWatcher
```

This lets the sandbox register the item with the watcher and follow whether one is running.
Hosts call back to the item on Tributary's unique bus name, which needs no further permission.
Tributary owns no `org.kde.StatusNotifierItem-*` name, so there's no `--own-name` for it, and the
KDE namespace isn't opened wider than the watcher. `build-aux/flatpak/validate-permissions.sh`
requires this argument exactly once and now counts 16 reviewed arguments, and
`test-permissions.sh` rejects an item name, `--talk-name=org.kde.*`, and a manifest without the
watcher.

The [Background portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Background.html)
would let GNOME show Tributary as running in the background, and could warn a user who has no
tray. Using it needs a portal client (such as `ashpd`), which Tributary doesn't depend on yet; it
is a follow-up.

## Privacy and security

- The icon exposes nothing on the bus that MPRIS doesn't already: the app's name, its icon,
  whether the window shows and whether music is playing. Track titles aren't in the tooltip or the
  menu.
- Every command from the icon goes through the same code as the window's controls, on the GTK
  main thread. The Windows and macOS menus return a numeric ID, which is matched against the five
  known commands; anything else is ignored. The DBusMenu items are closures over their command.
- The only free-form data coming in is the Wayland activation token, which is length-limited,
  restricted to printable ASCII, and only passed to `gtk_window_set_startup_id`.
- No new network access; on Flatpak one new D-Bus name to talk to, described above.

[StatusNotifierItem]: https://www.freedesktop.org/wiki/Specifications/StatusNotifierItem/
[DBusMenu]: https://github.com/AyatanaIndicators/libdbusmenu/blob/master/libdbusmenu-glib/dbus-menu.xml
[ksni]: https://crates.io/crates/ksni
[zruntime]: https://crates.io/crates/zruntime
[objc2]: https://crates.io/crates/objc2
[objc2-app-kit]: https://crates.io/crates/objc2-app-kit
[objc2-foundation]: https://crates.io/crates/objc2-foundation
