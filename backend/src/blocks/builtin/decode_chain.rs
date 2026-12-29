//! Shared helpers for decoded-video chains in source blocks.
//!
//! Source blocks that decode H.264 to raw video feed the GL-based vision mixer,
//! which rejects interlaced frames at `glupload`. Interlaced broadcast feeds
//! (e.g. 1080i50) must therefore be deinterlaced in the source.

use crate::gst::video_adapt::{self, Adapter, Consumer};
use gstreamer as gst;
use gstreamer::prelude::*;
use tracing::{debug, warn};

/// Whether `caps` say the video is progressive.
///
/// No `interlace-mode` field means progressive, as in GStreamer's own video
/// info. No caps at all is not an answer: the caller cannot know yet.
fn is_progressive(caps: Option<&gst::CapsRef>) -> bool {
    let Some(structure) = caps.and_then(|c| c.structure(0)) else {
        return false;
    };
    match structure.get::<&str>("interlace-mode") {
        Ok(mode) => mode == "progressive",
        Err(gst::structure::GetError::FieldNotFound { .. }) => true,
        Err(_) => false,
    }
}

/// Whether the caps a video decoder works from say the stream is progressive.
///
/// Raw caps, which the pad has once the decoder has chosen, follow
/// [`is_progressive`], as do encoded caps that state `interlace-mode`. VP8,
/// VP9 and AV1 have no interlaced coding, so their caps need not say anything
/// (#2005). Other encoded caps must say so: `h264parse` never writes
/// `interlace-mode`, it writes `coded-picture-structure=frame` or `field`, so
/// there a missing `interlace-mode` says nothing (#1971). `h265parse` writes
/// neither, so HEVC is not taken for progressive.
fn decoder_stream_is_progressive(caps: Option<&gst::CapsRef>) -> bool {
    let Some(structure) = caps.and_then(|c| c.structure(0)) else {
        return false;
    };
    if structure.name() == "video/x-raw" || structure.has_field("interlace-mode") {
        return is_progressive(caps);
    }
    if matches!(
        structure.name().as_str(),
        "video/x-vp8" | "video/x-vp9" | "video/x-av1"
    ) {
        return true;
    }
    matches!(
        structure.get::<&str>("coded-picture-structure"),
        Ok("frame")
    )
}

/// Let the video decoder that `decodebin` plugs see what `downstream` accepts.
///
/// A decoder picks its output memory before `decodebin` exposes its pad, while
/// nothing is linked behind it. Unanswered, its caps query says "anything", and
/// `vah264dec` settles on system memory and keeps it (#1888). `decodebin` asks
/// its owner through `autoplug-query` meanwhile; this answers a video decoder's
/// CAPS query with the answer of `downstream`'s sink pad, which `decodebin`'s
/// pad is linked towards later.
///
/// Only a stream known to be progressive is forwarded: an interlaced one goes
/// through `deinterlace`, which takes system memory.
pub(crate) fn forward_video_caps_queries(decodebin: &gst::Element, downstream: &gst::Element) {
    let Some(sink) = downstream.static_pad("sink") else {
        warn!(
            "{}: no sink pad, the decoder cannot see what it accepts",
            downstream.name()
        );
        return;
    };
    // Weak: the decodebin owns this closure (see CLAUDE.md).
    let sink = sink.downgrade();
    decodebin.connect("autoplug-query", false, move |values| {
        Some(answer_autoplug_query(values, &sink).to_value())
    });
}

/// The `autoplug-query` handler. `values` are decodebin, its pad, the element
/// that asks, and the query. Returns whether the query was answered. Never
/// panics: it runs in a GObject callback.
fn answer_autoplug_query(
    values: &[gst::glib::Value],
    downstream: &gst::glib::WeakRef<gst::Pad>,
) -> bool {
    let Some(pad) = values.get(1).and_then(|v| v.get::<gst::Pad>().ok()) else {
        return false;
    };
    let Some(element) = values.get(2).and_then(|v| v.get::<gst::Element>().ok()) else {
        return false;
    };
    let (Some(factory), Some(query)) = (element.factory(), values.get(3)) else {
        return false;
    };
    // `decodebin`'s pad has no caps until the decoder has made its choice, so
    // what the stream is comes from what the decoder was fed.
    let stream_caps = pad.current_caps().or_else(|| {
        element
            .static_pad("sink")
            .and_then(|sink| sink.current_caps())
    });
    with_writable_query(query, |query| {
        forward_caps_query(&factory, stream_caps.as_deref(), query, downstream)
    })
    .unwrap_or(false)
}

/// Run `f` on the query a signal argument carries, if it can be written to.
///
/// gstreamer-rs has no safe way to do this: a signal argument gives a shared
/// `&QueryRef`, or an owned `Query` whose extra reference makes the query
/// read-only for everyone, so the answer could not be written into it.
fn with_writable_query<R>(
    value: &gst::glib::Value,
    f: impl FnOnce(&mut gst::QueryRef) -> R,
) -> Option<R> {
    use gst::glib::translate::ToGlibPtr;

    if !value.is::<gst::Query>() {
        return None;
    }
    let gvalue: *const gst::glib::gobject_ffi::GValue = value.to_glib_none().0;
    // SAFETY: `value` holds a `GstQuery` (checked above), so reading its boxed
    // pointer is valid and takes no reference. The pointer is checked for null
    // and for writability (one reference, held by the emitter) before it is
    // borrowed mutably. `autoplug-query` passes it with static scope, so it is
    // the emitter's own query, alive until the emission returns; the borrow
    // ends with `f`, which cannot keep it, and nothing is owned or freed here.
    unsafe {
        let query = gst::glib::gobject_ffi::g_value_get_boxed(gvalue) as *mut gst::ffi::GstQuery;
        if query.is_null()
            || gst::ffi::gst_mini_object_is_writable(query as *mut gst::ffi::GstMiniObject) == 0
        {
            return None;
        }
        Some(f(gst::QueryRef::from_mut_ptr(query)))
    }
}

/// Answer `query` from `downstream` if it is a CAPS query of a video decoder
/// whose stream is progressive. `false` leaves it to `decodebin`.
fn forward_caps_query(
    factory: &gst::ElementFactory,
    stream_caps: Option<&gst::CapsRef>,
    query: &mut gst::QueryRef,
    downstream: &gst::glib::WeakRef<gst::Pad>,
) -> bool {
    let is_video_decoder = factory
        .metadata(gst::ELEMENT_METADATA_KLASS)
        .is_some_and(|klass| klass.contains("Decoder/Video"));
    if !is_video_decoder
        || query.type_() != gst::QueryType::Caps
        || !decoder_stream_is_progressive(stream_caps)
    {
        return false;
    }
    let Some(downstream) = downstream.upgrade() else {
        return false;
    };
    let answered = downstream.query(query);
    debug!(
        "{}: forwarded a caps query of {} downstream, answered={}",
        downstream.name(),
        factory.name(),
        answered
    );
    answered
}

/// Link a decoded raw-video source pad into the block's video output
/// `identity`, deinterlacing only when the stream may need it.
///
/// `deinterlace` runs on the CPU and takes system memory only, so a decoder in
/// front of it (`nvh264dec`) downloads every frame - even in passthrough, for a
/// progressive stream. When `raw_src` already has progressive caps, which a
/// `decodebin` pad has when it is added, the pad goes straight to `identity`
/// and the decoder can keep its frames in GPU memory for the consumer to adapt
/// (see CLAUDE.md, GStreamer Memory Formats). Interlaced caps, and a pad with
/// no caps yet (an explicit decoder before data flows), go through
/// [`link_raw_video_through_deinterlace`] as before.
///
/// A stream that turns interlaced on the same pad later is not deinterlaced; a
/// warning says so, and restarting the flow picks `deinterlace` again.
pub(crate) fn link_raw_video(
    bin: &gst::Bin,
    raw_src: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
    pad_label: &str,
) -> Result<(), String> {
    if !is_progressive(raw_src.current_caps().as_deref()) {
        return link_raw_video_through_deinterlace(bin, raw_src, identity, instance_id, pad_label);
    }

    let identity_sink = identity
        .static_pad("sink")
        .ok_or("identity has no sink pad")?;
    // EVENT probe: fires per event, never per buffer. Captures nothing but an
    // owned string.
    let label = format!("{}:{}", instance_id, pad_label);
    identity_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if let Some(gst::PadProbeData::Event(event)) = &info.data {
            if let gst::EventView::Caps(caps_event) = event.view() {
                if !is_progressive(Some(caps_event.caps())) {
                    warn!(
                        "{}: the stream turned interlaced after it started progressive, and is \
                         not deinterlaced. Restart the flow to deinterlace it",
                        label
                    );
                    return gst::PadProbeReturn::Remove;
                }
            }
        }
        gst::PadProbeReturn::Ok
    });
    raw_src
        .link(&identity_sink)
        .map(|_| ())
        .map_err(|e| format!("link pad -> identity: {:?}", e))?;
    debug!(
        "{}: progressive video, linked {} straight to its output (no deinterlace)",
        instance_id, pad_label
    );
    Ok(())
}

/// What goes between a decoded pad with `caps` and `deinterlace`, which takes
/// system memory only: nothing for system memory, otherwise the download out of
/// the decoder's memory (`nvh264dec` outputs CUDA memory, #1971), pinned to
/// system memory. `available` says whether an element factory exists.
///
/// DMABuf is refused: its only way down goes through `glupload`, which does not
/// take interlaced video.
fn adapters_for_deinterlace(
    caps: &gst::CapsRef,
    available: impl Fn(&str) -> bool,
) -> Result<Vec<Adapter>, String> {
    let memory = caps
        .features(0)
        .and_then(|features| {
            features
                .iter()
                .find(|f| f.starts_with("memory:"))
                .map(|f| f.to_string())
        })
        .unwrap_or_else(|| "system memory".to_string());
    let refused = |reason: String| format!("cannot deinterlace video in {}: {}", memory, reason);
    let mut adapters = video_adapt::decide(caps, Consumer::SystemMemory, available)
        .map_err(|refusal| refused(refusal.to_string()))?;
    if adapters.contains(&Adapter::GlUpload) {
        return Err(refused(
            "glupload does not take interlaced video".to_string(),
        ));
    }
    // Pinned: `cudadownload` also outputs GL memory.
    if !adapters.is_empty() {
        adapters.push(Adapter::SystemMemoryPin);
    }
    Ok(adapters)
}

/// Whether the caps a video decoder is fed say the stream is interlaced.
/// `None` when they say neither, as before `h264parse` has seen enough of the
/// stream; see [`decoder_stream_is_progressive`] for the fields.
fn decoder_input_is_interlaced(caps: &gst::CapsRef) -> Option<bool> {
    let structure = caps.structure(0)?;
    if let Ok(mode) = structure.get::<&str>("interlace-mode") {
        return Some(mode != "progressive");
    }
    match structure.get::<&str>("coded-picture-structure") {
        Ok("field") => Some(true),
        Ok("frame") => Some(false),
        _ => None,
    }
}

/// Set `deinterlace` to `mode=interlaced` from the input caps of the decoder
/// that owns `raw_src`, when they say the stream is interlaced (#1971).
///
/// For a decoder linked before its caps are known. It picks its output memory
/// by asking `deinterlace`, which in `mode=auto` passes on what its consumer
/// takes, GPU memory included, and `nvh264dec` then chooses CUDA memory. In
/// `mode=interlaced` `deinterlace` offers system memory only. A decoder gets
/// its input caps before it picks its output, so the mode is set in time. A
/// progressive stream stays on `mode=auto` and keeps its GPU memory (#952).
fn set_deinterlace_mode_from_decoder_input(raw_src: &gst::Pad, deinterlace: &gst::Element) {
    let Some(decoder_sink) = raw_src
        .parent_element()
        .and_then(|decoder| decoder.static_pad("sink"))
    else {
        return;
    };
    // Weak: the closure lives on the decoder's pad (see CLAUDE.md).
    let deinterlace = deinterlace.downgrade();
    // EVENT probe: fires per event, never per buffer. Removed at the first CAPS
    // event that answers.
    decoder_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Caps(caps_event) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(interlaced) = decoder_input_is_interlaced(caps_event.caps()) else {
            return gst::PadProbeReturn::Ok;
        };
        if interlaced {
            if let Some(deinterlace) = deinterlace.upgrade() {
                deinterlace.set_property_from_str("mode", "interlaced");
                debug!(
                    "{}: deinterlace mode=interlaced from the decoder's input caps, before the \
                     decoder picks its output memory",
                    deinterlace.name()
                );
            }
        }
        gst::PadProbeReturn::Remove
    });
}

/// Link a decoded raw-video source pad into the block's video output `identity`
/// through a `deinterlace` element.
///
/// When `raw_src` already has caps in GPU memory, its download goes in front of
/// `deinterlace` ([`adapters_for_deinterlace`]); memory that cannot be
/// downloaded is an error, and nothing is linked. When it has no caps yet (an
/// explicit decoder), the decoder's input caps set the mode before it picks its
/// memory ([`set_deinterlace_mode_from_decoder_input`]).
///
/// A one-shot CAPS-event probe pins the deinterlace mode from the negotiated
/// `interlace-mode`: `interleaved`/`mixed` -> `mode=interlaced` (force),
/// everything else -> `mode=disabled` (explicit passthrough). Forcing is
/// required because H.264 `mixed` streams report mixed caps without flagging
/// individual buffers as interlaced, so `mode=auto` would silently pass
/// everything through (relabelling to progressive) and leave visible combing.
/// Progressive sources use `disabled` rather than `auto` so a source marked
/// progressive is never deinterlaced, even if a stray buffer is flagged.
///
/// The probe reads the element from the pad itself, so its closure captures no
/// GStreamer references — no circular-ref leak (see CLAUDE.md). EVENT probes
/// fire infrequently. Because the decision is driven by the CAPS event rather
/// than caps-at-link-time, this works for both decodebin pads (caps known at
/// pad-added) and explicit decoder pads (caps known only once data flows).
///
/// Links downstream first (up to `identity`), syncs state, then links `raw_src`
/// last so data only flows once the chain is fully connected.
///
/// `pad_label` is used only to build a unique element name.
pub(crate) fn link_raw_video_through_deinterlace(
    bin: &gst::Bin,
    raw_src: &gst::Pad,
    identity: &gst::Element,
    instance_id: &str,
    pad_label: &str,
) -> Result<(), String> {
    let name = format!("{}:deinterlace_{}", instance_id, pad_label);
    // Decided before anything is added, so a refusal leaves the bin as it was.
    // A pad with no caps yet (an explicit decoder) gets no adapter.
    let raw_caps = raw_src.current_caps();
    let adapters = match &raw_caps {
        Some(caps) => {
            let adapters = adapters_for_deinterlace(caps, video_adapt::factory_available)?;
            debug!(
                "{}: adapters in front of deinterlace: {:?} (empty: none needed)",
                name, adapters
            );
            adapters
        }
        None => Vec::new(),
    };
    let mut chain = video_adapt::build_elements(&adapters, &name)?;
    let deinterlace = gst::ElementFactory::make("deinterlace")
        .name(&name)
        .property_from_str("mode", "auto")
        // High-quality motion-adaptive method; the default `linear` softens
        // detail and leaves residual artifacts on broadcast content.
        .property_from_str("method", "yadif")
        .build()
        .map_err(|e| format!("deinterlace: {}", e))?;

    chain.push(deinterlace.clone());
    for element in &chain {
        bin.add(element)
            .map_err(|e| format!("add {}: {}", element.name(), e))?;
    }

    let deinterlace_sink = deinterlace
        .static_pad("sink")
        .ok_or("deinterlace has no sink pad")?;
    let deinterlace_src = deinterlace
        .static_pad("src")
        .ok_or("deinterlace has no src pad")?;
    let identity_sink = identity
        .static_pad("sink")
        .ok_or("identity has no sink pad")?;

    // Force real deinterlacing for interlaced/mixed sources once caps arrive.
    deinterlace_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, |pad, info| {
        let Some(gst::PadProbeData::Event(event)) = &info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let gst::EventView::Caps(caps_event) = event.view() else {
            return gst::PadProbeReturn::Ok;
        };
        let interlace_mode = caps_event
            .caps()
            .structure(0)
            .and_then(|s| s.get::<String>("interlace-mode").ok());
        let interlaced = matches!(
            interlace_mode.as_deref(),
            Some("interleaved") | Some("mixed")
        );
        // Force deinterlacing for interlaced/mixed; explicit passthrough
        // otherwise (never deinterlace a source marked progressive).
        let mode = if interlaced { "interlaced" } else { "disabled" };
        if let Some(element) = pad.parent().and_then(|p| p.downcast::<gst::Element>().ok()) {
            element.set_property_from_str("mode", mode);
            debug!(
                "{}: deinterlace mode={} (source interlace-mode={:?})",
                element.name(),
                mode,
                interlace_mode
            );
        }
        gst::PadProbeReturn::Remove
    });

    // Link downstream first: adapters -> deinterlace -> identity
    deinterlace_src
        .link(&identity_sink)
        .map_err(|e| format!("link deinterlace -> identity: {:?}", e))?;
    for pair in chain.windows(2) {
        pair[0]
            .link(&pair[1])
            .map_err(|e| format!("link {}: {}", pair[1].name(), e))?;
    }

    for element in chain.iter().rev() {
        element
            .sync_state_with_parent()
            .map_err(|e| format!("sync {}: {}", element.name(), e))?;
    }

    // Link source pad last to start data flow only when the chain is ready
    let first_sink = chain
        .first()
        .and_then(|element| element.static_pad("sink"))
        .ok_or("deinterlace chain has no sink pad")?;
    raw_src
        .link(&first_sink)
        .map_err(|e| format!("link pad -> deinterlace chain: {:?}", e))?;

    // No data has flowed yet, so the probe is in place before the first caps.
    if raw_caps.is_none() {
        set_deinterlace_mode_from_decoder_input(raw_src, &deinterlace);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::str::FromStr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A bin with the block's output `identity`, and a source pad carrying
    /// `caps` as a sticky event, the way a `decodebin` pad does when added.
    fn setup(caps: Option<&str>) -> (gst::Bin, gst::Pad, gst::Element) {
        gst::init().unwrap();
        let bin = gst::Bin::new();
        let identity = gst::ElementFactory::make("identity").build().unwrap();
        bin.add(&identity).unwrap();
        let src = gst::Pad::builder(gst::PadDirection::Src)
            .name("src_0")
            .build();
        src.set_active(true).unwrap();
        if let Some(caps) = caps {
            // Sticky events are stored on the pad even while it is unlinked.
            src.push_event(gst::event::StreamStart::new("test"));
            src.push_event(gst::event::Caps::new(&gst::Caps::from_str(caps).unwrap()));
            assert!(src.current_caps().is_some());
        }
        (bin, src, identity)
    }

    fn has_deinterlace(bin: &gst::Bin) -> bool {
        bin.children()
            .iter()
            .any(|e| e.factory().is_some_and(|f| f.name() == "deinterlace"))
    }

    fn peer_element(pad: &gst::Pad) -> Option<gst::Element> {
        pad.peer().and_then(|p| p.parent_element())
    }

    /// The fix: a progressive pad goes straight to the output, so nothing on
    /// the CPU sits between a GPU decoder and the consumer.
    #[test]
    fn progressive_video_skips_deinterlace() {
        for caps in [
            "video/x-raw, format=NV12, width=1280, height=720, interlace-mode=progressive",
            "video/x-raw(memory:CUDAMemory), format=NV12, interlace-mode=progressive",
            // No interlace-mode field means progressive.
            "video/x-raw, format=NV12, width=1280, height=720",
        ] {
            let (bin, src, identity) = setup(Some(caps));
            link_raw_video(&bin, &src, &identity, "test", "src_0").unwrap();
            assert!(!has_deinterlace(&bin), "{}", caps);
            assert_eq!(peer_element(&src).as_ref(), Some(&identity), "{}", caps);
        }
    }

    #[test]
    fn interlaced_video_is_deinterlaced() {
        for mode in ["interleaved", "mixed"] {
            let caps = format!("video/x-raw, format=NV12, interlace-mode={}", mode);
            let (bin, src, identity) = setup(Some(&caps));
            link_raw_video(&bin, &src, &identity, "test", "src_0").unwrap();
            assert!(has_deinterlace(&bin), "{}", mode);
            assert_ne!(peer_element(&src).as_ref(), Some(&identity), "{}", mode);
        }
    }

    /// An explicit decoder's pad has no caps until data flows, so it keeps
    /// `deinterlace`, which decides on the CAPS event as before.
    #[test]
    fn a_pad_without_caps_is_deinterlaced() {
        let (bin, src, identity) = setup(None);
        link_raw_video(&bin, &src, &identity, "test", "src_0").unwrap();
        assert!(has_deinterlace(&bin));
    }

    fn raw_caps(memory: &str) -> gst::Caps {
        let caps = format!("video/x-raw{}, format=NV12, interlace-mode=mixed", memory);
        gst::Caps::from_str(&caps).unwrap()
    }

    /// `deinterlace` takes system memory only, so GPU memory is downloaded in
    /// front of it (#1971).
    #[test]
    fn interlaced_gpu_memory_is_downloaded_before_deinterlace() {
        gst::init().unwrap();
        for (memory, download) in [
            ("(memory:CUDAMemory)", Adapter::CudaDownload),
            ("(memory:D3D12Memory)", Adapter::D3d12Download),
            ("(memory:D3D11Memory)", Adapter::D3d11Download),
            ("(memory:GLMemory)", Adapter::GlDownload),
        ] {
            assert_eq!(
                adapters_for_deinterlace(&raw_caps(memory), |_| true),
                Ok(vec![download, Adapter::SystemMemoryPin]),
                "{}",
                memory
            );
        }
        assert_eq!(
            adapters_for_deinterlace(&raw_caps(""), |_| true),
            Ok(Vec::new())
        );
    }

    #[test]
    fn memory_that_cannot_be_deinterlaced_is_refused_by_name() {
        gst::init().unwrap();
        for memory in ["memory:DMABuf", "memory:SomethingElse"] {
            let caps = raw_caps(&format!("({})", memory));
            let error = adapters_for_deinterlace(&caps, |_| true).unwrap_err();
            assert!(error.contains(memory), "{}", error);
        }
        let cuda = raw_caps("(memory:CUDAMemory)");
        let error = adapters_for_deinterlace(&cuda, |_| false).unwrap_err();
        assert!(error.contains("cudadownload"), "{}", error);
    }

    /// What `nvh264dec` gives for an interlaced stream. Which branch runs
    /// depends on whether nvcodec registered its elements on this machine.
    #[test]
    fn an_interlaced_cuda_pad_is_not_linked_straight_to_deinterlace() {
        let (bin, src, identity) = setup(Some(
            "video/x-raw(memory:CUDAMemory), format=NV12, interlace-mode=mixed",
        ));
        let installed = factory("cudadownload").is_some();
        let result = link_raw_video(&bin, &src, &identity, "test", "src_0");
        if installed {
            result.unwrap();
            let first = peer_element(&src).and_then(|e| e.factory());
            assert_eq!(
                first.map(|f| f.name().to_string()).as_deref(),
                Some("cudadownload")
            );
            assert!(has_deinterlace(&bin));
        } else {
            let error = result.unwrap_err();
            assert!(error.contains("cudadownload"), "{}", error);
            assert!(!src.is_linked());
            assert!(!has_deinterlace(&bin));
        }
    }

    /// The download linked in front of `deinterlace`, with GL memory: CI has
    /// `gldownload` and no nvcodec elements. No GL context is needed while the
    /// bin is in NULL (#1971).
    #[test]
    fn an_interlaced_gl_pad_is_downloaded_then_deinterlaced() {
        if !require_elements(&["gldownload", "capsfilter", "deinterlace", "identity"]) {
            return;
        }
        let (bin, src, identity) = setup(Some(
            "video/x-raw(memory:GLMemory), format=NV12, interlace-mode=mixed",
        ));

        link_raw_video(&bin, &src, &identity, "test", "src_0").unwrap();

        let mut chain = Vec::new();
        let mut next = peer_element(&src);
        while let Some(element) = next {
            chain.push(element.factory().unwrap().name().to_string());
            next = element.static_pad("src").and_then(|pad| peer_element(&pad));
        }
        assert_eq!(
            chain,
            ["gldownload", "capsfilter", "deinterlace", "identity"]
        );
    }

    const DMABUF: &str = "video/x-raw(memory:DMABuf), format=DMA_DRM";

    /// A downstream sink pad that takes DMABuf, counting the CAPS queries that
    /// reach it.
    fn dmabuf_downstream() -> (gst::Pad, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let caps = gst::Caps::from_str(DMABUF).unwrap();
        let pad = gst::Pad::builder(gst::PadDirection::Sink)
            .name("sink")
            .query_function(move |_pad, _parent, query| match query.view_mut() {
                gst::QueryViewMut::Caps(q) => {
                    count.fetch_add(1, Ordering::SeqCst);
                    q.set_result(&caps);
                    true
                }
                _ => false,
            })
            .build();
        pad.set_active(true).unwrap();
        (pad, asked)
    }

    fn factory(name: &str) -> Option<gst::ElementFactory> {
        gst::init().unwrap();
        let found = gst::ElementFactory::find(name);
        if found.is_none() {
            // `writeln!`, so the line shows for a passing test too.
            let _ = writeln!(std::io::stderr(), "SKIP: {} is missing", name);
        }
        found
    }

    fn h264(interlace_mode: &str) -> gst::Caps {
        let caps = format!("video/x-h264, interlace-mode={}", interlace_mode);
        gst::Caps::from_str(&caps).unwrap()
    }

    #[test]
    fn a_video_decoders_caps_query_is_answered_by_downstream() {
        let Some(decoder) = factory("avdec_h264") else {
            return;
        };
        let (downstream, asked) = dmabuf_downstream();
        let mut query: gst::Query = gst::query::Caps::new(None).into();

        assert!(forward_caps_query(
            &decoder,
            Some(&h264("progressive")),
            query.make_mut(),
            &downstream.downgrade(),
        ));

        assert_eq!(asked.load(Ordering::SeqCst), 1);
        let gst::QueryView::Caps(answer) = query.view() else {
            panic!("not a caps query");
        };
        assert_eq!(
            answer.result_owned(),
            Some(gst::Caps::from_str(DMABUF).unwrap())
        );
    }

    #[test]
    fn other_queries_elements_and_streams_are_not_forwarded() {
        let Some(decoder) = factory("avdec_h264") else {
            return;
        };
        let (downstream, asked) = dmabuf_downstream();
        let weak = downstream.downgrade();
        let progressive = h264("progressive");
        let caps_query = || -> gst::Query { gst::query::Caps::new(None).into() };

        for name in ["identity", "avdec_aac", "h264parse", "tsdemux"] {
            let Some(other) = factory(name) else {
                continue;
            };
            let mut query = caps_query();
            assert!(
                !forward_caps_query(&other, Some(&progressive), query.make_mut(), &weak),
                "{}",
                name
            );
        }

        let mut latency: gst::Query = gst::query::Latency::new().into();
        assert!(!forward_caps_query(
            &decoder,
            Some(&progressive),
            latency.make_mut(),
            &weak,
        ));

        for mode in ["interleaved", "mixed"] {
            let mut query = caps_query();
            assert!(
                !forward_caps_query(&decoder, Some(&h264(mode)), query.make_mut(), &weak),
                "{}",
                mode
            );
        }

        let mut query = caps_query();
        assert!(!forward_caps_query(&decoder, None, query.make_mut(), &weak));
        assert_eq!(asked.load(Ordering::SeqCst), 0);

        drop(downstream);
        let mut query = caps_query();
        assert!(!forward_caps_query(
            &decoder,
            Some(&progressive),
            query.make_mut(),
            &weak,
        ));
    }

    /// A query someone else also holds is read-only and must be left alone.
    #[test]
    fn a_shared_query_is_not_borrowed_mutably() {
        gst::init().unwrap();
        let query: gst::Query = gst::query::Caps::new(None).into();
        let value = query.to_value();
        assert!(with_writable_query(&value, |_| ()).is_none());
        drop(query);
        assert!(with_writable_query(&value, |_| ()).is_some());
        assert!(with_writable_query(&1i32.to_value(), |_| ()).is_none());
    }

    /// Whether all of `names` are there. Where CI sets
    /// `STROM_REQUIRE_GST_PLUGINS`, a missing one is a failure, not a skip.
    fn require_elements(names: &[&str]) -> bool {
        gst::init().unwrap();
        for name in names {
            if gst::ElementFactory::find(name).is_none() {
                assert!(
                    strom_types::env::var_opt("STROM_REQUIRE_GST_PLUGINS").is_none(),
                    "STROM_REQUIRE_GST_PLUGINS is set but {} is missing",
                    name
                );
                let _ = writeln!(std::io::stderr(), "SKIP: {} is missing", name);
                return false;
            }
        }
        true
    }

    /// The caps at the end of `chain`, fed 30 frames of raw progressive video.
    fn caps_after(chain: &str) -> gst::Caps {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=30 ! video/x-raw,format=I420,width=320,height=240 \
             ! {} ! fakesink name=sink",
            chain
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = pipeline.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        let caps = pipeline
            .by_name("sink")
            .and_then(|sink| sink.static_pad("sink"))
            .and_then(|pad| pad.current_caps());
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(
                message.as_ref().map(|m| m.view()),
                Some(gst::MessageView::Eos(_))
            ),
            "no EOS from {}: {:?}",
            chain,
            message
        );
        caps.unwrap_or_else(|| panic!("no caps after {}", chain))
    }

    /// The caps `h264parse` gives a decoder for what `x264enc` makes of
    /// `source`, after MPEG-TS. Linked directly to the encoder, `h264parse`
    /// keeps the `interlace-mode` the encoder set, which an MPEG-TS input does
    /// not have (#1971).
    fn parsed_h264_caps(source: &str) -> gst::Caps {
        caps_after(&format!(
            "{} ! video/x-h264,stream-format=byte-stream ! mpegtsmux ! tsdemux ! h264parse",
            source
        ))
    }

    /// Whether a video decoder fed `stream_caps` has its caps query forwarded,
    /// and how often downstream was asked.
    fn forwarded(decoder: &gst::ElementFactory, stream_caps: &gst::Caps) -> (bool, usize) {
        let (downstream, asked) = dmabuf_downstream();
        let mut query: gst::Query = gst::query::Caps::new(None).into();
        let answered = forward_caps_query(
            decoder,
            Some(stream_caps),
            query.make_mut(),
            &downstream.downgrade(),
        );
        (answered, asked.load(Ordering::SeqCst))
    }

    /// `h264parse` writes no `interlace-mode`, so an interlaced stream must not
    /// pass for progressive: `deinterlace` cannot take the decoder's DMABuf
    /// (#1971).
    #[test]
    fn an_interlaced_stream_from_h264parse_is_not_forwarded() {
        if !require_elements(&[
            "videotestsrc",
            "interlace",
            "x264enc",
            "mpegtsmux",
            "tsdemux",
            "h264parse",
            "avdec_h264",
        ]) {
            return;
        }
        let decoder = gst::ElementFactory::find("avdec_h264").unwrap();
        let caps = parsed_h264_caps("interlace field-pattern=2:2 ! x264enc interlaced=true");
        let structure = caps.structure(0).unwrap();
        assert!(!structure.has_field("interlace-mode"), "{}", caps);
        assert_eq!(
            structure.get::<&str>("coded-picture-structure").ok(),
            Some("field"),
            "{}",
            caps
        );

        assert_eq!(forwarded(&decoder, &caps), (false, 0), "{}", caps);
    }

    /// The counterpart: a progressive stream keeps the forwarding (#1888).
    #[test]
    fn a_progressive_stream_from_h264parse_is_forwarded() {
        if !require_elements(&[
            "videotestsrc",
            "x264enc",
            "mpegtsmux",
            "tsdemux",
            "h264parse",
            "avdec_h264",
        ]) {
            return;
        }
        let decoder = gst::ElementFactory::find("avdec_h264").unwrap();
        let caps = parsed_h264_caps("x264enc");
        let structure = caps.structure(0).unwrap();
        assert!(!structure.has_field("interlace-mode"), "{}", caps);
        assert_eq!(
            structure.get::<&str>("coded-picture-structure").ok(),
            Some("frame"),
            "{}",
            caps
        );

        assert_eq!(forwarded(&decoder, &caps), (true, 1), "{}", caps);
    }

    /// `caps` are named `name`, say nothing about interlacing, and a decoder
    /// fed them has its caps query forwarded.
    fn assert_silent_caps_are_forwarded(name: &str, caps: &gst::Caps) {
        let structure = caps.structure(0).unwrap();
        assert_eq!(structure.name().as_str(), name, "{}", caps);
        assert!(!structure.has_field("interlace-mode"), "{}", caps);
        assert!(!structure.has_field("coded-picture-structure"), "{}", caps);
        let decoder = gst::ElementFactory::find("avdec_h264").unwrap();
        assert_eq!(forwarded(&decoder, caps), (true, 1), "{}", caps);
    }

    /// The WHIP Input path: no parser, the depayloader makes the caps (#2005).
    #[test]
    fn a_vp8_stream_from_the_depayloader_is_forwarded() {
        if !require_elements(&[
            "videotestsrc",
            "vp8enc",
            "rtpvp8pay",
            "rtpvp8depay",
            "avdec_h264",
        ]) {
            return;
        }
        let caps = caps_after("vp8enc deadline=1 ! rtpvp8pay ! rtpvp8depay");
        assert_silent_caps_are_forwarded("video/x-vp8", &caps);
    }

    /// Linked directly to the encoder, `vp9parse` and `av1parse` keep the
    /// `interlace-mode=progressive` the encoder set, so these two tests put RTP
    /// between them, as a network input does.
    #[test]
    fn a_vp9_stream_from_vp9parse_is_forwarded() {
        if !require_elements(&[
            "videotestsrc",
            "vp9enc",
            "rtpvp9pay",
            "rtpvp9depay",
            "vp9parse",
            "avdec_h264",
        ]) {
            return;
        }
        let caps = caps_after("vp9enc deadline=1 ! rtpvp9pay ! rtpvp9depay ! vp9parse");
        assert_silent_caps_are_forwarded("video/x-vp9", &caps);
    }

    #[test]
    fn an_av1_stream_from_av1parse_is_forwarded() {
        gst::init().unwrap();
        // `rtpav1pay` and `rtpav1depay` are in the RTP plugin Strom links in.
        crate::gst::register_rtp_plugin();
        // Either software AV1 encoder will do.
        let (encoder, launch) = if gst::ElementFactory::find("svtav1enc").is_some() {
            ("svtav1enc", "svtav1enc")
        } else {
            ("av1enc", "av1enc cpu-used=8")
        };
        if !require_elements(&[
            "videotestsrc",
            encoder,
            "av1parse",
            "rtpav1pay",
            "rtpav1depay",
            "avdec_h264",
        ]) {
            return;
        }
        let caps = caps_after(&format!(
            "{} ! av1parse ! rtpav1pay ! rtpav1depay ! av1parse",
            launch
        ));
        assert_silent_caps_are_forwarded("video/x-av1", &caps);
    }

    /// HEVC can be interlaced, and `h265parse` puts nothing in the caps that
    /// tells the two apart: it takes a stream without a `pic_struct` SEI for
    /// progressive (`gsth265parse.c`) without saying so. CI has no interlaced
    /// HEVC source (`x265enc` has no interlaced mode), so HEVC is not forwarded
    /// (#2005).
    #[test]
    fn a_progressive_stream_from_h265parse_is_not_forwarded() {
        if !require_elements(&[
            "videotestsrc",
            "x265enc",
            "mpegtsmux",
            "tsdemux",
            "h265parse",
            "avdec_h264",
        ]) {
            return;
        }
        let decoder = gst::ElementFactory::find("avdec_h264").unwrap();
        let caps = caps_after(
            "x265enc ! video/x-h265,stream-format=byte-stream ! mpegtsmux ! tsdemux ! h265parse",
        );
        let structure = caps.structure(0).unwrap();
        assert_eq!(structure.name().as_str(), "video/x-h265", "{}", caps);
        assert!(!structure.has_field("interlace-mode"), "{}", caps);
        assert!(!structure.has_field("coded-picture-structure"), "{}", caps);

        assert_eq!(forwarded(&decoder, &caps), (false, 0), "{}", caps);
    }

    #[test]
    fn encoded_caps_must_say_progressive_and_raw_caps_need_not() {
        if !require_elements(&["avdec_h264"]) {
            return;
        }
        let decoder = gst::ElementFactory::find("avdec_h264").unwrap();
        for (caps, expected) in [
            ("video/x-h264, stream-format=byte-stream", false),
            ("video/x-h264, coded-picture-structure=field", false),
            // A stated interlace-mode wins.
            (
                "video/x-h264, interlace-mode=mixed, coded-picture-structure=frame",
                false,
            ),
            // The same for the codecs that need not say anything.
            ("video/x-vp8, interlace-mode=interleaved", false),
            ("video/x-vp8, interlace-mode=mixed", false),
            ("video/x-vp9, interlace-mode=interleaved", false),
            ("video/x-vp9, interlace-mode=mixed", false),
            ("video/x-av1, interlace-mode=interleaved", false),
            ("video/x-av1, interlace-mode=mixed", false),
            // The decoder's output, when it asks again after choosing.
            ("video/x-raw, format=NV12", true),
        ] {
            let caps = gst::Caps::from_str(caps).unwrap();
            assert_eq!(forwarded(&decoder, &caps).0, expected, "{}", caps);
        }
    }

    #[test]
    fn a_decoders_input_caps_say_whether_the_stream_is_interlaced() {
        if !require_elements(&[
            "videotestsrc",
            "interlace",
            "x264enc",
            "mpegtsmux",
            "tsdemux",
            "h264parse",
        ]) {
            return;
        }
        let interlaced = parsed_h264_caps("interlace field-pattern=2:2 ! x264enc interlaced=true");
        assert_eq!(
            decoder_input_is_interlaced(&interlaced),
            Some(true),
            "{}",
            interlaced
        );
        let progressive = parsed_h264_caps("x264enc");
        assert_eq!(
            decoder_input_is_interlaced(&progressive),
            Some(false),
            "{}",
            progressive
        );
        let silent = gst::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .build();
        assert_eq!(decoder_input_is_interlaced(&silent), None);
    }

    /// `deinterlace`'s mode, and whether its sink takes GL memory, at the
    /// moment an explicit decoder gets the caps of what `source` encodes. The
    /// chain is built as EFP/SRT Input builds it, and runs to EOS.
    fn deinterlace_when_the_decoder_gets_its_caps(source: &str) -> (String, bool) {
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=30 ! video/x-raw,format=I420,width=320,height=240 \
             ! {} ! video/x-h264,stream-format=byte-stream ! mpegtsmux ! tsdemux \
             ! h264parse name=parse",
            source
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let decoder = gst::ElementFactory::make("avdec_h264").build().unwrap();
        let identity = gst::ElementFactory::make("identity").build().unwrap();
        let sink = gst::ElementFactory::make("fakesink").build().unwrap();
        pipeline.add_many([&decoder, &identity, &sink]).unwrap();
        pipeline.by_name("parse").unwrap().link(&decoder).unwrap();
        identity.link(&sink).unwrap();

        let decoder_src = decoder.static_pad("src").unwrap();
        link_raw_video_through_deinterlace(
            pipeline.upcast_ref::<gst::Bin>(),
            &decoder_src,
            &identity,
            "test",
            "src_0",
        )
        .unwrap();

        // Added after the call, so it runs after the probe under test.
        let seen = Arc::new(Mutex::new(None));
        let record = seen.clone();
        let deinterlace = pipeline.by_name("test:deinterlace_src_0").unwrap();
        let deinterlace = deinterlace.downgrade();
        let decoder_sink = decoder.static_pad("sink").unwrap();
        decoder_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            let Some(gst::PadProbeData::Event(event)) = &info.data else {
                return gst::PadProbeReturn::Ok;
            };
            let gst::EventView::Caps(caps_event) = event.view() else {
                return gst::PadProbeReturn::Ok;
            };
            let structure = caps_event.caps().structure(0);
            if !structure.is_some_and(|s| s.has_field("coded-picture-structure")) {
                return gst::PadProbeReturn::Ok;
            }
            let deinterlace = deinterlace.upgrade().unwrap();
            let mode = deinterlace.property_value("mode").serialize().unwrap();
            let gl = gst::Caps::from_str("video/x-raw(memory:GLMemory)").unwrap();
            let takes_gl = !deinterlace
                .static_pad("sink")
                .unwrap()
                .query_caps(Some(&gl))
                .is_empty();
            *record.lock().unwrap() = Some((mode.to_string(), takes_gl));
            gst::PadProbeReturn::Remove
        });

        pipeline.set_state(gst::State::Playing).unwrap();
        let message = pipeline.bus().unwrap().timed_pop_filtered(
            gst::ClockTime::from_seconds(20),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        );
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(
            matches!(
                message.as_ref().map(|m| m.view()),
                Some(gst::MessageView::Eos(_))
            ),
            "no EOS from {}: {:?}",
            source,
            message
        );
        let seen = seen.lock().unwrap().take();
        seen.expect("the decoder got no H.264 caps")
    }

    /// GL memory stands in for CUDA, which CI has no elements for:
    /// `mode=interlaced` refuses every GPU memory alike (#1971).
    #[test]
    fn an_interlaced_stream_sets_the_mode_before_the_decoder_picks_its_memory() {
        if !require_elements(&[
            "videotestsrc",
            "interlace",
            "x264enc",
            "mpegtsmux",
            "tsdemux",
            "h264parse",
            "avdec_h264",
            "deinterlace",
            "identity",
            "fakesink",
        ]) {
            return;
        }
        let seen = deinterlace_when_the_decoder_gets_its_caps(
            "interlace field-pattern=2:2 ! x264enc interlaced=true",
        );
        assert_eq!(seen, ("interlaced".to_string(), false));
    }

    /// The counterpart: progressive video stays on `mode=auto`, so a GPU
    /// decoder keeps its frames in GPU memory (#952).
    #[test]
    fn a_progressive_stream_leaves_the_decoder_its_gpu_memory() {
        if !require_elements(&[
            "videotestsrc",
            "x264enc",
            "mpegtsmux",
            "tsdemux",
            "h264parse",
            "avdec_h264",
            "deinterlace",
            "identity",
            "fakesink",
        ]) {
            return;
        }
        let seen = deinterlace_when_the_decoder_gets_its_caps("x264enc");
        assert_eq!(seen, ("auto".to_string(), true));
    }
}
