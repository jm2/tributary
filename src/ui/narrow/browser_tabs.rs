//! One browser pane at a time, picked from a row of buttons.
//!
//! The row goes between the browser's search entry and its panes: other code
//! finds those two as the box's first and last child.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;

use crate::ui::objects::BrowserItem;
use crate::ui::preferences::{self, AppConfig};

/// The height of an open pane.
pub(super) const PANE_HEIGHT: i32 = 200;

pub(super) struct BrowserTabs {
    browser: gtk::Box,
    panes_box: gtk::Box,
    bar: gtk::ScrolledWindow,
    tabs: Vec<(gtk::ToggleButton, gtk::Box)>,
    titles: Vec<String>,
    app_config: Rc<RefCell<AppConfig>>,
    enabled: Cell<bool>,
    applying: Cell<bool>,
    queued: Cell<bool>,
}

impl BrowserTabs {
    pub(super) fn new(browser: &gtk::Box, app_config: &Rc<RefCell<AppConfig>>) -> Rc<Self> {
        let panes_box = browser
            .last_child()
            .and_downcast::<gtk::Box>()
            .expect("the browser ends with its panes");
        let row = gtk::Box::builder()
            .spacing(6)
            .margin_start(8)
            .margin_end(8)
            .margin_bottom(4)
            .homogeneous(true)
            .build();
        let mut tabs = Vec::new();
        let mut titles = Vec::new();
        let mut child = panes_box.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            let Ok(pane) = widget.downcast::<gtk::Box>() else {
                continue; // a gutter
            };
            let title = pane
                .first_child()
                .and_downcast::<gtk::Label>()
                .map(|label| label.text())
                .unwrap_or_default();
            let tab = gtk::ToggleButton::builder()
                .label(title.as_str())
                .can_shrink(true)
                .build();
            row.append(&tab);
            titles.push(title.to_string());
            tabs.push((tab, pane));
        }
        let bar = gtk::ScrolledWindow::builder()
            .child(&row)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .hscrollbar_policy(gtk::PolicyType::External)
            .visible(false)
            .build();
        browser.insert_child_after(&bar, browser.first_child().as_ref());

        let this = Rc::new(Self {
            browser: browser.clone(),
            panes_box,
            bar,
            tabs,
            titles,
            app_config: Rc::clone(app_config),
            enabled: Cell::new(false),
            applying: Cell::new(false),
            queued: Cell::new(false),
        });
        for (index, (tab, _)) in this.tabs.iter().enumerate() {
            let weak = Rc::downgrade(&this);
            tab.connect_toggled(move |tab| {
                if let Some(this) = weak.upgrade() {
                    this.toggled(index, tab.is_active());
                }
            });
        }
        // Preferences and source switches show panes and gutters by the saved
        // configuration; put the single pane back once they're done.
        let mut child = this.panes_box.first_child();
        while let Some(widget) = child {
            child = widget.next_sibling();
            let weak = Rc::downgrade(&this);
            widget.connect_visible_notify(move |_| {
                if let Some(this) = weak.upgrade() {
                    if this.enabled.get() && !this.applying.get() {
                        this.queue_apply();
                    }
                }
            });
        }
        // A closed pane's button names what it filters by.
        for list in this.lists() {
            if let Some(selection) = list.model().and_downcast::<gtk::SingleSelection>() {
                let weak = Rc::downgrade(&this);
                selection.connect_selected_item_notify(move |_| {
                    if let Some(this) = weak.upgrade() {
                        this.name_tabs();
                    }
                });
            }
        }
        this
    }

    fn name_tabs(&self) {
        // The folder pane's selection is not its filter, so leave it out.
        for (index, (tab, _)) in self.tabs.iter().enumerate().take(3) {
            let title = self.titles[index].as_str();
            if let Some(picked) = self.picked(index) {
                tab.add_css_class("accent");
                tab.set_label(&picked);
                // Still say which pane it is.
                tab.set_tooltip_text(Some(title));
                tab.update_property(&[gtk::accessible::Property::Description(title)]);
            } else {
                tab.remove_css_class("accent");
                tab.set_label(title);
                tab.set_tooltip_text(None);
                tab.reset_property(gtk::AccessibleProperty::Description);
            }
        }
    }

    /// The panes' list views, in display order.
    fn lists(&self) -> Vec<gtk::ListView> {
        self.tabs
            .iter()
            .filter_map(|(_, pane)| {
                pane.last_child()
                    .and_downcast::<gtk::ScrolledWindow>()?
                    .child()
                    .and_downcast::<gtk::ListView>()
            })
            .collect()
    }

    /// What pane `index` filters by: its selected row, unless that's "All".
    fn picked(&self, index: usize) -> Option<String> {
        let selection = self
            .lists()
            .get(index)?
            .model()
            .and_downcast::<gtk::SingleSelection>()?;
        (selection.selected() > 0)
            .then(|| selection.selected_item())?
            .and_downcast::<BrowserItem>()
            .map(|item| item.label())
    }

    pub(super) fn set_enabled(self: &Rc<Self>, enabled: bool) {
        if self.enabled.replace(enabled) == enabled {
            return;
        }
        self.bar.set_visible(enabled);
        self.panes_box
            .set_height_request(if enabled { PANE_HEIGHT } else { -1 });
        for (_, pane) in &self.tabs {
            if let Some(title) = pane.first_child() {
                title.set_visible(!enabled); // the button names the pane
            }
        }
        if enabled {
            self.apply();
        } else {
            let shown = self.browser.get_visible();
            self.panes_box.set_visible(true);
            preferences::update_browser_visibility(
                &self.browser,
                &self.app_config.borrow().browser_views,
            );
            self.browser.set_visible(shown);
        }
    }

    fn toggled(self: &Rc<Self>, index: usize, active: bool) {
        if self.applying.get() {
            return;
        }
        self.applying.set(true);
        if active {
            for (other, (tab, _)) in self.tabs.iter().enumerate() {
                tab.set_active(other == index);
            }
        }
        self.applying.set(false);
        self.apply();
    }

    /// [`apply`](Self::apply) once whoever is showing panes is done: they go
    /// through the panes and gutters one by one.
    fn queue_apply(self: &Rc<Self>) {
        if self.queued.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        // Ahead of the next frame, so the configuration's panes aren't drawn.
        gtk::glib::idle_add_local_full(gtk::glib::Priority::HIGH_IDLE, move || {
            if let Some(this) = weak.upgrade() {
                this.queued.set(false);
                if this.enabled.get() {
                    this.apply();
                }
            }
            gtk::glib::ControlFlow::Break
        });
    }

    fn apply(self: &Rc<Self>) {
        // Preferences shows and hides panes while it still holds the
        // configuration, so wait until it lets go.
        let Ok(views) = self
            .app_config
            .try_borrow()
            .map(|config| config.browser_views.clone())
        else {
            self.queue_apply();
            return;
        };
        self.applying.set(true);
        let wanted = [views.genre, views.artist, views.album, views.folder];
        for ((tab, _), wanted) in self.tabs.iter().zip(wanted) {
            tab.set_visible(wanted);
            if !wanted {
                tab.set_active(false);
            }
        }
        let mut child = self.panes_box.first_child();
        while let Some(widget) = child {
            if widget.is::<gtk::Separator>() {
                widget.set_visible(false);
            }
            child = widget.next_sibling();
        }
        for (tab, pane) in &self.tabs {
            pane.set_visible(tab.is_active());
        }
        let open = self.tabs.iter().any(|(tab, _)| tab.is_active());
        self.panes_box.set_visible(open);
        self.applying.set(false);
    }
}
