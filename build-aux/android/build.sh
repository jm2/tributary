#!/usr/bin/env bash
# Build Tributary's Android APK, unsigned, for one processor type.
#
#   build-aux/android/build.sh arm64|x64
#
# writes dist/tributary-android-<type>-unsigned.apk. It needs the Fedora
# packages listed in .github/workflows/android.yml, Rust with the matching
# *-linux-android target, and an Android SDK in $ANDROID_HOME with the NDK below.
# The build tree is target/android/<type>. The script stops rather than reuse
# one that was prepared from other pins or patches.
set -euo pipefail

NDK_VERSION=30.0.16248370
PIXIEWOOD_COMMIT=afb1dd8c1b6194bdc3eb5d52175b97769249d46a  # github.com/sp1ritCS/gtk-android-builder
VERIFIER_VERSION=0.2.0    # must match rustls-platform-verifier-android in Cargo.lock
VERIFIER_SHA256=aa021794230fbc2f0be355999e2cf67398dd563de066a2e17001ffbd0b69101b

case ${1:-} in
  arm64) cpu=aarch64 abi=arm64-v8a ;;
  x64) cpu=x86_64 abi=x86_64 ;;
  *) echo "usage: $0 arm64|x64" >&2; exit 2 ;;
esac
repo=$(cd "$(dirname "$0")/../.." && pwd)
src=$repo/build-aux/android
work=$repo/target/android/$1
export ANDROID_NDK=$ANDROID_HOME/ndk/$NDK_VERSION
[ -d "$ANDROID_NDK" ] || { echo "Android NDK $NDK_VERSION isn't in $ANDROID_HOME/ndk" >&2; exit 1; }
grep -A1 '"rustls-platform-verifier-android"' "$repo/Cargo.lock" | grep -qF "\"$VERIFIER_VERSION\"" \
  || { echo "Cargo.lock's rustls-platform-verifier-android isn't $VERIFIER_VERSION" >&2; exit 1; }
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$repo/Cargo.toml" | head -1)

# Meson ignores new options in an existing tree, the patches go in only when
# it's prepared, and Pixiewood is fetched once. So an existing tree is used only
# with the inputs that it was prepared from.
inputs=$(cd "$src" && {
  echo "$NDK_VERSION $PIXIEWOOD_COMMIT"
  find gst-options.py patches pixiewood.xml subprojects -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum
} | sha256sum)
inputs=${inputs%% *}
stamp=$work/prepared-from.sha256
if [ -e "$work" ] && [ "$(cat "$stamp" 2>/dev/null)" != "$inputs" ]; then
  echo "target/android/$1 was prepared from another Pixiewood commit, NDK, pixiewood.xml," \
    "gst-options.py, subprojects/ or patches/, or its preparation failed." \
    "Delete target/android/$1 and build again." >&2
  exit 1
fi

mkdir -p "$work/app" "$repo/dist"
cd "$work"
pixiewood=$work/pixiewood/pixiewood
if [ ! -x "$pixiewood" ]; then
  git init -q pixiewood
  git -C pixiewood fetch -q --depth 1 https://github.com/sp1ritCS/gtk-android-builder.git "$PIXIEWOOD_COMMIT"
  git -C pixiewood checkout -q FETCH_HEAD
fi

# GTK's Android runtime loads a shared library, so build a copy of the source
# with a library target. The desktop builds have no use for one.
rsync -a --delete --exclude /target --exclude /dist --exclude .git "$repo/" app/
printf '\n[lib]\npath = "src/main.rs"\ncrate-type = ["cdylib"]\n' >> app/Cargo.toml

rsync -a --exclude build.sh "$src/" ./
[ -d subprojects/gstreamer ] || meson subprojects download gstreamer-full
python3 gst-options.py subprojects/gstreamer > gst-options.xml
sed -i -e "s/@VERSION@/$version/" -e "s/@ARCH@/$cpu/" \
  -e '/@GST_OPTIONS@/{r gst-options.xml' -e 'd}' pixiewood.xml

if [ ! -e ".pixiewood/bin-$cpu/build.ninja" ]; then
  # Any Android Studio path will do: it's only for converting SVG icons.
  "$pixiewood" -v prepare --release -s "$ANDROID_HOME" -t "$ANDROID_NDK" -a / pixiewood.xml
  for patch in patches/*.patch; do
    project=${patch#patches/}
    git -C "subprojects/${project%%-*}" apply "$work/$patch"
  done
  echo "$inputs" > "$stamp"
fi
"$pixiewood" -v generate
"$pixiewood" -v build --skip-gradle

# GStreamer's plugins and GLib's TLS module install into subdirectories, but an
# APK only carries libraries at the top.
libraries=.pixiewood/root/lib/$abi
find "$libraries"/gstreamer-1.0 "$libraries"/gio/modules -maxdepth 1 -name '*.so' -exec mv -f -t "$libraries" {} +
rm -rf "$libraries/gstreamer-1.0" "$libraries/gio"

cd .pixiewood/android
install -D "$src/AndroidManifest.xml" app/src/release/AndroidManifest.xml
install -D "$src/data_extraction_rules.xml" app/src/main/res/xml/data_extraction_rules.xml
install -D -t app/src/main/java/io/github/jm2/tributary "$src/PlaybackService.java"
install -D "$repo/data/icons/hicolor/512x512/apps/io.github.jm2.tributary.png" app/src/main/res/drawable-nodpi/tributary.png
# GTK has only about 150 icons built in. Android draws its own pointers.
mkdir -p app/src/main/assets/share/icons/Adwaita
rsync -a --delete --exclude cursors --exclude icon-theme.cache /usr/share/icons/Adwaita/ app/src/main/assets/share/icons/Adwaita/
python3 "$src/notices.py" "$repo" "$work" "$work/.pixiewood/bin-$cpu" "$work/$libraries" app/src/main/assets
verifier=app/libs/rustls-platform-verifier.aar
[ -e "$verifier" ] || curl -fsSL --create-dirs -o "$verifier" "https://github.com/rustls/rustls-platform-verifier/raw/maven-archive/android-release-support/maven/org/rustls/rustls-platform-verifier/$VERIFIER_VERSION/rustls-platform-verifier-$VERIFIER_VERSION.aar"
echo "$VERIFIER_SHA256  $verifier" | sha256sum -c --quiet
cat "$src/build.gradle" >> app/build.gradle  # `generate` rewrote it above
# Maven Central often answers GitHub's shared runner addresses with "429 Too
# Many Requests". Gradle tries each download 3 times within 3 seconds, then
# stops using the repository for the rest of the build. Give it about 4 minutes.
./gradlew --no-daemon -Dorg.gradle.internal.repository.max.tentatives=8 \
  -Dorg.gradle.internal.repository.initial.backoff=2000 assembleRelease
cp "app/build/outputs/apk/release/app-$abi-release-unsigned.apk" "$repo/dist/tributary-android-$1-unsigned.apk"
ls -l "$repo/dist/tributary-android-$1-unsigned.apk"
