//! Header bar — playback controls, the EQ button, now-playing widget,
//! progress, volume, menu.
//!
//! Follows modern GNOME app patterns (Ptyxis-style): a primary `MenuButton`
//! with a `gio::Menu` popover on the right, rather than a legacy hamburger.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::{glib, Align};

/// Repeat button cycles through these modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

/// Interactive widgets exposed for the integration bridge to drive.
pub struct HeaderBarWidgets {
    pub header: adw::HeaderBar,
    pub play_button: gtk::Button,
    pub prev_button: gtk::Button,
    pub next_button: gtk::Button,
    pub repeat_button: gtk::ToggleButton,
    pub repeat_mode: Rc<Cell<RepeatMode>>,
    pub shuffle_button: gtk::ToggleButton,
    pub equalizer_button: gtk::ToggleButton,
    pub album_art: gtk::Image,
    pub title_label: gtk::Label,
    pub artist_label: gtk::Label,
    pub progress: gtk::Scale,
    pub progress_adj: gtk::Adjustment,
    pub position_label: gtk::Label,
    pub duration_label: gtk::Label,
    pub volume_scale: gtk::Scale,
    pub volume_adj: gtk::Adjustment,
    pub output_button: gtk::MenuButton,
    pub output_list: gtk::ListBox,
    /// Containers the narrow layouts rearrange (see `ui::narrow`).
    pub playback_box: gtk::Box,
    pub now_playing: NowPlaying,
    pub progress_box: gtk::Box,
    pub volume_box: gtk::Box,
    pub right_box: gtk::Box,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SliderAccessibleOrientation {
    Horizontal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SliderAccessibilityPlan {
    playback_position_label: String,
    volume_label: String,
    orientation: SliderAccessibleOrientation,
}

fn slider_accessibility_plan(locale: &str) -> SliderAccessibilityPlan {
    SliderAccessibilityPlan {
        playback_position_label: rust_i18n::t!("header.playback_position", locale = locale)
            .into_owned(),
        volume_label: rust_i18n::t!("header.volume", locale = locale).into_owned(),
        orientation: SliderAccessibleOrientation::Horizontal,
    }
}

fn expose_slider_accessibility(progress: &gtk::Scale, volume: &gtk::Scale, locale: &str) {
    let plan = slider_accessibility_plan(locale);
    let orientation = match plan.orientation {
        SliderAccessibleOrientation::Horizontal => gtk::Orientation::Horizontal,
    };
    progress.update_property(&[
        gtk::accessible::Property::Label(&plan.playback_position_label),
        gtk::accessible::Property::Orientation(orientation),
    ]);
    volume.update_property(&[
        gtk::accessible::Property::Label(&plan.volume_label),
        gtk::accessible::Property::Orientation(orientation),
    ]);
}

/// Show Play, or Pause while `playing`, as the play button's icon, tooltip,
/// and accessible name. This also removes the buffering spinner.
pub fn show_play_button_state(button: &gtk::Button, playing: bool) {
    let (icon, name) = if playing {
        (
            "media-playback-pause-symbolic",
            rust_i18n::t!("header.pause"),
        )
    } else {
        (
            "media-playback-start-symbolic",
            rust_i18n::t!("header.play"),
        )
    };
    button.set_child(Option::<&gtk::Widget>::None);
    button.set_icon_name(icon);
    button.set_tooltip_text(Some(&name));
    button.update_property(&[gtk::accessible::Property::Label(&name)]);
}

/// Whether the play button offers Pause, that is, whether music is playing.
pub fn play_button_shows_pause(button: &gtk::Button) -> bool {
    button.icon_name().as_deref() == Some("media-playback-pause-symbolic")
}

/// The EQ button's icon, bundled with the app (see `ui::icons`): GNOME's icon
/// theme has no equalizer icon.
pub const EQUALIZER_ICON: &str = "io.github.jm2.tributary-equalizer-symbolic";

/// Show on the EQ button whether the equalizer is on by toggling it, the way
/// Repeat and Shuffle show theirs, rather than with a style class a theme
/// may restyle.
pub fn show_equalizer_state(button: &gtk::ToggleButton, enabled: bool) {
    button.set_active(enabled);
}

/// Build the full header bar and return all interactive widgets.
pub fn build_header_bar() -> HeaderBarWidgets {
    // ── Left: Playback Controls ──────────────────────────────────────
    let btn_prev = gtk::Button::builder()
        .icon_name("media-skip-backward-symbolic")
        .tooltip_text(rust_i18n::t!("header.previous").as_ref())
        .build();

    let btn_play = gtk::Button::builder()
        .css_classes(["suggested-action", "circular"])
        .build();
    show_play_button_state(&btn_play, false);

    let btn_next = gtk::Button::builder()
        .icon_name("media-skip-forward-symbolic")
        .tooltip_text(rust_i18n::t!("header.next").as_ref())
        .build();

    let repeat_mode: Rc<Cell<RepeatMode>> = Rc::new(Cell::new(RepeatMode::Off));
    let btn_repeat = gtk::ToggleButton::new();
    apply_repeat_mode(&btn_repeat, RepeatMode::Off);

    // Cycle Off → All → One on each click.
    // We use a ToggleButton for the highlight but manage `active` manually.
    {
        let mode = repeat_mode.clone();
        let btn = btn_repeat.clone();
        btn_repeat.connect_clicked(move |_| {
            // The toggle already flipped `active` before this handler runs.
            // Determine the next mode from the PREVIOUS mode, not from
            // the toggle state, so we cycle correctly through 3 states.
            let next = match mode.get() {
                RepeatMode::Off => RepeatMode::All,
                RepeatMode::All => RepeatMode::One,
                RepeatMode::One => RepeatMode::Off,
            };
            mode.set(next);
            apply_repeat_mode(&btn, next);
        });
    }

    let btn_shuffle = gtk::ToggleButton::builder()
        .icon_name("media-playlist-shuffle-symbolic")
        .tooltip_text(rust_i18n::t!("header.shuffle").as_ref())
        .build();

    // Opens the Equalizer window, which keeps the button's toggled state in
    // step with its switch. A toggle button with an action leaves `active`
    // alone on a click, so only `show_equalizer_state` changes it.
    let equalizer_title = rust_i18n::t!("equalizer.title");
    let btn_equalizer = gtk::ToggleButton::builder()
        .icon_name(EQUALIZER_ICON)
        .tooltip_text(equalizer_title.as_ref())
        .action_name("win.show-equalizer")
        .build();
    btn_equalizer.update_property(&[gtk::accessible::Property::Label(&equalizer_title)]);

    let playback_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .valign(Align::Center)
        .build();
    playback_box.append(&btn_prev);
    playback_box.append(&btn_play);
    playback_box.append(&btn_next);
    playback_box.append(&btn_repeat);
    playback_box.append(&btn_shuffle);
    playback_box.append(&btn_equalizer);

    // ── Center: Now Playing ──────────────────────────────────────────
    let album_art = gtk::Image::builder()
        .icon_name("audio-x-generic-symbolic")
        .pixel_size(NOW_PLAYING_ART_SIZE)
        .css_classes(["album-art-placeholder"])
        .build();

    // No width limit: the labels take what the header has left, and cut
    // their text short only when that runs out.
    let title_label = gtk::Label::builder()
        .label(rust_i18n::t!("app.not_playing").as_ref())
        .css_classes(["heading"])
        .halign(Align::Start)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();

    let artist_label = gtk::Label::builder()
        .label("")
        .css_classes(["dim-label", "now-playing-detail"])
        .halign(Align::Start)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build();

    let text_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .valign(Align::Center)
        .spacing(0)
        .build();
    text_box.append(&title_label);
    text_box.append(&artist_label);

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .build();
    content.append(&album_art);
    content.append(&text_box);
    let now_playing = NowPlaying::new(&content);
    attach_jump_to_playing(now_playing.upcast_ref());
    attach_now_playing_tooltip(now_playing.upcast_ref(), &title_label, &artist_label);

    // ── Right: Progress + Volume + Menu ──────────────────────────────
    let position_label = gtk::Label::builder()
        .label("0:00")
        .css_classes(["dim-label", "caption", "numeric"])
        .width_chars(5)
        .halign(Align::End)
        .valign(Align::Center)
        .build();

    let progress_adj = gtk::Adjustment::new(0.0, 0.0, 1.0, 1000.0, 10000.0, 0.0);
    let progress = gtk::Scale::builder()
        .orientation(gtk::Orientation::Horizontal)
        .draw_value(false)
        .hexpand(false)
        .width_request(200)
        .valign(Align::Center)
        .adjustment(&progress_adj)
        .build();
    progress.add_css_class("progress-scrubber");

    let duration_label = gtk::Label::builder()
        .label("0:00")
        .css_classes(["dim-label", "caption", "numeric"])
        .width_chars(5)
        .halign(Align::Start)
        .valign(Align::Center)
        .build();

    let progress_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .valign(Align::Center)
        .build();
    progress_box.append(&position_label);
    progress_box.append(&progress);
    progress_box.append(&duration_label);

    // Volume: use a Scale + speaker icon since VolumeButton is deprecated in GTK 4.10+
    let volume_icon = gtk::Image::builder()
        .icon_name("audio-volume-high-symbolic")
        .build();
    let volume_adj = gtk::Adjustment::new(1.0, 0.0, 1.0, 0.05, 0.1, 0.0);
    let volume_scale = gtk::Scale::builder()
        .orientation(gtk::Orientation::Horizontal)
        .draw_value(false)
        .width_request(80)
        .valign(Align::Center)
        .adjustment(&volume_adj)
        .build();

    // GtkScale exposes its native value/range and keyboard controls. Give
    // each otherwise-unlabelled scale a stable, localized accessible name so
    // assistive technology can distinguish playback position from volume.
    expose_slider_accessibility(&progress, &volume_scale, &rust_i18n::locale());

    let volume_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(2)
        .valign(Align::Center)
        .build();
    volume_box.append(&volume_icon);
    volume_box.append(&volume_scale);

    // ── Output selector (iTunes AirPlay-style) ───────────────────────
    // A MenuButton with a Popover containing a ListBox of output
    // destinations.  "My Computer" is always present; MPD sinks are
    // added/removed dynamically via the "+" button at the bottom.
    let output_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();

    // Default "My Computer" row — always present, always first.
    let local_row = build_output_row(
        &rust_i18n::t!("header.my_computer"),
        "audio-speakers-symbolic",
        true,
    );
    output_list.append(&local_row);

    let add_output_btn = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .css_classes(["flat"])
        .tooltip_text(rust_i18n::t!("header.add_output").as_ref())
        .halign(Align::Center)
        .build();

    let output_popover_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(4)
        .margin_top(8)
        .margin_bottom(8)
        .margin_start(8)
        .margin_end(8)
        .build();
    output_popover_box.append(&output_list);
    output_popover_box.append(&add_output_btn);

    let output_popover = gtk::Popover::builder().child(&output_popover_box).build();

    let output_button = gtk::MenuButton::builder()
        .icon_name("audio-speakers-symbolic")
        .popover(&output_popover)
        .tooltip_text(rust_i18n::t!("header.output").as_ref())
        .valign(Align::Center)
        .build();

    let menu_btn = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&primary_menu(&rust_i18n::locale()))
        .tooltip_text(rust_i18n::t!("header.main_menu").as_ref())
        .primary(true)
        .valign(Align::Center)
        .build();

    let right_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(4)
        .valign(Align::Center)
        .build();
    right_box.append(&progress_box);
    right_box.append(&volume_box);

    // ── Assemble ─────────────────────────────────────────────────────
    let header = adw::HeaderBar::builder().title_widget(&now_playing).build();

    header.pack_start(&playback_box);
    header.pack_end(&menu_btn);
    header.pack_end(&output_button);
    header.pack_end(&right_box);

    HeaderBarWidgets {
        header,
        play_button: btn_play,
        prev_button: btn_prev,
        next_button: btn_next,
        repeat_button: btn_repeat,
        repeat_mode,
        shuffle_button: btn_shuffle,
        equalizer_button: btn_equalizer,
        album_art,
        title_label,
        artist_label,
        progress,
        progress_adj,
        position_label,
        duration_label,
        volume_scale,
        volume_adj,
        output_button,
        output_list,
        playback_box,
        now_playing,
        progress_box,
        volume_box,
        right_box,
    }
}

/// The primary menu (Ptyxis-style), labelled for `locale`.
fn primary_menu(locale: &str) -> gtk::gio::Menu {
    let menu = gtk::gio::Menu::new();
    let section = gtk::gio::Menu::new();
    for (key, action) in [
        ("header.jump_to_playing_menu", "win.jump-to-playing"),
        ("header.rescan_library", "win.rescan-library"),
        ("header.equalizer_menu", "win.show-equalizer"),
        ("header.preferences_menu", "win.show-preferences"),
        ("header.about_menu", "app.about"),
    ] {
        section.append(
            Some(rust_i18n::t!(key, locale = locale).as_ref()),
            Some(action),
        );
    }
    menu.append_section(None, &section);
    let section = gtk::gio::Menu::new();
    section.append(
        Some(rust_i18n::t!("header.quit_menu", locale = locale).as_ref()),
        Some("app.quit"),
    );
    menu.append_section(None, &section);
    menu
}

/// Show `mode` on the repeat button: its icon, tooltip, and highlight.
pub fn apply_repeat_mode(button: &gtk::ToggleButton, mode: RepeatMode) {
    let (icon, tooltip, active) = match mode {
        RepeatMode::Off => ("media-playlist-repeat-symbolic", "header.repeat_off", false),
        RepeatMode::All => ("media-playlist-repeat-symbolic", "header.repeat_all", true),
        RepeatMode::One => (
            "media-playlist-repeat-song-symbolic",
            "header.repeat_one",
            true,
        ),
    };
    button.set_icon_name(icon);
    button.set_tooltip_text(Some(rust_i18n::t!(tooltip).as_ref()));
    button.set_active(active);
}

// ── Output selector helpers ─────────────────────────────────────────────

/// Build a single row for the output selector popover.
///
/// Each row shows an icon, the output name, and a checkmark image that
/// is visible only for the currently active output.
pub fn build_output_row(name: &str, icon_name: &str, active: bool) -> gtk::Box {
    let row = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(8)
        .margin_start(4)
        .margin_end(4)
        .margin_top(4)
        .margin_bottom(4)
        .build();

    let icon = gtk::Image::builder().icon_name(icon_name).build();

    let label = gtk::Label::builder()
        .label(name)
        .hexpand(true)
        .halign(Align::Start)
        .build();

    let check = gtk::Image::builder()
        .icon_name("object-select-symbolic")
        .visible(active)
        .build();
    check.set_widget_name("output-check");

    row.append(&icon);
    row.append(&label);
    row.append(&check);
    row
}

/// The side of the now-playing artwork, in pixels. With the padding
/// `style.css` gives it, the artwork is as tall as the header's buttons.
pub const NOW_PLAYING_ART_SIZE: i32 = 26;

/// What [`NowPlaying`] asks for as its natural width in the header: more
/// than any header has room for.
const FILL_TITLE_SLOT: i32 = 1 << 16;

mod imp {
    use super::*;

    /// Holds one child, the box with the artwork and the text. A widget
    /// with a layout manager, as `GtkBox` has, is measured by that manager,
    /// never by `measure` below.
    #[derive(Debug, Default)]
    pub struct NowPlaying;

    #[glib::object_subclass]
    impl ObjectSubclass for NowPlaying {
        const NAME: &'static str = "TributaryNowPlaying";
        type Type = super::NowPlaying;
        type ParentType = gtk::Widget;
    }

    impl ObjectImpl for NowPlaying {
        fn constructed(&self) {
            self.parent_constructed();
            // Its natural width depends on where it is, and the narrow
            // layouts move it between the header and their bottom bar.
            self.obj()
                .connect_notify_local(Some("parent"), |this, _| this.queue_resize());
        }

        fn dispose(&self) {
            while let Some(child) = self.obj().first_child() {
                child.unparent();
            }
        }
    }

    impl WidgetImpl for NowPlaying {
        fn request_mode(&self) -> gtk::SizeRequestMode {
            self.obj()
                .first_child()
                .map_or(gtk::SizeRequestMode::ConstantSize, |child| {
                    child.request_mode()
                })
        }

        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let obj = self.obj();
            let Some(child) = obj.first_child() else {
                return (0, 0, -1, -1);
            };
            let (minimum, natural, minimum_baseline, natural_baseline) =
                child.measure(orientation, for_size);
            // `AdwHeaderBar` gives its title what's left between the
            // buttons at each end, up to the title's natural width, and
            // centers it when that is less. Asking for more than there is
            // fills that gap every time, so the artwork stays beside the
            // playback buttons and the text doesn't move with its length.
            // The minimum is unchanged, so the window can still get as
            // narrow. In the narrow layouts' bottom bar it asks for no more
            // than it shows.
            let in_header = obj.ancestor(adw::HeaderBar::static_type()).is_some();
            if orientation == gtk::Orientation::Horizontal && in_header {
                return (
                    minimum,
                    natural.max(FILL_TITLE_SLOT),
                    minimum_baseline,
                    natural_baseline,
                );
            }
            (minimum, natural, minimum_baseline, natural_baseline)
        }

        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            if let Some(child) = self.obj().first_child() {
                child.allocate(width, height, baseline, None);
            }
        }
    }
}

glib::wrapper! {
    /// The now-playing area: the artwork, then the title over the artist and
    /// album. In the header it fills the space between the buttons.
    pub struct NowPlaying(ObjectSubclass<imp::NowPlaying>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl NowPlaying {
    /// Show `content`, the box with the artwork and the text.
    fn new(content: &gtk::Box) -> Self {
        let this: Self = glib::Object::builder()
            .property("valign", Align::Center)
            .property("css-classes", ["now-playing"].to_value())
            .build();
        content.set_parent(&this);
        this
    }
}

/// The now-playing tooltip, in Pango markup: the whole title, artist and
/// album, which the header may have cut short, then what a click does.
/// `None` while nothing is playing, which leaves just the click hint.
fn now_playing_tooltip_markup(title: &str, detail: &str, hint: &str) -> Option<String> {
    if detail.is_empty() {
        return None;
    }
    Some(format!(
        "<b>{}</b>\n{}\n<small>{}</small>",
        glib::markup_escape_text(title),
        glib::markup_escape_text(detail),
        glib::markup_escape_text(hint)
    ))
}

/// Hovering over the now-playing area shows the full title, artist and
/// album with the click hint `attach_jump_to_playing` sets.
fn attach_now_playing_tooltip(
    now_playing: &gtk::Widget,
    title_label: &gtk::Label,
    artist_label: &gtk::Label,
) {
    let (title_label, artist_label) = (title_label.downgrade(), artist_label.downgrade());
    now_playing.connect_query_tooltip(move |now_playing, _, _, _, tooltip| {
        let (Some(title), Some(detail)) = (title_label.upgrade(), artist_label.upgrade()) else {
            return false;
        };
        let hint = now_playing.tooltip_text().unwrap_or_default();
        match now_playing_tooltip_markup(&title.label(), &detail.label(), &hint) {
            Some(markup) => {
                tooltip.set_markup(Some(&markup));
                true
            }
            // The plain click hint.
            None => false,
        }
    });
}

/// Clicking the now-playing area runs `win.jump-to-playing`, like Ctrl+J.
/// It acts on release so a drag still moves the window: the header bar's
/// window handle claims a drag, which cancels this gesture.
fn attach_jump_to_playing(now_playing: &gtk::Widget) {
    now_playing.set_tooltip_text(Some(rust_i18n::t!("header.jump_to_playing").as_ref()));
    now_playing.set_cursor_from_name(Some("pointer"));
    let gesture = gtk::GestureClick::new();
    gesture.set_button(gtk::gdk::BUTTON_PRIMARY);
    gesture.connect_released(|gesture, n_press, _, _| {
        if n_press != 1 {
            return;
        }
        if let Some(widget) = gesture.widget() {
            let _ = widget.activate_action("win.jump-to-playing", None);
        }
    });
    now_playing.add_controller(gesture);
}

/// GTK-touching contracts folded into the crate's single consolidated
/// GTK-initializing test (browser.rs `gtk_widget_contracts_hold_on_one_session`);
/// see `ui::widget_test_session`. Mirrors the caller's macOS gate so these
/// helpers are never dead code there.
#[cfg(all(test, not(target_os = "macos")))]
pub mod widget_tests {
    use super::*;

    /// The play button's tooltip follows its icon, so it never offers Play
    /// while playing.
    pub fn play_button_tooltip_follows_state() {
        let button = gtk::Button::new();
        for (playing, icon, key) in [
            (true, "media-playback-pause-symbolic", "header.pause"),
            (false, "media-playback-start-symbolic", "header.play"),
        ] {
            show_play_button_state(&button, playing);
            assert_eq!(play_button_shows_pause(&button), playing);
            assert_eq!(button.icon_name().as_deref(), Some(icon));
            assert_eq!(
                button.tooltip_text().as_deref(),
                Some(rust_i18n::t!(key).as_ref())
            );
        }
    }

    /// The EQ button follows Shuffle, opens the Equalizer window, is named
    /// for assistive technology, and its icon is found in the app's icons.
    pub fn equalizer_button_follows_shuffle() {
        let widgets = build_header_bar();
        let button = &widgets.equalizer_button;
        assert_eq!(
            widgets.shuffle_button.next_sibling().as_ref(),
            Some(button.upcast_ref::<gtk::Widget>())
        );
        assert!(button.next_sibling().is_none(), "the last playback button");
        assert_eq!(button.action_name().as_deref(), Some("win.show-equalizer"));
        assert_eq!(button.icon_name().as_deref(), Some(EQUALIZER_ICON));
        assert_eq!(button.tooltip_text().as_deref(), Some("Equalizer"));
        assert!(gtk::test_accessible_has_property(
            button,
            gtk::AccessibleProperty::Label
        ));
        assert!(!button.is_active());
        show_equalizer_state(button, true);
        assert!(button.is_active());
        show_equalizer_state(button, false);
        assert!(!button.is_active());

        // Only the app's icon folder, as a development build adds it.
        let theme = gtk::IconTheme::new();
        let icons = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("data/icons");
        theme.set_search_path(&[icons.as_path()]);
        theme.set_theme_name(Some("hicolor"));
        assert!(theme.has_icon(EQUALIZER_ICON));
    }

    /// A single click on the now-playing area runs the jump action; the
    /// second press of a double-click does not run it again.
    pub fn now_playing_click_jumps_to_playing() {
        let now_playing: gtk::Widget = gtk::Box::new(gtk::Orientation::Horizontal, 0).upcast();
        attach_jump_to_playing(&now_playing);
        assert_eq!(
            now_playing.tooltip_text().as_deref(),
            Some("Jump to Playing Track")
        );

        let jumps = Rc::new(Cell::new(0));
        let action = gtk::gio::SimpleAction::new("jump-to-playing", None);
        {
            let jumps = Rc::clone(&jumps);
            action.connect_activate(move |_, _| jumps.set(jumps.get() + 1));
        }
        let group = gtk::gio::SimpleActionGroup::new();
        group.add_action(&action);
        now_playing.insert_action_group("win", Some(&group));

        let gesture = now_playing
            .observe_controllers()
            .iter::<gtk::glib::Object>()
            .filter_map(Result::ok)
            .find_map(|controller| controller.downcast::<gtk::GestureClick>().ok())
            .expect("a click gesture");
        assert_eq!(gesture.button(), gtk::gdk::BUTTON_PRIMARY);
        gesture.emit_by_name::<()>("released", &[&1i32, &0.0f64, &0.0f64]);
        assert_eq!(jumps.get(), 1);
        gesture.emit_by_name::<()>("released", &[&2i32, &0.0f64, &0.0f64]);
        assert_eq!(jumps.get(), 1);
    }

    const LONG_TITLE: &str = "Symphony No. 9 in D Minor, Op. 125 \"Choral\": IV. Presto \u{2013} \
        Allegro assai (Live at the Royal Albert Hall, 2012 Remaster)";
    const LONG_DETAIL: &str = "Berliner Philharmoniker, Herbert von Karajan \u{2014} \
        Beethoven: The Nine Symphonies (Deluxe Anniversary Edition)";

    /// Show a track the way `playback::update_now_playing_ui` does.
    fn show_track(widgets: &HeaderBarWidgets, title: &str, detail: &str) {
        widgets.title_label.set_label(title);
        widgets.artist_label.set_label(detail);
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

    /// The now-playing text uses the room between the header's buttons, and
    /// stays where it is when the track changes (#465). The header gets as
    /// narrow with a long title as with none, and outside the header the
    /// area asks for no more width than it shows.
    pub fn now_playing_fills_the_header_between_its_buttons() {
        let widgets = build_header_bar();
        let header = widgets.header.clone();
        let narrowest = header.measure(gtk::Orientation::Horizontal, -1).0;
        show_track(&widgets, LONG_TITLE, LONG_DETAIL);
        assert_eq!(
            header.measure(gtk::Orientation::Horizontal, -1).0,
            narrowest,
            "a long title doesn't widen the narrowest header"
        );

        let window = gtk::Window::builder()
            .default_width(1200)
            .default_height(200)
            .child(&header)
            .build();
        window.present();
        settle(
            || header.width() >= 1100 && widgets.title_label.width() > 0,
            "the header is laid out",
        );
        let bounds = |widget: &gtk::Widget| {
            widget
                .compute_bounds(&header)
                .expect("the widget is in the header")
        };
        let area = bounds(widgets.now_playing.upcast_ref());
        let start = bounds(widgets.playback_box.upcast_ref());
        let end = bounds(widgets.right_box.upcast_ref());
        let start_gap = area.x() - (start.x() + start.width());
        let end_gap = end.x() - (area.x() + area.width());
        assert!(
            (0.0..=12.0).contains(&start_gap) && (0.0..=12.0).contains(&end_gap),
            "the area spans the space between the buttons: {start_gap} px after \
             the playback buttons, {end_gap} px before the progress slider"
        );
        let art = bounds(widgets.album_art.upcast_ref());
        let title = bounds(widgets.title_label.upcast_ref());
        assert!(
            title.x() + title.width() >= area.x() + area.width() - 1.0,
            "the long title runs to the end of the area ({title:?} in {area:?})"
        );
        assert!(widgets.title_label.layout().is_ellipsized());

        // Another track: the artwork and text start where they did.
        show_track(&widgets, "Song", "Ada \u{2014} First");
        settle(
            || bounds(widgets.title_label.upcast_ref()).width() < title.width(),
            "the short title is laid out",
        );
        assert_eq!(bounds(widgets.now_playing.upcast_ref()), area);
        assert_eq!(bounds(widgets.album_art.upcast_ref()), art);
        assert_eq!(bounds(widgets.title_label.upcast_ref()).x(), title.x());

        window.set_child(gtk::Widget::NONE);
        window.destroy();
        header.set_title_widget(gtk::Widget::NONE);
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        bar.append(&widgets.now_playing);
        assert!(
            widgets
                .now_playing
                .measure(gtk::Orientation::Horizontal, -1)
                .1
                < FILL_TITLE_SLOT,
            "outside the header the area asks for the width of what it shows"
        );
    }

    /// Hovering shows the full title, artist and album with the click hint,
    /// and the labels have no tooltips of their own to cover it.
    pub fn now_playing_tooltip_shows_the_whole_track() {
        let widgets = build_header_bar();
        show_track(&widgets, LONG_TITLE, LONG_DETAIL);
        assert!(widgets.now_playing.has_tooltip());
        assert!(!widgets.title_label.has_tooltip());
        assert!(!widgets.artist_label.has_tooltip());
        let tooltip = gtk::glib::Object::new::<gtk::Tooltip>();
        assert!(widgets
            .now_playing
            .emit_by_name::<bool>("query-tooltip", &[&0i32, &0i32, &false, &tooltip]));
    }

    /// The header is no taller than a stock `AdwHeaderBar` showing a window
    /// title (#467): under this session's theme, then under libadwaita's
    /// stylesheet, which the app uses. Run it last: libadwaita's stylesheet
    /// stays for the rest of the session once it is initialized.
    pub fn header_is_no_taller_than_a_stock_header() {
        let display = gtk::gdk::Display::default().expect("a display");
        let app_css = gtk::CssProvider::new();
        app_css.load_from_string(include_str!("style.css"));
        gtk::style_context_add_provider_for_display(
            &display,
            &app_css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let heights = || {
            let stock = adw::HeaderBar::new();
            stock.set_title_widget(Some(&adw::WindowTitle::new("Tributary", "Music")));
            stock.pack_start(&gtk::Button::from_icon_name("media-skip-backward-symbolic"));
            stock.pack_end(&gtk::Button::from_icon_name("open-menu-symbolic"));
            let ours = build_header_bar();
            show_track(&ours, LONG_TITLE, LONG_DETAIL);
            let height =
                |header: &adw::HeaderBar| header.measure(gtk::Orientation::Vertical, 1280).1;
            (height(&stock), height(&ours.header))
        };

        let (stock, ours) = heights();
        assert!(
            ours <= stock,
            "the session's theme: {ours} px, stock {stock} px"
        );
        adw::init().expect("libadwaita initializes");
        let (stock, ours) = heights();
        assert!(
            ours <= stock,
            "libadwaita's stylesheet: {ours} px, stock {stock} px"
        );
        gtk::style_context_remove_provider_for_display(&display, &app_css);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde::Deserialize;

    use super::*;

    #[test]
    fn now_playing_tooltip_shows_the_track_and_the_click_hint() {
        assert_eq!(
            now_playing_tooltip_markup(
                "Rock & Roll <Live>",
                "Ada \u{2014} First",
                "Jump to Playing Track"
            )
            .as_deref(),
            Some(
                "<b>Rock &amp; Roll &lt;Live&gt;</b>\nAda \u{2014} First\n\
                 <small>Jump to Playing Track</small>"
            )
        );
        // Nothing playing: the area's own tooltip, the click hint, shows.
        assert_eq!(
            now_playing_tooltip_markup("Not Playing", "", "Jump to Playing Track"),
            None
        );
    }

    #[test]
    fn primary_menu_is_labelled_for_the_given_locale() {
        let menu = primary_menu("de");
        let labels: Vec<String> = (0..menu.n_items())
            .filter_map(|index| menu.item_link(index, gtk::gio::MENU_LINK_SECTION))
            .flat_map(|section| {
                (0..section.n_items())
                    .filter_map(|index| {
                        section.item_attribute_value(index, gtk::gio::MENU_ATTRIBUTE_LABEL, None)
                    })
                    .filter_map(|label| label.get::<String>())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            labels,
            [
                "Zum laufenden _Titel springen",
                "Bibliothek neu einlesen",
                "E_qualizer",
                "_Einstellungen",
                "_Über Tributary",
                "_Beenden"
            ]
        );
    }

    #[derive(Debug, Deserialize)]
    struct AccessibilityCatalog {
        header: AccessibilityHeader,
    }

    #[derive(Debug, Deserialize)]
    struct AccessibilityHeader {
        playback_position: String,
        volume: String,
    }

    #[test]
    fn slider_accessibility_plan_is_backed_by_every_yaml_catalog() {
        let locale_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("locales");

        for locale in rust_i18n::available_locales!() {
            let path = locale_dir.join(format!("{locale}.yml"));
            let yaml = std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
            let catalog: AccessibilityCatalog = serde_yaml::from_str(&yaml)
                .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
            let plan = slider_accessibility_plan(&locale);

            assert_eq!(plan.orientation, SliderAccessibleOrientation::Horizontal);
            assert!(!catalog.header.playback_position.trim().is_empty());
            assert!(!catalog.header.volume.trim().is_empty());
            assert_eq!(
                plan.playback_position_label,
                catalog.header.playback_position,
                "header.playback_position fell back instead of using {}",
                path.display()
            );
            assert_eq!(
                plan.volume_label,
                catalog.header.volume,
                "header.volume fell back instead of using {}",
                path.display()
            );
            assert_ne!(
                plan.playback_position_label, plan.volume_label,
                "the two sliders are indistinguishable for {locale}"
            );
        }
    }
}
