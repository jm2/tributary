<img src="data/tributary.png" width="96" alt="Tributary icon">

# Tributary

[![License: GPL-3.0-or-later](https://img.shields.io/badge/License-GPLv3-blue.svg)](LICENSE)
[![CI](https://github.com/jm2/tributary/actions/workflows/ci.yml/badge.svg)](https://github.com/jm2/tributary/actions)

A high-performance, **Rhythmbox-style** media manager written in pure Rust with **GTK4** and **libadwaita**.

Tributary provides a unified interface for managing and streaming music from multiple sources — local files, Subsonic/Navidrome, Jellyfin, Plex, DAAP/iTunes shares, and internet radio — all through a single, responsive library view.

![Tributary Main Interface](data/screenshot.png)

## Features

| Feature | Status |
|---------|--------|
| GTK4 / libadwaita UI (Rhythmbox-style `GtkColumnView`) | ✅ |
| Browser filtering (Genre → Artist → Album) and folder browsing | ✅ |
| Layout that adapts to narrow windows | ✅ |
| Album artwork in the browser (Small, Medium, or Large) | ✅ Optional, off by default |
| Local library with FS `date_modified` scanning | ✅ |
| Real-time filesystem watching (`notify`) | ✅ |
| SQLite persistence (`SeaORM`) | ✅ |
| GStreamer audio playback (`playbin3`) | ✅ |
| MPRIS / SMTC / macOS Now Playing integration (`souvlaki`) | ✅ |
| Background playback with a tray / menu bar icon | ✅ Optional, off by default |
| Playback controls (play/pause, next/prev, seek, volume) | ✅ |
| Ten-band equalizer with presets, preamp, and clip protection | ✅ Local output only |
| Shuffle & repeat (off / all / one) with persistence | ✅ |
| Column sort persistence | ✅ |
| Subsonic / Navidrome / Nextcloud Music backend | ✅ |
| Jellyfin backend | ✅ |
| Plex backend | ✅ |
| DAAP / iTunes Sharing backend (DMAP binary protocol) | ✅ |
| mDNS zero-config discovery (Subsonic, Plex, DAAP) | ✅ |
| Jellyfin UDP broadcast discovery | ✅ |
| DAAP sidebar eject button (disconnect) | ✅ |
| Password-only auth dialog (DAAP) | ✅ |
| Regular discovery refresh (add/remove servers dynamically) | ✅ |
| Manual server addition/deletion with `servers.json` persistence | ✅ |
| Opt-in remembered server passwords in the system keyring | ✅ Not on Android |
| Internet Radio (Top Clicked, Top Voted, Stations Near Me, My Stations) | ✅ |
| Tiered geo-location (geo-distance → state → country) | ✅ |
| Column drag-and-drop reordering and resizing with persistence | ✅ |
| Regular & smart playlists (iTunes-style rules) | ✅ Regular playlists may include remote tracks |
| Drag and drop tracks onto playlists | ✅ |
| Drag tracks out to a file manager | ✅ Copies local library files only |
| Subsonic server playlists (import a copy, or keep a read-only synced mirror) | ✅ |
| Download remote tracks for offline listening | ✅ Saved as ordinary local files — see [Downloading Remote Tracks](#downloading-remote-tracks) |
| Realtime text search filter (title, artist, album, genre) | ✅ |
| Song metadata editing (Properties dialog with Save/Cancel) | ✅ |
| Batch metadata editing (multi-select) | ✅ |
| MusicBrainz auto-fill lookup | ✅ |
| Keyboard shortcut: `Ctrl+F` / `Cmd+F` to search | ✅ |
| Jump to the playing track (`Ctrl+J` / `Cmd+J`, or click the title) | ✅ |
| Playing track marked in the track list (play/pause icon, accent text) | ✅ |
| XDG music directory support (non-English locales) | ✅ |
| Network connection guard (prevents duplicate auth) | ✅ |
| i18n/l10n framework (13 languages, auto locale detection) | ✅ |
| Audio output selector (local + MPD + Chromecast) | ✅ |
| MPD output backend (sink-only, hardened TCP) | ✅ Requires exclusive-control confirmation |
| Output switching (click to swap local ↔ MPD) | ✅ |
| AirPlay 1 (RAOP) output | ⚠️ Listed only when GStreamer provides `raopsink`; use OS-level routing meanwhile — see [AirPlay roadmap](#airplay-roadmap) |
| AirPlay 2 / HomeKit output | ❌ Not yet supported — see [AirPlay roadmap](#airplay-roadmap) below |
| Chromecast output (Cast V2 — local files + remote sources) | ✅ |
| Album artist sort (preference toggle) | ✅ |
| Smart playlist compound sort (multi-key ordering) | ✅ |
| Geo-distance sorting for Stations Near Me | ✅ |
| USB/removable-media browsing (live sidebar entries + track scan) | ✅ |
| USB file transfer (copy to device with progress) | ✅ Right-click tracks or a playlist → **Copy to Device**; MTP-only phones are not supported — see [Copying Music to a Device](#copying-music-to-a-device) |
| Multiple music library directories | ✅ |
| Playlist import/export (XSPF) | ✅ |
| Rhythmbox profile migration | ✅ Preview-first import of ratings, play counts, and playlists |
| Local playback history (play counts and last-played times) | ✅ |
| Default smart playlists (Recently Added, Recently Played, Top 25) | ✅ |
| Track ratings | ✅ Editable for local tracks; Subsonic, Jellyfin, and Plex ratings are read-only |
| Last.fm scrobbling | 🚧 Not available yet |
| Window position persistence | ✅ |
| Windows 11 Snap Layout support | ✅ |
| Linux and macOS file associations | ✅ |
| Cross-platform: Linux, macOS, Windows, Android | ✅ |
| Light & dark mode | ✅ Automatic (libadwaita) |

Last.fm scrobbling isn't available yet. Release builds don't include Last.fm application
credentials, so Preferences doesn't show Last.fm settings until they do, and Tributary never
contacts Last.fm. The [Last.fm design](docs/lastfm-scrobbling.md) records what exists and what
remains. Planned work is tracked in [GitHub issues](https://github.com/jm2/tributary/issues); the
[roadmap](docs/roadmap.md) summarizes product direction and current limitations.

## Architecture

```text
┌──────────────────────────────────────────────────────────────┐
│ GTK4 / libadwaita UI and platform media controls             │
├──────────────────────────────────────────────────────────────┤
│ SourceRegistry: source identity, lifecycle, and              │
│ playback-time media resolution                               │
├─────────────────────────────────────────┬────────────────────┤
│ MediaBackend trait (async)              │ Lifecycle adapters │
├────────┬──────────┬──────────┬────┬─────┼───────┬────────────┤
│ Local  │ Subsonic │ Jellyfin │Plex│DAAP │ Radio │ Device/OS  │
├────────┴──────────┴──────────┴────┴─────┴───────┴────────────┤
│ AudioOutput: Local/GStreamer │ MPD │ AirPlay 1 │ Chromecast  │
└──────────────────────────────────────────────────────────────┘
```

The local library and the Subsonic, Jellyfin, Plex, and DAAP backends publish their catalogues
through one async `MediaBackend` trait, so the tracklist and browser render every source the same
way; connection and authentication flows still differ per backend. Radio-Browser views, removable
mounts, and files opened from the OS plug in as lifecycle adapters instead. `SourceRegistry` owns
the lifecycle of those managed sources — authenticated servers, radio, removable media, and
OS-opened files — and resolves their media at playback time, while the local library is scanned
and watched by its own engine. Remote and removable rows and every playback queue identify tracks
by a stable `SourceId` and `TrackId` plus non-locator metadata, never by a server address,
credential, or mount path; local rows keep a file path for operations such as Properties. Outputs
implement one `AudioOutput` trait. Last.fm is absent from the diagram because it is not
user-visible yet.

The [source identity and lifecycle decision](docs/architecture/source-lifecycle.md) documents the
registry seam in detail.

---

## Installation

### Supported platforms

| Platform | Architectures | Release packages |
|----------|---------------|------------------|
| Linux | x86_64, aarch64 | Flatpak, `.deb`, `.rpm` (both architectures); Arch package (x86_64 only) |
| Windows | x86_64, aarch64 | Installer (`.exe`) and `.zip` |
| macOS | Apple Silicon (aarch64) only | `.dmg` |
| Android 12 or newer | arm64, x64 | `.apk` |

- **Intel Macs are not supported.** There is no x86_64 macOS build, so the `.dmg` does not run on
  Intel Macs.
- **The `.dmg` needs macOS 15 (Sequoia) or newer.** It bundles Homebrew libraries built on
  macOS 15, and the app declares that minimum, so macOS won't open it on an older version.
- **Windows on ARM** is built, tested, and packaged natively on Windows 11 ARM64, like the x86_64
  build.
- **Native Linux packages** need GTK 4.16 or newer and libadwaita 1.6 or newer, which Debian 12,
  Ubuntu 24.04, and Linux Mint 22.x don't provide. Use the Flatpak (GNOME 50 runtime) there.
- **The `.deb` is built on Debian unstable**, so its binary needs a recent glibc: the 0.6.2 `.deb`
  needs glibc 2.39 or newer. The package does not declare this, so on an older system it can
  install but then fail to start. Later releases may raise this floor.

### Fedora (COPR)

Tributary is available from the [jmsqrd/tributary](https://copr.fedorainfracloud.org/coprs/jmsqrd/tributary/) COPR repository:

```bash
sudo dnf copr enable jmsqrd/tributary
sudo dnf install tributary
```

### Arch Linux (AUR)

Tributary is available on the [AUR](https://aur.archlinux.org/) in three variants:

| Package | Description |
|---------|-------------|
| [`tributary`](https://aur.archlinux.org/packages/tributary) | Build from the latest release source |
| [`tributary-bin`](https://aur.archlinux.org/packages/tributary-bin) | Pre-built binary from the latest release |
| [`tributary-git`](https://aur.archlinux.org/packages/tributary-git) | Build from the latest `main` branch commit |

Install with your preferred AUR helper, for example:

```bash
yay -S tributary-bin
```

### Windows (winget)

Tributary is available via [winget](https://learn.microsoft.com/en-us/windows/package-manager/winget/):

```powershell
winget install jm2.Tributary
```

### Android

Download `tributary-android.apk` from the [Releases](https://github.com/jm2/tributary/releases)
page and open it. Android asks you to allow installs from your browser or file manager first. The
same APK works on ARM and on Intel or AMD devices. Tributary isn't on Google Play and doesn't update itself: install a
newer APK over the old one to keep your library.

- On first launch Tributary asks for access to your music and scans the `Music` folder. Add other
  folders under **Preferences**; they must be in the device's storage or on a card.
- Playback continues in the background and with the screen locked. The Back button puts Tributary
  in the background, and swiping it away quits.
- Downloaded server tracks go to `Download/Tributary Downloads`.
- Tags can't be edited, because Android lets Tributary only read your music files. ALAC and WMA
  files don't play.

[Tributary on Android](docs/android.md) explains these limits and how to build the APK, and
[lists the signing certificate's fingerprint](docs/android.md#checking-a-download) for checking a
download.

### Other Platforms

Pre-built packages for Linux (Flatpak, .deb, .rpm), macOS (.dmg), Windows (.exe installer, .zip), and Android (.apk) are also available on the [Releases](https://github.com/jm2/tributary/releases) page.
The `.deb` and `.rpm` packages need GTK 4.16+ and libadwaita 1.6+; the `.deb` is built on Debian
unstable and declares the glibc version it needs. Release assets published after 0.6.2 carry a
GitHub build-provenance attestation, which `gh attestation verify <file> --repo jm2/tributary`
checks. Flatpak users upgrading from 0.6.2 or earlier should first
[move their data to the new app ID](#moving-flatpak-data-to-the-new-app-id).

> **macOS note:** The macOS `.dmg` is ad-hoc signed but not notarized, so macOS Gatekeeper will block it on first launch. After mounting the DMG and dragging Tributary to Applications, run:
> ```bash
> xattr -cr /Applications/Tributary.app
> ```
> Then open normally. This is only needed once.

---

## Building from Source

### Prerequisites (all platforms)

- [Rust 1.94+](https://rustup.rs) (stable toolchain) — the declared MSRV in `Cargo.toml`,
  verified by a dedicated CI job
- **GTK 4.16+** and **libadwaita 1.6+** — older runtimes fail to build, not merely fail at startup
- `pkg-config`

### Linux

> **Check your GTK version first:** `pkg-config --modversion gtk4`. Debian 12 and Ubuntu 24.04
> ship GTK 4.8/4.14 and libadwaita below 1.6, so the packages below are not sufficient on those
> releases — you will need a newer distribution, backports, or the Flatpak build.

**Debian / Ubuntu:**
```bash
sudo apt install libgtk-4-dev libadwaita-1-dev libgstreamer1.0-dev libdbus-1-dev pkg-config build-essential
```

**Fedora:**
```bash
sudo dnf install gtk4-devel libadwaita-devel gstreamer1-devel dbus-devel pkgconf-pkg-config gcc
```

**Arch Linux:**
```bash
sudo pacman -S gtk4 libadwaita gstreamer dbus pkgconf base-devel
```

Then build:
```bash
cargo build --release
# or use the helper script:
./scripts/build-linux.sh
```

The binary is at `target/release/tributary`.

To build and launch in the same terminal, use `./scripts/build-linux.sh --run`.
This builds the native target with locked dependencies and validates the binary before launch.

### macOS

Requires [Homebrew](https://brew.sh):

```bash
brew install gtk4 libadwaita pkg-config gstreamer gst-plugins-good gst-plugins-bad \
  gst-plugins-ugly gst-libav libsoup adwaita-icon-theme
cargo build --release
```

For a native development build that launches in the same terminal:

```bash
./scripts/build-macos.sh --run
```

The helper uses locked dependencies, validates the binary's Mach-O imports, and runs with
Homebrew libraries. It skips app bundling and disk-image creation.

To create a `.app` bundle and `.dmg`:

```bash
brew install create-dmg   # optional, for DMG packaging
./scripts/build-macos.sh --dmg
```

The app bundle is at `dist/Tributary.app`, and the DMG at `dist/Tributary.dmg`.

On Linux and macOS, `--run` builds `target/<native-target>/release/tributary`, keeps logs in
the terminal, and returns the application's exit status. It cannot be combined with formatting,
checks, coverage, or packaging flags. Both helpers accept at most one quick-exit mode;
`--fmt` requires only Cargo. They can be invoked by path from outside the repository.

> **Note:** The `.app` bundle includes rpath-fixed dylibs and is ad-hoc code-signed so it can run without Homebrew on the target machine. For distribution, proper Apple Developer code signing and notarization are recommended.

### Windows

Requires [MSYS2](https://www.msys2.org) with the CLANG64 environment:

```powershell
# In an MSYS2 CLANG64 shell:
pacman -S mingw-w64-clang-x86_64-gtk4 \
          mingw-w64-clang-x86_64-libadwaita \
          mingw-w64-clang-x86_64-gstreamer \
          mingw-w64-clang-x86_64-gst-plugins-good \
          mingw-w64-clang-x86_64-gst-plugins-bad \
          mingw-w64-clang-x86_64-gst-libav \
          mingw-w64-clang-x86_64-pkg-config \
          mingw-w64-clang-x86_64-toolchain
```

Then, in PowerShell:
```powershell
# Ensure Rust's LLVM target is installed:
rustup target add x86_64-pc-windows-gnullvm

# Build and bundle DLLs:
.\scripts\build-windows.ps1
```

This produces `dist/tributary-windows.zip` with the executable and all required DLLs/resources.
The bundle step probes the packaged GStreamer runtime and records a receipt tied to the exact
executable and WASAPI2 plugin; an installer-only `-InnoSetup -SkipBundle` run reuses the existing
tree only while that receipt still matches, so rerun the full bundle after changing either file.

### Release artifact component policy

Tributary does not play DVDs, Blu-ray discs, or DRM-protected media, and its packaging scripts
refuse to ship optical-disc decryption or content-decryption components. Ordinary audio codecs,
TLS, and general-purpose cryptography are unaffected. Windows and macOS bundles contain only the
GStreamer plugins Tributary uses for audio playback and include `THIRD-PARTY-NOTICES.txt` with the
bundled components' licenses. The
[release component policy](docs/release-component-policy.md) describes exactly what each
platform's packaging validates. These bundles don't get a distribution's security updates: the
daily [Bundled libraries](.github/workflows/bundled-libraries.yml) workflow opens an issue when
MSYS2 or Homebrew updates a library they ship, so the packages can be rebuilt and released.

### Flatpak (Linux)

The manifest builds offline from a generated `build-aux/flatpak/cargo-sources.json`. The
repository vendors the pinned Cargo source generator (see
`build-aux/flatpak/flatpak-cargo-generator.PROVENANCE`), and the helper below verifies its
checksum before writing the manifest.

```bash
# Install the tools and configure Flathub for this user:
sudo apt install binutils flatpak flatpak-builder ostree python3-venv
flatpak remote-add --if-not-exists --user flathub \
  https://dl.flathub.org/repo/flathub.flatpakrepo

# Keep the generator dependencies isolated from the system Python:
FLATPAK_VENV="${XDG_CACHE_HOME:-$HOME/.cache}/tributary-flatpak-venv"
python3 -m venv "$FLATPAK_VENV"
source "$FLATPAK_VENV/bin/activate"
python3 -m pip install --requirement build-aux/flatpak/generator-requirements.txt

# Verify the vendored pin and generate the offline source manifest:
bash build-aux/flatpak/generate-cargo-sources.sh

# Build and install locally:
flatpak-builder --user --install-deps-from=flathub --force-clean --repo=repo --install \
  build-dir build-aux/flatpak/io.github.jm2.tributary.yml
```

`./scripts/build-linux.sh --flatpak` uses the same generator, then builds and validates a
single-file `tributary.flatpak` bundle instead of installing; no native build is required first.

The sandbox has GPU access (`--device=dri`), so GTK renders with the host's graphics driver
rather than in software. It does not expose the whole home directory:

- **XDG Music** is available read/write.
- A custom library folder chosen in **Preferences → Library Folders** goes through the GTK
  [file-chooser portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.FileChooser.html),
  which grants persistent read/write access. Tag editing still needs the folder to be writable on
  the host.
- Media mounted under `/media`, `/run/media`, and `/mnt` is exposed read/write for the automatic
  **Devices** entries, playback, tag editing, and **Copy to Device**.
- A custom path saved by an older Flatpak build may become unavailable under this policy. Use the
  folder button (**Reauthorize…**) on that root's row in Preferences to reselect the same folder
  through the portal, confirm the move, and restart Tributary so the relocation completes before
  scanning. Removing and re-adding the folder instead would lose track IDs, history, and playlist
  links.

#### Moving Flatpak data to the new app ID

Tributary 0.7.0 changed its application ID from `io.github.tributary.Tributary` to
`io.github.jm2.tributary`. Flatpak keeps an app's library and settings in `~/.var/app/<app ID>`,
and the sandbox can't read another app's folder, so the new Flatpak starts with an empty library
and default settings unless you move the old folder yourself. Quit Tributary, then, before
starting 0.7.0 for the first time, run:

```bash
mv ~/.var/app/io.github.tributary.Tributary ~/.var/app/io.github.jm2.tributary
flatpak uninstall io.github.tributary.Tributary
```

If you have already started 0.7.0, quit it and delete the folder it created first
(`rm -r ~/.var/app/io.github.jm2.tributary`); otherwise `mv` puts the old folder inside it.
Folder access granted through the file chooser belongs to the old ID, so a library folder outside
Music may show as unavailable afterwards; select it again with its **Reauthorize…** action as
described above. A launcher pinned to a dock, or a default-app choice for audio files, may need
setting again.

---

## Running

```bash
# From a release build:
./target/release/tributary

# With debug logging:
RUST_LOG=tributary=debug ./target/release/tributary

# With trace-level logging:
RUST_LOG=tributary=trace ./target/release/tributary
```

### Library database, upgrades, and crashes

Tributary keeps your library, play counts, ratings, and playlists in `library.db` in the
`tributary` folder of your data directory (usually `~/.local/share` on Linux,
`~/Library/Application Support` on macOS, and `%APPDATA%` on Windows). Before a new version
changes that database, Tributary saves a copy to the `backups` folder next to it, named after
the schema version it was copied from, and keeps the three newest copies.

**Downgrades are not supported.** An older version cannot open a database that a newer
version has upgraded. To go back to an older version, quit Tributary and replace `library.db`
with a copy from the `backups` folder made before the upgrade; changes made after that copy
are lost.

If Tributary crashes, it appends a line with the source location of the failure to
`crash.log` in the `tributary` folder of your cache directory (usually `~/.cache` on Linux,
`~/Library/Caches` on macOS, and `%LOCALAPPDATA%` on Windows). Include it in bug reports.


---

## Development

### Git Hooks

Tributary includes a pre-commit hook that runs `cargo fmt --check` to prevent formatting errors from being committed. To enable it after cloning:

```bash
git config core.hooksPath hooks
```

### Developer Build Scripts

All three platform build scripts support quick-exit modes for formatting, type-checking, and linting:

```bash
# Linux / macOS:
./scripts/build-linux.sh --fmt       # or build-macos.sh --fmt
./scripts/build-linux.sh --check     # or build-macos.sh --check
./scripts/build-linux.sh --clippy    # or build-macos.sh --clippy
```

```powershell
# Windows (PowerShell):
.\scripts\build-windows.ps1 -Fmt
.\scripts\build-windows.ps1 -Check
.\scripts\build-windows.ps1 -Clippy
.\scripts\build-windows.ps1 -Test
.\scripts\build-windows.ps1 -Run
```

Clippy runs with `clippy::pedantic` and `clippy::nursery` enabled crate-wide (configured in `src/main.rs`).

### Testing & Code Quality

```bash
# Run every host target and feature (unit, integration, and proptest suites):
cargo test --all-targets --all-features --locked

# Install the exact compiler, LLVM tools, and coverage frontend used by CI:
rustup toolchain install 1.94.0 --profile minimal --component llvm-tools-preview
cargo +1.94.0 install cargo-llvm-cov --version 0.8.7 --locked

# Run the Linux x86_64 coverage gate and print its summary:
minimum="$(tr -d '[:space:]' < coverage-baseline.txt)"
cargo +1.94.0 llvm-cov clean --workspace
cargo +1.94.0 llvm-cov --all-targets --all-features --locked --summary-only \
  --fail-under-lines "$minimum"

# Or generate the complete HTML report:
cargo +1.94.0 llvm-cov --all-targets --all-features --locked --html \
  --output-dir coverage --fail-under-lines "$minimum"
```

CI's coverage number comes from one Linux x86_64 run pinned to Rust 1.94.0 and cargo-llvm-cov
0.8.7 over every host target and feature; the other platforms' `--coverage` helpers are
informational only. The GTK widget tests count too: CI runs them on a virtual display with
`TRIBUTARY_GTK_GATE=require`, so run the commands above from a desktop session (or under
`xvfb-run -a` with `GDK_BACKEND=x11`) to get the same number. [`coverage-baseline.txt`](coverage-baseline.txt) is the minimum accepted line
percentage. CI enforces the checked-in value but does not compare it with the base branch; the
repository review policy treats the floor as a ratchet: ordinary changes keep or raise it, while
lowering it requires a dedicated measurement-definition change that explains why. To raise it,
run the Linux command twice, take the lower total, round down to one decimal, and subtract 0.1
for instrumentation noise.

CI automatically runs on every push/PR:
- **Security audit** — `cargo audit` checks the workspace's single `Cargo.lock` (application and
  fuzz harness) against the RustSec Advisory Database, and again on `main` daily
  (`.github/workflows/security-audit.yml`) so a newly published advisory is caught between pushes
- **Pedantic Clippy** — `clippy::pedantic` + `clippy::nursery` with `-D warnings`
- **Code coverage** — pinned `cargo-llvm-cov` Linux x86_64 line-floor gate, plus an HTML report
  uploaded as a CI artifact
- **Weekly fuzzing** — `cargo-fuzz` targets for the DMAP, XSPF, Rhythmbox XML, Last.fm
  auth-response, and cast URL/`Range` parsers, each bounded to 60 s from committed seeds in
  `fuzz/seeds/` (Sundays; `.github/workflows/fuzz.yml` has the exact invocation)

---

## Project Structure

```
src/
├── main.rs                 # Application entry point (GTK + tokio bootstrap)
├── lib.rs                  # Library surface for the tributary crate
├── platform_runtime.rs     # Early runtime setup for self-contained Windows/macOS builds
├── android.rs, android/    # Android startup, storage access, Back button, media controls
├── panic_reporting.rs      # Content-free panic diagnostics
├── discovery.rs            # mDNS + UDP zero-config server discovery
├── download.rs             # Offline downloads of remote tracks into a library folder
├── http_security.rs        # Shared hardening for outbound HTTP clients
├── http_body.rs            # Bounded response-body collection
├── remote_rating_wire.rs   # Tolerant decoding of optional remote ratings
├── source_lifecycle.rs     # Central source lifecycle ownership
├── source_registry.rs      # Lifecycle service for every managed media source
├── server_playlist_coordinator.rs # Latest-request coordination for server playlists
├── removable.rs            # Adapter for one mounted removable filesystem
├── external_file.rs        # Adapter for files opened from the OS
├── architecture/           # MediaBackend trait, core models, stable identity types, errors
├── audio/
│   ├── mod.rs              # GStreamer Player (playbin3, bus watch, position timer)
│   ├── output.rs           # AudioOutput trait
│   ├── local_output.rs     # Local GStreamer playback
│   ├── mpd_output.rs       # MPD TCP output
│   ├── airplay_output.rs   # AirPlay 1 (RAOP) output seam
│   ├── chromecast_output.rs# Chromecast/Cast V2 output (local + remote)
│   ├── cast_http_server.rs # Embedded LAN-only HTTP server for Chromecast
│   ├── gstreamer_media.rs  # Safe media preparation for GStreamer pipelines
│   ├── macos_audio.rs      # macOS default-output following
│   ├── windows_audio.rs    # Windows default-endpoint tracking
│   └── runtime_probe.rs    # Packaged-runtime playback probe
├── db/
│   ├── connection.rs       # SQLite init, XDG paths, migration runner
│   ├── entities/           # SeaORM entities (tracks, playlists, roots, links, receipts)
│   └── migration/          # Ordered, retry-safe SQLite schema migrations
├── desktop_integration/    # OS media controls via souvlaki (MPRIS/SMTC/Now Playing)
├── local/
│   ├── backend.rs          # MediaBackend impl (LocalBackend)
│   ├── engine.rs           # Async scan + notify FS watcher + LibraryEvent channel
│   ├── resolver.rs         # Playback-time resolution of local identities
│   ├── root_authority.rs   # Filesystem access beneath an exact library root
│   ├── tag_parser.rs       # lofty audio tag extraction
│   ├── tag_writer.rs       # lofty audio tag writing (MP3, M4A, OGG, FLAC)
│   ├── playlist_manager.rs # Regular + smart playlist CRUD
│   ├── playlist_io.rs      # XSPF playlist import/export
│   ├── playlist_sidebar.rs # Versioned playlist-sidebar projection
│   ├── playback_history.rs # Counted-play accounting
│   ├── smart_rules.rs      # iTunes-style smart playlist rules engine
│   ├── server_playlist_browser.rs # Headless browser for server playlists
│   ├── server_playlist_runtime.rs # Reconnect and manual pull for synced playlists
│   └── rhythmbox_*.rs      # Rhythmbox profile parsing and migration
├── subsonic/               # Subsonic REST API types, client, and MediaBackend impl
├── jellyfin/               # Jellyfin REST API types, client, and MediaBackend impl
├── plex/                   # Plex REST API types, client, and MediaBackend impl
├── daap/                   # DAAP client, DMAP binary parser, and MediaBackend impl
├── lastfm/                 # Last.fm client, credential vault, scrobble queue, and runtime
├── device/                 # Mounted removable-device discovery through GIO
├── radio/                  # Radio-Browser client, geolocation, source adapter, saved stations, station-playlist parser
└── ui/
    ├── window.rs           # Main window orchestration (GTK lifecycle + event wiring)
    ├── window_state.rs     # Shared WindowState struct
    ├── header_bar.rs       # Playback controls, now-playing, progress, volume
    ├── narrow.rs           # Layout for narrow windows (bottom player bar, overlay sidebar)
    ├── equalizer_panel.rs  # Equalizer window
    ├── sidebar.rs          # Source list (local + remote + discovered + playlists)
    ├── browser.rs          # Search bar + Genre → Artist → Album filter panes
    ├── folder_browser.rs   # Folder pane over the local library
    ├── tracklist.rs        # GtkColumnView track listing
    ├── context_menu.rs     # Tracklist context menu, playlist add/remove, drag and drop
    ├── downloads.rs        # Download action progress and summary notifications
    ├── source_connect.rs   # Sidebar selection handler (source switching + auth flows)
    ├── source_navigation.rs# Asynchronous source navigation results
    ├── discovery_handler.rs# mDNS/DNS-SD event handler (sidebar + output list)
    ├── removable_media.rs  # Native mount monitoring
    ├── open_files.rs       # "Open With" / xdg-open delivery
    ├── playback.rs         # Playback context + track advance logic
    ├── playlist_actions.rs # Playlist CRUD (create, rename, delete, edit rules)
    ├── playlist_editor.rs  # Smart playlist rules editor dialog
    ├── playlist_projection.rs # Regular-playlist rows from stored entries
    ├── server_playlists.rs # Server playlist browser (Import Copy / Keep Synced)
    ├── server_playlist_recovery.rs # Status and recovery for synced playlists
    ├── properties_dialog.rs# Song properties editor (single + batch + MusicBrainz)
    ├── preferences.rs      # Preferences dialog (library folders, browser, columns)
    ├── rhythmbox_migration.rs # Rhythmbox import preview and apply
    ├── root_trust.rs       # Library-root trust prompts
    ├── library_commands.rs # Serialized history, rating, and root-trust commands
    ├── output_switch.rs    # Output selector click handler
    ├── output_dialogs.rs   # Add Output dialog + outputs.json persistence
    ├── server_dialogs.rs   # Add/auth server dialogs + servers.json persistence
    ├── album_art.rs        # Album art extraction (embedded tags + remote fetch)
    ├── persistence.rs      # Settings persistence (sort, shuffle, repeat, CSS)
    ├── radio.rs            # Radio-specific UI helpers
    ├── radio_stations.rs   # My Stations dialogs, actions + radio_stations.json persistence
    ├── win32_snap.rs       # Windows 11 Snap Layout support
    ├── style.css           # Custom CSS overrides
    └── objects/            # GObject wrappers for tracks, sources, and browser items

scripts/
├── build-linux.sh          # Linux build + packaging helper
├── build-macos.sh          # macOS .app/.dmg builder (rpath fix + code sign)
└── build-windows.ps1       # Windows DLL bundler + Inno Setup

build-aux/
├── android/                # Android APK build (see docs/android.md)
├── arch/PKGBUILD           # Arch Linux package definition
├── flatpak/                # Flatpak manifest and vendored source generator
├── inno/tributary.iss      # Windows Inno Setup installer script
├── linux/                  # Native package validation scripts
├── rpm/tributary.spec      # RPM spec
└── packaging/              # Forbidden bundled-component list

data/                        # .desktop, AppStream metainfo, icons
docs/                        # Design contracts, roadmap, and the backlog index
```

---

## Usage

### Browsing Your Library

On first launch, Tributary scans your XDG music directory (for example `~/Music`; configurable
in Preferences) and displays all discovered tracks in the main tracklist. Use the **browser
panes** above the tracklist to filter by Genre → Artist → Album, or browse the library by folder.
In the folder pane, double-click a root or directory to descend (Enter works on the focused row
too), and use the `…` row to go back up one level.
Click any column header to sort; click again to reverse; click a third time to clear the sort.
Drag the edge of a column header to resize the column, or the header itself to move the column.
Tributary remembers column widths and order, and the internet radio lists keep widths of their own.
Drag the dividers beside the sidebar and below the browser to resize them; Tributary remembers
where they are.

Drag selected tracks into a file manager window to copy their files there. Only tracks from your
local library offer files: if the selection includes a server, radio, or removable-media track,
the drag can still add to a playlist but hands no files to the file manager. Tributary offers a
copy only, never a move, so the originals stay in your library.

In a narrow window, the playback controls move to the bottom, the sidebar opens with the button in
the header bar, and the browser shows one pane at a time above two-line track rows. With a
touchscreen, one tap plays a track there, and a long press opens its menu. Playlists have the same
menu on a long press as on a right-click, in windows of any width.

To show cover art in the Album pane, set **Album artwork** under Preferences → Browser Views to
Small, Medium, or Large. Artwork comes from the tracks' embedded tags or, for server libraries,
from the server.

### Library Folders

When Tributary first indexes a library folder, it writes a small hidden file named
`.tributary-root-id` at the top of that folder. The file lets Tributary recognize the same folder
after a remount or a reauthorization, and tell an unplugged or replaced drive apart from a folder
that is really empty, so it doesn't forget your ratings, play counts, and playlist entries by
mistake. Leave the file in place and don't copy it into another library folder. If it is removed
or replaced, Tributary asks before trusting that folder's contents again. On Android the file is in
Tributary's own folder instead, because apps can't create it beside your music.

A folder that Tributary cannot write to, and that has no `.tributary-root-id` yet (for example a
read-only network share), can't be added: its tracks don't appear in the library. Add it once
from a writable mount so the file can be created; after that, read-only access is enough.

Renaming or moving a file inside a library folder keeps its play count, rating, and playlist
entries when Tributary sees the rename while it is running on Linux or Windows. On macOS, and for
changes made while Tributary is closed, a renamed file is treated as a new track.

On Linux and other Unix systems a file name can contain bytes that aren't valid UTF-8, such as
Latin-1 names copied from an older system. Tributary stores every name exactly as it is on disk,
so these files are indexed, played, renamed and tag-edited like any other, XSPF playlists
export and import them losslessly, and a Rhythmbox profile's ratings, play counts and playlists
import for them too. An imported entry for such a file that isn't in the library yet
links to exactly that file once it is. The track list shows the invalid bytes as `�`, so two
such names can look the same there while staying separate tracks.

Earlier versions stored these names only approximately. When you upgrade, a track stored that way
is kept with its rating, play count, history and playlist entries, but it can't be played and
leaves the library list, because Tributary can't tell which file it meant; its playlist entries
show as unavailable. The file itself is indexed again as a new track. After its first scan each
time it starts, Tributary says how many such tracks it keeps.

### Browsing Removable Media

Mounted USB drives and other removable media appear under a **Devices** heading in the sidebar
while they are attached. Tributary uses GIO's volume monitor, listing mounts the platform reports
as removable or ejectable and following mount, change, and unmount events live. That metadata is
optional, so a non-removable or network mount can occasionally appear too. Selecting a device
shows its scanned tracks; the scan stays on the device's own filesystem and does not follow links.
To stop listing and scanning mounted volumes altogether, such as a network share mounted on your
computer, turn off **Preferences → Devices → Scan Mounted Devices**.

Tributary does not mount or eject volumes, and MTP-only devices are not supported. In the Flatpak,
file access for the automatic Devices entries is limited to `/media`, `/run/media`, and `/mnt`; a
device mounted elsewhere can still be listed but cannot be scanned, played, or copied to (see
[Flatpak (Linux)](#flatpak-linux)).

### Copying Music to a Device

Right-click selected tracks, or a playlist in the sidebar, and choose a device under **Copy to
Device**. Only writable devices from the **Devices** list are offered, so the entry is hidden
when none is mounted. Tracks are copied to `Music/<Album Artist or Artist>/<Album>/<NN Title>.<ext>` on the
device, with names adjusted for FAT and exFAT. A file already there with the same size is
skipped, so copying the same playlist again only adds what is missing. Copying a playlist also
writes `Music/Playlists/<Playlist>.m3u8`, listing the copied tracks by relative path.

Tributary checks the free space first and copies nothing if the tracks will not fit. A toast shows
progress with a **Cancel** button; cancelling keeps the tracks that finished and removes only the
unfinished file. Streamed tracks from servers and radio stations cannot be copied.

This works with USB drives, SD cards, music players, and phones that mount as USB storage. Phones
that connect only over MTP, as most Android phones do, are not supported: the Devices list
includes only mounts with a native filesystem path, which leaves out GVfs `mtp://` mounts.
Copying does not start automatically when a device is plugged in.

### Connecting to Remote Servers

Remote servers are discovered automatically via mDNS (DAAP, Subsonic, Plex) and UDP broadcast (Jellyfin). Discovered servers appear in the sidebar — click one to connect. Password-protected DAAP shares show a lock icon; passwordless shares connect with a single click.

To manually add a server, click the **+** button in the sidebar toolbar and enter the server type (Subsonic, Jellyfin, or Plex), URL, and credentials. Manually-added servers are persisted across launches. Credentials are never written to `servers.json` or any other file: by default you enter them in the UI each time. If you tick **Remember password** when adding a server or signing in to it, Tributary keeps what that server needs in your operating system's keyring (Secret Service on Linux, Keychain on macOS, Credential Manager on Windows) and signs in without asking next time. Jellyfin and Plex keep a revocable token, not your password. Right-click a saved server and choose **Forget Saved Password** to delete it; removing the server deletes it too. Without a keyring, Tributary asks each time. See [remembered server credentials](docs/server-credentials.md).

### Downloading Remote Tracks

Select tracks from a Subsonic, Jellyfin, Plex, or DAAP server (or server tracks in a playlist),
right-click, and choose **Download**. Each track is saved as
`<Album Artist>/<Album>/<NN Title>.<ext>` in a **Tributary Downloads** folder inside your music
folder; choose another folder under **Downloads** in Preferences. Two tracks download at a time,
a notification shows progress with a **Cancel** button, and a summary reports how many tracks were
downloaded, skipped because the file already exists, or failed. Subsonic downloads use the
server's original-file download, so the account needs download permission there; when a server
refuses, a second notice says so. Jellyfin, Plex, and DAAP tracks are fetched as the original file.

The download folder is part of your library. When a library folder already contains it (the
default when your library is your music folder), finished files appear right away. Otherwise
Tributary adds the download folder as a library folder after the first download, and it is
scanned from the next start.

A download is an ordinary local copy: it appears in the local library next to the server's track
rather than replacing it, and playing the server's row still streams from the server. Tributary
does not delete downloads or limit the folder's size.

### Internet Radio

The **Internet Radio** entries in the sidebar list stations from the public
[Radio-Browser](https://www.radio-browser.info/) directory. **Stations Near Me** needs your
approximate location, so Tributary asks before its first use. When you allow it, Tributary asks
ipapi.co for your location, falling back to ipwho.is and then freeipapi.com if a service does not
answer; every service it contacts receives your public IP address. The approximate coordinates,
country, and region that come back are sent to Radio-Browser to find nearby stations. Choosing
**No Thanks** is remembered, while closing the prompt asks again next time. You can turn the
location lookup on or off at any time under **Privacy** in Preferences.

**My Stations** keeps stations you add yourself. Click **+** beside it, or right-click it and
choose **Add Station…**, then enter a name and the station's address. The address can be the
stream itself or a station playlist ending in `.pls`, `.m3u`, `.m3u8`, `.xspf` or `.asx`; it
must start with `http://` or `https://` and can't contain a user name or password. Right-click
a saved station to edit it or remove it; removing a station that is playing or queued stops
playback. Tributary contacts the address only when you play the station. It reads a playlist
file (up to 64 KiB) to find the stream, plays the first entry that is a web address, and doesn't
follow a playlist that names another playlist. A playlist from the internet can't send playback
to an address on your own network. Stations are saved in `radio_stations.json` in Tributary's data
folder. The [design note](docs/custom-radio-stations.md) has the details.

### Searching Your Library

Use the **search bar** above the browser panes to filter tracks in real-time. The search matches across title, artist, album, and genre simultaneously, and composes with any active browser pane selections. Clear the search by clicking the ✕ button or pressing Escape.

### Editing Song Metadata

Right-click any local track, or a track on a removable drive, and select **Properties…** to view
and edit its metadata. The Properties dialog supports:

- **Single-track editing** — Title, Artist, Album, Genre, Composer, Year, Track #, Disc # (plus
  read-only Format, Bitrate, Sample Rate, Duration, and File Path)
- **Batch editing** — Select multiple tracks, then right-click → Properties. Only batch-appropriate fields are shown (Artist, Album, Genre, Composer, Year, Disc #). Fields with mixed values display "Mixed" as a placeholder; only fields you explicitly change are written.
- **MusicBrainz Lookup** — In single-track mode, click "MusicBrainz Lookup" to search by title + artist. Results populate the form but are **not** saved automatically — you must click Save.

All edits require an explicit **Save** click. Cancel discards all changes. Before enabling
editing, Tributary checks that every selected file is readable and that its folder allows creating
and replacing files, since saves replace the file by rename; a read-only device is explained up
front. Saves are written to a temporary sibling file and atomically replace the original, so a
failed write leaves the track untouched. Supported formats: MP3 (ID3v2), M4A/AAC, OGG (Vorbis, or Opus saved as `.ogg`),
and FLAC.

### Track Ratings

The Rating column shows a whole-number 1–100 value. Click a local track's rating to open the
editor, choose a value, and select **Apply**, or **Clear** to return it to Unrated. Ratings from
Subsonic, Jellyfin, and Plex are displayed read-only; DAAP and removable rows show Unavailable,
and radio stations have no Rating column. Sorting by Rating keeps rated rows first in either
direction, and smart-playlist rules can
compare ratings (**is**, **is not**, **greater than**, **less than**, **in range**, **is rated**,
**is unrated**). See the [rating contract](docs/ratings.md) for the details.

### Playlists

Tributary supports regular and smart playlists:

- **Regular playlists** — Right-click the Playlists header in the sidebar to create one. Add
  tracks by right-clicking a selection, or by dragging it onto the playlist in the sidebar.
  Playlists can mix local tracks with tracks from connected Subsonic, Jellyfin, Plex, and DAAP
  servers; a remote entry stores the track's identity and a non-authoritative metadata
  fingerprint, never a URL or credential. When a server is disconnected its entries stay in place
  as unavailable rows that you can keep or remove. Radio stations, removable media, and files
  opened from the OS cannot be added.
- **Smart playlists** — iTunes-style rules engine with filterable metadata fields,
  text/numeric/date operators, sorting, and result limiting. Smart playlists query the local
  library and are evaluated whenever they are opened or exported. Create them via the sidebar
  context menu.
- **Server playlists** — **Server Playlists…** on the Playlists header browses the playlists on a
  connected Subsonic server. **Import Copy** creates an ordinary editable playlist; **Keep
  Synced** creates a read-only mirror that refreshes when the server reconnects or when you choose
  **Sync Now**; Tributary never polls the server in the background. Selecting a mirror shows its
  status and the recovery actions that apply: **Sync Now**, **Retry**, **Replace Local with
  Server**, **Unlink**, and **Remove Local Copy**. Tributary never modifies playlists on the
  server. See the [Subsonic pull-sync contract](docs/subsonic-playlist-sync.md).

#### Importing and exporting playlists

Tributary reads and writes [XSPF version 1](https://www.xspf.org/spec) (`.xspf`) only. Right-click a
playlist to export it, or use **Import Playlist…** on the Playlists header.

On import, each track is matched against the local library by exact `file:` path first, then by
title + artist (and album when supplied), compared exactly after trimming whitespace and ignoring
case. If the entry carries a duration, only library tracks within five seconds of it qualify and
the nearest one must be unique; without a duration, the metadata match itself must be unique.
Unmatched entries are kept in playlist order and become playable if a matching track appears
later. The whole import commits in one transaction and the completion dialog reports matched,
unmatched, and failed counts.

Export writes to a temporary file and atomically replaces the destination. Tributary exports
only resolved local tracks, so a playlist that contains remote or still-unmatched entries is
refused as a whole rather than silently exporting a subset. Ratings are not part of the
interchange in either direction.

Apple Music/iTunes XML, Google Takeout CSV, and M3U are not accepted directly. To convert an Apple
export, map each track's `Location`, `Name`, `Artist`, `Album`, and `Total Time` to the XSPF
`location`, `title`, `creator`, `album`, and `duration` elements (both use milliseconds). Takeout
data usually lacks local paths and verified artist tags, so fill those in before converting; a list
of video IDs or watch URLs is not enough to match a local library.

### Importing from Rhythmbox

Open **Preferences → Import** and choose **Import from Rhythmbox…**, then select the Rhythmbox
profile folder containing `rhythmdb.xml` (and `playlists.xml` when present). The preview shows
what will be imported before anything is written. Ratings and play counts are enabled by default;
last-played timestamps and overwriting an existing Tributary rating are explicit choices, and an
optional root remap handles a library that has moved.

Tracks are matched by exact file path only — never by title or a similar filename — and the
preview reports whatever cannot be represented, listing up to 100 details per category with a
count of the rest. Static playlists keep their order and duplicates; automatic playlists are
imported only when their rules can be reproduced exactly. The import is one atomic transaction,
and repeating it with an unchanged profile and the same choices is a no-op. See the [Rhythmbox
migration contract](docs/rhythmbox-migration.md).

### Audio Outputs

The output selector in the header bar switches playback between the local GStreamer output,
MPD outputs, and discovered Chromecast devices. Use **Add Output** to add an MPD server.

MPD's pause, stop, repeat, random, single, and consume commands apply to the whole partition, so
Tributary only plays through an MPD output after you confirm that it has exclusive control of that
partition. Do not point another client or another Tributary instance at the same partition while
it is in use. Outputs saved by an older release have no confirmation and refuse to play until you
re-add the same host and port with the exclusive-control box checked; the existing entry is
upgraded in place. If that output is currently selected, select its row again so the confirmed
mode takes effect.

Chromecast devices fetch audio by connecting back to Tributary, on a port it picks each time. If
your firewall blocks incoming connections, turn on **Use a Fixed Port** under Chromecast in
Preferences and allow that port from your local network. With firewalld, for example:

```bash
sudo firewall-cmd --permanent --zone=<your-lan-zone> --add-port=8090/tcp
sudo firewall-cmd --reload
```

If the port is busy when casting starts, Tributary logs a warning and uses a free port instead,
which the firewall will block. Pick a port nothing else uses and allow that one. A port change
takes effect the next time you switch to a Chromecast device from another output.

The volume slider is shared across outputs that support application volume; MPD keeps its own
volume. Packaged Windows and macOS builds follow changes to the system default audio device.

### Playback Controls

- **Play/Pause** — click the circular play button, or double-click any track in the tracklist
- **Next / Previous** — skip buttons and OS media controls behave the same. More than three seconds
  into a track, Previous restarts it; otherwise it moves to the previous track in the queue
- **Shuffle** — randomises the queue without immediately repeating the current track. In shuffle
  mode Previous walks back through the tracks actually played, and Next then retraces that history
  before continuing
- **Repeat** — cycles through Off → All → One
- **Equalizer** — the EQ button after Shuffle, or **Equalizer** in the main menu, opens the
  ten-band equalizer for playback on this computer in its own window. The button stays pressed in
  while the equalizer is on. See the [equalizer design](docs/equalizer.md)
- **Seek** — drag the progress scrubber
- **Volume** — drag the volume slider (cubic perceptual curve)
- **Jump to the playing track** — click the song's title in the header bar, press `Ctrl+J` /
  `Cmd+J`, or choose **Jump to Playing Track** in the main menu to scroll the track list back to
  the playing song and select it. The playing song's row is marked with a play icon (a pause icon
  while paused) and accent-coloured bold text, and screen readers announce it as playing or paused

A local track with a known duration counts as played once half of it has been heard (capped at
four minutes); tracks with no known duration use a more conservative rule described in the
[playback-history contract](docs/playback-history.md). Play counts and last-played times feed the
**Recently Played** and **Top 25 Most Played** smart playlists, which refresh without restarting
Tributary. Remote, radio, and removable tracks are not counted.

### Background Playback

Turn on **Show in System Tray** (**Show in Menu Bar** on macOS) under **Background Playback** in
Preferences, and Tributary shows an icon there. Closing the window then hides it, and the music
keeps playing. Click the icon (on macOS, choose **Show Tributary** from its menu), or launch
Tributary again, to bring the window back. The icon's menu also has **Play/Pause**, **Previous**,
**Next** and **Quit Tributary**. To quit, use that menu, **Quit** in the main menu, `Ctrl+Q` /
`Cmd+Q`, or your desktop's media controls. The switch is off by default, and while it's off
closing the window quits Tributary, as before.

- **Linux** — the icon needs a desktop that shows tray icons (StatusNotifierItem), such as KDE
  Plasma, Cinnamon or Xfce. GNOME needs the
  [AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/).
  Without one the switch says so, and closing the window still quits; if the tray goes away while
  the window is hidden, the window comes back.
- **Windows** — the icon is in the notification area. Windows may tuck it into the overflow
  menu by the clock; drag it out to keep it in view.
- **macOS** — the icon is a music note in the menu bar. The Dock icon stays while Tributary runs.
- **Android** — there's no switch: Tributary already keeps playing in the background.

[Background playback](docs/background-playback.md) explains how it works on each platform.

### Keyboard Shortcuts

| Shortcut | Action |
|----------|--------|
| `Ctrl+F` / `Cmd+F` | Focus search bar |
| `Ctrl+J` / `Cmd+J` | Jump to the playing track |
| `Escape` | Clear the search |
| `Shift+F10` / `Menu` | Open the tracklist context menu (on a Mac laptop, `Shift+fn+F10`) |
| Control-click (macOS) | Open the context menu of a track or a sidebar item |
| `Ctrl+,` / `Cmd+,` | Open Preferences |
| `Ctrl+W` / `Cmd+W` | Close the window, or the dialog in front of it |
| `Cmd+M` (macOS) | Minimize the window |
| `Ctrl+Q` / `Cmd+Q` | Quit |

### Preferences

Open **Preferences** from the hamburger menu (☰), or with `Ctrl+,` / `Cmd+,`, to:
- Change the local music library folders (supports multiple directories). On Linux and macOS a
  folder may be a symbolic link to another location; its tracks keep the path you added. Symbolic
  links inside a library folder are not followed. Removing a folder forgets its tracks, with their
  play counts and ratings, at the next start; playlists keep those entries as unmatched items.
- Reauthorize a library folder
- Choose the folder that downloaded tracks are saved to (see [Downloading Remote Tracks](#downloading-remote-tracks))
- Toggle browser panes (Genre, Artist, Album, Folder) and choose the Album pane's artwork size
- Show/hide tracklist columns, or reset their visibility, order, and widths to the defaults
- Turn the location lookup for Stations Near Me on or off (see [Internet Radio](#internet-radio))
- Keep playing after closing the window (see [Background Playback](#background-playback))
- Import ratings, play counts, and playlists from Rhythmbox (see
  [Importing from Rhythmbox](#importing-from-rhythmbox))

---

## AirPlay roadmap

Legacy RAOP receivers are discovered today, but Tributary's AirPlay 1 path is only an integration
seam for a GStreamer element named `raopsink`. Current official GStreamer, Homebrew, and MSYS2
packages do not ship that element, so AirPlay receivers appear in the output selector only when a
`raopsink`-capable GStreamer is installed; otherwise they are hidden rather than listed and failing
on play. AirPlay 2 receivers (HomePod, recent Apple TVs, and AirPlay-2-certified third-party
speakers) advertise via `_airplay._tcp.local.` and are also detected, but remain filtered out
because AirPlay 2 needs a different sender protocol stack. Both paths need a maintained sender
implementation and real-device validation.

Meanwhile, route Tributary's local output ("My Computer") to an AirPlay receiver through the OS:

- **Linux:** enable RAOP discovery in PipeWire (`libpipewire-module-raop-discover`) or PulseAudio
  (`module-raop-discover`). AirPlay receivers then appear as system sinks; select one as the output
  device and the local output plays to it.
- **macOS:** choose the AirPlay device as the system sound output (Control Center or System
  Settings → Sound). The local output follows the system default device.

Sender-side AirPlay 2 support requires, at minimum:

1. **A pairing/handshake step** to establish an authenticated session with the receiver before any audio is sent.
2. **An encrypted control channel** carrying the post-handshake messaging.
3. **An audio streaming path** delivering encoded audio in the format and timing the receiver expects.
4. **Multi-device clock sync** — only relevant if multi-room playback is in scope.

Each of these has specifics (key exchange algorithms, audio codec, RTSP/HTTP verbs, timing
format) that need to be confirmed against current AirPlay 2 reverse-engineering work before any
concrete dependency or implementation can be committed. This README intentionally does not
enumerate those details — they belong in a design doc once an implementation path is chosen.

Likely paths forward (each to be evaluated when the work begins):

- **Subprocess delegation** to a maintained external tool. Cheaper to integrate, but adds a runtime dependency outside the single-binary distribution model.
- **A pure-Rust sender implementation**, either in-tree or as a contributed `gst-plugins-rs`
  element. Higher engineering cost; cleanest distribution story.
- **Wait for an upstream component** to mature to the point that one of the above becomes obviously preferable.

The hook for whichever path is chosen is `service_type: "airplay2"` in [`src/discovery.rs`](src/discovery.rs); today that branch is dropped by [`src/ui/discovery_handler.rs`](src/ui/discovery_handler.rs), and that's where AirPlay 2 sender support will plug in.

---

## License

Tributary is licensed under the [GNU General Public License v3.0 or later](LICENSE).
