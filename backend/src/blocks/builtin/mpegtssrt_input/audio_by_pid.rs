//! Audio outputs in PID order, for the MPEG-TS/SRT input's `map_audio_by_pid`.
//!
//! `audio_out_k` carries the k-th audio stream of the feed, counting from 0 in
//! ascending PID order, whatever order the demuxer adds its pads in. An output
//! with no k-th stream carries the first one instead (a fallback), and moves
//! to its own stream when a later feed has it.
//!
//! Each audio pad of the demuxer feeds a `tee`, so one stream can feed several
//! outputs. Pads are collected until the demuxer signals `no-more-pads`, and
//! then ranked by PID. A demuxer pad's PID is read from its stream-id, which
//! `tsdemux` ends with the PID; in decode mode the id is found upstream of
//! `decodebin`'s pad, inside its decoder chain.
//!
//! A reconnecting caller may move PIDs (#877). `tsdemux` adds the new pads
//! before removing the old ones, so an output fed by a pad of an earlier batch
//! keeps it until that pad is removed, then takes its new stream. `decodebin`
//! removes first, so its outputs are free when the new batch is ranked.
//!
//! With `encoded_audio_outputs` the demuxer side is encoded, and each output
//! also has an encoded target. A stream an output carries gets one
//! `decodebin` and a second `tee` for the decoded sound, so it is decoded once
//! however many outputs carry it.

use super::aac_output::AacSource;
use crate::events::EventBroadcaster;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::Arc;
use strom_types::{AudioOutputMapping, FlowId, StromEvent};
use tracing::{debug, error, info, warn};

/// Name of the element message the demuxer posts each time it assigns the
/// audio outputs. Fields, one entry per output in output order:
/// - `pids` (array of `i32`): the PID of the stream the output carries, or -1
///   if the stream-id did not give one.
/// - `fallback` (array of `bool`): the feed has no stream for this output, so
///   it carries the first stream.
pub const AUDIO_MAP_MESSAGE: &str = "strom-mpegtssrt-audio-map";

/// Whether `source` is the demuxer of the MPEG-TS/SRT input `instance_id`:
/// `{id}:tsdemux` in passthrough, `{id}:decodebin` in decode mode. Block ids
/// are only unique within a flow, so another input, in this or another flow,
/// is told apart by its id here and by the flow id when the event is sent.
pub(super) fn is_demuxer_of(instance_id: &str, source: &str) -> bool {
    source
        .strip_prefix(instance_id)
        .is_some_and(|rest| rest == ":tsdemux" || rest == ":decodebin")
}

/// Read the outputs out of an [`AUDIO_MAP_MESSAGE`] structure. `None` if the
/// structure is not that message, or its two arrays disagree in length. A PID
/// of -1 (the stream-id gave none) becomes `None`.
pub fn outputs_from_structure(s: &gst::StructureRef) -> Option<Vec<AudioOutputMapping>> {
    if s.name() != AUDIO_MAP_MESSAGE {
        return None;
    }
    let pids: Vec<i32> = s
        .get::<gst::Array>("pids")
        .ok()?
        .iter()
        .filter_map(|v| v.get::<i32>().ok())
        .collect();
    let fallback: Vec<bool> = s
        .get::<gst::Array>("fallback")
        .ok()?
        .iter()
        .filter_map(|v| v.get::<bool>().ok())
        .collect();
    if pids.len() != fallback.len() {
        return None;
    }
    Some(
        pids.into_iter()
            .zip(fallback)
            .map(|(pid, fallback)| AudioOutputMapping {
                pid: u32::try_from(pid).ok(),
                fallback,
            })
            .collect(),
    )
}

/// Bus handler of the MPEG-TS/SRT input: forwards the block's own
/// [`AUDIO_MAP_MESSAGE`] as `StromEvent::MpegTsSrtAudioMap`. Holds only
/// strings, no GStreamer object. Uses `connect_message`, like the other
/// blocks; the bus watch is set up by the pipeline.
pub(super) fn connect_audio_map_handler(
    bus: &gst::Bus,
    flow_id: FlowId,
    events: EventBroadcaster,
    instance_id: String,
) -> gst::glib::SignalHandlerId {
    bus.connect_message(None, move |_bus, msg| {
        let gst::MessageView::Element(element_msg) = msg.view() else {
            return;
        };
        let Some(s) = element_msg.structure() else {
            return;
        };
        if s.name() != AUDIO_MAP_MESSAGE {
            return;
        }
        let Some(source) = msg.src() else {
            return;
        };
        if !is_demuxer_of(&instance_id, source.name().as_str()) {
            return;
        }
        match outputs_from_structure(s) {
            Some(outputs) => events.broadcast(StromEvent::MpegTsSrtAudioMap {
                flow_id,
                block_id: instance_id.clone(),
                outputs,
            }),
            None => warn!(
                "MPEGTSSRT Input {}: malformed {} message, not forwarded",
                instance_id, AUDIO_MAP_MESSAGE
            ),
        }
    })
}

/// The audio outputs of one block in PID-ordered mode.
///
/// Only weak references to GStreamer objects: this lives in the demuxer's
/// signal closures, which the demuxer owns.
pub(super) struct PidOrderedAudio {
    instance_id: String,
    outputs: Vec<Output>,
    /// Every live demuxer audio pad, with the `tee` it feeds.
    streams: Vec<Stream>,
    /// Streams added since the demuxer last signalled `no-more-pads`.
    open_batch: Vec<u64>,
    /// The stream each output was given at the last `no-more-pads`, by id.
    /// Empty until the first batch is ranked.
    assignment: Vec<u64>,
    next_id: u64,
    /// Output k takes the k-th stream the demuxer added, not the k-th by PID,
    /// and an output with no such stream stays empty.
    by_arrival: bool,
    /// The encoded targets are fed AAC-LC 48 kHz (see [`super::aac_output`]).
    always_aac: bool,
}

struct Output {
    /// The `audio_out_k` name, for logs.
    name: String,
    /// Where a tee links: the identity's sink pad in passthrough, the head of
    /// the convert chain in decode mode.
    target: gst::glib::WeakRef<gst::Pad>,
    /// Where the stream as it arrived links (`audio_enc_out_k`). `None`
    /// without `encoded_audio_outputs`.
    encoded: Option<gst::glib::WeakRef<gst::Pad>>,
}

struct Stream {
    id: u64,
    pad: gst::glib::WeakRef<gst::Pad>,
    pid: Option<u32>,
    tee: gst::glib::WeakRef<gst::Element>,
    /// With `encoded_audio_outputs`, once an output carries the stream.
    decoder: Option<Decoder>,
    /// What the encoded targets are fed with `always_aac`.
    aac: Option<Arc<AacSource>>,
}

/// The one decoder of a stream, and the `tee` its decoded sound goes to.
struct Decoder {
    decodebin: gst::glib::WeakRef<gst::Element>,
    tee: gst::glib::WeakRef<gst::Element>,
}

impl Stream {
    /// Whether `element` is one of the tees that give out this stream.
    fn gives_out_through(&self, element: &gst::Element) -> bool {
        self.tee.upgrade().as_ref() == Some(element)
            || self.decoder.as_ref().and_then(|d| d.tee.upgrade()).as_ref() == Some(element)
            || self.aac.as_ref().and_then(|a| a.tee().upgrade()).as_ref() == Some(element)
    }
}

impl PidOrderedAudio {
    /// `targets` holds, per output in order, its name and the pad a stream
    /// links into.
    pub(super) fn new(instance_id: &str, targets: Vec<(String, gst::Pad)>) -> Self {
        Self {
            instance_id: instance_id.to_string(),
            outputs: targets
                .into_iter()
                .map(|(name, pad)| Output {
                    name,
                    target: pad.downgrade(),
                    encoded: None,
                })
                .collect(),
            streams: Vec::new(),
            open_batch: Vec::new(),
            assignment: Vec::new(),
            next_id: 0,
            by_arrival: false,
            always_aac: false,
        }
    }

    /// Feed the encoded targets AAC-LC 48 kHz, and give out the streams in
    /// the order the demuxer adds them unless `by_pid`.
    pub(super) fn with_aac_outputs(mut self, by_pid: bool) -> Self {
        self.always_aac = true;
        self.by_arrival = !by_pid;
        self
    }

    /// Give each output, in order, the pad its stream links into as it
    /// arrived. The demuxer's audio is then encoded, and `targets` of
    /// [`Self::new`] take it decoded. Empty leaves the outputs as they are.
    pub(super) fn with_encoded_targets(mut self, pads: Vec<gst::Pad>) -> Self {
        for (output, pad) in self.outputs.iter_mut().zip(pads) {
            output.encoded = Some(pad.downgrade());
        }
        self
    }

    /// A demuxer audio pad was added: give it a `tee` and hold it until the
    /// batch is complete.
    pub(super) fn pad_added(&mut self, demux: &gst::Element, pad: &gst::Pad) {
        let id = self.next_id;
        self.next_id += 1;
        let pid = stream_pid(pad);
        if pid.is_none() {
            warn!(
                "MPEGTSSRT Input {}: No PID found for audio pad {}; it ranks after the others",
                self.instance_id,
                pad.name()
            );
        }

        let tee = match self.attach_tee(demux, pad, id) {
            Ok(tee) => tee,
            Err(e) => {
                warn!(
                    "MPEGTSSRT Input {}: Could not attach audio pad {}: {}",
                    self.instance_id,
                    pad.name(),
                    e
                );
                return;
            }
        };

        debug!(
            "MPEGTSSRT Input {}: Audio pad {} (PID {}) waits for the stream list to complete",
            self.instance_id,
            pad.name(),
            format_pid(pid)
        );
        self.streams.push(Stream {
            id,
            pad: pad.downgrade(),
            pid,
            tee: tee.downgrade(),
            decoder: None,
            aac: None,
        });
        self.open_batch.push(id);
    }

    fn attach_tee(
        &self,
        demux: &gst::Element,
        pad: &gst::Pad,
        id: u64,
    ) -> Result<gst::Element, String> {
        let bin = demux
            .parent()
            .and_then(|p| p.downcast::<gst::Bin>().ok())
            .ok_or("demuxer has no parent bin")?;
        let tee = gst::ElementFactory::make("tee")
            .name(format!("{}:audio_tee_{}", self.instance_id, id))
            .property("allow-not-linked", true)
            .build()
            .map_err(|e| format!("tee: {}", e))?;
        bin.add(&tee).map_err(|e| format!("add tee: {}", e))?;
        let linked = tee
            .sync_state_with_parent()
            .map_err(|e| format!("sync tee: {}", e))
            .and_then(|_| {
                tee.static_pad("sink")
                    .ok_or("tee has no sink pad".to_string())
            })
            .and_then(|sink| {
                pad.link(&sink)
                    .map_err(|e| format!("link pad -> tee: {:?}", e))
            });
        if let Err(e) = linked {
            let _ = tee.set_state(gst::State::Null);
            let _ = bin.remove(&tee);
            return Err(e);
        }
        Ok(tee)
    }

    /// The demuxer has added every pad of the current stream list: rank the
    /// new pads by PID and give each output its stream.
    ///
    /// Returns the [`AUDIO_MAP_MESSAGE`] to post. The caller posts it after
    /// releasing its lock, since a bus sync handler runs on this thread.
    pub(super) fn no_more_pads(&mut self, demux: &gst::Element) -> Option<gst::Message> {
        if self.open_batch.is_empty() {
            return None;
        }
        // The new streams, in the order their pads were added.
        let batch: Vec<(u64, Option<u32>)> = self
            .streams
            .iter()
            .filter(|s| self.open_batch.contains(&s.id))
            .map(|s| (s.id, s.pid))
            .collect();
        self.open_batch.clear();
        let batch_pids: Vec<Option<u32>> = batch.iter().map(|(_, pid)| *pid).collect();
        let assigned = if self.by_arrival {
            (0..self.outputs.len().min(batch_pids.len()))
                .map(|k| (k, false))
                .collect()
        } else {
            assign_outputs(&batch_pids, self.outputs.len())
        };
        if assigned.is_empty() {
            return None;
        }

        self.assignment = assigned.iter().map(|(i, _)| batch[*i].0).collect();
        for (output, (i, fallback)) in self.outputs.iter().zip(&assigned) {
            let pid = format_pid(batch[*i].1);
            if *fallback {
                warn!(
                    "MPEGTSSRT Input {}: The feed has {} audio stream(s), so {} carries the first (PID {})",
                    self.instance_id,
                    batch.len(),
                    output.name,
                    pid
                );
            } else {
                info!(
                    "MPEGTSSRT Input {}: {} carries the audio stream with PID {}",
                    self.instance_id, output.name, pid
                );
            }
        }

        self.add_decoders(demux);
        self.apply();

        // The audio map is what `map_audio_by_pid` reports.
        if self.by_arrival {
            return None;
        }

        let pids: Vec<i32> = assigned
            .iter()
            .map(|(i, _)| batch[*i].1.map_or(-1, |p| p as i32))
            .collect();
        let fallback: Vec<bool> = assigned.iter().map(|(_, f)| *f).collect();
        let structure = gst::Structure::builder(AUDIO_MAP_MESSAGE)
            .field("pids", gst::Array::new(pids))
            .field("fallback", gst::Array::new(fallback))
            .build();
        Some(gst::message::Element::builder(structure).src(demux).build())
    }

    /// The demuxer removed a pad. If it was an audio pad, take down its tee,
    /// which frees the outputs it fed for the streams assigned to them.
    pub(super) fn pad_removed(&mut self, demux: &gst::Element, pad: &gst::Pad) {
        let Some(index) = self
            .streams
            .iter()
            .position(|s| s.pad.upgrade().is_some_and(|p| &p == pad))
        else {
            return;
        };
        let stream = self.streams.remove(index);
        self.open_batch.retain(|id| *id != stream.id);

        let mut gone = Vec::new();
        if let Some(tee) = stream.tee.upgrade() {
            release_src_pads(&tee);
            gone.push(tee);
        }
        if let Some(decoder) = &stream.decoder {
            if let Some(tee) = decoder.tee.upgrade() {
                release_src_pads(&tee);
                gone.extend(decoder.decodebin.upgrade());
                gone.push(tee);
            }
        }
        if let Some(aac) = &stream.aac {
            gone.extend(aac.close());
        }
        if !shutting_down(demux) {
            for element in gone {
                element.call_async(|element| {
                    let _ = element.set_state(gst::State::Null);
                    if let Some(bin) = element.parent().and_then(|p| p.downcast::<gst::Bin>().ok())
                    {
                        let _ = bin.remove(element);
                    }
                });
            }
        }
        debug!(
            "MPEGTSSRT Input {}: Audio pad {} (PID {}) removed",
            self.instance_id,
            pad.name(),
            format_pid(stream.pid)
        );

        self.apply();
    }

    /// With `encoded_audio_outputs`, give each assigned stream that has none
    /// its decoder. A stream no output carries is not decoded.
    fn add_decoders(&mut self, demux: &gst::Element) {
        if !self.outputs.iter().any(|o| o.encoded.is_some()) {
            return;
        }
        for stream in &mut self.streams {
            if stream.decoder.is_some() || !self.assignment.contains(&stream.id) {
                continue;
            }
            let Some(tee) = stream.tee.upgrade() else {
                continue;
            };
            match attach_decoder(&self.instance_id, demux, &tee, stream.id) {
                Ok(decoder) => {
                    if self.always_aac {
                        match AacSource::attach(
                            &self.instance_id,
                            demux,
                            &stream.pad,
                            &tee,
                            &decoder.tee,
                            stream.id,
                        ) {
                            Ok(aac) => stream.aac = Some(aac),
                            Err(e) => error!(
                                "MPEGTSSRT Input {}: No AAC output for audio PID {}: {}",
                                self.instance_id,
                                format_pid(stream.pid),
                                e
                            ),
                        }
                    }
                    stream.decoder = Some(decoder);
                }
                Err(e) => error!(
                    "MPEGTSSRT Input {}: Could not decode audio PID {}: {}",
                    self.instance_id,
                    format_pid(stream.pid),
                    e
                ),
            }
        }
    }

    /// Link each output to its assigned stream, where it is free to take it.
    ///
    /// An output still fed by a stream of an earlier batch keeps it until the
    /// demuxer removes that pad, as in the default mode.
    fn apply(&mut self) {
        for (k, output) in self.outputs.iter().enumerate() {
            let Some(&wanted) = self.assignment.get(k) else {
                continue;
            };
            let Some(stream) = self.streams.iter().find(|s| s.id == wanted) else {
                continue;
            };
            let decoded = match &output.encoded {
                Some(encoded) => {
                    let name = format!("{} (as it arrived)", output.name);
                    let source = if self.always_aac {
                        stream.aac.as_ref().map(|a| a.tee())
                    } else {
                        Some(&stream.tee)
                    };
                    if let Some(source) = source {
                        self.feed(source, encoded, &name, stream.pid);
                    }
                    stream.decoder.as_ref().map(|d| &d.tee)
                }
                None => Some(&stream.tee),
            };
            if let Some(tee) = decoded {
                self.feed(tee, &output.target, &output.name, stream.pid);
            }
        }
        // Which streams have a listener may have changed.
        for aac in self.streams.iter().filter_map(|s| s.aac.as_ref()) {
            aac.update();
        }
    }

    /// Link `target` to a new pad of `tee`, unless it already hangs off that
    /// tee or still carries a stream of an earlier batch.
    fn feed(
        &self,
        tee: &gst::glib::WeakRef<gst::Element>,
        target: &gst::glib::WeakRef<gst::Pad>,
        name: &str,
        pid: Option<u32>,
    ) {
        let (Some(tee), Some(target)) = (tee.upgrade(), target.upgrade()) else {
            return;
        };

        if let Some(feeder_pad) = target.peer() {
            let feeder = feeder_pad.parent_element();
            if feeder.as_ref() == Some(&tee) {
                return;
            }
            let retiring = feeder.as_ref().is_some_and(|feeder| {
                self.streams
                    .iter()
                    .any(|s| !self.assignment.contains(&s.id) && s.gives_out_through(feeder))
            });
            if retiring {
                return;
            }
            let _ = feeder_pad.unlink(&target);
            if let Some(feeder) = feeder {
                feeder.release_request_pad(&feeder_pad);
            }
        }

        let Some(src) = tee.request_pad_simple("src_%u") else {
            warn!(
                "MPEGTSSRT Input {}: tee gave no pad for {}",
                self.instance_id, name
            );
            return;
        };
        match src.link(&target) {
            Ok(_) => info!(
                "MPEGTSSRT Input {}: Linked audio PID {} -> {}",
                self.instance_id,
                format_pid(pid),
                name
            ),
            Err(e) => {
                warn!(
                    "MPEGTSSRT Input {}: Failed to link audio PID {} -> {}: {:?}",
                    self.instance_id,
                    format_pid(pid),
                    name,
                    e
                );
                tee.release_request_pad(&src);
            }
        }
    }
}

/// Add `tee -> decodebin -> tee` beside `demux` for one stream, `tee` being
/// the stream's own.
fn attach_decoder(
    instance_id: &str,
    demux: &gst::Element,
    tee: &gst::Element,
    id: u64,
) -> Result<Decoder, String> {
    let bin = demux
        .parent()
        .and_then(|p| p.downcast::<gst::Bin>().ok())
        .ok_or("demuxer has no parent bin")?;
    let decodebin = gst::ElementFactory::make("decodebin")
        .name(format!("{}:audio_decodebin_{}", instance_id, id))
        // Joining a running pipeline must not take it out of PLAYING.
        .property("async-handling", true)
        .build()
        .map_err(|e| format!("decodebin: {}", e))?;
    let decoded = gst::ElementFactory::make("tee")
        .name(format!("{}:audio_raw_tee_{}", instance_id, id))
        .property("allow-not-linked", true)
        .build()
        .map_err(|e| format!("tee: {}", e))?;
    let decoded_sink = decoded.static_pad("sink").ok_or("tee has no sink pad")?;
    let decodebin_sink = decodebin
        .static_pad("sink")
        .ok_or("decodebin has no sink pad")?;

    let decoded_sink = decoded_sink.downgrade();
    let label = instance_id.to_string();
    decodebin.connect_pad_added(move |_, pad| {
        let Some(sink) = decoded_sink.upgrade() else {
            return;
        };
        if sink.is_linked() {
            return;
        }
        if let Err(e) = pad.link(&sink) {
            error!(
                "MPEGTSSRT Input {}: Failed to link decoded audio pad {}: {:?}",
                label,
                pad.name(),
                e
            );
        }
    });

    bin.add_many([&decodebin, &decoded])
        .map_err(|e| format!("add decoder: {}", e))?;
    let linked = decoded
        .sync_state_with_parent()
        .and_then(|_| decodebin.sync_state_with_parent())
        .map_err(|e| format!("sync decoder: {}", e))
        .and_then(|_| {
            tee.request_pad_simple("src_%u")
                .ok_or("tee gave no pad".to_string())
        })
        .and_then(|src| {
            src.link(&decodebin_sink).map_err(|e| {
                tee.release_request_pad(&src);
                format!("link tee -> decodebin: {:?}", e)
            })
        });
    if let Err(e) = linked {
        for element in [&decodebin, &decoded] {
            let _ = element.set_state(gst::State::Null);
            let _ = bin.remove(element);
        }
        return Err(e);
    }
    Ok(Decoder {
        decodebin: decodebin.downgrade(),
        tee: decoded.downgrade(),
    })
}

/// Unlink and release every source pad of `tee`.
pub(super) fn release_src_pads(tee: &gst::Element) {
    for src in tee.src_pads() {
        if let Some(peer) = src.peer() {
            let _ = src.unlink(&peer);
        }
        tee.release_request_pad(&src);
    }
}

/// Rank one stream list and give each of `outputs` outputs its stream.
///
/// `pids` lists the streams in the order their pads were added. Returns, per
/// output, the index in `pids` of the stream it carries, and whether that is
/// a fallback: output k carries the k-th stream in ascending PID order, or
/// the first one if there is no k-th. A stream with no known PID ranks after
/// the others, and equal PIDs keep their pad order. Empty if `pids` is.
fn assign_outputs(pids: &[Option<u32>], outputs: usize) -> Vec<(usize, bool)> {
    let mut ranked: Vec<usize> = (0..pids.len()).collect();
    ranked.sort_by_key(|&i| (pids[i].unwrap_or(u32::MAX), i));
    let Some(&first) = ranked.first() else {
        return Vec::new();
    };
    (0..outputs)
        .map(|k| match ranked.get(k) {
            Some(&i) => (i, false),
            None => (first, true),
        })
        .collect()
}

/// The demuxer is on its way down to READY or NULL: the flow is stopping, and
/// the tees go with the pipeline.
fn shutting_down(demux: &gst::Element) -> bool {
    let pending = demux.pending_state();
    demux.current_state() <= gst::State::Ready
        || (pending != gst::State::VoidPending && pending <= gst::State::Ready)
}

fn format_pid(pid: Option<u32>) -> String {
    pid.map_or_else(|| "unknown".to_string(), |p| format!("0x{:x}", p))
}

/// The PID of the elementary stream a demuxer pad carries.
///
/// `tsdemux` ends each stream-id with the PID as 8 hex digits, and names its
/// pads `audio_<program>_<pid>`. A `decodebin` pad is a ghost pad whose
/// stream-start may not have reached it yet, so this walks upstream through
/// the decoder chain until a pad that has one.
pub(super) fn stream_pid(pad: &gst::Pad) -> Option<u32> {
    let mut current = pad.clone();
    // A decoder chain inside decodebin is a handful of elements deep.
    for _ in 0..32 {
        if let Some(pid) = pid_from_pad(&current) {
            return Some(pid);
        }
        let next = if let Some(ghost) = current.downcast_ref::<gst::GhostPad>() {
            ghost.target()
        } else if current.direction() == gst::PadDirection::Src {
            current
                .iterate_internal_links()
                .into_iter()
                .filter_map(Result::ok)
                .next()
        } else {
            current.peer()
        };
        current = next?;
    }
    None
}

fn pid_from_pad(pad: &gst::Pad) -> Option<u32> {
    if let Some(start) = pad.sticky_event::<gst::event::StreamStart>(0) {
        if let Some(pid) = pid_from_stream_id(start.stream_id()) {
            return Some(pid);
        }
    }
    let name = pad.name();
    let is_tsdemux = pad
        .parent_element()
        .and_then(|e| e.factory())
        .is_some_and(|f| f.name() == "tsdemux");
    if is_tsdemux {
        let hex = name.rsplit('_').next()?;
        return u32::from_str_radix(hex, 16).ok();
    }
    None
}

fn pid_from_stream_id(stream_id: &str) -> Option<u32> {
    let last = stream_id.rsplit('/').next()?;
    if last.len() != 8 {
        return None;
    }
    u32::from_str_radix(last, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::{
        assign_outputs, is_demuxer_of, outputs_from_structure, pid_from_stream_id,
        AUDIO_MAP_MESSAGE,
    };
    use gstreamer as gst;
    use strom_types::AudioOutputMapping;

    #[test]
    fn only_the_blocks_own_demuxer_is_accepted() {
        assert!(is_demuxer_of("tsin", "tsin:tsdemux"));
        assert!(is_demuxer_of("tsin", "tsin:decodebin"));
        // Another input, one whose id extends this one, and inner elements.
        assert!(!is_demuxer_of("tsin", "tsin2:tsdemux"));
        assert!(!is_demuxer_of("tsin", "other:decodebin"));
        assert!(!is_demuxer_of("tsin", "tsin:srtsrc"));
        assert!(!is_demuxer_of("tsin", "tsdemux0"));
        assert!(!is_demuxer_of("tsin", "tsin"));
    }

    #[test]
    fn message_maps_to_outputs_with_missing_pid_as_none() {
        gst::init().unwrap();
        let s = gst::Structure::builder(AUDIO_MAP_MESSAGE)
            .field("pids", gst::Array::new([0x41i32, -1]))
            .field("fallback", gst::Array::new([false, true]))
            .build();
        assert_eq!(
            outputs_from_structure(&s),
            Some(vec![
                AudioOutputMapping {
                    pid: Some(0x41),
                    fallback: false
                },
                AudioOutputMapping {
                    pid: None,
                    fallback: true
                },
            ])
        );
    }

    #[test]
    fn other_or_malformed_structures_give_no_outputs() {
        gst::init().unwrap();
        let other = gst::Structure::builder("level")
            .field("pids", gst::Array::new([1i32]))
            .field("fallback", gst::Array::new([false]))
            .build();
        assert_eq!(outputs_from_structure(&other), None);
        let uneven = gst::Structure::builder(AUDIO_MAP_MESSAGE)
            .field("pids", gst::Array::new([1i32, 2]))
            .field("fallback", gst::Array::new([false]))
            .build();
        assert_eq!(outputs_from_structure(&uneven), None);
        let empty = gst::Structure::builder(AUDIO_MAP_MESSAGE).build();
        assert_eq!(outputs_from_structure(&empty), None);
    }

    /// The decode-mode guard: `decodebin` sorts its pads by stream-id, so a
    /// test feed always reaches the block in PID order there.
    #[test]
    fn outputs_follow_pid_order_whatever_order_the_pads_arrive_in() {
        // Pads added as 0x43, 0x41, 0x42.
        let pids = [Some(0x43), Some(0x41), Some(0x42)];
        assert_eq!(
            assign_outputs(&pids, 3),
            vec![(1, false), (2, false), (0, false)],
            "output k must carry the k-th stream in PID order, not in pad order"
        );
    }

    #[test]
    fn an_output_with_no_stream_carries_the_first() {
        // Pads added as 0x42, 0x41; three outputs.
        let pids = [Some(0x42), Some(0x41)];
        assert_eq!(
            assign_outputs(&pids, 3),
            vec![(1, false), (0, false), (1, true)]
        );
        assert_eq!(assign_outputs(&[], 3), vec![]);
    }

    #[test]
    fn a_stream_with_no_pid_ranks_last() {
        let pids = [None, Some(0x51)];
        assert_eq!(assign_outputs(&pids, 2), vec![(1, false), (0, false)]);
    }

    #[test]
    fn reads_the_pid_from_a_tsdemux_stream_id() {
        assert_eq!(
            pid_from_stream_id("2f6c3e1c0a/00000041"),
            Some(0x41),
            "tsdemux appends the PID as 8 hex digits"
        );
        assert_eq!(pid_from_stream_id("2f6c3e1c0a/00001fff"), Some(0x1fff));
        assert_eq!(pid_from_stream_id("2f6c3e1c0a"), None);
        assert_eq!(pid_from_stream_id("abc/xyz"), None);
    }
}
