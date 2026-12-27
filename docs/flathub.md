# Publishing on Flathub

Tracking issue: [#266](https://github.com/jm2/tributary/issues/266).

The repository already meets Flathub's structural requirements:

- the application ID `io.github.jm2.tributary` matches the GitHub home;
- the AppStream metainfo passes `appstreamcli validate --pedantic` (CI runs the non-pedantic check);
- the metainfo has a release history, screenshots, a developer ID, an OARS rating and brand colours;
- the manifest builds offline from vendored Cargo sources.

What remains is the submission itself, which needs the maintainer's Flathub and GitHub accounts.

## Making the submission manifest

`build-aux/flatpak/io.github.jm2.tributary.yml` builds the local working tree (a `type: dir`
source) so CI can test uncommitted changes. Flathub needs a published source, so generate the
submission files from a release tag:

```sh
git fetch origin tag v0.9.0
python3 -m venv .venv-flatpak
.venv-flatpak/bin/pip install --requirement build-aux/flatpak/generator-requirements.txt
PATH="$PWD/.venv-flatpak/bin:$PATH" build-aux/flatpak/make-flathub-manifest.py v0.9.0 ../flathub-tributary
```

The script takes the manifest as it was at the tag. It replaces the directory source with a git
source pinned to the tag and its commit, plus `x-checker-data`, so Flathub's checker proposes later
tags. It also writes `cargo-sources.json` from the tag's own `Cargo.lock`. The output directory then
holds `io.github.jm2.tributary.yml` and `cargo-sources.json`.

## Submitting

1. Before submitting, build and lint the generated manifest locally with Flathub's tools
   (`flatpak run org.flatpak.Builder --force-clean --sandbox --user --install-deps-from=flathub
   --ccache --mirror-screenshots-url=https://dl.flathub.org/media/ --repo=repo builddir
   io.github.jm2.tributary.yml`, then `flatpak run --command=flatpak-builder-lint org.flatpak.Builder
   manifest io.github.jm2.tributary.yml` and `... repo repo`).
2. Fork `flathub/flathub`, branch from its `new-pr` branch, add the two generated files, and open a
   pull request against `new-pr` titled "Add io.github.jm2.tributary".
3. Answer the review (see the permission notes below). After acceptance Flathub creates
   `flathub/io.github.jm2.tributary`; later releases are pull requests there, usually opened by
   the external data checker.
4. Optionally verify the app on Flathub by proving ownership of the `jm2` GitHub account.

Then run the V2 Flatpak checks in [`task.md`](task.md) against the Flathub build.

## Permission notes for reviewers

Each `finish-args` entry and why Tributary needs it:

| Permission | Why |
| --- | --- |
| `--socket=wayland`, `--socket=fallback-x11`, `--share=ipc`, `--device=dri` | Display and GPU rendering; `--device=all` is deliberately not requested. |
| `--socket=pulseaudio` | Audio output. |
| `--share=network` | Music servers (Subsonic, Jellyfin, Plex, DAAP), internet radio, Chromecast and MPD outputs, mDNS discovery. |
| `--filesystem=xdg-music:rw` | The default library. Other library folders are granted through the file chooser portal, so no broad home access is requested. `rw` is needed for tag editing. |
| `--filesystem=/media:rw`, `/run/media:rw`, `/mnt:rw` | Removable drives and network shares mounted by the host: they are browsed as sources, and Copy to Device and tag editing write to them. These are the conventional mount roots Flatpak documents for this. |
| `--talk-name=org.gtk.vfs.*` | GIO's volume monitor, which lists mounted drives. File access itself uses the mount paths above, not GVfs. |
| `--talk-name=org.freedesktop.secrets` | Credentials kept in the desktop keyring (Secret Service). Tributary fails closed when the service is absent, locked or denied, and never falls back to files. |
| `--own-name=org.mpris.MediaPlayer2.tributary` | MPRIS media controls and media keys. |
| `--talk-name=org.kde.StatusNotifierWatcher` | The tray icon, which is off unless the user turns on **Show in System Tray**. The icon registers under Tributary's unique bus name, so no `org.kde.StatusNotifierItem-*` name is owned. See [background-playback.md](background-playback.md). |
| `--filesystem=xdg-data/themes:ro`, `xdg-data/icons:ro` | Follow the user's GTK theme and icons. |

Last.fm scrobbling needs application credentials injected at build time. A Flathub build has
none, so it reports Last.fm as unavailable in that build.
