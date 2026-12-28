//! The Windows tray icon: a notification-area icon (`Shell_NotifyIconW`).
//!
//! The icon belongs to a hidden window on a thread of its own, with its own
//! message loop, so the popup menu's modal loop never stalls the GTK main
//! loop. A left click (or Enter on the focused icon) shows or hides the
//! window; a right click (or the menu key) opens the menu. When Explorer
//! restarts, it broadcasts `TaskbarCreated` and the icon is added again. If
//! that fails, the window is told the icon is gone, so it never hides with
//! nothing to bring it back, and the add is retried a few times.

use std::cell::Cell;
use std::sync::{mpsc, Arc, Mutex, PoisonError};
use std::time::Duration;

use tracing::{debug, warn};
use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_SETVERSION, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, EndMenu, GetMessageW, GetSystemMetrics, GetWindowLongPtrW,
    KillTimer, LoadIconW, LoadImageW, PostMessageW, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SetForegroundWindow, SetTimer, SetWindowLongPtrW, TrackPopupMenuEx,
    TranslateMessage, UnregisterClassW, CREATESTRUCTW, GWLP_USERDATA, HICON, IDI_APPLICATION,
    IMAGE_ICON, LR_DEFAULTCOLOR, MF_SEPARATOR, MF_STRING, MSG, SM_CXSMICON, SM_CYSMICON,
    TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_NCCREATE, WM_NULL, WM_TIMER, WNDCLASSEXW, WS_OVERLAPPED,
};

use super::{
    menu_entries, MenuEntry, StartError, TrayCommand, TrayIcon, TrayLabels, TrayRequest, TraySetup,
    TrayState,
};

/// The message the icon sends its window.
const WM_TRAY: u32 = WM_APP + 1;
/// `NIN_KEYSELECT`: Enter or Space on the focused icon.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
/// The application icon `build.rs` embeds: winresource's `set_icon` uses 1.
const APP_ICON_RESOURCE: usize = 1;
const CLASS_NAME: &str = "TributaryTrayWindow";
/// How long dropping the icon waits for its thread to remove it.
const REMOVE_TIMEOUT: Duration = Duration::from_secs(2);
/// The timer that retries adding the icon after Explorer refused it.
const RETRY_TIMER: usize = 1;
/// How far apart those retries are, in milliseconds.
const RETRY_INTERVAL_MS: u32 = 2_000;
/// How many retries follow one refusal. A later `TaskbarCreated` starts
/// over.
const MAX_RETRIES: u32 = 5;

/// What the menu shows, shared with the GTK thread.
struct Shared {
    labels: TrayLabels,
    state: TrayState,
}

/// The tray window's own data, reached through `GWLP_USERDATA`. Only the
/// tray thread touches it, and only through shared references, since the
/// menu's modal loop can call the window procedure again while a message is
/// being handled.
struct WindowData {
    shared: Arc<Mutex<Shared>>,
    requests: async_channel::Sender<TrayRequest>,
    /// Told whether the icon shows after Explorer restarts.
    shown: async_channel::Sender<bool>,
    /// Retries left after Explorer refused the icon.
    retries_left: Cell<u32>,
    taskbar_created: u32,
    icon: HICON,
    /// Whether `icon` came from `LoadImageW` and must be destroyed.
    owns_icon: bool,
    tooltip: Vec<u16>,
    added: Cell<bool>,
}

struct WindowsTray {
    /// The tray window, as an integer: handles are not `Send`.
    window: usize,
    shared: Arc<Mutex<Shared>>,
    done: Option<mpsc::Receiver<()>>,
}

impl TrayIcon for WindowsTray {
    fn update(&mut self, state: TrayState) {
        // The menu is built from this each time it opens.
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .state = state;
    }
}

impl Drop for WindowsTray {
    fn drop(&mut self) {
        // SAFETY: posting to a window that has already gone fails harmlessly.
        unsafe { PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) };
        // Wait briefly, so the icon is gone before the process exits rather
        // than lingering until the pointer passes over it.
        if let Some(done) = self.done.take() {
            let _ = done.recv_timeout(REMOVE_TIMEOUT);
        }
    }
}

pub(super) fn start(setup: TraySetup) -> Result<Box<dyn TrayIcon>, StartError> {
    let shared = Arc::new(Mutex::new(Shared {
        labels: setup.labels,
        state: setup.state,
    }));
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let thread_shared = shared.clone();
    let requests = setup.requests;
    let shown = setup.shown;
    std::thread::Builder::new()
        .name("tributary-tray".to_owned())
        .spawn(move || {
            run(thread_shared, requests, shown, &ready_tx);
            let _ = done_tx.send(());
        })
        .map_err(|error| StartError(error.to_string()))?;
    match ready_rx.recv() {
        Ok(Ok(window)) => Ok(Box::new(WindowsTray {
            window,
            shared,
            done: Some(done_rx),
        })),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(StartError("the tray thread stopped".to_owned())),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Win32 menus read `&` as a mnemonic marker; show a label's own ampersands.
fn escape_mnemonics(label: &str) -> String {
    label.replace('&', "&&")
}

/// The icon's description for `Shell_NotifyIconW`.
fn notify_data(window: HWND, data: &WindowData) -> NOTIFYICONDATAW {
    let mut notify = NOTIFYICONDATAW {
        cbSize: u32::try_from(std::mem::size_of::<NOTIFYICONDATAW>()).unwrap_or(u32::MAX),
        hWnd: window,
        uID: 1,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: WM_TRAY,
        hIcon: data.icon,
        ..Default::default()
    };
    // Leave room for the terminating NUL `wide` added.
    let length = data.tooltip.len().min(notify.szTip.len()) - 1;
    notify.szTip[..length].copy_from_slice(&data.tooltip[..length]);
    notify
}

/// Add the icon to the notification area. Fails while Explorer is not
/// running; `TaskbarCreated` retries.
fn add_icon(window: HWND, data: &WindowData) -> bool {
    let mut notify = notify_data(window, data);
    // SAFETY: `notify` is a fully initialized NOTIFYICONDATAW for this window.
    let added = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const notify) } != 0;
    if added {
        notify.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        // SAFETY: as above.
        unsafe { Shell_NotifyIconW(NIM_SETVERSION, &raw const notify) };
    }
    data.added.set(added);
    added
}

fn remove_icon(window: HWND, data: &WindowData) {
    if data.added.replace(false) {
        let notify = notify_data(window, data);
        // SAFETY: `notify` names the icon `add_icon` added.
        unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const notify) };
    }
}

/// Tell the window whether the icon shows.
fn report_shown(data: &WindowData, shown: bool) {
    if data.shown.try_send(shown).is_err() {
        debug!(shown, "Tray icon state after the window stopped listening");
    }
}

/// Add the icon again after Explorer restarted, and report the outcome. A
/// refusal is reported at once, so the window is not hidden meanwhile, and
/// starts the retry timer.
fn re_add_icon(window: HWND, data: &WindowData) {
    data.added.set(false);
    if add_icon(window, data) {
        data.retries_left.set(0);
        // SAFETY: stops this window's own timer, if it runs; a no-op if not.
        unsafe { KillTimer(window, RETRY_TIMER) };
        report_shown(data, true);
        return;
    }
    warn!("The notification area refused the tray icon after Explorer restarted; retrying");
    report_shown(data, false);
    data.retries_left.set(MAX_RETRIES);
    // SAFETY: a timer on this thread's own window, replacing any running
    // one; WM_TIMER below handles it.
    if unsafe { SetTimer(window, RETRY_TIMER, RETRY_INTERVAL_MS, None) } == 0 {
        warn!("Could not schedule another try at the tray icon");
        data.retries_left.set(0);
    }
}

/// One retry from the timer `re_add_icon` started.
fn retry_icon(window: HWND, data: &WindowData) {
    let left = data.retries_left.get();
    let added = left > 0 && add_icon(window, data);
    if added || left <= 1 {
        data.retries_left.set(0);
        // SAFETY: stops this window's own timer.
        unsafe { KillTimer(window, RETRY_TIMER) };
    } else {
        data.retries_left.set(left - 1);
    }
    if added {
        report_shown(data, true);
    } else if left == 1 {
        warn!("The notification area kept refusing the tray icon; closing the window quits");
    }
}

fn send(data: &WindowData, command: TrayCommand) {
    if data.requests.try_send(TrayRequest::new(command)).is_err() {
        debug!(?command, "Tray request after the window stopped listening");
    }
}

/// The anchor point a `NOTIFYICON_VERSION_4` callback carries in `wparam`.
fn anchor(wparam: WPARAM) -> (i32, i32) {
    let x = i32::from((wparam & 0xFFFF) as u16 as i16);
    let y = i32::from(((wparam >> 16) & 0xFFFF) as u16 as i16);
    (x, y)
}

/// Open the menu at `(x, y)` and act on the chosen item.
fn show_menu(window: HWND, data: &WindowData, x: i32, y: i32) {
    let entries = {
        let shared = data.shared.lock().unwrap_or_else(PoisonError::into_inner);
        menu_entries(&shared.labels, shared.state)
    };
    // SAFETY: plain Win32 calls on a menu this function creates and destroys
    // and on the tray window, which outlives the call.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        for entry in &entries {
            match entry {
                MenuEntry::Separator => {
                    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                }
                MenuEntry::Item { label, command } => {
                    let label = wide(&escape_mnemonics(label));
                    AppendMenuW(menu, MF_STRING, usize::from(command.id()), label.as_ptr());
                }
            }
        }
        // Without this the menu does not close when the user clicks away.
        SetForegroundWindow(window);
        let chosen = TrackPopupMenuEx(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            x,
            y,
            window,
            std::ptr::null(),
        );
        PostMessageW(window, WM_NULL, 0, 0);
        DestroyMenu(menu);
        if let Some(command) = TrayCommand::from_id(i64::from(chosen)) {
            send(data, command);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        // SAFETY: for WM_NCCREATE, `lparam` points to the CREATESTRUCTW whose
        // `lpCreateParams` is the `WindowData` that `run` passed.
        unsafe {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
    }
    // SAFETY: GWLP_USERDATA is null or the `WindowData` that `run` owns,
    // which outlives the window.
    let data = unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const WindowData).as_ref() };
    if let Some(data) = data {
        match message {
            WM_TRAY => {
                // NOTIFYICON_VERSION_4 puts the event in the low word.
                match (lparam as usize & 0xFFFF) as u32 {
                    NIN_SELECT | NIN_KEYSELECT => send(data, TrayCommand::ToggleWindow),
                    WM_CONTEXTMENU => {
                        let (x, y) = anchor(wparam);
                        show_menu(window, data, x, y);
                    }
                    _ => {}
                }
                return 0;
            }
            WM_TIMER if wparam == RETRY_TIMER => {
                retry_icon(window, data);
                return 0;
            }
            WM_CLOSE => {
                // SAFETY: ends a menu this thread may be tracking, and the
                // retry timer, if either runs; no-ops otherwise. `run`
                // destroys the window once its loop ends.
                unsafe {
                    EndMenu();
                    KillTimer(window, RETRY_TIMER);
                    remove_icon(window, data);
                    PostQuitMessage(0);
                }
                return 0;
            }
            _ if message == data.taskbar_created && data.taskbar_created != 0 => {
                // Explorer restarted, and forgot every icon.
                re_add_icon(window, data);
                return 0;
            }
            _ => {}
        }
    }
    // SAFETY: the default handling for every other message.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// The application icon at the small-icon size, or the stock one.
fn load_icon(instance: HINSTANCE) -> (HICON, bool) {
    // SAFETY: loads a resource of this module by ordinal, or a stock icon.
    unsafe {
        let icon = LoadImageW(
            instance,
            APP_ICON_RESOURCE as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_DEFAULTCOLOR,
        );
        if icon.is_null() {
            (LoadIconW(std::ptr::null_mut(), IDI_APPLICATION), false)
        } else {
            (icon as HICON, true)
        }
    }
}

/// The tray thread: create the window and the icon, report, and run the
/// window's message loop until the icon is dropped.
fn run(
    shared: Arc<Mutex<Shared>>,
    requests: async_channel::Sender<TrayRequest>,
    shown: async_channel::Sender<bool>,
    ready: &mpsc::SyncSender<Result<usize, StartError>>,
) {
    let class_name = wide(CLASS_NAME);
    let tooltip = wide(
        &shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .labels
            .tooltip,
    );
    // SAFETY: Win32 calls on this thread's own window class and window. The
    // `WindowData` box lives until after the window is destroyed, and the
    // window procedure only reads it.
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        let (icon, owns_icon) = load_icon(instance);
        let taskbar_created = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
        let data = Box::into_raw(Box::new(WindowData {
            shared,
            requests,
            shown,
            retries_left: Cell::new(0),
            taskbar_created,
            icon,
            owns_icon,
            tooltip,
            added: Cell::new(false),
        }));
        let class = WNDCLASSEXW {
            cbSize: u32::try_from(std::mem::size_of::<WNDCLASSEXW>()).unwrap_or(u32::MAX),
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        // Registering again after an earlier icon fails harmlessly: the
        // class is unregistered below, but a failed unregister leaves it.
        RegisterClassExW(&raw const class);
        let window = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            data.cast_const().cast(),
        );
        if window.is_null() {
            let _ = ready.send(Err(StartError(
                "could not create the tray window".to_owned(),
            )));
            finish(data, &class_name, instance);
            return;
        }
        if !add_icon(window, &*data) {
            warn!("Could not add the tray icon");
            let _ = ready.send(Err(StartError(
                "the notification area did not accept the icon".to_owned(),
            )));
            DestroyWindow(window);
            finish(data, &class_name, instance);
            return;
        }
        let _ = ready.send(Ok(window as usize));

        let mut message = MSG::default();
        while GetMessageW(&raw mut message, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
        remove_icon(window, &*data);
        SetWindowLongPtrW(window, GWLP_USERDATA, 0);
        DestroyWindow(window);
        finish(data, &class_name, instance);
    }
}

/// Free what `run` allocated, once the window is gone.
///
/// # Safety
///
/// `data` came from `Box::into_raw` in `run`, and no window refers to it.
unsafe fn finish(data: *mut WindowData, class_name: &[u16], instance: HINSTANCE) {
    // SAFETY: the caller's contract.
    let data = unsafe { Box::from_raw(data) };
    // SAFETY: destroys only an icon `load_icon` loaded, and the class this
    // thread registered.
    unsafe {
        if data.owns_icon {
            DestroyIcon(data.icon);
        }
        UnregisterClassW(class_name.as_ptr(), instance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_are_signed_screen_coordinates() {
        assert_eq!(anchor(0x0020_0010), (16, 32));
        // A monitor left of or above the primary one has negative ones.
        assert_eq!(anchor(0xFFFF_FFF0), (-16, -1));
    }

    #[test]
    fn labels_keep_their_ampersands() {
        assert_eq!(escape_mnemonics("Rock & Roll"), "Rock && Roll");
        assert_eq!(wide("ab"), [u16::from(b'a'), u16::from(b'b'), 0]);
    }
}
