#![no_main]

use libfuzzer_sys::fuzz_target;
use tributary::local::native_path::{decode, encode, MAX_NATIVE_PATH_KEY_BYTES};

fuzz_target!(|data: &[u8]| {
    // As a stored key: decoding never panics, and a key is accepted only if
    // it is the canonical encoding of the path it decodes to.
    if let Ok(path) = decode(data) {
        assert_eq!(encode(&path).as_deref(), Ok(data));
    }

    // As a native path: every path the codec accepts survives a round trip
    // with the same components, within the key bound.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(data));
        if let Ok(key) = encode(path) {
            assert!(key.len() <= MAX_NATIVE_PATH_KEY_BYTES);
            let decoded = decode(&key).expect("an encoded key decodes");
            assert!(decoded.components().eq(path.components()));
            assert_eq!(encode(&decoded).as_deref(), Ok(key.as_slice()));
        }
    }
});
