# Remembered server credentials

- Status: implemented
- Decision date: 2026-12-27
- Tracking issue: [#529](https://github.com/jm2/tributary/issues/529)
- Code: [`src/server_credentials.rs`](../src/server_credentials.rs) (storage, encoding, ordered
  queue), [`src/ui/remembered_credentials.rs`](../src/ui/remembered_credentials.rs) (dialogs,
  sign-in, forget), and [`src/credentials.rs`](../src/credentials.rs) (the native keyring plumbing
  shared with Last.fm)

A saved server can remember the secret it needs, so clicking it signs in without the login dialog.
The feature is opt-in, per server, and uses only the operating system's own protected credential
store. There is no fallback storage of any kind.

## What the user sees

- The Add Server dialog, and the login dialog of a saved server, have a **Remember password** box.
  It always starts unticked. Discovered servers never show it, and neither do Android or any other
  platform without a native store.
- Ticking the box in Add Server checks the keyring at once. If the keyring can't be opened, the box
  unticks itself and an inline note says why. In the login dialog the note appears, with the box
  disabled, when the keyring didn't answer the lookup that came before the dialog.
- After the server accepts the credentials, the secret is saved. If that write fails, a toast says
  the password wasn't saved; nothing pretends to have saved it.
- Clicking a saved server with remembered credentials signs in without a dialog. If the server
  rejects them, the entry is deleted and the login dialog opens.
- Right-clicking a saved server offers **Forget Saved Password**, which deletes the entry at once
  and says whether there was one. Removing a server deletes its entry too, and says so only if the
  keyring couldn't be reached.
- Saved servers still don't connect at startup, so the keyring is never touched, and no unlock
  prompt can appear, until the user clicks a saved server, adds one, or forgets one.

## Threat model

Protected against:

- **Disclosure at rest.** `servers.json`, the SQLite database, settings and logs never hold a
  secret. The secret lives only in the native store, encrypted by the operating system and unlocked
  with the user's session.
- **Disclosure to other processes over the session bus.** On Linux the Secret Service session is
  negotiated with Diffie-Hellman (`crypto-rust`), so secrets don't cross D-Bus in plain text. The
  item's lookup attributes are not encrypted, so they name only Tributary's service and an opaque
  account: the server's `SourceId`, never its host, user name or anything secret.
- **Replay to another host.** Each entry stores the backend type and canonical base URL it was
  accepted by. It is used only when the saved server still has exactly that endpoint; otherwise it
  is refused and deleted. The entry is also bound to its `SourceId`: an endpoint-derived ID can only
  hold an entry for its own endpoint, and built-in IDs can hold none.
- **Leaks through diagnostics.** Secret-bearing types print `[REDACTED]` in `Debug`, errors are fixed
  categories without platform detail, and log lines carry no fields from a secret or an endpoint.
- **Lingering secrets in memory.** Passwords and tokens are held in `ProtectedString` and the encoded
  record in `Zeroizing` buffers, which are wiped on drop. User names and user IDs are wiped when
  their secret is dropped.
- **Malformed or hostile entries.** Records have a version byte and strict lengths, are capped at
  16 KiB, and must decode to the exact canonical endpoint spelling. Tokens and IDs are limited to
  a visible-ASCII alphabet because they travel in HTTP headers. Anything else fails closed: the
  entry is deleted and the dialog opens.

Not protected against: malware running as the user while the keyring is unlocked, or anyone who can
unlock the user's keyring. That is the same boundary as every other application using the store.

## What is stored

Service `io.github.jm2.tributary.server`, account `<SourceId>`, one entry per saved server.
Last.fm uses a different service, so the two can never address each other's entries.

| Server | Secret | Why |
| --- | --- | --- |
| Subsonic | User name and password | Token authentication sends `md5(password + salt)` with a fresh salt on every request, and servers that need the plain-text fallback receive the password itself, so there is no reusable token to store instead. |
| Jellyfin | User ID and the access token from `AuthenticateByName` | Revocable. The password is never stored. |
| Plex | The `X-Plex-Token` from the plex.tv sign-in | Revocable at plex.tv by signing the device out. The plex.tv password is never stored. |
| DAAP | The share password | DAAP has no token. |

Encoding, version 1 (lengths are big-endian `u16`; the last field runs to the end):

```text
u8 version | u8 backend | endpoint length | canonical endpoint
  Subsonic: user name length | user name | password
  Jellyfin: user ID length   | user ID   | access token
  Plex:     token
  DAAP:     password
```

## Lifecycle

- **Save.** A connection the user asked to remember hands the accepted secret to the GTK thread.
  It is saved only if the row is still that saved server, at the same endpoint, still holds its
  saved-server claim, and hasn't been forgotten since the sign-in started. Jellyfin and Plex save a
  token, never the password. A Jellyfin session that was saved is no longer signed out when
  Tributary closes; one that wasn't saved still is.
- **Add Server.** Submitting the dialog first deletes anything an earlier session remembered for the
  same server, so an unticked box means nothing stays remembered, and a ticked one means only what
  the server accepts now is.
- **Use.** Clicking a saved server looks its entry up off the GTK thread, then signs in through the
  configured URL only, never a discovery route.
- **Invalidate.** If the server rejects remembered credentials (Subsonic error 40, HTTP 401, or a
  DAAP 401/403), the entry is deleted, the row uses the dialog for the rest of the session, and the
  dialog opens. A timeout or an unreachable server keeps the entry for the next try. Jellyfin and
  Plex report HTTP 403 as a connection failure, so a 403 keeps the entry; Forget Saved Password
  removes it.
- **Endpoint change.** An entry whose endpoint no longer matches the saved server is never used. It
  is deleted when it's found.
- **Forget or remove.** The entry is deleted. A remembered Jellyfin session is signed out on the
  server first (best effort, bounded by the client's deadlines), and a live connection is ended
  before that. Plex tokens can be revoked at plex.tv.

All keyring work runs one job at a time, in the order it was requested, on Tokio's blocking pool.
A removal queued after a save therefore always deletes what the save wrote, and a lookup that
discards a stale entry, or a forget that signs a session out before deleting it, can't be
interleaved with another request.

## Failure modes

| Situation | What happens |
| --- | --- |
| No native store (no Secret Service, unsupported platform) | Android and other platforms show no box. On a desktop without a running store, ticking the box unticks it with a note, and the login dialog shows the box disabled with the note. Sign-in works as before. |
| Locked store | The store may show its own unlock prompt when a saved server is clicked. If it stays locked, the login dialog appears with the box disabled. While the prompt is open, other keyring work and other server sign-ins wait for it, as they wait for an open login dialog. |
| Access denied | Treated as unavailable: the dialog is used and nothing is saved. |
| Write fails after the server accepted the credentials | A toast says the password wasn't saved. A minted Jellyfin session stays owned and is signed out at close. |
| Delete fails on forget or removal | A toast says the keyring couldn't be reached, so any saved password wasn't removed. |
| Unreadable or foreign entry | Deleted, and the dialog opens. |

## Why there is no fallback

A file, the database, an environment variable or an obfuscated store would hold a reusable secret
with none of the protection of the native store: readable by any process running as the user,
copied into backups and support bundles, and recoverable with no unlock. The owner's decision for
this feature is hardened native keyrings only, nothing below current security practice. Where the
native store isn't available, Tributary asks for the password each time, exactly as it did before
this feature.
