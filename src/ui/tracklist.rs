//! Tracklist — iTunes-style dense metadata grid using `GtkColumnView`.
//!
//! 14 resizable, sortable columns backed by `gio::ListStore<TrackObject>`
//! wrapped in a `gtk::SortListModel` for click-to-sort column headers.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

use gtk::gio;
use gtk::prelude::*;

use crate::architecture::models::{Rating, RatingCapability, TrackRating};
use crate::architecture::{SourceId, TrackId};
use crate::local::engine::LibraryCommand;

use super::library_commands::{CommandAdmissionOutcome, LibraryCommandAdmission};
use super::objects::{PlaylistOccurrenceState, TrackObject};

#[derive(Debug, Clone, PartialEq, Eq)]
struct RatingCellPresentation {
    text: String,
    accessible_label: String,
    editable: bool,
    input_value: u8,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ServerPlaylistScope {
    #[default]
    Hidden,
    Linked,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ServerPlaylistActivity {
    #[default]
    Idle,
    Running,
    Failed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ServerPlaylistAvailability {
    #[default]
    Available,
    Unavailable,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ServerPlaylistStatusState {
    pub(super) scope: ServerPlaylistScope,
    pub(super) activity: ServerPlaylistActivity,
    pub(super) conflict: bool,
    pub(super) missing: bool,
    pub(super) availability: ServerPlaylistAvailability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerPlaylistStatusKind {
    Hidden,
    Running,
    ConflictMissing,
    Missing,
    Conflict,
    Failed,
    Unavailable,
    Clean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerPlaylistAction {
    SyncNow,
    Retry,
    ReplaceLocalWithServer,
    Unlink,
    RemoveLocalCopy,
}

impl ServerPlaylistAction {
    const fn translation_key(self) -> &'static str {
        match self {
            Self::SyncNow => "server_playlists.action_sync_now",
            Self::Retry => "server_playlists.action_retry",
            Self::ReplaceLocalWithServer => "server_playlists.action_replace_local_with_server",
            Self::Unlink => "server_playlists.action_unlink",
            Self::RemoveLocalCopy => "server_playlists.action_remove_local_copy",
        }
    }

    const fn action_name(self) -> &'static str {
        match self {
            Self::SyncNow => "win.server-playlist-sync-now",
            Self::Retry => "win.server-playlist-retry",
            Self::ReplaceLocalWithServer => "win.server-playlist-replace-local",
            Self::Unlink => "win.server-playlist-unlink",
            Self::RemoveLocalCopy => "win.server-playlist-remove-local-copy",
        }
    }
}

const SERVER_PLAYLIST_RECOVERY_ACTIONS: &[ServerPlaylistAction] = &[
    ServerPlaylistAction::Unlink,
    ServerPlaylistAction::RemoveLocalCopy,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ServerPlaylistStatusPlan {
    kind: ServerPlaylistStatusKind,
    icon_name: Option<&'static str>,
    status_key: Option<&'static str>,
    primary_action: Option<ServerPlaylistAction>,
    primary_sensitive: bool,
    overflow_actions: &'static [ServerPlaylistAction],
    show_spinner: bool,
}

impl ServerPlaylistStatusPlan {
    fn for_state(state: ServerPlaylistStatusState) -> Self {
        let network_actions_sensitive = state.availability == ServerPlaylistAvailability::Available;
        let kind = if state.scope == ServerPlaylistScope::Hidden {
            ServerPlaylistStatusKind::Hidden
        } else if state.activity == ServerPlaylistActivity::Running {
            ServerPlaylistStatusKind::Running
        } else if state.conflict && state.missing {
            ServerPlaylistStatusKind::ConflictMissing
        } else if state.missing {
            ServerPlaylistStatusKind::Missing
        } else if state.conflict {
            ServerPlaylistStatusKind::Conflict
        } else if state.activity == ServerPlaylistActivity::Failed {
            ServerPlaylistStatusKind::Failed
        } else if state.availability == ServerPlaylistAvailability::Unavailable {
            ServerPlaylistStatusKind::Unavailable
        } else {
            ServerPlaylistStatusKind::Clean
        };

        match kind {
            ServerPlaylistStatusKind::Hidden => Self {
                kind,
                icon_name: None,
                status_key: None,
                primary_action: None,
                primary_sensitive: true,
                overflow_actions: &[],
                show_spinner: false,
            },
            ServerPlaylistStatusKind::Running => Self {
                kind,
                icon_name: None,
                status_key: Some("server_playlists.status_syncing"),
                primary_action: None,
                primary_sensitive: true,
                overflow_actions: &[],
                show_spinner: true,
            },
            ServerPlaylistStatusKind::ConflictMissing => Self {
                kind,
                icon_name: Some("dialog-warning-symbolic"),
                status_key: Some("server_playlists.status_conflict_missing"),
                primary_action: Some(ServerPlaylistAction::Retry),
                primary_sensitive: network_actions_sensitive,
                overflow_actions: SERVER_PLAYLIST_RECOVERY_ACTIONS,
                show_spinner: false,
            },
            ServerPlaylistStatusKind::Missing => Self {
                kind,
                icon_name: Some("dialog-warning-symbolic"),
                status_key: Some("server_playlists.status_missing"),
                primary_action: Some(ServerPlaylistAction::Retry),
                primary_sensitive: network_actions_sensitive,
                overflow_actions: SERVER_PLAYLIST_RECOVERY_ACTIONS,
                show_spinner: false,
            },
            ServerPlaylistStatusKind::Conflict => Self {
                kind,
                icon_name: Some("dialog-warning-symbolic"),
                status_key: Some("server_playlists.status_conflict"),
                primary_action: Some(ServerPlaylistAction::ReplaceLocalWithServer),
                primary_sensitive: network_actions_sensitive,
                overflow_actions: SERVER_PLAYLIST_RECOVERY_ACTIONS,
                show_spinner: false,
            },
            ServerPlaylistStatusKind::Failed => Self {
                kind,
                icon_name: Some("dialog-error-symbolic"),
                status_key: Some("server_playlists.status_failed"),
                primary_action: Some(ServerPlaylistAction::Retry),
                primary_sensitive: network_actions_sensitive,
                overflow_actions: SERVER_PLAYLIST_RECOVERY_ACTIONS,
                show_spinner: false,
            },
            ServerPlaylistStatusKind::Unavailable => Self {
                kind,
                icon_name: Some("network-offline-symbolic"),
                status_key: Some("server_playlists.status_offline"),
                primary_action: Some(ServerPlaylistAction::Retry),
                primary_sensitive: false,
                overflow_actions: SERVER_PLAYLIST_RECOVERY_ACTIONS,
                show_spinner: false,
            },
            ServerPlaylistStatusKind::Clean => Self {
                kind,
                icon_name: Some("emblem-readonly-symbolic"),
                status_key: Some("server_playlists.status_linked_read_only"),
                primary_action: Some(ServerPlaylistAction::SyncNow),
                primary_sensitive: network_actions_sensitive,
                overflow_actions: SERVER_PLAYLIST_RECOVERY_ACTIONS,
                show_spinner: false,
            },
        }
    }
}

/// Persistent footer shell for server-backed playlist state.
///
/// It is created hidden; the window-scoped recovery controller renders only
/// the currently selected linked playlist and owns its targetless actions.
#[derive(Clone)]
pub(super) struct ServerPlaylistStatusShell {
    container: gtk::Box,
    icon: gtk::Image,
    spinner: gtk::Spinner,
    status_label: gtk::Label,
    primary_button: gtk::Button,
    overflow_button: gtk::MenuButton,
    focus_fallback: gtk::ColumnView,
}

impl ServerPlaylistStatusShell {
    fn new(focus_fallback: &gtk::ColumnView) -> Self {
        let icon = gtk::Image::builder().visible(false).build();
        icon.set_accessible_role(gtk::AccessibleRole::Presentation);
        let spinner = gtk::Spinner::builder().visible(false).build();
        spinner.set_accessible_role(gtk::AccessibleRole::Presentation);
        let status_label = gtk::Label::builder()
            .halign(gtk::Align::Start)
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .max_width_chars(48)
            .css_classes(["dim-label", "caption"])
            .build();
        status_label.set_accessible_role(gtk::AccessibleRole::Status);
        let primary_button = gtk::Button::builder()
            .visible(false)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let overflow_button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .visible(false)
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let container = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .hexpand(true)
            .halign(gtk::Align::Fill)
            .visible(false)
            .build();
        container.set_accessible_role(gtk::AccessibleRole::Group);
        container.append(&icon);
        container.append(&spinner);
        container.append(&status_label);
        container.append(&primary_button);
        container.append(&overflow_button);

        Self {
            container,
            icon,
            spinner,
            status_label,
            primary_button,
            overflow_button,
            focus_fallback: focus_fallback.clone(),
        }
    }

    fn widget(&self) -> &gtk::Box {
        &self.container
    }

    fn reset(&self) {
        self.container.set_visible(false);
        self.container
            .reset_property(gtk::AccessibleProperty::Label);
        self.container.reset_state(gtk::AccessibleState::Busy);
        self.icon.set_visible(false);
        self.icon.set_icon_name(None);
        self.spinner.stop();
        self.spinner.set_visible(false);
        self.status_label.set_text("");
        self.status_label.set_tooltip_text(None);
        self.status_label
            .reset_property(gtk::AccessibleProperty::Label);
        self.primary_button.set_visible(false);
        self.primary_button.set_label("");
        self.primary_button.set_action_name(None);
        self.primary_button.set_sensitive(true);
        self.primary_button.set_tooltip_text(None);
        self.primary_button
            .reset_property(gtk::AccessibleProperty::Label);
        self.overflow_button.popdown();
        self.overflow_button.set_visible(false);
        self.overflow_button.set_menu_model(None::<&gio::MenuModel>);
        self.overflow_button.set_tooltip_text(None);
        self.overflow_button
            .reset_property(gtk::AccessibleProperty::Label);
        self.overflow_button
            .reset_property(gtk::AccessibleProperty::HasPopup);
    }

    pub(super) fn render(&self, state: ServerPlaylistStatusState, locale: &str) {
        let primary_had_focus = self.primary_button.has_focus();
        let overflow_had_focus = self.overflow_button.has_focus();
        let container_had_focus = self.container.has_focus();
        self.reset();
        let plan = ServerPlaylistStatusPlan::for_state(state);
        let Some(status_key) = plan.status_key else {
            if primary_had_focus || overflow_had_focus || container_had_focus {
                self.focus_fallback.grab_focus();
            }
            return;
        };

        let controls_label = rust_i18n::t!(
            "server_playlists.controls_accessible_label",
            locale = locale
        )
        .into_owned();
        let status = rust_i18n::t!(status_key, locale = locale).into_owned();
        self.container
            .update_property(&[gtk::accessible::Property::Label(&controls_label)]);
        self.status_label.set_text(&status);
        self.status_label.set_tooltip_text(Some(&status));
        self.status_label
            .update_property(&[gtk::accessible::Property::Label(&status)]);

        if plan.show_spinner {
            self.container
                .update_state(&[gtk::accessible::State::Busy(true)]);
            self.spinner.set_visible(true);
            self.spinner.start();
        } else if let Some(icon_name) = plan.icon_name {
            self.icon.set_icon_name(Some(icon_name));
            self.icon.set_visible(true);
        }

        if let Some(action) = plan.primary_action {
            let label = rust_i18n::t!(action.translation_key(), locale = locale).into_owned();
            self.primary_button.set_label(&label);
            self.primary_button
                .set_action_name(Some(action.action_name()));
            self.primary_button.set_sensitive(plan.primary_sensitive);
            self.primary_button.set_tooltip_text(Some(&label));
            self.primary_button
                .update_property(&[gtk::accessible::Property::Label(&label)]);
            self.primary_button.set_visible(true);
        }

        if !plan.overflow_actions.is_empty() {
            let menu = gio::Menu::new();
            for action in plan.overflow_actions {
                let label = rust_i18n::t!(action.translation_key(), locale = locale).into_owned();
                menu.append(Some(&label), Some(action.action_name()));
            }
            let more_label =
                rust_i18n::t!("server_playlists.action_more", locale = locale).into_owned();
            self.overflow_button.set_menu_model(Some(&menu));
            self.overflow_button.set_tooltip_text(Some(&more_label));
            self.overflow_button.update_property(&[
                gtk::accessible::Property::Label(&more_label),
                gtk::accessible::Property::HasPopup(true),
            ]);
            self.overflow_button.set_visible(true);
        }

        self.container.set_visible(true);
        if plan.show_spinner && (primary_had_focus || overflow_had_focus) {
            // Activating a recovery control immediately replaces it with the
            // running state. Preserve keyboard/assistive-technology focus on
            // the still-visible status group instead of dropping it when the
            // focused button disappears.
            self.container.set_focusable(true);
            self.container.grab_focus();
        } else if container_had_focus {
            // When the operation settles, return focus to the newly exposed
            // primary action when it is usable; otherwise keep it on the
            // visible status group.
            if self.primary_button.is_visible() && self.primary_button.is_sensitive() {
                self.primary_button.grab_focus();
                self.container.set_focusable(false);
            } else {
                self.container.set_focusable(true);
                self.container.grab_focus();
            }
        } else {
            self.container.set_focusable(false);
        }
    }
}

/// Build the tracklist view.
///
/// Returns `(outer_box, track_store, status_label, column_view, sort_model,
/// server_playlist_status_shell, column_widths)`.
/// The caller uses `track_store` for mutation (add/remove) and `sort_model`
/// for position lookups (playback, next/prev) since positions in the
/// ColumnView correspond to the sorted order, not the raw store order.
pub(super) fn build_tracklist(
    initial_tracks: &[TrackObject],
    library_commands: LibraryCommandAdmission,
) -> (
    gtk::Box,
    gio::ListStore,
    gtk::Label,
    gtk::ColumnView,
    gtk::SortListModel,
    ServerPlaylistStatusShell,
    ColumnWidths,
) {
    let store = gio::ListStore::new::<TrackObject>();
    for t in initial_tracks {
        store.append(t);
    }

    // Wrap store in a sort model so column header clicks sort the view.
    let sort_model = gtk::SortListModel::new(Some(store.clone()), None::<gtk::Sorter>);
    let selection = gtk::MultiSelection::new(Some(sort_model.clone()));

    let column_view = gtk::ColumnView::builder()
        .model(&selection)
        .reorderable(true)
        .show_column_separators(true)
        .show_row_separators(false)
        .css_classes(["data-table"])
        .hexpand(true)
        .vexpand(true)
        .build();

    // The playing row's marker leads every row, and its state is described
    // to assistive technology on the row itself (#434).
    super::playing_row::add_marker_column(&column_view);
    super::playing_row::describe_playing_row(&column_view);

    // ── Define columns (stable ID, display getter + sort key) ───────
    // Each ID is one of `preferences::ALL_COLUMNS`; the title is derived
    // from it for the current locale.
    add_sorted_column(
        &column_view,
        "#",
        50,
        true,
        |t: &TrackObject| t.track_number().to_string(),
        |a, b| a.track_number().cmp(&b.track_number()),
    );
    add_sorted_column(
        &column_view,
        "Title",
        250,
        false,
        |t: &TrackObject| t.title(),
        |a, b| a.title().to_lowercase().cmp(&b.title().to_lowercase()),
    );
    add_sorted_column(
        &column_view,
        "Time",
        60,
        true,
        |t: &TrackObject| t.duration_display(),
        |a, b| a.duration_secs().cmp(&b.duration_secs()),
    );
    add_sorted_column(
        &column_view,
        "Artist",
        180,
        false,
        |t: &TrackObject| t.artist(),
        |a, b| a.artist().to_lowercase().cmp(&b.artist().to_lowercase()),
    );
    add_sorted_column(
        &column_view,
        "Album",
        200,
        false,
        |t: &TrackObject| t.album(),
        |a, b| a.album().to_lowercase().cmp(&b.album().to_lowercase()),
    );
    add_sorted_column(
        &column_view,
        "Genre",
        100,
        false,
        |t: &TrackObject| t.genre(),
        |a, b| a.genre().to_lowercase().cmp(&b.genre().to_lowercase()),
    );
    add_sorted_column(
        &column_view,
        "Composer",
        140,
        false,
        |t: &TrackObject| t.composer(),
        |a, b| {
            a.composer()
                .to_lowercase()
                .cmp(&b.composer().to_lowercase())
        },
    );
    add_sorted_column(
        &column_view,
        "Year",
        60,
        true,
        |t: &TrackObject| t.year_display(),
        |a, b| a.year().cmp(&b.year()),
    );
    add_sorted_column(
        &column_view,
        "Date Modified",
        110,
        false,
        |t: &TrackObject| t.date_modified(),
        |a, b| a.date_modified().cmp(&b.date_modified()),
    );
    add_sorted_column(
        &column_view,
        "Bitrate",
        80,
        true,
        |t: &TrackObject| t.bitrate_display(),
        |a, b| a.bitrate_kbps().cmp(&b.bitrate_kbps()),
    );
    add_sorted_column(
        &column_view,
        "Sample Rate",
        80,
        true,
        |t: &TrackObject| t.sample_rate_display(),
        |a, b| a.sample_rate_hz().cmp(&b.sample_rate_hz()),
    );
    add_sorted_column(
        &column_view,
        "Plays",
        60,
        true,
        |t: &TrackObject| t.play_count_display(),
        |a, b| a.play_count().cmp(&b.play_count()),
    );
    add_rating_column(&column_view, library_commands);
    add_sorted_column(
        &column_view,
        "Format",
        60,
        false,
        |t: &TrackObject| t.format(),
        |a, b| a.format().cmp(&b.format()),
    );

    // ── Sentinel (spacer) column ─────────────────────────────────────
    // GTK4 auto-expands the rightmost column to fill remaining space,
    // making it impossible for users to resize by dragging its right
    // edge.  This invisible zero-width sentinel absorbs the expansion
    // so every real column keeps a draggable resize handle.  (#12)
    {
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, list_item| {
            let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");
            list_item.set_child(Some(&gtk::Label::new(None)));
        });
        let sentinel = gtk::ColumnViewColumn::builder()
            .title("")
            .factory(&factory)
            .resizable(false)
            .fixed_width(0)
            .build();
        column_view.append_column(&sentinel);
    }

    // Connect the ColumnView's composite sorter to the SortListModel
    // so that clicking headers actually re-orders the rows.
    sort_model.set_sorter(column_view.sorter().as_ref());

    // ── Three-state sort: asc → desc → none ─────────────────────────
    // GTK4 only cycles asc↔desc. We intercept to add a third "none"
    // state: if the user clicks a column that is already descending,
    // clear the sort entirely to restore the original insertion order.
    if let Some(sorter) = column_view.sorter() {
        let cv = column_view.clone();
        let sm = sort_model.clone();
        // Track (column_id, was_descending) from the previous state.
        let prev: Rc<RefCell<Option<(String, bool)>>> = Rc::new(RefCell::new(None));

        sorter.connect_changed(move |_, _| {
            let Some(cv_sorter) = cv.sorter() else { return };
            let Some(cv_sorter) = cv_sorter.downcast_ref::<gtk::ColumnViewSorter>() else {
                return;
            };
            let Some(col) = cv_sorter.primary_sort_column() else {
                // Already cleared.
                *prev.borrow_mut() = None;
                return;
            };
            let id = col.id().map(|id| id.to_string()).unwrap_or_default();
            let is_desc = cv_sorter.primary_sort_order() == gtk::SortType::Descending;

            let mut prev = prev.borrow_mut();
            if let Some((ref prev_id, prev_desc)) = *prev {
                if *prev_id == id && prev_desc && !is_desc {
                    // Column flipped from desc back to asc — that means
                    // the user clicked it a third time.  Clear sorting.
                    // Use idle_add_local_once to avoid re-entrant sorter mutation.
                    let cv2 = cv.clone();
                    let sm2 = sm.clone();
                    gtk::glib::idle_add_local_once(move || {
                        cv2.sort_by_column(
                            None::<&gtk::ColumnViewColumn>,
                            gtk::SortType::Ascending,
                        );
                        sm2.set_sorter(cv2.sorter().as_ref());
                    });
                }
            }
            *prev = Some((id, is_desc));
        });
    }

    // ── Scrolled container ───────────────────────────────────────────
    let scrolled = gtk::ScrolledWindow::builder()
        .child(&column_view)
        .hscrollbar_policy(gtk::PolicyType::Automatic)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .build();
    let column_widths = ColumnWidths::new(&column_view, &scrolled);

    // ── Status bar ───────────────────────────────────────────────────
    let server_playlist_status_shell = ServerPlaylistStatusShell::new(&column_view);
    let status_label = gtk::Label::builder()
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .hexpand(true)
        .css_classes(["dim-label", "caption", "numeric"])
        .build();
    update_status(&status_label, initial_tracks);

    let status_bar = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .valign(gtk::Align::Center)
        .css_classes(["statusbar-box"])
        .build();
    status_bar.append(server_playlist_status_shell.widget());
    status_bar.append(&status_label);

    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .build();
    outer.append(&scrolled);
    outer.append(&status_bar);

    (
        outer,
        store,
        status_label,
        column_view,
        sort_model,
        server_playlist_status_shell,
        column_widths,
    )
}

/// Recompute and set the status label text from the current tracks.
pub fn update_status(label: &gtk::Label, tracks: &[TrackObject]) {
    let total_secs: u64 = tracks.iter().map(|t| t.duration_secs()).sum();
    label.set_text(&status_text(tracks.len(), total_secs, &rust_i18n::locale()));
}

/// The status summary: the song count and the total duration, in hours
/// with one decimal from one hour up and in whole minutes below that.
fn status_text(count: usize, total_secs: u64, locale: &str) -> String {
    use super::l10n::{localize_decimal, plural_key};

    let count = count.to_string();
    let songs_key = plural_key("status.songs", locale, &count);
    let songs = rust_i18n::t!(songs_key.as_str(), locale = locale, count = count);
    let duration = if total_secs >= 3600 {
        let hours = format!("{:.1}", total_secs as f64 / 3600.0);
        let key = plural_key("status.hours", locale, &hours);
        let hours = localize_decimal(locale, &hours);
        rust_i18n::t!(key.as_str(), locale = locale, hours = hours)
    } else {
        let minutes = ((total_secs + 30) / 60).to_string();
        let key = plural_key("status.minutes", locale, &minutes);
        rust_i18n::t!(key.as_str(), locale = locale, minutes = minutes)
    };
    rust_i18n::t!(
        "status.summary",
        locale = locale,
        songs = songs,
        duration = duration
    )
    .into_owned()
}

// ---------------------------------------------------------------------------
// Column helper
// ---------------------------------------------------------------------------

/// Columns that take the view's spare width, in priority order. The first
/// visible one expands, so the rows always reach the view's right edge.
const EXPANDING_COLUMN_PRIORITY: [&str; 5] = ["Title", "Album", "Artist", "Composer", "Genre"];

/// The track list's column widths: the ones the user drags, which are
/// saved, the ones saved earlier, and which column takes the spare width.
///
/// GTK's resize gesture sets a dragged column's `fixed-width` without any
/// other signal, so every change this type doesn't make itself (see
/// [`quietly`](Self::quietly)) is taken as the user's.
///
/// The expanding column (see [`update_expanding_column`]) gives or takes
/// whatever a drag changes, so dragging a column after it would leave the
/// dragged edge where it was and move the columns before it instead. A drag
/// there, or of the expanding column itself, freezes the expanding column
/// at the width it has and lets the last visible column take the spare
/// width: only the dragged edge and the columns after it move, and the
/// rows still reach the right edge. The usual expansion comes back when the
/// view's width changes, or a column is shown, hidden, or moved.
#[derive(Clone)]
pub struct ColumnWidths(Rc<WidthsState>);

struct WidthsState {
    view: gtk::glib::WeakRef<gtk::ColumnView>,
    /// Each column's width as built, by ID.
    defaults: Vec<(String, i32)>,
    /// Each column's width as last set, by ID, to tell how wide a column
    /// was before a drag changed it.
    seen: RefCell<HashMap<String, i32>>,
    frozen: RefCell<Option<Frozen>>,
    /// Set while this type sets widths itself.
    writing: Cell<bool>,
    /// Set while the narrowest window shows two-line rows, whose widths are
    /// that layout's own and aren't saved.
    compact: Cell<bool>,
    /// Whether the radio views' widths are the ones shown.
    radio: Cell<bool>,
    store: std::cell::OnceCell<WidthStore>,
    /// The view's width as last laid out.
    page_width: Cell<f64>,
}

/// The expanding column while a drag has frozen it.
struct Frozen {
    column: gtk::glib::WeakRef<gtk::ColumnViewColumn>,
    /// The width to give it back: its own, or the one the user dragged.
    width: i32,
}

/// Where dragged widths are saved, and which views' widths are shown.
struct WidthStore {
    config: Rc<RefCell<super::preferences::AppConfig>>,
    saves: super::preferences::ConfigSaveQueue,
    /// Whether a radio view is showing, or `None` when that can't be told
    /// right now.
    radio_active: Rc<dyn Fn() -> Option<bool>>,
}

impl ColumnWidths {
    /// Follow `column_view`'s columns, which carry their built widths, and
    /// the width of the view in `scrolled`.
    fn new(column_view: &gtk::ColumnView, scrolled: &gtk::ScrolledWindow) -> Self {
        let defaults: Vec<(String, i32)> = identified_columns(column_view)
            .into_iter()
            .map(|(id, column)| (id, column.fixed_width()))
            .collect();
        let this = Self(Rc::new(WidthsState {
            view: column_view.downgrade(),
            seen: RefCell::new(defaults.iter().cloned().collect()),
            defaults,
            frozen: RefCell::default(),
            writing: Cell::new(false),
            compact: Cell::new(false),
            radio: Cell::new(false),
            store: std::cell::OnceCell::new(),
            page_width: Cell::new(0.0),
        }));
        for (_, column) in identified_columns(column_view) {
            let widths = this.clone();
            column.connect_fixed_width_notify(move |column| widths.width_changed(column));
            // Keep exactly one visible column expanding as columns are
            // shown and hidden (by Preferences, radio mode, or a restored
            // configuration).
            let widths = this.clone();
            column.connect_visible_notify(move |_| widths.expand_as_usual());
            // `radio::apply_radio_columns` retitles Artist and Album at
            // every switch between the radio views and the music ones.
            let widths = this.clone();
            column.connect_title_notify(move |_| widths.follow_views());
        }
        let widths = this.clone();
        column_view
            .columns()
            .connect_items_changed(move |_, _, _, _| widths.expand_as_usual());
        let weak = Rc::downgrade(&this.0);
        scrolled
            .hadjustment()
            .connect_page_size_notify(move |adjustment| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                let width = adjustment.page_size();
                if (state.page_width.replace(width) - width).abs() < 0.5
                    || state.frozen.borrow().is_none()
                {
                    return;
                }
                // This runs while the view is laid out; change it after.
                let weak = Rc::downgrade(&state);
                gtk::glib::idle_add_local_once(move || {
                    if let Some(state) = weak.upgrade() {
                        Self(state).expand_as_usual();
                    }
                });
            });
        update_expanding_column(column_view);
        this
    }

    /// Save the widths the user drags to `config`, through `saves`, and show
    /// the ones saved there now. `radio_active` tells whether a radio view is
    /// showing, whose widths are saved apart from the music ones.
    pub fn persist(
        &self,
        config: Rc<RefCell<super::preferences::AppConfig>>,
        saves: super::preferences::ConfigSaveQueue,
        radio_active: Rc<dyn Fn() -> Option<bool>>,
    ) {
        self.0.radio.set(radio_active().unwrap_or(false));
        let store = WidthStore {
            config,
            saves,
            radio_active,
        };
        if self.0.store.set(store).is_err() {
            tracing::warn!("Column widths are already saved");
            return;
        }
        self.show_saved();
    }

    /// Give every column the width saved for the views showing, or its
    /// built width. The narrowest window's rows keep theirs until it widens.
    pub fn show_saved(&self) {
        if self.0.compact.get() {
            return;
        }
        let Some(view) = self.0.view.upgrade() else {
            return;
        };
        self.expand_as_usual();
        let widths: Vec<(String, i32)> = {
            let config = match self.0.store.get().map(|store| store.config.try_borrow()) {
                Some(Ok(config)) => Some(config),
                Some(Err(_)) => {
                    tracing::warn!("Configuration busy; column widths were not put back");
                    return;
                }
                None => None,
            };
            let saved = |id: &str| {
                let config = config.as_ref()?;
                let music = config.column_widths.get(id);
                if self.0.radio.get() {
                    config.radio_column_widths.get(id).or(music).copied()
                } else {
                    music.copied()
                }
            };
            self.0
                .defaults
                .iter()
                .map(|(id, built)| {
                    let width = saved(id).map_or(*built, super::preferences::bounded_column_width);
                    (id.clone(), width)
                })
                .collect()
        };
        self.quietly(|| {
            for (id, column) in identified_columns(&view) {
                if let Some((_, width)) = widths.iter().find(|(wanted, _)| *wanted == id) {
                    column.set_fixed_width(*width);
                }
            }
        });
    }

    /// Run `set`, whose width changes are the app's, not the user's: they
    /// aren't saved and don't freeze the expanding column.
    pub fn quietly<R>(&self, set: impl FnOnce() -> R) -> R {
        let was = self.0.writing.replace(true);
        let result = set();
        self.0.writing.set(was);
        result
    }

    /// While the narrowest window shows two-line rows, nothing dragged is
    /// saved, and the saved widths come back when it widens.
    pub fn set_compact(&self, compact: bool) {
        if self.0.compact.replace(compact) == compact {
            return;
        }
        if compact {
            self.expand_as_usual();
        } else {
            self.show_saved();
        }
    }

    /// Give a frozen expanding column back its width, and let the usual
    /// column expand.
    fn expand_as_usual(&self) {
        let frozen = self.0.frozen.borrow_mut().take();
        if let Some((column, width)) =
            frozen.and_then(|frozen| Some((frozen.column.upgrade()?, frozen.width)))
        {
            self.quietly(|| column.set_fixed_width(width));
        }
        if let Some(view) = self.0.view.upgrade() {
            update_expanding_column(&view);
        }
    }

    fn width_changed(&self, column: &gtk::ColumnViewColumn) {
        let Some(id) = column.id() else {
            return;
        };
        let width = column.fixed_width();
        let before = self.0.seen.borrow_mut().insert(id.to_string(), width);
        if self.0.writing.get() || self.0.compact.get() {
            return;
        }
        self.follow_drag(column, before.unwrap_or(width));
        self.save(&id, width);
    }

    /// Freeze the expanding column for a drag of `dragged`, whose width was
    /// `before`, if the drag would otherwise move the columns before it.
    fn follow_drag(&self, dragged: &gtk::ColumnViewColumn, before: i32) {
        if let Some(frozen) = self.0.frozen.borrow_mut().as_mut() {
            if frozen.column.upgrade().as_ref() == Some(dragged) {
                frozen.width = dragged.fixed_width();
            }
            return;
        }
        let Some(view) = self.0.view.upgrade() else {
            return;
        };
        let width = view.width();
        let shown: Vec<gtk::ColumnViewColumn> = identified_columns(&view)
            .into_iter()
            .map(|(_, column)| column)
            .filter(gtk::ColumnViewColumn::is_visible)
            .collect();
        let (Some(expanding), Some(at), Some(last)) = (
            shown.iter().position(gtk::ColumnViewColumn::expands),
            shown.iter().position(|column| column == dragged),
            shown.last(),
        ) else {
            return;
        };
        // An expanding column after the dragged one already takes the
        // difference, and the last column's right edge is the view's.
        if width <= 0 || at < expanding || last == dragged {
            return;
        }
        let set_width = |column: &gtk::ColumnViewColumn| {
            if column == dragged {
                before
            } else {
                column.fixed_width()
            }
        };
        // Columns without a set width are measured; leave those alone.
        if shown.iter().any(|column| set_width(column) < 0) {
            return;
        }
        let expanding = &shown[expanding];
        let own = set_width(expanding);
        // Columns without an ID (the playing-row marker first, the zero-width
        // sentinel last) take their fixed width out of the view's too.
        let unidentified: i32 = view
            .columns()
            .iter::<gtk::ColumnViewColumn>()
            .filter_map(Result::ok)
            .filter(|column| column.id().is_none() && column.is_visible())
            .map(|column| column.fixed_width().max(0))
            .sum();
        let spare = width - unidentified - shown.iter().map(set_width).sum::<i32>();
        let laid_out = own + spare.max(0);
        self.quietly(|| {
            if expanding != dragged {
                expanding.set_fixed_width(laid_out);
            }
            expanding.set_expand(false);
            last.set_expand(true);
        });
        *self.0.frozen.borrow_mut() = Some(Frozen {
            column: expanding.downgrade(),
            width: if expanding == dragged {
                dragged.fixed_width()
            } else {
                own
            },
        });
    }

    fn save(&self, id: &str, width: i32) {
        let Some(store) = self.0.store.get() else {
            return;
        };
        let Ok(mut config) = store.config.try_borrow_mut() else {
            tracing::warn!(
                column = id,
                "Configuration busy; a column width was not saved"
            );
            return;
        };
        let widths = if self.0.radio.get() {
            &mut config.radio_column_widths
        } else {
            &mut config.column_widths
        };
        // A double-click on the column's edge sets -1, automatic sizing,
        // which is saved as it is rather than as the narrowest width.
        widths.insert(
            id.to_string(),
            super::preferences::bounded_column_width(width),
        );
        drop(config);
        store.saves.schedule();
    }

    /// Show the radio views' widths or the music ones, whichever views
    /// are showing now.
    fn follow_views(&self) {
        let Some(radio) = self.0.store.get().and_then(|store| (store.radio_active)()) else {
            return;
        };
        if self.0.radio.replace(radio) != radio {
            self.show_saved();
        }
    }
}

/// The columns with a stable ID, which every column but the sentinel has,
/// in view order.
fn identified_columns(column_view: &gtk::ColumnView) -> Vec<(String, gtk::ColumnViewColumn)> {
    column_view
        .columns()
        .iter::<gtk::ColumnViewColumn>()
        .filter_map(Result::ok)
        .filter_map(|column| Some((column.id()?.to_string(), column)))
        .collect()
}

/// Mark the first visible column of `EXPANDING_COLUMN_PRIORITY` (else the
/// first visible column) as the one that expands.
///
/// Expansion is allocation-only: GTK adds the spare width on top of each
/// column's `fixed-width` without writing it back, so a width the user
/// dragged survives a wide window untouched and still bounds the column
/// when the window narrows (the view then scrolls horizontally). The
/// sentinel column, having no ID, never expands and stays last, so the
/// expanding column keeps its resize handle.
fn update_expanding_column(column_view: &gtk::ColumnView) {
    let columns: Vec<gtk::ColumnViewColumn> = column_view
        .columns()
        .iter::<gtk::ColumnViewColumn>()
        .filter_map(Result::ok)
        .filter(|column| column.id().is_some())
        .collect();
    let visible = |id: &str| {
        columns
            .iter()
            .find(|column| column.is_visible() && column.id().is_some_and(|c| c == id))
    };
    let chosen = EXPANDING_COLUMN_PRIORITY
        .iter()
        .find_map(|id| visible(id))
        .or_else(|| columns.iter().find(|column| column.is_visible()));
    for column in &columns {
        let expand = Some(column) == chosen;
        if column.expands() != expand {
            column.set_expand(expand);
        }
    }
}

fn add_sorted_column<F, S>(
    column_view: &gtk::ColumnView,
    id: &str,
    fixed_width: i32,
    right_align: bool,
    getter: F,
    sort_fn: S,
) where
    F: Fn(&TrackObject) -> String + 'static,
    S: Fn(&TrackObject, &TrackObject) -> Ordering + 'static,
{
    let factory = gtk::SignalListItemFactory::new();

    let ra = right_align;
    factory.connect_setup(move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let label = gtk::Label::builder()
            .halign(if ra {
                gtk::Align::End
            } else {
                gtk::Align::Start
            })
            .margin_start(6)
            .margin_end(6)
            .margin_top(2)
            .margin_bottom(2)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .build();
        list_item.set_child(Some(&label));
        super::playing_row::style_playing_cell(list_item, &label);
    });

    factory.connect_bind(move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let track = list_item
            .item()
            .and_downcast::<TrackObject>()
            .expect("TrackObject");
        let label = list_item
            .child()
            .and_downcast::<gtk::Label>()
            .expect("Label");
        label.set_text(&getter(&track));
        if matches!(
            track
                .playlist_occurrence_binding()
                .map(|binding| binding.state()),
            Some(PlaylistOccurrenceState::Unavailable(_))
        ) {
            let accessible = format!("{} — {}", track.title(), track.artist());
            label.add_css_class("dim-label");
            label.set_tooltip_text(Some(&accessible));
            label.update_property(&[gtk::accessible::Property::Label(&accessible)]);
        } else {
            label.remove_css_class("dim-label");
            label.set_tooltip_text(None);
            label.reset_property(gtk::AccessibleProperty::Label);
        }
    });

    // Clear label text on recycle to prevent stale data from appearing
    // in the wrong row during rapid scrolling (GTK4 recycling issue).
    factory.connect_unbind(|_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        if let Some(label) = list_item.child().and_downcast::<gtk::Label>() {
            label.set_text("");
            label.remove_css_class("dim-label");
            label.set_tooltip_text(None);
            label.reset_property(gtk::AccessibleProperty::Label);
        }
    });

    let sorter = gtk::CustomSorter::new(move |a, b| {
        let ta = a
            .downcast_ref::<TrackObject>()
            .expect("sort model contains TrackObject");
        let tb = b
            .downcast_ref::<TrackObject>()
            .expect("sort model contains TrackObject");
        sort_fn(ta, tb).into()
    });

    let column = gtk::ColumnViewColumn::builder()
        .id(id)
        .title(super::preferences::column_title(id, &rust_i18n::locale()))
        .factory(&factory)
        .sorter(&sorter)
        .resizable(true)
        .fixed_width(fixed_width)
        .build();

    column_view.append_column(&column);
}

fn add_rating_column(column_view: &gtk::ColumnView, library_commands: LibraryCommandAdmission) {
    let factory = gtk::SignalListItemFactory::new();
    let setup_commands = library_commands.clone();

    factory.connect_setup(move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");

        let input_label = gtk::Label::builder()
            .label(rust_i18n::t!("ratings.input_label").as_ref())
            .halign(gtk::Align::Start)
            .build();
        let spin = gtk::SpinButton::with_range(1.0, 100.0, 1.0);
        spin.set_numeric(true);
        spin.set_value(100.0);
        spin.update_property(&[gtk::accessible::Property::Label(
            rust_i18n::t!("ratings.input_label").as_ref(),
        )]);

        let apply = gtk::Button::builder()
            .label(rust_i18n::t!("ratings.apply").as_ref())
            .build();
        let clear = gtk::Button::builder()
            .label(rust_i18n::t!("ratings.clear").as_ref())
            .build();
        let actions = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(6)
            .halign(gtk::Align::End)
            .build();
        actions.append(&clear);
        actions.append(&apply);

        let editor = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .margin_top(8)
            .margin_bottom(8)
            .margin_start(8)
            .margin_end(8)
            .build();
        editor.append(&input_label);
        editor.append(&spin);
        editor.append(&actions);

        let popover = gtk::Popover::builder().child(&editor).build();
        let button = gtk::MenuButton::builder()
            .popover(&popover)
            .css_classes(["flat"])
            .halign(gtk::Align::End)
            .valign(gtk::Align::Center)
            .margin_start(2)
            .margin_end(2)
            .build();
        button.set_sensitive(false);
        list_item.set_child(Some(&button));
        super::playing_row::style_playing_cell(list_item, &button);

        let apply_item = list_item.downgrade();
        let apply_spin = spin.downgrade();
        let apply_button = button.downgrade();
        let apply_commands = setup_commands.clone();
        apply.connect_clicked(move |_| {
            let (Some(list_item), Some(spin), Some(button)) = (
                apply_item.upgrade(),
                apply_spin.upgrade(),
                apply_button.upgrade(),
            ) else {
                return;
            };
            let Ok(rating) = Rating::try_from(spin.value_as_int()) else {
                return;
            };
            if queue_rating_command(&list_item, &apply_commands, Some(rating)) {
                button.popdown();
            }
        });

        let clear_item = list_item.downgrade();
        let clear_button = button.downgrade();
        let clear_commands = setup_commands.clone();
        clear.connect_clicked(move |_| {
            let (Some(list_item), Some(button)) = (clear_item.upgrade(), clear_button.upgrade())
            else {
                return;
            };
            if queue_rating_command(&list_item, &clear_commands, None) {
                button.popdown();
            }
        });
    });

    factory.connect_bind(|_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let track = list_item
            .item()
            .and_downcast::<TrackObject>()
            .expect("TrackObject");
        let button = list_item
            .child()
            .and_downcast::<gtk::MenuButton>()
            .expect("rating MenuButton");
        let presentation = rating_cell_presentation(track.rating(), &rust_i18n::locale());
        let unavailable = matches!(
            track
                .playlist_occurrence_binding()
                .map(|binding| binding.state()),
            Some(PlaylistOccurrenceState::Unavailable(_))
        );
        let accessible_label = if unavailable {
            format!("{} — {}", track.title(), track.artist())
        } else {
            presentation.accessible_label.clone()
        };
        button.set_label(&presentation.text);
        button.set_sensitive(presentation.editable && local_rating_track_id(&track).is_some());
        button.set_tooltip_text(Some(&accessible_label));
        button.update_property(&[gtk::accessible::Property::Label(&accessible_label)]);
        if unavailable {
            button.add_css_class("dim-label");
        } else {
            button.remove_css_class("dim-label");
        }

        if let Some(spin) = rating_spin_button(&button) {
            spin.set_value(f64::from(presentation.input_value));
        }
    });

    factory.connect_unbind(|_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        if let Some(button) = list_item.child().and_downcast::<gtk::MenuButton>() {
            button.popdown();
            button.set_sensitive(false);
            button.set_label("");
            button.set_tooltip_text(None);
            button.remove_css_class("dim-label");
            button.reset_property(gtk::AccessibleProperty::Label);
            if let Some(spin) = rating_spin_button(&button) {
                spin.set_value(100.0);
            }
        }
    });

    let column_view_weak = column_view.downgrade();
    let sorter = gtk::CustomSorter::new(move |a, b| {
        let first = a
            .downcast_ref::<TrackObject>()
            .expect("sort model contains TrackObject");
        let second = b
            .downcast_ref::<TrackObject>()
            .expect("sort model contains TrackObject");
        let descending = column_view_weak.upgrade().is_some_and(|view| {
            view.sorter()
                .and_downcast::<gtk::ColumnViewSorter>()
                .is_some_and(|sorter| {
                    rating_sort_is_descending((0..sorter.n_sort_columns()).filter_map(|index| {
                        let (column, order) = sorter.nth_sort_column(index);
                        Some((column?.id()?, order))
                    }))
                })
        });
        compare_rating_rows(first, second, descending).into()
    });

    let column = gtk::ColumnViewColumn::builder()
        .id(RATING_COLUMN_ID)
        .title(super::preferences::column_title(
            RATING_COLUMN_ID,
            &rust_i18n::locale(),
        ))
        .factory(&factory)
        .sorter(&sorter)
        .resizable(true)
        .fixed_width(120)
        .build();
    column_view.append_column(&column);
}

fn rating_spin_button(button: &gtk::MenuButton) -> Option<gtk::SpinButton> {
    button
        .popover()
        .and_downcast::<gtk::Popover>()?
        .child()
        .and_downcast::<gtk::Box>()?
        .first_child()?
        .next_sibling()?
        .downcast::<gtk::SpinButton>()
        .ok()
}

fn queue_rating_command(
    list_item: &gtk::ListItem,
    commands: &LibraryCommandAdmission,
    rating: Option<Rating>,
) -> bool {
    let Some(track) = list_item.item().and_downcast::<TrackObject>() else {
        return false;
    };
    let Some(track_id) = local_rating_track_id(&track) else {
        return false;
    };
    match commands.try_send(LibraryCommand::SetTrackRating { track_id, rating }) {
        CommandAdmissionOutcome::Accepted => true,
        CommandAdmissionOutcome::Overloaded => {
            // R9: the bounded FIFO refused the edit rather than growing the
            // backlog. Keep the popover open so the user can retry once the
            // engine has caught up.
            tracing::warn!("Library command FIFO is full; rating update was not admitted");
            false
        }
        CommandAdmissionOutcome::Closed => false,
    }
}

fn local_rating_track_id(track: &TrackObject) -> Option<TrackId> {
    if track.source_id() != Some(SourceId::local()) {
        return None;
    }
    if !matches!(track.rating(), TrackRating::Writable { .. }) {
        return None;
    }
    if track
        .playlist_occurrence_binding()
        .is_some_and(|binding| binding.state() != PlaylistOccurrenceState::AvailableLocal)
    {
        return None;
    }
    TrackId::new(track.track_id()).ok()
}

fn rating_cell_presentation(rating: TrackRating, locale: &str) -> RatingCellPresentation {
    let input_value = rating.value().map_or(100, Rating::value);
    match rating {
        TrackRating::Writable { value: Some(value) } => RatingCellPresentation {
            text: value.value().to_string(),
            accessible_label: rust_i18n::t!(
                "ratings.edit_value",
                locale = locale,
                value = value.value()
            )
            .into_owned(),
            editable: true,
            input_value,
        },
        TrackRating::Writable { value: None } => RatingCellPresentation {
            text: rust_i18n::t!("ratings.unrated", locale = locale).into_owned(),
            accessible_label: rust_i18n::t!("ratings.edit_unrated", locale = locale).into_owned(),
            editable: true,
            input_value,
        },
        TrackRating::ReadOnly { value: Some(value) } => RatingCellPresentation {
            text: rust_i18n::t!(
                "ratings.read_only_value",
                locale = locale,
                value = value.value()
            )
            .into_owned(),
            accessible_label: rust_i18n::t!(
                "ratings.read_only_value",
                locale = locale,
                value = value.value()
            )
            .into_owned(),
            editable: false,
            input_value,
        },
        TrackRating::ReadOnly { value: None } => RatingCellPresentation {
            text: rust_i18n::t!("ratings.read_only_unrated", locale = locale).into_owned(),
            accessible_label: rust_i18n::t!("ratings.read_only_unrated", locale = locale)
                .into_owned(),
            editable: false,
            input_value,
        },
        TrackRating::Unsupported => RatingCellPresentation {
            text: rust_i18n::t!("ratings.unavailable", locale = locale).into_owned(),
            accessible_label: rust_i18n::t!("ratings.unavailable", locale = locale).into_owned(),
            editable: false,
            input_value,
        },
    }
}

fn compare_rating_rows(first: &TrackObject, second: &TrackObject, descending: bool) -> Ordering {
    let first_rating = first.rating();
    let second_rating = second.rating();
    let first_category = rating_sort_category(first_rating);
    let second_category = rating_sort_category(second_rating);
    let category_order = first_category.cmp(&second_category);
    if category_order != Ordering::Equal {
        return if descending {
            category_order.reverse()
        } else {
            category_order
        };
    }

    first_rating
        .value()
        .map(Rating::value)
        .cmp(&second_rating.value().map(Rating::value))
        .then_with(|| first.track_id().cmp(&second.track_id()))
}

fn rating_sort_category(rating: TrackRating) -> u8 {
    if rating.value().is_some() {
        0
    } else if rating.capability() == RatingCapability::Unsupported {
        2
    } else {
        1
    }
}

/// Stable ID of the Rating column (see `preferences::ALL_COLUMNS`).
const RATING_COLUMN_ID: &str = "Rating";

/// Return the direction assigned specifically to Rating, including when GTK
/// uses it as a secondary compound-sort key. `columns` yields each sort
/// column's stable ID with its direction.
fn rating_sort_is_descending<I, S>(columns: I) -> bool
where
    I: IntoIterator<Item = (S, gtk::SortType)>,
    S: AsRef<str>,
{
    columns
        .into_iter()
        .any(|(id, order)| id.as_ref() == RATING_COLUMN_ID && order == gtk::SortType::Descending)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use serde::Deserialize;

    use super::*;

    #[test]
    fn status_text_selects_plural_forms_and_decimal_separators() {
        for (locale, count, total_secs, expected) in [
            ("en", 1, 60, "1 song, 1 minute"),
            ("en", 2, 12_240, "2 songs, 3.4 hours"),
            ("de", 12, 5_400, "12 Titel, 1,5 Stunden"),
            ("pl", 3, 7_200, "3 utwory, 2,0 godziny"),
            ("pl", 5, 300, "5 utworów, 5 minut"),
            ("ru", 21, 120, "21 трек, 2 минуты"),
        ] {
            assert_eq!(status_text(count, total_secs, locale), expected, "{locale}");
        }
    }

    #[derive(Debug, Deserialize)]
    struct RatingCatalog {
        columns: RatingColumns,
        ratings: RatingMessages,
    }

    #[derive(Debug, Deserialize)]
    struct RatingColumns {
        rating: String,
    }

    #[derive(Debug, Deserialize)]
    struct RatingMessages {
        unrated: String,
        read_only_value: String,
        read_only_unrated: String,
        unavailable: String,
        edit_value: String,
        edit_unrated: String,
        input_label: String,
        apply: String,
        clear: String,
        update_failed: String,
    }

    const SERVER_PLAYLIST_STATUS_KEYS: [&str; 7] = [
        "status_linked_read_only",
        "status_syncing",
        "status_offline",
        "status_failed",
        "status_conflict",
        "status_missing",
        "status_conflict_missing",
    ];

    const SERVER_PLAYLIST_KEYS: [&str; 40] = [
        "controls_accessible_label",
        "status_linked_read_only",
        "status_syncing",
        "status_offline",
        "status_failed",
        "status_conflict",
        "status_missing",
        "status_conflict_missing",
        "action_sync_now",
        "action_retry",
        "action_replace_local_with_server",
        "action_more",
        "action_unlink",
        "action_remove_local_copy",
        "replace_heading",
        "replace_body",
        "unlink_heading",
        "unlink_body",
        "remove_heading",
        "remove_body",
        "browse_menu",
        "browser_title",
        "browser_source",
        "browser_loading",
        "browser_empty",
        "browser_failed",
        "browser_reload",
        "browser_list_accessible_label",
        "browser_unnamed",
        "browser_owner",
        "action_import_copy",
        "action_keep_synced",
        "browser_importing",
        "browser_linking",
        "browser_imported",
        "browser_linked",
        "browser_already_linked",
        "browser_reload_required",
        "browser_busy",
        "browser_action_failed",
    ];

    fn server_playlist_catalog(locale: &str) -> BTreeMap<String, String> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("locales")
            .join(format!("{locale}.yml"));
        let yaml = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
        let root: serde_yaml::Value = serde_yaml::from_str(&yaml)
            .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
        let section = root
            .get("server_playlists")
            .and_then(serde_yaml::Value::as_mapping)
            .unwrap_or_else(|| panic!("{} has no server_playlists map", path.display()));

        section
            .iter()
            .map(|(key, value)| {
                let key = key
                    .as_str()
                    .unwrap_or_else(|| panic!("{} has a non-string key", path.display()));
                let value = value
                    .as_str()
                    .unwrap_or_else(|| panic!("{locale}.server_playlists.{key} is not text"));
                (key.to_owned(), value.to_owned())
            })
            .collect()
    }

    #[test]
    fn server_playlist_status_priority_is_deterministic() {
        let all_conditions = ServerPlaylistStatusState {
            scope: ServerPlaylistScope::Linked,
            activity: ServerPlaylistActivity::Running,
            conflict: true,
            missing: true,
            availability: ServerPlaylistAvailability::Unavailable,
        };

        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                scope: ServerPlaylistScope::Hidden,
                ..all_conditions
            })
            .kind,
            ServerPlaylistStatusKind::Hidden
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(all_conditions).kind,
            ServerPlaylistStatusKind::Running
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                activity: ServerPlaylistActivity::Failed,
                ..all_conditions
            })
            .kind,
            ServerPlaylistStatusKind::ConflictMissing
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                activity: ServerPlaylistActivity::Failed,
                conflict: false,
                ..all_conditions
            })
            .kind,
            ServerPlaylistStatusKind::Missing
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                activity: ServerPlaylistActivity::Failed,
                missing: false,
                ..all_conditions
            })
            .kind,
            ServerPlaylistStatusKind::Conflict
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                activity: ServerPlaylistActivity::Failed,
                conflict: false,
                missing: false,
                ..all_conditions
            })
            .kind,
            ServerPlaylistStatusKind::Failed
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                activity: ServerPlaylistActivity::Idle,
                conflict: false,
                missing: false,
                ..all_conditions
            })
            .kind,
            ServerPlaylistStatusKind::Unavailable
        );
        assert_eq!(
            ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                scope: ServerPlaylistScope::Linked,
                ..ServerPlaylistStatusState::default()
            })
            .kind,
            ServerPlaylistStatusKind::Clean
        );
    }

    #[test]
    fn server_playlist_status_plans_keep_count_and_freshness_out_of_sync_copy() {
        let clean = ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
            scope: ServerPlaylistScope::Linked,
            ..ServerPlaylistStatusState::default()
        });
        assert_eq!(
            clean.status_key,
            Some("server_playlists.status_linked_read_only")
        );
        assert_eq!(clean.primary_action, Some(ServerPlaylistAction::SyncNow));
        assert_eq!(clean.overflow_actions, SERVER_PLAYLIST_RECOVERY_ACTIONS);

        let running = ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
            scope: ServerPlaylistScope::Linked,
            activity: ServerPlaylistActivity::Running,
            ..ServerPlaylistStatusState::default()
        });
        assert!(running.show_spinner);
        assert_eq!(running.primary_action, None);
        assert!(running.overflow_actions.is_empty());

        let unavailable = ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
            scope: ServerPlaylistScope::Linked,
            availability: ServerPlaylistAvailability::Unavailable,
            ..ServerPlaylistStatusState::default()
        });
        assert_eq!(
            unavailable.primary_action,
            Some(ServerPlaylistAction::Retry)
        );
        assert!(!unavailable.primary_sensitive);

        // Track count remains the existing, separately updated label. Sync
        // state intentionally exposes no count or time/freshness placeholders.
        for locale in rust_i18n::available_locales!() {
            let catalog = server_playlist_catalog(locale.as_ref());
            for key in SERVER_PLAYLIST_STATUS_KEYS {
                let value = &catalog[key];
                assert!(!value.contains("%{count}"), "locale {locale}, key {key}");
                assert!(!value.contains("%{time}"), "locale {locale}, key {key}");
                assert!(!value.contains("%{updated}"), "locale {locale}, key {key}");
            }
        }
    }

    #[test]
    fn server_playlist_offline_matrix_disables_network_primary_but_keeps_local_recovery() {
        for activity in [ServerPlaylistActivity::Idle, ServerPlaylistActivity::Failed] {
            for conflict in [false, true] {
                for missing in [false, true] {
                    let plan = ServerPlaylistStatusPlan::for_state(ServerPlaylistStatusState {
                        scope: ServerPlaylistScope::Linked,
                        activity,
                        conflict,
                        missing,
                        availability: ServerPlaylistAvailability::Unavailable,
                    });

                    assert!(plan.primary_action.is_some());
                    assert!(
                        !plan.primary_sensitive,
                        "offline primary remained sensitive for {activity:?}, conflict={conflict}, missing={missing}"
                    );
                    assert_eq!(
                        plan.overflow_actions, SERVER_PLAYLIST_RECOVERY_ACTIONS,
                        "offline local recovery changed for {activity:?}, conflict={conflict}, missing={missing}"
                    );
                }
            }
        }
    }

    #[test]
    fn server_playlist_catalogs_are_exact_complete_and_do_not_fall_back_to_english() {
        let expected: BTreeSet<_> = SERVER_PLAYLIST_KEYS.into_iter().collect();
        let english = server_playlist_catalog("en");

        for locale in rust_i18n::available_locales!() {
            let catalog = server_playlist_catalog(locale.as_ref());
            let actual: BTreeSet<_> = catalog.keys().map(String::as_str).collect();
            assert_eq!(actual, expected, "locale {locale}");

            for key in SERVER_PLAYLIST_KEYS {
                let value = &catalog[key];
                assert!(!value.trim().is_empty(), "{locale}.server_playlists.{key}");
                let translation_key = format!("server_playlists.{key}");
                assert_eq!(
                    rust_i18n::t!(&translation_key, locale = locale).as_ref(),
                    value,
                    "locale {locale}, key {key}"
                );
                if locale.as_ref() != "en" {
                    assert_ne!(
                        value, &english[key],
                        "{locale}.server_playlists.{key} fell back to English"
                    );
                }
            }

            assert!(
                catalog["browser_owner"].contains("%{owner}"),
                "{locale}.server_playlists.browser_owner must interpolate the owner"
            );
        }
    }

    fn track(id: &str, rating: TrackRating) -> TrackObject {
        let track = TrackObject::new(
            1, "Title", 60, "Artist", "Album", "", "", 0, "", 0, 0, 0, "", "",
        );
        track.set_track_id(id);
        track.set_rating(rating);
        track
    }

    fn final_rating_order(first: &TrackObject, second: &TrackObject, descending: bool) -> Ordering {
        let order = compare_rating_rows(first, second, descending);
        if descending {
            order.reverse()
        } else {
            order
        }
    }

    #[test]
    fn rating_presentations_are_honest_and_accessible_in_every_locale() {
        let value = Rating::new(73).unwrap();
        let locale_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");
        let value_placeholder = ["%", "{", "value", "}"].concat();
        for locale in rust_i18n::available_locales!() {
            let path = locale_dir.join(format!("{locale}.yml"));
            let yaml = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            let catalog: RatingCatalog = serde_yaml::from_str(&yaml)
                .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
            let writable =
                rating_cell_presentation(TrackRating::writable(Some(value)), locale.as_ref());
            let unrated = rating_cell_presentation(TrackRating::writable(None), locale.as_ref());
            let read_only =
                rating_cell_presentation(TrackRating::read_only(Some(value)), locale.as_ref());
            let read_only_unrated =
                rating_cell_presentation(TrackRating::read_only(None), locale.as_ref());
            let unsupported = rating_cell_presentation(TrackRating::unsupported(), locale.as_ref());

            assert!(writable.editable);
            assert!(unrated.editable);
            assert!(!read_only.editable);
            assert!(!read_only_unrated.editable);
            assert!(!unsupported.editable);
            assert_eq!(writable.text, "73");
            assert_eq!(unrated.text, catalog.ratings.unrated);
            assert_eq!(
                writable.accessible_label,
                catalog.ratings.edit_value.replace(&value_placeholder, "73")
            );
            assert_eq!(unrated.accessible_label, catalog.ratings.edit_unrated);
            assert_eq!(
                read_only.text,
                catalog
                    .ratings
                    .read_only_value
                    .replace(&value_placeholder, "73")
            );
            assert_eq!(read_only_unrated.text, catalog.ratings.read_only_unrated);
            assert_eq!(unsupported.text, catalog.ratings.unavailable);
            assert_eq!(
                rust_i18n::t!("columns.rating", locale = locale).as_ref(),
                catalog.columns.rating
            );
            assert_eq!(
                rust_i18n::t!("ratings.input_label", locale = locale).as_ref(),
                catalog.ratings.input_label
            );
            assert_eq!(
                rust_i18n::t!("ratings.apply", locale = locale).as_ref(),
                catalog.ratings.apply
            );
            assert_eq!(
                rust_i18n::t!("ratings.clear", locale = locale).as_ref(),
                catalog.ratings.clear
            );
            assert_eq!(
                rust_i18n::t!("ratings.update_failed", locale = locale).as_ref(),
                catalog.ratings.update_failed
            );
            assert!(writable.accessible_label.contains("73"));
            assert!(!writable.accessible_label.contains(&value_placeholder));
            for presentation in [writable, unrated, read_only, read_only_unrated, unsupported] {
                assert!(!presentation.text.trim().is_empty(), "locale {locale}");
                assert!(
                    !presentation.accessible_label.trim().is_empty(),
                    "locale {locale}"
                );
                assert!((1..=100).contains(&presentation.input_value));
            }
        }
    }

    #[test]
    fn rating_sort_keeps_missing_values_last_in_both_directions() {
        let low = track("low", TrackRating::writable(Some(Rating::new(10).unwrap())));
        let high = track(
            "high",
            TrackRating::read_only(Some(Rating::new(90).unwrap())),
        );
        let unrated = track("unrated", TrackRating::writable(None));
        let unsupported = track("unsupported", TrackRating::unsupported());

        assert_eq!(final_rating_order(&low, &high, false), Ordering::Less);
        assert_eq!(final_rating_order(&high, &low, true), Ordering::Less);
        for descending in [false, true] {
            assert_eq!(
                final_rating_order(&low, &unrated, descending),
                Ordering::Less
            );
            assert_eq!(
                final_rating_order(&unrated, &unsupported, descending),
                Ordering::Less
            );
        }
    }

    #[test]
    fn equal_ratings_have_a_deterministic_exact_id_tie_break() {
        let rating = TrackRating::writable(Some(Rating::new(50).unwrap()));
        let first = track("a", rating);
        let second = track("b", rating);
        assert_eq!(final_rating_order(&first, &second, false), Ordering::Less);
        assert_eq!(final_rating_order(&second, &first, true), Ordering::Less);
    }

    #[test]
    fn secondary_rating_sort_uses_its_own_direction() {
        assert!(rating_sort_is_descending([
            ("Artist", gtk::SortType::Ascending),
            (RATING_COLUMN_ID, gtk::SortType::Descending),
        ]));
        assert!(!rating_sort_is_descending([
            ("Artist", gtk::SortType::Descending),
            (RATING_COLUMN_ID, gtk::SortType::Ascending),
        ]));
        // A localized display title is not the column's ID.
        assert!(!rating_sort_is_descending([(
            "Note",
            gtk::SortType::Descending
        )]));
    }

    #[test]
    fn rating_write_requires_local_source_even_when_native_ids_and_cached_capability_collide() {
        let native_id = "shared-native-id";
        let writable = TrackRating::writable(Some(Rating::new(80).expect("rating")));
        let local = track(native_id, writable);
        assert!(local.set_source_id(SourceId::local()));
        let remote = track(native_id, writable);
        assert!(remote.set_source_id(SourceId::random()));

        assert_eq!(
            local_rating_track_id(&local).as_ref().map(TrackId::as_str),
            Some(native_id)
        );
        assert_eq!(local_rating_track_id(&remote), None);
    }

    #[test]
    fn rating_write_rejects_unavailable_or_malformed_playlist_bindings() {
        use crate::ui::objects::{PlaylistOccurrenceBinding, PlaylistRowUnavailableReason};

        let available_id = TrackId::new("available-local").expect("available track ID");
        let available = track(
            available_id.as_str(),
            TrackRating::writable(Some(Rating::new(75).expect("rating"))),
        );
        available.set_playlist_occurrence_binding(
            PlaylistOccurrenceBinding::available_local("entry-available", available_id.clone())
                .expect("available binding"),
        );

        let unavailable_id = TrackId::new("missing-local").expect("missing track ID");
        let unavailable = track(
            unavailable_id.as_str(),
            TrackRating::writable(Some(Rating::new(75).expect("rating"))),
        );
        unavailable.set_playlist_occurrence_binding(
            PlaylistOccurrenceBinding::unavailable(
                "entry-unavailable",
                SourceId::local(),
                Some(unavailable_id),
                PlaylistRowUnavailableReason::LocalTrackMissing,
            )
            .expect("unavailable binding"),
        );

        let missing_source = track("missing-source", TrackRating::writable(None));
        let malformed_id = track("initially-valid", TrackRating::writable(None));
        assert!(malformed_id.set_source_id(SourceId::local()));
        malformed_id.set_track_id("");

        assert_eq!(local_rating_track_id(&available), Some(available_id));
        assert_eq!(local_rating_track_id(&unavailable), None);
        assert_eq!(local_rating_track_id(&missing_source), None);
        assert_eq!(local_rating_track_id(&malformed_id), None);
    }
}

/// GTK-touching tracklist layout contracts. They run inside the crate's
/// single consolidated GTK-initializing test (browser.rs
/// `gtk_widget_contracts_hold_on_one_session`), never as standalone
/// `#[test]`s, and mirror its macOS gate so they are not dead code there.
#[cfg(all(test, not(target_os = "macos")))]
pub mod widget_tests {
    use gtk::prelude::*;

    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use super::{build_tracklist, ColumnWidths};
    use crate::ui::library_commands::LibraryCommandAdmission;
    use crate::ui::preferences::{apply_column_visibility, AppConfig, ConfigSaveQueue};

    /// The shown columns, and their widths' sum once Artist is dragged
    /// from 180px to 333px.
    const SHOWN: [&str; 5] = ["#", "Title", "Time", "Artist", "Album"];
    const SHOWN_WIDTH: f64 = 893.0;

    struct Shown {
        window: gtk::Window,
        outer: gtk::Box,
        column_view: gtk::ColumnView,
        scrolled: gtk::ScrolledWindow,
        widths: ColumnWidths,
    }

    /// The production tracklist showing `SHOWN`, with Artist dragged to
    /// 333px, presented in a window `width` wide.
    fn present_tracklist(width: i32) -> Shown {
        let (admission, _commands) = LibraryCommandAdmission::channel();
        let (outer, _, _, column_view, _, _, widths) = build_tracklist(&[], admission);
        apply_column_visibility(&column_view, &SHOWN.map(String::from));
        column(&column_view, "Artist").set_fixed_width(333);
        let scrolled = outer
            .first_child()
            .and_downcast::<gtk::ScrolledWindow>()
            .expect("the tracklist scrolls");
        let window = gtk::Window::builder()
            .default_width(width)
            .default_height(300)
            .child(&outer)
            .build();
        window.present();
        settle(|| column_view.width() > 0, "the tracklist is allocated");
        Shown {
            window,
            outer,
            column_view,
            scrolled,
            widths,
        }
    }

    fn settle(done: impl Fn() -> bool, what: &str) {
        let context = gtk::glib::MainContext::default();
        for _ in 0..5_000 {
            if done() {
                // One more pass lets the column headers follow the view.
                while context.pending() {
                    context.iteration(false);
                }
                return;
            }
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("timed out waiting until {what}");
    }

    fn column(column_view: &gtk::ColumnView, id: &str) -> gtk::ColumnViewColumn {
        column_view
            .columns()
            .iter::<gtk::ColumnViewColumn>()
            .filter_map(Result::ok)
            .find(|column| column.id().is_some_and(|c| c == id))
            .unwrap_or_else(|| panic!("column {id} exists"))
    }

    /// The `(left, width)` of each shown column header, in view order.
    /// Broadway's screen is 1024px wide, which bounds the windows here.
    fn header_spans(column_view: &gtk::ColumnView) -> Vec<(i32, i32)> {
        fn walk(widget: &gtk::Widget, view: &gtk::ColumnView, out: &mut Vec<(i32, i32)>) {
            let mut child = widget.first_child();
            while let Some(current) = child {
                if current.type_().name() == "GtkColumnViewTitle" && current.is_visible() {
                    let bounds = current.compute_bounds(view).expect("header in the view");
                    if bounds.width() > 0.0 {
                        out.push((bounds.x().round() as i32, bounds.width().round() as i32));
                    }
                } else {
                    walk(&current, view, out);
                }
                child = current.next_sibling();
            }
        }
        let mut spans = Vec::new();
        walk(column_view.upcast_ref(), column_view, &mut spans);
        // The untitled playing-row marker leads; the rest are the shown
        // columns'.
        let (marker_left, _) = spans.remove(0);
        assert_eq!(marker_left, 0, "the playing-row marker leads: {spans:?}");
        // The zero-width sentinel's header still draws at its minimum
        // size, just past the last column.
        let right_edge = column_view.width();
        spans.retain(|(left, _)| *left < right_edge);
        spans
    }

    fn header_width(column_view: &gtk::ColumnView, index: usize) -> i32 {
        header_spans(column_view)[index].1
    }

    /// Whether the last shown header ends at the view's right edge.
    fn headers_fill(column_view: &gtk::ColumnView) -> bool {
        header_spans(column_view)
            .last()
            .is_some_and(|(left, width)| left + width == column_view.width())
    }

    fn assert_headers_fill(column_view: &gtk::ColumnView) {
        let spans = header_spans(column_view);
        assert_eq!(
            spans.len(),
            SHOWN.len() - usize::from(!column(column_view, "Title").is_visible()),
            "{spans:?} in {}",
            column_view.width()
        );
        let (left, width) = *spans.last().expect("shown headers");
        assert!(
            left + width == column_view.width(),
            "the columns reach the view's right edge: {spans:?} in {}",
            column_view.width()
        );
    }

    /// A window wider than the columns is filled by the Title column (or,
    /// with Title hidden, by Album), while every column's own width, the
    /// one a user drags, stays exactly as set.
    pub fn columns_fill_a_wide_view_and_keep_their_set_widths() {
        let wide = present_tracklist(1000);
        let view = &wide.column_view;
        assert_headers_fill(view);
        assert!(header_width(view, 1) > 250, "Title takes the spare width");
        assert_eq!(header_width(view, 3), 333, "Artist keeps its dragged width");
        assert_eq!(column(view, "Title").fixed_width(), 250);
        assert_eq!(column(view, "Artist").fixed_width(), 333);

        let without_title: Vec<String> = SHOWN
            .iter()
            .filter(|id| **id != "Title")
            .map(|id| id.to_string())
            .collect();
        apply_column_visibility(view, &without_title);
        assert!(column(view, "Album").expands() && !column(view, "Title").expands());
        settle(
            || header_spans(view).len() == SHOWN.len() - 1,
            "Title is hidden",
        );
        assert_headers_fill(view);

        apply_column_visibility(view, &SHOWN.map(String::from));
        assert!(column(view, "Title").expands() && !column(view, "Album").expands());
        settle(|| header_spans(view).len() == SHOWN.len(), "Title is shown");
        assert_headers_fill(view);
        assert_eq!(
            column(view, "Title").fixed_width(),
            250,
            "the width round-trips"
        );
        assert_eq!(column(view, "Artist").fixed_width(), 333);
        wide.window.destroy();

        // A window narrower than the columns scrolls instead of squeezing.
        let narrow = present_tracklist(500);
        let hadjustment = narrow.scrolled.hadjustment();
        settle(
            || hadjustment.page_size() > 0.0,
            "the narrow view is allocated",
        );
        assert!(hadjustment.upper() >= SHOWN_WIDTH);
        assert!(
            hadjustment.upper() > hadjustment.page_size(),
            "the view scrolls"
        );
        assert_eq!(header_width(&narrow.column_view, 1), 250);
        narrow.window.destroy();
    }

    /// Dragging a column after the expanding Title moves only the dragged
    /// edge and the columns after it, while the rows still reach the right
    /// edge; Title takes the spare width again once the view's width
    /// changes. Dragging a column before Title, or the last one, leaves
    /// Title expanding as before.
    #[allow(clippy::too_many_lines)] // one drag after another on the same view
    pub fn dragging_a_column_moves_only_the_columns_after_it() {
        // The playing-row marker leads every row, so the identified columns
        // share the same 1000 px they would have without it.
        let shown = present_tracklist(1000 + crate::ui::playing_row::MARKER_COLUMN_WIDTH);
        let view = &shown.column_view;
        let width = view.width();
        let before = header_spans(view);
        assert!(before[1].1 > 250, "Title takes the spare width: {before:?}");

        // Wider: Artist's right edge follows the drag, Album moves with it,
        // and the view scrolls rather than squeezing Title.
        column(view, "Artist").set_fixed_width(373);
        settle(|| header_width(view, 3) == 373, "Artist is wider");
        let spans = header_spans(view);
        assert_eq!(spans[..3], before[..3], "nothing before Artist moves");
        assert_eq!(spans[3], (before[3].0, 373));
        assert_eq!(spans[4], (before[4].0 + 40, 200));
        assert_eq!(shown.scrolled.hadjustment().upper(), f64::from(width + 40));
        assert!(!column(view, "Title").expands());

        // Narrower: Album, the last column, takes the spare width.
        column(view, "Artist").set_fixed_width(293);
        settle(|| header_width(view, 3) == 293, "Artist is narrower");
        let spans = header_spans(view);
        assert_eq!(spans[..3], before[..3], "nothing before Artist moves");
        assert_eq!(spans[3], (before[3].0, 293));
        assert_eq!(spans[4], (before[4].0 - 40, 240));
        assert_headers_fill(view);
        assert!(column(view, "Album").expands());
        assert_eq!(column(view, "Album").fixed_width(), 200);

        // A new view width gives Title back its own width and the spare one.
        shown.outer.set_margin_start(100);
        settle(
            || column(view, "Title").expands() && view.width() == width - 100,
            "Title expands again",
        );
        settle(|| headers_fill(view), "the headers follow");
        assert_headers_fill(view);
        assert_eq!(column(view, "Title").fixed_width(), 250);
        assert!(!column(view, "Album").expands());
        assert_eq!(
            column(view, "Artist").fixed_width(),
            293,
            "the drag is kept"
        );

        // Widths the app sets don't freeze Title.
        shown
            .widths
            .quietly(|| column(view, "Time").set_fixed_width(70));
        assert!(column(view, "Title").expands());
        settle(|| header_width(view, 2) == 70, "Time is wider");

        // A column before Title: Title gives or takes the difference, so
        // nothing after it moves.
        let before = header_spans(view);
        column(view, "#").set_fixed_width(80);
        settle(|| header_width(view, 0) == 80, "# is wider");
        let spans = header_spans(view);
        assert_eq!(spans[1], (before[1].0 + 30, before[1].1 - 30));
        assert_eq!(spans[2..], before[2..], "nothing after Title moves");
        assert!(column(view, "Title").expands());

        // The last column ends at the view's edge, so Title still takes
        // the difference (2 px are left of the 900).
        column(view, "Album").set_fixed_width(205);
        settle(|| header_width(view, 4) == 205, "Album is wider");
        assert_headers_fill(view);
        assert!(column(view, "Title").expands());

        // Title itself: GTK first fixes it at the width it's drawn at.
        let title = column(view, "Title");
        let drawn = header_width(view, 1);
        title.set_fixed_width(drawn);
        title.set_fixed_width(drawn - 50);
        settle(|| header_width(view, 1) == drawn - 50, "Title is narrower");
        assert_headers_fill(view);
        assert!(column(view, "Album").expands());
        shown.outer.set_margin_start(0);
        settle(|| column(view, "Title").expands(), "Title expands again");
        assert_eq!(title.fixed_width(), drawn - 50, "the dragged width is kept");

        // Hiding a column also ends a frozen drag.
        column(view, "Artist").set_fixed_width(300);
        assert!(column(view, "Album").expands());
        apply_column_visibility(
            view,
            &SHOWN[..4]
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>(),
        );
        assert!(column(view, "Title").expands() && !column(view, "Album").expands());
        assert_eq!(title.fixed_width(), drawn - 50);
        shown.window.destroy();
    }

    /// Dragged widths are saved by column ID, the radio views' apart from
    /// the music ones, and come back; widths the app sets itself, and those
    /// in the narrowest window's two-line rows, aren't saved.
    pub fn dragged_widths_are_saved_and_radio_keeps_its_own() {
        let (admission, _commands) = LibraryCommandAdmission::channel();
        let (_, _, _, view, _, _, widths) = build_tracklist(&[], admission);
        let mut saved = AppConfig::default();
        saved.column_widths.insert("Artist".to_string(), 333);
        saved.column_widths.insert("Album".to_string(), 1_000_000);
        saved.column_widths.insert("Lyrics".to_string(), 90);
        let config = Rc::new(RefCell::new(saved));
        let writes = Rc::new(Cell::new(0));
        let counter = writes.clone();
        let saves = ConfigSaveQueue::with_writer(
            config.clone(),
            Rc::new(move |_: &AppConfig| {
                counter.set(counter.get() + 1);
                true
            }),
        );
        let radio = Rc::new(Cell::new(false));
        let showing = radio.clone();
        widths.persist(
            config.clone(),
            saves.clone(),
            Rc::new(move || Some(showing.get())),
        );
        let width = |id: &str| column(&view, id).fixed_width();
        assert_eq!(width("Artist"), 333, "a saved width comes back");
        assert_eq!(width("Album"), 4000, "within bounds");
        assert_eq!(
            width("Title"),
            250,
            "an unsaved column keeps its built width"
        );

        // A drag is saved once, however many steps it takes.
        for step in [150, 160, 170] {
            column(&view, "Genre").set_fixed_width(step);
        }
        column(&view, "Time").set_fixed_width(3);
        assert_eq!(config.borrow().column_widths.get("Genre"), Some(&170));
        assert_eq!(
            config.borrow().column_widths.get("Time"),
            Some(&24),
            "within bounds"
        );
        saves.flush();
        assert_eq!(writes.get(), 1);
        widths.quietly(|| column(&view, "Genre").set_fixed_width(90));
        assert_eq!(config.borrow().column_widths.get("Genre"), Some(&170));

        // The radio views start from the music widths, and keep their own.
        radio.set(true);
        crate::ui::radio::apply_radio_columns(&view, true);
        assert_eq!(width("Artist"), 333);
        assert_eq!(width("Genre"), 170);
        column(&view, "Artist").set_fixed_width(120);
        assert_eq!(
            config.borrow().radio_column_widths.get("Artist"),
            Some(&120)
        );
        assert_eq!(config.borrow().column_widths.get("Artist"), Some(&333));
        radio.set(false);
        crate::ui::radio::apply_radio_columns(&view, false);
        assert_eq!(width("Artist"), 333, "the music width comes back");
        radio.set(true);
        crate::ui::radio::apply_radio_columns(&view, true);
        assert_eq!(width("Artist"), 120, "and the radio one");
        radio.set(false);
        crate::ui::radio::apply_radio_columns(&view, false);

        // A double-click on a column's edge sizes it to its content (GTK
        // sets -1). That is saved as automatic sizing, never as the
        // narrowest width, and comes back after the radio views.
        column(&view, "Composer").set_fixed_width(-1);
        assert_eq!(
            config.borrow().column_widths.get("Composer"),
            Some(&crate::ui::preferences::AUTOMATIC_COLUMN_WIDTH)
        );
        radio.set(true);
        crate::ui::radio::apply_radio_columns(&view, true);
        radio.set(false);
        crate::ui::radio::apply_radio_columns(&view, false);
        assert_eq!(width("Composer"), -1, "automatic sizing comes back");
        column(&view, "Composer").set_fixed_width(140);
        assert_eq!(config.borrow().column_widths.get("Composer"), Some(&140));

        // Two-line rows: Title takes its text's width and nothing is saved.
        widths.set_compact(true);
        widths.quietly(|| column(&view, "Title").set_fixed_width(-1));
        column(&view, "Time").set_fixed_width(99);
        assert_eq!(config.borrow().column_widths.get("Time"), Some(&24));
        widths.set_compact(false);
        assert_eq!(width("Title"), 250);
        assert_eq!(width("Time"), 24, "the saved width comes back");

        // Reset to Defaults clears them, as Preferences does.
        {
            let mut cfg = config.borrow_mut();
            cfg.column_widths.clear();
            cfg.radio_column_widths.clear();
        }
        widths.show_saved();
        assert_eq!(
            (width("Artist"), width("Album"), width("Time")),
            (180, 200, 60)
        );
        saves.flush();
    }
}
