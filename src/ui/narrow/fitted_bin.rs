//! A breakpoint bin that is never shorter than its content.
//!
//! libadwaita gives a bin with breakpoints no minimum size of its own, so that
//! it can get narrower than the layout it's about to replace; its size request
//! takes over. The layouts here change with the width only, so the height
//! needn't give way: this bin keeps its content's minimum height, and the
//! window can't be made shorter than what it shows.

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib;

mod imp {
    use super::*;

    #[derive(Debug, Default)]
    pub struct FittedBin;

    #[glib::object_subclass]
    impl ObjectSubclass for FittedBin {
        const NAME: &'static str = "TributaryFittedBin";
        type Type = super::FittedBin;
        type ParentType = adw::BreakpointBin;
    }

    impl ObjectImpl for FittedBin {}

    impl WidgetImpl for FittedBin {
        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            let (minimum, natural, minimum_baseline, natural_baseline) =
                self.parent_measure(orientation, for_size);
            if orientation == gtk::Orientation::Horizontal {
                return (minimum, natural, minimum_baseline, natural_baseline);
            }
            // The same measure the bin checks before it allocates its child,
            // which overflows, cut off, when it gets less.
            let content = self
                .obj()
                .child()
                .map_or(0, |child| child.measure(gtk::Orientation::Vertical, -1).0);
            (
                minimum.max(content),
                natural.max(content),
                minimum_baseline,
                natural_baseline,
            )
        }
    }

    impl BreakpointBinImpl for FittedBin {}
}

glib::wrapper! {
    pub struct FittedBin(ObjectSubclass<imp::FittedBin>)
        @extends adw::BreakpointBin, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl FittedBin {
    pub fn new() -> Self {
        glib::Object::new()
    }
}
