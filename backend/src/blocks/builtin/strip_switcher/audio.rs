//! The Strip Switcher's audio: its pads, its elements, and the selectors a cut
//! moves with the picture.
//!
//! The audio comes in sets. The summed set (`audio_in_<i>` to `audio_pgm_out`
//! and `audio_prv_out`) exists with `audio` on. With `audio_out_tracks` = N
//! there are N more, one per track `k` (`audio_in_<i>_<k>` to
//! `audio_pgm_out_<k>` and `audio_prv_out_<k>`). Every set is built the same
//! way, with an input-selector per bus, and a cut moves all of them together.

use super::builder::{
    caps_of, decoupling_queue, keep_program_stream_continuous, make, Settings,
    AUDIO_PREVIEW_SELECTOR_ID, AUDIO_SELECTOR_ID, PREVIEW_SELECTOR_ID, SELECTOR_ID,
};
use crate::blocks::BlockBuildError;
use gstreamer as gst;
use gstreamer::prelude::*;
use strom_types::{block::ExternalPad, element::ElementPadRef, MediaType};

/// The output element of each bus, without a track's suffix.
const OUTPUTS: [&str; 2] = ["audio_pgm_out", "audio_prv_out"];
const BUS_PREFIXES: [&str; 2] = ["pgm", "prv"];
const BUS_SELECTORS: [&str; 2] = [AUDIO_SELECTOR_ID, AUDIO_PREVIEW_SELECTOR_ID];

/// Audio of the inputs is converted to this before the selector, so program
/// audio is one continuous stream however the program is cut. The rate is the
/// `audio_rate` property (BLOCK_GUIDELINES: a rate is a property); the format
/// and the two channels are fixed, as the block selects and does not mix.
fn audio_caps(rate: u32) -> String {
    format!(
        "audio/x-raw,format=F32LE,rate={},channels=2,layout=interleaved",
        rate
    )
}

/// What a set's element names and pad names end in: nothing for the summed
/// audio, `_<k>` for track `k`.
fn suffix(track: Option<usize>) -> String {
    track.map(|k| format!("_{}", k)).unwrap_or_default()
}

/// Add the block's audio pads to its video pads. Nothing with `audio` off.
pub(super) fn add_external_pads(
    settings: &Settings,
    inputs: &mut Vec<ExternalPad>,
    outputs: &mut Vec<ExternalPad>,
) {
    if !settings.audio {
        return;
    }
    let tracks = std::iter::once(None).chain((0..settings.audio_tracks).map(Some));
    for track in tracks {
        let suffix = suffix(track);
        inputs.extend((0..settings.num_inputs).map(|i| ExternalPad {
            label: Some(match track {
                Some(k) => format!("A{}.{}", i, k),
                None => format!("A{}", i),
            }),
            name: format!("audio_in_{}{}", i, suffix),
            media_type: MediaType::Audio,
            internal_element_id: format!("audio_queue_{}{}", i, suffix),
            internal_pad_name: "sink".to_string(),
        }));
        // `buses` is 1 or 2 in a block that builds.
        for (bus, label) in ["PGM Audio", "PRV Audio"]
            .iter()
            .enumerate()
            .take(settings.buses)
        {
            let name = format!("{}{}", OUTPUTS[bus], suffix);
            outputs.push(ExternalPad {
                label: Some(match track {
                    Some(k) => format!("{} {}", label, k),
                    None => label.to_string(),
                }),
                name: name.clone(),
                media_type: MediaType::Audio,
                internal_element_id: name,
                // A track output ends in a tee (see `build_set`).
                internal_pad_name: match track {
                    Some(_) => "src_%u".to_string(),
                    None => "src".to_string(),
                },
            });
        }
    }
}

/// Bus audio: each input's audio is converted to `audio_rate` stereo F32 and
/// goes to an audio input-selector per bus, which `program` (and `preview`)
/// cut together with the video selectors. With two buses the converted audio
/// of an input is split by a tee into one queue per bus, so both selectors are
/// fed directly from the input and neither selector is in front of the other.
/// An input whose audio is not connected sends no audio: while it is on a bus,
/// that bus's audio output has a gap (an `input-selector` emits nothing when
/// its active pad has no data), so connect every input's audio, or leave
/// `audio` off. The same holds for each track of `audio_out_tracks`.
pub(super) fn build(
    instance_id: &str,
    settings: &Settings,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    build_set(instance_id, settings, None, elements, links)?;
    for k in 0..settings.audio_tracks {
        build_set(instance_id, settings, Some(k), elements, links)?;
    }
    Ok(())
}

/// One set of audio: the summed audio (`None`) or one track.
fn build_set(
    instance_id: &str,
    settings: &Settings,
    track: Option<usize>,
    elements: &mut Vec<(String, gst::Element)>,
    links: &mut Vec<(ElementPadRef, ElementPadRef)>,
) -> Result<(), BlockBuildError> {
    let id = |name: &str| format!("{}:{}", instance_id, name);
    let suffix = suffix(track);
    let active = [settings.program, settings.preview];
    let buses = settings.buses;
    let mut selectors: Vec<(String, gst::Element, Vec<gst::Pad>)> = Vec::new();
    for bus_id in BUS_SELECTORS.iter().take(buses) {
        let selector_id = id(&format!("{}{}", bus_id, suffix));
        let selector = make("input-selector", &selector_id)?;
        // Always off, as for the video selectors of a block with two buses: with
        // it on, an active input that has no data holds the other pads' queues,
        // and a query through the input's tee waits for them.
        selector.set_property("sync-streams", false);
        selector.set_property("cache-buffers", false);
        keep_program_stream_continuous(&selector);
        selectors.push((
            selector_id,
            selector,
            Vec::with_capacity(settings.num_inputs),
        ));
    }
    for i in 0..settings.num_inputs {
        let queue_id = id(&format!("audio_queue_{}{}", i, suffix));
        let convert_id = id(&format!("audio_convert_{}{}", i, suffix));
        let resample_id = id(&format!("audio_resample_{}{}", i, suffix));
        let caps_id = id(&format!("audio_caps_{}{}", i, suffix));
        let caps = gst::ElementFactory::make("capsfilter")
            .name(&caps_id)
            .property("caps", caps_of(&audio_caps(settings.audio_rate))?)
            .build()
            .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", caps_id, e)))?;
        for (from, to) in [
            (&queue_id, &convert_id),
            (&convert_id, &resample_id),
            (&resample_id, &caps_id),
        ] {
            links.push((
                ElementPadRef::pad(from, "src"),
                ElementPadRef::pad(to, "sink"),
            ));
        }
        let mut targets: Vec<ElementPadRef> = Vec::new();
        for (bus, (selector_id, selector, pads)) in selectors.iter_mut().enumerate() {
            let pad = selector.request_pad_simple("sink_%u").ok_or_else(|| {
                BlockBuildError::ElementCreation(format!("audio selector sink pad {}", i))
            })?;
            let to = ElementPadRef::pad(selector_id.as_str(), pad.name().as_str());
            pads.push(pad);
            // An input's audio is paced by the selector: a deselected input's
            // audio (or an input with none connected, while it is the active
            // one) must not hold back the tee that feeds the other bus, or the
            // input's other consumers. The leaky queue in front of the sink pad
            // does that, with one bus as with two (the CLAUDE.md exception for a
            // leaky queue in front of a selector sink pad;
            // docs/UPSTREAM_NOTES.md, Switching). It keeps the queue's default
            // size: audio dropped on the active path would be heard.
            let bus_queue_id = id(&format!(
                "audio_{}_queue_{}{}",
                BUS_PREFIXES[bus], i, suffix
            ));
            let bus_queue = gst::ElementFactory::make("queue")
                .name(&bus_queue_id)
                .build()
                .map_err(|e| {
                    BlockBuildError::ElementCreation(format!("{}: {}", bus_queue_id, e))
                })?;
            bus_queue.set_property_from_str("leaky", "downstream");
            links.push((ElementPadRef::pad(&bus_queue_id, "src"), to));
            targets.push(ElementPadRef::pad(&bus_queue_id, "sink"));
            elements.push((bus_queue_id, bus_queue));
        }
        if buses == 1 {
            links.push((ElementPadRef::pad(&caps_id, "src"), targets.remove(0)));
        } else {
            let tee_id = id(&format!("audio_tee_{}{}", i, suffix));
            let tee = gst::ElementFactory::make("tee")
                .name(&tee_id)
                .property("allow-not-linked", true)
                .build()
                .map_err(|e| BlockBuildError::ElementCreation(format!("{}: {}", tee_id, e)))?;
            links.push((
                ElementPadRef::pad(&caps_id, "src"),
                ElementPadRef::pad(&tee_id, "sink"),
            ));
            for (k, to) in targets.into_iter().enumerate() {
                links.push((ElementPadRef::pad(&tee_id, format!("src_{}", k)), to));
            }
            elements.push((tee_id, tee));
        }
        elements.push((queue_id.clone(), make("queue", &queue_id)?));
        elements.push((convert_id.clone(), make("audioconvert", &convert_id)?));
        elements.push((resample_id.clone(), make("audioresample", &resample_id)?));
        elements.push((caps_id, caps));
    }
    for (bus, (selector_id, selector, pads)) in selectors.into_iter().enumerate() {
        if let Some(pad) = pads.get(active[bus]) {
            selector.set_property("active-pad", pad);
        }
        let out_id = id(&format!("{}{}", OUTPUTS[bus], suffix));
        // A queue behind the selector, with one bus as with two.
        let q_id = id(&format!("{}{}_q", BUS_SELECTORS[bus], suffix));
        links.push((
            ElementPadRef::pad(&selector_id, "src"),
            ElementPadRef::pad(&q_id, "sink"),
        ));
        links.push((
            ElementPadRef::pad(&q_id, "src"),
            ElementPadRef::pad(&out_id, "sink"),
        ));
        elements.push((q_id.clone(), decoupling_queue(&q_id)?));
        elements.push((selector_id, selector));
        let out = match track {
            // Leaving a track unwired is normal (BLOCK_GUIDELINES, Static
            // Outputs): the tee drops it quietly.
            Some(_) => {
                let tee = make("tee", &out_id)?;
                tee.set_property("allow-not-linked", true);
                tee
            }
            None => make("identity", &out_id)?,
        };
        elements.push((out_id, out));
    }
    Ok(())
}

/// The audio selectors beside the video selector `element` (program or
/// preview): the summed audio's and every track's. Empty without audio.
pub(super) fn selectors_of(element: &gst::Element) -> Vec<gst::Element> {
    let name = element.name();
    let (base, audio_id) = match name.strip_suffix(PREVIEW_SELECTOR_ID) {
        Some(base) => (base, AUDIO_PREVIEW_SELECTOR_ID),
        None => match name.strip_suffix(SELECTOR_ID) {
            Some(base) => (base, AUDIO_SELECTOR_ID),
            None => return Vec::new(),
        },
    };
    let Some(bin) = element.parent().and_then(|p| p.downcast::<gst::Bin>().ok()) else {
        return Vec::new();
    };
    let Some(sum) = bin.by_name(&format!("{}{}", base, audio_id)) else {
        return Vec::new();
    };
    let tracks =
        (0..).map_while(|k| bin.by_name(&format!("{}{}{}", base, audio_id, suffix(Some(k)))));
    std::iter::once(sum).chain(tracks).collect()
}

#[cfg(test)]
mod tests {
    use super::super::builder::{set_program, StripSwitcherBuilder, ACTIVE_INPUT_PROPERTY};
    use super::*;
    use crate::blocks::{BlockBuildContext, BlockBuildResult, BlockBuilder};
    use gstreamer_app as gst_app;
    use std::collections::HashMap;
    use std::time::{Duration, Instant};
    use strom_types::PropertyValue;

    fn props(inputs: u64, buses: u64, tracks: u64) -> HashMap<String, PropertyValue> {
        [
            ("num_inputs", PropertyValue::UInt(inputs)),
            ("buses", PropertyValue::UInt(buses)),
            ("audio", PropertyValue::Bool(true)),
            ("audio_out_tracks", PropertyValue::UInt(tracks)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
    }

    fn built(
        properties: &HashMap<String, PropertyValue>,
    ) -> Result<BlockBuildResult, BlockBuildError> {
        gst::init().unwrap();
        StripSwitcherBuilder.build(
            "t",
            properties,
            &BlockBuildContext::new(vec![], "all".into()),
        )
    }

    /// The audio pad names, and each pad's element is one the block builds.
    fn audio_pads(properties: &HashMap<String, PropertyValue>) -> (Vec<String>, Vec<String>) {
        let pads = StripSwitcherBuilder.get_external_pads(properties).unwrap();
        let ids: Vec<String> = built(properties)
            .unwrap()
            .elements
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        let names = |list: &[ExternalPad]| -> Vec<String> {
            list.iter()
                .filter(|p| p.media_type == MediaType::Audio)
                .map(|p| {
                    let element = format!("t:{}", p.internal_element_id);
                    assert!(ids.contains(&element), "{}: no {}", p.name, element);
                    p.name.clone()
                })
                .collect()
        };
        (names(&pads.inputs), names(&pads.outputs))
    }

    #[test]
    fn without_track_pads_the_pad_list_is_the_same() {
        let (ins, outs) = audio_pads(&props(2, 1, 0));
        assert_eq!(ins, ["audio_in_0", "audio_in_1"]);
        assert_eq!(outs, ["audio_pgm_out"]);
        let (ins, outs) = audio_pads(&props(2, 2, 0));
        assert_eq!(ins, ["audio_in_0", "audio_in_1"]);
        assert_eq!(outs, ["audio_pgm_out", "audio_prv_out"]);
    }

    #[test]
    fn three_track_pads_per_input_and_bus() {
        let want_in = [
            "audio_in_0",
            "audio_in_1",
            "audio_in_0_0",
            "audio_in_1_0",
            "audio_in_0_1",
            "audio_in_1_1",
            "audio_in_0_2",
            "audio_in_1_2",
        ];
        let (ins, outs) = audio_pads(&props(2, 1, 3));
        assert_eq!(ins, want_in);
        assert_eq!(
            outs,
            [
                "audio_pgm_out",
                "audio_pgm_out_0",
                "audio_pgm_out_1",
                "audio_pgm_out_2"
            ]
        );
        let (ins, outs) = audio_pads(&props(2, 2, 3));
        assert_eq!(ins, want_in);
        assert_eq!(
            outs,
            [
                "audio_pgm_out",
                "audio_prv_out",
                "audio_pgm_out_0",
                "audio_prv_out_0",
                "audio_pgm_out_1",
                "audio_prv_out_1",
                "audio_pgm_out_2",
                "audio_prv_out_2"
            ]
        );
    }

    #[test]
    fn track_pads_need_audio_and_stop_at_eight() {
        let mut p = props(2, 1, 3);
        p.insert("audio".to_string(), PropertyValue::Bool(false));
        let e = built(&p).err().expect("refused").to_string();
        assert!(e.contains("audio_out_tracks=3 needs audio=true"), "{}", e);
        assert_eq!(Settings::parse(&props(2, 1, 99)).audio_tracks, 8);
    }

    /// Stops the pipeline when the test ends, also when it panics.
    struct StopOnDrop(gst::Pipeline);

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            let _ = self.0.set_state(gst::State::Null);
        }
    }

    const TRACKS: usize = 4;

    /// The level of input `i`'s summed audio.
    fn sum_level(i: usize) -> f64 {
        [0.30, 0.90][i]
    }

    /// The level of input `i`'s track `k`: no two sources share one.
    fn track_level(i: usize, k: usize) -> f64 {
        [0.05, 0.45][i] + [0.05, 0.10][i] * k as f64
    }

    /// The peak of the audio that arrives now.
    fn peak(sink: &gst_app::AppSink) -> f64 {
        let mut peak = 0.0f32;
        for _ in 0..6 {
            let s = sink
                .try_pull_sample(gst::ClockTime::from_seconds(5))
                .expect("no audio");
            let caps = s.caps().unwrap().structure(0).unwrap();
            assert_eq!(caps.get::<i32>("rate").unwrap(), 48000);
            assert_eq!(caps.get::<i32>("channels").unwrap(), 2);
            assert_eq!(caps.get::<&str>("format").unwrap(), "F32LE");
            let map = s.buffer().unwrap().map_readable().unwrap();
            for c in map.as_slice().as_chunks::<4>().0 {
                peak = peak.max(f32::from_le_bytes(*c).abs());
            }
        }
        f64::from(peak)
    }

    /// Every output of a bus carries input `on`'s audio: the summed pad and
    /// each track's.
    fn assert_bus_carries(sinks: &[gst_app::AppSink], bus: &str, on: usize) {
        let want: Vec<f64> = std::iter::once(sum_level(on))
            .chain((0..TRACKS).map(|k| track_level(on, k)))
            .collect();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let got: Vec<f64> = sinks.iter().map(peak).collect();
            if got.iter().zip(&want).all(|(g, w)| (g - w).abs() < 0.02) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{} on input {}: want {:?}, got {:?}",
                bus,
                on,
                want,
                got
            );
        }
    }

    /// Two inputs, two buses, four tracks, a tone of its own level on every
    /// input pad. `program` moves the summed pad and every track pad of
    /// `audio_pgm_out`, `preview` those of `audio_prv_out`, and neither moves
    /// the other bus.
    #[test]
    fn every_track_is_cut_with_its_bus() {
        let r = built(&props(2, 2, TRACKS as u64)).unwrap();
        let pipeline = gst::Pipeline::new();
        let mut elements = HashMap::new();
        for (id, e) in &r.elements {
            pipeline.add(e).unwrap();
            elements.insert(id.clone(), e.clone());
        }
        let _stop = StopOnDrop(pipeline.clone());
        for (a, b) in &r.internal_links {
            elements[&a.element_id]
                .link_pads(
                    a.pad_name.as_deref(),
                    &elements[&b.element_id],
                    b.pad_name.as_deref(),
                )
                .unwrap();
        }
        for i in 0..2 {
            let mut sources = vec![(format!("t:audio_queue_{}", i), sum_level(i))];
            for k in 0..TRACKS {
                let queue = format!("t:audio_queue_{}_{}", i, k);
                sources.push((queue, track_level(i, k)));
            }
            for (target, volume) in sources {
                let src = gst::parse::bin_from_description(
                    &format!(
                        "audiotestsrc is-live=true wave=sine freq=440 volume={} ! \
                         audio/x-raw,format=F32LE,rate=48000,channels=2 ! identity",
                        volume
                    ),
                    true,
                )
                .unwrap();
                pipeline.add(&src).unwrap();
                src.link(&elements[&target]).unwrap();
            }
        }
        // Per bus: the summed output, then the track outputs.
        let [pgm_sinks, prv_sinks] = ["t:audio_pgm_out", "t:audio_prv_out"].map(|out| {
            std::iter::once(out.to_string())
                .chain((0..TRACKS).map(|k| format!("{}_{}", out, k)))
                .map(|name| {
                    let sink = gst_app::AppSink::builder()
                        .sync(false)
                        .max_buffers(4)
                        .drop(true)
                        .build();
                    pipeline.add(&sink).unwrap();
                    elements[&name].link(&sink).unwrap();
                    sink
                })
                .collect::<Vec<_>>()
        });
        let pgm = elements["t:selector"].clone();
        let prv = elements["t:selector_prv"].clone();
        assert_eq!(selectors_of(&pgm).len(), 1 + TRACKS);
        assert_eq!(selectors_of(&prv).len(), 1 + TRACKS);
        pipeline.set_state(gst::State::Playing).unwrap();

        let cut = |selector: &gst::Element, input: u64| {
            set_program(selector, ACTIVE_INPUT_PROPERTY, &PropertyValue::UInt(input))
                .unwrap()
                .unwrap();
        };
        assert_bus_carries(&pgm_sinks, "program", 0);
        assert_bus_carries(&prv_sinks, "preview", 0);
        cut(&pgm, 1);
        assert_bus_carries(&pgm_sinks, "program", 1);
        assert_bus_carries(&prv_sinks, "preview", 0);
        cut(&prv, 1);
        assert_bus_carries(&prv_sinks, "preview", 1);
        assert_bus_carries(&pgm_sinks, "program", 1);
        cut(&pgm, 0);
        assert_bus_carries(&pgm_sinks, "program", 0);
        assert_bus_carries(&prv_sinks, "preview", 1);
    }
}
