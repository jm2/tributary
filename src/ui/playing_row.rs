//! The track list's mark on the playing row (#434).
//!
//! The row's [`TrackObject`] says whether it is playing, in its `now-playing`
//! property, and every cell follows the property of the row it shows. A
//! change therefore repaints only the cells of the one or two rows it
//! concerns, and a cell recycled for another row shows that row's state.
//!
//! [`PlayingRow`] decides which row is playing, with the identity Jump to
//! Playing Track uses. It decides again only when the track or the playback
//! state changes, or when the list does (a sort, a filter, another source),
//! never on a position tick.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use super::objects::{NowPlaying, TrackObject};
use super::playback::PlaybackSession;
use crate::audio::PlayerState;

/// The style class of the playing row's text (see `style.css`).
const PLAYING_ROW_CLASS: &str = "playing-row";

/// The style class of the marker icon (see `style.css`).
const MARKER_CLASS: &str = "playing-marker";

/// The marker column's width: a symbolic icon and the cell's padding.
pub(super) const MARKER_COLUMN_WIDTH: i32 = 28;

/// Keeps the playing row marked in the track list.
pub struct PlayingRow {
    session: Rc<RefCell<PlaybackSession>>,
    model: gio::ListModel,
    active_source_key: Rc<RefCell<String>>,
    /// The marked row, while the list shows the playing item.
    marked: glib::WeakRef<TrackObject>,
    /// The output's state, as the mark shows it: `Idle` once it stopped.
    state: Cell<NowPlaying>,
    refresh_queued: Cell<bool>,
}

impl PlayingRow {
    /// Mark the row of `session`'s current item in `model`, the track list's
    /// sorted rows, while `active_source_key` names the source on show.
    pub fn new(
        session: Rc<RefCell<PlaybackSession>>,
        model: &impl IsA<gio::ListModel>,
        active_source_key: Rc<RefCell<String>>,
    ) -> Rc<Self> {
        let this = Rc::new(Self {
            session,
            model: model.clone().upcast(),
            active_source_key,
            marked: glib::WeakRef::new(),
            state: Cell::new(NowPlaying::Idle),
            refresh_queued: Cell::new(false),
        });
        // A sort, a filter, or another source's rows may move the playing
        // item to another row object, or out of the list.
        let weak = Rc::downgrade(&this);
        this.model.connect_items_changed(move |_, _, _, _| {
            if let Some(this) = weak.upgrade() {
                this.schedule_refresh();
            }
        });
        this
    }

    /// The queue moved to another item, which plays until the output says
    /// otherwise. Marks its row, and returns the row's position when the list
    /// shows it.
    pub fn track_changed(&self) -> Option<u32> {
        self.state.set(NowPlaying::Playing);
        self.refresh()
    }

    /// Follow the output: a play icon while it plays, a pause icon while it
    /// is paused, and no mark once it stops. Buffering keeps the mark.
    pub fn show_state(&self, state: PlayerState) {
        let state = match state {
            PlayerState::Playing => NowPlaying::Playing,
            PlayerState::Paused => NowPlaying::Paused,
            PlayerState::Stopped => NowPlaying::Idle,
            PlayerState::Buffering => return,
        };
        if self.state.replace(state) != state {
            if let Some(row) = self.marked.upgrade() {
                row.set_now_playing(state);
            }
        }
    }

    /// Playback ended: no row is playing.
    pub fn clear(&self) {
        self.state.set(NowPlaying::Idle);
        self.mark(None);
    }

    /// Mark the playing item's row, and return its position.
    fn refresh(&self) -> Option<u32> {
        let position = super::playback::playing_row_position(
            &self.session,
            &self.model,
            &self.active_source_key.borrow(),
        );
        let row = position
            .and_then(|position| self.model.item(position))
            .and_downcast::<TrackObject>();
        self.mark(row.as_ref());
        position
    }

    fn mark(&self, row: Option<&TrackObject>) {
        let marked = self.marked.upgrade();
        if marked.as_ref() != row {
            if let Some(marked) = marked {
                marked.set_now_playing(NowPlaying::Idle);
            }
            self.marked.set(row);
        }
        if let Some(row) = row {
            row.set_now_playing(self.state.get());
        }
    }

    /// Refresh once the list has settled: a burst of changes costs one pass.
    fn schedule_refresh(self: &Rc<Self>) {
        if self.refresh_queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(this) = weak.upgrade() {
                this.refresh_queued.set(false);
                this.refresh();
            }
        });
    }
}

/// Add the marker column, first: a narrow untitled column that shows a play
/// or pause icon in the playing row.
///
/// Having no ID, it is left alone by the column preferences, their
/// persistence, radio mode, and the narrow layouts, so the mark shows with
/// any set of columns. It stays first when the user reorders the columns.
pub(super) fn add_marker_column(column_view: &gtk::ColumnView) {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, cell| {
        let cell = cell
            .downcast_ref::<gtk::ColumnViewCell>()
            .expect("ColumnViewCell");
        let icon = gtk::Image::builder().css_classes([MARKER_CLASS]).build();
        // The row's accessible description says it in words.
        icon.set_accessible_role(gtk::AccessibleRole::Presentation);
        cell.set_focusable(false);
        cell.set_child(Some(&icon));
        let icon = icon.downgrade();
        follow_row(cell, move |state| {
            if let Some(icon) = icon.upgrade() {
                match marker_icon(state) {
                    Some(name) => icon.set_icon_name(Some(name)),
                    None => icon.clear(),
                }
            }
        });
    });
    let column = gtk::ColumnViewColumn::builder()
        .title("")
        .factory(&factory)
        .resizable(false)
        .fixed_width(MARKER_COLUMN_WIDTH)
        .build();
    column_view.insert_column(0, &column);
    keep_first(column_view, &column);
}

/// Give the playing row an accessible description: "Playing" or "Paused".
pub(super) fn describe_playing_row(column_view: &gtk::ColumnView) {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, row| {
        let row = row
            .downcast_ref::<gtk::ColumnViewRow>()
            .expect("ColumnViewRow");
        let target = row.downgrade();
        follow_row(row, move |state| {
            if let Some(row) = target.upgrade() {
                row.set_accessible_description(&accessible_description(
                    state,
                    &rust_i18n::locale(),
                ));
            }
        });
    });
    column_view.set_row_factory(Some(&factory));
}

/// Style `widget`, the content of `cell`, as the playing row's text while
/// `cell` shows the playing row.
pub(super) fn style_playing_cell(cell: &gtk::ListItem, widget: &impl IsA<gtk::Widget>) {
    let widget = widget.as_ref().downgrade();
    follow_row(cell, move |state| {
        if let Some(widget) = widget.upgrade() {
            if state == NowPlaying::Idle {
                widget.remove_css_class(PLAYING_ROW_CLASS);
            } else {
                widget.add_css_class(PLAYING_ROW_CLASS);
            }
        }
    });
}

/// The marker's icon for a row in `state`.
fn marker_icon(state: NowPlaying) -> Option<&'static str> {
    match state {
        NowPlaying::Idle => None,
        NowPlaying::Playing => Some("media-playback-start-symbolic"),
        NowPlaying::Paused => Some("media-playback-pause-symbolic"),
    }
}

/// The accessible description of a row in `state`, in `locale`.
fn accessible_description(state: NowPlaying, locale: &str) -> String {
    match state {
        NowPlaying::Idle => String::new(),
        NowPlaying::Playing => rust_i18n::t!("tracklist.playing", locale = locale).into_owned(),
        NowPlaying::Paused => rust_i18n::t!("tracklist.paused", locale = locale).into_owned(),
    }
}

/// Call `show` with the state of the row `owner` shows (`owner` is a cell's
/// `ListItem` or a `ColumnViewRow`, which both name the row in their `item`
/// property): now, whenever it is bound to another row or unbound, and
/// whenever its row's state changes.
fn follow_row(owner: &impl IsA<glib::Object>, show: impl Fn(NowPlaying) + 'static) {
    let show: Rc<dyn Fn(NowPlaying)> = Rc::new(show);
    show(NowPlaying::Idle);
    let watch = RefCell::new(None::<StateWatch>);
    owner.connect_notify_local(Some("item"), move |owner, _| {
        let row = owner
            .property::<Option<glib::Object>>("item")
            .and_downcast::<TrackObject>();
        // Replacing the watch disconnects it from the row shown before.
        watch.replace(row.as_ref().map(|row| StateWatch::new(row, &show)));
        show(
            row.as_ref()
                .map_or(NowPlaying::Idle, TrackObject::now_playing),
        );
    });
}

/// A connection to one row's `now-playing` notifications, cut when dropped.
struct StateWatch {
    row: glib::WeakRef<TrackObject>,
    handler: Option<glib::SignalHandlerId>,
}

impl StateWatch {
    fn new(row: &TrackObject, show: &Rc<dyn Fn(NowPlaying)>) -> Self {
        let show = Rc::clone(show);
        let handler = row.connect_now_playing_notify(move |row| show(row.now_playing()));
        Self {
            row: row.downgrade(),
            handler: Some(handler),
        }
    }
}

impl Drop for StateWatch {
    fn drop(&mut self) {
        if let (Some(row), Some(handler)) = (self.row.upgrade(), self.handler.take()) {
            row.disconnect(handler);
        }
    }
}

/// Keep `column` first in `column_view`, wherever the user drags the others.
fn keep_first(column_view: &gtk::ColumnView, column: &gtk::ColumnViewColumn) {
    let (view, column) = (column_view.downgrade(), column.downgrade());
    let queued = Rc::new(Cell::new(false));
    column_view
        .columns()
        .connect_items_changed(move |columns, _, _, _| {
            let Some(first) = column.upgrade() else {
                return;
            };
            if columns.item(0).as_ref() == Some(first.upcast_ref()) || queued.replace(true) {
                return;
            }
            // Move it back once GTK has finished changing the list.
            let (view, column, queued) = (view.clone(), column.clone(), Rc::clone(&queued));
            glib::idle_add_local_once(move || {
                queued.set(false);
                let (Some(view), Some(column)) = (view.upgrade(), column.upgrade()) else {
                    return;
                };
                let first = view.columns().item(0);
                if column.column_view().as_ref() == Some(&view)
                    && first.as_ref() != Some(column.upcast_ref())
                {
                    view.remove_column(&column);
                    view.insert_column(0, &column);
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_state_has_its_own_icon_and_words_in_every_locale() {
        assert_eq!(marker_icon(NowPlaying::Idle), None);
        assert_eq!(
            marker_icon(NowPlaying::Playing),
            Some("media-playback-start-symbolic")
        );
        assert_eq!(
            marker_icon(NowPlaying::Paused),
            Some("media-playback-pause-symbolic")
        );
        let english = (
            accessible_description(NowPlaying::Playing, "en"),
            accessible_description(NowPlaying::Paused, "en"),
        );
        assert_eq!(english, ("Playing".to_string(), "Paused".to_string()));
        for locale in rust_i18n::available_locales!() {
            let locale = locale.as_ref();
            let playing = accessible_description(NowPlaying::Playing, locale);
            let paused = accessible_description(NowPlaying::Paused, locale);
            assert!(!playing.is_empty() && !paused.is_empty(), "{locale}");
            assert_ne!(playing, paused, "{locale}");
            assert!(
                !playing.contains("tracklist.") && !paused.contains("tracklist."),
                "{locale} has the words, not the key"
            );
            if locale != "en" {
                assert_ne!((playing, paused), english, "{locale} is translated");
            }
            assert_eq!(accessible_description(NowPlaying::Idle, locale), "");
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
    use std::rc::Rc;

    use gtk::prelude::*;

    use super::{PlayingRow, MARKER_CLASS, PLAYING_ROW_CLASS};
    use crate::audio::PlayerState;
    use crate::ui::library_commands::LibraryCommandAdmission;
    use crate::ui::objects::{NowPlaying, TrackObject};
    use crate::ui::playback::{PlaybackSession, QueueItem, LOCAL_SOURCE_KEY};
    use crate::ui::preferences::{apply_column_order, apply_column_visibility, ALL_COLUMNS};
    use crate::ui::tracklist::build_tracklist;

    const PLAY: &str = "media-playback-start-symbolic";
    const PAUSE: &str = "media-playback-pause-symbolic";
    const ROWS: usize = 200;

    /// What a drawn row shows: its title, its marker icon, and whether its
    /// title is styled as the playing row's.
    #[derive(Debug, PartialEq, Eq)]
    struct Shown {
        title: String,
        icon: Option<String>,
        styled: bool,
    }

    struct List {
        window: gtk::Window,
        column_view: gtk::ColumnView,
        store: gtk::gio::ListStore,
        rows: Vec<TrackObject>,
        /// Every `ColumnViewRow` the list made, to read its description.
        row_items: Rc<RefCell<Vec<gtk::glib::WeakRef<gtk::ColumnViewRow>>>>,
        session: Rc<RefCell<PlaybackSession>>,
        source_key: Rc<RefCell<String>>,
        marker: Rc<PlayingRow>,
    }

    fn row_id(index: usize) -> String {
        format!("t{index:03}")
    }

    fn title(index: usize) -> String {
        format!("Track {index:03}")
    }

    /// The production track list of `ROWS` library tracks, showing Title
    /// only, in a window that shows a few of them.
    fn present_list() -> List {
        let rows: Vec<TrackObject> = (0..ROWS)
            .map(|index| {
                let uri = format!("file:///music/{}.flac", row_id(index));
                let row = TrackObject::new(
                    index as u32 + 1,
                    &title(index),
                    60,
                    "Artist",
                    "Album",
                    "",
                    "",
                    0,
                    "",
                    0,
                    0,
                    0,
                    "",
                    &uri,
                );
                row.set_track_id(&row_id(index));
                row
            })
            .collect();
        let (admission, _commands) = LibraryCommandAdmission::channel();
        let (outer, store, _, column_view, sort_model, _, _) = build_tracklist(&rows, admission);
        apply_column_visibility(&column_view, &["Title".to_string()]);
        let row_items = Rc::new(RefCell::new(Vec::new()));
        {
            let row_items = Rc::clone(&row_items);
            column_view
                .row_factory()
                .and_downcast::<gtk::SignalListItemFactory>()
                .expect("the list describes its rows")
                .connect_setup(move |_, row| {
                    let row = row.downcast_ref::<gtk::ColumnViewRow>().expect("a row");
                    row_items.borrow_mut().push(row.downgrade());
                });
        }
        let window = gtk::Window::builder()
            .default_width(500)
            .default_height(300)
            .child(&outer)
            .build();
        window.present();
        settle(|| column_view.width() > 0, "the list is allocated");
        settle(|| !shown(&column_view).is_empty(), "rows are drawn");
        let session = Rc::new(RefCell::new(PlaybackSession::default()));
        let source_key = Rc::new(RefCell::new(LOCAL_SOURCE_KEY.to_string()));
        let marker = PlayingRow::new(Rc::clone(&session), &sort_model, Rc::clone(&source_key));
        List {
            window,
            column_view,
            store,
            rows,
            row_items,
            session,
            source_key,
            marker,
        }
    }

    fn settle(done: impl Fn() -> bool, what: &str) {
        let context = gtk::glib::MainContext::default();
        for _ in 0..5_000 {
            if done() {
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

    fn descendants(widget: &gtk::Widget, out: &mut Vec<gtk::Widget>) {
        let mut child = widget.first_child();
        while let Some(current) = child {
            out.push(current.clone());
            descendants(&current, out);
            child = current.next_sibling();
        }
    }

    /// The rows the list draws now, in no particular order.
    fn shown(column_view: &gtk::ColumnView) -> Vec<Shown> {
        let mut widgets = Vec::new();
        descendants(column_view.upcast_ref(), &mut widgets);
        widgets
            .iter()
            .filter(|widget| {
                widget.type_().name() == "GtkColumnViewRowWidget"
                    && widget.is_child_visible()
                    && widget.is_mapped()
            })
            .filter_map(|row| {
                let mut cells = Vec::new();
                descendants(row, &mut cells);
                let icon = cells
                    .iter()
                    .find_map(|cell| cell.clone().downcast::<gtk::Image>().ok())
                    .filter(|icon| icon.has_css_class(MARKER_CLASS))?;
                let label = cells
                    .iter()
                    .find_map(|cell| cell.clone().downcast::<gtk::Label>().ok())?;
                Some(Shown {
                    title: label.text().to_string(),
                    icon: icon.icon_name().map(|name| name.to_string()),
                    styled: label.has_css_class(PLAYING_ROW_CLASS),
                })
            })
            .collect()
    }

    /// The drawn rows that show any mark.
    fn marked(column_view: &gtk::ColumnView) -> Vec<Shown> {
        shown(column_view)
            .into_iter()
            .filter(|row| row.icon.is_some() || row.styled)
            .collect()
    }

    fn marked_as(index: usize, icon: &str) -> Vec<Shown> {
        vec![Shown {
            title: title(index),
            icon: Some(icon.to_string()),
            styled: true,
        }]
    }

    /// The accessible descriptions of the rows the list describes.
    fn descriptions(list: &List) -> Vec<(String, String)> {
        list.row_items
            .borrow()
            .iter()
            .filter_map(gtk::glib::WeakRef::upgrade)
            .filter_map(|row| {
                let description = row.accessible_description().to_string();
                let item = row.item().and_downcast::<TrackObject>()?;
                (!description.is_empty()).then(|| (item.title(), description))
            })
            .collect()
    }

    fn play(list: &List, indices: &[usize], current: usize) -> Option<u32> {
        let queue = indices
            .iter()
            .map(|index| QueueItem::listed_for_test(LOCAL_SOURCE_KEY, &row_id(*index)))
            .collect();
        assert!(list.session.borrow_mut().replace_queue(queue, current));
        list.marker.track_changed()
    }

    fn settle_marked(list: &List, expected: &[Shown], what: &str) {
        settle(|| marked(&list.column_view) == expected, what);
        assert_eq!(marked(&list.column_view), expected, "{what}");
    }

    /// The playing row shows a play icon and accent text while it plays, a
    /// pause icon while paused, and nothing once stopped; the mark moves with
    /// the track, follows its row through sorting, filtering, and another
    /// source, and never sticks to a recycled row.
    pub fn the_playing_row_is_marked_and_follows_every_change() {
        let list = present_list();
        let view = &list.column_view;
        assert!(marked(view).is_empty(), "nothing is playing");
        let first_icon = shown(view)
            .first()
            .map(|row| row.icon.clone())
            .expect("rows are drawn");
        assert_eq!(first_icon, None);

        // A track starts: its row is marked, and its position is returned
        // for the scroll.
        assert_eq!(play(&list, &[1, 2], 0), Some(1));
        settle_marked(&list, &marked_as(1, PLAY), "the playing row is marked");
        assert_eq!(list.rows[1].now_playing(), NowPlaying::Playing);
        assert_eq!(
            descriptions(&list),
            [(title(1), "Playing".to_string())],
            "assistive technology hears it too"
        );

        // The next track: the mark moves.
        assert_eq!(play(&list, &[1, 2], 1), Some(2));
        settle_marked(&list, &marked_as(2, PLAY), "the mark moves on");
        assert_eq!(list.rows[1].now_playing(), NowPlaying::Idle);

        // Pause, Buffering, Stop, and Play again.
        list.marker.show_state(PlayerState::Paused);
        settle_marked(&list, &marked_as(2, PAUSE), "paused");
        assert_eq!(descriptions(&list), [(title(2), "Paused".to_string())]);
        list.marker.show_state(PlayerState::Buffering);
        settle_marked(&list, &marked_as(2, PAUSE), "buffering keeps the mark");
        list.marker.show_state(PlayerState::Stopped);
        settle_marked(&list, &[], "stopped");
        assert!(descriptions(&list).is_empty());
        list.marker.show_state(PlayerState::Playing);
        settle_marked(&list, &marked_as(2, PLAY), "playing again");

        // Sorting moves the row, and the mark with it.
        let title_column = view
            .columns()
            .iter::<gtk::ColumnViewColumn>()
            .filter_map(Result::ok)
            .find(|column| column.id().is_some_and(|id| id == "Title"))
            .expect("a Title column");
        view.sort_by_column(Some(&title_column), gtk::SortType::Descending);
        view.scroll_to((ROWS - 3) as u32, None, gtk::ListScrollFlags::NONE, None);
        settle_marked(&list, &marked_as(2, PLAY), "the mark follows the sort");
        view.sort_by_column(None::<&gtk::ColumnViewColumn>, gtk::SortType::Ascending);
        view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        settle_marked(&list, &marked_as(2, PLAY), "and back");

        // Filtered out, then back.
        list.store.remove(2);
        settle(
            || list.rows[2].now_playing() == NowPlaying::Idle,
            "a filtered-out row is unmarked",
        );
        settle_marked(&list, &[], "no other row takes the mark");
        list.store.insert(2, &list.rows[2]);
        settle_marked(&list, &marked_as(2, PLAY), "the row comes back marked");

        // Another source on show, then this one again.
        list.source_key.replace("playlist:mix".to_string());
        list.store.splice(0, ROWS as u32, &list.rows);
        settle_marked(&list, &[], "another source shows no mark");
        list.source_key.replace(LOCAL_SOURCE_KEY.to_string());
        list.store.splice(0, ROWS as u32, &list.rows);
        settle_marked(&list, &marked_as(2, PLAY), "the source's own view does");

        // Scrolled away, every drawn row is recycled from the top ones, and
        // none keeps the mark; scrolled back, the playing row has it again.
        view.scroll_to((ROWS - 1) as u32, None, gtk::ListScrollFlags::NONE, None);
        settle(
            || shown(view).iter().any(|row| row.title == title(ROWS - 1)),
            "the end of the list is drawn",
        );
        settle_marked(&list, &[], "recycled rows are unmarked");
        assert!(
            shown(view).iter().all(|row| row.title != title(2)),
            "the playing row is out of view"
        );
        view.scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        settle_marked(&list, &marked_as(2, PLAY), "scrolled back");

        // Playback ends.
        list.session.borrow_mut().clear();
        list.marker.clear();
        settle_marked(&list, &[], "playback ended");
        assert!(list
            .rows
            .iter()
            .all(|row| row.now_playing() == NowPlaying::Idle));
        list.window.destroy();
    }

    /// The marker column leads with any set of columns: it has no ID for the
    /// preferences to hide or move, and it goes back to the front when the
    /// user drags another column ahead of it.
    pub fn the_marker_column_stays_first() {
        let list = present_list();
        let view = &list.column_view;
        let first = || {
            view.columns()
                .item(0)
                .and_downcast::<gtk::ColumnViewColumn>()
                .expect("a first column")
        };
        let marker = first();
        assert_eq!(marker.id(), None);
        assert!(marker.is_visible() && !marker.is_resizable());

        apply_column_visibility(view, &[]);
        assert!(marker.is_visible(), "hiding every column keeps the marker");
        let mut order: Vec<String> = ALL_COLUMNS.iter().map(|id| id.to_string()).collect();
        apply_column_visibility(view, &order);
        order.reverse();
        apply_column_order(view, &order);
        assert_eq!(first(), marker, "a saved order keeps it first");

        let number = view
            .columns()
            .iter::<gtk::ColumnViewColumn>()
            .filter_map(Result::ok)
            .find(|column| column.id().is_some_and(|id| id == "#"))
            .expect("a # column");
        view.insert_column(0, &number);
        settle(|| first() == marker, "the marker goes back to the front");
        assert_eq!(
            view.columns()
                .item(1)
                .and_downcast::<gtk::ColumnViewColumn>()
                .and_then(|column| column.id())
                .as_deref(),
            Some("#"),
            "the dragged column stays ahead of the others"
        );
        list.window.destroy();
    }
}
