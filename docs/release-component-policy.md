# Release component policy

Last reviewed: 2026-09-23

Tributary is a music-library application. It does not implement DVD, Blu-ray, DRM-protected-media,
or proprietary content-decryption-module playback, so release artifacts must not contain dedicated
copy-control circumvention components or the unused optical-disc access plugins that can introduce
them transitively.

The Windows and macOS bundles also carry only an allowlisted set of GStreamer audio plugins and
ship third-party license notices for every packaged component; see
[Bundled GStreamer plugins](#bundled-gstreamer-plugins) and
[Third-party notices](#third-party-notices).

This is a conservative release-engineering boundary, not a representation that a filename by
itself determines a component's legal status and not legal advice. Laws, licenses, patents, and
distribution rules vary by jurisdiction. A release owner must still review any new media stack,
codec, protocol, or packaging source on its own facts.

## Denied release components

[`build-aux/packaging/forbidden-bundled-components.txt`](../build-aux/packaging/forbidden-bundled-components.txt)
is the machine-readable, case-insensitive filename-token policy used by every packaging helper.
It covers:

- dedicated CSS, AACS, BD+, and MakeMKV-style optical-disc decryption bridges;
- dedicated DVD access libraries and unused DVD/Blu-ray GStreamer plugins that Tributary does not
  use; these are excluded conservatively even when a particular library does not itself decrypt
  media;
- standalone MakeMKV tooling, the dedicated Debian `libdvd-pkg` installer, and conventional AACS
  key-database artifacts; and
- proprietary browser/video content-decryption modules such as Widevine, PlayReady, or FairPlay;
  and
- the Fraunhofer FDK AAC library and its GStreamer plugin, whose license the FSF lists as
  incompatible with the GPL. Tributary is GPL-3.0-or-later; FFmpeg's native AAC decoder (through
  `libav`) covers AAC playback instead.

The policy intentionally does not deny ordinary audio decoders, container parsers, TLS libraries,
or general-purpose cryptography. Those components support Tributary's normal authorized playback
and transport security and are distinct from a dedicated copy-control bypass facility. Their
licenses and any applicable codec-patent obligations remain a separate distribution review.
VideoLAN states that `libbluray` itself contains no DRM-circumvention tool; MSYS2's ordinary
FFmpeg/libav build links it transitively for Blu-ray access/navigation, so the generic library is
allowed while the unused `gstbluray` playback plugin and the separate AACS/BD+ decrypt libraries
remain denied.

## Enforcement

Packaging fails closed when the policy file is missing, malformed, or empty. Platform helpers then
apply the policy at the boundaries available to them:

- Windows and macOS omit denied GStreamer plugins before native dependency traversal, reject a
  denied dependency discovered during that traversal, and recursively scan the finished portable
  application before archive, installer, signing, or disk-image creation. Windows rejects source
  and destination filesystem reparse points before bundle writes, performs a bounded final import
  pass over every hidden-inclusive DLL/DRV/EXE, accepts the legacy system `.drv` import-module form
  used by current GTK packages without exempting a bundled DRV from inspection, reopens the
  completed ZIP to validate every entry name, and makes installer-only mode repeat both the tree
  and import gates so a stale incremental bundle cannot bypass them. macOS release builds pin the
  repository policy and system inspection tools instead of honoring the helper's test hooks;
  native plugin/dependency source paths and linked
  dependency, rpath, and load-command paths are checked component by component under a fixed ASCII
  locale, and Mach-O magic triggers import inspection even without an executable bit or conventional
  name.
- Native Linux packages contain Tributary's payload rather than copies of distribution-provided
  GStreamer libraries. The helper checks Debian control data and maintainer scripts, RPM strong and
  weak relationships and scriptlets, Arch `.INSTALL` maintainer scripts, every bracket-valued ELF
  dynamic-section reference plus the program interpreter, and each completed `.deb`, `.rpm`, and
  Arch payload. ELF inspection uses GNU `readelf` because the elfutils variant does not resolve all
  filtered-library names, and uses a private, failure-cleaned workspace. The RPM build recipe also
  validates its installed buildroot, and the Arch recipe validates its installed tree even when
  `check()` is skipped. This boundary does not treat the contents of separately resolved
  distribution packages as bundled in Tributary's package and does not attest those repositories.
- Flatpak validation scans the complete application commit: the `/app` payload and its ELF
  dependencies, app-owned exports, and application metadata. The separately delivered, shared
  Freedesktop/GNOME runtime is outside Tributary's bundle and outside that payload claim.

Repository tests pin the shared-policy use and fail-closed placement in all three helpers, including
hostile macOS test-hook values and Windows PowerShell 5.1 parsing. Release jobs run those helpers or
the same validators directly. Windows ZIP, native Linux package, and Flatpak outputs are reopened
and inspected before upload; the macOS app and Windows installer source tree are inspected
immediately before their trusted container tools run.

## Bundled GStreamer plugins

[`build-aux/packaging/bundled-gstreamer-plugins.txt`](../build-aux/packaging/bundled-gstreamer-plugins.txt)
lists the only GStreamer plugins the Windows and macOS bundles may contain. It covers the elements
Tributary and its packaged runtime probe create (`playbin3`, `souphttpsrc`, the equalizer chain,
`identity`/`capsfilter`, and the platform sinks `wasapi2sink`/`directsoundsink` or
`osxaudiosink`), typefinding, internet-radio ICY and HLS handling, and the parsers, demuxers, and
decoders for the supported library formats: MP3, FLAC, AAC/ALAC in M4A, Ogg Vorbis and Opus,
WAV, AIFF, and WMA. Encoders, video, WebRTC, RTMP, SRT, Vulkan, NVCodec, and the remaining
plugins in the packagers' plugin directories are not copied.

Each bundler copies only the listed plugins and then the native dependency closure of those
plugins and the application, so a library that only an omitted plugin needed is not shipped.
Static and import libraries (`.a`, `.dll.a`) are never copied. The Windows bundler removes
unlisted plugins, link-time libraries, and root DLLs left by an older incremental tree before it
copies anything, and the installer deletes the previous plugin directory and root DLLs on upgrade.
Both platforms fail the bundle when the finished plugin directory contains any unlisted member,
before the runtime probe, the ZIP or DMG, and the installer. The Windows bundle also carries GLib's
`gdbus.exe` beside `libgio`, which GLib runs to autolaunch the session bus that
single-instance activation needs; the same gate requires it.

`libav` remains necessary: GStreamer has no native ALAC or WMA decoder. MSYS2 and Homebrew build
FFmpeg as GPL-3.0-or-later with external encoders linked in (x264, x265, SVT-AV1, and libvpx on
both; AOM and rav1e on MSYS2), so those libraries stay in the dependency closure even though no
encoder plugin ships. Removing them would require a decoder-only FFmpeg build, which is a separate
packaging change. FFmpeg's GPL build is compatible with Tributary's license and is covered by the
notices and source offer below.

Adding a plugin to the allowlist is a review-boundary change: record which element needs it and
update this document, the packaging tests, and the changelog together.

The Android APKs carry the same plugins with these differences: Android's own codecs
(`androidmedia`, which brings `opengl` along) replace `mpg123` and `libav`, `opensles` is the audio
output, and `asf` is left out because only `libav` decodes WMA. `build-aux/android/notices.py`
fails the build when the APK's plugins differ from that set or a library is on the denied list.

## Third-party notices

Every Windows and macOS bundle contains `THIRD-PARTY-NOTICES.txt` and a `licenses/` directory
(inside `Contents/Resources` on macOS). The bundlers attribute each copied file to the package
that installed it: the MSYS2 pacman database on Windows, and the Homebrew keg a file resolves into
on macOS. Each entry lists the package, version, declared license (MSYS2 package metadata or the
keg's SPDX SBOM), and source location, and each package's own license files are copied beside
it. `licenses/common/` holds the GNU GPL and LGPL texts, including Tributary's GPL-3.0, for
packages that do not ship their own copy. The notices include a written offer to provide the
complete corresponding source of every GPL- or LGPL-licensed component for at least three years
after the release.

A bundled executable or library that no installed package owns fails the bundle, and the
release-contents gate rejects a bundle without the notices, the GNU texts, or the source offer.
The APKs carry the same notices under `assets/`, with the source address and commit or version of
each library built into them, and of the Java libraries that Gradle adds. `notices.py` fails the
build when Gradle would add a Java library that it doesn't list.

Some MSYS2 packages ship no license file at all (for example libvorbis, libtheora, and libvpx);
their entries say so and point to the exact source package, which contains the upstream license.

## Bundled library updates

The Windows and macOS bundles don't get a distribution's security updates: a fix in a bundled
library reaches users only when Tributary is rebuilt and released.
`build-aux/packaging/bundled-versions.txt` records the versions of the security-relevant
libraries (GStreamer and its plugins, FFmpeg, the audio codec libraries, libsoup, GLib, GTK and
the image parsers; the list and its reasons are in `scripts/bundled-versions.py`) that MSYS2 and
Homebrew offered at the last release. The daily
[Bundled libraries](../.github/workflows/bundled-libraries.yml) workflow compares them with what
those sources offer now and keeps one issue open listing what moved, with a comment whenever the
list changes. When a change fixes a security problem, rebuild and release.

When preparing a release, record the versions the release builds will bundle:
`python3 scripts/bundled-versions.py --write`, committed with the release preparation, so the
check starts again from what shipped. Run it before the release builds, never after: it records
what the sources offer when it runs, so a version published after the builds installed theirs
would be recorded as shipped and never reported. Run before, a version published in between
shows as moved and keeps the issue open, which is the safe direction. `--check` prints what moved
since the recorded versions.

## Review boundary

Any change that weakens the denied list, adds a new bundled media framework/plugin source, enables
optical-disc or DRM-protected-media playback, or adds a content-decryption module requires a dedicated
design and distribution review. Do not add a silent exception to one platform script. Update the
shared policy, this document, tests, and changelog together, with the reason and artifact evidence
recorded in review.

The same review applies to a sender implementation that embeds protocol key material: a key being
public rather than private does not establish that its provenance or distribution is appropriate.
Normal authenticated transport encryption does not require a policy exception.

The 2026-07-20 sender review found that current official GStreamer, Homebrew, and MSYS2 packages do
not ship the `raopsink` element Tributary had described as an AirPlay 1 dependency. GStreamer's
historical, differently named `apexsink` was
[removed after remaining unported](https://github.com/GStreamer/gst-plugins-bad/commit/9b5de053995488d5ddc78c1bf4df651101271d70);
its [legacy implementation](https://github.com/GStreamer/gst-plugins-bad/blob/1.10.4/ext/apexsink/gstapexraop.c)
embedded only an RSA public modulus/exponent used to encrypt a generated outbound session key, not
a private key or DRM-protected-media decryptor. That distinction is useful
provenance evidence, not a legal conclusion and not a maintained sender path. Tributary therefore
does not bundle that legacy implementation and no longer tells users that `gst-plugins-bad`
provides `raopsink`. See the current [GStreamer element index](https://gstreamer.freedesktop.org/documentation/plugins_doc.html),
[MSYS2 package](https://packages.msys2.org/packages/mingw-w64-clang-x86_64-gst-plugins-bad?repo=clang64),
and [Homebrew formula](https://formulae.brew.sh/formula/gstreamer) for the supported dependency
boundary.

The gates detect accidental inclusion under recognizable component filenames and declared native
dependencies; they are not semantic malware scanners and cannot prove the behavior of an
arbitrarily renamed binary. They also do not recursively unpack an innocuously named nested
archive; Tributary's install manifests intentionally introduce no such container. Adding one is a
review-boundary change. Release inputs must therefore continue to come from the pinned or
documented package sources used by the build workflows.

The plugin allowlist is derived from the elements Tributary creates and the formats it supports,
and the packaging tests pin that mapping to the code. It is not yet backed by a per-format
playback matrix on each platform; the packaged runtime probe exercises HTTP FLAC playback only.
Native Linux packages and Flatpak rely on distribution or runtime plugin packages, which may
still contain unused disc-access plugins outside Tributary's own payload; narrowing those
relationships remains a least-privilege follow-up.

The first P2.4 AirPlay sender design investigation is recorded in
[`airplay-sender-design.md`](airplay-sender-design.md). It scopes a maintained RAOP-1
sender selection without yet shipping one; the next implementation record must call this
document back to the review-boundary section above, run the shared-policy containment
pipeline against the bundled artifact, and update the changelog in the same PR. No
sending-path change is in scope until that review record is complete.

## Reference boundary

The conservative classification is informed by the official project descriptions for
[libdvdcss](https://images.videolan.org/developers/libdvdcss.html),
[libbluray](https://www.videolan.org/developers/libbluray.html),
[libaacs](https://images.videolan.org/developers/libaacs.html), and
[libbdplus](https://images.videolan.org/developers/libbdplus.html), together with GStreamer's own
[distribution and licensing guidance](https://gstreamer.freedesktop.org/documentation/frequently-asked-questions/licensing.html).
Those upstream pages make different claims about their projects and do not establish Tributary's
legal obligations. They are provenance for why an audio-only application takes the simpler course
of omitting dedicated decryptors and unused optical-disc playback plugins. Debian's
[`libdvd-pkg` documentation](https://sources.debian.org/data/contrib/libd/libdvd-pkg/1.6.0-1-1/debian/README.Debian)
is the provenance for denying that dedicated installer relationship even when its package name
does not contain `dvdcss`. For U.S. releases, the relevant statutory text is
[17 U.S.C. § 1201](https://uscode.house.gov/view.xhtml?req=%28title%3A17+section%3A1201+edition%3Aprelim%29);
release owners should obtain qualified advice when a future feature changes this boundary.
