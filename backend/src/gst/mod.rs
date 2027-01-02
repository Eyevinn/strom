//! GStreamer integration.

pub(crate) mod aac_delay;
pub(crate) mod aggregator_start;
mod block_expansion;
pub mod buffer_age_probe;
pub mod context_forward;
pub(crate) mod control_bindings;
pub(crate) mod crop;
pub mod discovery;
pub mod download_front;
pub(crate) mod error_text;
pub mod flow_error;
pub mod frame_rate;
pub mod gl_context_threads;
pub mod gl_input_front;
pub mod gl_link;
pub mod ice_preflight;
pub mod intel_qsv;
pub mod intel_qsv_battlemage;
pub mod keyframe_request;
pub mod latency;
pub mod latency_diagnosis;
pub mod orphan_guard;
pub mod pipeline;
pub mod pipeline_bridge;
pub mod pipeline_monitor;
pub mod rtp_hdrext;
pub mod scale_front;
pub mod shaders;
pub mod software_decoder;
pub mod soup_http;
pub mod thread_priority;
pub mod thumbnail;
pub mod thumbnail_tap;
pub mod tls;
pub mod transitions;
pub mod ts_arrival_clock;
pub(crate) mod underlay;
pub mod unpremultiply;
pub mod video_adapt;
pub mod video_input_bridge;
#[cfg(feature = "voice-isolation")]
pub mod voice_isolation;
pub mod volume_ramp;
pub mod whep_probe;

/// Register the GStreamer plugins Strom links in statically (gst-plugins-rs
/// WebRTC, inter, RTP, audiofx, isobmff, strom-dsp, voice isolation with the
/// `voice-isolation` feature, and EFP with the `efp` feature). Call once, after
/// `gst::init()`, before any flow is built. Panics when a plugin fails to
/// register: the blocks that use it could not work.
///
/// Order matters for RTP. The webrtc plugin builds its table of codecs, each
/// with the payloader it will use, the first time its elements are registered,
/// and never again. `rtpav1pay` exists only in the RTP plugin here, so that
/// plugin is registered first; otherwise webrtcsink finds no AV1 payloader and
/// refuses AV1 input with "Unsupported caps" (#1252).
///
/// isobmff is the exception. GStreamer 1.28 installs its own `isobmff` plugin
/// with the same element names as Strom's fork (`isofmp4mux`, `cmafmux`, ...).
/// Registering the fork statically replaces those registry entries, so the
/// fork's elements win. If the system plugin was already loaded into this
/// process, its GTypes exist and the fork cannot register; the system plugin
/// then provides the elements, which is not a reason to stop the server.
pub fn register_static_plugins() {
    gstwebrtchttp::plugin_register_static().expect("Could not register webrtchttp plugins");
    gstrsrtp::plugin_register_static().expect("Could not register rtp plugins");
    gstrswebrtc::plugin_register_static().expect("Could not register webrtc plugins");
    gstrsinter::plugin_register_static().expect("Could not register inter plugins");
    gstrsaudiofx::plugin_register_static().expect("Could not register audiofx plugins");
    if let Err(err) = gstisobmff::plugin_register_static() {
        tracing::warn!(
            "Could not register Strom's isobmff plugin ({}); the system isobmff plugin is used instead, if one is installed",
            err
        );
    }
    register_dsp_plugins();
    #[cfg(feature = "efp")]
    gst_plugin_efp::plugin_register_static().expect("Could not register efp mux/demux plugins");
}

/// Register the built-in strom-dsp plugins, once per process. Call after `gst::init()`. Registering a
/// static plugin from two threads at once can crash, so tests that run in
/// parallel call this instead of `plugin_register_static()`. Panics when a
/// plugin fails to register.
pub fn register_dsp_plugins() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        gst_plugin_stromdsp::plugin_register_static()
            .expect("Could not register strom-dsp plugins");
        #[cfg(feature = "voice-isolation")]
        voice_isolation::register().expect("Could not register the voice isolation element");
    });
}

/// Register the linked-in RTP plugin, once per process, for tests of this crate:
/// they run in parallel, see [`register_dsp_plugins`]. The result is ignored,
/// as a system copy of the plugin may already be loaded.
#[cfg(test)]
pub(crate) fn register_rtp_plugin() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = gstrsrtp::plugin_register_static();
    });
}

/// Start GLib main loop in a background thread.
/// This is required for GStreamer bus watch callbacks to be dispatched.
pub fn start_glib_main_loop() {
    use std::sync::mpsc;

    let (tx, rx) = mpsc::channel();

    std::thread::spawn(move || {
        tracing::info!("GLib main loop thread started");
        let main_loop = gstreamer::glib::MainLoop::new(None, false);

        // Signal that the main loop is ready
        tx.send(()).ok();

        main_loop.run();
        tracing::info!("GLib main loop thread exiting");
    });

    // Wait for confirmation that the GLib main loop thread has started
    rx.recv().expect("Failed to start GLib main loop");
    tracing::info!("GLib main loop is now running");
}

pub use discovery::ElementDiscovery;
pub use intel_qsv::{demote_qsv_plugin, qsv_refusal, QSV_ENCODERS};
pub use intel_qsv_battlemage::promote_qsv_h264_on_battlemage;
pub use pipeline::{PipelineError, PipelineManager};
pub use thread_priority::{
    setup_thread_priority_handler, SessionThreadConfig, ThreadPriorityState,
};
pub use thumbnail::ThumbnailError;
pub use thumbnail_tap::{new_tap_store, ThumbnailTap, ThumbnailTapConfig, ThumbnailTapStore};
pub use transitions::{TransitionController, TransitionError, TransitionType};
