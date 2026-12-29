#!/usr/bin/env python3
"""Write the Flathub submission manifest for one release tag.

The manifest in this directory builds the local working tree (a `type: dir`
source) so CI and developers can test uncommitted changes. Flathub builds
from a published source instead, so this script takes the manifest *as it
was at the release tag*, replaces the directory source with a git source
pinned to that tag and its commit, and writes it next to the Cargo sources
generated from the tag's own Cargo.lock:

    build-aux/flatpak/make-flathub-manifest.py v0.9.0 ../flathub-tributary

The output directory then holds exactly what the flathub/flathub submission
(or the app's Flathub repository, after acceptance) needs:
`io.github.jm2.tributary.yml` and `cargo-sources.json`. See docs/flathub.md.
"""

from __future__ import annotations

import argparse
import pathlib
import re
import subprocess
import sys
import tempfile

APP_ID = "io.github.jm2.tributary"
REPOSITORY_URL = "https://github.com/jm2/tributary.git"
MANIFEST_PATH = f"build-aux/flatpak/{APP_ID}.yml"
SCRIPT_DIR = pathlib.Path(__file__).resolve().parent
REPO_ROOT = SCRIPT_DIR.parent.parent
TAG_PATTERN = re.compile(r"^v\d+\.\d+\.\d+$")

DIR_ITEM = re.compile(r"(?P<indent> +)- type: dir\n")


def find_dir_sources(manifest: str) -> list[tuple[int, int, str]]:
    """Find each working-tree source as (start, end, indent).

    A source runs from its `- type: dir` line to the line before the next
    item at its indentation (`- cargo-sources.json`). Every line between
    must be indented deeper or be a comment; anything else, or no following
    item, means the manifest's layout changed and nothing is found.
    """
    lines = manifest.splitlines(keepends=True)
    offsets = [0]
    for line in lines:
        offsets.append(offsets[-1] + len(line))
    found = []
    index = 0
    while index < len(lines):
        item = DIR_ITEM.fullmatch(lines[index])
        if item is None:
            index += 1
            continue
        indent = item.group("indent")
        end = None
        for following in range(index + 1, len(lines)):
            line = lines[following]
            if line.startswith(f"{indent}- "):
                end = following
                break
            if not line.endswith("\n"):
                break
            if not (line.startswith(f"{indent} ") or line.lstrip(" ").startswith("#")):
                break
        if end is None:
            index += 1
            continue
        found.append((offsets[index], offsets[end], indent))
        index = end
    return found


def git(*args: str) -> str:
    result = subprocess.run(
        ["git", "-C", str(REPO_ROOT), *args],
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout


def pinned_manifest(manifest: str, tag: str, commit: str) -> str:
    """Return `manifest` with its single `type: dir` source pinned to git."""
    matches = find_dir_sources(manifest)
    if len(matches) != 1:
        raise ValueError(f"expected exactly one `type: dir` source, found {len(matches)}")
    start, end, indent = matches[0]
    inner = indent + "  "
    git_source = (
        f"{indent}- type: git\n"
        f"{inner}url: {REPOSITORY_URL}\n"
        f"{inner}tag: {tag}\n"
        f"{inner}commit: {commit}\n"
        # Flathub's external data checker proposes the next release tag.
        f"{inner}x-checker-data:\n"
        f"{inner}  type: git\n"
        f"{inner}  tag-pattern: ^v([\\d.]+)$\n"
    )
    return manifest[:start] + git_source + manifest[end:]


def validate(manifest: str, tag: str, commit: str) -> None:
    """Check the result structurally when PyYAML is available."""
    try:
        import yaml  # type: ignore[import-untyped]
    except ImportError:
        print("PyYAML is not installed; skipping the structural check", file=sys.stderr)
        return
    document = yaml.safe_load(manifest)
    if document.get("app-id") != APP_ID:
        raise ValueError("the manifest's app-id changed")
    sources = [
        source
        for module in document.get("modules", [])
        if isinstance(module, dict)
        for source in module.get("sources", [])
    ]
    dir_sources = [s for s in sources if isinstance(s, dict) and s.get("type") == "dir"]
    git_sources = [s for s in sources if isinstance(s, dict) and s.get("type") == "git"]
    if dir_sources:
        raise ValueError("a `type: dir` source remains")
    if len(git_sources) != 1:
        raise ValueError(f"expected one git source, found {len(git_sources)}")
    source = git_sources[0]
    if (source.get("url"), source.get("tag"), source.get("commit")) != (
        REPOSITORY_URL,
        tag,
        commit,
    ):
        raise ValueError("the git source is not pinned to the requested tag and commit")
    if "cargo-sources.json" not in sources:
        raise ValueError("the manifest no longer lists cargo-sources.json")


def main() -> int:
    # `python -OO` strips docstrings, leaving `__doc__` as None.
    parser = argparse.ArgumentParser(description=(__doc__ or "").split("\n\n")[0])
    parser.add_argument("tag", help="release tag, for example v0.9.0")
    parser.add_argument("output", type=pathlib.Path, help="directory to write into")
    parser.add_argument(
        "--skip-cargo-sources",
        action="store_true",
        help="write only the manifest (cargo-sources.json needs the generator's Python packages)",
    )
    args = parser.parse_args()

    if not TAG_PATTERN.match(args.tag):
        parser.error("the tag must look like v1.2.3")
    try:
        commit = git("rev-parse", "--verify", "--end-of-options", f"{args.tag}^{{commit}}").strip()
        manifest = git("show", f"{args.tag}:{MANIFEST_PATH}")
        cargo_lock = git("show", f"{args.tag}:Cargo.lock")
    except subprocess.CalledProcessError as error:
        print(f"git: {error.stderr.strip() or error}", file=sys.stderr)
        print(f"Is {args.tag} fetched (git fetch origin tag {args.tag})?", file=sys.stderr)
        return 1

    result = pinned_manifest(manifest, args.tag, commit)
    validate(result, args.tag, commit)

    args.output.mkdir(parents=True, exist_ok=True)
    manifest_out = args.output / f"{APP_ID}.yml"
    manifest_out.write_text(result, encoding="utf-8")
    print(f"Wrote {manifest_out} for {args.tag} ({commit})")

    if args.skip_cargo_sources:
        return 0
    with tempfile.TemporaryDirectory() as scratch:
        lock = pathlib.Path(scratch) / "Cargo.lock"
        lock.write_text(cargo_lock, encoding="utf-8")
        subprocess.run(
            [
                "bash",
                str(SCRIPT_DIR / "generate-cargo-sources.sh"),
                str(lock),
                str(args.output / "cargo-sources.json"),
            ],
            check=True,
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
