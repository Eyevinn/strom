//! What the flow's bus handler reports for a contained failure (#1430).
//!
//! Each test runs a real `PipelineManager`, so the handler under test is the one
//! `setup_bus_watch` connects, and reads the `StromEvent`s it broadcasts. The
//! guards are the real ones from `branch_guard`, added to the manager's
//! pipeline next to the flow it was built from.
//!
//! A guard is made to latch the way a real consumer makes it: the branch behind
//! it is an `appsink` whose callback answers `ERROR`. An error is posted on the
//! bus by hand, with a chosen element as its source, because the point is how
//! the handler classifies the source, and a real element posts its error at a
//! time the test cannot choose. The flow keeps running, so the guard of a
//! branch that has not failed is still open when the error arrives.
//!
//! The handler dispatches in order, so after the event under test a sentinel
//! warning is posted and everything up to it is read: a `PipelineError` that
//! the handler should not have sent would be in front of it.

use super::PipelineManager;
use crate::blocks::builtin::branch_guard::{
    branch_guard_input_reporting_part, branch_guard_mixer_output, is_latched,
};
use crate::blocks::BlockRegistry;
use crate::events::EventBroadcaster;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::time::Duration;
use strom_types::{ContainedFailure, Element, Flow, PropertyValue, StromEvent};
use tokio::sync::broadcast::Receiver;

/// How long a test waits for something that must happen.
const DEADLINE: Duration = Duration::from_secs(10);

/// The text of the warning that ends a read.
const SENTINEL: &str = "sentinel";

/// What the handler broadcast, reduced to what the tests look at.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Warning {
        source: Option<String>,
        text: String,
        contained: Option<ContainedFailure>,
    },
    Error {
        source: Option<String>,
        text: String,
    },
}

impl Seen {
    fn source(&self) -> Option<&str> {
        match self {
            Seen::Warning { source, .. } | Seen::Error { source, .. } => source.as_deref(),
        }
    }
}

/// Bus handlers only fire with a GLib main loop running, as in `main()`.
fn ensure_glib_main_loop() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(crate::gst::start_glib_main_loop);
}

fn flow() -> Flow {
    let mut flow = Flow::new("Contained bus test");
    flow.elements = vec![
        Element {
            id: "src".to_string(),
            element_type: "videotestsrc".to_string(),
            properties: HashMap::from([("is-live".to_string(), PropertyValue::Bool(true))]),
            pad_properties: HashMap::new(),
            position: (0.0, 0.0),
        },
        Element {
            id: "sink".to_string(),
            element_type: "fakesink".to_string(),
            properties: HashMap::new(),
            pad_properties: HashMap::new(),
            position: (100.0, 0.0),
        },
    ];
    flow.links = vec![strom_types::Link {
        from: "src".to_string(),
        to: "sink".to_string(),
    }];
    flow
}

fn element(factory: &str, name: &str) -> gst::Element {
    gst::ElementFactory::make(factory)
        .name(name)
        .build()
        .unwrap_or_else(|e| panic!("{factory} {name}: {e}"))
}

fn live_source(name: &str) -> gst::Element {
    let source = element("videotestsrc", name);
    source.set_property("is-live", true);
    source
}

/// An `appsink` whose callback answers `ERROR` to every buffer, so the guard in
/// front of it latches. It needs no preroll, so it does not hold the flow in
/// PAUSED. The callback holds no GStreamer object.
fn failing_sink(name: &str) -> gst::Element {
    let sink = element("appsink", name);
    sink.set_property("sync", false);
    sink.set_property("async", false);
    sink.downcast_ref::<gstreamer_app::AppSink>()
        .expect("an appsink")
        .set_callbacks(
            gstreamer_app::AppSinkCallbacks::builder()
                .new_sample(|sink| {
                    let _ = sink.pull_sample();
                    Err(gst::FlowError::Error)
                })
                .build(),
        );
    sink
}

/// Add `chain` to `pipeline` and link it in order.
fn add_chain(pipeline: &gst::Pipeline, chain: &[&gst::Element]) {
    for element in chain {
        pipeline.add(*element).expect("add to the pipeline");
    }
    for pair in chain.windows(2) {
        pair[0]
            .link(pair[1])
            .unwrap_or_else(|e| panic!("{} -> {}: {e}", pair[0].name(), pair[1].name()));
    }
}

struct Rig {
    manager: PipelineManager,
    rx: Receiver<StromEvent>,
}

impl Rig {
    /// A manager built from the flow `src -> sink`. Nothing runs yet: the test
    /// adds its chains to `manager.pipeline` and then calls [`Rig::start`].
    fn new() -> Self {
        gst::init().unwrap();
        ensure_glib_main_loop();
        let events = EventBroadcaster::default();
        let rx = events.subscribe();
        let registry = BlockRegistry::new("test_blocks.json");
        let manager = PipelineManager::new(
            &flow(),
            events,
            &registry,
            Vec::new(),
            "all".to_string(),
            None,
            std::path::PathBuf::from("./media"),
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            Vec::new(),
        )
        .expect("build the flow");
        Self { manager, rx }
    }

    fn pipeline(&self) -> &gst::Pipeline {
        &self.manager.pipeline
    }

    fn by_name(&self, name: &str) -> gst::Element {
        self.pipeline()
            .by_name(name)
            .unwrap_or_else(|| panic!("{name} in the pipeline"))
    }

    fn start(&mut self) {
        self.manager.start().expect("start the flow");
        let (result, state, _) = self
            .manager
            .pipeline
            .state(gst::ClockTime::from_seconds(10));
        assert!(result.is_ok() && state == gst::State::Playing, "{state:?}");
    }

    fn post_error(&self, source: &gst::Element, text: &str) {
        self.pipeline()
            .bus()
            .unwrap()
            .post(
                gst::message::Error::builder(gst::StreamError::Failed, text)
                    .src(source)
                    .build(),
            )
            .unwrap();
    }

    fn post_warning(&self, source: &gst::Element, text: &str) {
        self.pipeline()
            .bus()
            .unwrap()
            .post(
                gst::message::Warning::builder(gst::StreamError::Failed, text)
                    .src(source)
                    .build(),
            )
            .unwrap();
    }

    /// Read events until `done` is true for one of them. Events that are not a
    /// warning or an error are skipped.
    async fn read_until(&mut self, done: impl Fn(&Seen) -> bool) -> Vec<Seen> {
        let mut seen = Vec::new();
        let finished = tokio::time::timeout(DEADLINE, async {
            loop {
                let event = match self.rx.recv().await {
                    Ok(event) => event,
                    Err(_) => continue,
                };
                let item = match event {
                    StromEvent::PipelineWarning {
                        warning,
                        source,
                        contained,
                        ..
                    } => Seen::Warning {
                        source,
                        text: warning,
                        contained,
                    },
                    StromEvent::PipelineError { error, source, .. } => Seen::Error {
                        source,
                        text: error,
                    },
                    _ => continue,
                };
                let last = done(&item);
                seen.push(item);
                if last {
                    return;
                }
            }
        })
        .await;
        assert!(
            finished.is_ok(),
            "the event did not arrive in {DEADLINE:?}; saw {seen:?}"
        );
        seen
    }

    /// Post the sentinel and read up to it. Whatever the handler broadcast for
    /// the messages posted before it is in the result.
    async fn flush(&mut self) -> Vec<Seen> {
        let pipeline = self.pipeline().clone();
        self.post_warning(pipeline.upcast_ref(), SENTINEL);
        self.read_until(|seen| matches!(seen, Seen::Warning { text, .. } if text == SENTINEL))
            .await
    }

    fn stop(&mut self) {
        let _ = self.manager.stop();
    }
}

fn from<'a>(seen: &'a [Seen], source: &'a str) -> impl Iterator<Item = &'a Seen> + 'a {
    seen.iter().filter(move |s| s.source() == Some(source))
}

fn errors(seen: &[Seen]) -> Vec<&Seen> {
    seen.iter()
        .filter(|s| matches!(s, Seen::Error { .. }))
        .collect()
}

/// A guard that latches posts one warning, and the handler puts the block it
/// names in the field. With the handler ignoring the message's details, or the
/// guard not posting them, `contained` is `None` and this fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_guard_latching_gives_one_warning_with_the_field() {
    let mut rig = Rig::new();
    let guard = branch_guard_mixer_output("bad:mixer_out_guard_0").unwrap();
    add_chain(
        rig.pipeline(),
        &[&live_source("d_src"), &guard, &failing_sink("d_sink")],
    );
    rig.start();

    let first = rig
        .read_until(|s| s.source() == Some("bad:mixer_out_guard_0"))
        .await;
    let rest = rig.flush().await;
    rig.stop();

    match first.last() {
        Some(Seen::Warning {
            contained: Some(contained),
            ..
        }) => assert_eq!(contained.block_id, "bad"),
        other => panic!("the guard's warning has no field: {other:?}"),
    }
    assert!(is_latched(&guard));
    assert!(errors(&first).is_empty() && errors(&rest).is_empty());
    // One warning: no second one follows the first.
    assert_eq!(
        from(&rest, "bad:mixer_out_guard_0").count(),
        0,
        "a second warning from the guard: {rest:?}"
    );
}

/// The warning the guard posted, read whole: the field names the block and the
/// part.
#[tokio::test(flavor = "multi_thread")]
async fn the_field_names_the_block_and_the_part() {
    let mut rig = Rig::new();
    let input_guard = branch_guard_input_reporting_part("mix:guard_0", "input").unwrap();
    let output_guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
    add_chain(
        rig.pipeline(),
        &[&live_source("i_src"), &input_guard, &failing_sink("i_sink")],
    );
    add_chain(
        rig.pipeline(),
        &[
            &live_source("o_src"),
            &output_guard,
            &failing_sink("o_sink"),
        ],
    );
    rig.start();

    let mut seen = Vec::new();
    while !(from(&seen, "mix:guard_0").count() == 1
        && from(&seen, "cons:mixer_out_guard_0").count() == 1)
    {
        seen.extend(
            rig.read_until(|s| {
                s.source() == Some("mix:guard_0") || s.source() == Some("cons:mixer_out_guard_0")
            })
            .await,
        );
    }
    rig.stop();

    let contained_of = |source: &str| match from(&seen, source).next() {
        Some(Seen::Warning { contained, .. }) => contained.clone(),
        other => panic!("{source}: {other:?}"),
    };
    assert_eq!(
        contained_of("mix:guard_0"),
        Some(ContainedFailure {
            block_id: "mix".to_string(),
            part: Some("input".to_string()),
        })
    );
    assert_eq!(
        contained_of("cons:mixer_out_guard_0"),
        Some(ContainedFailure {
            block_id: "cons".to_string(),
            part: None,
        })
    );
}

/// A routine GStreamer warning, from an element the flow was built with, has no
/// field. With the field set on every warning this fails.
#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_warning_has_no_field() {
    let mut rig = Rig::new();
    let guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
    let behind = element("queue", "o_q");
    add_chain(
        rig.pipeline(),
        &[
            &live_source("o_src"),
            &guard,
            &behind,
            &element("fakesink", "o_sink"),
        ],
    );
    rig.start();

    // One from the flow's own element, one from an element behind a guard:
    // neither is a contained failure.
    let sink = rig.by_name("sink");
    rig.post_warning(&sink, "ordinary");
    rig.post_warning(&behind, "ordinary behind the guard");
    let seen = rig.flush().await;
    rig.stop();

    let ordinary: Vec<_> = seen
        .iter()
        .filter(|s| matches!(s, Seen::Warning { text, .. } if text.starts_with("ordinary")))
        .collect();
    assert_eq!(ordinary.len(), 2, "{seen:?}");
    for item in ordinary {
        assert!(
            matches!(
                item,
                Seen::Warning {
                    contained: None,
                    ..
                }
            ),
            "{item:?}"
        );
    }
    assert!(!is_latched(&guard), "a warning latched the guard");
}

/// An error from an element behind a mixer output guard is reported as a
/// warning with the field, and no `PipelineError`. The guard has not latched:
/// the element posted before returning the flow error. The handler latches it,
/// so the branch is off as the warning says.
///
/// With the conversion left out of the handler the error arrives as a
/// `PipelineError` and the first assertion fails; with the walk answering "not
/// contained" for an open guard it fails the same way; with the guard not
/// latched the last assertion fails.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_from_a_contained_branch_before_the_latch_is_a_warning() {
    let mut rig = Rig::new();
    let guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
    let behind = element("queue", "o_q");
    add_chain(
        rig.pipeline(),
        &[
            &live_source("o_src"),
            &guard,
            &behind,
            &element("fakesink", "o_sink"),
        ],
    );
    rig.start();
    assert!(!is_latched(&guard), "the guard latched with no failure");

    rig.post_error(&behind, "Internal data stream error.");
    let seen = rig.flush().await;
    rig.stop();

    assert!(
        errors(&seen).is_empty(),
        "a PipelineError was sent: {seen:?}"
    );
    let reported: Vec<_> = from(&seen, "o_q").collect();
    assert_eq!(reported.len(), 1, "{seen:?}");
    match reported[0] {
        Seen::Warning {
            text, contained, ..
        } => {
            assert!(text.contains("Internal data stream error."), "{text}");
            assert!(text.contains("stays off until the flow restarts"), "{text}");
            assert_eq!(
                contained,
                &Some(ContainedFailure {
                    block_id: "cons".to_string(),
                    part: None,
                })
            );
        }
        other => panic!("not a warning: {other:?}"),
    }
    assert!(is_latched(&guard), "the branch is not off");
}

/// The same error after the guard has latched: a warning with the field, and no
/// `PipelineError`.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_from_a_contained_branch_after_the_latch_is_a_warning() {
    let mut rig = Rig::new();
    let guard = branch_guard_mixer_output("bad:mixer_out_guard_0").unwrap();
    // An identity passes the sink's flow return on without posting anything,
    // so the only error on the bus is the one the test posts.
    let behind = element("identity", "d_i");
    add_chain(
        rig.pipeline(),
        &[
            &live_source("d_src"),
            &guard,
            &behind,
            &failing_sink("d_sink"),
        ],
    );
    rig.start();

    rig.read_until(|s| s.source() == Some("bad:mixer_out_guard_0"))
        .await;
    assert!(is_latched(&guard));

    rig.post_error(&behind, "Internal data stream error.");
    let seen = rig.flush().await;
    rig.stop();

    assert!(
        errors(&seen).is_empty(),
        "a PipelineError was sent: {seen:?}"
    );
    assert!(
        from(&seen, "d_i").any(|s| matches!(
            s,
            Seen::Warning { contained: Some(c), .. } if c.block_id == "bad"
        )),
        "{seen:?}"
    );
}

/// Errors that are not from a contained branch stay errors: an element of the
/// flow, the pipeline itself, an element behind the mixer's own input guard
/// (the mixer is not a contained branch), and an element that also has an
/// input outside the guard. None of them latches a guard.
///
/// With the handler turning every error into a warning, or the walk accepting
/// an input guard, this fails.
#[tokio::test(flavor = "multi_thread")]
async fn an_error_from_outside_a_contained_branch_is_still_an_error() {
    let mut rig = Rig::new();
    let out_guard = branch_guard_mixer_output("cons:mixer_out_guard_0").unwrap();
    let in_guard = branch_guard_input_reporting_part("mix:guard_0", "input").unwrap();
    let mixer_like = element("queue", "m_q");
    add_chain(
        rig.pipeline(),
        &[
            &live_source("m_src"),
            &in_guard,
            &mixer_like,
            &element("fakesink", "m_sink"),
        ],
    );
    // A consumer with a second input that no guard stands in front of.
    let funnel = element("funnel", "u_mux");
    add_chain(
        rig.pipeline(),
        &[
            &live_source("u_src"),
            &out_guard,
            &funnel,
            &element("fakesink", "u_sink"),
        ],
    );
    let other = live_source("u_other");
    rig.pipeline().add(&other).unwrap();
    other.link(&funnel).unwrap();
    rig.start();

    let flow_src = rig.by_name("src");
    let pipeline: gst::Element = rig.pipeline().clone().upcast();
    for (source, text) in [
        (&flow_src, "from the flow"),
        (&pipeline, "from the pipeline"),
        (&mixer_like, "from behind the input guard"),
        (&funnel, "from an element with an open input"),
    ] {
        rig.post_error(source, text);
    }
    let seen = rig.flush().await;
    rig.stop();

    let error_texts: Vec<&str> = seen
        .iter()
        .filter_map(|s| match s {
            Seen::Error { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        error_texts,
        [
            "from the flow",
            "from the pipeline",
            "from behind the input guard",
            "from an element with an open input"
        ],
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|s| matches!(
            s,
            Seen::Warning {
                contained: Some(_),
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(!is_latched(&out_guard) && !is_latched(&in_guard));
}

/// A real failing consumer behind a queue: the queue posts "Internal data
/// stream error" itself, at the time it chooses, and the guard latches when the
/// queue's flow return reaches it. Whichever comes first, the handler reports
/// no `PipelineError`, and everything it reports for the queue carries the
/// field.
///
/// Nothing is posted by hand here, so this is the ordering the real elements
/// produce. It cannot say which of the two came first; the two orders are
/// pinned by the tests above.
#[tokio::test(flavor = "multi_thread")]
async fn a_real_failing_consumer_behind_a_queue_gives_no_error() {
    let mut rig = Rig::new();
    let guard = branch_guard_mixer_output("bad:mixer_out_guard_0").unwrap();
    add_chain(
        rig.pipeline(),
        &[
            &live_source("q_src"),
            &guard,
            &element("queue", "q_q"),
            &failing_sink("q_sink"),
        ],
    );
    rig.start();

    // Wait for the failure to be reported, from the guard or from the queue.
    let mut seen = rig
        .read_until(|s| {
            matches!(
                s,
                Seen::Warning {
                    contained: Some(_),
                    ..
                }
            ) || matches!(s, Seen::Error { .. })
        })
        .await;
    seen.extend(rig.flush().await);
    rig.stop();

    assert!(
        errors(&seen).is_empty(),
        "a PipelineError was sent: {seen:?}"
    );
    assert!(is_latched(&guard), "the branch is not off: {seen:?}");
    for item in from(&seen, "q_q").chain(from(&seen, "bad:mixer_out_guard_0")) {
        assert!(
            matches!(item, Seen::Warning { contained: Some(c), .. } if c.block_id == "bad"),
            "{item:?}"
        );
    }
}
