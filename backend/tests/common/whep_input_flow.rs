//! A WHEP Input in a flow built as `start_flow` builds one, so the flow's own
//! dynamic-pad handlers watch the block's elements (#1990). Installing the
//! block into a bare pipeline, as `super::block::install` does, leaves those
//! handlers out.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use strom::blocks::builtin::get_builder;
use strom::gst::pipeline::PipelineManager;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Element, Flow, Link, PropertyValue};

/// Peak (of 32767) above which audio is the server's tone. The block's
/// liveadder sends exact silence while it has no input.
const TONE_PEAK: u16 = 1000;

/// A started flow: WHEP Input `cli`, with `video_out` and `audio_out` each
/// into an appsink. Stopped on drop.
pub struct WhepInputFlow {
    manager: PipelineManager,
    video: Arc<AtomicU64>,
    tone: Arc<AtomicU64>,
}

impl Drop for WhepInputFlow {
    fn drop(&mut self) {
        let _ = self.manager.stop();
    }
}

fn appsink(id: &str) -> Element {
    Element {
        id: id.to_string(),
        element_type: "appsink".to_string(),
        properties: [("sync", false), ("async", false)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), PropertyValue::Bool(v)))
            .collect(),
        pad_properties: Default::default(),
        position: (0.0, 0.0),
    }
}

/// Count in `counter` the samples of the appsink `name` that `counts` accepts.
fn count_samples(
    pipeline: &gst::Pipeline,
    name: &str,
    caps: &str,
    counter: &Arc<AtomicU64>,
    counts: fn(&gst::Sample) -> bool,
) {
    let sink = pipeline
        .by_name(name)
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .expect("the flow has the appsink");
    sink.set_caps(Some(&caps.parse::<gst::Caps>().expect("caps parse")));
    let counter = Arc::clone(counter);
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if counts(&sample) {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
}

/// Whether an S16LE sample holds more than silence.
fn is_tone(sample: &gst::Sample) -> bool {
    let Some(Ok(map)) = sample.buffer().map(|b| b.map_readable()) else {
        return false;
    };
    map.as_chunks::<2>()
        .0
        .iter()
        .any(|b| i16::from_le_bytes(*b).unsigned_abs() > TONE_PEAK)
}

impl WhepInputFlow {
    /// Build and start the flow, pulling from `url`. Needs a multi-thread
    /// tokio runtime, as `PipelineManager::new` does.
    pub fn start(url: &str, implementation: &str) -> Self {
        let properties: std::collections::HashMap<String, PropertyValue> = [
            ("whep_endpoint", PropertyValue::String(url.to_string())),
            (
                "implementation",
                PropertyValue::String(implementation.to_string()),
            ),
            ("num_video_tracks", PropertyValue::UInt(1)),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        // The API computes these when it stores a flow.
        let computed_external_pads = get_builder("builtin.whep_input")
            .expect("whep_input builder")
            .get_external_pads(&properties);
        let mut flow = Flow::new("whep_input_first_connection");
        flow.blocks.push(BlockInstance {
            id: "cli".to_string(),
            block_definition_id: "builtin.whep_input".to_string(),
            name: None,
            properties,
            position: Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads,
        });
        flow.elements.push(appsink("vsink"));
        flow.elements.push(appsink("asink"));
        for (from, to) in [
            ("cli:video_out", "vsink:sink"),
            ("cli:audio_out", "asink:sink"),
        ] {
            flow.links.push(Link {
                from: from.to_string(),
                to: to.to_string(),
            });
        }

        let manager = super::manager::build(&flow).expect("build the WHEP Input flow");
        let mut this = Self {
            manager,
            video: Arc::default(),
            tone: Arc::default(),
        };
        let pipeline = this.manager.pipeline();
        count_samples(pipeline, "vsink", "video/x-raw", &this.video, |_| true);
        count_samples(
            pipeline,
            "asink",
            "audio/x-raw,format=S16LE",
            &this.tone,
            is_tone,
        );
        this.manager.start().expect("start the WHEP Input flow");
        this
    }

    /// Decoded video frames and audio buffers holding the tone, so far.
    pub fn received(&self) -> (u64, u64) {
        (
            self.video.load(Ordering::SeqCst),
            self.tone.load(Ordering::SeqCst),
        )
    }

    /// Names of the auto-tees the flow gave the block's pads: none, unless the
    /// generic pad handler took a stream from the block.
    pub fn auto_tees(&self) -> Vec<String> {
        self.manager
            .pipeline()
            .children()
            .iter()
            .map(|e| e.name().to_string())
            .filter(|n| n.starts_with("cli:") && n.ends_with("_autotee"))
            .collect()
    }

    /// Wait until `more` video frames and tone buffers beyond `from` arrived.
    pub fn wait_for_media(
        &self,
        from: (u64, u64),
        more: (u64, u64),
        bound: Duration,
    ) -> Result<(), String> {
        let start = Instant::now();
        loop {
            let (video, tone) = self.received();
            if video >= from.0 + more.0 && tone >= from.1 + more.1 {
                return Ok(());
            }
            if start.elapsed() >= bound {
                return Err(format!(
                    "no media after {:?}: video {} (from {}), tone {} (from {}), auto-tees {:?}",
                    bound,
                    video,
                    from.0,
                    tone,
                    from.1,
                    self.auto_tees()
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}
