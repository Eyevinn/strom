//! Tests against a real `cefsrc`, the gstcefsrc element behind HTML sources and
//! DSK graphics.
//!
//! `cefsrc` is not in the distro GStreamer packages, so these skip wherever it
//! is missing — which is every CI job except `Test (Linux, cefsrc)`. That job
//! sets `STROM_REQUIRE_CEF=1`, which turns the skip into a failure.
//!
//! Chromium paints only when the page changes, so an idle page emits no
//! buffers. Every page here animates something to keep frames coming.
//!
//! Pages are named and guarded here as they are in Strom: every test calls
//! [`cef_ready`], which opens the debug port before the first `cefsrc` starts.
//!
//! CEF initialises once per process and is slow the first time, so every wait
//! polls against a generous deadline, and the tests run serially.

use base64::Engine;
use futures::{SinkExt, StreamExt};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serial_test::serial;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};
use strom::state::AppState;
use strom_types::{Flow, FlowId, Link, PropertyValue};

pub mod common;

/// Budget for the first frame. CEF's first initialisation in a process takes
/// several seconds on a CI runner.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(60);

/// Awaits `call` with a deadline, and names it if it does not come back.
async fn within_deadline<T>(what: &str, call: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(FIRST_FRAME_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| panic!("{what} did not return within {FIRST_FRAME_TIMEOUT:?}"))
}

/// What the process has logged. The guard of a page logs from a task of its
/// own, so only a process-wide subscriber sees it.
fn logs() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(buffer.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("no other subscriber");
        buffer
    })
}

/// Keeps what is logged, and passes it on to the test's output.
#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        std::io::Write::write_all(&mut std::io::stderr(), data)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What has been logged after the first `start` bytes.
fn logs_since(start: usize) -> String {
    String::from_utf8_lossy(&logs().lock().unwrap()[start..]).into_owned()
}

/// Whether `cefsrc` is here to test, with CEF set up as Strom sets it up: CEF
/// reads its switches once per process, and these tests run in no fixed order.
fn cef_ready() -> bool {
    if !common::cef_available() {
        return false;
    }
    logs();
    static CONFIGURE: Once = Once::new();
    CONFIGURE.call_once(|| {
        strom::cef_flags::configure(strom::cef_flags::CefSetup {
            cache_path: &std::env::temp_dir().join("strom-cefsrc-test"),
            debug_port: None,
            full_devtools: false,
            auth_configured: false,
        });
    });
    true
}

/// A `data:` URL for a transparent page covered by `body_css`, with a small
/// corner square that changes every animation frame so Chromium keeps painting.
fn animated_page_url(body_css: &str) -> String {
    let html = format!(
        "<!doctype html><html><body style=\"margin:0;{body_css}\">\
         <div id=\"tick\" style=\"position:fixed;left:0;top:0;width:4px;height:4px\"></div>\
         <script>\
         let n = 0;\
         const tick = document.getElementById('tick');\
         (function frame() {{\
           tick.style.background = (n++ % 2) ? '#f00' : '#00f';\
           requestAnimationFrame(frame);\
         }})();\
         </script></body></html>"
    );
    format!(
        "data:text/html;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(html)
    )
}

fn element(id: &str, element_type: &str, props: &[(&str, PropertyValue)]) -> strom_types::Element {
    strom_types::Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

fn link(from: &str, to: &str) -> Link {
    Link {
        from: from.to_string(),
        to: to.to_string(),
    }
}

fn string(s: &str) -> PropertyValue {
    PropertyValue::String(s.to_string())
}

/// `cefsrc -> appsink`, with the appsink's caps choosing the render size.
fn source_tap_flow(name: &str, url: &str) -> Flow {
    let mut flow = Flow::new(name);
    flow.elements
        .push(element("cef", "cefsrc", &[("url", string(url))]));
    flow.elements.push(element(
        "tap",
        "appsink",
        &[
            (
                "caps",
                string("video/x-raw,format=BGRA,width=320,height=180"),
            ),
            ("sync", PropertyValue::Bool(false)),
            ("max-buffers", PropertyValue::UInt(2)),
            ("drop", PropertyValue::Bool(true)),
        ],
    ));
    flow.links.push(link("cef:src", "tap:sink"));
    flow
}

/// Looks up an element of a running flow. The caller must drop the returned
/// reference before stopping the flow, or the pipeline cannot finalize.
async fn running_element(state: &AppState, flow_id: &FlowId, name: &str) -> gst::Element {
    let pipelines = state.pipelines_read().await;
    pipelines
        .get(flow_id)
        .expect("flow is running")
        .pipeline()
        .by_name(name)
        .unwrap_or_else(|| panic!("element {name} in pipeline"))
}

/// Looks up an element a block built, which its pipeline knows by id and not by
/// GStreamer name. The caller drops it before stopping the flow, as above.
async fn block_element(state: &AppState, flow_id: &FlowId, id: &str) -> gst::Element {
    let pipelines = state.pipelines_read().await;
    pipelines
        .get(flow_id)
        .expect("flow is running")
        .element_weak_refs()
        .into_iter()
        .find(|(name, _)| name == id)
        .and_then(|(_, element)| element.upgrade())
        .unwrap_or_else(|| panic!("element {id} in pipeline"))
}

/// Pulls samples until `accept` returns true for one, or the deadline passes.
fn pull_until(
    appsink: &gst_app::AppSink,
    timeout: Duration,
    mut accept: impl FnMut(&gst::Sample) -> bool,
) -> Option<gst::Sample> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
            if accept(&sample) {
                return Some(sample);
            }
        }
    }
    None
}

/// BGRA bytes of the pixel at (x, y).
fn pixel(sample: &gst::Sample, x: usize, y: usize) -> [u8; 4] {
    let caps = sample.caps().expect("sample caps");
    let info = gstreamer_video::VideoInfo::from_caps(caps).expect("video caps");
    assert_eq!(info.format(), gstreamer_video::VideoFormat::Bgra);
    let buffer = sample.buffer().expect("sample buffer");
    let map = buffer.map_readable().expect("readable buffer");
    let offset = info.offset()[0] + y * info.stride()[0] as usize + x * 4;
    map[offset..offset + 4].try_into().unwrap()
}

/// Threads of this process, from `/proc/self/task`.
fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

/// Every process descended from this one. CEF's browser, zygote, GPU and
/// renderer processes are children and grandchildren of the test process.
fn descendant_processes() -> Vec<(u32, String)> {
    let mut parent_of = HashMap::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // The command name is parenthesised and may itself contain spaces or
        // parentheses, so split after the last ')'.
        let Some((head, tail)) = stat.rsplit_once(')') else {
            continue;
        };
        let comm = head
            .split_once('(')
            .map(|(_, c)| c)
            .unwrap_or("")
            .to_string();
        if let Some(ppid) = tail.split_whitespace().nth(1).and_then(|p| p.parse().ok()) {
            parent_of.insert(pid, (ppid, comm));
        }
    }
    let me = std::process::id();
    let mut out = Vec::new();
    for (&pid, (_, comm)) in &parent_of {
        let mut ancestor = pid;
        while let Some(&(ppid, _)) = parent_of.get(&ancestor) {
            if ppid == me {
                out.push((pid, comm.clone()));
                break;
            }
            ancestor = ppid;
        }
    }
    out.sort();
    out
}

/// A flow with a `cefsrc` starts, delivers frames, stops and is fully finalized,
/// across repeated restarts, without leaving threads or CEF processes behind.
///
/// The first cycle is the baseline: CEF initialises once per process and keeps
/// its browser-process threads for the life of the process. Later cycles must
/// return to that baseline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn cefsrc_flow_restarts_without_leaking() {
    if !cef_ready() {
        return;
    }

    const CYCLES: usize = 4;
    // Pooled GLib threads can outlive a cycle briefly, so a small excess over
    // the baseline is not a leak. One leaked thread per cycle exceeds it by the
    // last cycle.
    const THREAD_SLACK: usize = 2;

    let state = common::state::new();
    let flow = source_tap_flow("cefsrc_lifecycle", &animated_page_url(""));
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow");

    let mut baseline: Option<(usize, usize)> = None;
    for cycle in 1..=CYCLES {
        state.start_flow(&flow_id).await.expect("start_flow");

        let (pipeline_weak, element_weak_refs) = {
            let pipelines = state.pipelines_read().await;
            let manager = pipelines.get(&flow_id).expect("flow is running");
            (manager.pipeline_weak(), manager.element_weak_refs())
        };

        let tap = running_element(&state, &flow_id, "tap")
            .await
            .downcast::<gst_app::AppSink>()
            .expect("tap is an appsink");
        let timeout = if cycle == 1 {
            FIRST_FRAME_TIMEOUT
        } else {
            Duration::from_secs(20)
        };
        let mut frames = 0;
        let delivered = tokio::task::block_in_place(|| {
            pull_until(&tap, timeout, |_| {
                frames += 1;
                frames >= 5
            })
        });
        assert!(
            delivered.is_some(),
            "cycle {cycle}: cefsrc delivered {frames} frames within {timeout:?}, expected 5"
        );
        drop(delivered);
        drop(tap);

        state.stop_flow(&flow_id).await.expect("stop_flow");

        // CEF closes its browser asynchronously, so give finalization a moment
        // rather than asserting the instant stop returns.
        let deadline = Instant::now() + Duration::from_secs(10);
        while pipeline_weak.upgrade().is_some() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(
            pipeline_weak.upgrade().is_none(),
            "cycle {cycle}: pipeline still alive 10s after stop_flow"
        );
        let leaked: Vec<_> = element_weak_refs
            .iter()
            .filter_map(|(name, weak)| weak.upgrade().map(|_| name.clone()))
            .collect();
        assert!(
            leaked.is_empty(),
            "cycle {cycle}: elements still alive after stop_flow: {leaked:?}"
        );

        match baseline {
            None => {
                // Let the first browser's renderer exit before sampling.
                tokio::time::sleep(Duration::from_secs(3)).await;
                let processes = descendant_processes();
                baseline = Some((thread_count(), processes.len()));
                eprintln!(
                    "baseline after cycle 1: {} threads, processes {:?}",
                    thread_count(),
                    processes
                );
            }
            Some((base_threads, base_processes)) => {
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let threads = thread_count();
                    let processes = descendant_processes();
                    if threads <= base_threads + THREAD_SLACK && processes.len() <= base_processes {
                        eprintln!(
                            "cycle {cycle}: {threads} threads, {} processes",
                            processes.len()
                        );
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "cycle {cycle}: resources did not return to the cycle-1 baseline \
                         within 20s: {threads} threads (baseline {base_threads}, slack \
                         {THREAD_SLACK}), processes {processes:?} (baseline {base_processes})"
                    );
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }
}

/// `cefsrc` on a vision mixer DSK input delivers buffers to the compositor,
/// through a Video Format block setting only a resolution — the way HTML
/// graphics are wired onto a DSK.
///
/// A DSK chain can stall silently: when negotiation fails, `cefsrc`'s task pauses
/// on not-negotiated and nothing reaches the mixer, with no error on the bus.
/// The known case is a fixed framerate in the chain. gstcefsrc from `c89c2ce`
/// on advertises `framerate=0/1` (variable), which no fixed framerate can meet,
/// and nothing in the chain converts framerate. The pinned gstcefsrc predates
/// that and accepts 1-60 fps, so with today's pin a fixed framerate still
/// negotiates and this test passes either way; it guards that case once the
/// pin moves past `c89c2ce`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn cefsrc_on_dsk_input_reaches_mixer() {
    if !cef_ready() {
        return;
    }
    // The vision mixer's converters ask for the detected GPU mode, which panics
    // if nothing has probed for it — `main` does this at startup.
    strom::gpu::detect_gpu_capabilities();

    const VM: &str = "vm";

    let mut flow = Flow::new("cefsrc_dsk");
    flow.elements.push(element(
        "cef",
        "cefsrc",
        &[("url", string(&animated_page_url("")))],
    ));
    flow.blocks.push(strom_types::BlockInstance {
        id: "fmt".to_string(),
        block_definition_id: "builtin.videoformat".to_string(),
        name: None,
        properties: HashMap::from([("resolution".to_string(), string("640x360"))]),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow.blocks.push(strom_types::BlockInstance {
        id: VM.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties: HashMap::from([
            ("compositor_preference".to_string(), string("cpu")),
            ("num_inputs".to_string(), PropertyValue::UInt(2)),
            ("num_dsk_inputs".to_string(), string("1")),
            ("pgm_resolution".to_string(), string("640x360")),
            ("multiview_resolution".to_string(), string("640x360")),
        ]),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow.elements.push(element("pgm_sink", "fakesink", &[]));
    flow.elements.push(element("mv_sink", "fakesink", &[]));
    flow.links.push(link("cef:src", "fmt:video_in"));
    flow.links.push(link("fmt:video_out", "vm:dsk_in_0"));
    flow.links.push(link("vm:pgm_out", "pgm_sink:sink"));
    flow.links.push(link("vm:multiview_out", "mv_sink:sink"));

    let state = common::state::new();
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow");
    state.start_flow(&flow_id).await.expect("start_flow");

    // The compositor pad fed by the DSK 0 chain, found by its link rather than
    // by index: the pad number depends on the input count after clamping.
    let mixer = running_element(&state, &flow_id, &format!("{VM}:mixer")).await;
    let dsk_pad = mixer
        .sink_pads()
        .into_iter()
        .find(|pad| {
            pad.peer()
                .and_then(|peer| peer.parent_element())
                .is_some_and(|upstream| upstream.name().ends_with("_dsk_0"))
        })
        .unwrap_or_else(|| {
            let pads: Vec<_> = mixer
                .sink_pads()
                .iter()
                .map(|pad| {
                    let upstream = pad.peer().and_then(|p| p.parent_element());
                    format!("{} <- {:?}", pad.name(), upstream.map(|e| e.name()))
                })
                .collect();
            panic!("no mixer sink pad is linked to the DSK 0 chain: {pads:?}")
        });

    let buffers = Arc::new(AtomicU64::new(0));
    let probe = {
        let buffers = buffers.clone();
        dsk_pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                buffers.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            })
            .expect("probe on DSK pad")
    };

    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    while buffers.load(Ordering::Relaxed) < 10 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let delivered = buffers.load(Ordering::Relaxed);
    // The source-to-mixer chain's pad caps, for the failure message: a
    // NOT NEGOTIATED pad shows where the chain stalled.
    let chain_caps: Vec<String> = {
        let pipelines = state.pipelines_read().await;
        let mut caps: Vec<String> = pipelines
            .get(&flow_id)
            .expect("flow is running")
            .get_all_pad_caps()
            .into_iter()
            .filter(|(element, _)| {
                element == "cef" || element.starts_with("fmt:") || element.contains("dsk")
            })
            .flat_map(|(element, pads)| {
                pads.into_iter()
                    .map(move |(pad, _, caps)| format!("{element}:{pad} = {caps}"))
            })
            .collect();
        caps.push(format!(
            "{VM}:mixer:{} = {:?}",
            dsk_pad.name(),
            dsk_pad.current_caps()
        ));
        caps.sort();
        caps
    };

    dsk_pad.remove_probe(probe);
    drop(dsk_pad);
    drop(mixer);
    state.stop_flow(&flow_id).await.expect("stop_flow");

    assert!(
        delivered >= 10,
        "the mixer's DSK pad received {delivered} buffers within {FIRST_FRAME_TIMEOUT:?}, \
         expected 10. Pad caps:\n  {}",
        chain_caps.join("\n  ")
    );
}

/// `cefsrc` emits premultiplied alpha: CSS `rgba(255,255,255,0.5)` over a
/// transparent page paints as BGRA 128,128,128,128, not straight 255,255,255,128.
///
/// Compositing HTML graphics correctly depends on knowing which alpha form they
/// arrive in, and caps cannot say. If a CEF or gstcefsrc bump changes it,
/// translucent graphics composite wrong with no error, so it is pinned here at
/// the source's output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn cefsrc_emits_premultiplied_alpha() {
    if !cef_ready() {
        return;
    }

    let state = common::state::new();
    let flow = source_tap_flow(
        "cefsrc_alpha",
        &animated_page_url("background:rgba(255,255,255,0.5)"),
    );
    let flow_id = flow.id;
    state.upsert_flow(flow).await.expect("upsert_flow");
    state.start_flow(&flow_id).await.expect("start_flow");

    let tap = running_element(&state, &flow_id, "tap")
        .await
        .downcast::<gst_app::AppSink>()
        .expect("tap is an appsink");

    // Frames before the page loads can be transparent or opaque black, so a
    // non-zero centre alpha does not prove the page painted. The corner square
    // turning red or blue does: it is drawn by the page's own script. Sample
    // the centre, far from that square, once it has shown a few times.
    let mut painted = 0;
    let sample = tokio::task::block_in_place(|| {
        pull_until(&tap, FIRST_FRAME_TIMEOUT, |sample| {
            let [b, g, r, a] = pixel(sample, 1, 1);
            let red_or_blue = g < 32 && ((r > 223 && b < 32) || (b > 223 && r < 32));
            if a == 255 && red_or_blue {
                painted += 1;
            }
            painted >= 3
        })
    });
    let centre = sample.as_ref().map(|s| pixel(s, 160, 90));

    drop(sample);
    drop(tap);
    state.stop_flow(&flow_id).await.expect("stop_flow");

    let [b, g, r, a] = centre.expect("cefsrc never painted the page");
    let near = |v: u8, want: u8| v.abs_diff(want) <= 2;
    assert!(
        near(a, 128),
        "alpha of a 50% CSS fill is {a}, expected ~128 (BGRA {b},{g},{r},{a})"
    );
    assert!(
        near(b, 128) && near(g, 128) && near(r, 128),
        "50% white paints as BGRA {b},{g},{r},{a}: expected premultiplied ~128,128,128,128. \
         Straight alpha would read 255,255,255,128; if cefsrc changed to that, anything \
         treating its output as premultiplied over-brightens translucent HTML graphics"
    );
}

/// `HTML Input -> appsink`, small enough to read pixels of.
fn html_input_flow(name: &str, url: &str, strict: bool) -> Flow {
    use strom::blocks::builtin::html_input;

    let mut flow = Flow::new(name);
    flow.blocks.push(strom_types::BlockInstance {
        id: "web".to_string(),
        block_definition_id: html_input::BLOCK_ID.to_string(),
        name: None,
        properties: HashMap::from([
            ("url".to_string(), string(url)),
            (
                html_input::STRICT_NETWORK_PROPERTY.to_string(),
                PropertyValue::Bool(strict),
            ),
            ("width".to_string(), PropertyValue::UInt(320)),
            ("height".to_string(), PropertyValue::UInt(180)),
            ("framerate".to_string(), PropertyValue::UInt(30)),
        ]),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow.elements.push(element(
        "tap",
        "appsink",
        &[
            ("caps", string("video/x-raw,format=BGRA")),
            ("sync", PropertyValue::Bool(false)),
            ("max-buffers", PropertyValue::UInt(2)),
            ("drop", PropertyValue::Bool(true)),
        ],
    ));
    flow.links.push(link("web:video_out", "tap:sink"));
    flow
}

/// Alpha on a grid over a 320x180 frame, edges and centre included.
fn grid_alpha(sample: &gst::Sample) -> Vec<u8> {
    let mut alpha = Vec::new();
    for x in [1, 80, 160, 240, 318] {
        for y in [1, 45, 90, 135, 178] {
            alpha.push(pixel(sample, x, y)[3]);
        }
    }
    alpha
}

/// Waits for the warning that a page did not load, and asserts that what the
/// source shows from then on is fully transparent.
///
/// The frames are asserted before the warning: Chromium paints only when the
/// page changes, so an error page left on screen is the last frame there is.
fn assert_transparent_after_failed_load(tap: &gst_app::AppSink, log_start: usize) {
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let mut warned: Option<Instant> = None;
    let mut last = None;
    while Instant::now() < deadline {
        if let Some(sample) = tap.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
            last = Some(sample);
        }
        if warned.is_none() && logs_since(log_start).contains("could not load") {
            warned = Some(Instant::now());
        }
        // Time for the frames of the hidden page to come through.
        if warned.is_some_and(|at| at.elapsed() > Duration::from_secs(5)) {
            break;
        }
    }
    let last = last.expect("the source delivered no frame");
    assert!(
        grid_alpha(&last).iter().all(|&a| a == 0),
        "the source is not transparent after a failed load: alpha {:?}, centre BGRA {:?}",
        grid_alpha(&last),
        pixel(&last, 160, 90)
    );
    assert!(warned.is_some(), "no warning that the page could not load");

    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        if let Some(sample) = tap.try_pull_sample(gst::ClockTime::from_mseconds(200)) {
            assert!(
                grid_alpha(&sample).iter().all(|&a| a == 0),
                "a later frame is not transparent: alpha {:?}",
                grid_alpha(&sample)
            );
        }
    }
}

/// An address that cannot be reached leaves an HTML Input transparent instead
/// of showing Chromium's white error page, and the log says why without the
/// secrets in the address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_unreachable_address_is_transparent_and_warned_about() {
    if !cef_ready() {
        return;
    }

    let state = common::state::new();
    // `.invalid` never resolves.
    let flow = html_input_flow(
        "cefsrc_unreachable",
        "https://user:hunter2@no-such-host.invalid/?token=hunter2",
        true,
    );
    let flow_id = flow.id;
    within_deadline("upsert_flow", state.upsert_flow(flow))
        .await
        .expect("upsert_flow");
    let log_start = logs().lock().unwrap().len();
    within_deadline("start_flow", state.start_flow(&flow_id))
        .await
        .expect("start_flow");

    let tap = within_deadline("running_element", running_element(&state, &flow_id, "tap"))
        .await
        .downcast::<gst_app::AppSink>()
        .expect("tap is an appsink");
    tokio::task::block_in_place(|| assert_transparent_after_failed_load(&tap, log_start));

    drop(tap);
    within_deadline("stop_flow", state.stop_flow(&flow_id))
        .await
        .expect("stop_flow");

    let logs = logs_since(log_start);
    let warning = logs
        .lines()
        .find(|line| line.contains("could not load"))
        .expect("a warning");
    for wanted in ["WARN", "\"web\"", "ERR_NAME_NOT_RESOLVED"] {
        assert!(warning.contains(wanted), "no {wanted} in: {warning}");
    }
    assert!(!logs.contains("hunter2"), "secret logged:\n{logs}");
}

/// An address that could not be reached shows its page once it is loaded
/// again, in the same running pipeline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn an_unreachable_page_shows_once_it_is_loaded_again() {
    if !cef_ready() {
        return;
    }

    const PAGE: &str = "<!doctype html><html><body style=\"margin:0\">\
        <div style=\"position:fixed;left:40px;top:40px;width:240px;height:100px;\
        background:#0f0\"></div>\
        <div id=\"tick\" style=\"position:fixed;left:0;top:0;width:4px;height:4px\"></div>\
        <script>let n = 0; const tick = document.getElementById('tick');\
        (function frame() { tick.style.background = (n++ % 2) ? '#f00' : '#00f';\
        requestAnimationFrame(frame); })();</script></body></html>";

    // Nothing listens on it yet.
    let port = common::tcp_listener_port();
    let url = format!("http://127.0.0.1:{port}/");
    let state = common::state::new();
    // A page a test serves itself is on loopback, which a strict source refuses.
    let flow = html_input_flow("cefsrc_reload", &url, false);
    let flow_id = flow.id;
    within_deadline("upsert_flow", state.upsert_flow(flow))
        .await
        .expect("upsert_flow");
    let log_start = logs().lock().unwrap().len();
    within_deadline("start_flow", state.start_flow(&flow_id))
        .await
        .expect("start_flow");

    let tap = within_deadline("running_element", running_element(&state, &flow_id, "tap"))
        .await
        .downcast::<gst_app::AppSink>()
        .expect("tap is an appsink");
    let cefsrc = within_deadline(
        "block_element",
        block_element(&state, &flow_id, "web:cefsrc"),
    )
    .await;
    tokio::task::block_in_place(|| assert_transparent_after_failed_load(&tap, log_start));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .expect("bind the page's port");
    let app = axum::Router::new().route(
        "/",
        axum::routing::get(|| async { axum::response::Html(PAGE) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let (_, rejected) = within_deadline(
        "update_block_properties",
        state.update_block_properties(
            &flow_id,
            "web",
            HashMap::from([("url".to_string(), string(&url))]),
            None,
            None,
        ),
    )
    .await
    .expect("update_block_properties");
    assert!(rejected.is_empty(), "the url was refused: {rejected:?}");

    // A frame from a while after the first one: the background override is
    // removed after the page has committed, and the corner is read after that.
    let mut first_painted: Option<Instant> = None;
    let shown = tokio::task::block_in_place(|| {
        pull_until(&tap, Duration::from_secs(30), |sample| {
            if pixel(sample, 160, 90) != [0, 255, 0, 255] {
                return false;
            }
            let since = first_painted.get_or_insert_with(Instant::now);
            since.elapsed() > Duration::from_secs(2)
        })
    });
    let corner_alpha = shown.as_ref().map(|sample| pixel(sample, 318, 178)[3]);
    let after = within_deadline(
        "block_element",
        block_element(&state, &flow_id, "web:cefsrc"),
    )
    .await;
    let same_element = after == cefsrc;
    drop(after);
    let element_state = cefsrc.current_state();
    let stored = within_deadline(
        "get_block_properties",
        state.get_block_properties(&flow_id, "web"),
    )
    .await
    .expect("get_block_properties");

    let painted = shown.is_some();
    drop(shown);
    drop(tap);
    drop(cefsrc);
    within_deadline("stop_flow", state.stop_flow(&flow_id))
        .await
        .expect("stop_flow");
    server.abort();

    assert!(painted, "the page did not show after it was loaded again");
    assert_eq!(
        corner_alpha,
        Some(0),
        "the page is no longer transparent where it paints nothing"
    );
    assert!(same_element, "the pipeline was rebuilt");
    assert_eq!(element_state, gst::State::Playing);
    assert!(
        matches!(stored.get("url"), Some(PropertyValue::String(s)) if *s == url),
        "the block's url no longer reads back as configured: {:?}",
        stored.get("url")
    );
}

/// A page that receives a message too large for a DevTools session of Strom's
/// to read (over 16 MiB) keeps its guard: an address that cannot be reached,
/// loaded afterwards, is still hidden and warned about.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn a_large_message_does_not_end_the_page_guard() {
    if !cef_ready() {
        return;
    }

    const MESSAGE_BYTES: usize = 17 * 1024 * 1024;
    // Red until the whole message has arrived, then green.
    const PAGE: &str = "<!doctype html><html><body style=\"margin:0;background:#f00\">\
        <div id=\"tick\" style=\"position:fixed;left:0;top:0;width:4px;height:4px\"></div>\
        <script>const socket = new WebSocket('SOCKET_URL');\
        socket.onmessage = (message) => { if (message.data.length === MESSAGE_BYTES)\
        document.body.style.background = '#0f0'; };\
        let n = 0; const tick = document.getElementById('tick');\
        (function frame() { tick.style.background = (n++ % 2) ? '#f00' : '#00f';\
        requestAnimationFrame(frame); })();</script></body></html>";

    let messages = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the message server");
    let socket_url = format!("ws://{}/", messages.local_addr().expect("local_addr"));
    let message_server = tokio::spawn(async move {
        use tokio_tungstenite::tungstenite::Message;
        let (stream, _) = messages.accept().await.expect("accept");
        let mut socket = tokio_tungstenite::accept_async(stream)
            .await
            .expect("WebSocket handshake");
        let message = "x".repeat(MESSAGE_BYTES);
        socket
            .send(Message::Text(message.into()))
            .await
            .expect("send the message");
        // Held open for as long as the page is.
        while let Some(Ok(_)) = socket.next().await {}
    });

    let page = PAGE
        .replace("SOCKET_URL", &socket_url)
        .replace("MESSAGE_BYTES", &MESSAGE_BYTES.to_string());
    let pages = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind the page server");
    let url = format!("http://{}/", pages.local_addr().expect("local_addr"));
    let serve_page = axum::routing::get(axum::response::Html(page));
    let app = axum::Router::new().route("/", serve_page);
    let page_server = tokio::spawn(async move { axum::serve(pages, app).await });

    let state = common::state::new();
    let flow = html_input_flow("cefsrc_large_message", &url, false);
    let flow_id = flow.id;
    within_deadline("upsert_flow", state.upsert_flow(flow))
        .await
        .expect("upsert_flow");
    let log_start = logs().lock().unwrap().len();
    within_deadline("start_flow", state.start_flow(&flow_id))
        .await
        .expect("start_flow");

    let tap = within_deadline("running_element", running_element(&state, &flow_id, "tap"))
        .await
        .downcast::<gst_app::AppSink>()
        .expect("tap is an appsink");
    let received = tokio::task::block_in_place(|| {
        pull_until(&tap, FIRST_FRAME_TIMEOUT, |sample| {
            pixel(sample, 160, 90) == [0, 255, 0, 255]
        })
    });
    assert!(received.is_some(), "the page did not get the large message");
    drop(received);

    let failed_from = logs().lock().unwrap().len();
    let unreachable = string("https://no-such-host.invalid/");
    let (_, rejected) = within_deadline(
        "update_block_properties",
        state.update_block_properties(
            &flow_id,
            "web",
            HashMap::from([("url".to_string(), unreachable)]),
            None,
            None,
        ),
    )
    .await
    .expect("update_block_properties");
    assert!(rejected.is_empty(), "the url was refused: {rejected:?}");
    tokio::task::block_in_place(|| assert_transparent_after_failed_load(&tap, failed_from));

    drop(tap);
    within_deadline("stop_flow", state.stop_flow(&flow_id))
        .await
        .expect("stop_flow");
    message_server.abort();
    page_server.abort();

    // The message did reach a DevTools session, and was too large for it.
    let logs = logs_since(log_start);
    assert!(
        logs.contains("a DevTools message was too large"),
        "no DevTools session was sent the large message:\n{logs}"
    );
    assert!(!logs.contains("lost its page guard"), "{logs}");
}
