//! Two-line rows inside the existing `ColumnView`.
//!
//! Title gets a factory that adds "artist · album" below it, Time stays, and
//! the other columns hide. The model, sorter, selection, activation, context
//! menu, and drag source are all untouched, because the view is the same.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;

use super::TrackMenuSlot;
use crate::ui::objects::{PlaylistOccurrenceState, TrackObject};
use crate::ui::preferences::{self, AppConfig};
use crate::ui::radio;
use crate::ui::tracklist::ColumnWidths;

/// Columns that stay. Title carries the second line.
const COMPACT_COLUMNS: [&str; 2] = ["Title", "Time"];

pub(super) struct CompactColumns {
    column_view: gtk::ColumnView,
    title: gtk::ColumnViewColumn,
    wide_factory: Option<gtk::ListItemFactory>,
    /// Holds the wide layout's widths while Title takes its text's.
    widths: ColumnWidths,
    compact_factory: gtk::SignalListItemFactory,
    app_config: Rc<RefCell<AppConfig>>,
    active_source_key: Rc<RefCell<String>>,
    enabled: Cell<bool>,
    applying: Cell<bool>,
}

impl CompactColumns {
    pub(super) fn new(
        column_view: &gtk::ColumnView,
        widths: &ColumnWidths,
        app_config: &Rc<RefCell<AppConfig>>,
        active_source_key: &Rc<RefCell<String>>,
        track_menu: &TrackMenuSlot,
    ) -> Rc<Self> {
        let title = columns(column_view)
            .find(|column| column.id().as_deref() == Some("Title"))
            .expect("the tracklist has a Title column");
        let this = Rc::new(Self {
            column_view: column_view.clone(),
            wide_factory: title.factory(),
            widths: widths.clone(),
            title,
            compact_factory: two_line_factory(column_view, track_menu),
            app_config: Rc::clone(app_config),
            active_source_key: Rc::clone(active_source_key),
            enabled: Cell::new(false),
            applying: Cell::new(false),
        });
        for column in columns(column_view) {
            // Source switches and Preferences show columns by the saved
            // configuration; hide the extra ones again afterwards.
            let weak = Rc::downgrade(&this);
            column.connect_visible_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    if this.enabled.get() && !this.applying.get() {
                        this.hide_extra_columns();
                    }
                }
            });
        }
        this
    }

    pub(super) fn set_enabled(&self, enabled: bool) {
        if self.enabled.replace(enabled) == enabled {
            return;
        }
        if enabled {
            self.widths.set_compact(true);
            self.widths.quietly(|| self.title.set_fixed_width(-1));
            self.title.set_factory(Some(&self.compact_factory));
            self.hide_extra_columns();
        } else {
            self.title.set_factory(self.wide_factory.as_ref());
            // Title and any column dragged meanwhile get their widths back.
            self.widths.set_compact(false);
            let radio = radio::radio_view_origin(&self.active_source_key.borrow()).is_some();
            radio::apply_radio_columns(&self.column_view, radio);
            if !radio {
                preferences::apply_column_visibility(
                    &self.column_view,
                    &self.app_config.borrow().visible_columns,
                );
            }
        }
    }

    fn hide_extra_columns(&self) {
        self.applying.set(true);
        // Stations have no length, so Time would be a column of 0:00.
        let radio = radio::radio_view_origin(&self.active_source_key.borrow()).is_some();
        for column in columns(&self.column_view) {
            if let Some(id) = column.id() {
                column.set_visible(
                    COMPACT_COLUMNS.contains(&id.as_str()) && !(radio && id == "Time"),
                );
            }
        }
        self.applying.set(false);
    }
}

fn columns(view: &gtk::ColumnView) -> impl Iterator<Item = gtk::ColumnViewColumn> {
    let columns = view.columns();
    (0..columns.n_items()).filter_map(move |index| columns.item(index).and_downcast())
}

fn two_line_factory(
    column_view: &gtk::ColumnView,
    track_menu: &TrackMenuSlot,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let (column_view, track_menu) = (column_view.downgrade(), Rc::clone(track_menu));
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        let lines = TrackLines::new();
        add_to_row(
            &lines.root,
            [
                play_on_tap(item, &column_view).upcast(),
                open_menu_on_long_press(item, &column_view, &track_menu).upcast(),
            ],
        );
        item.set_child(Some(&lines.root));
        crate::ui::playing_row::style_playing_cell(item, &lines.title);
    });
    factory.connect_bind(|_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().expect("ListItem");
        if let (Some(track), Some(lines)) = (
            item.item().and_downcast::<TrackObject>(),
            item.child().and_then(|child| TrackLines::from_root(&child)),
        ) {
            lines.show(&track);
        }
    });
    factory
}

/// Attach `gestures` to the row `cell` is in, for as long as it's there. On
/// the cell they would miss the row's padding and the Time column.
fn add_to_row(cell: &gtk::Box, gestures: [gtk::Gesture; 2]) {
    let added = gestures.clone();
    cell.connect_realize(move |cell| {
        let row = cell.parent().and_then(|column| column.parent());
        for gesture in &added {
            if let Some(row) = row.as_ref().filter(|_| gesture.widget().is_none()) {
                row.add_controller(gesture.clone());
            }
        }
    });
    cell.connect_unrealize(move |_| {
        for gesture in &gestures {
            if let Some(row) = gesture.widget() {
                row.remove_controller(gesture);
            }
        }
    });
}

/// Play a track on one tap. A mouse still takes a double-click, as in the
/// full layout: `single-click-activate` would also select on hover.
fn play_on_tap(
    item: &gtk::ListItem,
    column_view: &gtk::glib::WeakRef<gtk::ColumnView>,
) -> gtk::GestureClick {
    let tap = gtk::GestureClick::builder().touch_only(true).build();
    let (view, item) = (column_view.clone(), item.downgrade());
    tap.connect_released(move |gesture, n_press, _, _| {
        // Keep the list's own gesture from counting this towards a double tap,
        // which would start the track again.
        gesture.set_state(gtk::EventSequenceState::Claimed);
        // A quick second tap is a double tap, and the first one played.
        if n_press != 1 {
            return;
        }
        let (Some(view), Some(item)) = (view.upgrade(), item.upgrade()) else {
            return;
        };
        let position = item.position();
        if let Some(selection) = view.model() {
            selection.select_item(position, true);
        }
        view.emit_by_name::<()>("activate", &[&position]);
    });
    tap
}

/// Open the context menu for the row under a long press. If the row is part of
/// the selection, the menu is for the whole selection, as with a right-click.
fn open_menu_on_long_press(
    item: &gtk::ListItem,
    column_view: &gtk::glib::WeakRef<gtk::ColumnView>,
    track_menu: &TrackMenuSlot,
) -> gtk::GestureLongPress {
    let press = gtk::GestureLongPress::builder().touch_only(true).build();
    let (view, item, menu) = (column_view.clone(), item.downgrade(), Rc::clone(track_menu));
    press.connect_pressed(move |gesture, x, y| {
        let (Some(view), Some(item), Some(row)) =
            (view.upgrade(), item.upgrade(), gesture.widget())
        else {
            return;
        };
        // Lifting the finger must not play the track as well.
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let Some(selection) = view.model() else {
            return;
        };
        if !selection.is_selected(item.position()) {
            selection.select_item(item.position(), true);
        }
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let point = row.compute_point(&view, &point).unwrap_or(point);
        let popup = menu.borrow().clone();
        if let Some(popup) = popup {
            popup(
                &view,
                Some(gtk::gdk::Rectangle::new(
                    point.x() as i32,
                    point.y() as i32,
                    1,
                    1,
                )),
            );
        }
    });
    press
}

/// A track's title over its artist and album (for a station, its country and
/// state, which radio mode keeps in the same fields).
struct TrackLines {
    root: gtk::Box,
    title: gtk::Label,
    subtitle: gtk::Label,
}

impl TrackLines {
    fn new() -> Self {
        let label = |classes: &'static [&'static str]| {
            gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .single_line_mode(true)
                .css_classes(classes)
                .build()
        };
        let (title, subtitle) = (label(&[]), label(&["dim-label", "caption"]));
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .margin_start(6)
            .margin_end(6)
            .margin_top(5)
            .margin_bottom(5)
            .hexpand(true)
            .valign(gtk::Align::Center)
            .build();
        root.append(&title);
        root.append(&subtitle);
        Self {
            root,
            title,
            subtitle,
        }
    }

    fn from_root(root: &gtk::Widget) -> Option<Self> {
        let root = root.clone().downcast::<gtk::Box>().ok()?;
        Some(Self {
            title: root.first_child().and_downcast()?,
            subtitle: root.last_child().and_downcast()?,
            root,
        })
    }

    fn show(&self, track: &TrackObject) {
        self.title.set_text(&track.title());
        // The wide columns dim playlist entries that can't be played.
        let unavailable = matches!(
            track
                .playlist_occurrence_binding()
                .map(|binding| binding.state()),
            Some(PlaylistOccurrenceState::Unavailable(_))
        );
        if unavailable {
            self.title.add_css_class("dim-label");
        } else {
            self.title.remove_css_class("dim-label");
        }
        let parts = [track.artist(), track.album()];
        let parts: Vec<&str> = parts
            .iter()
            .map(String::as_str)
            .filter(|part| !part.is_empty())
            .collect();
        self.subtitle.set_text(&parts.join(" · "));
    }
}
