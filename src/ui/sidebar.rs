//! Sidebar — `GtkListView` of media backend sources, grouped by category.
//!
//! The sidebar is driven by a `gio::ListStore<SourceObject>` that can be
//! mutated at runtime (e.g., to add mDNS-discovered servers).
//!
//! DAAP sources get a monochrome eject button for disconnecting.
//! Manually-added servers get a trash button for removal. The My Stations
//! row gets a `+` button for adding a saved radio station.

use gtk::glib::variant::{FromVariant, ToVariant};
use gtk::prelude::*;
use gtk::{gio, glib};

use std::cell::RefCell;
use std::rc::Rc;

use super::context_menu;
use super::objects::{HeaderKind, PlaylistSidebarKind, SourceObject};
use tracing::debug;

/// Playlist action emitted from the sidebar context menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistAction {
    /// Create a new regular playlist.
    CreateRegular,
    /// Create a new smart playlist.
    CreateSmart,
    /// Rename a playlist (id).
    Rename(String),
    /// Delete a playlist (id).
    Delete(String),
    /// Edit smart playlist rules (id).
    EditSmart(String),
    /// Import a playlist from an XSPF file.
    ImportPlaylist,
    /// Browse playlists exposed by connected servers.
    BrowseServerPlaylists,
    /// Export a playlist to an XSPF file (id).
    ExportPlaylist(String),
    /// Reorder the playlist sidebar presentation order (full ordered id list).
    Reorder(Vec<String>),
    /// Copy a playlist's local files and an `.m3u8` to a device (id).
    CopyToDevice(String, super::device_copy::CopyDestination),
}

/// Compute the sidebar playlist order after a drag moves `dragged_id`
/// next to `target_id`.
///
/// Returns `None` when the drop is a no-op (same row) or either id is
/// unknown. `before` places the dragged playlist in front of the target.
fn reorder_playlist_ids(
    current: &[String],
    dragged_id: &str,
    target_id: &str,
    before: bool,
) -> Option<Vec<String>> {
    if dragged_id == target_id {
        return None;
    }
    let dragged_pos = current.iter().position(|id| id == dragged_id)?;
    let mut ids = current.to_vec();
    ids.remove(dragged_pos);
    let target_pos = ids.iter().position(|id| id == target_id)?;
    let insert_at = if before { target_pos } else { target_pos + 1 };
    ids.insert(insert_at, dragged_id.to_string());
    Some(ids)
}

/// The playlist ids in their current sidebar display order.
fn playlist_ids_in_store_order(store: &gtk::gio::ListStore) -> Vec<String> {
    (0..store.n_items())
        .filter_map(|position| store.item(position))
        .filter_map(|obj| obj.downcast::<SourceObject>().ok())
        .filter(SourceObject::is_playlist)
        .map(|src| src.playlist_id())
        .collect()
}

/// Action represented by the recycled row's trailing button.
#[derive(Debug, PartialEq, Eq)]
enum SidebarButtonAction {
    OpenPlaylistMenu,
    AddStation,
    Disconnect(String),
    Delete(String),
}

/// The window action that opens the Add Station dialog.
const ADD_STATION_ACTION: &str = "win.radio-add-station";

/// Resolve the trailing-button action from the source bound right now.
///
/// This intentionally derives no state from an earlier `bind` invocation:
/// `GtkListItem` widgets are recycled, and several connection flows force a
/// remove/reinsert to refresh a row.
fn sidebar_button_action(source: &SourceObject) -> Option<SidebarButtonAction> {
    if source.is_header() {
        return source
            .is_playlist_header()
            .then_some(SidebarButtonAction::OpenPlaylistMenu);
    }

    if source.connecting() {
        return None;
    }

    if source.backend_type() == super::radio::MY_STATIONS_SOURCE_KEY {
        return Some(SidebarButtonAction::AddStation);
    }

    if source.backend_type() == "daap" && source.connected() {
        return source
            .source_id()
            .map(|id| SidebarButtonAction::Disconnect(id.to_string()));
    }

    if source.manually_added() && (source.connected() || !source.server_url().is_empty()) {
        return source
            .source_id()
            .map(|id| SidebarButtonAction::Delete(id.to_string()));
    }

    None
}

fn configure_action_button(button: &gtk::Button, action: Option<&SidebarButtonAction>) {
    match action {
        Some(SidebarButtonAction::OpenPlaylistMenu) => {
            button.set_icon_name("list-add-symbolic");
            button.set_tooltip_text(Some(rust_i18n::t!("sidebar.new_playlist_menu").as_ref()));
            button.set_visible(true);
        }
        Some(SidebarButtonAction::AddStation) => {
            button.set_icon_name("list-add-symbolic");
            button.set_tooltip_text(Some(rust_i18n::t!("radio_stations.add_menu").as_ref()));
            button.set_visible(true);
        }
        Some(SidebarButtonAction::Disconnect(_)) => {
            button.set_icon_name("media-eject-symbolic");
            button.set_tooltip_text(Some(rust_i18n::t!("sidebar.disconnect").as_ref()));
            button.set_visible(true);
        }
        Some(SidebarButtonAction::Delete(_)) => {
            button.set_icon_name("user-trash-symbolic");
            button.set_tooltip_text(Some(rust_i18n::t!("sidebar.remove_server").as_ref()));
            button.set_visible(true);
        }
        None => {
            button.set_icon_name("");
            button.set_tooltip_text(None);
            button.set_visible(false);
        }
    }
}

/// Emit one row action: server actions go to their channels, while the
/// playlist menu and the Add Station dialog open through the row's widgets.
fn emit_sidebar_button_action(
    action: SidebarButtonAction,
    disconnect_tx: &async_channel::Sender<String>,
    delete_tx: &async_channel::Sender<String>,
    open_playlist_menu: &dyn Fn(),
    add_station: &dyn Fn(),
) {
    match action {
        SidebarButtonAction::OpenPlaylistMenu => open_playlist_menu(),
        SidebarButtonAction::AddStation => add_station(),
        SidebarButtonAction::Disconnect(source_key) => {
            let _ = disconnect_tx.try_send(source_key);
        }
        SidebarButtonAction::Delete(source_key) => {
            let _ = delete_tx.try_send(source_key);
        }
    }
}

/// Encode one recycled row's current action as the immutable activation
/// target installed by the factory's `bind` callback.
///
/// `GtkListItem` and its child widgets outlive any individual model binding.
/// Keeping the current source in the button's action target means the one
/// setup-time signal handler never captures a source from an earlier bind,
/// while `unbind` can explicitly revoke the target before GTK recycles it.
fn sidebar_button_action_target(action: Option<&SidebarButtonAction>) -> glib::Variant {
    match action {
        Some(SidebarButtonAction::OpenPlaylistMenu) => ("open", "").to_variant(),
        Some(SidebarButtonAction::AddStation) => ("add-station", "").to_variant(),
        Some(SidebarButtonAction::Disconnect(source_key)) => {
            ("disconnect", source_key.as_str()).to_variant()
        }
        Some(SidebarButtonAction::Delete(source_key)) => {
            ("delete", source_key.as_str()).to_variant()
        }
        None => ("none", "").to_variant(),
    }
}

fn sidebar_button_action_from_target(target: &glib::Variant) -> Option<SidebarButtonAction> {
    let (kind, source_key) = <(String, String)>::from_variant(target)?;
    match kind.as_str() {
        "open" if source_key.is_empty() => Some(SidebarButtonAction::OpenPlaylistMenu),
        "add-station" if source_key.is_empty() => Some(SidebarButtonAction::AddStation),
        "disconnect" if !source_key.is_empty() => Some(SidebarButtonAction::Disconnect(source_key)),
        "delete" if !source_key.is_empty() => Some(SidebarButtonAction::Delete(source_key)),
        "none" if source_key.is_empty() => None,
        _ => None,
    }
}

/// Build the single row-lifetime action installed during factory setup.
/// Rebinding changes only the action target; it never adds another handler.
fn sidebar_row_action(
    disconnect_tx: &async_channel::Sender<String>,
    delete_tx: &async_channel::Sender<String>,
    open_playlist_menu: impl Fn() + 'static,
    add_station: impl Fn() + 'static,
) -> gio::SimpleAction {
    let parameter_type = glib::VariantTy::new("(ss)").expect("valid sidebar action type");
    let action = gio::SimpleAction::new("invoke", Some(parameter_type));
    let disconnect_tx = disconnect_tx.clone();
    let delete_tx = delete_tx.clone();
    action.connect_activate(move |_, target| {
        let Some(action) = target.and_then(sidebar_button_action_from_target) else {
            return;
        };
        emit_sidebar_button_action(
            action,
            &disconnect_tx,
            &delete_tx,
            &open_playlist_menu,
            &add_station,
        );
    });
    action
}

/// Open the Add Station dialog through the window that hosts `widget`.
fn activate_add_station(widget: &impl IsA<gtk::Widget>) {
    if widget.activate_action(ADD_STATION_ACTION, None).is_err() {
        debug!("Sidebar: the Add Station action is not installed");
    }
}

/// The context menu of a saved server row: forgetting the password it may
/// have remembered in the system keyring. Other rows have no menu.
fn saved_server_menu(
    source: &SourceObject,
    forget_password_tx: &async_channel::Sender<String>,
) -> Option<(gio::Menu, gio::SimpleActionGroup)> {
    if source.is_header() || !source.manually_added() || source.server_url().is_empty() {
        return None;
    }
    let source_key = source.source_id()?.to_string();
    let menu = gio::Menu::new();
    let action_group = gio::SimpleActionGroup::new();
    let action = gio::SimpleAction::new("forget-password", None);
    let tx = forget_password_tx.clone();
    action.connect_activate(move |_, _| {
        let _ = tx.try_send(source_key.clone());
    });
    action_group.add_action(&action);
    menu.append(
        Some(rust_i18n::t!("sidebar.forget_password").as_ref()),
        Some("forget-password"),
    );
    Some((menu, action_group))
}

fn playlist_creation_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append(
        Some(rust_i18n::t!("sidebar.new_playlist_menu").as_ref()),
        Some("pl-add.create-regular"),
    );
    menu.append(
        Some(rust_i18n::t!("sidebar.new_smart_playlist_menu").as_ref()),
        Some("pl-add.create-smart"),
    );
    menu.append(
        Some(rust_i18n::t!("playlist_io.import_menu").as_ref()),
        Some("pl-add.import"),
    );
    menu.append(
        Some(rust_i18n::t!("server_playlists.browse_menu").as_ref()),
        Some("pl-add.browse-server-playlists"),
    );
    menu
}

fn playlist_creation_action_group(
    tx: &async_channel::Sender<PlaylistAction>,
) -> gio::SimpleActionGroup {
    let action_group = gio::SimpleActionGroup::new();

    let tx_regular = tx.clone();
    let regular = gio::SimpleAction::new("create-regular", None);
    regular.connect_activate(move |_, _| {
        let _ = tx_regular.try_send(PlaylistAction::CreateRegular);
    });
    action_group.add_action(&regular);

    let tx_smart = tx.clone();
    let smart = gio::SimpleAction::new("create-smart", None);
    smart.connect_activate(move |_, _| {
        let _ = tx_smart.try_send(PlaylistAction::CreateSmart);
    });
    action_group.add_action(&smart);

    let tx_import = tx.clone();
    let import = gio::SimpleAction::new("import", None);
    import.connect_activate(move |_, _| {
        let _ = tx_import.try_send(PlaylistAction::ImportPlaylist);
    });
    action_group.add_action(&import);

    let tx_browse = tx.clone();
    let browse = gio::SimpleAction::new("browse-server-playlists", None);
    browse.connect_activate(move |_, _| {
        let _ = tx_browse.try_send(PlaylistAction::BrowseServerPlaylists);
    });
    action_group.add_action(&browse);

    action_group
}

/// Build the initial sidebar source list.
///
/// Only the Local, Internet Radio and Playlists sections are created
/// statically. Remote category headers (Subsonic, Jellyfin / Plex, DAAP) are
/// added dynamically when servers are discovered or configured — see
/// `window.rs`.
pub fn build_sources() -> Vec<SourceObject> {
    vec![
        SourceObject::header(rust_i18n::t!("sidebar.local").as_ref(), HeaderKind::Local),
        SourceObject::source(
            rust_i18n::t!("sidebar.local_filesystem").as_ref(),
            "local",
            "drive-harddisk-symbolic",
        ),
        // Internet Radio sources (always present).
        SourceObject::header(
            rust_i18n::t!("sidebar.internet_radio").as_ref(),
            HeaderKind::InternetRadio,
        ),
        SourceObject::source(
            rust_i18n::t!("sidebar.top_clicked").as_ref(),
            "radio-topclick",
            "network-wireless-symbolic",
        ),
        SourceObject::source(
            rust_i18n::t!("sidebar.top_voted").as_ref(),
            "radio-topvote",
            "network-wireless-symbolic",
        ),
        SourceObject::source(
            rust_i18n::t!("sidebar.stations_near_me").as_ref(),
            "radio-nearme",
            "network-wireless-symbolic",
        ),
        SourceObject::source(
            rust_i18n::t!("sidebar.my_stations").as_ref(),
            super::radio::MY_STATIONS_SOURCE_KEY,
            "starred-symbolic",
        ),
        // Playlists section (entries populated dynamically after DB load).
        SourceObject::header(
            rust_i18n::t!("sidebar.playlists").as_ref(),
            HeaderKind::Playlists,
        ),
    ]
}

/// Build the source sidebar.
///
/// Returns `(sidebar_box, ListStore, SingleSelection, disconnect_rx, delete_rx, add_button, playlist_action_rx)`.
///
/// * `disconnect_rx` emits the stable `SourceId` of a DAAP source when the
///   user clicks its eject button.
/// * `delete_rx` emits the stable `SourceId` of a manually-added source when
///   the user clicks its trash button.
/// * `add_button` is the `+` button for adding manual servers (wired in `window.rs`).
/// * `playlist_action_rx` emits playlist CRUD actions from the context menu.
/// * `forget_password_tx`, when provided, gives every saved server row a
///   context menu whose "Forget Saved Password" emits its stable `SourceId`.
///   It is `None` on platforms without a native keyring.
/// * `playlist_row_drop`, when provided, attaches a per-row `DropTarget` to
///   every sidebar row during factory setup so drops resolve to the row the
///   pointer is on, not the row the keyboard selection last visited. The
///   context is created by the caller after `WindowState` is wired, so the
///   factory stores an `Rc<RefCell<Option<...>>>` and consults it lazily on
///   each row.
type SidebarBuildOutput = (
    gtk::Box,
    gio::ListStore,
    gtk::SingleSelection,
    async_channel::Receiver<String>,
    async_channel::Receiver<String>,
    gtk::Button,
    async_channel::Receiver<PlaylistAction>,
);

pub fn build_sidebar(
    initial_sources: &[SourceObject],
    playlist_row_drop: Rc<RefCell<Option<super::context_menu::PlaylistRowDropContext>>>,
    forget_password_tx: Option<async_channel::Sender<String>>,
) -> SidebarBuildOutput {
    let store = gio::ListStore::new::<SourceObject>();
    for src in initial_sources {
        store.append(src);
    }

    let selection = gtk::SingleSelection::new(Some(store.clone()));
    selection.set_autoselect(false);
    selection.set_can_unselect(true);
    // Skip the "Local" header row — select the first actual source.
    selection.set_selected(1);

    // Channel for DAAP disconnect (eject) requests.
    let (disconnect_tx, disconnect_rx) = async_channel::unbounded::<String>();
    // Channel for manual server delete (trash) requests.
    let (delete_tx, delete_rx) = async_channel::unbounded::<String>();

    // ── Playlist action channel (shared by header "+" button and context menu) ──
    let (playlist_action_tx, playlist_action_rx) = async_channel::unbounded::<PlaylistAction>();

    let factory = gtk::SignalListItemFactory::new();

    {
        let store_for_setup = store.clone();
        let tx_for_setup = playlist_action_tx.clone();
        let disconnect_tx_for_setup = disconnect_tx.clone();
        let delete_tx_for_setup = delete_tx.clone();
        let playlist_row_drop_for_setup = playlist_row_drop.clone();
        let forget_password_for_setup = forget_password_tx.clone();
        factory.connect_setup(move |_, list_item| {
            let list_item = list_item
                .downcast_ref::<gtk::ListItem>()
                .expect("ListItem expected");
            let row_box = gtk::Box::builder()
                .orientation(gtk::Orientation::Horizontal)
                .spacing(8)
                .margin_start(8)
                .margin_end(8)
                .margin_top(4)
                .margin_bottom(4)
                .build();

            let icon = gtk::Image::builder().pixel_size(16).build();
            let spinner = gtk::Spinner::builder()
                .spinning(true)
                .width_request(16)
                .height_request(16)
                .visible(false)
                .build();
            let label = gtk::Label::builder()
                .halign(gtk::Align::Start)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            // Action button: playlist add, DAAP eject, or manual trash.
            let action_btn = gtk::Button::builder()
                .css_classes(["flat", "circular"])
                .visible(false)
                .build();

            row_box.append(&icon);
            row_box.append(&spinner);
            row_box.append(&label);
            row_box.append(&action_btn);
            list_item.set_child(Some(&row_box));

            // Connect the recycled button exactly once. Every bind replaces
            // its immutable action target and unbind revokes it, so a prior
            // source never remains reachable through this row-lifetime
            // handler.
            let playlist_actions = playlist_creation_action_group(&tx_for_setup);
            action_btn.insert_action_group("pl-add", Some(&playlist_actions));

            let tx_for_menu = tx_for_setup.clone();
            let button_for_menu = action_btn.downgrade();
            let button_for_station = action_btn.downgrade();
            let row_action = sidebar_row_action(
                &disconnect_tx_for_setup,
                &delete_tx_for_setup,
                {
                    let tx_source = tx_for_menu.clone();
                    move || {
                        let Some(button) = button_for_menu.upgrade() else {
                            return;
                        };
                        let popover = context_menu::popover_from_menu_model(
                            &button,
                            &playlist_creation_menu(),
                            &playlist_creation_action_group(&tx_source),
                        );
                        popover.popup();
                    }
                },
                move || {
                    if let Some(button) = button_for_station.upgrade() {
                        activate_add_station(&button);
                    }
                },
            );
            let row_actions = gio::SimpleActionGroup::new();
            row_actions.add_action(&row_action);
            row_box.insert_action_group("sidebar-row", Some(&row_actions));
            action_btn.set_action_target_value(Some(&sidebar_button_action_target(None)));
            action_btn.set_action_name(Some("sidebar-row.invoke"));

            // Per-row context menu, on a right-click or a long press.
            //
            // The gestures are attached to row_box (not the ListView) because
            // header rows are non-selectable, which means a ListView-level
            // handler that resolves the target via `selection.selected()`
            // can never see the "Playlists" header.  Per-row gestures sidestep
            // that entirely: they resolve the target via `list_item.position()`,
            // which tracks the current binding even for non-selectable rows.
            let store_for_gesture = store_for_setup.clone();
            let tx_for_gesture = tx_for_setup.clone();
            let list_item_for_gesture = list_item.clone();
            let row_box_for_gesture = row_box.clone();
            let forget_password_for_gesture = forget_password_for_setup.clone();
            let open_menu = Rc::new(move |x: f64, y: f64| -> bool {
                let pos = list_item_for_gesture.position();
                let Some(item) = store_for_gesture.item(pos) else {
                    return false;
                };
                let Some(src) = item.downcast_ref::<SourceObject>() else {
                    return false;
                };

                let playlist_kind = src.playlist_kind();
                let is_playlist = src.is_playlist();
                let is_playlist_header = src.is_playlist_header();
                let is_my_stations = src.backend_type() == super::radio::MY_STATIONS_SOURCE_KEY;
                if !is_playlist && !is_playlist_header && !is_my_stations {
                    let Some((menu, action_group)) = forget_password_for_gesture
                        .as_ref()
                        .and_then(|tx| saved_server_menu(src, tx))
                    else {
                        return false;
                    };
                    let popover = context_menu::popover_from_menu_model(
                        &row_box_for_gesture,
                        &menu,
                        &action_group,
                    );
                    #[allow(clippy::cast_possible_truncation)]
                    popover
                        .set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                    popover.popup();
                    return true;
                }

                let tx = tx_for_gesture.clone();
                let pid = src.playlist_id();
                let menu = gio::Menu::new();
                let action_group = gio::SimpleActionGroup::new();

                if is_my_stations {
                    let a = gio::SimpleAction::new("add-station", None);
                    let row = row_box_for_gesture.downgrade();
                    a.connect_activate(move |_, _| {
                        if let Some(row) = row.upgrade() {
                            activate_add_station(&row);
                        }
                    });
                    action_group.add_action(&a);
                    menu.append(
                        Some(rust_i18n::t!("radio_stations.add_menu").as_ref()),
                        Some("add-station"),
                    );
                } else if is_playlist_header {
                    let a = gio::SimpleAction::new("new-playlist", None);
                    let tx_c = tx.clone();
                    a.connect_activate(move |_, _| {
                        let _ = tx_c.try_send(PlaylistAction::CreateRegular);
                    });
                    action_group.add_action(&a);
                    menu.append(
                        Some(rust_i18n::t!("sidebar.new_playlist_menu").as_ref()),
                        Some("new-playlist"),
                    );

                    let a = gio::SimpleAction::new("new-smart", None);
                    let tx_c = tx.clone();
                    a.connect_activate(move |_, _| {
                        let _ = tx_c.try_send(PlaylistAction::CreateSmart);
                    });
                    action_group.add_action(&a);
                    menu.append(
                        Some(rust_i18n::t!("sidebar.new_smart_playlist_menu").as_ref()),
                        Some("new-smart"),
                    );

                    let a = gio::SimpleAction::new("import", None);
                    let tx_c = tx.clone();
                    a.connect_activate(move |_, _| {
                        let _ = tx_c.try_send(PlaylistAction::ImportPlaylist);
                    });
                    action_group.add_action(&a);
                    menu.append(
                        Some(rust_i18n::t!("playlist_io.import_menu").as_ref()),
                        Some("import"),
                    );
                } else if matches!(
                    playlist_kind,
                    Some(PlaylistSidebarKind::EditableRegular | PlaylistSidebarKind::EditableSmart)
                ) {
                    let a = gio::SimpleAction::new("rename", None);
                    let tx_c = tx.clone();
                    let pid_c = pid.clone();
                    a.connect_activate(move |_, _| {
                        let _ = tx_c.try_send(PlaylistAction::Rename(pid_c.clone()));
                    });
                    action_group.add_action(&a);
                    menu.append(Some(&rust_i18n::t!("sidebar.rename")), Some("rename"));

                    let a = gio::SimpleAction::new("export", None);
                    let tx_c = tx.clone();
                    let pid_c = pid.clone();
                    a.connect_activate(move |_, _| {
                        let _ = tx_c.try_send(PlaylistAction::ExportPlaylist(pid_c.clone()));
                    });
                    action_group.add_action(&a);
                    menu.append(
                        Some(&rust_i18n::t!("playlist_io.export_menu")),
                        Some("export"),
                    );

                    let a = gio::SimpleAction::new("delete", None);
                    let tx_c = tx.clone();
                    let pid_c = pid.clone();
                    a.connect_activate(move |_, _| {
                        let _ = tx_c.try_send(PlaylistAction::Delete(pid_c.clone()));
                    });
                    action_group.add_action(&a);
                    menu.append(Some(&rust_i18n::t!("sidebar.delete")), Some("delete"));

                    if playlist_kind == Some(PlaylistSidebarKind::EditableSmart) {
                        let a = gio::SimpleAction::new("edit-smart", None);
                        let tx_c = tx.clone();
                        let pid_c = pid.clone();
                        a.connect_activate(move |_, _| {
                            let _ = tx_c.try_send(PlaylistAction::EditSmart(pid_c.clone()));
                        });
                        action_group.add_action(&a);
                        menu.append(
                            Some(&rust_i18n::t!("sidebar.edit_smart_playlist")),
                            Some("edit-smart"),
                        );
                    }

                    let tx_c = tx.clone();
                    let pid_c = pid.clone();
                    let copy_to_device: Rc<dyn Fn(super::device_copy::CopyDestination)> =
                        Rc::new(move |destination| {
                            let _ = tx_c
                                .try_send(PlaylistAction::CopyToDevice(pid_c.clone(), destination));
                        });
                    super::device_copy::append_menu_items(
                        &menu,
                        &action_group,
                        "",
                        super::device_copy::writable_devices(&store_for_gesture),
                        &copy_to_device,
                    );
                } else {
                    // Pull mirrors deliberately have no ordinary rename,
                    // export, delete, or smart-rule action. Record E adds
                    // their dedicated synchronization/recovery actions.
                    return false;
                }

                let popover = context_menu::popover_from_menu_model(
                    &row_box_for_gesture,
                    &menu,
                    &action_group,
                );
                #[allow(clippy::cast_possible_truncation)]
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.popup();
                true
            });

            let gesture = gtk::GestureClick::new();
            gesture.set_button(3);
            gesture.connect_pressed({
                let open_menu = Rc::clone(&open_menu);
                move |_, _n_press, x, y| {
                    open_menu(x, y);
                }
            });
            row_box.add_controller(gesture);
            if context_menu::CONTROL_CLICK_OPENS_MENU {
                let open_menu = Rc::clone(&open_menu);
                row_box.add_controller(context_menu::control_click_menu_gesture(move |_, x, y| {
                    open_menu(x, y)
                }));
            }

            let gesture = gtk::GestureLongPress::builder().touch_only(true).build();
            gesture.connect_pressed(move |gesture, x, y| {
                if open_menu(x, y) {
                    // Lifting the finger must not open the playlist as well.
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            });
            row_box.add_controller(gesture);

            // ── Playlist drag & drop reorder ──────────────────────────────
            //
            // Only playlist rows initiate a drag; the payload is the playlist
            // id carried as a string value. The drop target is per-row so it
            // resolves the exact target position via `list_item.position()`
            // (the same mechanism as the context-menu gesture above).
            let drag_source = gtk::DragSource::new();
            drag_source.set_actions(gtk::gdk::DragAction::MOVE);
            {
                let store_for_drag = store_for_setup.clone();
                let list_item_for_drag = list_item.clone();
                drag_source.connect_prepare(move |_, _x, _y| {
                    let item = store_for_drag.item(list_item_for_drag.position())?;
                    let src = item.downcast_ref::<SourceObject>()?;
                    if !src.is_playlist() {
                        return None;
                    }
                    let value = glib::Value::from(src.playlist_id());
                    Some(gtk::gdk::ContentProvider::for_value(&value))
                });
            }
            row_box.add_controller(drag_source);

            let drop_target = gtk::DropTarget::new(glib::Type::STRING, gtk::gdk::DragAction::MOVE);
            {
                let store_for_enter = store_for_setup.clone();
                let list_item_for_enter = list_item.clone();
                drop_target.connect_enter(move |_, _x, _y| {
                    let pos = list_item_for_enter.position();
                    let Some(item) = store_for_enter.item(pos) else {
                        return gtk::gdk::DragAction::empty();
                    };
                    let Some(src) = item.downcast_ref::<SourceObject>() else {
                        return gtk::gdk::DragAction::empty();
                    };
                    if src.is_playlist() {
                        gtk::gdk::DragAction::MOVE
                    } else {
                        gtk::gdk::DragAction::empty()
                    }
                });
                let store_for_drop = store_for_setup.clone();
                let tx_for_drop = tx_for_setup.clone();
                let list_item_for_drop = list_item.clone();
                let row_box_for_drop = row_box.clone();
                drop_target.connect_drop(move |_, value, _x, y| {
                    let Ok(dragged_id) = value.get_owned::<String>() else {
                        return false;
                    };
                    let pos = list_item_for_drop.position();
                    let Some(item) = store_for_drop.item(pos) else {
                        return false;
                    };
                    let Some(src) = item.downcast_ref::<SourceObject>() else {
                        return false;
                    };
                    if !src.is_playlist() {
                        return false;
                    }
                    let current = playlist_ids_in_store_order(&store_for_drop);
                    let before = y < (row_box_for_drop.height() as f64) / 2.0;
                    let Some(ordered) =
                        reorder_playlist_ids(&current, &dragged_id, &src.playlist_id(), before)
                    else {
                        return false;
                    };
                    let _ = tx_for_drop.try_send(PlaylistAction::Reorder(ordered));
                    true
                });
            }
            row_box.add_controller(drop_target);

            // Per-row drop target. A `ListView`-level `DropTarget` would
            // resolve the destination from `selection.selected_item()`,
            // which is empty for the non-selectable header rows and
            // always equals the keyboard-focused row — the source being
            // viewed in the tracklist — regardless of the row the pointer
            // is actually over. Resolving via `list_item.position()` (the
            // row this widget is currently bound to) sidesteps both
            // problems: a drop on a server row refuses (not an editable
            // regular playlist) instead of falling back to whatever
            // playlist the user last selected. The reorder target above
            // and this track-drop target coexist because they accept
            // different payload types (string playlist id vs
            // `PlaylistDragPayload`) under different drag actions.
            if let Some(drop) = playlist_row_drop_for_setup.borrow().as_ref() {
                super::context_menu::attach_playlist_drop_target(&row_box, list_item, drop);
            }
        });
    }

    {
        factory.connect_bind(move |_, list_item| {
            let list_item = list_item
                .downcast_ref::<gtk::ListItem>()
                .expect("ListItem expected");
            let obj = list_item
                .item()
                .and_downcast::<SourceObject>()
                .expect("SourceObject expected");
            let row_box = list_item
                .child()
                .and_downcast::<gtk::Box>()
                .expect("Box expected");

            let icon = row_box
                .first_child()
                .and_downcast::<gtk::Image>()
                .expect("Image expected");
            let spinner = icon
                .next_sibling()
                .and_downcast::<gtk::Spinner>()
                .expect("Spinner expected");
            let label = spinner
                .next_sibling()
                .and_downcast::<gtk::Label>()
                .expect("Label expected");
            let action_btn = label
                .next_sibling()
                .and_downcast::<gtk::Button>()
                .expect("Button expected");

            // Every property which varies by binding is initialized before
            // applying the new object. GtkListItem and its child widgets are
            // recycled, so hidden header/playlist/connection state must not
            // survive from the prior row.
            icon.set_icon_name(None::<&str>);
            icon.set_visible(false);
            icon.set_tooltip_text(None);
            icon.reset_property(gtk::AccessibleProperty::Label);
            spinner.set_visible(false);
            label.set_text("");
            label.reset_property(gtk::AccessibleProperty::Description);
            label.remove_css_class("heading");
            label.remove_css_class("dim-label");
            label.set_margin_top(0);
            label.set_ellipsize(gtk::pango::EllipsizeMode::End);
            list_item.set_activatable(false);
            list_item.set_selectable(false);
            row_box.set_tooltip_text(None);
            action_btn.set_action_target_value(Some(&sidebar_button_action_target(None)));
            configure_action_button(&action_btn, None);

            if obj.is_header() {
                icon.set_visible(false);
                spinner.set_visible(false);
                label.set_text(&obj.name());
                label.add_css_class("heading");
                label.add_css_class("dim-label");
                label.set_margin_top(8);
                label.set_ellipsize(gtk::pango::EllipsizeMode::None);
                list_item.set_activatable(false);
                list_item.set_selectable(false);
            } else {
                label.remove_css_class("heading");
                label.set_margin_top(0);
                label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                label.set_text(&obj.name());
                list_item.set_activatable(true);
                list_item.set_selectable(true);

                if obj.connecting() {
                    // Auth in progress — show spinner instead of icon.
                    icon.set_visible(false);
                    spinner.set_visible(true);
                    label.add_css_class("dim-label");
                } else if !obj.connected() && !obj.server_url().is_empty() {
                    // Discovered/manual but not yet authenticated.
                    icon.set_visible(true);
                    if obj.requires_password() {
                        // Password-protected — show lock icon.
                        icon.set_icon_name(Some("system-lock-screen-symbolic"));
                        label.add_css_class("dim-label");
                    } else {
                        // Open / passwordless — show normal server icon.
                        icon.set_icon_name(Some("network-server-symbolic"));
                        label.remove_css_class("dim-label");
                    }
                    spinner.set_visible(false);
                } else {
                    // Connected or local source — normal icon.
                    icon.set_visible(true);
                    icon.set_icon_name(Some(&obj.icon_name()));
                    spinner.set_visible(false);
                    label.remove_css_class("dim-label");
                }

                if let Some(status_key) = obj.linked_playlist_status_key() {
                    let status = rust_i18n::t!(status_key).into_owned();
                    // The whole row exposes hover help, while the visible
                    // playlist name carries the state as its accessible
                    // description. Both are cleared before every bind and
                    // again on unbind so recycled rows cannot leak state.
                    row_box.set_tooltip_text(Some(&status));
                    label.update_property(&[gtk::accessible::Property::Description(&status)]);
                }
            }

            let action = sidebar_button_action(&obj);
            configure_action_button(&action_btn, action.as_ref());
            action_btn
                .set_action_target_value(Some(&sidebar_button_action_target(action.as_ref())));
        });
    }

    // Reset presentation on unbind. The click handler itself is row-lifetime
    // state connected once during setup and needs no bind-time cleanup.
    factory.connect_unbind(|_, list_item| {
        let list_item = list_item
            .downcast_ref::<gtk::ListItem>()
            .expect("ListItem expected");
        if let Some(row_box) = list_item.child().and_downcast::<gtk::Box>() {
            if let Some(icon) = row_box.first_child().and_downcast::<gtk::Image>() {
                icon.set_icon_name(None::<&str>);
                icon.set_visible(false);
                icon.set_tooltip_text(None);
                icon.reset_property(gtk::AccessibleProperty::Label);
                if let Some(spinner) = icon.next_sibling().and_downcast::<gtk::Spinner>() {
                    spinner.set_visible(false);
                    if let Some(label) = spinner.next_sibling().and_downcast::<gtk::Label>() {
                        label.set_text("");
                        label.reset_property(gtk::AccessibleProperty::Description);
                        label.remove_css_class("heading");
                        label.remove_css_class("dim-label");
                        label.set_margin_top(0);
                        label.set_ellipsize(gtk::pango::EllipsizeMode::End);
                        // Resolve the setup-owned action button from the
                        // fixed icon -> spinner -> label -> button chain.
                        // A transient popover is also parented to the row and
                        // can therefore be its last child while open; using
                        // `last_child()` would leave the old target live when
                        // that row is unbound.
                        if let Some(btn) = label.next_sibling().and_downcast::<gtk::Button>() {
                            btn.set_action_target_value(Some(&sidebar_button_action_target(None)));
                            configure_action_button(&btn, None);
                        }
                    }
                }
            }
            row_box.set_tooltip_text(None);
        }
        list_item.set_activatable(false);
        list_item.set_selectable(false);
    });

    // Log selection changes
    let selection_clone = selection.clone();
    selection.connect_selection_changed(move |_, _, _| {
        if let Some(item) = selection_clone.selected_item() {
            if let Some(src) = item.downcast_ref::<SourceObject>() {
                if !src.is_header() {
                    debug!(
                        backend = %src.backend_type(),
                        "Sidebar: source selected"
                    );
                }
            }
        }
    });

    let list_view = gtk::ListView::builder()
        .model(&selection)
        .factory(&factory)
        .css_classes(["navigation-sidebar"])
        .build();

    let scrolled = gtk::ScrolledWindow::builder()
        .child(&list_view)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .width_request(180)
        .vexpand(true)
        .build();

    // ── Toolbar with + button above the list ────────────────────────
    let add_button = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .css_classes(["flat"])
        .tooltip_text(rust_i18n::t!("sidebar.add_server").as_ref())
        .build();

    let toolbar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .css_classes(["toolbar"])
        .build();
    toolbar.append(&add_button);

    // Wrap scrolled + toolbar in a vertical box.
    let sidebar_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .width_request(180)
        .build();
    sidebar_box.append(&scrolled);
    sidebar_box.append(&toolbar);

    (
        sidebar_box,
        store,
        selection,
        disconnect_rx,
        delete_rx,
        add_button,
        playlist_action_rx,
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use crate::ui::objects::HeaderKind;

    fn assert_empty<T>(receiver: &async_channel::Receiver<T>) {
        assert!(
            receiver.try_recv().is_err(),
            "one click must not enqueue an additional action"
        );
    }

    #[test]
    fn only_saved_servers_offer_to_forget_their_password() {
        let (tx, rx) = async_channel::unbounded();
        let source_id = crate::architecture::SourceId::random();
        let saved =
            SourceObject::manual("Home", "subsonic", "https://music.example.test", source_id);
        let (menu, actions) = saved_server_menu(&saved, &tx).expect("saved server menu");
        assert_eq!(menu.n_items(), 1);
        let label = menu
            .item_attribute_value(0, "label", Some(gtk::glib::VariantTy::STRING))
            .and_then(|value| value.str().map(str::to_owned));
        assert_eq!(
            label.as_deref(),
            Some(rust_i18n::t!("sidebar.forget_password").as_ref())
        );
        actions.activate_action("forget-password", None);
        assert_eq!(rx.try_recv().ok(), Some(source_id.to_string()));
        assert_empty(&rx);

        let discovered = SourceObject::discovered("Nearby", "daap", "http://nearby.local:3689");
        let header = SourceObject::header("Subsonic", HeaderKind::Subsonic);
        assert!(saved_server_menu(&discovered, &tx).is_none());
        assert!(saved_server_menu(&header, &tx).is_none());
    }

    #[test]
    fn recycled_setup_action_dispatches_once_for_only_the_current_binding() {
        let (disconnect_tx, disconnect_rx) = async_channel::unbounded();
        let (delete_tx, delete_rx) = async_channel::unbounded();
        let opened = Rc::new(Cell::new(0));
        let opened_for_action = opened.clone();
        // This is the exact setup-time GAction used by every production row.
        // The harness drives the same target values installed by bind/unbind,
        // without constructing display-bound GTK widgets on headless CI.
        let stations_opened = Rc::new(Cell::new(0));
        let stations_for_action = stations_opened.clone();
        let action = sidebar_row_action(
            &disconnect_tx,
            &delete_tx,
            move || {
                opened_for_action.set(opened_for_action.get() + 1);
            },
            move || stations_for_action.set(stations_for_action.get() + 1),
        );
        let activate = |source: Option<&SourceObject>| {
            let current = source.and_then(sidebar_button_action);
            let target = sidebar_button_action_target(current.as_ref());
            action.activate(Some(&target));
        };

        let manual_source_id = crate::architecture::SourceId::random();
        let manual_a = SourceObject::manual(
            "Manual A",
            "subsonic",
            "https://a.example",
            manual_source_id,
        );
        activate(Some(&manual_a));
        assert_eq!(delete_rx.try_recv().unwrap(), manual_source_id.to_string());
        assert_empty(&delete_rx);
        assert_empty(&disconnect_rx);

        // Forced remove/reinsert first runs unbind. Activating while unbound
        // cannot invoke the source installed by the previous binding.
        activate(None);
        assert_empty(&delete_rx);
        assert_empty(&disconnect_rx);

        // Reinsert the same object in its transient connecting state. The
        // stale delete action must still be absent.
        manual_a.set_connecting(true);
        activate(Some(&manual_a));
        assert_empty(&delete_rx);
        assert_empty(&disconnect_rx);

        // A second forced reinsert of the same actionable source must still
        // produce one delete, not one per historical bind.
        activate(None);
        manual_a.set_connecting(false);
        activate(Some(&manual_a));
        assert_eq!(delete_rx.try_recv().unwrap(), manual_source_id.to_string());
        assert_empty(&delete_rx);
        assert_empty(&disconnect_rx);

        // Recycle the item for a different connected DAAP source. Only that
        // source's eject event is emitted; Manual A is never deleted again.
        let daap_b = SourceObject::discovered("DAAP B", "daap", "http://b.example:3689");
        let daap_source_id = daap_b.source_id().expect("derived DAAP source ID");
        daap_b.set_connected(true);
        activate(Some(&daap_b));
        assert_eq!(
            disconnect_rx.try_recv().unwrap(),
            daap_source_id.to_string()
        );
        assert_empty(&disconnect_rx);
        assert_empty(&delete_rx);

        // Recycle once more for the Playlists header. The click opens its
        // menu and emits no server action.
        activate(Some(&SourceObject::header(
            "Localized playlist heading",
            HeaderKind::Playlists,
        )));
        assert_eq!(opened.get(), 1);
        assert_empty(&disconnect_rx);
        assert_empty(&delete_rx);

        // Recycle once more for My Stations: its + opens Add Station only.
        assert_eq!(stations_opened.get(), 0);
        let my_stations = SourceObject::source(
            "My Stations",
            crate::ui::radio::MY_STATIONS_SOURCE_KEY,
            "starred-symbolic",
        );
        activate(Some(&my_stations));
        assert_eq!(stations_opened.get(), 1);
        assert_eq!(opened.get(), 1);
        assert_empty(&disconnect_rx);
        assert_empty(&delete_rx);
        activate(None);
        assert_eq!(stations_opened.get(), 1);
    }

    #[test]
    fn playlist_creation_actions_emit_exactly_once() {
        let (tx, rx) = async_channel::unbounded();
        let group = playlist_creation_action_group(&tx);

        group.activate_action("create-regular", None);
        assert_eq!(rx.try_recv().unwrap(), PlaylistAction::CreateRegular);
        assert_empty(&rx);

        group.activate_action("create-smart", None);
        assert_eq!(rx.try_recv().unwrap(), PlaylistAction::CreateSmart);
        assert_empty(&rx);

        group.activate_action("import", None);
        assert_eq!(rx.try_recv().unwrap(), PlaylistAction::ImportPlaylist);
        assert_empty(&rx);

        group.activate_action("browse-server-playlists", None);
        assert_eq!(
            rx.try_recv().unwrap(),
            PlaylistAction::BrowseServerPlaylists
        );
        assert_empty(&rx);
    }

    #[test]
    fn playlist_creation_menu_exposes_server_playlist_browser_action() {
        let menu = playlist_creation_menu();
        assert_eq!(menu.n_items(), 4);

        let action = menu
            .item_attribute_value(3, "action", Some(glib::VariantTy::STRING))
            .expect("server playlist browser menu item action");
        assert_eq!(action.str(), Some("pl-add.browse-server-playlists"));

        let label = menu
            .item_attribute_value(3, "label", Some(glib::VariantTy::STRING))
            .expect("server playlist browser menu item label");
        assert_eq!(
            label.str(),
            Some(rust_i18n::t!("server_playlists.browse_menu").as_ref())
        );
    }

    #[test]
    fn reorder_playlist_ids_places_dragged_next_to_target() {
        let current = ["a", "b", "c", "d"].map(str::to_string).to_vec();

        // Move "a" before "c" (downward).
        assert_eq!(
            reorder_playlist_ids(&current, "a", "c", true).unwrap(),
            ["b", "a", "c", "d"]
        );
        // Move "a" after "c" (downward).
        assert_eq!(
            reorder_playlist_ids(&current, "a", "c", false).unwrap(),
            ["b", "c", "a", "d"]
        );
        // Move "d" before "b" (upward).
        assert_eq!(
            reorder_playlist_ids(&current, "d", "b", true).unwrap(),
            ["a", "d", "b", "c"]
        );
        // Move "d" after "b" (upward).
        assert_eq!(
            reorder_playlist_ids(&current, "d", "b", false).unwrap(),
            ["a", "b", "d", "c"]
        );
        // Dragging a row onto itself is a no-op.
        assert!(reorder_playlist_ids(&current, "b", "b", true).is_none());
        assert!(reorder_playlist_ids(&current, "b", "b", false).is_none());
        // Unknown ids are rejected.
        assert!(reorder_playlist_ids(&current, "nope", "b", true).is_none());
        assert!(reorder_playlist_ids(&current, "b", "nope", true).is_none());
    }

    #[test]
    fn reorder_playlist_ids_keeps_permutation_intact() {
        let current = ["a", "b", "c", "d", "e"].map(str::to_string).to_vec();
        let reordered = reorder_playlist_ids(&current, "e", "a", true).unwrap();
        assert_eq!(reordered, ["e", "a", "b", "c", "d"]);

        let mut sorted: Vec<String> = reordered.clone();
        sorted.sort();
        let mut original: Vec<String> = current.clone();
        original.sort();
        assert_eq!(sorted, original, "reorder must be a pure permutation");

        let reordered = reorder_playlist_ids(&current, "a", "e", false).unwrap();
        assert_eq!(reordered, ["b", "c", "d", "e", "a"]);
    }

    #[test]
    fn playlist_ids_in_store_order_skips_non_playlist_rows() {
        use crate::local::playlist_sidebar::PlaylistSidebarEntry;
        use crate::ui::objects::HeaderKind;

        let store = gtk::gio::ListStore::new::<SourceObject>();
        store.append(&SourceObject::header("Local", HeaderKind::Local));
        store.append(&SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "p1",
            "First",
            PlaylistSidebarKind::EditableRegular,
        )));
        store.append(&SourceObject::playlist_entry(&PlaylistSidebarEntry::new(
            "p2",
            "Second",
            PlaylistSidebarKind::EditableSmart,
        )));
        store.append(&SourceObject::discovered(
            "DAAP",
            "daap",
            "http://b.example:3689",
        ));

        assert_eq!(
            playlist_ids_in_store_order(&store),
            ["p1", "p2"].map(str::to_string).to_vec()
        );
    }
}
