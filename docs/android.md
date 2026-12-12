# Tributary on Android

Tributary runs on Android 12 and newer as the same GTK program as on the desktop, on phones and in
Android's desktop mode. Releases carry one APK, which runs on both ARM64 and x86-64 devices. It
isn't on Google Play. The README covers installing and using it; this page is for maintainers.

## How it's built

`build-aux/android/build.sh arm64` (or `x64`) writes `dist/tributary-android-arm64-unsigned.apk`.
It needs the packages and the Android SDK that `.github/workflows/android.yml` installs. Later
builds reuse the tree in `target/android/arm64`, but the script stops if that tree was prepared
from another Pixiewood commit, NDK, `pixiewood.xml`, `gst-options.py`, `subprojects/` or
`patches/`; delete it then. To make the APK that releases carry, build both architectures and
merge them:

```bash
build-aux/android/merge-apks.py dist/tributary-android-unsigned.apk \
  dist/tributary-android-arm64-unsigned.apk dist/tributary-android-x64-unsigned.apk
```

Android installs only the device's own architecture's libraries from it.

There are no prebuilt GTK libraries for Android, so the script builds GLib, GTK, libadwaita and
GStreamer from source with [Pixiewood](https://github.com/sp1ritCS/gtk-android-builder), then
Tributary as a shared library that GTK's Android runtime loads.

| In `build-aux/android/` | |
|---|---|
| `pixiewood.xml`, `subprojects/` | the pinned sources and their build options |
| `gst-options.py` | the GStreamer plugins to build |
| `notices.py` | checks the plugins and libraries, and writes the license notices |
| `merge-apks.py` | merges the APKs of each architecture into one |
| `patches/` | fixes to GTK and GStreamer that their pinned versions don't have |
| `AndroidManifest.xml`, `data_extraction_rules.xml`, `PlaybackService.java`, `build.gradle` | added to the project that Pixiewood generates |

The code for Android is in `src/android.rs` and `src/android/`.

CI builds an APK for each architecture for every change to the code, then merges them into one
(`Android / APK (universal)`), which the release workflow signs. Nothing runs them, so try a release on a device or in an emulator. Add `Android / APK (arm64)` and
`Android / APK (x64)` to the required status checks of the `main` ruleset, beside the other
platforms' builds. For documentation-only changes, `ci.yml` reports both names without building.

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

The release workflow's `Sign the Android APK` job is the only one that reads the key. It gets it
from the `android-release` environment, which only workflow runs on `main` or a `v*` tag can use,
so workflows on other branches and pull requests can't read it. A release runs on its tag, and a
manual run on the branch or tag it's started from. Create the environment before the next
release (a run that names a missing environment creates one without these rules; the first
command below then adds them):

```bash
gh api -X PUT repos/jm2/tributary/environments/android-release \
  -F 'deployment_branch_policy[protected_branches]=false' \
  -F 'deployment_branch_policy[custom_branch_policies]=true'
gh api -X POST repos/jm2/tributary/environments/android-release/deployment-branch-policies \
  -f name=main -f type=branch
gh api -X POST repos/jm2/tributary/environments/android-release/deployment-branch-policies \
  -f name='v*' -f type=tag
```

Anybody who can push a workflow to `main` or under a `v*` tag can still reach the key, so limit
who can create `v*` tags with a tag ruleset.

Then set the environment's four secrets. Each command after the first asks for its value:

```bash
base64 -w0 tributary-release.jks | gh secret set ANDROID_SIGNING_KEY --env android-release --repo jm2/tributary
gh secret set ANDROID_KEY_ALIAS --env android-release --repo jm2/tributary          # tributary
gh secret set ANDROID_KEYSTORE_PASSWORD --env android-release --repo jm2/tributary
gh secret set ANDROID_KEY_PASSWORD --env android-release --repo jm2/tributary       # the same password
```

Don't also keep them as repository secrets, which a workflow on any branch can read:
`gh secret list --repo jm2/tributary` shows those, and `gh secret delete <name> --repo jm2/tributary`
removes one.

A different keystore with a valid key would publish an APK that no installed copy accepts as an
update, so the signing job also compares the APK's certificate with the
`ANDROID_SIGNING_CERT_SHA256` repository variable and fails if it's missing or different. Set it
from the key (`keytool` asks for the keystore password), and put the same value under
[Checking a download](#checking-a-download):

```bash
fingerprint=$(keytool -exportcert -keystore tributary-release.jks -alias tributary | sha256sum | cut -d' ' -f1)
gh variable set ANDROID_SIGNING_CERT_SHA256 --repo jm2/tributary --body "$fingerprint"
```

### If the signing job fails

No platform's downloads are published until `Sign the Android APK` succeeds: the checksums job, which
the publishing jobs wait for, needs every platform's build, Android's signing included. Until the environment, its secrets and the variable all
exist, **every release stops there**. To recover, set what's missing, open the release's run under
Actions, and choose **Re-run failed jobs**, which re-runs the signing job and the jobs that need
it. The signing job takes the unsigned APK that the run built, which is kept for 7 days, so re-run
it within that time.

## Checking a download

Every release APK is signed with the same certificate, whose SHA-256 fingerprint is:

```text
f0657d5e62b436b1ff5831a34661b54614f7f6051c0c279f1be1d78602ac86a7
```

`apksigner verify --print-certs tributary-android.apk`, from the build tools in the Android
SDK, prints it on the `certificate SHA-256 digest` line. Android itself refuses an update signed
with any other certificate. Release APKs also carry a build-provenance attestation, which
`gh attestation verify <file> --repo jm2/tributary` checks.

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
- **Backups.** Neither Android's cloud backup nor a transfer to a new device takes Tributary's
  data. The library refers to files that aren't part of it.
- **"Open with"** doesn't offer Tributary yet.
