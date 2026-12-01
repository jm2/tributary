#!/usr/bin/env python3
"""Track the security-relevant libraries inside Tributary's Windows and macOS bundles.

The Windows packages bundle MSYS2's libraries and the macOS .dmg Homebrew's: GStreamer
and its plugins, FFmpeg (gst-libav), the audio codec libraries, libsoup and the image
parsers GTK uses for artwork. Neither gets a distribution's security updates: a fix
reaches users only when Tributary is rebuilt and released
(docs/release-component-policy.md). The Flatpak takes these libraries from the GNOME
runtime, which Flathub updates, and the .deb, .rpm and Arch packages from the system.
This script compares what MSYS2 and Homebrew offer now with
build-aux/packaging/bundled-versions.txt, the versions recorded at the last release:

  scripts/bundled-versions.py --check   # print the changes (Markdown); exit 3 if any
  scripts/bundled-versions.py --write   # record the current versions (at a release)

Exit status 2: a source couldn't be queried, or didn't list every package (no report
is better than a wrong one, and the baseline is left as it was). MSYS2's versions come
from packages.msys2.org, Homebrew's from formulae.brew.sh.
"""
import argparse
import json
import sys
import urllib.parse
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE = ROOT / "build-aux/packaging/bundled-versions.txt"

# Code that untrusted data reaches: media files and internet streams (GStreamer, its
# plugins in build-aux/packaging/bundled-gstreamer-plugins.txt, FFmpeg and the codec
# libraries they decode with), what a server sends (libsoup with HTTP/2 and Brotli,
# GLib's GIO; libxml2 parses DASH manifests in adaptivedemux2), and artwork (GTK's and
# gdk-pixbuf's image loaders). Not every library in the dependency closure: the
# encoders FFmpeg links, fonts and the toolkit's rendering libraries see only trusted
# input, and the Rust code's own TLS and HTTP stack is cargo audit's job.
MSYS2 = [  # base names; the CLANG64 and CLANGARM64 builds share versions
    "gstreamer", "gst-plugins-base", "gst-plugins-good", "gst-plugins-bad",
    "gst-plugins-ugly", "gst-libav", "ffmpeg",
    "flac", "mpg123", "libvorbis", "libogg", "opus",
    "libsoup3", "nghttp2", "brotli", "libpsl", "glib2", "libxml2",
    "libpng", "libjpeg-turbo", "libtiff", "libwebp", "gdk-pixbuf2", "librsvg",
    "zlib", "bzip2", "xz", "zstd", "gtk4",
]
HOMEBREW = [  # gstreamer is one formula with every plugin; macOS's own zlib, bzip2 and libxml2
    "gstreamer", "ffmpeg",
    "flac", "mpg123", "libvorbis", "libogg", "opus",
    "libsoup", "libnghttp2", "brotli", "libpsl", "glib",
    "libpng", "jpeg-turbo", "libtiff", "webp", "gdk-pixbuf", "librsvg",
    "xz", "zstd", "gtk4",
]


class QueryError(Exception):
    pass


def fetch_json(url):
    # Only the fixed https:// API URLs above; urllib would also open file:// URLs.
    if not url.startswith("https://"):
        raise QueryError(f"{url}: not an https URL")
    headers = {"User-Agent": "tributary-bundled-versions", "Accept": "application/json"}
    try:
        request = urllib.request.Request(url, headers=headers)
        with urllib.request.urlopen(request, timeout=60) as r:  # nosec B310 (https only, checked above)
            return json.load(r)
    except (OSError, ValueError) as e:
        raise QueryError(f"{url}: {e}") from e


def msys2_versions():
    versions = {}
    for name in MSYS2:
        # By the mingw-w64- base name: a plain name can match an MSYS package first.
        q = urllib.parse.urlencode({"query": f"mingw-w64-{name}", "qtype": "pkg"})
        exact = (fetch_json(f"https://packages.msys2.org/api/search?{q}").get("results") or {}).get("exact")
        if exact and exact.get("name") == f"mingw-w64-{name}" and "clang64" in exact.get("repos", []):
            versions[name] = exact["version"]
    return versions


def homebrew_versions():
    versions = {}
    for name in HOMEBREW:
        d = fetch_json(f"https://formulae.brew.sh/api/formula/{urllib.parse.quote(name)}.json")
        try:
            v = d["versions"]["stable"]
        except (KeyError, TypeError) as e:
            raise QueryError(f"Homebrew: no stable version for {name}") from e
        versions[name] = f"{v}_{d['revision']}" if d.get("revision") else v
    return versions


def current():
    """{(source, package): version} for every source."""
    found = {}
    for source, query in (("msys2", msys2_versions), ("homebrew", homebrew_versions)):
        for pkg, ver in query().items():
            found[(source, pkg)] = ver
    return found


def read_baseline():
    rows = {}
    for line in BASELINE.read_text().splitlines():
        if line.strip() and not line.startswith("#"):
            source, pkg, ver = line.split("\t")
            rows[(source, pkg)] = ver
    return rows


SOURCE_NAMES = {
    "msys2": "MSYS2 (Windows)",
    "homebrew": "Homebrew (macOS)",
}


def main():
    ap = argparse.ArgumentParser(
        description="Track the security-relevant libraries inside Tributary's Windows and macOS bundles.")
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--check", action="store_true")
    mode.add_argument("--write", action="store_true")
    args = ap.parse_args()
    try:
        now = current()
    except QueryError as e:
        print(f"bundled-versions: {e}", file=sys.stderr)
        return 2
    expected = {("msys2", p) for p in MSYS2} | {("homebrew", p) for p in HOMEBREW}
    missing = sorted(expected - now.keys())
    if missing:
        # A package a source didn't list can't be compared, and writing the baseline
        # without it would stop tracking it: neither mode goes on.
        print("bundled-versions: not found (renamed or removed? update the lists in "
              "scripts/bundled-versions.py): "
              + ", ".join(f"{p} ({SOURCE_NAMES[s]})" for s, p in missing), file=sys.stderr)
        return 2

    if args.write:
        lines = [
            "# The security-relevant libraries in Tributary's Windows and macOS bundles, as",
            "# their sources offered them at the last release: scripts/bundled-versions.py",
            "# --write records them, and the daily Bundled libraries workflow (--check)",
            "# opens an issue when they move. Source<TAB>package<TAB>version.",
        ]
        lines += [f"{s}\t{p}\t{v}" for (s, p), v in sorted(now.items())]
        BASELINE.write_text("\n".join(lines) + "\n")
        print(f"wrote {BASELINE.relative_to(ROOT)} ({len(now)} packages)")
        return 0

    base = read_baseline()
    changes = [(s, p, base.get((s, p), "(not recorded)"), v)
               for (s, p), v in sorted(now.items())
               if base.get((s, p)) != v]
    if not changes:
        print("No changes since the last release.")
        return 0
    print("| Package | Source | At the last release | Now |")
    print("|---|---|---|---|")
    for s, p, was, ver in changes:
        print(f"| `{p}` | {SOURCE_NAMES[s]} | {was} | {ver} |")
    # Not 1: that is what Python exits with when the script itself fails.
    return 3


if __name__ == "__main__":
    sys.exit(main())
