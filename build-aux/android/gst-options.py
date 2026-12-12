#!/usr/bin/env python3
"""Print the Meson options that limit GStreamer to what Tributary plays.

GStreamer turns on every plugin it can find, and on Android that pulls in
libraries that don't build. Meson can't change that default for one
subproject, so name every feature. notices.py checks that the result matches
build-aux/packaging/bundled-gstreamer-plugins.txt.

usage: gst-options.py <GStreamer source>"""
import re
import sys

ALLOW = {
    "gst-plugins-base": {"playback", "typefind", "audioconvert", "audioresample", "volume",
                         "app", "ogg", "opus", "vorbis",
                         # androidmedia (MediaCodec: MP3, AAC) won't configure without GstGL.
                         "gl"},
    "gst-plugins-good": {"equalizer", "level", "flac", "soup", "isomp4", "audioparsers",
                         "wavparse", "apetag", "id3demux", "icydemux", "autodetect",
                         "replaygain", "adaptivedemux2", "matroska"},
    "gst-plugins-bad": {"opensles", "androidmedia", "gl", "aiff", "mpegtsdemux"},
    "gstreamer": set(),
}
# Not plugins: these keep their defaults.
KEEP = {"orc", "nls", "gobject-cast-checks", "glib-asserts", "glib-checks", "extra-checks",
        "glib_debug", "glib_assert", "glib_checks", "glib-debug"}

root = sys.argv[1]
for module, allowed in ALLOW.items():
    text = open(f"{root}/subprojects/{module}/meson.options").read()
    for name in re.findall(r"option\('([^']+)',\s*type\s*:\s*'feature'", text):
        if name in allowed or name in KEEP:
            continue
        print(f"      <option>-D{module}:{name}=disabled</option>")
