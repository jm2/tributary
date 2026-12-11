#!/usr/bin/env python3
"""Check which libraries go into the APK, and write its third-party notices.

usage: notices.py <repository> <build tree> <Meson build folder> <libraries> <assets>

The Windows and macOS bundles do the same; docs/release-component-policy.md has
the rules."""
import json
import re
import shutil
import subprocess
import sys
from configparser import ConfigParser
from pathlib import Path

repo, tree, build, libraries, assets = map(Path, sys.argv[1:])
packaging = repo / "build-aux/packaging"


def entries(name):
    lines = (packaging / name).read_text().splitlines()
    return [line.split() for line in lines if line.strip() and not line.startswith("#")]


# Android's own codecs (androidmedia) replace mpg123 and FFmpeg's AAC. FFmpeg
# isn't built, so there is no ALAC or WMA, and asf would have nothing to decode.
# opengl comes with androidmedia.
plugins = {entry[0] for entry in entries("bundled-gstreamer-plugins.txt") if len(entry) == 1}
plugins = plugins - {"mpg123", "libav", "asf"} | {"androidmedia", "opensles", "opengl"}
names = {library.name for library in libraries.glob("*.so")}
# GStreamer's own libraries end in -1.0.so.
built = {name[6:-3] for name in names if name.startswith("libgst") and not name.endswith("-1.0.so")}
built.discard("reamer-full")
if built != plugins:
    sys.exit(f"GStreamer plugins: missing {sorted(plugins - built)}, unexpected {sorted(built - plugins)}")
denied = [entry[0].lower() for entry in entries("forbidden-bundled-components.txt")]
if bad := [name for name in names if any(token in name.lower() for token in denied)]:
    sys.exit(f"components that docs/release-component-policy.md forbids: {bad}")



# Nothing else watches the versions pinned here, so compare them with the
# Windows and macOS downloads' at the last release.
def project(name):
    """MSYS2's glib2 and libogg are glib and ogg here."""
    return re.sub(r"^lib|\d+$", "", name)


def numbers(version):
    return tuple(map(int, re.findall(r"\d+", version.partition("-")[0])))


other = {}
for _, name, version in entries("bundled-versions.txt"):
    other[project(name)] = max(other.get(project(name), version), version, key=numbers)
info = json.loads((build / "meson-info/intro-projectinfo.json").read_text())
for component in info["subprojects"]:
    newest = other.get(project(component["name"]))
    if newest and numbers(component["version"]) < numbers(newest):
        print(f"::warning::{component['name']} {component['version']} is older than"
              f" the {newest} in the Windows or macOS download")

licenses = assets / "licenses"
shutil.rmtree(licenses, ignore_errors=True)
shutil.copytree(packaging / "licenses", licenses / "common")
shutil.copy(repo / "LICENSE", licenses / "common/GPL-3.0.txt")

notices = (packaging / "THIRD-PARTY-NOTICES.header.txt").read_text()
notices = notices.replace("@PACKAGER@", "Tributary's Android build")
notices = notices.replace("@RECIPES@", "https://github.com/jm2/tributary/tree/main/build-aux/android")


def add(name, source, folder):
    global notices
    files = sorted(file for file in folder.iterdir() if file.is_file() and re.match(
        r"(copying|licen[cs]e|copyright|notice)", file.name, re.I) and file.name != "LICENSE.build")
    # FreeType's license is chosen in LICENSE.TXT, but its text is in docs/.
    files += folder.glob("docs/FTL.TXT")
    for file in files:
        (licenses / name).mkdir(exist_ok=True)
        shutil.copy(file, licenses / name)
    listed = ", ".join(f"licenses/{name}/{file.name}" for file in files) or "none shipped; see its source"
    notices += f"\n{name}\n  Source: {source}\n  License files: {listed}\n"


# Components bring wrap files for their own dependencies.
wraps = {}
for file in (tree / "subprojects").rglob("*.wrap"):
    wrap = ConfigParser(interpolation=None)
    wrap.read(file)
    if wrap.has_section("wrap-file"):
        wraps[wrap["wrap-file"].get("directory", file.stem)] = wrap["wrap-file"]["source_url"]

for folder in sorted((build / "subprojects").iterdir()):
    # Headers alone, or a project that Meson looked at and left out, ship nothing.
    if not any(file.suffix in (".a", ".so") for file in folder.rglob("*")):
        continue
    source = tree / "subprojects" / folder.name
    if folder.name in wraps:
        origin = wraps[folder.name]
    else:
        git = ["git", "-c", "safe.directory=*", "-C", source]
        if subprocess.check_output([*git, "rev-parse", "--show-toplevel"], text=True).strip() != str(source.resolve()):
            sys.exit(f"{folder.name}: no wrap file or git checkout names its source")
        url = subprocess.check_output([*git, "remote", "get-url", "origin"], text=True).strip()
        origin = f"{url}, commit " + subprocess.check_output([*git, "rev-parse", "HEAD"], text=True).strip()
    add(folder.name, origin, source)

add("adwaita-icon-theme", "https://gitlab.gnome.org/GNOME/adwaita-icon-theme",
    Path("/usr/share/licenses/adwaita-icon-theme"))
apache = next(licenses.glob("openssl-*/LICENSE.txt"))
shutil.copy(apache, licenses / "common/Apache-2.0.txt")
for name, source in (
    ("rustls-platform-verifier (Android part)", "https://github.com/rustls/rustls-platform-verifier"),
    ("Kotlin standard library", "https://github.com/JetBrains/kotlin"),
    ("AndroidX Annotation", "https://android.googlesource.com/platform/frameworks/support"),
):
    notices += f"\n{name}\n  Source: {source}\n  License files: licenses/common/Apache-2.0.txt\n"
(assets / "THIRD-PARTY-NOTICES.txt").write_text(notices)
