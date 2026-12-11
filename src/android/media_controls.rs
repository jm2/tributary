//! Android's side of [`crate::desktop_integration`]: `souvlaki` has no Android
//! backend, so this offers the part of `souvlaki::MediaControls` Tributary
//! uses. The Java half is build-aux/android/PlaybackService.java.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use jni::objects::{JClass, JObject, JValue};
use jni::{jni_sig, jni_str, sys, Env, JavaVM, NativeMethod};
use souvlaki::{MediaControlEvent, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig};

use super::{gst_android_get_application_class_loader, gst_android_get_java_vm};

type Handler = Box<dyn Fn(MediaControlEvent) + Send>;
static HANDLER: Mutex<Option<Handler>> = Mutex::new(None);

/// A platform-specific error.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<jni::errors::Error> for Error {
    fn from(error: jni::errors::Error) -> Self {
        Self(error.to_string())
    }
}

/// A handle to OS media controls.
pub struct MediaControls {
    title: String,
    artist: String,
    album: String,
    duration: Option<Duration>,
    playback: MediaPlayback,
}

impl MediaControls {
    /// Create media controls with the specified config.
    pub fn new(_config: PlatformConfig) -> Result<Self, Error> {
        Ok(Self {
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration: None,
            playback: MediaPlayback::Stopped,
        })
    }

    /// Attach the media control events to a handler.
    pub fn attach<F>(&mut self, event_handler: F) -> Result<(), Error>
    where
        F: Fn(MediaControlEvent) + Send + 'static,
    {
        if let Ok(mut handler) = HANDLER.lock() {
            *handler = Some(Box::new(event_handler));
        }
        Ok(())
    }

    /// Set the current playback status.
    pub fn set_playback(&mut self, playback: MediaPlayback) -> Result<(), Error> {
        self.playback = playback;
        self.publish()
    }

    /// Set the metadata of the currently playing media item.
    pub fn set_metadata(&mut self, metadata: MediaMetadata) -> Result<(), Error> {
        self.title = metadata.title.unwrap_or_default().to_owned();
        self.artist = metadata.artist.unwrap_or_default().to_owned();
        self.album = metadata.album.unwrap_or_default().to_owned();
        self.duration = metadata.duration;
        if self.playback == MediaPlayback::Stopped {
            return Ok(());
        }
        self.publish()
    }

    fn publish(&self) -> Result<(), Error> {
        let (state, progress) = match &self.playback {
            MediaPlayback::Stopped => (0, None),
            MediaPlayback::Paused { progress } => (1, *progress),
            MediaPlayback::Playing { progress } => (2, *progress),
        };
        let position = progress.map_or(0, |MediaPosition(at)| millis(at));
        let duration = self.duration.map_or(-1, millis);
        let vm = gst_android_get_java_vm();
        if vm.is_null() {
            return Err(Error("no Java VM".to_owned()));
        }
        // SAFETY: the live VM of this process, stored by `connect_java`.
        let vm = unsafe { JavaVM::from_raw(vm.cast()) };
        vm.attach_current_thread(|env| -> Result<(), Error> {
            let service = service_class(env)?;
            let app = env
                .call_static_method(
                    jni_str!("android/app/ActivityThread"),
                    jni_str!("currentApplication"),
                    jni_sig!("()Landroid/app/Application;"),
                    &[],
                )?
                .l()?;
            let title = env.new_string(&self.title)?;
            let artist = env.new_string(&self.artist)?;
            let album = env.new_string(&self.album)?;
            env.call_static_method(
                &service,
                jni_str!("update"),
                jni_sig!(
                    "(Landroid/content/Context;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;JJI)V"
                ),
                &[
                    JValue::Object(&app),
                    JValue::Object(&title),
                    JValue::Object(&artist),
                    JValue::Object(&album),
                    JValue::Long(duration),
                    JValue::Long(position),
                    JValue::Int(state),
                ],
            )?;
            Ok(())
        })
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The GTK thread's FindClass can't see app classes, so go through the
/// application's class loader. Registers the callback the first time.
fn service_class<'local>(env: &mut Env<'local>) -> Result<JClass<'local>, Error> {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    let loader: sys::jobject = gst_android_get_application_class_loader().cast();
    if loader.is_null() {
        return Err(Error("no application class loader".to_owned()));
    }
    // SAFETY: a process-lifetime global reference from `connect_java`.
    let loader = unsafe { env.as_cast_raw::<JObject>(&loader)? };
    let name = env.new_string("io.github.jm2.tributary.PlaybackService")?;
    let class = env
        .call_method(
            &*loader,
            jni_str!("loadClass"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
            &[JValue::Object(&name)],
        )?
        .l()?;
    let class = env.cast_local::<JClass>(class)?;
    if !REGISTERED.swap(true, Ordering::AcqRel) {
        // SAFETY: `on_action` has the signature named here, and is static.
        unsafe {
            env.register_native_methods(
                &class,
                &[NativeMethod::from_raw_parts(
                    jni_str!("onAction"),
                    jni_str!("(IJ)V"),
                    on_action as *mut c_void,
                )],
            )?;
        }
    }
    Ok(class)
}

/// Called on Android's main thread. Numbers match PlaybackService.java.
extern "system" fn on_action(
    _env: *mut sys::JNIEnv,
    _class: sys::jclass,
    action: sys::jint,
    position_ms: sys::jlong,
) {
    let event = match action {
        0 => MediaControlEvent::Play,
        1 => MediaControlEvent::Pause,
        2 => MediaControlEvent::Next,
        3 => MediaControlEvent::Previous,
        4 => MediaControlEvent::Stop,
        5 => MediaControlEvent::SetPosition(MediaPosition(Duration::from_millis(
            u64::try_from(position_ms).unwrap_or(0),
        ))),
        _ => return,
    };
    if let Ok(handler) = HANDLER.lock() {
        if let Some(handler) = handler.as_ref() {
            handler(event);
        }
    }
}
