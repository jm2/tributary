# Native local-path authority design (R11 / #258)

Status: implemented for the built-in local library (#258), on the
`burndown/258-native-paths` branch, as schema migration 21
(`src/db/migration/m20261227_000021_native_track_paths.rs`) and the codec in
`src/local/native_path.rs`. The safe refusal that PR #410 shipped in the
meantime is withdrawn: files whose names are not valid UTF-8 are indexed again,
now under their exact native paths. §0 below records what was built and where it
departs from the contract; §1–§13 are the reviewed contract, kept as written
for the record.

## 0. Implementation status

What ships:

- **Representation (§3).** `tracks.native_path` is a nullable BLOB: one tag
  byte, then the path's native code units. Tag `0x01` is Unix v1 (the raw
  `OsStr` bytes); tag `0x02` is Windows v1 (UTF-16 code units, little-endian,
  unpaired surrogates kept). A later format takes a new tag. A key is at most
  65 537 bytes, and only canonical keys exist: an absolute path below a
  filesystem root, with no `.`, `..` or empty component and no NUL. `decode` accepts a key only if encoding
  the result reproduces it byte for byte, and fails closed on an unknown tag,
  another platform's key, or any other spelling. Nothing is case-folded or
  Unicode-normalized, so NFC and NFD names are different keys. A `CHECK`
  constraint holds the column to `NULL` or a blob of 2–65 537 bytes, and the
  unique index `idx_tracks_native_path` is on this column alone.
- **Display text (§3.4).** `tracks.file_path` stays under its old name as
  display text: it loses its `UNIQUE` constraint and is used for presentation,
  sorting and search only. It never opens a file, matches a file, or proves
  identity.
- **Migration (§4.2, §4.3).** The upgrade rebuilds `tracks` with the FK-safe
  protocol of §4.2 on one dedicated connection: `PRAGMA foreign_keys = OFF`
  before `BEGIN IMMEDIATE`, read back and refused if it did not take effect;
  copy, drop, rename; recreate the indexes; compare the exact
  `(entry id, local_track_id)` pairs of every bound playlist entry with a
  snapshot taken before the drop; `PRAGMA foreign_key_check`; then foreign keys
  back on, read back and checked again. It never uses `legacy_alter_table`.
  Every column, every row ID, and every binding is kept; a failure anywhere
  rolls back to the untouched old table. Keys are backfilled in keyset pages of
  512 rows. Text without U+FFFD gets the key of the path it spells: the lossy
  conversion earlier versions used inserted U+FFFD exactly where it changed a
  name, so such text is provably the exact path. Text with U+FFFD, and text
  `encode` refuses (relative, a `..` component, a bare root), gets `NULL`.
  Text with a redundant separator or `.` gets the key of the path it names;
  when two rows' texts name the same path (`/music//a.flac` and
  `/music/a.flac`), only the row spelled canonically keeps the key, and if
  neither is, neither does. The pre-upgrade backup
  (`backups/library-schema20-*.db`) is written as for every schema change.
  Re-running the migration at the new schema only validates it, and startup
  revalidation checks the column, its `CHECK`, and the unique index.
- **Quarantine (§4.4).** A row with `NULL` is kept with its ID, rating, play
  count, history and playlist entries. Scans never delete it, never hand its
  identity to a file they find (that file gets a row of its own), and never
  resolve it later: there is no evidence that could. It is left out of the
  library list, can't be played, and its playlist entries show as an
  unavailable track. After the startup scan the app says once how many such
  tracks it keeps. Removing a library folder in Preferences still forgets the
  rows under it, quarantined or not, by their display text: roots are valid
  UTF-8 and a lossy rendering keeps every valid UTF-8 prefix of a name, so
  display text never places a row outside a folder that holds it.
- **Downgrade (§4.5).** `down()` runs the same protocol in reverse, and
  refuses, changing nothing, while any row is quarantined or holds a key its
  display text cannot reproduce: the old schema could not hold it exactly.
- **Scanner and watcher (§5).** Every path `encode` accepts is indexed; a path
  it refuses (a relative or `..` path, a NUL, an absurd length) is skipped and
  logged in escaped form, never as raw bytes. File-watcher events are screened
  only for names that could never be stored (`check_representable`); each
  path is encoded in full where it is stored or looked up. Lookup, stale
  removal, case-only renames, paired file and directory renames, watched
  removals, and root reauthorization all use the exact key; display text plays
  no part.
- **Fuzzing.** `fuzz/fuzz_targets/fuzz_native_path.rs` checks that `decode`
  never panics, accepts only keys that re-encode byte for byte, and that every
  path `encode` accepts round-trips with the same components. A randomized
  round trip run while building this found that a bare root (`/`) encoded to a
  key `decode` refused; `encode` now refuses a path that names no file.
- **Consumers (§6).** Playback resolves the decoded key under the retained root
  authority and refuses a quarantined row before touching the filesystem.
  Track rows in the UI carry a `file://` URI built from the exact path, which
  `url` percent-encodes byte for byte, so tag writes, Properties, drag to a
  file manager, the folder browser and Copy to Device of selected tracks get
  the exact path back from it. On Windows a name with an unpaired surrogate
  has no `file://` URI, so its row carries none and those actions treat the
  track as unavailable: Copy to Device of selected tracks counts it in the
  failures. Copy to Device of a whole playlist reads each track's exact native
  path from the database, not the row, so it copies such a track too. Both
  build device names from tags as Unicode text, which FAT and exFAT store as
  valid UTF-16; a quarantined track counts as unavailable. Download writes
  files named from server metadata, which are always Unicode, and needs no
  change. A tag save hides the original under a
  quarantine name (`root_authority::quarantine_name`) that keeps a short leaf
  byte for byte, so when a save is interrupted the next scan puts the
  original back under its exact name; the limits are under "Not done".
- **Unresolved imported entries (§4.1, §6.3.1).** When an imported local
  entry matches no track, import keeps the exact key of its location in
  `playlist_entries.match_native_path`, beside the display text in
  `match_file_path`: that is what the entry shows, and what the table's
  orphan-evidence `CHECK` reads. Reconciliation tries the key first, then
  exact display text, then the title, artist, album and duration
  fingerprint. A relinked entry drops the key and follows its track. Root
  reauthorization moves the key with its root and rebuilds the display text
  from the moved path. So a location-only entry whose name is not valid
  UTF-8, which import used to drop when nothing matched, is kept. It, and an
  entry for a real name that contains U+FFFD, relink to exactly their file
  once it is indexed, never to another whose name displays alike.
- **Rhythmbox locations (§6.3, §10).** On Unix a `file:` location keeps the
  exact bytes it decodes to, so a name that is not valid UTF-8 is imported
  like any other; NUL, parent traversal and every other refusal stand.
  Migration compares a location's exact bytes with each track's decoded
  `tracks.native_path`, never display text, so it can't match another file
  whose name displays alike; as before, a different spelling of the same
  path, such as a doubled separator, matches nothing. Apply reverifies those
  matches and each matched track's key. A
  static-playlist entry that matches nothing is stored as an unresolved XSPF
  entry is, with its key and display text; one that matches keeps no key and
  follows its track. Location fields of the snapshot digest are the exact
  bytes, which are the old text for a valid UTF-8 name, so a profile with only
  such names keeps its digest and its receipt. On Windows a location is still
  refused unless it decodes to valid UTF-8, which every name there is.
  Remap roots, like library roots, must still be valid UTF-8.

Where it departs from the contract, and why:

- **No `display_path` rename and no capability marker (§4.1, §4.5).** Both
  existed to stop an older binary from using `file_path` as authority over an
  upgraded database. The startup ledger guard (`src/db/upgrade.rs`, a database
  migrated by a newer build) and `sea-orm-migration` (an unknown applied
  migration) already refuse to open such a database at all, so the rename
  would only have touched every query in the tree for no gain.
- **A BLOB with a tag byte instead of hex text (§3.1).** SQLite compares blobs
  byte for byte, so uniqueness and lookups need no hex layer, and keys are half
  the size. The removable-media `TrackId` encoding in `identity.rs` is a
  separate, string-typed contract and is unchanged.
- **Two quarantine states, not four (§4.4).** `legacy_verified_utf8` guarded
  older consumers that the ledger guard now locks out, and its promotion rule
  added nothing: a row whose text is provably exact behaves exactly as it did
  before the upgrade, including removal when a complete scan proves its file
  gone.
- **XSPF locations are `file://` URIs (§6.3.1).** Export writes the standard
  URI with every byte of a name that is not valid UTF-8 percent-encoded, and
  import decodes it back to the same bytes, so other players can still read
  the playlist. A location that decodes to a path `encode` refuses is ignored.
  A quarantined track is exported without a location. On Windows a name with
  an unpaired surrogate has no `file://` URI, so its entry is exported without
  one.
- **`match_native_path` comes in migration 22, as a BLOB, with the
  fingerprint after it (§4.1, §6.3.1).** Builds of this work had already
  applied migration 21, and the ledger never runs a migration twice, so the
  column has a migration of its own: a plain `ADD COLUMN`, as the contract
  asked. It is a BLOB with the same `CHECK` as `tracks.native_path`, for the
  reason above. When no track has the key, the fingerprint is still tried, as
  for an entry that kept exact display text: the contract stopped at the key,
  which would leave an entry whose file moved unlinked for good. `down()`
  drops the column without refusing; an unresolved entry then relinks by
  display text and fingerprint, as before this migration.

Not done:

- An original hidden by an interrupted tag save is put back only from a
  quarantine name that keeps its whole leaf (at most 92 bytes) and, when that
  leaf is valid UTF-8, holds no U+FFFD: builds before #258 spelled a name that
  is not valid UTF-8 lossily, and the two can't be told apart. Any other
  original stays under its hidden name, unchanged, until it is moved back by
  hand. Meanwhile a full scan finds the track gone and deletes its row, with
  its rating and play history; once moved back, the file is indexed as a new
  track. `main` had the same gap for more names, since it put back no name
  that is not valid UTF-8. Rebuilding longer names would need a record of the
  leaf outside the name.
- A dedicated "file not identified" reason for a quarantined track's playlist
  rows; they use the missing-track reason.
- On Windows, a track whose name has an unpaired surrogate gets no row URI, so
  the row-based actions above (tag writes, Properties, drag, the folder
  browser, Copy to Device of selected tracks) cannot reach it. Carrying the
  native path on the row apart from its URI would fix this.
- The Windows and macOS code paths are compiled only by CI, and the Windows
  codec is tested through its pure UTF-16 helpers.

Revision 6 (this head) continues the corrective chain over the independently
rejected heads `16140be0d03d17c1f299cf7690adea6648722160` (Revision 2),
`bc49dbe514334e94c081e3156ab97a12df11f066` (Revision 3),
`8f1a784f3973b92c05ac72fbca2bc9d7c3af56e4` (Revision 4), and
`76ecfab4bbe8a197d52ecd945e39368852843921` (Revision 5). Revision 2 withdrew the size/mtime
legacy-adoption rule (F1), made the rollout fail-closed-first so no authority
consumer is ever exposed to a row it cannot prove (F2), and removed the
older-binary compatibility claim in favor of an enforced version guard plus a
mechanical carrier removal (F3). Revision 3 additionally corrects the migration
rebuild sequence: foreign-key suppression is a connection-level prelude before
the transaction begins, restoration is verified on every exit path, and
`legacy_alter_table` is banned as a substitute (the migration reference-loss
finding). Revision 4 answers the five round-2 review findings verified at
`6218ec03` (§13.2): the permanent root UTF-8 boundary is restored for root
reauthorization (R2-F1), the migration preservation gate compares exact
entry-to-track binding pairs (R2-F2), the §4.4 diagram matches the backfill
states the migration actually writes (R2-F3), the older-binary containment
claim is narrowed to what its two mechanisms actually deliver (R2-F4), and
XSPF export fails closed with an `Err` instead of omitting rows (R2-F5).
Revision 5 answers the two round-3 review findings verified at `8f1a784f`
(§13.3): the reopening sentence no longer promises a blanket older-binary
rejection the version guard cannot deliver — an older contract-aware binary is
refused by the guard, an arbitrary pre-R11 binary only by the
statement-preparation barrier when its statements name `file_path` (N1) — and
a successful `down()` must revert both authority markers atomically with the
table rebuild, so a downgraded database presents as pre-R11 to every
contract-aware binary (N2). Revision 6 answers the round-4 review finding
verified at `76ecfab4` (§13.4): `down()` rebuilds `tracks` over
`playlist_entries.local_track_id`'s `ON DELETE SET NULL` foreign key exactly as
`up()` does, so the downgrade — not only the upgrade — must run §4.2's full
FK-safe rebuild protocol (pre-BEGIN suppression prelude, exact binding-pair
gate, verified restoration epilogue), and §8 gains the down()-grain
preservation test counterpart (j9R3F).
§13 is the finding-to-revision map. No behavior changes: every
revision makes the contract stricter, not more permissive.

Scope: the built-in local library only. No change to removable media,
SourceId, remote adapters, or shared city policy. Scratch and fixture paths use
`${TMPDIR:-/var/tmp}`.

Related records:

- Tracked issue: [jm2/tributary#258](https://github.com/jm2/tributary/issues/258).
- Task index: `docs/task.md` R11.
- Tag-write authority boundary owned by R1:
  [jm2/tributary#248](https://github.com/jm2/tributary/issues/248).
- Existing path-free identity contracts: `docs/architecture/source-lifecycle.md`.
- Removable lossless encoding precedent: `src/architecture/identity.rs`.

## 1. Summary of the decision

Adopt a **versioned, reversible native-path key** as the authoritative
local-library locator, and keep the current lossy string as **display text
only**. Where exact identity cannot be proven for pre-existing rows, **quarantine
those rows** (retain the row and its history, refuse playback/tag-write/export
authority) rather than guessing. Where a path cannot be represented at all,
**refuse it at the boundary with a closed diagnostic** instead of silently
storing a false locator.

Two decisions are made here:

1. **Lossless representation (primary).** A new `tracks.native_path` column
   stores the exact native path encoded with the same platform-tagged,
   hex-frozen spelling already used for removable media
   (`unix:` / `windows-utf16le:` / `portable-utf8:`). It is reversible
   (decode reproduces the exact native bytes/code units) and self-describing
   (the scheme tag is the version). The existing legacy locator column is
   **renamed** `tracks.file_path` → `tracks.display_path`; it becomes
   non-authoritative display text, loses its UNIQUE constraint, and is never
   used to open a file, key a row, or prove identity. The rename is deliberate:
   it removes the legacy authority carrier so that pre-R11 access to that
   authority column fails closed instead of silently regaining lossy authority
   over the upgraded database (§4.5 states the exact scope of that containment:
   statements naming the removed column, plus the contract-aware version
   guard — not a blanket executable rejection of pre-R11 binaries).
2. **Explicit unsupported-input boundary (secondary, permanent).** A local
   library **root** must itself be a valid UTF-8 absolute path. Roots are the
   one object whose stored key (`library_roots.path`) is not part of this
   contract; refusing a non-UTF-8 root keeps that key honest. Descendant
   (leaf/directory) names with invalid bytes remain fully supported and
   lossless. Independently, any native path that cannot be losslessly encoded
   (over the size bound, unsupported scheme) is refused with a closed
   diagnostic and is never indexed with a lossy key.

Until the representation is authoritative in code, the same boundary applies in
its interim form: a second distinct native path whose lossy spelling equals an
already-indexed row's display text must be **refused and diagnosed**, never
collapsed into that row, and a stored row whose display text contains the
replacement character U+FFFD must not be used as playback, tag-write, stale-
removal, or export authority.

## 2. Problem and current behavior

The production tag parser persists `path.to_string_lossy().to_string()` as
`ParsedTrack.file_path` (`src/local/tag_parser.rs:169`). Every scanner and
watcher insert/update funnels that value into `tracks.file_path` through
`apply_parsed_track_fields` (`src/local/engine.rs:6367`) and `upsert_track`
(`src/local/engine.rs:6234`). The schema declares that column `NOT NULL UNIQUE`
(`src/db/entities/track.rs:12-13`; `src/db/migration/m20250101_000001_create_tables.rs:18-23`).

On Unix, `to_string_lossy` maps every invalid byte to U+FFFD. Consequences:

- **Collision.** `a\xff.flac` and `a\xfe.flac` both persist as
  `a\u{FFFD}.flac`; the second insert violates the unique index.
- **Literal replacement-character collision.** A real UTF-8 file literally
  named `a\u{FFFD}.flac` is indistinguishable in storage from either invalid-
  byte file above.
- **Wrong-file authority.** Playback reconstructs the locator with
  `PathBuf::from(&model.file_path)` (`src/local/resolver.rs:353`) and opens the
  bytes of the lossy string. If that happens to name a different real file, the
  wrong file is opened; if it names none, playback fails although the file
  exists.
- **Wrong stale-removal / membership decisions.**
  `on_disk_paths: HashSet<String>` and `should_remove_stale_track`
  (`src/local/engine.rs:2318-2329`, built at `3889-3893`) compare lossy
  strings, so a surviving different file can keep a dead row alive and a real
  file can be treated as absent.
- **Rename refused.** The scanner's own directory-rename path rejects a batch
  when two distinct native names collapse to one key
  (`src/local/engine.rs:2175-2190`, error at `2187`).
- **Tag writes target the wrong file.** The tag-write target is reconstructed
  from the lossy display string through the UI URI chain
  (`src/ui/window.rs:4622-4624` → `TrackObject.uri` → `local_file_path` in
  `src/ui/context_menu.rs:1349-1354` → `SaveTarget::LocalPath`).
- **Import/export collapses again.** XSPF export writes
  `file_path_to_uri(&t.file_path)` (`src/local/playlist_io.rs:89,732`) from the
  lossy string, and XSPF import decodes back with
  `to_file_path().to_string_lossy()` (`:766`). Rhythmbox import refuses
  non-UTF-8 locations outright (`src/local/rhythmbox_import.rs:1534`,
  `RhythmboxLocationIssue::NotUtf8`).

The codebase already acknowledges the defect in `rename_directory_rows`
(`src/local/engine.rs:6515-6521`): "Rows are persisted through
`to_string_lossy`, so a non-UTF-8 name never round-trips back to its original
bytes."

### 2.1 What is already correct

- **Track identity is not the path.** A local track's native `TrackId` is the
  SQLite `tracks.id` UUID (`src/local/engine.rs:6668-6681`), and queue/playlist
  references key on that id (`playlist_entries.local_track_id`, FK
  `fk_entry_local_track` → `tracks(id)` ON DELETE SET NULL). Ratings, play
  counts, `last_played_at_ms`, and history live on the same row. Preserving the
  row therefore preserves all of that automatically.
- **A lossless codec already exists.** `src/architecture/identity.rs` defines
  the exact reversible spelling used for removable media:
  `unix:<hex(bytes)>`, `windows-utf16le:<hex(LE u16)>`,
  `portable-utf8:<hex>` (`identity.rs:279-306`), with a decode path and a
  re-encode canonicality check (`:202-265`) and a size bound
  (`MAX_TRACK_ID_BYTES`, `:23,308-317`). R11 reuses this spelling rather than
  inventing a second one.

The fix is therefore a **locator/key** fix, not an identity rewrite. That keeps
the change bounded and preserves history by construction.

## 3. Contract: representation

### 3.1 Spelling and versioning

The authoritative key is a self-describing string:

```text
native_path := scheme ":" payload
scheme      := "unix" | "windows-utf16le" | "portable-utf8"
payload     := lowercase hex of the native code units
```

- Unix: `payload = hex(path.as_os_str().as_bytes())`.
- Windows: `payload = hex(path.as_os_str().encode_wide().flat_map(u16::to_le_bytes))`.
- Other: `payload = hex(path.to_str()?.as_bytes())`; a non-UTF-8 path on a
  platform with no native byte view is refused, not lossily stored.

The scheme tag is the format version. A future incompatible encoding **must**
introduce a new scheme token (for example `localpath-v2:`) and must not
reinterpret an existing one. Decoders are total over known schemes and
**fail closed** (quarantine) on an unknown or malformed scheme; they never
fall back to `display_path`.

Canonicality is enforced by decode-then-re-encode equality, mirroring
`identity.rs:260`: a stored key that does not re-encode byte-for-byte is
rejected. This rejects uppercase hex, odd-length payloads, embedded NUL, and
platform-mismatched schemes.

### 3.2 Absolute-path variant

`identity.rs` currently encodes *relative* removable paths and rejects
`RootDir`/`Prefix` components. R11 needs **absolute** local paths, so the codec
gains a sibling entry point (working name `NativePath::encode_absolute` /
`decode_absolute`) that:

- permits a leading root (Unix `/`) and a Windows drive/UNC prefix;
- still rejects `ParentDir` traversal only where a consumer requires a
  relative subtree, not for the absolute locator itself;
- applies the same lower-hex payload, NUL rejection, and size bound.

The two entry points share the same `encode_hex`/`decode_hex`/scheme helpers,
extracted from `identity.rs` into a small shared module so there is exactly one
spelling in the tree. The existing `TrackId::removable_relative*` behavior and
its tests are unchanged.

### 3.3 Bounds

Reuse `MAX_TRACK_ID_BYTES = 256 * 1024` (`identity.rs:23`). The bound is checked
on the **encoded** length before any write. An over-bound path is refused with
a closed diagnostic and is not indexed. This keeps a single, already-documented
ceiling rather than a second policy.

### 3.4 Display text is not identity

- `tracks.display_path` (renamed from `file_path`) is **display text**: a lossy,
  possibly duplicated human-readable rendering used for presentation, search,
  and fallback labels. It is never used to open a file, to key uniqueness, or
  to prove identity, and the physical name change means a legacy binary can no
  longer reach it as an authority carrier (§4.5).
- `tracks.native_path` is the **authoritative locator and uniqueness key**.
- The UI may show the lossy rendering (two colliding files legitimately render
  identically; honesty beats fake disambiguation). Any code that needs to
  *act* on the file must go through `native_path` decoded under retained root
  authority.

## 4. Contract: schema and migration

Follow the migration conventions in `src/db/migration/` (`m<YYYYMMDD>_<6-digit>_<name>.rs`,
registered in `mod.rs`). The next free slot is `000021` after
`m20260903_000020_lastfm_policy.rs` (`src/db/migration/mod.rs:24,51`).

### 4.1 New columns and the removed legacy carrier

- `tracks.native_path TEXT NULL` — the encoded authoritative locator. `NULL`
  means "not yet proven" (legacy quarantine) and nothing else.
- `tracks.native_path_state INTEGER NOT NULL DEFAULT 0` — a closed enum:

  | Value | Name | Meaning |
  | --- | --- | --- |
  | 0 | `legacy_unresolved` | Column default; a keyless row with no proof; no authority |
  | 1 | `authoritative` | `native_path` is encoded, canonical, and current |
  | 2 | `legacy_verified_utf8` | Backfilled from a U+FFFD-free display string |
  | 3 | `quarantined_ambiguous` | Decode failed, collision, or unprovable legacy |

  States 1 and 2 grant authority because both carry an exact, canonical
  `native_path`; state 2 additionally guarantees its `display_path` is an exact
  round-trip, so legacy display-based consumers remain correct for it until
  they are upgraded. States 0 and 3 grant no authority. State 2 is promoted to
  state 1 by an exact re-observed key (§4.4, §5.4).

- `tracks.native_path_scheme TEXT NULL` — optional denormalized scheme for
  cheap filtering/validation. It must equal the decoded scheme of
  `native_path`; `NULL` when `native_path` is `NULL`.
- `tracks.file_path` is **renamed `tracks.display_path`** and keeps its NOT NULL
  display text, but is no longer unique and is no longer an authority carrier.
  The rename matters: see §4.2 and §4.5. No column named `file_path` survives
  the migration.
- `playlist_entries.match_native_path TEXT NULL` — the canonical native key
  (§3.1) of an unresolved local entry's decoded locator: written by XSPF
  import when no currently-indexed track matches and read FIRST by orphan
  reconciliation (§6.3.1); `NULL` for resolved, non-local, or absent
  locators. Added by migration `000021` as a plain `ALTER TABLE ...
  ADD COLUMN` (no table rebuild, no foreign-key interaction) and dropped by
  `down()`; the column is inert until R11d activates the write/read pair
  (§9). `match_file_path` remains display text and is never promoted to
  identity.

### 4.2 Uniqueness moves to the native key, and the legacy carrier is removed

`tracks.file_path` must lose its UNIQUE constraint **and its name**: two
distinct native paths may legitimately render to the same display text, and
both must be storable and visible. The rebuilt table carries `display_path`
(display, plain indexed, never unique, never authority), `native_path` (the
authoritative locator), and a unique index on `native_path` (partial,
`WHERE native_path IS NOT NULL`).

SQLite cannot drop a UNIQUE constraint in place, so the migration performs a
table rebuild following the existing raw-SQL migration style used by migration
13 and 20. `playlist_entries.local_track_id` references `tracks(id)` with
`ON DELETE SET NULL` (`fk_entry_local_track`, §2.1), so the drop/rename window
must run with foreign-key enforcement suppressed — and the suppression is a
**connection-level prelude, never a statement inside the transaction**:

- SQLite silently ignores a `PRAGMA foreign_keys` change issued inside a
  transaction, so an in-transaction toggle leaves enforcement on and the
  `DROP TABLE tracks` fires `ON DELETE SET NULL` against
  `playlist_entries.local_track_id`, silently detaching every playlist entry
  from its track.
- `PRAGMA legacy_alter_table` is **not** a substitute and must not be used. It
  changes rename/linking behavior; it does not disable `ON DELETE` actions.
  With `foreign_keys=ON, legacy_alter_table=ON`, copying `tracks_new` then
  dropping/renaming still nulls existing playlist references, and
  `PRAGMA foreign_key_check` cannot see the damage because a NULL binding is
  legal.

The executable sequence on the single dedicated migration connection is:

0. **Connection prelude (before `BEGIN`).** Execute
   `PRAGMA foreign_keys = OFF` on the migration connection, then read
   `PRAGMA foreign_keys` back and require the result to be `0`; if the
   connection reports anything else, abort closed before any transaction or
   write. Record the prior value so it can be restored on every exit path.
   While the pragma is off at connection level, `ON DELETE` actions do not
   fire, which is what makes the drop/rename window safe. `playlist_entries`
   itself is never written by this migration.
1. `BEGIN` a single transaction for everything below.
2. Create `tracks_new` with the full current column set, the renamed
   `display_path` column, and the three new native-path columns; `id` stays the
   primary key and there is **no `file_path` column**.
3. Copy every row, computing the new columns in the migration's Rust loop (hex
   encoding is not expressed in plain SQL): copy `file_path` into
   `display_path`; a U+FFFD-free `display_path` gets its encoded `native_path`
   and state 2; any other value gets `NULL` and state 3. Row ids, ratings, play
   counts, `last_played_at_ms`, `date_added`, `date_modified`, and
   `file_size_bytes` are copied verbatim.
4. Drop `tracks`, rename `tracks_new` to `tracks`, recreate the artist/album/
   genre indexes, the `display_path` display index, and the new partial unique
   `native_path` index.
5. **In-transaction preservation gate (before `COMMIT`).** Snapshot, before
   the drop, the exact set of populated playlist bindings — every
   `(playlist_entries.id, local_track_id)` pair with a non-NULL
   `local_track_id` — and require, against the rebuilt table: the same
   `tracks` row count with an identical id set; the same `playlist_entries`
   row count; and **pair-set equality** of that binding snapshot — each entry
   id must still be bound to exactly the track id it was bound to before, so
   no binding may change in any way: none may go from non-NULL to NULL, none
   may be rebound to a different track id, and swapping two entries' track ids
   fails the gate even though a swap preserves both the row count and the
   multiset of bound track ids. Then require an empty
   `PRAGMA foreign_key_check`. `foreign_key_check` alone is explicitly
   insufficient — `SET NULL` damage is invisible to it because NULL is legal —
   and count-plus-track-id-set comparisons are explicitly insufficient because
   they cannot detect swapped or otherwise rebound entries — so the exact
   pair-set comparison is mandatory. Any mismatch aborts the transaction and
   rolls everything back.
6. Record the authority marker (a validated `schema_capabilities` singleton row
   and the mirrored `PRAGMA user_version`, §4.5), written **last** inside the
   same transaction.
7. `COMMIT`.
8. **Connection epilogue (after the transaction ends, on every exit path).**
   Restore `PRAGMA foreign_keys` to its recorded prior value (normally `ON`)
   and read it back to verify the restoration took effect; run a final
   `PRAGMA foreign_key_check` as a belt-and-braces assertion. The restoration
   is wired so it also runs on the error and panic paths (a Rust drop guard),
   never only on the happy path.

Because the rebuilt table exposes no `file_path` identifier, a pre-R11 binary's
`SELECT`/`INSERT` naming `file_path` fails closed at statement preparation; this
is the mechanical half of the §4.5 guard.

`revalidate_critical_objects` (`src/db/migration/mod.rs:58-67`) gains a
`revalidate` for the new migration that reasserts the `display_path`,
`native_path`, and `native_path_state` columns, the partial unique index, and
the `schema_capabilities` marker, matching the pattern in migration 20.

### 4.3 Deterministic legacy backfill

The migration performs only filesystem-free, provable backfill:

- If `display_path` contains **no** U+FFFD: the display string is a faithful
  UTF-8 rendering, so encode the absolute native path from its bytes (Unix), its
  UTF-16 code units (Windows), or its UTF-8 bytes (other). Set
  `native_path_state = 2` (`legacy_verified_utf8`).
- If `display_path` contains **any** U+FFFD: the string may be a literal
  replacement character, one collapsed invalid byte, or many. Identity is **not
  provable**, so `native_path` stays `NULL` and
  `native_path_state = 3` (`quarantined_ambiguous`). No guess is made, and the
  migration never consults size, mtime, root, or file cardinality.

Why "no U+FFFD" is sufficient proof on Unix/Windows: `to_string_lossy` only
inserts U+FFFD when it encounters malformed native code units, so a stored
string without U+FFFD round-trips to exactly the bytes that produced it. The
converse (a stored U+FFFD) is exactly the ambiguous case and is quarantined even
if the file is valid UTF-8, because the same stored value is reachable from
distinct native paths.

### 4.4 Quarantine state machine

```text
              migration backfill (terminates in state 2 or 3;
                                  never writes state 1)
  (none) ── display has no U+FFFD ──> legacy_verified_utf8 (2)
          │                             ├─ exact key re-observed ──> authoritative (1)
          │                             └─ key mismatch / not observed ──> quarantined (3)
          │
          └── display has U+FFFD ───────────> quarantined_ambiguous (3)
                                                ├─ exact retained key only ──> authoritative (1)
                                                └─ otherwise ────────────────> stays (3)

  new post-migration enrollment (scan/watcher insert) ──> authoritative (1)
  authoritative (1) ── rename/scan re-observation ──> authoritative (1)
```

The migration itself never writes state 1: §4.2 step 3 and §4.3 terminate the
backfill in state 2 for a U+FFFD-free display string and state 3 for a
U+FFFD-bearing one. `authoritative` (1) is entered only by a later exact-key
re-observation of a state-2 row, by an exact retained key for a state-3 row
(§5.4), or by a new post-migration enrollment; there is no direct
migration→1 transition.

- **Quarantined rows are never deleted or silently re-identified.** Their id,
  ratings, play counts, history, and playlist bindings are retained. They are
  excluded from playback/tag-write/export authority and from scan dedup, and are
  presented as unavailable with a localized reason.
- **State 0 (`legacy_unresolved`) has no authority**, exactly like state 3, and
  exists only as the column default for a row written without a key. It is
  resolved, or stays keyless, by the same evidence rules; it never authorizes
  playback or a write on its own.
- **Adoption requires exact retained evidence, never a heuristic.** A
  quarantined (`U+FFFD`) row is rebound only through an exact native locator
  that was recorded independently of the lossy display string (§5.4). Size,
  mtime, root, display text, and cardinality are explicitly not evidence. The
  migration retains no such locator for ambiguous rows, so in practice state 3
  is terminal: observed files enroll as fresh authoritative rows while the
  quarantined row keeps its history.
- **`legacy_verified_utf8`** rows are provable (their display string
  round-trips byte-for-byte) and already carry an exact canonical `native_path`.
  They are promoted to state 1 on the first authoritative scan that re-observes
  a file whose canonical native key equals the row's encoded key; a key mismatch
  quarantines the row rather than guessing. Because their display text is an
  exact locator too, they are safe for both legacy and upgraded consumers.

### 4.5 Backward compatibility, version guard, and downgrade

The encoding is reversible by construction, but **backward compatibility is not
provided and is not claimed**. A database carrying native-path authority may
only be opened by a binary that implements this contract; running a pre-R11
binary against it is unsupported. Two mechanisms contain the exposure — and
their scope must be stated exactly, because neither mechanically rejects an
arbitrary pre-R11 binary at open:

1. **Supported-version startup guard.** The migration records
   `native_path_authority_version = 1` in a validated singleton
   `schema_capabilities` row (mirrored to `PRAGMA user_version` for cheap
   pre-open detection), written last inside the migration transaction. On every
   open, the application reads the marker and:
   - refuses to open when the database's authority version exceeds the binary's
     compiled `MAX_SUPPORTED_NATIVE_PATH_AUTHORITY_VERSION`, with a closed
     `DatabaseAuthorityVersionUnsupported` diagnostic — this rejects an
     R11-aware but older reader/writer;
   - refuses to scan or write when the database declares authority but the
     binary lacks the §7/§9 fail-closed consumer baseline.

   A database whose marker is absent is pre-R11 and unaffected. The marker is
   read by contract-aware binaries only: a pre-R11 binary that knows nothing
   of `schema_capabilities` or `PRAGMA user_version` is not stopped by this
   guard.
2. **Mechanical carrier removal.** The rebuilt `tracks` table has no `file_path`
   column (§4.2); display text lives only in `display_path`. A pre-guard binary
   that selects or writes `file_path` fails closed at statement preparation
   ("no such column") instead of regaining lossy authority. Successful SQL
   reads/inserts of the legacy column are therefore explicitly **not** evidence
   of compatibility: they cannot occur. The barrier is scoped to statements
   that name the removed column: a statement that does not name `file_path` —
   `SELECT *`, or a read of the surviving columns (ids, ratings, play counts,
   history) — prepares and executes against the rebuilt table. An arbitrary
   pre-R11 binary is therefore unsupported-but-not-mechanically-rejected unless
   the statement it runs names `file_path`; no executable barrier in this
   design rejects every pre-R11 read or write.

Validation requires an **old-binary / open-database rejection trace** test that
simulates a pre-R11 consumer (prepare `SELECT file_path FROM tracks`, and an
insert naming `file_path`) and asserts both fail closed, while `tracks` row ids,
ratings, play counts, history, and playlist references remain byte-identical
across the upgrade.

**Downgrade is separate from reopening.** Reopening the upgraded database with
an older binary is not a downgrade, and reopening is not uniformly refused: an
older **contract-aware** binary — one that reads `schema_capabilities` /
`PRAGMA user_version` — is refused by the supported-version startup guard when
the database's authority version exceeds that binary's compiled maximum, while
an arbitrary pre-R11 binary is not stopped by that guard at all; it is
contained only by the statement-preparation failure when the statements it runs
name the removed `file_path` column, and is otherwise
unsupported-but-not-mechanically-rejected, exactly as scoped in items 1–2
above. The only
supported downgrade is the migration's `down()`, which restores the `file_path`
column name, drops the `playlist_entries.match_native_path` column (§4.1), and
refuses whenever any row would be left ambiguous under the old
schema — any non-`NULL` `native_path` whose decoded bytes differ from its
display text, or any state-0/3 row — matching the `drop_if_lossless` refusal
pattern of migration 20.

**The downgrade rebuild runs the same preservation protocol as the upgrade.**
`down()` rebuilds `tracks` on its own dedicated migration connection — the same
drop/rename window as §4.2 — and while it does,
`playlist_entries.local_track_id` still references `tracks(id)` with
`ON DELETE SET NULL` (`fk_entry_local_track`, §2.1). A downgrade rebuild that
runs with foreign-key enforcement active on the migration connection therefore
fires `ON DELETE SET NULL` against every populated playlist binding —
permanently detaching entries from their tracks — and the damage is invisible
to `PRAGMA foreign_key_check`, because a NULL binding is legal (§4.2).
Transactional and idempotent is not enough: `down()` and its dedicated
migration connection must execute the same preservation protocol `up()` does
(§4.2 steps 0, 5, and 8) — the connection-level prelude (`PRAGMA foreign_keys
= OFF` issued before `BEGIN`, with a verified read-back that aborts closed
before any write when it does not read `0`), the exact
`(playlist_entries.id, local_track_id)` binding-pair snapshot taken before the
drop and the same pair-set equality gate re-verified against the rebuilt table
before `COMMIT`, and the verified restoration epilogue that restores
`PRAGMA foreign_keys` to its recorded prior value on the success, error, and
panic paths alike. `down()` is transactional and idempotent, and it must
also revert the authority markers: `up()` writes the `schema_capabilities`
authority singleton row and the mirrored `PRAGMA user_version` **last** inside
its transaction (§4.2 step 6), so a successful `down()` deletes that singleton
row and resets the mirrored `PRAGMA user_version` to its pre-R11 value in the
same transaction as the table rebuild. A downgraded database therefore
presents as pre-R11 — authority marker absent — to every contract-aware
binary; authority is never left declared where the contract's columns no
longer exist.

**Rollback / restart.** The table rebuild, the backfill, the index creation, and
the `schema_capabilities` marker write all execute in a single transaction
(§4.2 steps 1–7). The connection-level foreign-key prelude and epilogue sit
outside that transaction by necessity: the suppression must be in effect before
`BEGIN`, and it is restored — with a verified read-back — after the transaction
ends, on the success, error, and panic paths alike (§4.2 steps 0 and 8).
`down()` has the identical structure: its table rebuild and its authority-marker
reversion execute in a single transaction, and its suppression prelude and
verified restoration epilogue sit outside that transaction by the same
necessity, restored on the success, error, and panic paths alike (§4.2 steps 0
and 8). A crash or power loss leaves either the fully pre-migration or the fully
post-migration schema — and, for a downgrade, either the fully upgraded or the
fully downgraded schema; the pragma is per-connection state, not stored data, so
it never persists into the file. A restart re-runs idempotently. No partially
activated intermediate schema is observable to a reader.

## 5. Contract: scanner lookup and reconciliation

### 5.1 Keys

- The scanner computes the native key once per observed file
  (`NativePath::encode_absolute(path)`) and keys every set/map on that value:
  `on_disk_paths: HashSet<NativePathKey>`, `existing_by_path:
  HashMap<NativePathKey, &track::Model>`, rename destinations, and stale
  membership. No scanner decision uses `to_string_lossy` as a key.
- `ParsedTrack` carries the native key (and the lossy display string) so
  `apply_parsed_track_fields` writes both columns.
- An over-bound or unencodable path is skipped with a bounded diagnostic; it is
  never assigned a lossy key.

### 5.2 Enrollment and update

- Lookup is by `native_path`; insert sets both `native_path` (state 1) and the
  display `display_path`; update refreshes both.
- A file whose native key is absent creates a new row. Two distinct native keys
  never collide even when their display text is identical.
- The display string is recomputed from the current native path, so it is
  always consistent with the authoritative locator.

### 5.3 Stale removal

`should_remove_stale_track` tests membership by native key. A row is removed
only when its own native key is absent from a reconciliation-authoritative
scan; a different file that happens to render to the same display text can
never keep it alive or evict it.

### 5.4 Legacy adoption (exact evidence only, never a heuristic)

Adoption is the rebind of an existing row to an exact native locator. It is
permitted **only** from independently retained historical identity evidence: a
byte-exact native key recorded separately from the lossy display string — a
stored `native_path`, or an exact decode-then-re-encode match of an
already-encoded key. Size, mtime, display text, root, file cardinality, and
file content are **not** identity evidence and must never drive a rebind.

1. Only an exact encoded key that already round-trips for the row may be
   written into `native_path`; the canonicality check of §3.1 is the gate.
2. A scan re-observing that exact key promotes a `legacy_verified_utf8` row to
   state 1.
3. A `quarantined_ambiguous` (U+FFFD) row has **no** retained native bytes. The
   migration retains none, and a later scan cannot manufacture the missing
   evidence: the filesystem only shows what exists *now*. Therefore state 3 is
   terminal unless an exact native locator for that row was recorded
   independently before the lossy value was persisted. Observed files whose
   display text matches a quarantined row enroll as **fresh authoritative
   rows**; the quarantined row keeps its id, ratings, play counts, history, and
   playlist bindings, is presented as unavailable, and is never deleted or
   re-identified.
4. Playlist bindings are never reassigned from a quarantined row as part of
   adoption. A fresh row starts with no inherited history.

The previously published one-to-one size/mtime rule is **withdrawn**: copied
files commonly preserve both size and mtime, so a single surviving candidate
can be a different object entirely, and even an unchanged cardinality does not
establish which native name produced a historical lossy string (see the
mandatory trace in §8.4a). The acceptance's "preserve only where exact identity
is provable" is honored by refusing adoption where it is not provable, not by
raising the confidence of a guess.

### 5.5 Rename

- **File rename** retargets by native key: the source row is found by
  `native_path == encode(from)`, verified, and updated to `encode(to)`.
- **Directory rename** keys `from`/`to` by native scheme. The current explicit
  collision rejection (`engine.rs:2175-2190`) becomes unreachable for genuine
  native collisions because the keys are now distinct; it remains as a
  fail-closed guard and should be retained.
- **Root reauthorization** keeps the permanent root boundary (§1, §7): the
  destination **root** itself must remain a valid UTF-8 absolute path, because
  it is persisted through the lossy `library_roots.path` key that this contract
  explicitly does not govern (§10). The existing refusals
  (`engine.rs:1180-1182,1233`) are retained unchanged for the root; only
  descendant track/playlist paths inside the reauthorized root gain
  native-codec retargeting. A reauthorization whose destination root is not
  valid UTF-8 is refused with a closed diagnostic (§8.14) and no rows move; it
  is never retargeted through the native codec, which would encode the
  destination losslessly for descendants while the root row itself collapses
  distinct invalid-byte roots in `library_roots.path` via `to_string_lossy`.

## 6. Contract: consumers

### 6.1 Playback resolution

`resolve_track` (`src/local/resolver.rs:334`) decodes `model.native_path` via
the codec and derives the `PathBuf` from the decoded native path; it never calls
`PathBuf::from(&model.display_path)`. A row with `native_path IS NULL` or state
0/3 returns a closed unavailable error (`LocalMediaResolutionError`), not a
guessed path. The existing retained-authority ordering (acquire root lease, open
the regular file under the retained handle, re-read the row and compare) is
preserved; the comparison becomes native-key equality.

### 6.2 Tag writes (coordinate with R1 / #248)

R1 owns exact tag-write authority. R11 contributes the locator:

- The write target must be derived from `track.id` → row → decoded
  `native_path` under retained root authority, not from a display URI.
- A quarantined or non-authoritative row refuses the write with a closed,
  localized conflict/unavailable result.
- The native path must carry the same byte-exact identity into R1's
  content-revision and replacement checks, so "the selected track" is provably
  the same native object through preview, copy, and commit.

The URI round-trip currently used for local targets
(`src/ui/window.rs:4622-4624`, `src/ui/context_menu.rs:1349-1354`) is not a
sound authority carrier for a non-UTF-8 name and is retired for local writes in
favor of the id-keyed lookup.

### 6.3 Import / export

- **XSPF export** writes the location from the decoded native path using the
  canonical native-codec location defined in §6.3.1 (XSPF `<location>` is XML
  text, so raw invalid bytes cannot appear; the §6.3.1 payload is
  XML-special-free by construction). The mapping is total for every
  representable platform path and covered by Test 10's round-trip fixture
  families. Until the location mapping ships (R11d), export must
  **fail closed**: encountering any non-authoritative row (U+FFFD display text,
  `native_path_state` 0 or 3, or `native_path IS NULL`) aborts the whole
  export with an `Err` **before** serialization or atomic persistence begins,
  leaving the destination file unchanged; the existing UI `Err` handling
  surfaces the failure. Export never omits non-authoritative rows into a
  silently incomplete playlist artifact, and it never emits a lossy
  `display_path` location. This is part of the §7 baseline and must land
  before schema/scanner activation, so an intermediate build can never export
  a false locator for a newly enrolled row. An authoritative row whose display
  text is exact (valid UTF-8, no U+FFFD) may export its display text as the
  location in an intermediate state — for such a row the display text equals
  the decoded native locator byte-for-byte (§7), so the emission is lossless
  and needs no mapping; the §6.3.1 grammar becomes mandatory exactly when
  invalid-byte rows must export (R11d).
- **XSPF import** decodes the location losslessly back to a native path per
  §6.3.1 and matches by native key first; the metadata/duration fingerprint
  fallback (`ImportedTrackMatchIndex`, `playlist_io.rs:591-700`) is unchanged
  and remains lower precedence.

#### 6.3.1 Canonical XSPF location encoding (native codec mapping)

The XSPF `<location>` for an authoritative native row is exactly that row's
canonical native key string (§3.1) as produced by the absolute-path entry
point (§3.2):

```text
location := native-scheme ":" lowercase-hex-payload
native-scheme := "unix" | "windows-utf16le" | "portable-utf8"
```

- **Escape set (total).** Every native code unit is hex-encoded; no character
  is ever emitted raw. `%`, path separators, `?`/`#`, whitespace, and the
  Windows drive/UNC prefixes are all carried inside the hex payload (the
  `windows-utf16le` scheme encodes the full absolute path including its
  prefix, §3.2), so no URI-reserved or XML-special character ever appears in
  the location and no percent-escape processing ever applies to it. There is
  no separate platform-tag representation: the scheme token **is** the
  platform tag (and the format version, §3.1).
- **Encode.** The location is `NativePath::encode_absolute`'s output verbatim
  (§3.2); the mapping is total for every representable platform path subject
  to the §3.3 encoded-size bound. An over-bound path refuses at encode time,
  so no authorized rollout slice depends on an undefined mapping.
- **Non-canonical spellings are refused.** Import treats a location as native
  authority only when it decodes (`decode_absolute`, §3.2) and re-encodes
  byte-for-byte identically (the §3.1 canonicality discipline). Uppercase
  hex, an odd-length payload, an embedded NUL, or an unknown or
  platform-mismatched scheme refuse the location as native authority with a
  closed diagnostic: it is never re-encoded, never "corrected", and never
  interpreted lossily.
- **Distinction from ordinary file URIs.** A location whose scheme is not one
  of the three tokens is never treated as native authority. A **valid local
  `file:` URI** keeps today's exact path-first precedence: import decodes it
  with the unchanged `uri_to_file_path` rule (`playlist_io.rs:754-766` —
  parseable URI, `file` scheme, no query or fragment, decodable to a
  filesystem path) into the entry's path and exact-matches that path FIRST
  (`playlist_io.rs:639-644`); under this contract that surviving-path match is
  by native key, so it is authority-grade, and a location-only entry (XSPF
  metadata is optional) still matches exactly as it does today
  (README.md:610-616). Only a location that fails this decode — an
  unparseable URI, a non-local scheme such as `http:`, a relative reference,
  or an absent location — flows to the unchanged metadata/duration
  fingerprint fallback at lower precedence.
- **Round-trip fixtures.** Test 10 (§8) enumerates the required fixture
  families: invalid Unix bytes, `%`-bearing names, separator-lookalike and
  escape-lookalike spellings inside names, malformed Windows UTF-16 and
  drive/UNC prefixes (codec-grain, via `windows-utf16le`), and the refusal of
  every non-canonical spelling on import.
- `playlist_entries.match_file_path` stays display/fingerprint text but must
  never be the sole authority; local matching prefers
  `playlist_entries.local_track_id` and the native row.
- **Persisted native locator for unresolved entries.** When an imported local
  entry's decoded native locator matches no currently-indexed track, import
  persists that canonical native key (§3.1) in the new
  `playlist_entries.match_native_path` column (§4.1); `match_file_path`
  continues to hold display text and is never read as the key. Orphan
  reconciliation (`playlist_manager.rs:1097-1118`) consults
  `match_native_path` FIRST — exact native-key membership — and only falls
  back to the unchanged title/artist/album/duration fingerprint when the
  column is `NULL`, so a temporarily absent invalid-byte track relinks by
  exact identity when it reappears; the lossy U+FFFD display locator that the
  old flow discarded at import time can never provide this (covered by the
  Test 10 reconciliation fixture).
- **Rhythmbox import/migration** used to refuse non-UTF-8 locations
  (`rhythmbox_import.rs:1534`). Under this contract a non-UTF-8 Rhythmbox
  location becomes representable. Decided in R11d (§10): on Unix it is
  accepted losslessly and matched by its exact native bytes; see §0.

### 6.4 Display and search

Presentation continues to use `display_path`. Search may match display text; any
result that leads to an action resolves through the row id and native key.

## 7. Safe refusal and diagnostics

This section defines the **fail-closed authority baseline**. It is the first
implementation slice (R11a) and a mandatory prerequisite for schema/scanner
activation: no authority consumer may act on a row whose exact native identity
it cannot establish. Until the representation is authoritative, and permanently
for unrepresentable input, the boundary is:

- **Replacement-character refusal.** A stored path containing U+FFFD cannot
  prove identity. Playback, tag writes, stale removal/reassignment, and export
  all refuse it with a closed unavailable reason until an exact native key
  proves the row. This replaces "silently storing false playback authority."
- **Collision refusal.** On scan/watcher enrollment, if a native path's lossy
  display text already belongs to a row with a different native key, refuse to
  update that row, emit a bounded diagnostic, and (once the schema lands) create
  a distinct row instead. Never overwrite authority.
- **Export refusal.** XSPF export never emits a lossy `display_path` as a
  location. Any non-authoritative row makes the whole export fail closed with
  an `Err` before serialization or atomic persistence begins, leaving the
  destination file unchanged — rows are never omitted into a silently
  incomplete artifact (§6.3); authoritative rows are emitted only from a
  decoded native key. Import accepts a location
  as authority only when it decodes to an exact native key.
- **Closed, redacted diagnostics.** Diagnostics name a category, not raw native
  bytes or absolute paths, consistent with the path-free diagnostics rule in
  `docs/architecture/source-lifecycle.md`. Categories: unrepresentable path,
  over-bound encoding, malformed scheme, duplicate display text, ambiguous
  legacy identity.
- **Localized user-visible reasons** for quarantined/unavailable rows, added to
  every supported locale catalog, mirroring the folder-root unavailable-message
  pattern.

**Exact-display authoritative rows are not refused.** The refusal boundary is
keyed on rows whose display text does not exactly render the native locator:
any display containing U+FFFD (a lossy rendering or a literal replacement
character — indistinguishable at display grain, so both refuse),
`native_path_state` 0 or 3, and `native_path IS NULL`. An authoritative row
(state 1) whose display is exact — valid UTF-8 containing no U+FFFD — has
display text equal to its decoded native locator byte-for-byte, so a
display-path consumer acting on it acts on the same path the native key
decodes to. Such a row is safe for every display-path consumer in every
intermediate rollout state (§9): the action is lossless and grants no false
authority, which is why the baseline refuses nothing about it. Refusing it
would break ordinary valid-UTF-8 paths in intermediate builds for no safety
gain, contradicting this section's "only removes false authority" contract.

This baseline only removes false authority and changes no stored data, so it is
safe to land alone, and it must precede any native-row enrollment.

## 8. Test and fixture contract

All native-name fixtures use `${TMPDIR:-/var/tmp}`. The audio payload is a small
generated/committed WAV (the existing minimal-WAV generator in
`src/local/tag_parser.rs` tests, or a committed `tests/fixtures/audio` payload);
only the filename bytes vary.

Required tests:

1. **Distinct invalid bytes (Linux/unix).** Create `a\xff.flac` and
   `a\xfe.flac` with `OsString::from_vec`; assert two distinct native keys, two
   distinct rows, and that each resolves to its own file. This is the core
   reproduction and must be `#[cfg(unix)]`.
2. **Literal replacement-character collision.** Create a valid UTF-8 file named
   with a literal U+FFFD and an invalid-byte file whose lossy rendering is
   identical; assert distinct native keys and no unique-constraint failure.
3. **Backfill classification.** Construct rows with and without U+FFFD and
   assert `legacy_verified_utf8` vs `quarantined_ambiguous`.
4. **Adoption requires exact evidence; heuristics never adopt.**
   - **4a (mandatory non-adoption trace: missing original / single stranger).**
     Seed an ambiguous legacy row whose display is `a\u{FFFD}.flac`; the
     original file is absent and exactly one different file — `a\u{FE}.flac`,
     or a literal replacement-character file — is observed at the same root
     with identical size and mtime. Assert the row stays
     `quarantined_ambiguous`, its history/rating/playlist bindings are
     unchanged, no playback/write/export authority is granted, and a fresh
     authoritative row is enrolled for the observed file.
   - **4b (exact-key promotion only).** A `legacy_verified_utf8` row is promoted
     to authoritative only when the same canonical native key is re-observed; a
     display-matching but key-different file never promotes, and a state-3 row
     with no retained exact locator never adopts.
5. **Playback resolution.** `resolve_track` on a non-UTF-8 row opens the correct
   native file; a quarantined row returns the closed unavailable error.
6. **Stale removal / membership.** A surviving different file with the same
   display text does not keep a dead row alive; a live non-UTF-8 row is not
   removed.
7. **Rename.** File and directory rename over non-UTF-8 names retarget rows by
   native key without the current collision rejection.
8. **Unicode / normalization.** Supported-platform cases where NFC and NFD (or
   case/symlink variants) are distinct native names must stay distinct; do not
   normalize identity. Assert the display text may differ or coincide without
   changing the key.
9. **Codec unit tests.** Round-trip, canonicality rejection (uppercase hex,
   odd length, NUL, unknown scheme), and the size bound, mirroring
   `identity.rs` tests.
10. **Import/export round-trip (§6.3.1 grammar).** XSPF export/import of a
    non-UTF-8 location preserves the native key. The fixture families, all
    asserting export→import byte-identical native keys (decode-then-re-encode
    equality) and a successful open of the original file, are at least:
    (a) invalid Unix bytes (`a\xff.flac` via `OsString::from_vec`,
    `#[cfg(unix)]`); (b) `%`-bearing names (`50% off.flac`, and a
    `%ff`-spelled name that must NOT be percent-decoded — the hex payload
    carries it literally); (c) separator-lookalike and escape-lookalike
    spellings inside a single name component (a literal `\` in a Unix name, a
    name containing `2F`); (d) malformed Windows UTF-16 (an unpaired
    surrogate) plus drive (`C:`) and UNC (`\\server\share`) prefixes, at
    codec grain through the `windows-utf16le` scheme, mirroring the
    filesystem-free grain of Test 9; and every non-canonical spelling —
    uppercase hex, odd-length payload, embedded NUL, unknown scheme, and an
    ordinary `file:` URI — is refused by import as native authority (§6.3.1).
    Test 10 also covers **unresolved-entry reconciliation**: an import whose
    valid native location matches no currently-indexed track persists
    `match_native_path` (§4.1); once the file appears, orphan reconciliation
    relinks the entry by exact native key — including for an invalid-byte
    filename whose `match_file_path` is U+FFFD-bearing display text — and a
    `NULL` `match_native_path` entry still reconciles through the unchanged
    metadata/duration fallback.
11. **Old-binary / open-database rejection trace (F3).** Simulate a pre-R11
    consumer: a prepared `SELECT file_path FROM tracks` and an insert naming
    `file_path` both fail closed ("no such column"); the
    `native_path_authority_version` startup guard refuses a contract-aware
    binary compiled below the database's authority version; `down()` refuses
    while any row would be ambiguous under the old schema and otherwise
    restores the `file_path` column name, deletes the `schema_capabilities`
    authority singleton row, and resets the mirrored `PRAGMA user_version` to
    the pre-R11 value — assert that after a successful `down()` the
    `schema_capabilities` authority row is absent and `PRAGMA user_version`
    equals the captured pre-R11 value (the numeric marker is restored, not
    absent), so the downgraded database presents as pre-R11 to every
    contract-aware binary (§4.5). Assert the containment scope
    symmetrically: a `SELECT *` and a read naming only surviving columns
    succeed against the rebuilt table, demonstrating that the mechanical
    barrier covers statements naming the removed column, not arbitrary
    pre-R11 statements (§4.5). Assert
    row ids, ratings, play counts, history, and playlist references are
    byte-identical across the upgrade.
12. **Intermediate-version integration matrix (F2, round-5 A2).** For every
    independently landable slice state (R11a baseline only; R11a+R11b; R11b
    without R11c; R11c without R11d), run the resolver, tag-write, export, and
    stale-removal paths against each row class below and assert the stated
    per-consumer outcome — no wrong-file open, no write to an unproven target,
    and no lossy export in any cell:
    - **(a) Invalid-byte row whose display contains U+FFFD:** closed refusal
      from every consumer in every state.
    - **(b) Literal replacement-character row:** closed refusal from every
      consumer in every state — at display grain it is indistinguishable from
      a lossy rendering, so it refuses with the U+FFFD class (§7).
    - **(c) Authoritative native row whose display is not exact (contains
      U+FFFD — lossy or literal) before its consumer has shipped:** closed
      refusal from each consumer until that consumer's native-aware path
      ships (resolver and tag-write until R11c; export until R11d). The
      R11a+R11b cell of this class is the newly-enrolled invalid-byte row and
      is the regression cell that proves F2 stays closed.
    - **(d) Authoritative native row whose display is exact (valid UTF-8, no
      U+FFFD):** the explicitly positive outcome in every state, asserted per
      consumer — in R11a+R11b the resolver opens exactly the path the native
      key decodes to, the tag write targets it, export emits the exact
      display text as a lossless location (the R11d mapping is not required
      for an exact-display row), and stale removal keys membership on it with
      no wrong removal; assert no refusal and no lossy substitution.
      Exact-display rows are safe for display-path consumers in every
      intermediate state because the display text equals the decoded locator
      (§7).
13. **Migration reference preservation and failure injection (rebuild gate).**
    Run migration `000021` against a populated database: several `tracks` rows
    covering states 2 and 3, live `playlist_entries` rows whose non-NULL
    `local_track_id` values reference them, plus ratings, play counts, and
    history. Assert after the migration: playlist binding rows are unchanged —
    exact `(playlist_entries.id, local_track_id)` pair-set equality, so no
    binding became NULL and no two entries' bindings were swapped — track
    ids/ratings/play counts/history are
    byte-identical (the migration-grain form of §8.11's cross-upgrade
    assertion), and `foreign_key_check` is empty. Additionally assert the
    failure paths: (a) a connection where `PRAGMA foreign_keys = OFF` does not
    take effect (read-back not `0`) aborts before `BEGIN` with no writes; (b)
    an injected mid-rebuild failure (unique-index violation during the copy)
    rolls the transaction back to a byte-identical pre-migration database with
    all playlist bindings intact; (c) the migration code path never issues
    `PRAGMA legacy_alter_table`; and (d) the connection epilogue restores
    foreign-key enforcement with a verified read-back, including when the
    migration body returns an error or panics.
14. **Root reauthorization boundary (§5.5).** A library-root reauthorization
    whose destination root is not valid UTF-8 is refused with a closed
    diagnostic before any row is moved; no `library_roots` row is written with
    a lossy destination and no track rows are retargeted. Reauthorization of
    descendants inside a valid UTF-8 destination root proceeds through the
    native codec as §5.5 specifies.
15. **Downgrade reference preservation and failure injection (`down()` rebuild
    gate).** The down()-grain counterpart of Test 13, exercising migration
    `000021`'s `down()` on a populated-playlist database at the pre-downgrade
    state — several `tracks` rows whose `native_path` keys decode exactly to
    their display text (a downgrade must be lossless, so no quarantined or
    ambiguous row is present; the refusal cases stay in Test 11), live
    `playlist_entries` rows whose non-`NULL` `local_track_id` values reference
    them, plus ratings, play counts, and history. Assert after a completed
    `down()`: exact `(playlist_entries.id, local_track_id)` pair-set equality
    across the downgrade — no binding became NULL, none was rebound, and no two
    entries' bindings were swapped — track ids, ratings, play counts, and
    history are byte-identical, the `file_path` column is restored (§4.5), the
    `playlist_entries.match_native_path` column is dropped (§4.1), and
    `foreign_key_check` is empty. Additionally assert the failure paths at
    `down()` grain: (a) a connection where `PRAGMA foreign_keys = OFF` does not
    take effect (read-back not `0`) aborts before `BEGIN` with zero writes; (b)
    an injected mid-rebuild failure rolls the transaction back to a
    byte-identical pre-downgrade database with all playlist bindings intact;
    and (c) the connection epilogue restores foreign-key enforcement with a
    verified read-back, including when the downgrade body returns an error or
    panics.

Physical-platform validation remains separate from automated checks: APFS and
Windows reject invalid-byte filenames, so the end-to-end scan/reproduction is a
Linux check plus documented platform limits, as the issue already states. CI
must gate the non-UTF-8 tests on `cfg(unix)` and skip cleanly elsewhere.

## 9. Rollout plan (follow-up implementation beads)

This design authorizes five bounded slices; none is this bead. Ordering is a
safety contract, not a preference: no slice may make a consumer *more
permissive* than the fail-closed baseline, and schema/scanner activation must
not expose a newly-lossless row to a consumer that cannot prove it.

1. **R11a — fail-closed authority baseline (must land first).** Every authority
   consumer stops trusting display text, per §7: the resolver refuses a
   U+FFFD-bearing display path with a closed unavailable reason instead of
   `PathBuf::from(display_path)`; the tag-write target refuses it; stale and
   watcher removal never use display text as authority for a U+FFFD key (no
   wrong delete/reassign); XSPF export fails closed with an `Err` on any
   U+FFFD or non-authoritative location instead of emitting a false locator or
   a silently incomplete artifact, and import refuses unprovable locations; the UI
   tag-write URI path refuses. This slice only removes false authority, so it is
   safe standing alone and changes no stored data.
2. **R11b — codec + schema + scanner keys (activation).** Shared
   absolute-native-path codec; migration `000021` (rename to `display_path`,
   native columns, the inert `playlist_entries.match_native_path` match
   locator (§4.1), table rebuild, partial unique index, backfill,
   `schema_capabilities` marker); scanner/stale/rename keying by native path.
   Activation is gated on R11a: the binary refuses to write the marker or enroll
   native rows unless the fail-closed baseline is compiled in (§4.5). New rows
   (including invalid-byte paths) enroll with authority; existing consumers
   refuse the lossy-display ones and act on valid-UTF-8 ones through display
   text, which equals their decoded locator (§7), until R11c/R11d give the
   consumers native-aware paths.
3. **R11c — playback + tag-write authority.** Resolver decodes `native_path`;
   tag-write target id-keyed; coordinate the R1 content-revision boundary.
4. **R11d — import/export + Rhythmbox.** Lossless XSPF location mapping
   (§6.3.1); export
   switches from the baseline whole-export `Err` refusal to lossless emission
   only for authoritative rows; import persists the canonical native locator
   of unresolved local entries (`playlist_entries.match_native_path`, §4.1)
   and orphan reconciliation consults it before the metadata fallback
   (§6.3.1); decide and document the Rhythmbox non-UTF-8
   scope.
5. **R11e — legacy cleanup.** Remove any remaining display-as-authority fallback
   once scans prove the native keys; keep `display_path` display-only.

Ordering rationale: R11a closes the active harm by making every consumer
refuse unproven display text — any row whose display does not exactly render
its native locator (U+FFFD-bearing lossy or literal-replacement displays, and
non-authoritative states, §7). Exact-display authoritative rows need no
refusal: their display text equals the decoded locator, so display-path
action on them is lossless in every intermediate state (§7). On that
narrowed-but-precise invariant, R11b may then safely introduce native rows.
Consumers gain lossless capability only after the baseline, never before.
The §7 baseline may be split into independently landable per-consumer commits,
but no schema/scanner activation may precede the complete baseline.

**Intermediate-version integration tests (required).** For each independently
landable state (R11a only; R11a+R11b; R11b without R11c; R11c without R11d), run
the resolver, tag-write, export, and stale-removal paths against (a) an
invalid-byte row whose display contains U+FFFD, (b) a literal
replacement-character row, and (c) an authoritative native row whose display
is not exact — it contains U+FFFD, the lossy-or-literal class a display-path
consumer cannot distinguish — before its consumer has shipped, and assert a
closed refusal; plus (d) an authoritative native row whose display is exact
(valid UTF-8, no U+FFFD), asserting the explicitly positive per-consumer
outcome: the resolver opens exactly the path the native key decodes to, the
tag write targets it, export emits the exact display text as a lossless
location, and stale removal keys membership on it — no refusal, no lossy
substitution. Exact-display rows are safe in every intermediate state because
the display text equals the decoded locator (§7); the refusal classes are
exactly the rows whose display does not. This proves each slice is
safe alone, not only the final architecture.

## 10. Open questions and coordination

- **Root key lossiness.** `library_roots.path` remains a lossy `String` PK.
  This contract refuses a non-UTF-8 root and keeps roots valid-UTF-8. Whether to
  later give roots a native key is a root/scanner-owner decision, explicitly out
  of scope here.
- **Rhythmbox non-UTF-8.** Decided in R11d: accepted losslessly on Unix and
  matched by its exact native bytes (§0, "Rhythmbox locations").
- **R1 / #248 interface.** The exact field/function through which the decoded
  native path and the content revision cross into tag-write authority is owned
  by R1; R11 supplies the locator and will not duplicate R1's revision logic.
- **Two colliding rows in the UI.** Confirm the localized presentation for
  identical display text that resolves to distinct files.
- **Migration table rebuild on large libraries.** The rebuild copies every
  `tracks` row; measure against the library-size budget record and split
  backfill from the rebuild if needed. The marker write stays in the same
  transaction as the rebuild so no half-activated schema is observable.
- **Release gating for the compatibility break.** The `file_path` →
  `display_path` rename plus the authority marker make an upgraded database
  unusable by pre-R11 binaries. The release that ships R11b must state this,
  name the supported `down()` downgrade, and keep non-Dependabot auto-merge off
  as the operator requires.

## 11. Alternatives considered

- **Keep lossy strings, disambiguate display text with a suffix.** Rejected:
  it fabricates display distinctions, leaves playback/tag-write authority lossy,
  and does not preserve identity.
- **Replace `TrackId` with the encoded path.** Rejected: local track identity is
  already the stable DB UUID; changing it would break queues, history, ratings,
  and playlist references for no benefit. R11 changes the locator, not the
  identity.
- **Refuse all non-UTF-8 paths (boundary only).** Rejected as the sole answer:
  it is honest but needlessly drops a class of the user's media. It is retained
  as the permanent boundary for unrepresentable input and as the interim rule.
- **Root-relative native keys only.** Considered; absolute native keys preserve
  current root semantics with less churn. Root-relative identity can be a later
  refinement if root relocation needs it.

## 12. Acceptance mapping

Each acceptance item, with the sections where it is satisfied:

- Versioned reversible representation or explicit boundary — §1, §3, §7
- Display text separated from authoritative identity (enforced by the column
  rename) — §1, §3.4, §4.1, §4.2, §5, §6.4
- Preserve IDs/history/ratings/playlists only where exact identity is provable —
  §2.1, §4.2, §4.3, §5.4, §8.4a, §8.13, §8.15
- Quarantine ambiguous legacy rows, no guessing (heuristics withdrawn) — §4.3,
  §4.4, §5.4, §8.4a
- Scanner lookup/reconciliation, migration, playback, tag writes, import/export —
  §4, §5, §6
- Linux fixtures: invalid bytes, literal replacement collisions,
  Unicode/normalization, rename — §8
- Safe rejection/diagnostics until lossless support — §7, §8.14
- No lossy consumer exposed to newly encoded rows (fail-closed-first) — §7, §9,
  §8.12
- Older-binary / version-guard containment (no false authority re-enabled) —
  §4.2, §4.5, §8.11

## 13. Corrective revision mapping (independent review of `16140be0`)

This revision answers the three P1 findings in
`refinery-20260917-tr-ldhwt/corrective-instructions.md`. For each finding: the
required correction, where the design changed, and the validation added.

### F1 — single-candidate size/mtime legacy adoption guesses identity

- **Required correction:** Adoption must rest on independently retained exact
  evidence, or the row stays quarantined and the observed file enrolls fresh;
  align the state machine, acceptance mapping, and fixture 4; add the
  missing-original/single-stranger trace
- **Where changed:** Withdrew the §5.4 one-to-one size/mtime rule; made state 3
  terminal absent an exact retained key; updated the §4.4 machine, §12 mapping,
  and §8.4 fixtures
- **Validation added:** §8.4a mandatory non-adoption trace; §8.4b
  exact-key-only promotion

### F2 — staged rollout exposes lossy consumers to newly lossless rows

- **Required correction:** Every authority consumer must fail closed first, or
  activation and consumer switches must be atomic; specify export handling and
  rollback/restart; add intermediate-version integration tests
- **Where changed:** Split out the §7 fail-closed baseline as R11a and gated
  schema/scanner activation (R11b) on it; made export refusal part of the
  baseline; specified the single-transaction marker write and restart behavior;
  added the §9 intermediate matrix
- **Validation added:** §8.12 per-slice refusal matrix; §8.6 stale-removal
  refusal; §9 ordering

### F3 — older-binary compatibility re-enables false authority

- **Required correction:** A real supported-version/startup guard or a
  demonstrable compatibility barrier; remove the SQL-compatibility claim; add
  an old-binary/open-database rejection trace; separate downgrade from
  reopening
- **Where changed:** Rewrote §4.5: `schema_capabilities`/`user_version` guard,
  `file_path` → `display_path` carrier removal, no compatibility claim,
  `down()` only as downgrade, transactional rollback
- **Validation added:** §8.11 old-binary rejection trace and intact-history
  assertion

Nothing in this revision expands product behavior; every change makes the
contract stricter. The mechanical check results recorded at `16140be0` remain
historical; the next independent re-review should evaluate this corrected head.

### 13.1 Revision 3 mapping (independent review of `bc49dbe5`)

Revision 3 answers the migration reference-loss finding in
`refinery-20260917-tr-ldhwt-migration/corrective-instructions.md`
(exact head `bc49dbe514334e94c081e3156ab97a12df11f066`). Fields: the finding,
the required correction, where the design changed, and the validation added.

#### M1

- **Finding:** the §4.2 rebuild toggled `foreign_keys` inside the transaction
  (a change SQLite silently ignores) or proposed `legacy_alter_table` semantics
  (which do not disable `ON DELETE` actions), so `DROP TABLE tracks` fired
  `playlist_entries.local_track_id ON DELETE SET NULL` undetected;
  `foreign_key_check` stayed empty because NULL is legal
- **Required correction:** Specify an executable connection/transaction
  sequence: FK suppression set and read-back verified on the dedicated
  connection **before** `BEGIN`; populated preservation plus
  `foreign_key_check` gates inside the transaction before `COMMIT`; restore
  with verified read-back on every exit path; `legacy_alter_table` banned with
  the reproduction rationale; require populated preservation and
  rollback/failure tests, not only `foreign_key_check`
- **Where changed:** Rewrote §4.2 as steps 0–8 (connection prelude,
  in-transaction preservation gate, connection epilogue) with the explicit
  `legacy_alter_table` ban; extended the §4.5 rollback/restart contract;
  updated the §12 mapping
- **Validation added:** §8.13 populated preservation + failure-injection
   tests: pre-`BEGIN` abort on failed suppression, mid-rebuild rollback to a
   byte-identical database with bindings intact, no `legacy_alter_table`
   issued, verified FK restore on success/error/panic; §12 preservation row
   cites §8.13

### 13.2 Revision 4 mapping (round-2 review of `6218ec03`)

Revision 4 answers the five valid unresolved review threads verified in
`refinery-20260918-6218ec03-tr-ldhwt/corrective-round2-findings.md` (PR #283
at head `6218ec030b8c36055d1212c299e699304455318f`). All corrections are
doc-only; labeled R2-F1…R2-F5 to distinguish them from the §13 Revision-2
findings.

#### R2-F1 — root reauthorization dropped the permanent root UTF-8 boundary

- **Finding:** §5.5 instructed that root reauthorization "no longer needs to
  reject non-UTF-8 destinations" and the appendix routed it to the native
  codec, so an invalid-byte destination root would be accepted and persisted
  through the lossy `library_roots.path` key — re-creating the exact
  lossy-root collapse R11 removes. It contradicted the permanent §1 root
  boundary, §7, and the appendix's own "unchanged (root boundary)" rows.
- **Required correction:** the destination root keeps the explicit UTF-8
  refusal (it is a root, not a descendant); only descendant track/playlist
  paths gain native-codec retargeting; add the required refusal test note.
- **Where changed:** rewrote the §5.5 root-reauthorization bullet; corrected
  the Appendix A row to "unchanged: destination root keeps the UTF-8
  refusal"; added the §8.14 reauthorization-boundary test; §12
  safe-refusal row cites §8.14.
- **Validation added:** §8.14 — refusal of a non-UTF-8 destination root with
  no rows moved, and codec retargeting of descendants inside a valid UTF-8
  root.

#### R2-F2 — preservation gate could not detect swapped bindings

- **Finding:** the §4.2 step-5 gate compared only the `playlist_entries` row
  count and the multiset of non-NULL `local_track_id` values; swapping two
  entries' track bindings preserves both and would pass, contradicting the
  step's own "no binding may change".
- **Required correction:** snapshot and compare exact
  `(playlist_entries.id, local_track_id)` pairs before and after the rebuild;
  require pair-set equality before `COMMIT`, keeping the row-count, track
  id-set, and `foreign_key_check` clauses.
- **Where changed:** rewrote §4.2 step 5 around the exact binding-pair
  snapshot with explicit swap detection; strengthened the §8.13 assertion to
  the same pair-set equality.
- **Validation added:** §8.13 binding assertion now fails on any rebind,
  including swaps, not only on NULL-ing.

#### R2-F3 — state diagram implied migration writes state 1

- **Finding:** the §4.4 diagram's top arrow showed "migration →
  authoritative (1)" for a "(none)" origin, while §4.2 step 3 and §4.3
  guarantee the migration never writes state 1 — backfill terminates in
  state 2 (U+FFFD-free) or state 3 (U+FFFD).
- **Required correction:** relabel the diagram: the backfill path terminates
  in state 2 (state 3 for U+FFFD); state 1 is entered only by exact-key
  re-observation of a state-2 row, an exact retained key for a state-3 row,
  or new post-migration enrollment; no direct migration→1 arrow.
- **Where changed:** redrew the §4.4 diagram and added the explicit
  "migration never writes state 1" paragraph beneath it.
- **Validation added:** none beyond the diagram/text consistency; §4.2
  step 3, §4.3, and §4.4 now state the same transition set.

#### R2-F4 — older-binary containment overstated

- **Finding:** §4.5 claimed "two independent mechanisms enforce" that a
  pre-R11 binary is rejected, but the version guard is read by contract-aware
  binaries only, and carrier removal fails statements only when they name
  `file_path` (`SELECT *` and reads of surviving columns prepare and execute
  fine). No executable barrier rejects an arbitrary pre-R11 binary.
- **Required correction:** narrow the claim to what the mechanisms deliver —
  version-check rejection of contract-aware older binaries, and
  statement-preparation failure for anything naming `file_path` — and state
  plainly that an arbitrary pre-R11 binary is unsupported-but-not-
  mechanically-rejected unless it names the removed column.
- **Where changed:** rewrote the §4.5 intro and both mechanism descriptions
  with the exact scope; aligned §1's carrier-removal sentence; updated the
  §8.11 trace to assert the scope symmetrically (`SELECT *` succeeds).
- **Validation added:** §8.11 now asserts both the barrier (statements naming
  `file_path` fail) and its boundary (statements not naming it succeed).

#### R2-F5 — export "omits" contradicted the fail-closed baseline

- **Finding:** §6.3 allowed export to "omit or diagnose" non-authoritative
  rows; omission silently produces an incomplete playlist artifact, which is
  not failing closed and contradicts §1, §4.4, and the §7 baseline.
- **Required correction:** encountering any non-authoritative row makes the
  whole export return an `Err` before serialization or atomic persistence
  begins, leaving the destination file unchanged; existing UI `Err` handling
  surfaces the failure; drop "omits".
- **Where changed:** rewrote the §6.3 export bullet, the §7 export-refusal
  bullet, and the §9 R11a slice description to the all-or-error contract.
- **Validation added:** §8.12's per-slice matrix already asserts "no lossy
  export"; its refusal is now specified as whole-export `Err` with the
  destination unchanged.

Nothing in this revision expands product behavior; every change makes the
contract stricter. Threads stay unresolved until this head lands and the five
fixes are independently re-verified.

### 13.3 Revision 5 mapping (round-3 review of `8f1a784f`)

Revision 5 answers the two valid unresolved review threads verified in
`refinery-20260918-8f1a784f-tr-ldhwt/corrective-round3-findings.md` (PR #283
at head `8f1a784f3973b92c05ac72fbca2bc9d7c3af56e4`). All corrections are
doc-only; labeled N1–N2 to match the findings report.

#### N1 — blanket older-binary rejection guarantee contradicted the corrected containment

- **Finding:** the §4.5 downgrade paragraph stated that reopening the upgraded
  database with an older binary "is refused by the guard," while the R2-F4
  corrected scope directly above it states the version guard is read by
  contract-aware binaries only — an arbitrary pre-R11 binary is exactly the
  case the guard does not stop. The sentence promised an executable open-time
  barrier the design does not provide, and release/downgrade planning relying
  on it would be wrong.
- **Required correction:** qualify the sentence — reopening with an older
  contract-aware binary is refused by the supported-version startup guard; an
  arbitrary pre-R11 binary is contained only by the statement-preparation
  failure when its statements name `file_path`, and is otherwise
  unsupported-but-not-mechanically-rejected.
- **Where changed:** rewrote the §4.5 reopening sentence into the explicit
  contract-aware/pre-R11 split, tied to the scoped items 1–2 above it.
- **Validation added:** none beyond consistency; the sentence now restates
  the §4.5 items 1–2 scope, and §8.11 already asserts the barrier and its
  boundary symmetrically.

#### N2 — `down()` never reverted the authority markers

- **Finding:** §4.5 required `down()` to restore the `file_path` column name,
  refuse ambiguous rows, and be transactional/idempotent, but never required
  deleting or resetting the `schema_capabilities` authority singleton row and
  the mirrored `PRAGMA user_version` that `up()` writes last (§4.2 step 6). A
  successful lossless downgrade would leave an authority-v1 marker on a
  pre-R11 schema with no native-path columns; a contract-aware open would
  then see authority declared where the contract's columns do not exist.
- **Required correction:** require `down()` to delete/reset both markers
  atomically with the table rebuild in the same transaction; state that a
  downgraded database presents as pre-R11 (authority marker absent) to
  contract-aware binaries; add a §8 validation note asserting both markers
  are absent after a successful `down()`.
- **Where changed:** extended the §4.5 `down()` paragraph with the atomic
  marker-reversion requirement and the pre-R11 presentation statement; added
  the marker assertions to §8's `down()` validation note.
- **Validation added:** §8 now asserts that after a successful `down()` the
  `schema_capabilities` authority row is absent and `PRAGMA user_version`
  equals the captured pre-R11 value — the numeric mirror is restored, not
  absent, so the downgraded database presents as pre-R11 to every
  contract-aware binary.

Nothing in this revision expands product behavior; every change makes the
contract stricter. Threads stay unresolved until this head lands and the two
fixes are independently re-verified.

### 13.4 Revision 6 mapping (round-4 review of `76ecfab4`)

Revision 6 answers the valid unresolved review thread verified in
`refinery-20260919-76ecfab4-tr-ldhwt-round4/corrective-round4.md` (PR #283 at
head `76ecfab4bbe8a197d52ecd945e39368852843921`). All corrections are
doc-only; labeled j9R3F to match the review thread.

#### j9R3F — `down()` was never required to use §4.2's FK-safe rebuild protocol

- **Finding:** §4.5 specified the downgrade only as "transactional and
  idempotent" with the authority-marker reversion in the same transaction as
  the table rebuild, and the Rollback/restart paragraph scoped its protocol
  citation to "§4.2 steps 1–7" — `up()` steps only. Nothing required
  `down()`'s `tracks` rebuild to use §4.2's preservation protocol. On a
  populated-playlist database, a downgrade rebuild run with foreign-key
  enforcement active on the migration connection fires
  `playlist_entries.local_track_id`'s `ON DELETE SET NULL` (`fk_entry_local_track`,
  §2.1) and permanently nulls every playlist binding — damage
  `PRAGMA foreign_key_check` cannot see, because a NULL binding is legal. Test 13
  (§8.13) asserted the pair-set gate and the suppression failure paths for
  `up()` only; no down()-grain counterpart existed.
- **Required correction:** §4.5 must require `down()` and its dedicated
  migration connection to use the same preservation protocol as `up()` — the
  pre-BEGIN `PRAGMA foreign_keys = OFF` with verified read-back, the exact
  `(playlist_entries.id, local_track_id)` binding-pair gate before and after
  the rebuild, and the verified restoration of `PRAGMA foreign_keys` on the
  success, error, and panic paths. A down()-grain test counterpart to Test 13
  must assert, on a populated-playlist database at the pre-downgrade state:
  pair-set equality across a completed `down()`; that the read-back-not-zero
  abort leaves zero writes; that an injected mid-rebuild failure rolls back
  with bindings intact; and that the epilogue restores enforcement even on
  failure.
- **Where changed:** added the "The downgrade rebuild runs the same
  preservation protocol as the upgrade" requirement to §4.5's `down()`
  paragraph, citing the `ON DELETE SET NULL` hazard and the §4.2 steps 0, 5,
  and 8 protocol; extended the Rollback/restart paragraph so `down()`'s
  rebuild shares the single-transaction structure with the prelude/epilogue
  outside it; added the down()-grain Test 15 to §8.
- **Validation added:** §8.15 — the `down()` rebuild gate: pair-set equality
  across a completed `down()` on a populated-playlist database, the
  read-back-not-zero abort leaving zero writes, the injected mid-rebuild
  failure rolling back with bindings intact, and the epilogue restoring
  enforcement with a verified read-back on error and panic paths.

Nothing in this revision expands product behavior; every change makes the
contract stricter. The thread stays unresolved until this head lands and the
fix is independently re-verified.

### 13.5 Revision 7 mapping (round-5 review of `adc85ffb`)

Revision 7 answers the two P2 findings verified first-hand in
`refinery-20260919T1310Z-adc85ff-tr-ldhwt-round5/report.md` (PR #283 at head
`adc85ffbece5e7b859a1c52fae05f25a95c47a6d`; threads j_WFJ and j_WFM, both
answering @codex at the exact head). All corrections are doc-only; labeled A1/
A2 to match the review report.

#### A1 (thread j_WFJ) — the lossless XSPF URI encoding was claimed but never defined

- **Finding:** §6.3's export bullet claimed the location used "a canonical
  percent-encoded form of the native bytes" with "the exact mapping defined
  with the codec", but no codec section defined any mapping — §10 still
  listed "XSPF percent-encoding details" as an open question while §9's R11d
  was authorized on top of it. Which code units are encoded, how separators,
  `%`, drive/UNC prefixes, and platform tags are represented, and how import
  distinguishes the encoding from an ordinary file URI were all unspecified.
- **Required correction:** define the canonical grammar with its inverse and
  round-trip fixtures (or refuse unrepresentable paths and withdraw the
  claim), and delete or retarget the §10 open item.
- **Where changed:** added §6.3.1 — the location grammar
  `native-scheme ":" lowercase-hex` reusing §3.1's three scheme tokens
  verbatim (the scheme token is the platform tag), the total escape set
  (every code unit hex-encoded, so `%`, separators, and drive/UNC prefixes
  never appear raw and no percent-escape processing applies), encode via
  `NativePath::encode_absolute` with the §3.3 bound checked at encode time,
  import canonicality by decode-then-re-encode equality with closed refusal
  of non-canonical spellings, and the scheme-token distinction from ordinary
  URIs (a valid local `file:` URI keeps today's exact path-first match;
  only a location that fails to decode to a local path, a non-local scheme
  such as `http:`, or an absent location flows to the unchanged fingerprint
  fallback);
  §6.3's export and import bullets now cite §6.3.1 and state the
  intermediate-state exact-display export rule; §9's R11d cites §6.3.1; the
  §10 open item is deleted (the mapping is defined, so no authorized slice
  depends on an open question).
- **Validation added:** Test 10's explicit round-trip fixture families —
  invalid Unix bytes, `%`-bearing names (never percent-decoded), separator-
  and escape-lookalike spellings inside a name component, malformed Windows
  UTF-16 plus drive/UNC prefixes at codec grain, and import refusal of every
  non-canonical spelling including ordinary `file:` URIs.

#### A2 (thread j_WFM) — the intermediate matrix demanded refusals the baseline never performs

- **Finding:** §9's mandatory intermediate matrix required a closed refusal
  for "(c) an authoritative native row before its consumer has shipped", and
  the ordering rationale claimed consumers "already fail closed for anything
  they cannot prove". But every §7/§6.3 mechanism keys refusal on U+FFFD
  display text, `native_path_state` 0/3, or NULL `native_path` — a newly
  enrolled authoritative row (state 1) whose native path is valid UTF-8 has
  exact display text and passes every defined check, so in R11a+R11b the
  display-path consumers act on it instead of refusing, contradicting the
  letter of class (c) and the fail-closed claim.
- **Required correction:** either the baseline refuses state-1 rows per
  unshipped consumer, or the invariant and matrix are narrowed to rows whose
  display is not exact with an explicit exact-display safety statement; the
  §8.12 matrix must state the class-(c) row shape and the per-consumer
  refusal/no-refusal expectation either way.
- **Choice and where changed:** the design narrows the invariant and matrix
  (the second option). Refusing exact-display rows would break ordinary
  valid-UTF-8 paths in intermediate builds for no safety gain, contradicting
  §7's "only removes false authority" contract — for an exact-display row
  the display text equals the decoded locator, so display-path action is
  lossless and grants no false authority. §7 gains the explicit
  "Exact-display authoritative rows are not refused" paragraph defining the
  refusal boundary (U+FFFD-bearing lossy or literal displays, state 0/3,
  NULL `native_path`) and the exact-display safety statement; §9's ordering
  rationale states the narrowed invariant precisely and drops the overbroad
  "anything it cannot prove" claim; §9's R11b bullet states per-row-class
  intermediate behavior; §9's intermediate-matrix paragraph narrows class
  (c) to authoritative rows whose display contains U+FFFD and adds class
  (d) with the positive per-consumer assertions.
- **Validation added:** §8.12 (Test 12) rewritten as the per-class,
  per-consumer matrix — (a)/(b) refuse in every state; (c) refuses per
  consumer until that consumer ships, with the R11a+R11b newly-enrolled
  invalid-byte cell pinned as the F2 regression cell; (d) asserts the
  explicitly allowed-and-lossless outcome per consumer in every state,
  including the required R11a+R11b valid-UTF-8 state-1 row through resolver,
  tag-write, export, and stale-removal.

Nothing in this revision expands product behavior; the XSPF grammar makes an
implicit claim explicit and the rollout invariant more precise. The threads
stay unresolved until this head lands and the fixes are independently
re-verified.

### 13.6 Revision 8 mapping (round-7 review of `f26850cc`)

Revision 8 answers the two findings verified first-hand in
`refinery-20260919-f26850c-tr-ldhwt-round7/review.md` (PR #283 at head
`f26850cc41eb75fc1e71a38f108dfe14a6c18ad4`; threads R7-A1 and R7-A2). All
corrections are doc-only; labeled A1/A2 to match the review report.

#### A1 (thread R7-A1) — the §6.3.1 bullet and §13.5 recap misstated `file:` matching

- **Finding:** the §6.3.1 distinction bullet and the §13.5 recap claimed that
  `file:`/`http:` URIs "flow to the unchanged fingerprint fallback ... exactly
  as today". Factually wrong: `apply_xspf_field` decodes a valid local `file:`
  location via `uri_to_file_path` into `ImportedTrack.file_path`, and
  `ImportedTrackMatchIndex::find` exact-matches that path FIRST, with the
  normalized metadata/duration fingerprint only on path miss
  (`playlist_io.rs:639-644`); README.md:610-616 documents the same contract.
  As written, the design routed valid local `file:` locations past exact path
  matching — and because XSPF metadata is optional, a location-only entry
  would reach `find` with empty title/artist and return None, permanently
  unmatched.
- **Required correction:** specify that import decodes valid local `file:`
  URIs into the native key and exact-matches them FIRST (today's precedence,
  now authority-grade); only malformed, non-local, or absent locations flow
  to the unchanged fingerprint fallback. Fix the §6.3.1 bullet and the
  §13.5 recap.
- **Where changed:** §6.3.1's distinction bullet states the unchanged
  `uri_to_file_path` decode (`playlist_io.rs:754-766`) and the exact
  path-first match (`playlist_io.rs:639-644`), authority-grade under §5,
  with only undecodable, non-local, or absent locations on the fingerprint
  fallback; the §13.5 recap is corrected to match. The native-scheme
  canonicality rules (round-6 approved) are untouched.

#### A2 (thread R7-A2) — unresolved entries persisted only a lossy locator for reconciliation

- **Finding:** for an imported native-scheme location matching no
  currently-indexed track, the design persisted only
  `playlist_entries.match_file_path` as locator evidence. Orphan
  reconciliation (`playlist_manager.rs:1097-1118`) matches solely from
  `match_title/artist/album`, `match_file_path`, and `match_duration_secs`;
  for an invalid-byte filename that field is U+FFFD-bearing lossy display
  text, so the decoded native locator was discarded at import time and the
  entry could never exact-match when the track reappeared (rescan or library
  rebuild) — contradicting the bullet's own "never the sole authority" rule
  and the design's lossless import/export goal.
- **Required correction:** persist a canonical native-key match field for
  unresolved local playlist entries at import (or an equivalent durable
  native-locator store) and have reconciliation consult it before the
  metadata fallback; keep `match_file_path` as display text.
- **Where changed:** new `playlist_entries.match_native_path` column (§4.1)
  created by migration `000021` as a plain `ADD COLUMN` (no rebuild, no
  foreign-key interaction) and dropped by `down()` (§4.5); import persists
  the canonical native key of an unresolved entry's decoded locator and
  orphan reconciliation consults it FIRST, before the unchanged
  metadata/duration fallback (§6.3.1); the column stays inert until R11d
  activates the write/read pair (§9); Test 10 gains the reconciliation
  fixture family and Test 15 asserts the `down()` drop.

Nothing in this revision expands product behavior beyond the two corrected
contract points: the `file:` path-first statement restores today's documented
precedence, and the persisted native locator replaces silent identity loss
with an exact relink. The threads stay unresolved until this head lands and
the fixes are independently re-verified.

## Appendix A — Lossy conversion inventory (`src/local/`)

Grounded at the design commit; implementation must convert each to the native
key. The `file_path` column is renamed `display_path` by this contract; the
entries below name the legacy identifier as it exists at the design commit.

| Location | Current lossy use | New authority |
| --- | --- | --- |
| `tag_parser.rs:169` | `ParsedTrack.file_path` | carry native key + display |
| `engine.rs:3892-3893` | scan dedup + `on_disk_paths` | native-key set/map |
| `engine.rs:2114,2184,2237` | dir-rename observed/destination keys | native-key set |
| `engine.rs:2318-2323` | stale membership | native-key test |
| `engine.rs:4759` | watcher removal lookup | native-key lookup |
| `engine.rs:5902,5936,6020` | dir-rename surplus / removal events | native key |
| `engine.rs:6400-6444` | file rename retarget | native key |
| `engine.rs:6504-6573` | dir rename prefix/join | native key |
| `engine.rs:1180-1182,1233` | root reauthorization non-UTF-8 refusal | unchanged; see §5.5 |
| `engine.rs:2753,2868,2953,2989` | `library_roots.path` keys | unchanged (root boundary) |
| `engine.rs:3647,3705,4343,4356` | `library_roots.path` keys | unchanged (root boundary) |
| `resolver.rs:353` | playback `PathBuf::from(file_path)` | decode `native_path` |
| `playlist_io.rs:89,732,754-766` | XSPF location encode/decode | lossless mapping |
| `playlist_io.rs:591-700` | import match index | native key, then fingerprint |
| `rhythmbox_import.rs:1534` | non-UTF-8 refusal | lossless on Unix (R11d) |
| `rhythmbox_migration.rs:1026-1264` | path string matching | native key |
| `ui/window.rs:4622-4624` | display-URI tag target | id-keyed lookup |
| `ui/context_menu.rs:1349-1354` | display-URI tag target | id-keyed lookup |
