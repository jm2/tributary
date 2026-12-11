# Tributary on Android

Tributary runs on Android 12 and newer as the same GTK program as on the desktop, on phones and in
Android's desktop mode. Releases carry one APK for ARM64 and one for x86-64 devices. They aren't
on Google Play. The README covers installing and using it; this page is for maintainers.

## How it's built

`build-aux/android/build.sh arm64` (or `x64`) writes `dist/tributary-android-arm64-unsigned.apk`.
It needs the packages and the Android SDK that `.github/workflows/android.yml` installs, and takes
about 15 minutes on four cores the first time.

There are no prebuilt GTK libraries for Android, so the script builds GLib, GTK, libadwaita and
GStreamer from source with [Pixiewood](https://github.com/sp1ritCS/gtk-android-builder), then
Tributary as a shared library that GTK's Android runtime loads.

| In `build-aux/android/` | |
|---|---|
| `pixiewood.xml`, `subprojects/` | the pinned sources and their build options |
| `gst-options.py` | the GStreamer plugins to build |
| `notices.py` | checks the plugins and libraries, and writes the license notices |
| `patches/` | fixes to GTK and GStreamer that their pinned versions don't have |
| `AndroidManifest.xml`, `PlaybackService.java`, `build.gradle` | added to the project that Pixiewood generates |

The code for Android is in `src/android.rs` and `src/android/`.

CI builds both APKs for every change to the code, and the release workflow signs them. Nothing
runs them, so try a release on a device or in an emulator.

Library versions are pinned in `pixiewood.xml` and `subprojects/`. The build warns about each one
that's older than in the Windows or macOS download at the last release. Nothing watches OpenSSL,
which handles HTTPS streams, so check it before each release. After moving a pin, delete
`target/android`, build both types, and drop the patches that the new version includes.

## Signing

Android installs an update only when it's signed with the same key as the installed app. **If the
key is lost, everybody has to uninstall Tributary and lose its library data to get the next
version.** Keep a copy of the key and its password somewhere safe outside GitHub.

Create the key once:

```bash
keytool -genkeypair -keystore tributary-release.jks -alias tributary \
  -keyalg RSA -keysize 4096 -validity 10000 -dname "CN=Tributary"
```

Then set four repository secrets. Each command after the first asks for its value:

```bash
base64 -w0 tributary-release.jks | gh secret set ANDROID_SIGNING_KEY --repo jm2/tributary
gh secret set ANDROID_KEY_ALIAS --repo jm2/tributary          # tributary
gh secret set ANDROID_KEYSTORE_PASSWORD --repo jm2/tributary
gh secret set ANDROID_KEY_PASSWORD --repo jm2/tributary       # the same password
```

Without them the release workflow's signing job fails, and no platform's downloads are published.

## Where it differs from the desktop

- **Music folders.** With the "music and audio" permission Tributary reads audio files by path, as
  on the desktop, but can't change them or put other files beside them. So tags can't be edited,
  and each library folder's `.tributary-root-id` is in Tributary's own folder on the same storage
  volume: `Android/data/io.github.jm2.tributary/files/library-folders/`.
- **Withdrawn permission.** Android withdraws permissions from apps that haven't been used for a
  while, and their music folders then look empty. Tributary treats such a folder as unavailable, so
  it doesn't forget the tracks.
- **Files you pick.** Playlists are read and written through Android's file picker, since the
  permission doesn't cover them. Library and download folders need a path, so they have to be in the
  device's storage or on a card, not in another app such as a cloud drive.
- **Downloads** go to `Download/Tributary Downloads`, because `Music` accepts only finished audio
  files.
- **Playback in the background** runs under a `mediaPlayback` service with a notification. Without
  it Android cuts off the network soon after the screen locks.
- **Back** closes an open menu, then the sidebar, and otherwise puts Tributary in the background.
  Swiping it away quits.
- **Formats.** Android's own decoders play MP3 and AAC. ALAC and WMA don't play, because FFmpeg
  isn't included.
- **Backups.** Android's cloud backup is off. The library refers to files that aren't part of it.
- **"Open with"** doesn't offer Tributary yet.
