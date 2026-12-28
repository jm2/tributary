//! "My Stations": the user's saved internet-radio stations.
//!
//! The list is kept in `<data_dir>/tributary/radio_stations.json` and in the
//! source registry, which publishes it as the radio source's "My Stations"
//! view. This module owns the file, the Add/Edit Station dialog, the removal
//! confirmation, and the window actions the sidebar and the track menu use.
//!
//! The registry is the single in-memory copy: every change reads its current
//! list, edits it, saves the file, and hands the result back, so the sidebar,
//! the dialogs, and playback never disagree about which stations exist.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use tracing::{info, warn};
use uuid::Uuid;

use crate::architecture::{MediaKey, SourceId};
use crate::radio::stations::{
    parse_stations_file, serialize_stations_file, validate_station_name, validate_station_url,
    CustomStation, StationInputError, MAX_STATIONS, MAX_STATION_NAME_CHARS,
};
use crate::source_registry::SourceRegistry;

use super::persistence::{read_settings_file, write_atomic, SetAsideFile, SettingsRead};

/// Window action that opens the Add Station dialog.
pub(super) const ADD_ACTION: &str = "radio-add-station";
/// Window action that opens the Edit Station dialog for one station id.
pub(super) const EDIT_ACTION: &str = "radio-edit-station";
/// Window action that asks to remove a list of station ids.
pub(super) const REMOVE_ACTION: &str = "radio-remove-stations";

const SAVE_RESPONSE: &str = "save";
const CANCEL_RESPONSE: &str = "cancel";

// ── Persistence ─────────────────────────────────────────────────────

/// Path to `radio_stations.json`: `<data_dir>/tributary/radio_stations.json`.
fn stations_json_path() -> Option<PathBuf> {
    crate::paths::data_dir().map(|dir| dir.join("tributary").join("radio_stations.json"))
}

/// Load the saved stations, also reporting where an unreadable file was
/// moved aside so the next save cannot overwrite it.
pub(super) fn load_saved_stations() -> (Vec<CustomStation>, Option<SetAsideFile>) {
    stations_json_path().map_or_else(|| (Vec::new(), None), |path| load_stations_from(&path))
}

fn load_stations_from(path: &Path) -> (Vec<CustomStation>, Option<SetAsideFile>) {
    match read_settings_file(path, parse_stations_file) {
        SettingsRead::Parsed((stations, dropped)) => {
            if dropped > 0 {
                warn!(
                    dropped,
                    "Ignored saved radio stations that failed validation"
                );
            }
            if !stations.is_empty() {
                info!(count = stations.len(), "Loaded saved radio stations");
            }
            (stations, None)
        }
        SettingsRead::Missing => (Vec::new(), None),
        SettingsRead::Unreadable { set_aside } => (Vec::new(), set_aside),
    }
}

fn save_stations(stations: &[CustomStation]) -> std::io::Result<()> {
    let path = stations_json_path().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no data directory for radio_stations.json",
        )
    })?;
    save_stations_to(&path, stations)
}

fn save_stations_to(path: &Path, stations: &[CustomStation]) -> std::io::Result<()> {
    write_atomic(path, &serialize_stations_file(stations))
}

// ── List edits ──────────────────────────────────────────────────────

/// Add a new station, or replace the saved station with the same identity.
fn upsert_station(stations: &mut Vec<CustomStation>, station: CustomStation) {
    if let Some(saved) = stations.iter_mut().find(|saved| saved.id == station.id) {
        *saved = station;
    } else if stations.len() < MAX_STATIONS {
        stations.push(station);
    }
}

/// Remove every station named in `ids`, returning the removed stations.
fn remove_stations(stations: &mut Vec<CustomStation>, ids: &[Uuid]) -> Vec<CustomStation> {
    let (removed, kept) = std::mem::take(stations)
        .into_iter()
        .partition(|station| ids.contains(&station.id));
    *stations = kept;
    removed
}

/// The media identities a queue may hold for these stations.
fn station_media_keys(stations: &[CustomStation]) -> Vec<MediaKey> {
    stations
        .iter()
        .map(|station| MediaKey::new(SourceId::radio_browser(), station.track_id()))
        .collect()
}

/// Station ids carried by a `REMOVE_ACTION` parameter; anything that is not
/// a station identity is ignored.
fn ids_from_parameter(parameter: Option<&glib::Variant>) -> Vec<Uuid> {
    parameter
        .and_then(|value| value.get::<Vec<String>>())
        .unwrap_or_default()
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .filter(|id| !id.is_nil())
        .collect()
}

// ── Dialogs ─────────────────────────────────────────────────────────

/// The localized reason a station form cannot be saved.
fn input_error_message(error: StationInputError, locale: &str) -> String {
    match error {
        StationInputError::Name => rust_i18n::t!(
            "radio_stations.name_invalid",
            locale = locale,
            count = MAX_STATION_NAME_CHARS
        ),
        StationInputError::Url => rust_i18n::t!("radio_stations.url_invalid", locale = locale),
    }
    .into_owned()
}

/// Validate the form as typed: the name first, then the URL.
fn validate_form(name: &str, url: &str) -> Result<(), StationInputError> {
    validate_station_name(name)?;
    validate_station_url(url)?;
    Ok(())
}

/// The Add or Edit Station dialog and the widgets its tests drive.
// The form widgets are read only by the GTK widget tests, which do not run
// on macOS.
#[cfg_attr(any(not(test), target_os = "macos"), allow(dead_code))]
struct StationDialog {
    dialog: adw::AlertDialog,
    name_entry: gtk::Entry,
    url_entry: gtk::Entry,
    error_label: gtk::Label,
}

/// Build, without presenting, the dialog that adds a station or, given
/// `existing`, edits it in place. Save stays disabled until both fields are
/// valid, and an inline reason appears once the user has typed. `on_save`
/// receives the validated station; for an edit it keeps the station's
/// identity.
fn station_dialog(
    existing: Option<&CustomStation>,
    on_save: impl Fn(CustomStation) + 'static,
) -> StationDialog {
    let (heading, save_label) = if existing.is_some() {
        (
            rust_i18n::t!("radio_stations.edit_heading"),
            rust_i18n::t!("dialogs.save"),
        )
    } else {
        (
            rust_i18n::t!("radio_stations.add_heading"),
            rust_i18n::t!("dialogs.add"),
        )
    };
    let dialog = adw::AlertDialog::builder()
        .heading(heading.as_ref())
        .body(rust_i18n::t!("radio_stations.dialog_body").as_ref())
        .close_response(CANCEL_RESPONSE)
        .default_response(SAVE_RESPONSE)
        .build();
    dialog.add_response(CANCEL_RESPONSE, rust_i18n::t!("dialogs.cancel").as_ref());
    dialog.add_response(SAVE_RESPONSE, save_label.as_ref());
    dialog.set_response_appearance(SAVE_RESPONSE, adw::ResponseAppearance::Suggested);

    let name_entry = gtk::Entry::builder()
        .placeholder_text(rust_i18n::t!("radio_stations.name_placeholder").as_ref())
        .max_length(i32::try_from(MAX_STATION_NAME_CHARS).unwrap_or(i32::MAX))
        .activates_default(true)
        .build();
    name_entry.update_property(&[gtk::accessible::Property::Label(
        rust_i18n::t!("radio_stations.name_placeholder").as_ref(),
    )]);
    let url_entry = gtk::Entry::builder()
        .placeholder_text(rust_i18n::t!("radio_stations.url_placeholder").as_ref())
        .input_purpose(gtk::InputPurpose::Url)
        .activates_default(true)
        .build();
    url_entry.update_property(&[gtk::accessible::Property::Label(
        rust_i18n::t!("radio_stations.url_placeholder").as_ref(),
    )]);
    if let Some(station) = existing {
        name_entry.set_text(&station.name);
        url_entry.set_text(&station.url);
    }
    let error_label = gtk::Label::builder()
        .css_classes(["error"])
        .halign(gtk::Align::Start)
        .wrap(true)
        .xalign(0.0)
        .visible(false)
        .build();
    error_label.set_accessible_role(gtk::AccessibleRole::Alert);

    let fields = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(8)
        .margin_top(8)
        .build();
    fields.append(&name_entry);
    fields.append(&url_entry);
    fields.append(&error_label);
    dialog.set_extra_child(Some(&fields));

    let refresh = {
        let dialog = dialog.downgrade();
        let name_entry = name_entry.downgrade();
        let url_entry = url_entry.downgrade();
        let error_label = error_label.downgrade();
        Rc::new(move |edited: bool| {
            let (Some(dialog), Some(name_entry), Some(url_entry), Some(error_label)) = (
                dialog.upgrade(),
                name_entry.upgrade(),
                url_entry.upgrade(),
                error_label.upgrade(),
            ) else {
                return;
            };
            let validity = validate_form(&name_entry.text(), &url_entry.text());
            dialog.set_response_enabled(SAVE_RESPONSE, validity.is_ok());
            let message = validity
                .err()
                .filter(|_| edited)
                .map(|error| input_error_message(error, &rust_i18n::locale()));
            error_label.set_label(message.as_deref().unwrap_or_default());
            error_label.set_visible(message.is_some());
        })
    };
    refresh(false);
    {
        let refresh = Rc::clone(&refresh);
        name_entry.connect_changed(move |_| refresh(true));
    }
    url_entry.connect_changed(move |_| refresh(true));

    let existing = existing.cloned();
    let name_for_save = name_entry.clone();
    let url_for_save = url_entry.clone();
    dialog.connect_response(None, move |_, response| {
        if response != SAVE_RESPONSE {
            return;
        }
        let (name, url) = (name_for_save.text(), url_for_save.text());
        let station = match &existing {
            Some(station) => station.edited(&name, &url),
            None => CustomStation::new(&name, &url),
        };
        // Save is disabled while the form is invalid; a submission that
        // still fails validation changes nothing.
        if let Ok(station) = station {
            on_save(station);
        }
    });

    StationDialog {
        dialog,
        name_entry,
        url_entry,
        error_label,
    }
}

/// Confirmation before removing `stations` from My Stations.
fn remove_confirmation(
    stations: &[CustomStation],
    on_confirm: impl FnOnce() + 'static,
) -> adw::AlertDialog {
    match stations {
        [station] => super::confirm_dialog::remove_station(&station.name, on_confirm),
        _ => super::confirm_dialog::remove_stations(on_confirm),
    }
}

// ── Window actions ──────────────────────────────────────────────────

/// Stops and clears playback whose queue holds one of these identities.
pub(super) type StationPlaybackInvalidator = Rc<dyn Fn(&[MediaKey])>;

/// What the station actions need from the window.
pub(super) struct StationActionContext {
    pub window: adw::ApplicationWindow,
    pub registry: SourceRegistry,
    pub toasts: adw::ToastOverlay,
    /// Stop and clear playback whose queue holds one of these identities,
    /// exactly as removing a server stops playback it owns.
    pub stop_playback: StationPlaybackInvalidator,
}

struct StationActions {
    window: glib::WeakRef<adw::ApplicationWindow>,
    registry: SourceRegistry,
    toasts: glib::WeakRef<adw::ToastOverlay>,
    stop_playback: StationPlaybackInvalidator,
}

impl StationActions {
    fn toast(&self, message: &str) {
        if let Some(toasts) = self.toasts.upgrade() {
            toasts.add_toast(
                adw::Toast::builder()
                    .title(message)
                    .use_markup(false)
                    .build(),
            );
        }
    }

    fn present(&self, dialog: &adw::AlertDialog) {
        if let Some(window) = self.window.upgrade() {
            dialog.present(Some(&window));
        }
    }

    /// Apply `edit` to the current list, save it, and publish it.
    ///
    /// Nothing is published unless the save succeeds, so the list on screen
    /// is always the one a restart loads. `before_publish` runs only after a
    /// successful save, just before the new list is published.
    fn commit(&self, edit: impl FnOnce(&mut Vec<CustomStation>), before_publish: impl FnOnce()) {
        let mut stations = self.registry.custom_stations().to_vec();
        edit(&mut stations);
        if let Err(error) = save_stations(&stations) {
            warn!(%error, "Could not save radio stations");
            self.toast(&rust_i18n::t!("radio_stations.save_failed"));
            return;
        }
        before_publish();
        if self.registry.replace_custom_stations(stations).is_none() {
            tracing::debug!("My Stations refresh was not admitted");
        }
    }

    fn show_add(self: &Rc<Self>) {
        if self.registry.custom_stations().len() >= MAX_STATIONS {
            self.toast(&rust_i18n::t!("radio_stations.limit_reached"));
            return;
        }
        let actions = Rc::clone(self);
        let dialog = station_dialog(None, move |station| {
            actions.commit(|stations| upsert_station(stations, station), || {});
        });
        self.present(&dialog.dialog);
    }

    fn show_edit(self: &Rc<Self>, id: Uuid) {
        let Some(station) = self
            .registry
            .custom_stations()
            .iter()
            .find(|station| station.id == id)
            .cloned()
        else {
            return;
        };
        let actions = Rc::clone(self);
        let dialog = station_dialog(Some(&station), move |edited| {
            actions.commit(
                |stations| {
                    // An edit never resurrects a station removed meanwhile.
                    if stations.iter().any(|saved| saved.id == edited.id) {
                        upsert_station(stations, edited);
                    }
                },
                || {},
            );
        });
        self.present(&dialog.dialog);
    }

    fn confirm_remove(self: &Rc<Self>, ids: Vec<Uuid>) {
        let stations: Vec<_> = self
            .registry
            .custom_stations()
            .iter()
            .filter(|station| ids.contains(&station.id))
            .cloned()
            .collect();
        if stations.is_empty() {
            return;
        }
        let actions = Rc::clone(self);
        let media_keys = station_media_keys(&stations);
        let dialog = remove_confirmation(&stations, move || {
            // Playback stops only once the removal is saved: a failed save
            // leaves both the station and what is playing as they were.
            let stop_playback = Rc::clone(&actions.stop_playback);
            actions.commit(
                |saved| {
                    remove_stations(saved, &ids);
                },
                move || stop_playback(&media_keys),
            );
        });
        self.present(&dialog);
    }
}

/// Install the Add, Edit, and Remove station actions on the window.
pub(super) fn install_station_actions(context: StationActionContext) {
    let StationActionContext {
        window,
        registry,
        toasts,
        stop_playback,
    } = context;
    let actions = Rc::new(StationActions {
        window: window.downgrade(),
        registry,
        toasts: toasts.downgrade(),
        stop_playback,
    });

    let add = gio::SimpleAction::new(ADD_ACTION, None);
    {
        let actions = Rc::clone(&actions);
        add.connect_activate(move |_, _| actions.show_add());
    }
    window.add_action(&add);

    let edit = gio::SimpleAction::new(EDIT_ACTION, Some(glib::VariantTy::STRING));
    {
        let actions = Rc::clone(&actions);
        edit.connect_activate(move |_, parameter| {
            if let Some(id) = parameter
                .and_then(|value| value.str())
                .and_then(|id| Uuid::parse_str(id).ok())
            {
                actions.show_edit(id);
            }
        });
    }
    window.add_action(&edit);

    let remove = gio::SimpleAction::new(REMOVE_ACTION, Some(glib::VariantTy::STRING_ARRAY));
    remove.connect_activate(move |_, parameter| {
        let ids = ids_from_parameter(parameter);
        if !ids.is_empty() {
            actions.confirm_remove(ids);
        }
    });
    window.add_action(&remove);
}

#[cfg(test)]
mod tests {
    use glib::variant::ToVariant;

    use super::*;

    fn station(name: &str) -> CustomStation {
        CustomStation::new(
            name,
            &format!("https://{}.example/live", name.to_lowercase()),
        )
        .unwrap()
    }

    #[test]
    fn saved_stations_round_trip_through_the_file() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("tributary").join("radio_stations.json");
        assert_eq!(load_stations_from(&path), (Vec::new(), None));

        let stations = vec![station("One"), station("Two")];
        save_stations_to(&path, &stations).expect("save");
        assert_eq!(load_stations_from(&path), (stations, None));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "the station file is private to the user");
        }
    }

    #[test]
    fn an_unreadable_file_is_set_aside_and_invalid_entries_are_dropped() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("radio_stations.json");
        std::fs::write(&path, "{ not json").unwrap();
        let (stations, set_aside) = load_stations_from(&path);
        assert!(stations.is_empty());
        let set_aside = set_aside.expect("the unreadable file was moved aside");
        assert_eq!(set_aside.original, path);
        assert!(set_aside.copy.exists());
        assert!(!path.exists());

        let good = station("Good");
        let raw = serde_json::json!({
            "version": 1,
            "stations": [
                good,
                {"id": Uuid::new_v4(), "name": "Bad", "url": "file:///etc/passwd"}
            ]
        });
        std::fs::write(&path, raw.to_string()).unwrap();
        assert_eq!(load_stations_from(&path), (vec![good], None));
    }

    #[test]
    fn list_edits_keep_order_identity_and_the_cap() {
        let (one, two) = (station("One"), station("Two"));
        let mut stations = vec![one.clone()];
        upsert_station(&mut stations, two.clone());
        let renamed = one.edited("Uno", "https://uno.example/").unwrap();
        upsert_station(&mut stations, renamed.clone());
        assert_eq!(stations, [renamed.clone(), two.clone()]);

        let removed = remove_stations(&mut stations, &[two.id, Uuid::new_v4()]);
        assert_eq!(removed, [two]);
        assert_eq!(stations, [renamed]);

        let mut full: Vec<_> = (0..MAX_STATIONS)
            .map(|i| station(&format!("S{i}")))
            .collect();
        upsert_station(&mut full, station("Extra"));
        assert_eq!(full.len(), MAX_STATIONS);
    }

    #[test]
    fn removal_targets_only_station_identities() {
        let stations = vec![station("One")];
        assert_eq!(
            station_media_keys(&stations),
            [MediaKey::new(
                SourceId::radio_browser(),
                stations[0].track_id()
            )]
        );
        let id = Uuid::new_v4();
        let parameter = vec![
            id.to_string(),
            "not-a-uuid".to_string(),
            Uuid::nil().to_string(),
        ]
        .to_variant();
        assert_eq!(ids_from_parameter(Some(&parameter)), [id]);
        assert!(ids_from_parameter(Some(&"one".to_variant())).is_empty());
        assert!(ids_from_parameter(None).is_empty());
    }

    #[test]
    fn form_errors_name_the_first_invalid_field_in_every_locale() {
        assert_eq!(validate_form("", "nope"), Err(StationInputError::Name));
        assert_eq!(validate_form("Ok", "nope"), Err(StationInputError::Url));
        assert_eq!(validate_form("Ok", "https://ok.example/"), Ok(()));
        for locale in rust_i18n::available_locales!() {
            let locale: &str = locale.as_ref();
            let name = input_error_message(StationInputError::Name, locale);
            assert!(
                name.contains(&MAX_STATION_NAME_CHARS.to_string()),
                "{locale}"
            );
            assert!(!name.contains("%{"), "{locale}");
            assert!(!input_error_message(StationInputError::Url, locale).is_empty());
        }
    }
}

/// GTK-touching contracts folded into the crate's single consolidated
/// GTK-initializing test (browser.rs `gtk_widget_contracts_hold_on_one_session`);
/// see `ui::widget_test_session`. Mirrors the caller's macOS gate so these
/// helpers are never dead code there.
#[cfg(all(test, not(target_os = "macos")))]
pub mod widget_tests {
    use std::cell::RefCell;

    use super::*;

    fn saved_by(
        build: impl FnOnce(Box<dyn Fn(CustomStation)>) -> StationDialog,
    ) -> (StationDialog, Rc<RefCell<Vec<CustomStation>>>) {
        let saved = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&saved);
        let dialog = build(Box::new(move |station| sink.borrow_mut().push(station)));
        (dialog, saved)
    }

    /// Add is offered only for a valid name and URL; an untouched form shows
    /// no error, a bad URL explains itself, and nothing is saved until Add.
    pub fn adding_a_station_waits_for_a_valid_name_and_url() {
        let (form, saved) = saved_by(|on_save| station_dialog(None, on_save));
        assert_eq!(
            form.dialog.default_response().as_deref(),
            Some(SAVE_RESPONSE)
        );
        assert_eq!(form.dialog.close_response(), CANCEL_RESPONSE);
        assert!(!form.dialog.is_response_enabled(SAVE_RESPONSE));
        assert!(!form.error_label.is_visible());

        form.name_entry.set_text("  Night Owl  ");
        form.url_entry.set_text("file:///etc/passwd.pls");
        assert!(!form.dialog.is_response_enabled(SAVE_RESPONSE));
        assert!(form.error_label.is_visible());
        assert_eq!(
            form.error_label.label(),
            input_error_message(StationInputError::Url, &rust_i18n::locale())
        );

        form.url_entry.set_text(" https://owl.example/listen.pls ");
        assert!(form.dialog.is_response_enabled(SAVE_RESPONSE));
        assert!(!form.error_label.is_visible());

        form.dialog
            .emit_by_name::<()>("response", &[&CANCEL_RESPONSE]);
        assert!(saved.borrow().is_empty(), "cancel saves nothing");
        form.dialog
            .emit_by_name::<()>("response", &[&SAVE_RESPONSE]);
        let saved = saved.borrow();
        let [station] = saved.as_slice() else {
            panic!("one station saved");
        };
        assert_eq!(station.name, "Night Owl");
        assert_eq!(station.url, "https://owl.example/listen.pls");
    }

    /// Editing starts from the saved values and keeps the station identity.
    pub fn editing_a_station_keeps_its_identity() {
        let original = CustomStation::new("Owl", "https://owl.example/").unwrap();
        let (form, saved) = saved_by(|on_save| station_dialog(Some(&original), on_save));
        assert_eq!(form.name_entry.text(), "Owl");
        assert_eq!(form.url_entry.text(), "https://owl.example/");
        assert!(form.dialog.is_response_enabled(SAVE_RESPONSE));

        form.name_entry.set_text("");
        assert!(!form.dialog.is_response_enabled(SAVE_RESPONSE));
        form.dialog
            .emit_by_name::<()>("response", &[&SAVE_RESPONSE]);
        assert!(saved.borrow().is_empty(), "an invalid form saves nothing");

        form.name_entry.set_text("Night Owl");
        form.dialog
            .emit_by_name::<()>("response", &[&SAVE_RESPONSE]);
        let saved = saved.borrow();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, original.id);
        assert_eq!(saved[0].name, "Night Owl");
    }

    /// Removing one or several stations waits for the destructive response.
    pub fn removing_stations_waits_for_confirmation() {
        let one = CustomStation::new("Owl", "https://owl.example/").unwrap();
        let two = CustomStation::new("Lark", "https://lark.example/").unwrap();
        for stations in [vec![one.clone()], vec![one.clone(), two.clone()]] {
            let removed = Rc::new(std::cell::Cell::new(0));
            let counter = Rc::clone(&removed);
            let dialog = remove_confirmation(&stations, move || counter.set(counter.get() + 1));
            assert_eq!(dialog.default_response().as_deref(), Some("cancel"));
            dialog.emit_by_name::<()>("response", &[&"cancel"]);
            assert_eq!(removed.get(), 0);
            dialog.emit_by_name::<()>("response", &[&"confirm"]);
            assert_eq!(removed.get(), 1);
            if stations.len() == 1 {
                assert!(dialog.body().contains("Owl"));
            }
        }
    }
}
