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
import tomllib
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
    # Strip MSYS2 (-1) and Homebrew (_2) packaging revisions before comparing.
    return tuple(map(int, re.findall(r"\d+", re.split(r"[-_]", version, maxsplit=1)[0])))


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
commit = subprocess.check_output(["git", "-c", "safe.directory=*", "-C", repo, "rev-parse", "HEAD"], text=True).strip()
notices = notices.replace("@RECIPES@", f"https://github.com/jm2/tributary/tree/{commit}/build-aux/android")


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


# Components bring wrap files for their own dependencies. Meson uses the top
# level's first, so read those last.
wraps = {}
for file in sorted((tree / "subprojects").rglob("*.wrap"), key=lambda file: -len(file.parts)):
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

# The icons come from the build machine's Fedora package.
if not shutil.which("rpm"):
    sys.exit("notices.py reads adwaita-icon-theme's version from rpm: build on Fedora, as android.yml does")
icons = subprocess.check_output(["rpm", "-q", "--qf", "%{VERSION} %{VERSION}-%{RELEASE}", "adwaita-icon-theme"], text=True)
icons, package = icons.split()
add("adwaita-icon-theme", f"https://gitlab.gnome.org/GNOME/adwaita-icon-theme, version {icons}"
    f" (Fedora package adwaita-icon-theme-{package})", Path("/usr/share/licenses/adwaita-icon-theme"))

# What Gradle adds: Pixiewood's dependencies (`generate` has just rewritten its
# build.gradle; build.sh appends ours after this script) and ours.
pixiewood = tree / ".pixiewood/android"
ours = (repo / "build-aux/android/build.gradle").read_text()
declared = sorted(re.findall(r"^\s*implementation\s+(.+?)\s*$",
                             (pixiewood / "app/build.gradle").read_text() + ours, re.M))
kotlin = re.search(r"'org\.jetbrains\.kotlin:kotlin-stdlib:([^']+)'", ours)[1]
expected = sorted([f"'org.jetbrains.kotlin:kotlin-stdlib:{kotlin}'",
                   "files('libs/rustls-platform-verifier.aar')", "libs.androidx.annotation"])
if declared != expected:
    sys.exit(f"Java libraries: expected {expected}, found {declared}; list them in notices.py")
catalog = tomllib.loads((pixiewood / "gradle/libs.versions.toml").read_text())
if catalog["libraries"]["androidx-annotation"] != {
        "group": "androidx.annotation", "name": "annotation", "version": {"ref": "annotation"}}:
    sys.exit("Pixiewood's libs.androidx.annotation changed; update notices.py")
annotation = catalog["versions"]["annotation"]
# kotlin-stdlib's Gradle module metadata (its .module file) asks for this at
# run time. Check it there when moving Kotlin.
jetbrains = {"2.1.0": "13.0"}.get(kotlin) or sys.exit(
    f"Which org.jetbrains:annotations does kotlin-stdlib {kotlin} need? Add it to notices.py")
lock = tomllib.loads((repo / "Cargo.lock").read_text())
verifier = next(package["version"] for package in lock["package"]
                if package["name"] == "rustls-platform-verifier-android")

apache = next(licenses.glob("openssl-*/LICENSE.txt"))
shutil.copy(apache, licenses / "common/Apache-2.0.txt")
for name, source, maven in (
    ("rustls-platform-verifier (Android part)", "https://github.com/rustls/rustls-platform-verifier",
     f"org.rustls:rustls-platform-verifier:{verifier}"),
    ("Kotlin standard library", "https://github.com/JetBrains/kotlin",
     f"org.jetbrains.kotlin:kotlin-stdlib:{kotlin}"),
    ("JetBrains annotations", "https://github.com/JetBrains/intellij-community",
     f"org.jetbrains:annotations:{jetbrains}"),
    ("AndroidX Annotation", "https://android.googlesource.com/platform/frameworks/support",
     f"androidx.annotation:annotation:{annotation}"),
):
    notices += f"\n{name}\n  Source: {source}, Maven package {maven}\n  License files: licenses/common/Apache-2.0.txt\n"
(assets / "THIRD-PARTY-NOTICES.txt").write_text(notices)
