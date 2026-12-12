//! Paths in the storage Android apps share, worked out from text alone so the
//! desktop tests cover them too.

use std::path::{Component, Path, PathBuf};

use gtk::glib;

/// The folder below each volume that holds apps' own folders.
pub const APP_DATA: &str = "Android/data";

/// The authority of Android's own storage provider, the only one whose files
/// have a path.
const EXTERNAL_STORAGE: &str = "com.android.externalstorage.documents";

/// The user's shared storage, such as `/storage/emulated/0`, and the package
/// name, from GTK's data folder: `<storage>/Android/data/<package>/files/…`.
pub fn shared_storage(data_dir: &Path) -> Option<(PathBuf, String)> {
    let (storage, rest) = data_dir.to_str()?.split_once(&format!("/{APP_DATA}/"))?;
    let package = rest
        .split('/')
        .next()
        .filter(|package| !package.is_empty())?;
    Some((storage.into(), package.to_owned()))
}

/// The path behind `uri`, a `content://` address from one of Android's file
/// dialogs, given the user's shared storage. Only addresses from Android's own
/// storage provider stand for a file with a path, and only the user's own.
pub fn document_path(uri: &str, storage: &Path) -> Option<PathBuf> {
    let (authority, path) = uri.strip_prefix("content://")?.split_once('/')?;
    // Another user's file, such as one from the personal profile picked in a
    // work profile, has that user's number and "@" in front.
    let authority = match authority.split_once('@') {
        Some((user, authority)) if Some(user) == own_user(storage) => authority,
        Some(_) => return None,
        None => authority,
    };
    if authority != EXTERNAL_STORAGE {
        return None;
    }
    // A folder's address ends with its document ID, such as "primary:Music/Rock",
    // escaped as one segment.
    let document = glib::Uri::unescape_string(path.rsplit('/').next()?, None::<&str>)?;
    let (volume, path) = document.split_once(':')?;
    let volume = match volume {
        "primary" => storage.to_path_buf(),
        "home" => storage.join("Documents"),
        // A memory card's ID, such as "1A2B-3C4D".
        card if !card.is_empty() && card.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => {
            Path::new("/storage").join(card)
        }
        _ => return None,
    };
    let path = Path::new(path);
    if !path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(volume.join(path))
}

/// The user's number, from shared storage such as `/storage/emulated/10`.
fn own_user(storage: &Path) -> Option<&str> {
    storage
        .strip_prefix("/storage/emulated")
        .ok()?
        .to_str()
        .filter(|user| !user.is_empty() && user.bytes().all(|b| b.is_ascii_digit()))
}

/// Where the file called `name` that identifies the library folder `root`
/// belongs. Android won't let apps create files in a music folder, so for one
/// in shared storage or on a memory card it goes in `package`'s own folder on
/// the same volume, which disappears along with the volume.
pub fn root_identity_path(root: &Path, name: &str, package: &str) -> PathBuf {
    // `/storage/emulated/<user>`, or `/storage/<card>`.
    let depth = if root.starts_with("/storage/emulated") {
        4
    } else {
        3
    };
    let volume: PathBuf = root.components().take(depth).collect();
    match root.strip_prefix(&volume) {
        Ok(folder) if root.starts_with("/storage") && volume.components().count() == depth => {
            volume
                .join(APP_DATA)
                .join(package)
                .join("files/library-folders")
                .join(folder)
                .join(name)
        }
        _ => root.join(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORAGE: &str = "/storage/emulated/0";

    fn path(uri: &str) -> Option<PathBuf> {
        document_path(uri, Path::new(STORAGE))
    }

    #[test]
    fn shared_storage_comes_from_gtks_data_folder() {
        let data =
            Path::new("/storage/emulated/10/Android/data/io.github.jm2.tributary/files/share");
        assert_eq!(
            shared_storage(data),
            Some((
                "/storage/emulated/10".into(),
                "io.github.jm2.tributary".into()
            ))
        );
        assert_eq!(shared_storage(Path::new("/home/user/.local/share")), None);
        assert_eq!(
            shared_storage(Path::new("/storage/emulated/0/Android/data/")),
            None
        );
    }

    #[test]
    fn folders_in_shared_storage_and_on_cards_have_paths() {
        let tree = "content://com.android.externalstorage.documents/tree/primary%3AMusic";
        assert_eq!(path(tree), Some("/storage/emulated/0/Music".into()));
        let document = format!("{tree}/document/primary%3AMusic%2FRock%20%25%20Roll");
        assert_eq!(
            path(&document),
            Some("/storage/emulated/0/Music/Rock % Roll".into())
        );
        let card = "content://com.android.externalstorage.documents/tree/1A2B-3C4D%3AAlbums";
        assert_eq!(path(card), Some("/storage/1A2B-3C4D/Albums".into()));
        let home = "content://com.android.externalstorage.documents/document/home%3AMix.xspf";
        assert_eq!(
            path(home),
            Some("/storage/emulated/0/Documents/Mix.xspf".into())
        );
    }

    #[test]
    fn a_whole_volume_is_its_root() {
        let primary = "content://com.android.externalstorage.documents/tree/primary%3A";
        assert_eq!(path(primary), Some(STORAGE.into()));
        let card = "content://com.android.externalstorage.documents/tree/1A2B-3C4D%3A";
        assert_eq!(path(card), Some("/storage/1A2B-3C4D".into()));
    }

    #[test]
    fn only_the_users_own_files_have_paths() {
        let own = "content://10@com.android.externalstorage.documents/tree/primary%3AMusic";
        assert_eq!(
            document_path(own, Path::new("/storage/emulated/10")),
            Some("/storage/emulated/10/Music".into())
        );
        let other = "content://0@com.android.externalstorage.documents/tree/primary%3AMusic";
        assert_eq!(
            document_path(other, Path::new("/storage/emulated/10")),
            None
        );
        assert_eq!(path(own), None);
    }

    #[test]
    fn other_providers_and_odd_ids_have_no_path() {
        for uri in [
            "content://com.android.providers.downloads.documents/tree/raw%3A%2Fstorage%2Femulated%2F0%2FDownload",
            "content://com.android.providers.media.documents/document/audio%3A42",
            "content://com.example.cloud/tree/primary%3AMusic",
            "content://com.android.externalstorage.documents/tree/Music",
            "content://com.android.externalstorage.documents/tree/..%3AMusic",
            "content://com.android.externalstorage.documents/tree/primary%3A..%2F..%2Fdata",
            "content://com.android.externalstorage.documents/tree/primary%3A%2Fdata",
            "content://com.android.externalstorage.documents",
            "file:///storage/emulated/0/Music",
        ] {
            assert_eq!(path(uri), None, "{uri}");
        }
    }

    #[test]
    fn identity_files_go_in_the_apps_folder_on_the_same_volume() {
        let package = "io.github.jm2.tributary";
        assert_eq!(
            root_identity_path(Path::new("/storage/emulated/0/Music/Rock"), ".id", package),
            PathBuf::from(
                "/storage/emulated/0/Android/data/io.github.jm2.tributary/files/library-folders/Music/Rock/.id"
            )
        );
        assert_eq!(
            root_identity_path(Path::new("/storage/1A2B-3C4D/Albums"), ".id", package),
            PathBuf::from(
                "/storage/1A2B-3C4D/Android/data/io.github.jm2.tributary/files/library-folders/Albums/.id"
            )
        );
        assert_eq!(
            root_identity_path(Path::new("/storage/1A2B-3C4D"), ".id", package),
            PathBuf::from(
                "/storage/1A2B-3C4D/Android/data/io.github.jm2.tributary/files/library-folders/.id"
            )
        );
        let own = "/data/user/0/io.github.jm2.tributary/files/music";
        assert_eq!(
            root_identity_path(Path::new(own), ".id", package),
            Path::new(own).join(".id")
        );
        assert_eq!(
            root_identity_path(Path::new("/storage"), ".id", package),
            PathBuf::from("/storage/.id")
        );
    }
}
