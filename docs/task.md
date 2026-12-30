# Tributary backlog index

Last reconciled: 2026-12-27 (0.8.0 released; earlier release dates are in the changelog).

**GitHub issues are the source of truth.** Each issue holds its own scope, acceptance criteria,
discussion, and state. This file only maps the stable IDs used in older docs, commits, and PR
titles (R1, Q4, P2.3-B, …) to their issues, and lists evidence that CI cannot produce. It has no
completion counters.

- Implementing PRs say `Closes #N` or `Refs #N`. Closing the issue is what marks the work done.
- Edit this file only when an ID's issue or state changes (open → done or dropped). Don't copy
  acceptance criteria here.
- [`roadmap.md`](roadmap.md) describes product direction. Before 2026-09-23 this file was a much
  longer execution index; that text is in git history (`git show 76385d0f:docs/task.md`), and
  the earlier delivery log is in
  [task-implementation-history-2026-09-09.md](task-implementation-history-2026-09-09.md). The
  completed 2026-07 remediation is in [task-remediation-2026-07.md](task-remediation-2026-07.md).

Issues filed by the 2026-09-23 review (#312–#362) have no stable IDs; they are tracked only in
GitHub.

## Open

| ID | Issue | Scope | State |
| --- | --- | --- | --- |
| R11 | [#258](https://github.com/jm2/tributary/issues/258) | Non-UTF-8 local file names | Lossless native path key, a migration that keeps rows it can't prove, and lossless XSPF are implemented (replacing #410's refusal); see the [design status](native-path-authority-design.md#0-implementation-status). An exact native locator for unresolved imported entries and lossless Rhythmbox locations are implemented too. Library and remap roots must still be valid UTF-8, and an original hidden by an interrupted tag save is put back only from a name of at most 92 bytes |
| P2.1-B | [#50](https://github.com/jm2/tributary/issues/50) | Last.fm scrobbling | LF1 (#289), LF2 (#305), LF3 (#308) merged; #335 and #337 fixed (#391). LF4 (packaged credentials, live acceptance) and [#336](https://github.com/jm2/tributary/issues/336) (local-library attribution, after LF4) open |
| P2.4-F | — | Chromecast IPv6 media | Merged (#174, #278); a check against a real IPv6 receiver is pending |
| P3.3-B | — | Queue every file from a multi-file OS open | Blocked on a product decision |
| P3.4-C | — | Remove the macOS channel-cap workaround | Blocked on an upstream GStreamer fix and multichannel hardware tests |

## Done

| ID | Issue | Merged work |
| --- | --- | --- |
| R1 | [#248](https://github.com/jm2/tributary/issues/248) | #284; remaining acceptance and residual races stated in #410 |
| R2 | [#249](https://github.com/jm2/tributary/issues/249) | #272 |
| R3 | [#250](https://github.com/jm2/tributary/issues/250) | #298; full-sync view preservation in #380 |
| R4 | [#251](https://github.com/jm2/tributary/issues/251) | #310 |
| R5 | [#252](https://github.com/jm2/tributary/issues/252) | #297 |
| R6 | [#253](https://github.com/jm2/tributary/issues/253) | #390 |
| R7 | [#254](https://github.com/jm2/tributary/issues/254) | #287 |
| R8 | [#255](https://github.com/jm2/tributary/issues/255) | #295 (a real-receiver check is still useful) |
| R9 | [#256](https://github.com/jm2/tributary/issues/256) | #286, #376, #407 |
| R10 | [#257](https://github.com/jm2/tributary/issues/257) | #398 |
| Q1 | [#274](https://github.com/jm2/tributary/issues/274) | #277 |
| Q2 | [#279](https://github.com/jm2/tributary/issues/279) | #282; superseded by the single workspace lockfile (#365) |
| Q3 | [#301](https://github.com/jm2/tributary/issues/301) | #304 |
| Q4 | [#275](https://github.com/jm2/tributary/issues/275) | #285, #291, #306 |
| Q5 | [#299](https://github.com/jm2/tributary/issues/299) | Reduced scope chosen by the owner: a per-server cap on concurrent relay responses, #419 |
| Q6 | [#300](https://github.com/jm2/tributary/issues/300) | Reduced scope chosen by the owner: an incomplete-library notice and a Jellyfin repeated-page guard, #418 |
| Q7 | [#276](https://github.com/jm2/tributary/issues/276) | #280; the checker was retired on 2026-09-23 along with the counters it checked |
| P2.2-A | [#46](https://github.com/jm2/tributary/issues/46) | Drops onto local playlists: #182, #242, #290 |
| P2.2-B | [#46](https://github.com/jm2/tributary/issues/46) | Drag to a file manager: #405, released in 0.7.0; dragging remote tracks stays unavailable |
| P2.3-A | [#14](https://github.com/jm2/tributary/issues/14) | Folder browsing: `455e786`, with R3–R6 and R10 |
| P2.3-B | [#39](https://github.com/jm2/tributary/issues/39) | Album artwork in the browser: #171 |
| P2.3-C | [#29](https://github.com/jm2/tributary/issues/29) | #179; the issue was closed on 2026-10-22 |
| P2.4-A, P2.4-B | [#49](https://github.com/jm2/tributary/issues/49) | Equalizer design #183; implementation #368 (replaced #220) |
| P2.4-C | — | AirPlay sender design #170; the sender itself (P2.4-D/E) was dropped, see below |
| P2.4-G | — | Optional MPD supervision: #173, with fixes in #375 |
| P3.1 | [#11](https://github.com/jm2/tributary/issues/11) | Download action: #403, with refusal notices in #415 |
| P3.2 | [#8](https://github.com/jm2/tributary/issues/8) | Copy to Device for mounted storage: #404, released in 0.7.0; MTP isn't supported (see the roadmap), and #8 was closed on 2026-12-27 |
| P3.4-B | — | Advisory exceptions re-reviewed before 0.7.0: `rkyv` left the lockfile with `rust_decimal` 1.43.0, so none remain; `paste` is only an unmaintained-crate warning |
| P1.x, P2.1-A, P3.3-A, P3.4-A, P3.4-D | — | Completed before 2026-09-09; see the history file |

## Closed on 2026-09-23 in favour of simpler plans

- **Offline stack** (P3.1-B/C): PRs #228, #231, #230. They were never wired into the app. See the
  plan on #11; [offline-media.md](offline-media.md) is kept as background.
- **Device sync** (P3.2-A/B/C): PRs #175, #178, #180. No user-facing action and no real MTP
  transport. See the plan on #8.
- **AirPlay OwnTone sender** (P2.4-D/E): PR #270. It needed a hand-configured second OwnTone
  instance. Its receiver-discovery and output-row fixes were kept in #363. AirPlay speakers are
  reached through the operating system (see the README).
- **Bot review gate** (part of O1): PR #237, which depended on GitHub Apps and secrets that don't
  exist.
- **Drop-policy design** (P2.2-B): PR #221. File-manager export goes straight into a small PR
  under #46.

## Operator and release evidence

These need a person, a live service, or real hardware; CI can't produce them. Record the date,
the exact commit or artifact, the environment, and the result on the linked issue or release PR.

- **O1 — Merge gate policy.** Done (#339, #414): eleven required checks including Coverage at an
  84.0% floor (widget tests included), strict mode off, admin bypass through pull requests only. See "Merge gate" in
  `docs/refinery-config.md`.
- **O2 — Live CI timeout and check names.** Done (#288).
- **V1 — Removable media.** Browse, play, and detach/reconnect on real removable hardware.
- **V2 — Flatpak.** Portal, custom-root, and USB permissions in an installed Flatpak.
- **V3 — Windows package.** Packaged playback and reconnect against real DAAP and Subsonic
  servers.
- **V4 — macOS package.** Protected playback and output-device switching (including unplug and
  replug) in a bundle without Homebrew.
- **V5 — Release checks** (written for 0.7.0, released 2026-09-29). Before tagging a release,
  check against real servers and hardware:
  Jellyfin 12 sign-in; Plex discovery and sign-in; Chromecast track changes, volume, and seeking;
  the equalizer by ear; Download for offline, including a Subsonic account without download
  permission; Copy to Device onto a FAT-formatted drive; dragging tracks into Nautilus or Dolphin,
  Explorer, and Finder; seek and artwork in MPRIS, the Windows media overlay, and macOS Now
  Playing; the Windows on ARM package; one walkthrough in a language other than English; and,
  for the new app ID, moving an existing Flatpak's data as the changelog describes, including
  re-granting a library folder outside Music.
