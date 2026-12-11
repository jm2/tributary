//! What Tributary needs on Android before its ordinary `main` can run.
//!
//! GTK's Android runtime loads Tributary as a library and calls its C `main`
//! on a thread of its own. Nothing a desktop provides is there: no `HOME` or
//! XDG directories, no standard output, and no list of trusted certificates.
//! build-aux/android/build.sh builds the app.

use std::ffi::{c_char, c_int, c_void, CStr, CString, OsStr};
use std::io::{BufRead, BufReader};
use std::os::fd::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicPtr, Ordering};

use gtk::gio::{self, prelude::*};
use gtk::glib;
use jni::objects::{JObject, JValue};
use jni::{jni_sig, jni_str, sys, Env, JavaVM};

pub mod media_controls;
pub mod storage;
pub mod window;

static JAVA_VM: AtomicPtr<sys::JavaVM> = AtomicPtr::new(std::ptr::null_mut());
static CLASS_LOADER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

extern "C" {
    fn __android_log_write(priority: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

#[link(name = "nativehelper")]
extern "C" {
    fn JNI_GetCreatedJavaVMs(
        vms: *mut *mut sys::JavaVM,
        length: sys::jsize,
        count: *mut sys::jsize,
    ) -> sys::jint;
}

/// The entry point GTK's runtime looks up by name.
#[export_name = "main"]
pub extern "C" fn android_main(_argc: c_int, _argv: *const *const c_char) -> c_int {
    output_to_logcat();
    set_environment();
    if let Err(error) = connect_java() {
        eprintln!("Couldn't connect to the Java side: {error}");
    }
    if let Some(libraries) = library_directory() {
        if let Err(error) = load_tls_module(&libraries) {
            eprintln!("HTTPS streams won't play: {error}");
        }
    }
    crate::main();
    0
}

/// GStreamer's androidmedia plugin looks these two up by name to find Java.
#[no_mangle]
pub extern "C" fn gst_android_get_java_vm() -> *mut c_void {
    JAVA_VM.load(Ordering::Acquire).cast()
}

#[no_mangle]
pub extern "C" fn gst_android_get_application_class_loader() -> *mut c_void {
    CLASS_LOADER.load(Ordering::Acquire)
}

/// Standard output and error go nowhere in an Android app; send them to
/// Android's log, under the tag `tributary`.
fn output_to_logcat() {
    let mut pipe: [c_int; 2] = [0; 2];
    // SAFETY: only touches descriptors this function creates, and 1 and 2.
    let reader = unsafe {
        if libc::pipe(pipe.as_mut_ptr()) != 0 {
            return;
        }
        libc::dup2(pipe[1], 1);
        libc::dup2(pipe[1], 2);
        std::fs::File::from_raw_fd(pipe[0])
    };
    std::thread::spawn(move || {
        // A line needn't be valid UTF-8, and mustn't end the forwarding: then
        // writing to standard output or error would fail, and `eprintln!` panic.
        for mut line in BufReader::new(reader).split(b'\n').map_while(Result::ok) {
            line.retain(|&byte| byte != 0);
            if let Ok(line) = CString::new(String::from_utf8_lossy(&line).into_owned()) {
                const INFO: c_int = 4;
                // SAFETY: two NUL-terminated strings that outlive the call.
                unsafe { __android_log_write(INFO, c"tributary".as_ptr(), line.as_ptr()) };
            }
        }
    });
}

/// Tell Rust code, Fontconfig and GStreamer where things are. GTK's runtime
/// tells only GLib. Java's threads are already running, but none of them reads
/// these variables.
fn set_environment() {
    fn set_default(name: &str, value: impl AsRef<OsStr>) {
        if std::env::var_os(name).is_none_or(|value| value.is_empty()) {
            std::env::set_var(name, value);
        }
    }

    // GLib's system configuration is <app directory>/files/etc.
    let system_config = glib::system_config_dirs().into_iter().next();
    if let Some(app) = system_config
        .as_deref()
        .and_then(|etc| etc.ancestors().nth(2))
    {
        set_default("HOME", app);
        set_default("XDG_CACHE_HOME", app.join("cache"));
    }
    set_default("XDG_DATA_HOME", glib::user_data_dir());
    set_default("XDG_CONFIG_HOME", glib::user_config_dir());
    if let Some(fonts) = system_config.map(|etc| etc.join("fonts/fonts.conf")) {
        set_default("FONTCONFIG_FILE", fonts);
    }

    if let Some(libraries) = library_directory() {
        set_default("GST_PLUGIN_SYSTEM_PATH_1_0", &libraries);
        set_default(
            "GST_REGISTRY_1_0",
            glib::user_cache_dir().join("gstreamer-registry.bin"),
        );
        // The scanner is a separate program, and an APK can't carry one.
        set_default("GST_REGISTRY_FORK", "no");
    }

    // An app can't be given environment variables, so `adb shell setprop
    // debug.tributary.gst_debug 4` stands in for GST_DEBUG=4.
    for (property, name) in [
        (c"debug.tributary.rust_log", "RUST_LOG"),
        (c"debug.tributary.gst_debug", "GST_DEBUG"),
    ] {
        if let Some(value) = system_property(property) {
            std::env::set_var(name, value);
        }
    }
    set_default("RUST_LOG", "tributary=info");
    set_default("GST_DEBUG", "2");
    set_default("GST_DEBUG_NO_COLOR", "1");
    // Android's own decoders outrank these, but fail on the headers GStreamer
    // gives them for these three formats.
    set_default(
        "GST_PLUGIN_FEATURE_RANK",
        "flacdec:MAX,opusdec:MAX,vorbisdec:MAX",
    );
}

fn system_property(name: &CStr) -> Option<String> {
    let mut value = [0 as c_char; libc::PROP_VALUE_MAX as usize];
    // SAFETY: the buffer has the size the API documents, and it adds the NUL.
    let length = unsafe { libc::__system_property_get(name.as_ptr(), value.as_mut_ptr()) };
    if length <= 0 {
        return None;
    }
    // SAFETY: as above.
    let value = unsafe { CStr::from_ptr(value.as_ptr()) };
    Some(value.to_string_lossy().into_owned())
}

/// Where Android unpacked the app's libraries, this one among them.
fn library_directory() -> Option<PathBuf> {
    // SAFETY: all-zero is a valid Dl_info, and dladdr fills it for an address
    // inside this library.
    let info = unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(android_main as *const c_void, &mut info) == 0 || info.dli_fname.is_null() {
            return None;
        }
        info
    };
    // SAFETY: a NUL-terminated path owned by the dynamic linker.
    let path = unsafe { CStr::from_ptr(info.dli_fname) }
        .to_string_lossy()
        .into_owned();
    Path::new(&path).parent().map(Path::to_path_buf)
}

/// Find the Java VM this process runs in. GStreamer needs it for Android's
/// decoders, `media_controls` for the playback service, and
/// rustls-platform-verifier, which panics without it, for checking certificates.
fn connect_java() -> Result<(), String> {
    let mut vm: *mut sys::JavaVM = std::ptr::null_mut();
    let mut count: sys::jsize = 0;
    // SAFETY: one slot, as the length says.
    let status = unsafe { JNI_GetCreatedJavaVMs(&mut vm, 1, &mut count) };
    if status != 0 || count < 1 || vm.is_null() {
        return Err(format!("no Java VM (status {status}, count {count})"));
    }
    JAVA_VM.store(vm, Ordering::Release);
    // SAFETY: the VM that hosts this process.
    let vm = unsafe { JavaVM::from_raw(vm) };
    vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        let app = application(env)?;
        // First and apart from the rest: without it, the first HTTPS request
        // panics.
        let verifier = env
            .new_local_ref(&app)
            .and_then(|app| rustls_platform_verifier::android::init_with_env(env, app));
        // Creates the app's folder on each memory card, for `storage`.
        let card_folders = env.call_method(
            &app,
            jni_str!("getExternalFilesDirs"),
            jni_sig!("(Ljava/lang/String;)[Ljava/io/File;"),
            &[JValue::Object(&JObject::null())],
        );
        if let Err(error) = card_folders {
            eprintln!("Couldn't create Tributary's folders on memory cards: {error}");
        }
        let loader = env
            .call_method(
                &app,
                jni_str!("getClassLoader"),
                jni_sig!("()Ljava/lang/ClassLoader;"),
                &[],
            )?
            .l()?;
        // Never released: it's used for as long as the process runs.
        let loader = env.new_global_ref(loader)?.into_raw();
        CLASS_LOADER.store(loader.cast(), Ordering::Release);
        verifier
    })
    .map_err(|error| error.to_string())
}

fn application<'local>(env: &mut Env<'local>) -> jni::errors::Result<JObject<'local>> {
    env.call_static_method(
        jni_str!("android/app/ActivityThread"),
        jni_str!("currentApplication"),
        jni_sig!("()Landroid/app/Application;"),
        &[],
    )?
    .l()
}

/// Connect this thread to Java until it ends. GTK reads, writes and frees the
/// files that the user picks through Java, and crashes on other threads.
pub fn attach_thread() {
    if let Err(error) = with_java(|_, _| Ok::<_, jni::errors::Error>(())) {
        tracing::warn!(%error, "thread not connected to Java");
    }
}

/// Call Java, with the running `Application` object.
fn with_java<T, E: From<jni::errors::Error>>(
    call: impl FnOnce(&mut Env<'_>, &JObject<'_>) -> Result<T, E>,
) -> Result<T, E> {
    let vm = JAVA_VM.load(Ordering::Acquire);
    if vm.is_null() {
        return Err(jni::errors::Error::UninitializedJavaVM.into());
    }
    // SAFETY: the live VM of this process, stored by `connect_java`.
    let vm = unsafe { JavaVM::from_raw(vm) };
    vm.attach_current_thread(|env| {
        let app = application(env)?;
        call(env, &app)
    })
}

/// Give GStreamer HTTPS: load GLib's OpenSSL module and hand it Android's
/// certificates. `GIO_EXTRA_MODULES` and `SSL_CERT_FILE` can't do it, because
/// GLib and OpenSSL ignore them in Android apps (`AT_SECURE` is set).
/// Certificates the user added to Android aren't trusted here.
fn load_tls_module(libraries: &Path) -> Result<(), Box<dyn std::error::Error>> {
    const MODULE: &str = "libgioopenssl.so";
    let cache = glib::user_cache_dir();

    // GIO opens every library in a module directory, so give it one with a
    // link to just this module. The target's path changes with each update.
    let modules = cache.join("gio-modules");
    std::fs::create_dir_all(&modules)?;
    let link = modules.join(MODULE);
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(libraries.join(MODULE), &link)?;

    // Android names its certificates by a hash OpenSSL 3 doesn't look up.
    let certificates = [
        "/apex/com.android.conscrypt/cacerts",
        "/system/etc/security/cacerts",
    ]
    .into_iter()
    .find_map(|directory| std::fs::read_dir(directory).ok())
    .ok_or("Android's certificates weren't found")?;
    let mut bundle = Vec::new();
    for certificate in certificates {
        bundle.extend(std::fs::read(certificate?.path())?);
        bundle.push(b'\n');
    }
    let bundle_path = cache.join("ca-certificates.pem");
    std::fs::write(&bundle_path, bundle)?;

    // Registers GIO's extension points, which the module then extends.
    let _ = gio::Vfs::default();
    let modules = CString::new(modules.into_os_string().into_encoded_bytes())?;
    // SAFETY: a NUL-terminated path that outlives the call.
    unsafe { gio::ffi::g_io_modules_scan_all_in_directory(modules.as_ptr()) };
    gio::TlsBackend::default()
        .set_default_database(Some(&gio::TlsFileDatabase::new(&bundle_path)?));
    Ok(())
}
