//! The pinned curiosa-video owns playbin3 and its element-setup signal.
//! Use GStreamer's bin-add hook to set the DASH buffering threshold before
//! it creates tracks. This process only plays Ephemera's own presentations.

use gstreamer::{self as gst, glib, prelude::*, subclass::prelude::*};

glib::wrapper! {
    pub struct DashBuffering(ObjectSubclass<Hook>) @extends gst::Tracer, gst::Object;
}

#[derive(Default)]
pub struct Hook;

#[glib::object_subclass]
impl ObjectSubclass for Hook {
    const NAME: &'static str = "EphemeraDashBuffering";
    type Type = DashBuffering;
    type ParentType = gst::Tracer;
}

impl ObjectImpl for Hook {
    fn constructed(&self) {
        self.parent_constructed();
        self.register_hook(TracerHook::BinAddPre);
    }
}

impl GstObjectImpl for Hook {}

impl TracerImpl for Hook {
    fn bin_add_pre(&self, _: u64, _: &gst::Bin, element: &gst::Element) {
        #[cfg(feature = "hardware-check")]
        crate::hardware::track(element);
        // The automatic threshold in 1.28.9 is ten seconds even for
        // a dynamic MPD. A flushing rate seek three seconds from live
        // would stop the player until seven more seconds arrive.
        if element.factory().is_some_and(|f| f.name() == "dashdemux2")
            && element.has_property_with_type("low-watermark-time", u64::static_type())
        {
            element.set_property("low-watermark-time", gst::ClockTime::SECOND.nseconds());
        }
    }
}
