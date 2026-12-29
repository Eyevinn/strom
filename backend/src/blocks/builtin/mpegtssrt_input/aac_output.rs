//! What feeds `audio_enc_out_k` with `encoded_audio_codec: "aac"`: AAC-LC
//! 48 kHz, whatever the caller sends.
//!
//! Each demuxer stream an output carries gets a `tee` for its AAC, fed one of
//! two ways:
//! ```text
//! stream tee -> aacparse -> parsed tee -> tee                AAC-LC 48 kHz
//! raw tee -> queue -> audioconvert -> audioresample -> encoder
//!         -> aacparse -> tee                                 anything else
//! ```
//! An ADTS stream is judged by the caps `aacparse` reads from it, on every caps
//! event, since a caller may change the rate without the demuxer replacing its
//! pad. The parser always has the parsed tee to push into; only that tee's pad
//! is linked and unlinked. The encoder exists only while it is needed and something is linked to
//! an output that carries the stream.

use super::audio_by_pid::release_src_pads;
use crate::blocks::builtin::audioenc::{make_aac_encoder, AAC_SAMPLE_RATE};
use crate::gst::aac_delay::encoder_delay_offset_ns;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::{Arc, Mutex};
use tracing::{error, info};

type Weak = gst::glib::WeakRef<gst::Element>;

/// The AAC of one stream. Only weak references: the parser's probe holds this.
pub(super) struct AacSource {
    instance_id: String,
    id: u64,
    bin: gst::glib::WeakRef<gst::Bin>,
    raw_tee: Weak,
    tee: Weak,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The parser of an ADTS stream and the tee behind it.
    parser: Vec<Weak>,
    /// The parsed tee's pad, which passes the stream on.
    gate: Option<gst::glib::WeakRef<gst::Pad>>,
    /// Whether the stream is not AAC-LC 48 kHz. `None` until its caps are read.
    encode: Option<bool>,
    /// The elements of the encoder branch, upstream first.
    branch: Vec<Weak>,
    /// Numbers the branches: a removed one leaves the bin later.
    branches: u32,
    /// The demuxer removed the stream.
    closed: bool,
}

impl AacSource {
    /// Add the AAC side of the stream on `pad`, beside `demux`.
    pub(super) fn attach(
        instance_id: &str,
        demux: &gst::Element,
        pad: &gst::glib::WeakRef<gst::Pad>,
        stream_tee: &gst::Element,
        raw_tee: &Weak,
        id: u64,
    ) -> Result<Arc<Self>, String> {
        let bin = demux
            .parent()
            .and_then(|p| p.downcast::<gst::Bin>().ok())
            .ok_or("demuxer has no parent bin")?;
        let caps = pad.upgrade().and_then(|pad| {
            pad.current_caps().or_else(|| {
                let caps = pad.query_caps(None);
                (!caps.is_any() && !caps.is_empty()).then_some(caps)
            })
        });
        let adts = caps
            .as_ref()
            .and_then(|c| c.structure(0))
            .is_some_and(is_adts_aac);

        let tee = gst::ElementFactory::make("tee")
            .name(format!("{}:audio_aac_tee_{}", instance_id, id))
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| format!("tee: {}", e))?;
        bin.add(&tee).map_err(|e| format!("add tee: {}", e))?;
        tee.sync_state_with_parent()
            .map_err(|e| format!("sync tee: {}", e))?;

        let source = Arc::new(Self {
            instance_id: instance_id.to_string(),
            id,
            bin: bin.downgrade(),
            raw_tee: raw_tee.clone(),
            tee: tee.downgrade(),
            state: Mutex::new(State {
                encode: (!adts).then_some(true),
                ..State::default()
            }),
        });
        if adts {
            source.add_parser(&bin, stream_tee)?;
        }
        Ok(source)
    }

    /// The `tee` the encoded outputs are fed from.
    pub(super) fn tee(&self) -> &Weak {
        &self.tee
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add_parser(
        self: &Arc<Self>,
        bin: &gst::Bin,
        stream_tee: &gst::Element,
    ) -> Result<(), String> {
        let parser = gst::ElementFactory::make("aacparse")
            .name(format!("{}:audio_aac_parse_{}", self.instance_id, self.id))
            .build()
            .map_err(|e| format!("aacparse: {}", e))?;
        let parsed = gst::ElementFactory::make("tee")
            .name(format!("{}:audio_aac_parsed_{}", self.instance_id, self.id))
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| format!("tee: {}", e))?;
        let sink = parser
            .static_pad("sink")
            .ok_or("aacparse has no sink pad")?;
        let parsed_sink = parsed.static_pad("sink").ok_or("tee has no sink pad")?;
        // Caps events only: no per-buffer work.
        let source = Arc::clone(self);
        parsed_sink.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
            if let Some(gst::EventView::Caps(event)) = info.event().map(|e| e.view()) {
                let passes = event.caps().structure(0).is_some_and(is_aac_lc_48k);
                source.lock().encode = Some(!passes);
                source.update();
            }
            gst::PadProbeReturn::Ok
        });
        bin.add_many([&parser, &parsed])
            .map_err(|e| format!("add aacparse: {}", e))?;
        let gate = parsed
            .request_pad_simple("src_%u")
            .ok_or("tee gave no pad")?;
        {
            let mut state = self.lock();
            state.parser = vec![parser.downgrade(), parsed.downgrade()];
            state.gate = Some(gate.downgrade());
        }
        parser
            .link(&parsed)
            .map_err(|e| format!("link aacparse -> tee: {}", e))?;
        parsed
            .sync_state_with_parent()
            .and_then(|_| parser.sync_state_with_parent())
            .map_err(|e| format!("sync aacparse: {}", e))?;
        let feed = stream_tee
            .request_pad_simple("src_%u")
            .ok_or("tee gave no pad")?;
        feed.link(&sink)
            .map_err(|e| format!("link tee -> aacparse: {:?}", e))?;
        Ok(())
    }

    /// Make the links match what the stream is and whether it has a listener.
    pub(super) fn update(&self) {
        let mut state = self.lock();
        if state.closed {
            return;
        }
        let Some(tee) = self.tee.upgrade() else {
            return;
        };
        let gate = state.gate.as_ref().and_then(|p| p.upgrade());
        let tee_sink = tee.static_pad("sink");
        let pass = state.encode == Some(false);
        let wanted = state.encode == Some(true) && has_listener(&tee);

        if !wanted && !state.branch.is_empty() {
            self.drop_branch(&mut state);
        }
        if let (Some(src), Some(sink)) = (gate, tee_sink) {
            let linked = src.peer().as_ref() == Some(&sink);
            if !pass && linked {
                let _ = src.unlink(&sink);
            } else if pass && !linked {
                if let Err(e) = src.link(&sink) {
                    error!(
                        "MPEGTSSRT Input {}: Could not pass AAC on: {:?}",
                        self.instance_id, e
                    );
                }
            }
        }
        if wanted && state.branch.is_empty() {
            if let Err(e) = self.add_branch(&mut state, &tee) {
                error!(
                    "MPEGTSSRT Input {}: Could not encode audio to AAC: {}",
                    self.instance_id, e
                );
                self.drop_branch(&mut state);
            }
        }
    }

    fn add_branch(&self, state: &mut State, tee: &gst::Element) -> Result<(), String> {
        let (Some(bin), Some(raw_tee)) = (self.bin.upgrade(), self.raw_tee.upgrade()) else {
            return Ok(());
        };
        state.branches += 1;
        let suffix = format!("{}_{}", self.id, state.branches);
        let name = |what: &str| format!("{}:audio_aac_{}_{}", self.instance_id, what, suffix);
        let make = |factory: &str, what: &str| {
            gst::ElementFactory::make(factory)
                .name(name(what))
                .build()
                .map_err(|e| format!("{}: {}", factory, e))
        };

        let queue = make("queue", "queue")?;
        let convert = make("audioconvert", "convert")?;
        let resample = make("audioresample", "resample")?;
        let rate = make("capsfilter", "rate")?;
        rate.set_property(
            "caps",
            gst::Caps::builder("audio/x-raw")
                .field("rate", AAC_SAMPLE_RATE)
                .build(),
        );
        let (encoder, factory) = make_aac_encoder(&name("encoder")).map_err(|e| e.to_string())?;
        let parser = make("aacparse", "encoded_parse")?;
        let output = make("capsfilter", "output")?;
        output.set_property(
            "caps",
            gst::Caps::builder("audio/mpeg")
                .field("mpegversion", 4i32)
                .field("stream-format", "adts")
                .build(),
        );

        let chain = [
            &queue, &convert, &resample, &rate, &encoder, &parser, &output,
        ];
        bin.add_many(chain)
            .map_err(|e| format!("add encoder: {}", e))?;
        state.branch = chain.iter().map(|e| (*e).downgrade()).collect();
        gst::Element::link_many(chain).map_err(|e| format!("link encoder: {}", e))?;

        let src = output
            .static_pad("src")
            .ok_or("capsfilter has no src pad")?;
        // Set before the pad has carried data, so nothing is sent again (#1701).
        src.set_offset(encoder_delay_offset_ns(&factory, AAC_SAMPLE_RATE));
        let sink = tee.static_pad("sink").ok_or("tee has no sink pad")?;
        src.link(&sink)
            .map_err(|e| format!("link encoder -> tee: {:?}", e))?;
        for element in chain.iter().rev() {
            element
                .sync_state_with_parent()
                .map_err(|e| format!("sync encoder: {}", e))?;
        }
        let input = queue.static_pad("sink").ok_or("queue has no sink pad")?;
        let feed = raw_tee
            .request_pad_simple("src_%u")
            .ok_or("tee gave no pad")?;
        feed.link(&input)
            .map_err(|e| format!("link tee -> encoder: {:?}", e))?;
        info!(
            "MPEGTSSRT Input {}: Encoding an audio stream to AAC with {}",
            self.instance_id, factory
        );
        Ok(())
    }

    /// Unlink the encoder branch and remove it.
    fn drop_branch(&self, state: &mut State) {
        let elements: Vec<gst::Element> = state.branch.iter().filter_map(|e| e.upgrade()).collect();
        state.branch.clear();
        if let Some(sink) = elements.first().and_then(|e| e.static_pad("sink")) {
            if let Some(feed) = sink.peer() {
                let _ = feed.unlink(&sink);
                if let Some(tee) = feed.parent_element() {
                    tee.release_request_pad(&feed);
                }
            }
        }
        if let Some(src) = elements.last().and_then(|e| e.static_pad("src")) {
            // The branch's queue may still be pushing, and a push into an
            // unlinked pad fails with not-linked, which the queue reports as an
            // error. Drop what is left instead. The pad goes with the branch.
            src.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
            if let Some(peer) = src.peer() {
                let _ = src.unlink(&peer);
            }
        }
        for element in elements {
            element.call_async(|element| {
                let _ = element.set_state(gst::State::Null);
                if let Some(bin) = element.parent().and_then(|p| p.downcast::<gst::Bin>().ok()) {
                    let _ = bin.remove(element);
                }
            });
        }
    }

    /// The demuxer removed the stream: release the pads and hand the elements
    /// to the caller to remove.
    pub(super) fn close(&self) -> Vec<gst::Element> {
        let mut state = self.lock();
        state.closed = true;
        let mut gone: Vec<gst::Element> = state.branch.iter().filter_map(|e| e.upgrade()).collect();
        state.branch.clear();
        gone.extend(state.parser.drain(..).filter_map(|e| e.upgrade()));
        if let Some(tee) = self.tee.upgrade() {
            release_src_pads(&tee);
            gone.push(tee);
        }
        gone
    }
}

/// Whether something is linked to an output queue that hangs off `tee`.
fn has_listener(tee: &gst::Element) -> bool {
    tee.src_pads().iter().any(|pad| {
        pad.peer()
            .and_then(|sink| sink.parent_element())
            .and_then(|queue| queue.static_pad("src"))
            .is_some_and(|src| src.is_linked())
    })
}

fn is_adts_aac(s: &gst::StructureRef) -> bool {
    s.name() == "audio/mpeg"
        && matches!(s.get::<i32>("mpegversion"), Ok(2 | 4))
        && s.get::<&str>("stream-format").is_ok_and(|f| f == "adts")
}

fn is_aac_lc_48k(s: &gst::StructureRef) -> bool {
    s.get::<i32>("rate").is_ok_and(|r| r == AAC_SAMPLE_RATE)
        && s.get::<&str>("profile").is_ok_and(|p| p == "lc")
}
