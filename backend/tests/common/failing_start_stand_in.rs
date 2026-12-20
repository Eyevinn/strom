//! A stand-in for an element that cannot start: its NULL to READY transition
//! posts a `LibraryError::Init` error, as `nvh264enc` does when no NVENC
//! session opens, and fails. The element has no pads.
//!
//! Include it with `#[path = "..."] mod stand_in;` in the test that needs it,
//! and register it under the factory name the test wants with
//! [`register`].

use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;

/// The error text the stand-in posts, as `nvh264enc` words it.
pub const ERROR_TEXT: &str = "Could not initialize supporting library";

mod imp {
    use super::*;
    use std::sync::LazyLock;

    #[derive(Default)]
    pub struct FailingStart;

    #[glib::object_subclass]
    impl ObjectSubclass for FailingStart {
        const NAME: &'static str = "StromTestFailingStartStandIn";
        type Type = super::FailingStart;
        type ParentType = gst::Element;
    }

    impl ObjectImpl for FailingStart {}
    impl GstObjectImpl for FailingStart {}

    impl ElementImpl for FailingStart {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static META: LazyLock<gst::subclass::ElementMetadata> = LazyLock::new(|| {
                gst::subclass::ElementMetadata::new(
                    "Failing start stand-in",
                    "Filter/Video",
                    "Test stand-in for an element that cannot open its library",
                    "Strom tests",
                )
            });
            Some(&META)
        }

        fn change_state(
            &self,
            transition: gst::StateChange,
        ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
            if transition == gst::StateChange::NullToReady {
                gst::element_imp_error!(self, gst::LibraryError::Init, ("{}", super::ERROR_TEXT));
                return Err(gst::StateChangeError);
            }
            self.parent_change_state(transition)
        }
    }
}

glib::wrapper! {
    pub struct FailingStart(ObjectSubclass<imp::FailingStart>)
        @extends gst::Element, gst::Object;
}

/// Register the stand-in as element factory `name`, once per name, and say
/// whether `name` is now the stand-in. False when the registry already has an
/// element of that name that is not the stand-in (a real plugin on this host).
///
/// Registered once and never removed: `Registry::remove_feature` frees the
/// factory while the element class keeps a plain pointer to it.
pub fn register(name: &str) -> bool {
    gst::init().expect("GStreamer initialises");
    if gst::ElementFactory::find(name).is_none() {
        gst::Element::register(None, name, gst::Rank::NONE, FailingStart::static_type())
            .expect("register the failing-start stand-in");
    }
    gst::ElementFactory::find(name).is_some_and(|f| f.element_type() == FailingStart::static_type())
}
