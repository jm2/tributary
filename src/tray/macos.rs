//! The macOS menu bar icon: an `NSStatusItem` with a menu.
//!
//! AppKit objects belong to the main thread, where GTK's macOS backend runs
//! the `NSApplication` loop, so the item is created, changed and removed
//! there, and its menu's actions run there too. The icon is the system's
//! "music.note" symbol as a template image, so it follows the menu bar's
//! light and dark appearance like other menu bar icons; macOS 10.15 and
//! earlier, which lack symbols, show the app's name instead.

use objc2::rc::Retained;
use objc2::runtime::NSObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSObjectProtocol, NSString};
use tracing::debug;

use super::{
    menu_entries, MenuEntry, StartError, TrayCommand, TrayIcon, TrayLabels, TrayRequest, TraySetup,
    TrayState,
};

/// The SF Symbol the menu bar shows.
const SYMBOL: &str = "music.note";

struct TargetIvars {
    requests: async_channel::Sender<TrayRequest>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `MenuTarget`
    // does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "TributaryTrayMenuTarget"]
    #[ivars = TargetIvars]
    struct MenuTarget;

    impl MenuTarget {
        /// Every menu item's action; the item's tag names its command.
        #[unsafe(method(trayItemChosen:))]
        fn item_chosen(&self, sender: &NSMenuItem) {
            let Some(command) = TrayCommand::from_id(i64::try_from(sender.tag()).unwrap_or(0))
            else {
                return;
            };
            if self.ivars().requests.try_send(TrayRequest::new(command)).is_err() {
                debug!(?command, "Tray request after the window stopped listening");
            }
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker, requests: async_channel::Sender<TrayRequest>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TargetIvars { requests });
        // SAFETY: NSObject's designated initializer.
        unsafe { msg_send![super(this), init] }
    }
}

struct MenuBarIcon {
    mtm: MainThreadMarker,
    item: Retained<NSStatusItem>,
    menu: Retained<NSMenu>,
    /// The menu items' action target, which the items reference weakly.
    target: Retained<MenuTarget>,
    labels: TrayLabels,
}

impl MenuBarIcon {
    /// Fill the menu for `state`.
    fn fill(&self, state: TrayState) {
        self.menu.removeAllItems();
        for entry in menu_entries(&self.labels, state) {
            let item = match entry {
                MenuEntry::Separator => NSMenuItem::separatorItem(self.mtm),
                MenuEntry::Item { label, command } => {
                    // SAFETY: `trayItemChosen:` is the target's own action,
                    // which takes the sending item.
                    let item = unsafe {
                        NSMenuItem::initWithTitle_action_keyEquivalent(
                            NSMenuItem::alloc(self.mtm),
                            &NSString::from_str(&label),
                            Some(sel!(trayItemChosen:)),
                            &NSString::new(),
                        )
                    };
                    // SAFETY: the target answers `trayItemChosen:`, and the
                    // icon keeps it alive as long as the menu.
                    unsafe { item.setTarget(Some(&self.target)) };
                    item.setTag(isize::from(command.id()));
                    item
                }
            };
            self.menu.addItem(&item);
        }
    }
}

impl TrayIcon for MenuBarIcon {
    fn update(&mut self, state: TrayState) {
        self.fill(state);
    }
}

impl Drop for MenuBarIcon {
    fn drop(&mut self) {
        self.item.setMenu(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

pub(super) fn start(setup: TraySetup) -> Result<Box<dyn TrayIcon>, StartError> {
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        StartError("the menu bar is reached only from the main thread".to_owned())
    })?;
    let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
    let tooltip = NSString::from_str(&setup.labels.tooltip);
    if let Some(button) = item.button(mtm) {
        match NSImage::imageWithSystemSymbolName_accessibilityDescription(
            &NSString::from_str(SYMBOL),
            Some(&tooltip),
        ) {
            Some(image) => {
                image.setTemplate(true);
                button.setImage(Some(&image));
            }
            None => button.setTitle(&tooltip),
        }
        button.setToolTip(Some(&tooltip));
    }
    let menu = NSMenu::new(mtm);
    // Every item is always available; the window decides what each does.
    menu.setAutoenablesItems(false);
    let icon = MenuBarIcon {
        mtm,
        item,
        menu,
        target: MenuTarget::new(mtm, setup.requests),
        labels: setup.labels,
    };
    icon.fill(setup.state);
    icon.item.setMenu(Some(&icon.menu));
    Ok(Box::new(icon))
}
