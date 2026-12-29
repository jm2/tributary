//! The main window's layout when it's narrower than today's header needs.
//!
//! The same widgets move; nothing is built twice, so selection, sorting, menus
//! and shortcuts work at every width.
//!
//! | Level | Width (sp) | Change                                            |
//! | ----- | ---------- | ------------------------------------------------- |
//! | 0     | above 940  | the full layout                                   |
//! | 1     | 680–940    | playback moves to a bottom bar                    |
//! | 2     | 560–680    | and the sidebar becomes an overlay                |
//! | 3     | up to 560  | and one browser pane, two-line rows, a short bar  |

mod browser_tabs;
mod compact_columns;
mod fitted_bin;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;

use super::context_menu::ContextMenuPopupFn;
use super::header_bar::{HeaderBarWidgets, NowPlaying};
use super::objects::SourceObject;
use super::preferences::AppConfig;
use super::tracklist::ColumnWidths;
use browser_tabs::BrowserTabs;
use compact_columns::CompactColumns;
use fitted_bin::FittedBin;

/// The width of each level in the table above, widest first. The header needs
/// 889 px; the first leaves room for the scan spinner and hour-long tracks.
const LEVEL_WIDTHS: [f64; 3] = [940.0, 680.0, 560.0];

/// The narrowest the window gets, which is libadwaita's default for one.
const MIN_WIDTH: i32 = 360;

/// The parts of the main window this rearranges.
pub struct Parts<'a> {
    pub header: &'a HeaderBarWidgets,
    pub content: &'a gtk::Box,
    pub main_paned: &'a gtk::Paned,
    pub right_paned: &'a gtk::Paned,
    pub sidebar: &'a gtk::Box,
    pub sidebar_selection: &'a gtk::SingleSelection,
    pub browser: &'a gtk::Box,
    pub column_view: &'a gtk::ColumnView,
    pub column_widths: &'a ColumnWidths,
    pub app_config: &'a Rc<RefCell<AppConfig>>,
    pub active_source_key: &'a Rc<RefCell<String>>,
}

/// The tracklist's context menu, which the window builds after the layout.
/// A long press on a row opens it.
type TrackMenuSlot = Rc<RefCell<Option<ContextMenuPopupFn>>>;

pub struct NarrowLayout {
    root: FittedBin,
    track_menu: TrackMenuSlot,
    reflow: Rc<Reflow>,
}

struct Reflow {
    header: adw::HeaderBar,
    window_title: adw::WindowTitle,
    now_playing: NowPlaying,
    playback_box: gtk::Box,
    /// Repeat, Shuffle, and Equalizer, in order.
    modes: [gtk::Widget; 3],
    progress_box: gtk::Box,
    progress: gtk::Scale,
    volume_box: gtk::Box,
    volume_scale: gtk::Scale,
    right_box: gtk::Box,
    sidebar: gtk::Box,
    main_paned: gtk::Paned,
    right_paned: gtk::Paned,
    browser: gtk::Box,
    /// Holds `right_paned`, and in the narrowest window the browser above it.
    right: gtk::Box,
    split: adw::OverlaySplitView,
    sidebar_button: gtk::ToggleButton,
    bar: PlayerBar,
    tabs: Rc<BrowserTabs>,
    columns: Rc<CompactColumns>,
    level: Cell<usize>,
    /// The dividers as they last were in the full layout.
    wide_sidebar: Cell<Divider>,
    wide_browser: Cell<Divider>,
    /// Dividers to put back once the panes have their new size.
    pending: Cell<Option<Pending>>,
    /// How the header's parts expanded, and the browser, before the narrow
    /// layouts changed it.
    wide_player: [Expand; 4],
    wide_browser_expand: Expand,
}

/// Where a divider was, and the length its pane divided. `window.json`
/// keeps the full layout's two, so a pane of another size gets the same
/// share of it (see [`wide_position`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Divider {
    pub position: i32,
    /// See [`divided_length`]; 0 if the pane hasn't been laid out in the
    /// full layout.
    pub extent: i32,
}

/// The full layout's dividers, as saved in `window.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaneDividers {
    /// Between the sidebar and the browser and track list.
    pub sidebar: Option<Divider>,
    /// Between the browser and the track list.
    pub browser: Option<Divider>,
}

/// Reads the full layout's dividers at any width, for saving.
#[derive(Clone)]
pub struct WideDividers(Rc<Reflow>);

impl WideDividers {
    /// The dividers as they are in the full layout, or as they last were
    /// there if the window is narrower now. A divider that has never been
    /// laid out in the full layout is `None`.
    pub fn get(&self) -> PaneDividers {
        let reflow = &self.0;
        if reflow.level.get() == 0 && reflow.pending.get().is_none() {
            reflow.remember_dividers();
        }
        let laid_out = |divider: Divider| (divider.extent > 0).then_some(divider);
        PaneDividers {
            sidebar: laid_out(reflow.wide_sidebar.get()),
            browser: laid_out(reflow.wide_browser.get()),
        }
    }
}

/// Dividers waiting to be put back after a change of level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    sidebar: bool,
    browser: bool,
    /// Whether a frame has been drawn since the change. libadwaita draws the
    /// change's first frame from the old layout, at the new size.
    painted: bool,
}

/// One of a widget's expand settings, to put back as it was.
struct Expand {
    widget: gtk::Widget,
    orientation: gtk::Orientation,
    expand: bool,
    set: bool,
}

impl Expand {
    fn of(widget: &impl IsA<gtk::Widget>, orientation: gtk::Orientation) -> Self {
        let widget = widget.as_ref().clone();
        let (expand, set) = match orientation {
            gtk::Orientation::Vertical => (widget.vexpands(), widget.is_vexpand_set()),
            _ => (widget.hexpands(), widget.is_hexpand_set()),
        };
        Self {
            widget,
            orientation,
            expand,
            set,
        }
    }

    fn restore(&self) {
        if self.orientation == gtk::Orientation::Vertical {
            self.widget.set_vexpand(self.expand);
            self.widget.set_vexpand_set(self.set);
        } else {
            self.widget.set_hexpand(self.expand);
            self.widget.set_hexpand_set(self.set);
        }
    }
}

/// The bottom bar: the seek slider over playback, now playing, and volume.
struct PlayerBar {
    root: gtk::Box,
    seek: gtk::Box,
    controls: gtk::Box,
    more: gtk::MenuButton,
    more_modes: gtk::Box,
    more_box: gtk::Box,
}

impl PlayerBar {
    fn new() -> Self {
        let seek = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        // `toolbar` keeps the buttons flat, as the header does.
        let controls = gtk::Box::builder()
            .spacing(8)
            .css_classes(["toolbar"])
            .build();
        let more_modes = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::Center)
            .build();
        let more_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(6)
            .build();
        more_box.append(&more_modes);
        let more = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text(rust_i18n::t!("header.playback_options").as_ref())
            .css_classes(["flat"])
            .valign(gtk::Align::Center)
            .direction(gtk::ArrowType::Up)
            .popover(&gtk::Popover::builder().child(&more_box).build())
            .build();
        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(2)
            .css_classes(["player-bar"])
            .visible(false)
            .build();
        root.append(&seek);
        root.append(&controls);
        Self {
            root,
            seek,
            controls,
            more,
            more_modes,
            more_box,
        }
    }
}

impl NarrowLayout {
    /// Arrange `parts` as the full layout, following the width of
    /// [`root`](Self::root), which is the window's content.
    pub fn new(parts: &Parts<'_>) -> Self {
        let track_menu = TrackMenuSlot::default();
        let bar = PlayerBar::new();
        parts.content.append(&bar.root);

        // The whole window is the split view's content, so the overlay sidebar
        // covers the header too. In a wide window the sidebar stays in the
        // `GtkPaned`, which keeps its draggable width; libadwaita's split views
        // have none.
        let split = adw::OverlaySplitView::builder()
            .collapsed(true)
            .show_sidebar(false)
            .enable_show_gesture(false)
            .content(parts.content)
            .build();

        let sidebar_button = gtk::ToggleButton::builder()
            .icon_name("sidebar-show-symbolic")
            .tooltip_text(rust_i18n::t!("header.sources").as_ref())
            .visible(false)
            .build();
        split
            .bind_property("show-sidebar", &sidebar_button, "active")
            .bidirectional()
            .build();
        let header = parts.header;
        header.header.pack_start(&sidebar_button);

        let window_title = adw::WindowTitle::new("Tributary", "");
        {
            let (title, split) = (window_title.clone(), split.clone());
            let update = move |selection: &gtk::SingleSelection| {
                title.set_title(&source_name(selection).unwrap_or_else(|| "Tributary".to_owned()));
                split.set_show_sidebar(false);
            };
            update(parts.sidebar_selection);
            parts.sidebar_selection.connect_selected_notify(update);
        }

        let right = gtk::Box::new(gtk::Orientation::Vertical, 0);
        parts.main_paned.set_end_child(Some(&right));
        right.append(parts.right_paned);

        let tabs = BrowserTabs::new(parts.browser, parts.app_config);
        let columns = CompactColumns::new(
            parts.column_view,
            parts.column_widths,
            parts.app_config,
            parts.active_source_key,
            &track_menu,
        );
        let this = Rc::new(Reflow {
            header: header.header.clone(),
            window_title,
            now_playing: header.now_playing.clone(),
            playback_box: header.playback_box.clone(),
            modes: [
                header.repeat_button.clone().upcast(),
                header.shuffle_button.clone().upcast(),
                header.equalizer_button.clone().upcast(),
            ],
            progress_box: header.progress_box.clone(),
            progress: header.progress.clone(),
            volume_box: header.volume_box.clone(),
            volume_scale: header.volume_scale.clone(),
            right_box: header.right_box.clone(),
            sidebar: parts.sidebar.clone(),
            main_paned: parts.main_paned.clone(),
            right_paned: parts.right_paned.clone(),
            browser: parts.browser.clone(),
            right,
            split: split.clone(),
            sidebar_button,
            bar,
            tabs,
            columns,
            level: Cell::new(0),
            wide_sidebar: Cell::new(Divider {
                position: parts.main_paned.position(),
                extent: 0,
            }),
            wide_browser: Cell::new(Divider {
                position: parts.right_paned.position(),
                extent: 0,
            }),
            pending: Cell::new(None),
            wide_player: [
                Expand::of(&header.now_playing, gtk::Orientation::Horizontal),
                Expand::of(&header.progress_box, gtk::Orientation::Horizontal),
                Expand::of(&header.progress, gtk::Orientation::Horizontal),
                Expand::of(&header.volume_scale, gtk::Orientation::Horizontal),
            ],
            wide_browser_expand: Expand::of(parts.browser, gtk::Orientation::Vertical),
        });

        let root = FittedBin::new();
        root.set_child(Some(&split));
        // libadwaita wants a size request on a bin with breakpoints. The
        // height is the content's own (see `FittedBin`); any request below
        // it will do.
        root.set_size_request(MIN_WIDTH, 1);
        follow_width(&root, &this);
        follow_frames(&root, &this);

        Self {
            root,
            track_menu,
            reflow: this,
        }
    }

    /// Put back the dividers saved from an earlier session: at once, then
    /// scaled to the panes' size once they are laid out, as after a change
    /// of level. A divider whose pane isn't in a `GtkPaned` now goes back
    /// when the window is wide enough for it.
    pub fn restore_dividers(&self, saved: PaneDividers) {
        let reflow = &self.reflow;
        let restore = |divider: Option<Divider>, paned: &gtk::Paned, wide: &Cell<Divider>| {
            let Some(divider) = divider else {
                return false;
            };
            paned.set_position(divider.position);
            wide.set(divider);
            true
        };
        let sidebar = restore(saved.sidebar, &reflow.main_paned, &reflow.wide_sidebar);
        let browser = restore(saved.browser, &reflow.right_paned, &reflow.wide_browser);
        if !sidebar && !browser {
            return;
        }
        let pending = reflow.pending.get();
        reflow.pending.set(Some(Pending {
            sidebar: sidebar || pending.is_some_and(|pending| pending.sidebar),
            browser: browser || pending.is_some_and(|pending| pending.browser),
            painted: false,
        }));
    }

    /// The full layout's dividers, for saving when the window closes.
    pub fn wide_dividers(&self) -> WideDividers {
        WideDividers(Rc::clone(&self.reflow))
    }

    /// The window's content.
    pub fn root(&self) -> &FittedBin {
        &self.root
    }

    /// The split view whose sidebar slides in over narrow windows.
    #[cfg(target_os = "android")]
    pub fn split(&self) -> adw::OverlaySplitView {
        self.root
            .child()
            .and_downcast()
            .expect("the root holds the split view")
    }

    pub fn set_track_menu(&self, popup: ContextMenuPopupFn) {
        *self.track_menu.borrow_mut() = Some(popup);
    }
}

/// Change the layout with `root`'s width.
fn follow_width(root: &FittedBin, reflow: &Rc<Reflow>) {
    // libadwaita applies only the last matching breakpoint, so a narrower
    // one undoes a wider one's setters. Work out a level instead, and set
    // everything for it.
    let breakpoints = LEVEL_WIDTHS.map(|width| {
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            width,
            adw::LengthUnit::Sp,
        ));
        root.add_breakpoint(breakpoint.clone());
        breakpoint
    });
    let reflow = Rc::clone(reflow);
    root.connect_current_breakpoint_notify(move |root| {
        let level = root
            .current_breakpoint()
            .and_then(|current| breakpoints.iter().position(|b| *b == current))
            .map_or(0, |index| index + 1);
        reflow.set_level(level);
    });
}

/// Keep track of the dividers after every frame `root` draws.
fn follow_frames(root: &FittedBin, reflow: &Rc<Reflow>) {
    type Handler = (gtk::gdk::FrameClock, gtk::glib::SignalHandlerId);
    let handler: Rc<RefCell<Option<Handler>>> = Rc::default();
    let (weak, slot) = (Rc::downgrade(reflow), Rc::clone(&handler));
    root.connect_realize(move |root| {
        let Some(clock) = root.frame_clock() else {
            return;
        };
        let weak = weak.clone();
        let id = clock.connect_after_paint(move |_| {
            if let Some(reflow) = weak.upgrade() {
                reflow.after_frame();
            }
        });
        if let Some((clock, id)) = slot.replace(Some((clock, id))) {
            clock.disconnect(id);
        }
    });
    root.connect_unrealize(move |_| {
        if let Some((clock, id)) = handler.take() {
            clock.disconnect(id);
        }
    });
}

impl Reflow {
    /// Bring every part to its place for `level`, from any other level.
    fn set_level(&self, level: usize) {
        let before = self.level.replace(level);
        if before == level {
            return;
        }
        self.place_player(level);

        // Sidebar: beside the content, or over the window.
        if (level >= 2) != (before >= 2) {
            if level >= 2 {
                self.main_paned.set_start_child(gtk::Widget::NONE);
                self.split.set_sidebar(Some(&self.sidebar));
            } else {
                self.split.set_show_sidebar(false);
                self.split.set_sidebar(gtk::Widget::NONE);
                self.main_paned.set_start_child(Some(&self.sidebar));
            }
            self.sidebar_button.set_visible(level >= 2);
            self.split.set_enable_show_gesture(level >= 2);
        }

        // Browser and track list.
        if (level >= 3) != (before >= 3) {
            self.tabs.set_enabled(level >= 3);
            self.columns.set_enabled(level >= 3);
            // A `GtkPaned` claims the touches near its divider: within 50 px
            // in desktop GTK, which covers the browser's buttons and the
            // first track, and within 12 px with the Android build's patch to
            // GTK.
            if level >= 3 {
                self.right_paned.set_start_child(gtk::Widget::NONE);
                self.right.prepend(&self.browser);
                self.browser.set_vexpand(false);
            } else {
                self.right.remove(&self.browser);
                self.wide_browser_expand.restore();
                self.right_paned.set_start_child(Some(&self.browser));
            }
        }

        // `GtkPaned` scales a divider with its pane, and the narrower layouts
        // squeeze it, so put the full layout's dividers back.
        let (sidebar, browser) = dividers_to_restore(before, level);
        let pending = self.pending.get();
        if sidebar || browser || pending.is_some() {
            self.pending.set(Some(Pending {
                sidebar: sidebar || pending.is_some_and(|pending| pending.sidebar),
                browser: browser || pending.is_some_and(|pending| pending.browser),
                painted: false,
            }));
        }
    }

    /// After each frame: remember the full layout's dividers, or put them
    /// back once the panes have been laid out at their new size.
    fn after_frame(&self) {
        let level = self.level.get();
        match self.pending.get() {
            None => {
                if level == 0 {
                    self.remember_dividers();
                }
            }
            Some(pending) if !pending.painted || !self.split.is_child_visible() => {
                self.pending.set(Some(Pending {
                    painted: true,
                    ..pending
                }));
            }
            Some(pending) => {
                self.pending.set(None);
                if pending.sidebar && level < 2 {
                    put_back(&self.main_paned, self.wide_sidebar.get());
                }
                if pending.browser && level < 3 {
                    put_back(&self.right_paned, self.wide_browser.get());
                }
            }
        }
    }

    fn remember_dividers(&self) {
        remember(&self.main_paned, &self.wide_sidebar);
        // A hidden browser leaves the divider where it was.
        if self.browser.get_visible() {
            remember(&self.right_paned, &self.wide_browser);
        }
    }

    fn place_player(&self, level: usize) {
        if level == 0 {
            // Rebuild the full header. Its boxes never left, so only their
            // children move back.
            self.bar.controls.remove(&self.now_playing);
            self.header.set_title_widget(Some(&self.now_playing));
            for mode in &self.modes {
                move_to(mode, &self.playback_box);
            }
            self.take_playback_box();
            self.header.pack_start(&self.playback_box);
            move_to(&self.progress_box, &self.right_box);
            move_to(&self.volume_box, &self.right_box);
            for expand in &self.wide_player {
                expand.restore();
            }
            self.bar.root.set_visible(false);
            return;
        }

        if self.header.title_widget().as_ref() == Some(self.now_playing.upcast_ref()) {
            self.header.set_title_widget(Some(&self.window_title));
        }
        move_to(&self.progress_box, &self.bar.seek);
        self.progress.set_hexpand(true);
        self.progress_box.set_hexpand(true);
        self.now_playing.set_hexpand(true);

        let compact = level >= 3;
        self.take_playback_box();
        for mode in &self.modes {
            move_to(
                mode,
                if compact {
                    &self.bar.more_modes
                } else {
                    &self.playback_box
                },
            );
        }
        self.volume_scale.set_hexpand(compact);
        if compact {
            move_to(&self.now_playing, &self.bar.controls);
            move_to(&self.playback_box, &self.bar.controls);
            move_to(&self.volume_box, &self.bar.more_box);
            move_to(&self.bar.more, &self.bar.controls);
        } else {
            move_to(&self.playback_box, &self.bar.controls);
            move_to(&self.now_playing, &self.bar.controls);
            move_to(&self.volume_box, &self.bar.controls);
            if self.bar.more.parent().is_some() {
                self.bar.controls.remove(&self.bar.more);
            }
        }
        self.bar.root.set_visible(true);
    }

    /// Detach the transport from the header or the bar.
    fn take_playback_box(&self) {
        let Some(parent) = self.playback_box.parent() else {
            return;
        };
        if parent == *self.bar.controls.upcast_ref::<gtk::Widget>() {
            self.bar.controls.remove(&self.playback_box);
        } else {
            self.header.remove(&self.playback_box);
        }
    }
}

fn remember(paned: &gtk::Paned, wide: &Cell<Divider>) {
    let extent = divided_length(paned);
    if extent > 0 {
        wide.set(Divider {
            position: paned.position(),
            extent,
        });
    }
}

fn put_back(paned: &gtk::Paned, wide: Divider) {
    paned.set_position(wide_position(wide, divided_length(paned)));
}

/// The length `GtkPaned` divides, and scales its divider with: its own, less
/// the divider's handle.
fn divided_length(paned: &gtk::Paned) -> i32 {
    let orientation = paned.orientation();
    let length = match orientation {
        gtk::Orientation::Vertical => paned.height(),
        _ => paned.width(),
    };
    let (start, end) = (paned.start_child(), paned.end_child());
    let mut child = paned.first_child();
    while let Some(widget) = child {
        if Some(&widget) != start.as_ref() && Some(&widget) != end.as_ref() {
            return length - widget.measure(orientation, -1).1;
        }
        child = widget.next_sibling();
    }
    length
}

/// Which dividers, the sidebar's and the browser's, to put back when the
/// window goes from `before` to `level`: those whose pane is back in a
/// `GtkPaned`, and both in the full layout.
const fn dividers_to_restore(before: usize, level: usize) -> (bool, bool) {
    (
        level == 0 || (before >= 2 && level < 2),
        level == 0 || (before >= 3 && level < 3),
    )
}

/// Where to put back `wide` in a pane that divides `extent`: scaled with the
/// pane, as `GtkPaned` would have scaled it had the window gone straight to
/// its new size in the full layout. `GtkPaned` then keeps it within the
/// children's minimum sizes.
fn wide_position(wide: Divider, extent: i32) -> i32 {
    if wide.extent <= 0 || extent <= 0 || extent == wide.extent {
        return wide.position;
    }
    let (position, from, to) = (
        i64::from(wide.position),
        i64::from(wide.extent),
        i64::from(extent),
    );
    // Rounded to the nearest pixel.
    i32::try_from((2 * position * to + from) / (2 * from)).unwrap_or(wide.position)
}

/// Move `child` to the end of `to`.
fn move_to(child: &impl IsA<gtk::Widget>, to: &gtk::Box) {
    let child = child.as_ref();
    if child.parent().as_ref() == Some(to.upcast_ref()) {
        to.reorder_child_after(child, to.last_child().as_ref());
        return;
    }
    if let Some(from) = child.parent().and_downcast::<gtk::Box>() {
        from.remove(child);
    }
    to.append(child);
}

/// The selected sidebar source's name.
fn source_name(selection: &gtk::SingleSelection) -> Option<String> {
    let source = selection.selected_item().and_downcast::<SourceObject>()?;
    (!source.is_header()).then(|| source.name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dividers_go_back_in_the_full_layout_and_when_their_pane_returns() {
        // (sidebar, browser)
        assert_eq!(dividers_to_restore(1, 0), (true, true));
        assert_eq!(dividers_to_restore(3, 0), (true, true));
        assert_eq!(dividers_to_restore(2, 1), (true, false));
        assert_eq!(dividers_to_restore(3, 1), (true, true));
        assert_eq!(dividers_to_restore(3, 2), (false, true));
        // Narrowing leaves them to GtkPaned.
        assert_eq!(dividers_to_restore(0, 1), (false, false));
        assert_eq!(dividers_to_restore(0, 3), (false, false));
        assert_eq!(dividers_to_restore(1, 2), (false, false));
        assert_eq!(dividers_to_restore(2, 3), (false, false));
    }

    #[test]
    fn a_divider_goes_back_where_it_was_at_the_same_size() {
        let wide = Divider {
            position: 205,
            extent: 1398,
        };
        assert_eq!(wide_position(wide, 1398), 205);
    }

    #[test]
    fn a_divider_scales_with_its_pane_as_gtk_paned_scales_it() {
        let wide = Divider {
            position: 282,
            extent: 770,
        };
        // 282 × 420 / 770 = 153.8
        assert_eq!(wide_position(wide, 420), 154);
        // 282 × 1000 / 770 = 366.2
        assert_eq!(wide_position(wide, 1000), 366);
        // Halves round up, as in GtkPaned.
        let wide = Divider {
            position: 1,
            extent: 4,
        };
        assert_eq!(wide_position(wide, 2), 1);
    }

    #[test]
    fn a_divider_never_laid_out_wide_keeps_its_position() {
        let wide = Divider {
            position: 200,
            extent: 0,
        };
        assert_eq!(wide_position(wide, 600), 200);
        let wide = Divider {
            position: 205,
            extent: 1398,
        };
        assert_eq!(wide_position(wide, 0), 205);
    }
}

/// The layout's widget contracts. They run inside the crate's one GTK test in
/// `browser.rs` (see `ui::widget_test_session`), never as their own `#[test]`.
#[cfg(all(test, not(target_os = "macos")))]
pub mod widget_tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use adw::prelude::*;

    use super::{divided_length, wide_position, Divider, NarrowLayout, PaneDividers, Parts};
    use crate::ui::browser::{build_browser, BrowserState};
    use crate::ui::header_bar::{build_header_bar, HeaderBarWidgets};
    use crate::ui::library_commands::LibraryCommandAdmission;
    use crate::ui::objects::{BrowserItem, SourceObject, TrackObject};
    use crate::ui::preferences::{self, AppConfig};
    use crate::ui::tracklist::build_tracklist;

    /// A main window's parts, arranged by the layout.
    struct Fixture {
        layout: NarrowLayout,
        header: HeaderBarWidgets,
        sources: gtk::SingleSelection,
        sidebar: gtk::Box,
        main_paned: gtk::Paned,
        right_paned: gtk::Paned,
        browser: gtk::Box,
        column_view: gtk::ColumnView,
        app_config: Rc<RefCell<AppConfig>>,
        _browser_state: BrowserState,
    }

    /// The parts as `window.rs` puts them together, showing `tracks`.
    fn fixture(tracks: &[TrackObject]) -> Fixture {
        let header = build_header_bar();
        let (browser, browser_state) =
            build_browser(tracks, false, false, 48, Box::new(|_, _, _, _, _| {}));
        let (admission, _commands) = LibraryCommandAdmission::channel();
        let (tracklist, _, _, column_view, _, _, column_widths) =
            build_tracklist(tracks, admission);
        let app_config = Rc::new(RefCell::new(AppConfig::default()));
        preferences::apply_column_visibility(&column_view, &app_config.borrow().visible_columns);
        let store = gtk::gio::ListStore::new::<SourceObject>();
        store.append(&SourceObject::source(
            "Music",
            "local",
            "folder-music-symbolic",
        ));
        store.append(&SourceObject::source("Radio", "radio", "radio-symbolic"));
        let sources = gtk::SingleSelection::new(Some(store));
        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let right_paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&browser)
            .end_child(&tracklist)
            .build();
        let main_paned = gtk::Paned::builder()
            .start_child(&sidebar)
            .end_child(&right_paned)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&header.header);
        content.append(&main_paned);
        let layout = NarrowLayout::new(&Parts {
            header: &header,
            content: &content,
            main_paned: &main_paned,
            right_paned: &right_paned,
            sidebar: &sidebar,
            sidebar_selection: &sources,
            browser: &browser,
            column_view: &column_view,
            column_widths: &column_widths,
            app_config: &app_config,
            active_source_key: &Rc::new(RefCell::new(String::new())),
        });
        Fixture {
            layout,
            header,
            sources,
            sidebar,
            main_paned,
            right_paned,
            browser,
            column_view,
            app_config,
            _browser_state: browser_state,
        }
    }

    fn track(number: u32, artist: &str, album: &str, genre: &str) -> TrackObject {
        let uri = format!("file:///music/{number}.flac");
        TrackObject::new(
            number, "Song", 60, artist, album, genre, "", 0, "", 0, 0, 0, "", &uri,
        )
    }

    /// Every level puts each part in its place, coming from any other level,
    /// and the full layout comes back as it was.
    pub fn every_level_moves_the_same_widgets_and_back() {
        let parts = fixture(&[]);
        let wide_columns = visible_columns(&parts.column_view);
        let wide_title = title_column(&parts.column_view).factory();
        assert_level(&parts, 0, &wide_columns);
        for path in [
            &[1, 2, 3, 2, 1, 0][..],
            &[3, 0],
            &[2, 0],
            &[3, 1, 0],
            &[1, 3, 0],
        ] {
            for &level in path {
                parts.layout.reflow.set_level(level);
                assert_level(&parts, level, &wide_columns);
            }
        }
        assert_eq!(title_column(&parts.column_view).factory(), wide_title);
        assert_eq!(
            parts.header.right_box.first_child().as_ref(),
            Some(parts.header.progress_box.upcast_ref()),
            "the seek slider goes back before the volume"
        );
    }

    fn assert_level(parts: &Fixture, level: usize, wide_columns: &[String]) {
        let reflow = &parts.layout.reflow;
        let header = &parts.header;
        let context = format!("level {level}");

        // Playback: in the header, or in the bottom bar.
        let title = header.header.title_widget();
        assert_eq!(reflow.bar.root.get_visible(), level > 0, "{context}");
        if level == 0 {
            assert_eq!(
                title.as_ref(),
                Some(header.now_playing.upcast_ref()),
                "{context}"
            );
            assert!(is_in(&header.progress_box, &header.right_box), "{context}");
            assert!(is_in(&header.volume_box, &header.right_box), "{context}");
            assert!(
                header
                    .playback_box
                    .ancestor(adw::HeaderBar::static_type())
                    .is_some(),
                "{context}"
            );
        } else {
            assert_eq!(
                title.as_ref(),
                Some(reflow.window_title.upcast_ref()),
                "{context}"
            );
            assert!(is_in(&header.progress_box, &reflow.bar.seek), "{context}");
            assert!(
                is_in(&header.playback_box, &reflow.bar.controls),
                "{context}"
            );
            assert!(
                is_in(&header.now_playing, &reflow.bar.controls),
                "{context}"
            );
        }
        let modes = if level >= 3 {
            &reflow.bar.more_modes
        } else {
            &header.playback_box
        };
        for mode in &reflow.modes {
            assert!(is_in(mode, modes), "{context}");
        }
        // The full layout hides the whole bar, whatever is left in it.
        if level > 0 {
            assert_eq!(reflow.bar.more.parent().is_some(), level >= 3, "{context}");
        }
        if level >= 3 {
            assert!(is_in(&header.volume_box, &reflow.bar.more_box), "{context}");
        } else if level > 0 {
            assert!(is_in(&header.volume_box, &reflow.bar.controls), "{context}");
        }

        // Sidebar: beside the content, or over the window.
        assert_eq!(
            reflow.split.sidebar().as_ref() == Some(parts.sidebar.upcast_ref()),
            level >= 2,
            "{context}"
        );
        assert_eq!(
            parts.main_paned.start_child().as_ref() == Some(parts.sidebar.upcast_ref()),
            level < 2,
            "{context}"
        );
        assert_eq!(reflow.sidebar_button.get_visible(), level >= 2, "{context}");

        // Browser: in its pane, or above the track list with a row of tabs.
        assert_eq!(
            parts.right_paned.start_child().as_ref() == Some(parts.browser.upcast_ref()),
            level < 3,
            "{context}"
        );
        assert_eq!(
            is_in(&parts.browser, &reflow.right),
            level >= 3,
            "{context}"
        );
        assert_eq!(
            tab_bar(&parts.browser).get_visible(),
            level >= 3,
            "{context}"
        );

        // Track list: two lines and Time, or the configured columns.
        let compact = ["Title".to_owned(), "Time".to_owned()];
        let expected = if level >= 3 {
            &compact[..]
        } else {
            wide_columns
        };
        assert_eq!(visible_columns(&parts.column_view), expected, "{context}");
    }

    /// Choosing a source closes the overlay sidebar and names the window.
    pub fn choosing_a_source_closes_the_sidebar_and_names_the_window() {
        let parts = fixture(&[]);
        let reflow = &parts.layout.reflow;
        assert_eq!(reflow.window_title.title(), "Music");
        reflow.set_level(2);
        reflow.sidebar_button.set_active(true);
        assert!(reflow.split.shows_sidebar(), "the button opens the sidebar");
        parts.sources.set_selected(1);
        assert_eq!(reflow.window_title.title(), "Radio");
        assert!(!reflow.split.shows_sidebar());
        assert!(!reflow.sidebar_button.is_active());
        reflow.set_level(0);
    }

    /// The narrowest browser shows one pane at a time, picked by a tab that
    /// names the pane's filter.
    pub fn the_narrowest_browser_shows_one_pane_named_by_its_filter() {
        let parts = fixture(&[
            track(1, "Ada", "First", "Jazz"),
            track(2, "Bo", "Second", "Rock"),
        ]);
        let reflow = &parts.layout.reflow;
        reflow.set_level(3);
        let panes_box = parts
            .browser
            .last_child()
            .and_downcast::<gtk::Box>()
            .expect("the browser ends with its panes");
        let panes = panes(&panes_box);
        let tabs = tabs(&parts.browser);
        assert_eq!(tabs.len(), panes.len());
        assert!(!panes_box.get_visible(), "no pane is open at first");
        assert_eq!(panes_box.height_request(), super::browser_tabs::PANE_HEIGHT);
        for pane in &panes {
            let title = pane.first_child().expect("a pane starts with its title");
            assert!(!title.get_visible(), "the tab names the pane");
        }

        tabs[1].set_active(true);
        assert!(panes_box.get_visible());
        assert_eq!(open_panes(&panes), [1]);
        tabs[0].set_active(true);
        assert!(!tabs[1].is_active(), "one tab at a time");
        assert_eq!(open_panes(&panes), [0]);
        tabs[0].set_active(false);
        assert!(!panes_box.get_visible());
        tabs[0].set_active(true);

        let pane_title = tabs[0].label().expect("a tab has a label");
        let genres = list_selection(&panes[0]);
        genres.set_selected(1);
        let genre = genres
            .selected_item()
            .and_downcast::<BrowserItem>()
            .expect("a genre")
            .label();
        assert_eq!(tabs[0].label().as_deref(), Some(genre.as_str()));
        assert_eq!(tabs[0].tooltip_text().as_deref(), Some(pane_title.as_str()));
        assert!(tabs[0].has_css_class("accent"));
        genres.set_selected(0);
        assert_eq!(tabs[0].label(), Some(pane_title));
        assert_eq!(tabs[0].tooltip_text(), None);
        assert!(!tabs[0].has_css_class("accent"));

        // Preferences shows the configured panes; the one open pane returns.
        preferences::update_browser_visibility(
            &parts.browser,
            &parts.app_config.borrow().browser_views,
        );
        settle(|| open_panes(&panes) == [0], "one pane is open again");

        // A pane switched off in Preferences loses its tab.
        parts.app_config.borrow_mut().browser_views.artist = false;
        tabs[1].set_active(true);
        tabs[0].set_active(true);
        assert!(!tabs[1].get_visible());

        reflow.set_level(0);
        assert_eq!(panes_box.height_request(), -1);
        assert!(panes_box.get_visible());
        assert_eq!(
            open_panes(&panes),
            [0, 2, 3],
            "the configured panes come back"
        );
        for pane in &panes {
            assert!(pane.first_child().is_some_and(|title| title.get_visible()));
        }
    }

    /// In a window, the layout follows its width: the narrowest shows
    /// two-line rows, and the full layout's dividers come back.
    pub fn a_narrow_window_shows_two_line_rows() {
        let song = track(1, "Ada", "First", "Jazz");
        let parts = fixture(std::slice::from_ref(&song));
        let reflow = &parts.layout.reflow;
        let root = parts.layout.root();
        let wide = gtk::Window::builder()
            .default_width(1200)
            .default_height(800)
            .child(root)
            .build();
        wide.present();
        settle(
            || parts.main_paned.width() > 0 && reflow.wide_sidebar.get().extent > 0,
            "the full layout is drawn",
        );
        assert_eq!(reflow.level.get(), 0);
        let sidebar = reflow.wide_sidebar.get();

        let narrow = gtk::Window::builder()
            .default_width(400)
            .default_height(800)
            .build();
        wide.set_child(gtk::Widget::NONE);
        narrow.set_child(Some(root));
        narrow.present();
        settle(|| reflow.level.get() == 3, "the narrowest layout applies");
        settle(
            || has_label(parts.column_view.upcast_ref(), "Ada · First"),
            "a row shows its artist and album under the title",
        );
        // The two-line row marks the playing track as the wide one does.
        song.set_now_playing(crate::ui::objects::NowPlaying::Playing);
        settle(
            || {
                has_image(
                    parts.column_view.upcast_ref(),
                    "media-playback-start-symbolic",
                ) && find_label(parts.column_view.upcast_ref(), "Song")
                    .is_some_and(|title| title.has_css_class("playing-row"))
            },
            "the playing row is marked",
        );
        song.set_now_playing(crate::ui::objects::NowPlaying::Idle);
        assert!(
            root.measure(gtk::Orientation::Vertical, -1).0
                >= root
                    .child()
                    .expect("the root holds the layout")
                    .measure(gtk::Orientation::Vertical, -1)
                    .0,
            "the window is never shorter than its content"
        );

        narrow.set_child(gtk::Widget::NONE);
        wide.set_child(Some(root));
        settle(
            || reflow.level.get() == 0 && reflow.pending.get().is_none(),
            "the full layout comes back",
        );
        assert_eq!(reflow.wide_sidebar.get().position, sidebar.position);
        narrow.destroy();
        wide.destroy();
    }

    /// Saved dividers come back with the same share of their pane, never
    /// squeezing a pane below its minimum, and a narrow window saves the
    /// full layout's dividers rather than its own.
    pub fn saved_dividers_come_back_and_narrow_windows_keep_the_wide_ones() {
        let parts = fixture(&[track(1, "Ada", "First", "Jazz")]);
        // As `window.rs` builds them.
        for paned in [&parts.main_paned, &parts.right_paned] {
            paned.set_wide_handle(true);
            paned.set_shrink_start_child(false);
            paned.set_shrink_end_child(false);
        }
        let reflow = &parts.layout.reflow;
        let saved_browser = Divider {
            position: 280,
            extent: 900,
        };
        // A sidebar saved so wide that the rest wouldn't fit.
        parts.layout.restore_dividers(PaneDividers {
            sidebar: Some(Divider {
                position: 1180,
                extent: 1200,
            }),
            browser: Some(saved_browser),
        });
        let root = parts.layout.root();
        let wide = gtk::Window::builder()
            .default_width(1000)
            .default_height(700)
            .child(root)
            .build();
        wide.present();
        let right_minimum = || {
            parts
                .main_paned
                .end_child()
                .expect("the content is beside the sidebar")
                .measure(gtk::Orientation::Horizontal, -1)
                .0
        };
        settle(
            || reflow.pending.get().is_none() && parts.main_paned.width() > 0,
            "the saved dividers are put back",
        );
        // `GtkPaned` keeps them within its children's minimum sizes when it
        // next lays them out.
        next_frame(root);
        next_frame(root);
        assert_eq!(reflow.level.get(), 0);
        assert!(parts
            .main_paned
            .end_child()
            .is_some_and(|content| content.width() >= right_minimum()));
        assert_eq!(
            parts.main_paned.position(),
            parts.main_paned.max_position(),
            "the sidebar stops where the rest still fits"
        );
        assert!(parts.main_paned.position() < 1180 * divided_length(&parts.main_paned) / 1200);
        assert_eq!(
            parts.right_paned.position(),
            wide_position(saved_browser, divided_length(&parts.right_paned)),
            "the browser keeps its share of a pane of another height"
        );

        // A divider dragged in the full layout is saved at once.
        parts.main_paned.set_position(333);
        let sidebar = parts.layout.wide_dividers().get().sidebar;
        assert_eq!(
            sidebar,
            Some(Divider {
                position: 333,
                extent: divided_length(&parts.main_paned),
            })
        );
        let browser = parts.layout.wide_dividers().get().browser;
        settle(
            || reflow.wide_sidebar.get().position == 333,
            "the dragged divider is remembered",
        );

        // In a narrow window the full layout's dividers are the ones saved.
        let narrow = gtk::Window::builder()
            .default_width(400)
            .default_height(700)
            .build();
        wide.set_child(gtk::Widget::NONE);
        narrow.set_child(Some(root));
        narrow.present();
        settle(|| reflow.level.get() == 3, "the narrowest layout applies");
        parts.main_paned.set_position(50);
        for _ in 0..3 {
            next_frame(root);
        }
        let saved = parts.layout.wide_dividers().get();
        assert_eq!(saved.sidebar, sidebar);
        assert_eq!(saved.browser, browser);
        narrow.destroy();
        wide.destroy();
    }

    /// A window that opens narrow keeps the saved dividers for the full
    /// layout, and puts them back once it's wide enough.
    pub fn a_window_that_opens_narrow_keeps_the_saved_dividers() {
        let parts = fixture(&[]);
        let reflow = &parts.layout.reflow;
        let saved = PaneDividers {
            sidebar: Some(Divider {
                position: 300,
                extent: 1200,
            }),
            browser: Some(Divider {
                position: 240,
                extent: 760,
            }),
        };
        parts.layout.restore_dividers(saved);
        let root = parts.layout.root();
        let window = gtk::Window::builder()
            .default_width(400)
            .default_height(700)
            .child(root)
            .build();
        window.present();
        settle(
            || reflow.level.get() == 3 && reflow.pending.get().is_none(),
            "the narrowest layout applies",
        );
        assert_eq!(parts.layout.wide_dividers().get(), saved);
        assert_eq!(
            PaneDividers::default(),
            fixture(&[]).layout.wide_dividers().get()
        );

        let wide = gtk::Window::builder()
            .default_width(1000)
            .default_height(700)
            .build();
        window.set_child(gtk::Widget::NONE);
        wide.set_child(Some(root));
        wide.present();
        settle(
            || reflow.level.get() == 0 && reflow.pending.get().is_none(),
            "the full layout comes back",
        );
        next_frame(root);
        assert_eq!(
            parts.main_paned.position(),
            wide_position(saved.sidebar.unwrap(), divided_length(&parts.main_paned)),
            "the sidebar has the share it was saved with"
        );
        wide.destroy();
        window.destroy();
    }

    /// Run the main loop until `widget` has drawn another frame.
    fn next_frame(widget: &impl IsA<gtk::Widget>) {
        let drawn = Rc::new(std::cell::Cell::new(false));
        let done = drawn.clone();
        widget.add_tick_callback(move |_, _| {
            done.set(true);
            gtk::glib::ControlFlow::Break
        });
        widget.queue_draw();
        settle(|| drawn.get(), "a frame is drawn");
    }

    fn is_in(widget: &impl IsA<gtk::Widget>, parent: &impl IsA<gtk::Widget>) -> bool {
        widget.as_ref().parent().as_ref() == Some(parent.as_ref())
    }

    fn tab_bar(browser: &gtk::Box) -> gtk::Widget {
        browser
            .first_child()
            .and_then(|search| search.next_sibling())
            .expect("the tab row follows the search entry")
    }

    fn tabs(browser: &gtk::Box) -> Vec<gtk::ToggleButton> {
        let row = tab_bar(browser)
            .downcast::<gtk::ScrolledWindow>()
            .expect("the tab row scrolls")
            .child()
            .and_then(|viewport| viewport.first_child())
            .expect("the tab row holds its tabs");
        children(&row)
            .into_iter()
            .filter_map(|tab| tab.downcast().ok())
            .collect()
    }

    fn panes(panes_box: &gtk::Box) -> Vec<gtk::Box> {
        children(panes_box.upcast_ref())
            .into_iter()
            .filter_map(|pane| pane.downcast().ok())
            .collect()
    }

    fn open_panes(panes: &[gtk::Box]) -> Vec<usize> {
        (0..panes.len())
            .filter(|&index| panes[index].get_visible())
            .collect()
    }

    fn list_selection(pane: &gtk::Box) -> gtk::SingleSelection {
        pane.last_child()
            .and_downcast::<gtk::ScrolledWindow>()
            .and_then(|scrolled| scrolled.child())
            .and_downcast::<gtk::ListView>()
            .and_then(|list| list.model())
            .and_downcast()
            .expect("a pane lists its rows")
    }

    fn children(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        let mut children = Vec::new();
        let mut child = widget.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            children.push(widget);
        }
        children
    }

    fn has_label(widget: &gtk::Widget, text: &str) -> bool {
        find_label(widget, text).is_some()
    }

    fn find_label(widget: &gtk::Widget, text: &str) -> Option<gtk::Label> {
        widget
            .downcast_ref::<gtk::Label>()
            .filter(|label| label.text() == text)
            .cloned()
            .or_else(|| {
                children(widget)
                    .iter()
                    .find_map(|child| find_label(child, text))
            })
    }

    fn has_image(widget: &gtk::Widget, icon: &str) -> bool {
        widget
            .downcast_ref::<gtk::Image>()
            .is_some_and(|image| image.icon_name().as_deref() == Some(icon))
            || children(widget).iter().any(|child| has_image(child, icon))
    }

    fn title_column(view: &gtk::ColumnView) -> gtk::ColumnViewColumn {
        columns(view)
            .into_iter()
            .find(|column| column.id().as_deref() == Some("Title"))
            .expect("the track list has a Title column")
    }

    fn visible_columns(view: &gtk::ColumnView) -> Vec<String> {
        columns(view)
            .into_iter()
            .filter(gtk::ColumnViewColumn::is_visible)
            .filter_map(|column| column.id().map(String::from))
            .collect()
    }

    fn columns(view: &gtk::ColumnView) -> Vec<gtk::ColumnViewColumn> {
        view.columns()
            .iter::<gtk::ColumnViewColumn>()
            .filter_map(Result::ok)
            .collect()
    }

    fn settle(done: impl Fn() -> bool, what: &str) {
        let context = gtk::glib::MainContext::default();
        for _ in 0..5_000 {
            if done() {
                return;
            }
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("timed out waiting until {what}");
    }
}
