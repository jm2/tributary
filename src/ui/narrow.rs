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
use super::header_bar::HeaderBarWidgets;
use super::objects::SourceObject;
use super::preferences::AppConfig;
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
    pub app_config: &'a Rc<RefCell<AppConfig>>,
    pub active_source_key: &'a Rc<RefCell<String>>,
}

/// The tracklist's context menu, which the window builds after the layout.
/// A long press on a row opens it.
type TrackMenuSlot = Rc<RefCell<Option<ContextMenuPopupFn>>>;

pub struct NarrowLayout {
    root: FittedBin,
    track_menu: TrackMenuSlot,
}

struct Reflow {
    header: adw::HeaderBar,
    window_title: adw::WindowTitle,
    now_playing: gtk::Box,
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

/// Where a divider was, and the length its pane divided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Divider {
    position: i32,
    /// See [`divided_length`]; 0 if the pane hasn't been laid out in the
    /// full layout.
    extent: i32,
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

        Self { root, track_menu }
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
        if self.browser.is_visible() {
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
