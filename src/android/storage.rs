//! Music folders in the storage Android apps share.
//!
//! With its "music and audio" permission Tributary can read audio files there
//! by path, like on a desktop. It can't write to them, or see other files.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use jni::objects::{JObject, JValue};
use jni::{jni_sig, jni_str, sys, Env};
use tokio::sync::Semaphore;

use crate::db::entities::track;
use crate::local::playlist_io::{self, XspfImport};

/// Android 13 split the permission for audio off from this one, which the
/// manifest asks for on older versions only.
const OLD_PERMISSION: &str = "android.permission.READ_EXTERNAL_STORAGE";
const PERMISSION: &str = "android.permission.READ_MEDIA_AUDIO";

const APP_DATA: &str = "/Android/data/";

#[link(name = "gtk-4")]
extern "C" {
    fn gdk_android_toplevel_get_activity(toplevel: *mut gdk::ffi::GdkToplevel) -> sys::jobject;
}

/// The user's shared storage, such as `/storage/emulated/0`, and Tributary's
/// package name. GTK keeps the app's data in that storage.
fn shared_storage() -> Option<(PathBuf, String)> {
    let data = glib::user_data_dir();
    let (volume, data) = data.to_str()?.split_once(APP_DATA)?;
    Some((volume.into(), data.split('/').next()?.to_owned()))
}

pub fn music_dir() -> Option<PathBuf> {
    shared_storage().map(|(storage, _)| storage.join("Music"))
}

/// Android lets apps put only finished audio files in Music, and a download
/// starts out as a `.part` file.
pub fn download_dir() -> Option<PathBuf> {
    shared_storage().map(|(storage, _)| storage.join("Download"))
}

/// The path of what the user picked in one of Android's dialogs. They return
/// `content://` addresses, whose `path()` looks like a path but isn't one.
/// Only those of Android's own storage stand for a file with a path.
pub fn local_path(file: &gio::File) -> Option<PathBuf> {
    let uri = file.uri();
    let Some(address) = uri.strip_prefix("content://") else {
        return file.path();
    };
    let (authority, path) = address.split_once('/')?;
    // "10@" in front of the authority names a user.
    if authority.rsplit('@').next() != Some("com.android.externalstorage.documents") {
        return None;
    }
    let document = glib::Uri::unescape_string(path.rsplit('/').next()?, None::<&str>)?;
    let (volume, path) = document.split_once(':')?;
    let volume = match volume {
        "primary" => shared_storage()?.0,
        "home" => shared_storage()?.0.join("Documents"),
        card => Path::new("/storage").join(card),
    };
    Some(if path.is_empty() {
        volume
    } else {
        volume.join(path)
    })
}

/// Its path, or only its name when another app provides it.
pub fn file_name(file: &gio::File) -> Option<PathBuf> {
    local_path(file).or_else(|| {
        let name = gio::FILE_ATTRIBUTE_STANDARD_DISPLAY_NAME;
        let info = file.query_info(name, gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE);
        Some(info.ok()?.display_name().into())
    })
}

/// Permission to read audio by path doesn't cover playlists, so these go
/// through the file that the user picked.
pub fn import_xspf(file: &gio::File, name: &Path) -> anyhow::Result<XspfImport> {
    playlist_io::read_xspf(file.read(gio::Cancellable::NONE)?.into_read(), name)
}

pub fn export_xspf(tracks: &[track::Model], file: &gio::File) -> anyhow::Result<()> {
    let document = playlist_io::serialize_xspf(tracks)?;
    let flags = gio::FileCreateFlags::NONE;
    file.replace_contents(&document, None, false, flags, gio::Cancellable::NONE)?;
    Ok(())
}

/// Remove the file that Android's picker created, after a failed export.
pub fn remove_if_empty(file: &gio::File) {
    let size = gio::FILE_ATTRIBUTE_STANDARD_SIZE;
    let info = file.query_info(size, gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE);
    if info.is_ok_and(|info| info.has_attribute(size) && info.size() == 0) {
        let _ = file.delete(gio::Cancellable::NONE);
    }
}

/// Where the file that identifies the library folder `root` belongs. Android
/// won't let apps create one in a music folder, so it goes in the app's own
/// folder on the same volume, and still disappears along with the volume.
pub fn root_identity_path(root: &Path, name: &str) -> PathBuf {
    let depth = if root.starts_with("/storage/emulated") {
        4
    } else {
        3
    };
    let volume: PathBuf = root.components().take(depth).collect();
    match (root.strip_prefix(&volume), shared_storage()) {
        (Ok(folder), Some((_, package))) if root.starts_with("/storage") => volume
            .join(format!("{}{package}", &APP_DATA[1..]))
            .join("files/library-folders")
            .join(folder)
            .join(name),
        _ => root.join(name),
    }
}

/// Ask for access to music when Tributary doesn't have it, and return whether
/// Android is asking the user.
///
/// `first_time` asks only if the user has never been asked. Android shows the
/// question at most twice.
pub fn request_access(window: &impl IsA<gtk::Window>, first_time: bool) -> bool {
    let Some(toplevel) = window.as_ref().surface().and_downcast::<gdk::Toplevel>() else {
        return false;
    };
    let asked = super::with_java(|env, app| -> jni::errors::Result<bool> {
        if granted(env, app)? {
            return Ok(false);
        }
        // SAFETY: a live toplevel; returns a new local reference, or null.
        let activity = unsafe {
            let activity = gdk_android_toplevel_get_activity(toplevel.as_ptr());
            JObject::from_raw(env, activity)
        };
        if activity.is_null() {
            return Ok(false);
        }
        let permission = permission(env)?;
        let permission = env.new_string(permission)?;
        // True between the first refusal and the second.
        if first_time
            && env
                .call_method(
                    &activity,
                    jni_str!("shouldShowRequestPermissionRationale"),
                    jni_sig!("(Ljava/lang/String;)Z"),
                    &[JValue::Object(&permission)],
                )?
                .z()?
        {
            return Ok(false);
        }
        tracing::info!("Asking Android for access to music");
        let permissions = env.new_object_array(1, jni_str!("java/lang/String"), &permission)?;
        env.call_method(
            &activity,
            jni_str!("requestPermissions"),
            jni_sig!("([Ljava/lang/String;I)V"),
            &[JValue::Object(&permissions), JValue::Int(0)],
        )?;
        Ok(true)
    });
    asked.unwrap_or_else(|error| {
        tracing::warn!(%error, "Couldn't ask Android for access to music");
        false
    })
}

/// Closed once the first run's question is answered, or there isn't one.
static ANSWERED: Semaphore = Semaphore::const_new(0);

/// Wait until it's known whether Tributary may read music, so the first scan
/// doesn't find a folder that can't be read.
pub async fn access_decided() {
    let _ = ANSWERED.acquire().await;
}

/// Ask for access the first time Tributary runs.
pub fn set_up(window: &adw::ApplicationWindow) {
    window.connect_realize(|window| {
        let Some(toplevel) = window.surface().and_downcast::<gdk::Toplevel>() else {
            ANSWERED.close();
            return;
        };
        let window = window.downgrade();
        let (asked, covered) = (Cell::new(false), Cell::new(false));
        // The window's `is-active` would wait for the first touch. Android's
        // question takes the focus, and gives it back once it's answered.
        toplevel.connect_state_notify(move |toplevel| {
            if !toplevel.state().contains(gdk::ToplevelState::FOCUSED) {
                covered.set(asked.get());
            } else if covered.get() {
                ANSWERED.close();
            } else if !asked.replace(true) {
                let asking = window
                    .upgrade()
                    .is_some_and(|window| request_access(&window, true));
                if !asking {
                    ANSWERED.close();
                }
            }
        });
    });
}

/// Whether Tributary may see what's in `folder`. Its own needs no permission.
pub fn can_read(folder: &Path) -> bool {
    !folder.starts_with("/storage")
        || folder.starts_with(glib::user_data_dir())
        || super::with_java(granted).unwrap_or(false)
}

fn granted(env: &mut Env<'_>, app: &JObject<'_>) -> jni::errors::Result<bool> {
    let permission = permission(env)?;
    let permission = env.new_string(permission)?;
    let status = env
        .call_method(
            app,
            jni_str!("checkSelfPermission"),
            jni_sig!("(Ljava/lang/String;)I"),
            &[JValue::Object(&permission)],
        )?
        .i()?;
    Ok(status == 0)
}

fn permission(env: &mut Env<'_>) -> jni::errors::Result<&'static str> {
    let version = env
        .get_static_field(
            jni_str!("android/os/Build$VERSION"),
            jni_str!("SDK_INT"),
            jni_sig!("I"),
        )?
        .i()?;
    Ok(if version < 33 {
        OLD_PERMISSION
    } else {
        PERMISSION
    })
}
