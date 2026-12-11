#!/usr/bin/env python3
"""Merge the APKs that build.sh makes for each architecture into one for all.

    merge-apks.py OUTPUT INPUT...

Android installs the native libraries of the device's own architecture from
lib/<abi>/, so the APKs may differ there, and must otherwise be the same.
Pixiewood fills assets/afpr with random bytes on every build (GTK unpacks its
assets again when they change), so that file may differ too. The output is
unsigned and unaligned, like the inputs: zipalign and apksigner come after.
"""

import contextlib
import sys
import zipfile

# A file that may differ between builds of the same sources.
DIFFERS_EACH_BUILD = {"assets/afpr"}


def abi_of(name):
    """The architecture folder of a native library, or None for other files."""
    parts = name.split("/")
    return parts[1] if len(parts) > 2 and parts[0] == "lib" else None


def merge(output, inputs):
    """Check that the inputs differ only in their libraries, and write OUTPUT."""
    with contextlib.ExitStack() as stack:
        apks = [stack.enter_context(zipfile.ZipFile(path)) for path in inputs]
        abis = check(inputs, apks)
        first = apks[0]
        with zipfile.ZipFile(output, "w") as merged:
            for apk in apks:
                for info in apk.infolist():
                    if apk is first or abi_of(info.filename) is not None:
                        # A new entry, so no extra fields from the input carry over.
                        entry = zipfile.ZipInfo(info.filename, date_time=info.date_time)
                        entry.compress_type = info.compress_type
                        merged.writestr(entry, apk.read(info))
    print(f"{output}: {', '.join(abis)}")


def check(inputs, apks):
    """The architecture of each input, or an exit if they can't be merged."""
    first = apks[0]
    shared = {info.filename for info in first.infolist() if abi_of(info.filename) is None}
    abis = []
    for path, apk in zip(inputs, apks):
        names = {info.filename for info in apk.infolist() if abi_of(info.filename) is None}
        if names != shared:
            different = sorted(names ^ shared)
            sys.exit(f"{path} and {inputs[0]} don't have the same files: {different[:5]}")
        for name in sorted(shared - DIFFERS_EACH_BUILD):
            if apk.read(name) != first.read(name):
                sys.exit(f"{name} differs between {path} and {inputs[0]}")
        own = {abi_of(info.filename) for info in apk.infolist()} - {None}
        if len(own) != 1:
            sys.exit(f"{path} must hold the libraries of one architecture, not {sorted(own)}")
        if own & set(abis):
            sys.exit(f"{path} repeats the architecture {own.pop()}")
        abis.extend(own)
    return abis


if __name__ == "__main__":
    if len(sys.argv) < 4:
        sys.exit("usage: " + __doc__.strip().splitlines()[2].strip())
    merge(sys.argv[1], sys.argv[2:])
