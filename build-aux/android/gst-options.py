#!/usr/bin/env python3
"""Print the Meson options that limit GStreamer to what Tributary plays.

GStreamer turns on every plugin it can find, and on Android that pulls in
libraries that don't build. Meson can't change that default for one
subproject, so name every feature.

usage: gst-options.py <GStreamer source>"""
import re
import sys

ALLOW = {
    "gst-plugins-base": {"playback", "typefind", "audioconvert", "audioresample", "volume",
                         "app", "ogg", "opus", "vorbis", "tremor", "gio", "gio-typefinder",
                         "audiotestsrc", "pbtypes", "rawparse", "tcp",
                         # androidmedia (MediaCodec: MP3, AAC) won't configure without GstGL.
                         "gl"},
    "gst-plugins-good": {"equalizer", "level", "flac", "soup", "isomp4", "audioparsers",
                         "wavparse", "wavenc", "apetag", "id3demux", "icydemux", "autodetect",
                         "audiofx", "replaygain", "debugutils"},
    "gst-plugins-bad": {"opensles", "androidmedia", "gl"},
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
