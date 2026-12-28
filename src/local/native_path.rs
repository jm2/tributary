//! Lossless storage form of a local library file's native path (#258).
//!
//! A library row keeps its file's location in two forms:
//!
//! - `tracks.native_path`, the authoritative key: a versioned, reversible
//!   encoding of the exact native path ([`encode`] and [`decode`]). Lookups,
//!   uniqueness, playback, tag writes, renames and stale removal use it.
//! - `tracks.file_path`, display text ([`display_text`]): readable, but lossy
//!   for a name that is not valid UTF-8, and so possibly shared by two
//!   different files. It is used only for presentation, sorting and search.
//!
//! The key is one tag byte naming the platform and format version, followed
//! by the path's native code units:
//!
//! | Tag    | Format     | Payload                                            |
//! | ------ | ---------- | -------------------------------------------------- |
//! | `0x01` | Unix v1    | the raw `OsStr` bytes                              |
//! | `0x02` | Windows v1 | UTF-16 code units, little-endian; unpaired surrogates allowed |
//!
//! A later incompatible format must take a new tag; an existing tag is never
//! reinterpreted. Decoding fails closed on an unknown tag, a key from another
//! platform, or any non-canonical payload, and never falls back to display
//! text.
//!
//! Only canonical keys exist: an absolute path below a filesystem root, with
//! no `.` or `..` component, no empty component (`//`, a trailing
//! separator), and no NUL. [`encode`]
//! normalizes separators the way [`Path::components`] does and refuses
//! everything else, and [`decode`] accepts a key only if re-encoding the
//! decoded path reproduces it byte for byte. A decoded key therefore can never
//! name a parent directory, and two keys are equal exactly when the paths
//! have the same components. Nothing is case-folded or Unicode-normalized:
//! NFC and NFD spellings of a name are different keys, as they are different
//! files on a filesystem that keeps names as given.

use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// Tag of the Unix v1 format: the path's raw bytes.
const UNIX_V1: u8 = 0x01;
/// Tag of the Windows v1 format: the path's UTF-16 code units, little-endian.
const WINDOWS_V1: u8 = 0x02;

/// Upper bound on an encoded key, tag included.
///
/// Comfortably above every real platform limit (Linux `PATH_MAX` is 4096
/// bytes; a Windows extended-length path is at most 32 767 UTF-16 units) and
/// small enough that a corrupt or hostile key cannot exhaust memory.
pub const MAX_NATIVE_PATH_KEY_BYTES: usize = 1 + 64 * 1024;

/// Why a path has no native key, or a stored key no path. Closed and
/// path-free, so it is safe to log.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum NativePathError {
    #[error("the path is not absolute")]
    NotAbsolute,
    #[error("the path names no file, only a filesystem root")]
    NoFileName,
    #[error("the path has a `.` or `..` component")]
    RelativeComponent,
    #[error("the path contains a NUL")]
    Nul,
    #[error("the path is longer than a library path may be")]
    TooLong,
    #[error("the stored path is empty")]
    Empty,
    #[error("the stored path uses an unknown format")]
    UnknownFormat,
    #[error("the stored path was written on another platform")]
    OtherPlatform,
    #[error("the stored path is not in canonical form")]
    NonCanonical,
    /// Only reachable where a path has no native byte or code-unit view.
    #[cfg_attr(any(unix, windows), allow(dead_code))]
    #[error("this platform cannot store a name that is not valid UTF-8")]
    Unrepresentable,
}

/// The authoritative key for `path`.
///
/// # Errors
///
/// Refuses a relative path, a bare root, a `..` component, a NUL, and a path whose key
/// would exceed [`MAX_NATIVE_PATH_KEY_BYTES`]. On a platform with no native
/// byte view of paths, a name that is not valid UTF-8 is refused too.
pub fn encode(path: &Path) -> Result<Vec<u8>, NativePathError> {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir | Component::ParentDir => {
                return Err(NativePathError::RelativeComponent);
            }
            component => normalized.push(component),
        }
    }
    if !normalized.is_absolute() {
        return Err(NativePathError::NotAbsolute);
    }
    // A bare root (`/`, `C:\`) is a directory, never a library file, and
    // its key would have an empty last component that `decode` refuses.
    if normalized.file_name().is_none() {
        return Err(NativePathError::NoFileName);
    }
    encode_normalized(&normalized)
}

/// The exact native path a stored key names.
///
/// # Errors
///
/// Fails closed on an empty or oversized key, an unknown format tag, a key
/// written on another platform, and any payload that is not the canonical
/// encoding of an absolute path.
pub fn decode(key: &[u8]) -> Result<PathBuf, NativePathError> {
    if key.len() > MAX_NATIVE_PATH_KEY_BYTES {
        return Err(NativePathError::TooLong);
    }
    let (&tag, payload) = key.split_first().ok_or(NativePathError::Empty)?;
    let path = match tag {
        UNIX_V1 => decode_unix(payload)?,
        WINDOWS_V1 => decode_windows(payload)?,
        _ => return Err(NativePathError::UnknownFormat),
    };
    if encode(&path)? != key {
        return Err(NativePathError::NonCanonical);
    }
    Ok(path)
}

/// A Unix-style test fixture path as an absolute path on this platform.
///
/// It is unchanged on Unix. On Windows, where a path without a drive is not
/// absolute and has no native key, it moves to a fixed drive with native
/// separators: `/music/a.flac` becomes `C:\music\a.flac`.
#[cfg(test)]
pub fn fixture_path(unix_style: &str) -> String {
    if cfg!(windows) {
        format!("C:{}", unix_style.replace('/', "\\"))
    } else {
        unix_style.to_owned()
    }
}

/// Whether `path`'s name could be stored at all.
///
/// The name must have no NUL, fit the key bound, and be representable on this
/// platform. Unlike [`encode`] this does not require an absolute, canonical
/// path, so it can screen raw file-watcher events; every path is still
/// encoded in full where it is stored or looked up, and refused there if it is
/// not absolute and canonical.
///
/// # Errors
///
/// The [`NativePathError`] that storing the name would fail with.
pub fn check_representable(path: &Path) -> Result<(), NativePathError> {
    encode_normalized(path).map(drop)
}

/// Display text for `path`: exact when the path is valid UTF-8, otherwise
/// with each invalid sequence shown as U+FFFD. Never an identity.
pub fn display_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Whether `text`, a stored display path, is an exact rendering of a native
/// path, so that it can serve as that path's identity.
///
/// The old lossy conversion inserted U+FFFD only where a name was not valid
/// UTF-8, so text without U+FFFD is the exact path it was made from. Text with
/// U+FFFD may come from any of several different names, including one that
/// really contains U+FFFD, and proves nothing.
pub fn display_text_is_exact(text: &str) -> bool {
    !text.contains(char::REPLACEMENT_CHARACTER)
}

/// The key for a stored display path that is an exact rendering
/// ([`display_text_is_exact`]), or `None` when the text proves no identity.
pub fn encode_exact_display_text(text: &str) -> Option<Vec<u8>> {
    display_text_is_exact(text)
        .then(|| encode(Path::new(text)).ok())
        .flatten()
}

#[cfg(unix)]
fn encode_normalized(path: &Path) -> Result<Vec<u8>, NativePathError> {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(NativePathError::Nul);
    }
    tagged(UNIX_V1, bytes)
}

#[cfg(windows)]
fn encode_normalized(path: &Path) -> Result<Vec<u8>, NativePathError> {
    use std::os::windows::ffi::OsStrExt;

    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return Err(NativePathError::Nul);
    }
    tagged(WINDOWS_V1, &units_to_le_bytes(&units))
}

#[cfg(not(any(unix, windows)))]
fn encode_normalized(path: &Path) -> Result<Vec<u8>, NativePathError> {
    // No native byte view: only a name that is valid UTF-8 is representable,
    // and it is stored in the Unix format, whose payload is its exact bytes.
    let text = path.to_str().ok_or(NativePathError::Unrepresentable)?;
    if text.contains('\0') {
        return Err(NativePathError::Nul);
    }
    tagged(UNIX_V1, text.as_bytes())
}

fn tagged(tag: u8, payload: &[u8]) -> Result<Vec<u8>, NativePathError> {
    if payload.len() >= MAX_NATIVE_PATH_KEY_BYTES {
        return Err(NativePathError::TooLong);
    }
    let mut key = Vec::with_capacity(payload.len() + 1);
    key.push(tag);
    key.extend_from_slice(payload);
    Ok(key)
}

#[cfg(unix)]
fn decode_unix(payload: &[u8]) -> Result<PathBuf, NativePathError> {
    use std::os::unix::ffi::OsStringExt;

    validate_unix_payload(payload)?;
    Ok(PathBuf::from(std::ffi::OsString::from_vec(
        payload.to_vec(),
    )))
}

#[cfg(not(any(unix, windows)))]
fn decode_unix(payload: &[u8]) -> Result<PathBuf, NativePathError> {
    validate_unix_payload(payload)?;
    let text = std::str::from_utf8(payload).map_err(|_| NativePathError::Unrepresentable)?;
    Ok(PathBuf::from(text))
}

#[cfg(windows)]
fn decode_unix(payload: &[u8]) -> Result<PathBuf, NativePathError> {
    // As on other platforms for a foreign key: say what is wrong with a
    // malformed payload before saying where it came from.
    validate_unix_payload(payload)?;
    Err(NativePathError::OtherPlatform)
}

#[cfg(windows)]
fn decode_windows(payload: &[u8]) -> Result<PathBuf, NativePathError> {
    use std::os::windows::ffi::OsStringExt;

    let units = le_bytes_to_units(payload)?;
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&units)))
}

#[cfg(not(windows))]
fn decode_windows(payload: &[u8]) -> Result<PathBuf, NativePathError> {
    // Still reject a malformed payload first, so the error says what is
    // wrong with the key rather than only where it came from.
    le_bytes_to_units(payload)?;
    Err(NativePathError::OtherPlatform)
}

/// Check a Unix v1 payload without building a path: absolute, separated by
/// single slashes, with no empty, `.` or `..` component and no NUL.
///
/// [`decode`] re-encodes as well; this pre-check keeps a hostile key from
/// ever becoming a `PathBuf` that names a parent directory.
fn validate_unix_payload(payload: &[u8]) -> Result<(), NativePathError> {
    let rest = payload
        .strip_prefix(b"/")
        .ok_or(NativePathError::NotAbsolute)?;
    if payload.contains(&0) {
        return Err(NativePathError::Nul);
    }
    for component in rest.split(|&byte| byte == b'/') {
        match component {
            b"" => return Err(NativePathError::NonCanonical),
            b"." | b".." => return Err(NativePathError::RelativeComponent),
            _ => {}
        }
    }
    Ok(())
}

/// UTF-16 code units as little-endian bytes. Pure, so it is tested on every
/// platform.
#[cfg_attr(not(windows), allow(dead_code))]
fn units_to_le_bytes(units: &[u16]) -> Vec<u8> {
    units.iter().flat_map(|unit| unit.to_le_bytes()).collect()
}

/// Little-endian bytes back to UTF-16 code units, refusing an odd length and
/// a NUL unit. Unpaired surrogates are kept: they are legal in Windows names.
fn le_bytes_to_units(bytes: &[u8]) -> Result<Vec<u16>, NativePathError> {
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(NativePathError::NonCanonical);
    }
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
    if units.is_empty() {
        return Err(NativePathError::Empty);
    }
    if units.contains(&0) {
        return Err(NativePathError::Nul);
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_display_text_is_text_without_replacement_characters() {
        assert!(display_text_is_exact("/music/Café/01 Ünïcödé.flac"));
        assert!(!display_text_is_exact("/music/a\u{FFFD}.flac"));
        assert!(encode_exact_display_text("/music/a\u{FFFD}.flac").is_none());
        assert!(encode_exact_display_text("relative/a.flac").is_none());
        assert!(encode_exact_display_text("/music/../a.flac").is_none());
    }

    #[test]
    fn representable_names_need_not_be_absolute_but_must_fit_the_bound() {
        assert_eq!(check_representable(Path::new("relative/a.flac")), Ok(()));
        let too_long = "x".repeat(MAX_NATIVE_PATH_KEY_BYTES);
        assert_eq!(
            check_representable(Path::new(&too_long)),
            Err(NativePathError::TooLong)
        );
    }

    #[test]
    fn unknown_tags_empty_keys_and_oversized_keys_fail_closed() {
        assert_eq!(decode(&[]), Err(NativePathError::Empty));
        assert_eq!(
            decode(&[0x00, b'/', b'a']),
            Err(NativePathError::UnknownFormat)
        );
        assert_eq!(
            decode(&[0x03, b'/', b'a']),
            Err(NativePathError::UnknownFormat)
        );
        assert_eq!(
            decode(b"/music/a.flac"),
            Err(NativePathError::UnknownFormat)
        );
        let oversized = vec![UNIX_V1; MAX_NATIVE_PATH_KEY_BYTES + 1];
        assert_eq!(decode(&oversized), Err(NativePathError::TooLong));
    }

    #[test]
    fn utf16_payloads_round_trip_unpaired_surrogates_and_refuse_odd_or_nul() {
        // `C:\a` followed by a lone high surrogate, as Windows allows.
        let units = [0x0043, 0x003a, 0x005c, 0x0061, 0xd800];
        let bytes = units_to_le_bytes(&units);
        assert_eq!(bytes, [0x43, 0, 0x3a, 0, 0x5c, 0, 0x61, 0, 0x00, 0xd8]);
        assert_eq!(le_bytes_to_units(&bytes), Ok(units.to_vec()));
        assert_eq!(
            le_bytes_to_units(&bytes[..3]),
            Err(NativePathError::NonCanonical)
        );
        assert_eq!(le_bytes_to_units(&[]), Err(NativePathError::Empty));
        assert_eq!(
            le_bytes_to_units(&[0x43, 0, 0, 0]),
            Err(NativePathError::Nul)
        );
    }

    #[test]
    fn display_text_is_lossy_but_never_an_identity() {
        assert_eq!(display_text(Path::new("/music/a.flac")), "/music/a.flac");
    }

    #[cfg(unix)]
    mod unix {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        use super::super::*;

        fn native(bytes: &[u8]) -> PathBuf {
            PathBuf::from(OsString::from_vec(bytes.to_vec()))
        }

        #[test]
        fn invalid_utf8_names_get_distinct_keys_that_round_trip_exactly() {
            let first = native(b"/music/a\xff.flac");
            let second = native(b"/music/a\xfe.flac");
            let literal = PathBuf::from("/music/a\u{FFFD}.flac");
            assert_eq!(display_text(&first), display_text(&second));
            assert_eq!(display_text(&first), display_text(&literal));

            let keys: Vec<Vec<u8>> = [&first, &second, &literal]
                .iter()
                .map(|path| encode(path).expect("encodable"))
                .collect();
            assert_ne!(keys[0], keys[1]);
            assert_ne!(keys[0], keys[2]);
            assert_ne!(keys[1], keys[2]);
            assert_eq!(keys[0], b"\x01/music/a\xff.flac");
            for (key, path) in keys.iter().zip([&first, &second, &literal]) {
                assert_eq!(&decode(key).expect("canonical key"), path);
            }
        }

        #[test]
        fn unicode_normalization_forms_stay_distinct() {
            let nfc = PathBuf::from("/music/caf\u{e9}.flac");
            let nfd = PathBuf::from("/music/cafe\u{301}.flac");
            assert_ne!(encode(&nfc).unwrap(), encode(&nfd).unwrap());
            assert_eq!(decode(&encode(&nfd).unwrap()).unwrap(), nfd);
        }

        #[test]
        fn encoding_normalizes_separators_and_refuses_relative_paths() {
            assert_eq!(
                encode(Path::new("/music//album/./a.flac/")),
                encode(Path::new("/music/album/a.flac"))
            );
            assert_eq!(
                encode(Path::new("music/a.flac")),
                Err(NativePathError::NotAbsolute)
            );
            assert_eq!(
                encode(Path::new("/music/../etc/passwd")),
                Err(NativePathError::RelativeComponent)
            );
            assert_eq!(encode(Path::new("")), Err(NativePathError::NotAbsolute));
            // Found by a randomized round trip: a bare root has no last
            // component, so its key could never decode.
            assert_eq!(encode(Path::new("/")), Err(NativePathError::NoFileName));
            assert_eq!(encode(Path::new("//")), Err(NativePathError::NoFileName));
            assert_eq!(decode(&[UNIX_V1, b'/']), Err(NativePathError::NonCanonical));
            // A backslash is an ordinary byte in a Unix name, not a separator.
            let backslash = native(b"/music/a\\b.flac");
            assert_eq!(decode(&encode(&backslash).unwrap()).unwrap(), backslash);
        }

        #[test]
        fn decoding_refuses_every_non_canonical_unix_payload() {
            let cases: [(&[u8], NativePathError); 9] = [
                (b"\x01", NativePathError::NotAbsolute),
                (b"\x01music/a.flac", NativePathError::NotAbsolute),
                (b"\x01/", NativePathError::NonCanonical),
                (b"\x01/music//a.flac", NativePathError::NonCanonical),
                (b"\x01/music/a.flac/", NativePathError::NonCanonical),
                (b"\x01/music/./a.flac", NativePathError::RelativeComponent),
                (b"\x01/music/../a.flac", NativePathError::RelativeComponent),
                (b"\x01/..", NativePathError::RelativeComponent),
                (b"\x01/music/a\0.flac", NativePathError::Nul),
            ];
            for (key, expected) in cases {
                assert_eq!(decode(key), Err(expected), "{key:?}");
            }
        }

        #[test]
        fn windows_keys_are_refused_on_unix() {
            let key = [
                &[WINDOWS_V1][..],
                &units_to_le_bytes(&[0x43, 0x3a, 0x5c, 0x61]),
            ]
            .concat();
            assert_eq!(decode(&key), Err(NativePathError::OtherPlatform));
            assert_eq!(
                decode(&[WINDOWS_V1, 0x43]),
                Err(NativePathError::NonCanonical)
            );
        }

        #[test]
        fn oversized_paths_are_refused_at_encoding() {
            let long = format!("/{}", "a".repeat(MAX_NATIVE_PATH_KEY_BYTES));
            assert_eq!(encode(Path::new(&long)), Err(NativePathError::TooLong));
            let longest = format!("/{}", "a".repeat(MAX_NATIVE_PATH_KEY_BYTES - 2));
            let key = encode(Path::new(&longest)).expect("at the bound");
            assert_eq!(key.len(), MAX_NATIVE_PATH_KEY_BYTES);
            assert_eq!(decode(&key).unwrap(), PathBuf::from(longest));
        }
    }
}
