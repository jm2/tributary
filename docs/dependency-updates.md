# Dependency update policy

Dependabot proposes updates for Rust crates (the root Cargo workspace), the Rust compiler floor
(`.github/rust-toolchain.toml`), and GitHub Actions, checking each daily. Its security updates
don't wait for that schedule or the cooldown: they open when an advisory is published.

The repository is one Cargo workspace with one `Cargo.lock`. The fuzz harness in `fuzz/` is a
non-default member: plain `cargo build`, `cargo test`, and `cargo clippy` cover only the
application, while cargo-fuzz and `cargo clippy -p tributary-fuzz` build the harness from the
same lock. A Cargo update therefore changes a single lockfile and needs no follow-up repair.
CI's Security Audit runs `cargo audit` against that lock; its advisory exceptions live in
`.cargo/audit.toml`, each with the reason it is inactive and a review date. The daily security
audit (`.github/workflows/security-audit.yml`) runs the same `cargo audit` on `main`, so an
advisory published between pushes fails a scheduled run within a day.

The native libraries bundled into the Windows and macOS packages come from MSYS2 and Homebrew,
not Cargo; the daily Bundled libraries workflow tracks them (see "Bundled library updates" in
`docs/release-component-policy.md`).

Cargo and Actions patch/minor updates are each batched into one group. Cargo majors arrive
individually, except `sea-orm` and `sea-orm-migration`, which always share a group and must keep
matching manifest requirements and locked versions. The `dependabot-automerge.yml` workflow may
enable GitHub's native auto-merge for semver-patch updates only: most core crates are 0.x, where a
minor bump is breaking, and a group that contains any minor bump is reported as a minor update.
Auto-merge waits for the `main` ruleset's required checks (see "Merge gate" in
`docs/refinery-config.md`). Compiler
proposals and updates to the pinned `dtolnay/rust-toolchain` and `dependabot/fetch-metadata`
actions never auto-merge.

A `rust-toolchain` proposal is completed in a trusted worktree with
`python3 scripts/sync_rust_toolchain.py --from-toolchain` followed by `--check`
(`--set X.Y` for a maintainer-initiated bump). This synchronizes the Cargo `rust-version`, the
MSRV and coverage toolchain pins and cache keys, and the README commands, without changing the
pinned action commit; the CI check keeps the stable name `MSRV`. Every
`dtolnay/rust-toolchain@<sha> # master` pin must name the same full commit from that action's
`master` history. A bump is feasible only when the full CI matrix passes.

Every workflow action is pinned to a full commit SHA. Tagged actions carry their release in a
trailing comment (`@<sha> # v7.0.1`), which Dependabot rewrites along with the SHA when it
proposes an update. CI's native jobs install the current `stable` compiler; release builds
install the exact stable release in `release.yml`'s `RUST_RELEASE_TOOLCHAIN`, which is bumped
by hand to a release CI has already exercised. Release and CI `cargo install` commands use
`--locked --version`, and release builds pass `--locked`.

## Held back

Three lockfile entries stay below their newest compatible release. Move them only when the reason
below no longer holds and the full CI matrix, Flatpak included, passes:

- **`cc` at 1.5.1.** `aws-lc-sys` compiles its jitter-entropy source at `-O0` and leaves out the
  optimisation flags in `CFLAGS` for it; that source refuses to compile with optimisations
  (`#error "The CPU Jitter random number generator must not be compiled with optimizations"`).
  With `cc` 1.6.0 and later, the Flatpak SDK's `CFLAGS="-O2 …"` reaches that compile unchanged,
  and the Flatpak build fails. Builds without `CFLAGS` aren't affected.
- **`kstring` at 2.0.2.** `gstreamer` depends on it, and 2.0.3 and later need Rust 1.96, above
  the 1.94 minimum the MSRV check builds with.
- **The gtk-rs crates** (`glib`, `gio`, `gtk4`, `gdk4`, `gsk4`, `pango`, `cairo-rs` and their
  macros) stay on releases whose `-sys` crates build with `system-deps` 7. Newer releases need
  `-sys` crates on `system-deps` 9 and must move together with them, for example `gio` 0.22.11
  doesn't compile against `gio-sys` 0.22.8.

The auto-merge workflow runs on `pull_request` and never checks out pull-request code. It
verifies the actor, author, and repository, re-reads the exact head SHA around changed-file
enumeration and the metadata action, refuses any PR that touches the workflow itself, and
enables auto-merge with an expected-head guard, so a head that moves mid-run fails closed.
That guard binds only when auto-merge is enabled, so a push to a Dependabot PR by anyone other
than Dependabot disables auto-merge again; after reviewing the pushed commits, re-enable it by
hand once the workflow run for that push has finished.
Repairs run in a trusted worktree, never in a privileged `pull_request_target` job.
