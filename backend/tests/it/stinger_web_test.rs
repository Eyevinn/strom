//! Page stingers against a real `cefsrc`: an HTML Input in stinger mode on
//! the vision mixer's stinger input, with live sources on the mixer's inputs.
//!
//! `cefsrc` is not in the distro GStreamer packages, so these skip wherever
//! it is missing. `STROM_REQUIRE_CEF=1` turns the skip into a failure. On
//! macOS CEF needs a Cocoa run loop on the main thread, which the test
//! harness does not have, so these run on Linux only.
//!
//! Each test takes `STINGER_WEB_TAKES` stingers (default 10), alternating
//! PGM and PVW as every take swaps them, and prints the distribution.
//!
//! CEF initialises once per process and is slow the first time, so every
//! wait polls against a generous deadline, and the tests run serially.

use crate::common;
use crate::http_file;
use crate::stinger::{self as rig, bounded};
use base64::Engine;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serial_test::serial;
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use strom_types::stinger::{
    STINGER_MODE_PROPERTY, WEB_STINGER_CUT_POINT_PROPERTY, WEB_STINGER_DURATION_PROPERTY,
};
use strom_types::{Flow, FlowId, Link, PropertyValue as PV, StromEvent};

const W: usize = 640;
const H: usize = 360;
const FRAME_NS: u64 = 33_333_333;
const CUT_MS: u64 = 500;
const VM: &str = "vm";
/// Black frames a starting mixer may put out before its first input frame:
/// half a second, well before a take would cut.
const MAX_STARTUP_BLACK: usize = 15;

/// Budget for the page's first frame. CEF's first initialisation in a
/// process takes several seconds.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(60);

fn takes() -> usize {
    std::env::var("STINGER_WEB_TAKES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10)
}

fn cefsrc_available() -> bool {
    gst::init().unwrap();
    let required = strom_types::env::var_opt("STROM_REQUIRE_CEF").is_some();
    if !cfg!(target_os = "linux") {
        assert!(
            !required,
            "STROM_REQUIRE_CEF is set, but these tests run on Linux only"
        );
        common::skip_notice("SKIP: cefsrc tests run on Linux only");
        return false;
    }
    if gst::ElementFactory::find("cefsrc").is_some() {
        return true;
    }
    assert!(
        !required,
        "STROM_REQUIRE_CEF is set but the cefsrc element is not installed (check GST_PLUGIN_PATH)"
    );
    common::skip_notice("SKIP: cefsrc not installed (set STROM_REQUIRE_CEF=1 to fail instead)");
    false
}

fn data_url(html: &str) -> String {
    format!(
        "data:text/html;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(html)
    )
}

/// Transparent at rest. For one second after every `hashchange` it covers
/// the frame in yellow from its first animation frame, with a hole in the
/// bottom-right corner that shows the program and a blue marker top left.
fn covering_page() -> String {
    data_url(
        "<!doctype html><html><body style=\"margin:0;background:transparent;overflow:hidden\">\
        <canvas id=\"c\" width=\"640\" height=\"360\"></canvas>\
        <script>\
        const x = document.getElementById('c').getContext('2d');\
        let t0 = 0;\
        function draw() {\
          x.clearRect(0, 0, 640, 360);\
          if (performance.now() - t0 >= 1000) return;\
          x.fillStyle = 'rgb(255,255,0)'; x.fillRect(0, 0, 640, 360);\
          x.clearRect(600, 320, 40, 40);\
          x.fillStyle = 'rgb(0,0,255)'; x.fillRect(0, 0, 80, 45);\
          requestAnimationFrame(draw);\
        }\
        addEventListener('hashchange', () => { t0 = performance.now(); requestAnimationFrame(draw); });\
        </script></body></html>",
    )
}

/// Opens on 300 ms that change no pixel (its panel moves in from off
/// frame), then covers the frame with a hole showing the program. A marker
/// top left carries the page's own elapsed ms: R = ms >> 4,
/// G = (ms & 15) * 16, B = 255. The boxes beside it carry the wall-clock
/// stamps [`page_stamps`] reads, and are painted only along with the marker,
/// so the first 300 ms still change no pixel.
fn late_painting_page() -> String {
    data_url(
        "<!doctype html><html><body style=\"margin:0;background:transparent;overflow:hidden\">\
        <div id=\"panel\" style=\"position:absolute;left:0;top:0;width:640px;height:360px;background:rgb(255,255,0);\
          clip-path:polygon(0 0,100% 0,100% 320px,600px 320px,600px 100%,0 100%);transform:translateX(-200%)\"></div>\
        <div id=\"mk\" style=\"position:absolute;left:0;top:0;width:80px;height:45px;visibility:hidden\"></div>\
        <div id=\"st\" style=\"visibility:hidden\">\
        <div style=\"position:absolute;left:100px;top:0;width:80px;height:45px\"></div>\
        <div style=\"position:absolute;left:200px;top:0;width:80px;height:45px\"></div>\
        <div style=\"position:absolute;left:300px;top:0;width:80px;height:45px\"></div>\
        <div style=\"position:absolute;left:400px;top:0;width:80px;height:45px\"></div>\
        </div>\
        <script>\
        const panel = document.getElementById('panel'), mk = document.getElementById('mk');\
        const st = document.getElementById('st');\
        let t0 = 0, popped = 0, stamps = [0, 0, 0, 0];\
        function rgb(v) { return `rgb(${(v >> 16) & 255},${(v >> 8) & 255},${v & 255})`; }\
        function frame(now) {\
          if (stamps[2] === 0) stamps[2] = Date.now();\
          const e = now - t0;\
          if (e >= 1300) { panel.style.transform = 'translateX(-200%)'; mk.style.visibility = 'hidden'; st.style.visibility = 'hidden'; return; }\
          if (e < 300) {\
            panel.style.transform = `translateX(${-200 + 50 * e / 300}%)`;\
          } else {\
            panel.style.transform = 'translateX(0%)';\
            const ms = Math.floor(e);\
            mk.style.background = `rgb(${(ms >> 4) & 255},${(ms & 15) * 16},255)`;\
            mk.style.visibility = 'visible';\
            stamps.forEach((v, i) => { st.children[i].style.background = rgb(v % 16777216); });\
            st.style.visibility = 'visible';\
          }\
          requestAnimationFrame(frame);\
        }\
        addEventListener('popstate', () => { popped = Date.now(); });\
        addEventListener('hashchange', () => {\
          t0 = performance.now();\
          stamps = [popped, Date.now(), 0, Math.floor(performance.timeOrigin)];\
          popped = 0;\
          requestAnimationFrame(frame);\
        });\
        </script></body></html>",
    )
}

fn block(id: &str, definition: &str, props: &[(&str, PV)]) -> strom_types::BlockInstance {
    strom_types::BlockInstance {
        id: id.to_string(),
        block_definition_id: definition.to_string(),
        name: None,
        properties: props
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    }
}

fn element(id: &str, element_type: &str, props: &[(&str, PV)]) -> strom_types::Element {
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

struct Running {
    state: common::state::TestState,
    flow_id: FlowId,
    tap: gst_app::AppSink,
}

/// Red on input 0 and green on input 1 (live), the page on the stinger
/// input, and every program frame in order on an RGBA appsink.
async fn start(name: &str, backend: &str, url: &str, duration_ms: u64, page_fps: u64) -> Running {
    if std::env::var("STINGER_TEST_LOG").is_ok() {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(std::env::var("STINGER_TEST_LOG").unwrap())
            .with_test_writer()
            .try_init();
    }
    strom::gpu::detect_gpu_capabilities();
    let mut flow = Flow::new(name);
    for (id, colour) in [("red", 0xffff0000u64), ("green", 0xff00ff00u64)] {
        flow.elements.push(element(
            id,
            "videotestsrc",
            &[
                ("pattern", PV::String("solid-color".into())),
                ("foreground-color", PV::UInt(colour)),
                ("is-live", PV::Bool(true)),
            ],
        ));
        flow.elements.push(element(
            &format!("{id}_caps"),
            "capsfilter",
            &[(
                "caps",
                PV::String(format!("video/x-raw,width={W},height={H},framerate=30/1")),
            )],
        ));
        flow.links
            .push(link(&format!("{id}:src"), &format!("{id}_caps:sink")));
    }
    // A page a test serves itself is on loopback, which a strict source refuses.
    let strict = !url.starts_with("http://127.0.0.1");
    flow.blocks.push(block(
        "web",
        strom::blocks::builtin::html_input::BLOCK_ID,
        &[
            (
                strom::blocks::builtin::html_input::STRICT_NETWORK_PROPERTY,
                PV::Bool(strict),
            ),
            ("url", PV::String(url.to_string())),
            ("width", PV::UInt(W as u64)),
            ("height", PV::UInt(H as u64)),
            ("framerate", PV::UInt(page_fps)),
            (STINGER_MODE_PROPERTY, PV::Bool(true)),
            (WEB_STINGER_DURATION_PROPERTY, PV::UInt(duration_ms)),
            (WEB_STINGER_CUT_POINT_PROPERTY, PV::UInt(CUT_MS)),
        ],
    ));
    flow.blocks.push(block(
        VM,
        "builtin.vision_mixer",
        &[
            ("compositor_preference", PV::String(backend.into())),
            ("num_inputs", PV::UInt(2)),
            ("pgm_resolution", PV::String(format!("{W}x{H}"))),
            ("multiview_resolution", PV::String(format!("{W}x{H}"))),
            ("pgm_framerate", PV::String("30/1".into())),
            ("enable_stinger", PV::Bool(true)),
        ],
    ));
    flow.elements
        .push(element("pgm_convert", "videoconvert", &[]));
    flow.elements.push(element(
        "pgm_tap",
        "appsink",
        &[
            ("caps", PV::String("video/x-raw,format=RGBA".into())),
            ("sync", PV::Bool(false)),
            // Every frame, in order: dropping would renumber what is counted.
            ("max-buffers", PV::UInt(400)),
            ("drop", PV::Bool(false)),
        ],
    ));
    flow.links.push(link("red_caps:src", "vm:video_in_0"));
    flow.links.push(link("green_caps:src", "vm:video_in_1"));
    flow.links.push(link("web:video_out", "vm:stinger_in"));
    flow.links.push(link("vm:pgm_out", "pgm_convert:sink"));
    flow.links.push(link("pgm_convert:src", "pgm_tap:sink"));

    let state = common::state::new();
    let flow_id = flow.id;
    bounded("upsert_flow", state.upsert_flow(flow))
        .await
        .expect("upsert_flow");
    bounded("start_flow", state.start_flow(&flow_id))
        .await
        .expect("start_flow");
    let tap = {
        let pipelines = bounded("pipelines_read", state.pipelines_read()).await;
        pipelines
            .get(&flow_id)
            .and_then(|m| m.pipeline().by_name("pgm_tap"))
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .expect("pgm_tap")
    };
    let running = Running {
        state,
        flow_id,
        tap,
    };
    // Let CEF start and the page load before the first take.
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    loop {
        let s = bounded(
            "stinger_state",
            running.state.stinger_state(&running.flow_id, VM),
        )
        .await
        .unwrap();
        if s.ready && s.problem.is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the stinger page never became ready: {:?}",
            s.problem
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    running
}

/// One program frame: its timestamp, the marker pixel and the hole pixel.
struct Frame {
    pts: u64,
    marker: [u8; 4],
    hole: [u8; 4],
}

fn rgba(sample: &gst::Sample, x: usize, y: usize) -> [u8; 4] {
    let info = gstreamer_video::VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
    let buffer = sample.buffer().unwrap();
    let map = buffer.map_readable().unwrap();
    let offset = info.offset()[0] + y * info.stride()[0] as usize + x * 4;
    map[offset..offset + 4].try_into().unwrap()
}

fn program(hole: [u8; 4]) -> Option<usize> {
    match hole {
        [r, g, b, _] if r > 200 && g < 60 && b < 60 => Some(0),
        [r, g, b, _] if r < 60 && g > 200 && b < 60 => Some(1),
        _ => None,
    }
}

/// Take a stinger and return the program frames from the take to the first
/// one whose source changed, then wait for the take to finish.
async fn take(r: &Running) -> (Vec<Frame>, strom_types::stinger::StingerTakeReport) {
    while r
        .tap
        .try_pull_sample(gst::ClockTime::from_mseconds(1))
        .is_some()
    {}
    let mut events = r.state.events().subscribe();
    let response = bounded("take", r.state.stinger_take(&r.flow_id, VM, None, None))
        .await
        .expect("stinger take");
    let tap = r.tap.clone();
    let pulling = tokio::task::spawn_blocking(move || {
        let mut frames = Vec::new();
        let mut was = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let Some(sample) = tap.try_pull_sample(gst::ClockTime::from_mseconds(500)) else {
                continue;
            };
            let frame = Frame {
                pts: sample.buffer().unwrap().pts().unwrap().nseconds(),
                marker: rgba(&sample, 20, 11),
                hole: rgba(&sample, 630, 350),
            };
            let now = program(frame.hole);
            frames.push(frame);
            if let Some(now) = now {
                if was.is_some_and(|w| w != now) {
                    break;
                }
                was = Some(now);
            }
        }
        frames
    });
    let frames = bounded("pulling the take's frames", pulling).await.unwrap();

    let deadline = Instant::now() + Duration::from_secs(10);
    let report = loop {
        match tokio::time::timeout_at(deadline.into(), events.recv()).await {
            Ok(Ok(StromEvent::StingerCompleted { report, .. }))
                if report.take_id == response.take_id =>
            {
                break report
            }
            Ok(Ok(StromEvent::StingerFailed { reason, .. })) => panic!("take failed: {reason}"),
            Ok(_) => continue,
            Err(_) => panic!("the stinger never completed"),
        }
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    (frames, report)
}

fn histogram<T: Ord + Copy + std::fmt::Debug>(values: &[T]) -> String {
    let mut counts = std::collections::BTreeMap::new();
    for v in values {
        *counts.entry(*v).or_insert(0usize) += 1;
    }
    counts
        .iter()
        .map(|(v, n)| format!("{v:?}: {n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The pad a [`PageBuffer`] was seen on.
#[derive(Clone, Copy, PartialEq)]
enum At {
    Cefsrc,
    GraphicPad,
    /// The mixer's output: a program frame, not a page buffer.
    MixerOutput,
}

/// A page buffer as it left `cefsrc` or reached the mixer's graphic pad, or
/// an output frame as it left the mixer.
struct PageBuffer {
    at: At,
    pts: u64,
    /// Running time when the pad saw it.
    seen: u64,
    /// At `cefsrc`: new memory, not a repeat of the buffer before.
    fresh: bool,
    /// At `cefsrc`: the blue marker is in it.
    blue: bool,
}

/// Record every page buffer at both ends of the stinger input and every
/// frame the mixer puts out, and print the mixer's latency. A probe per
/// buffer, for the length of the test: the program frames alone do not show
/// whether a page frame that aired late was painted late or reached the mixer
/// after its output frame (#1858).
async fn watch_page_buffers(r: &Running) -> mpsc::Receiver<PageBuffer> {
    let pipelines = bounded("pipelines_read", r.state.pipelines_read()).await;
    let manager = pipelines.get(&r.flow_id).expect("the flow");
    // Found as the stinger code finds them: `cefsrc` by its element id (it
    // is not reachable by name from the pipeline), the graphic pad by what
    // feeds it.
    let cefsrc = manager
        .find_gst_element("web:cefsrc")
        .and_then(|e| e.static_pad("src"))
        .expect("the page's cefsrc");
    let mixer = manager
        .stinger_pads(VM)
        .map(|pads| pads.fill)
        .expect("the mixer's graphic pad");
    let vm_mixer = mixer.parent_element().expect("the mixer");
    if vm_mixer.find_property("latency").is_some() {
        if let Ok(latency) = vm_mixer.property_value("latency").get::<u64>() {
            let _ = writeln!(std::io::stderr(), "  mixer latency: {latency} ns");
        }
    }
    let output = vm_mixer.static_pad("src").expect("the mixer's output pad");
    let (tx, rx) = mpsc::channel();
    for (pad, at) in [
        (cefsrc, At::Cefsrc),
        (mixer, At::GraphicPad),
        (output, At::MixerOutput),
    ] {
        let tx = tx.clone();
        let last_memory = AtomicUsize::new(0);
        let probe = pad.add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
            let seen = pad.parent_element().and_then(|e| e.current_running_time());
            if let (Some(buffer), Some(seen)) = (info.buffer(), seen) {
                let (mut fresh, mut blue) = (false, false);
                // Only `cefsrc`'s buffers are read: the mixer's may be on the GPU.
                if at == At::Cefsrc && buffer.n_memory() > 0 {
                    let memory = buffer.peek_memory(0).as_ptr() as usize;
                    fresh = last_memory.swap(memory, Ordering::Relaxed) != memory;
                    blue = has_blue_marker(buffer);
                }
                if let Some(pts) = buffer.pts() {
                    let _ = tx.send(PageBuffer {
                        at,
                        pts: pts.nseconds(),
                        seen: seen.nseconds(),
                        fresh,
                        blue,
                    });
                }
            }
            gst::PadProbeReturn::Ok
        });
        assert!(probe.is_some(), "could not watch the page's buffers");
    }
    rx
}

/// Print the page buffers around the output frame a take was planned from,
/// which is the cut point before the cut, and when that frame left the mixer.
/// Times are ms from that frame.
fn print_page_buffers(seen: &[PageBuffer], cut_ns: u64) {
    let planned = cut_ns as i64 - CUT_MS as i64 * 1_000_000;
    let ms = |t: u64| (t as i64 - planned) as f64 / 1e6;
    let on = |at: At| seen.iter().filter(move |b| b.at == at);
    let frame_ms = FRAME_NS as f64 / 1e6;
    let near = on(At::Cefsrc)
        .filter(|b| (-frame_ms..2.0 * frame_ms).contains(&ms(b.pts)))
        .map(|b| {
            let mixer = on(At::GraphicPad)
                .find(|m| m.pts == b.pts)
                .map(|m| format!("{:.1}", ms(m.seen)));
            format!(
                "pts {:.1} out {:.1} mixer {}{}{}",
                ms(b.pts),
                ms(b.seen),
                mixer.as_deref().unwrap_or("never"),
                if b.fresh { " fresh" } else { "" },
                if b.blue { " blue" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let _ = writeln!(
        std::io::stderr(),
        "  page buffers, ms from the planned frame at {planned} ns: {near}"
    );
    let left = on(At::MixerOutput)
        .find(|b| ms(b.pts).abs() < frame_ms / 2.0)
        .map(|b| format!("at running time {} ns ({:.1} ms)", b.seen, ms(b.seen)));
    let _ = writeln!(
        std::io::stderr(),
        "  planned output frame left the mixer {}",
        left.as_deref().unwrap_or("never")
    );
}

/// Hold each take's first blue page frame back from the mixer's graphic pad
/// until the mixer has put out the output frame its timestamp falls in, so that
/// it goes on air later than its timestamp says (#1858). Without this that
/// depends on where in an output frame gstcefsrc's clock happens to start.
/// The resting page's frames before it are not held: the mixer has one to
/// compose that output frame with.
async fn hold_first_page_frames(r: &Running) {
    let pipelines = bounded("pipelines_read", r.state.pipelines_read()).await;
    let manager = pipelines.get(&r.flow_id).expect("the flow");
    let cefsrc = manager
        .find_gst_element("web:cefsrc")
        .and_then(|e| e.static_pad("src"))
        .expect("the page's cefsrc");
    let fill = manager
        .stinger_pads(VM)
        .map(|pads| pads.fill)
        .expect("the mixer's graphic pad");
    let output = fill
        .parent_element()
        .and_then(|e| e.static_pad("src"))
        .expect("the mixer's output pad");

    // The timestamp of the first blue frame after one that is not blue.
    let first_blue = Arc::new(AtomicU64::new(u64::MAX));
    let found = Arc::clone(&first_blue);
    let was_blue = AtomicBool::new(false);
    let probe = cefsrc.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buffer) = info.buffer() {
            let blue = has_blue_marker(buffer);
            if let (true, false, Some(pts)) =
                (blue, was_blue.swap(blue, Ordering::Relaxed), buffer.pts())
            {
                found.store(pts.nseconds(), Ordering::Relaxed);
            }
        }
        gst::PadProbeReturn::Ok
    });
    assert!(probe.is_some(), "could not watch the page's buffers");

    let newest_output = Arc::new(AtomicU64::new(0));
    let newest = Arc::clone(&newest_output);
    let probe = output.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
            newest.fetch_max(pts.nseconds(), Ordering::Relaxed);
        }
        gst::PadProbeReturn::Ok
    });
    assert!(probe.is_some(), "could not watch the mixer's output");

    // Sleeps on the streaming thread of the queue ahead of the pad, until the
    // output frame has left. Bounded, so a mixer that waits for this frame
    // ends in a failed assertion, not a hang.
    let probe = fill.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(pts) = info.buffer().and_then(|b| b.pts()) {
            if pts.nseconds() == first_blue.load(Ordering::Relaxed) {
                let until = Instant::now() + Duration::from_secs(1);
                while newest_output.load(Ordering::Relaxed) + FRAME_NS <= pts.nseconds()
                    && Instant::now() < until
                {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        gst::PadProbeReturn::Ok
    });
    assert!(probe.is_some(), "could not hold the page's buffers");
}

/// Whether a take's first blue page frame reached the mixer's graphic pad
/// after the output frame its timestamp falls in had left the mixer. `None`
/// when one of the three was not seen.
fn reached_the_mixer_late(seen: &[PageBuffer]) -> Option<bool> {
    // As the hold finds it: blue after not blue, so that the end of the take
    // before is not taken for it.
    let mut page = seen.iter().filter(|b| b.at == At::Cefsrc);
    page.find(|b| !b.blue)?;
    let first = page.find(|b| b.blue)?;
    let arrived = seen
        .iter()
        .find(|b| b.at == At::GraphicPad && b.pts == first.pts)?;
    let left = seen
        .iter()
        .filter(|b| b.at == At::MixerOutput)
        .find(|b| b.pts <= first.pts && first.pts < b.pts + FRAME_NS)?;
    Some(left.seen < arrived.seen)
}

/// Whether a `cefsrc` buffer (BGRA) has the page's blue marker.
fn has_blue_marker(buffer: &gst::BufferRef) -> bool {
    let marker = (11 * W + 20) * 4;
    buffer.map_readable().is_ok_and(|map| {
        map.get(marker..marker + 3)
            .is_some_and(|p| p[0] > 200 && p[1] < 60 && p[2] < 60)
    })
}

/// The program changes on the frame the cut point names, counted from the
/// page's first frame on air: 500 ms at 30 fps is 15 frames. With `late_page`
/// the page's first frame reaches the mixer late, see
/// [`hold_first_page_frames`].
async fn cuts_on_the_frame_its_cut_point_names(backend: &str, page_fps: u64, late_page: bool) {
    const EXPECTED: i64 = 15;
    let r = start(
        &format!("web_stinger_cut_{backend}_{page_fps}"),
        backend,
        &covering_page(),
        1000,
        page_fps,
    )
    .await;
    let blue = |p: [u8; 4]| p[2] > 200 && p[0] < 60 && p[1] < 60;
    if late_page {
        // Before the watch, so that it sees when a held frame arrives.
        hold_first_page_frames(&r).await;
    }
    let page_buffers = watch_page_buffers(&r).await;
    let mut landed = Vec::new();
    let mut reports = Vec::new();
    let mut late = Vec::new();
    for _ in 0..takes() {
        let (frames, report) = take(&r).await;
        let first = frames.iter().position(|f| blue(f.marker));
        let cut = frames.len().checked_sub(1);
        let n = first.zip(cut).map(|(f, c)| {
            let n = c as i64 - f as i64;
            // Frames are pulled in order, so a gap in timestamps would mean
            // a dropped frame, which would miscount.
            assert_eq!(
                ((frames[c].pts - frames[f].pts + FRAME_NS / 2) / FRAME_NS) as i64,
                n,
                "program frames were dropped"
            );
            eprintln!(
                "  page first on air at {} ns, cut at {} ns",
                frames[f].pts, frames[c].pts
            );
            n
        });
        let seen: Vec<_> = page_buffers.try_iter().collect();
        if let Some(c) = cut {
            print_page_buffers(&seen, frames[c].pts);
        }
        late.push(reached_the_mixer_late(&seen));
        landed.push(n);
        reports.push(report);
    }
    bounded("stop_flow", r.state.stop_flow(&r.flow_id))
        .await
        .expect("stop_flow");
    eprintln!(
        "{backend}: frames from the page's first frame on air to the cut, per take: {landed:?} \
         ({})",
        histogram(&landed)
    );
    for rep in &reports {
        eprintln!(
            "  take {}: on air {:.0} ms after the take, {}/{} frames, {} late, worst margin {:?} ms",
            rep.take_id,
            rep.take_to_air_ms,
            rep.frames_arrived,
            rep.frames_expected,
            rep.frames_late,
            rep.worst_margin_ms.map(|m| m.round())
        );
    }
    if late_page {
        assert!(
            late.iter().all(|l| *l == Some(true)),
            "the test did not make its case: every take's first page frame must reach the \
             mixer after its output frame has left; got {late:?}"
        );
    }
    assert!(
        reports
            .iter()
            .all(|rep| rep.frames_arrived >= rep.frames_expected && rep.frames_late == 0),
        "every page frame of a take must reach the mixer, in time"
    );
    assert!(
        landed.iter().all(|n| n.is_some_and(|n| n == EXPECTED)),
        "every take must cut {EXPECTED} frames after the page's first frame on air; got {landed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn cpu_page_stinger_cuts_on_the_frame_its_cut_point_names() {
    if !cefsrc_available() {
        return;
    }
    cuts_on_the_frame_its_cut_point_names("cpu", 30, false).await;
}

/// A 60 fps page on a 30 fps mixer paints at two phases half an output frame
/// apart, so about half its takes start in the second half of an output
/// frame. A page frame goes on air in the output frame it starts in at the
/// earliest, so a take planned from the nearest output frame would cut a
/// frame late on those.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn cpu_page_stinger_faster_than_the_mixer_cuts_on_the_frame_its_cut_point_names() {
    if !cefsrc_available() {
        return;
    }
    cuts_on_the_frame_its_cut_point_names("cpu", 60, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn gpu_page_stinger_cuts_on_the_frame_its_cut_point_names() {
    if !cefsrc_available() || !common::gl_available(rig::GL_ELEMENTS) {
        return;
    }
    cuts_on_the_frame_its_cut_point_names("gpu", 30, false).await;
}

/// A page frame that reaches the mixer after its output frame has left goes
/// on air in a later one, and the cut has to follow it (#1858).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn gpu_page_stinger_cuts_on_time_when_the_page_reaches_the_mixer_late() {
    if !cefsrc_available() || !common::gl_available(rig::GL_ELEMENTS) {
        return;
    }
    cuts_on_the_frame_its_cut_point_names("gpu", 30, true).await;
}

/// A page URL can carry a key in its path, and the refusal of a page URL is
/// logged and sent in `StingerFailed`. Needs no cefsrc.
#[test]
#[serial_test::serial(gl)]
fn a_refused_page_url_shows_no_secret_from_its_path() {
    gst::init().unwrap();
    let err = strom::stinger::web::check_page_url(
        "https://example.com/path-secret/page.html?token=query-secret#frag-secret",
    )
    .expect_err("a URL with a fragment is refused");
    assert!(
        err.contains("('https://example.com/***?***' has one)"),
        "{err}"
    );
    assert!(!err.contains("secret"), "{err}");
}

/// A bare address is a page URL too, and is masked like one with a scheme.
#[test]
#[serial_test::serial(gl)]
fn a_refused_bare_page_address_shows_no_secret() {
    gst::init().unwrap();
    let err = strom::stinger::web::check_page_url(
        "example.com/path-secret/page.html#access_token=frag-secret",
    )
    .expect_err("a URL with a fragment is refused");
    assert!(
        err.contains("('https://example.com/***#***' has one)"),
        "{err}"
    );
    assert!(!err.contains("secret"), "{err}");
    // No `scheme://` URL to mask by parts: nothing of it is shown.
    let err = strom::stinger::web::check_page_url("data:text/html,path-secret#frag-secret")
        .expect_err("a URL with a fragment is refused");
    assert!(err.contains("('***' has one)"), "{err}");
    assert!(!err.contains("secret"), "{err}");
}

/// A page URL can carry a token, and a take's `file` goes into the response,
/// the report and two events that the event log prints.
#[test]
#[serial_test::serial(gl)]
#[serial]
fn a_page_take_never_shows_its_urls_secrets() {
    rig::run_scenario(a_page_take_never_shows_its_urls_secrets_body);
}

async fn a_page_take_never_shows_its_urls_secrets_body() {
    if !cefsrc_available() {
        return;
    }
    let html = covering_page();
    let html = base64::engine::general_purpose::STANDARD
        .decode(html.trim_start_matches("data:text/html;base64,"))
        .expect("the page is base64");
    let url = http_file::serve_without_ranges(html, "stinger.html", "text/html");
    let url = format!("{url}?token=page-secret");
    let r = start("web_stinger_redacted", "cpu", &url, 1000, 30).await;
    let mut events = r.state.events().subscribe();
    let response = bounded("take", r.state.stinger_take(&r.flow_id, VM, None, None))
        .await
        .expect("stinger take");
    assert!(!response.file.contains("page-secret"), "{}", response.file);

    let mut started = false;
    let report = bounded("the take's events", async {
        loop {
            let event = events.recv().await.expect("events");
            let description = event.description();
            assert!(!description.contains("page-secret"), "{description}");
            match event {
                StromEvent::StingerStarted { file, .. } => {
                    assert!(file.ends_with("?***"), "{file}");
                    started = true;
                }
                StromEvent::StingerCompleted { report, .. } => break report,
                StromEvent::StingerFailed { reason, .. } => panic!("take failed: {reason}"),
                _ => {}
            }
        }
    })
    .await;
    assert!(started, "no StingerStarted event");
    assert!(!report.file.contains("page-secret"), "{}", report.file);
    bounded("stop_flow", r.state.stop_flow(&r.flow_id))
        .await
        .expect("stop_flow");
}

/// A take whose request is dropped while it waits for the page (the client
/// went away) still finishes and frees the mixer: the next take runs, and so
/// does an ordinary cut.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn a_dropped_take_request_still_frees_the_mixer() {
    if !cefsrc_available() {
        return;
    }
    let r = start("web_stinger_dropped", "cpu", &covering_page(), 1000, 30).await;
    let mut events = r.state.events().subscribe();
    let dropped = tokio::time::timeout(
        Duration::from_millis(20),
        r.state.stinger_take(&r.flow_id, VM, None, None),
    )
    .await;
    assert!(
        dropped.is_err(),
        "the take must still be waiting for the page at 20 ms"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::time::timeout_at(deadline.into(), events.recv()).await {
            Ok(Ok(StromEvent::StingerCompleted { .. })) => break,
            Ok(Ok(StromEvent::StingerFailed { reason, .. })) => panic!("take failed: {reason}"),
            Ok(_) => continue,
            Err(_) => panic!("the dropped take never finished"),
        }
    }
    let (frames, _) = take(&r).await;
    assert!(!frames.is_empty(), "the next take must run");
    let s = bounded("stinger_state", r.state.stinger_state(&r.flow_id, VM))
        .await
        .unwrap();
    assert!(!s.running);
    bounded("stop_flow", r.state.stop_flow(&r.flow_id))
        .await
        .expect("stop_flow");
}

/// A take that waits for the page while its flow restarts leaves the new run
/// alone: it fails, the new run's program stays on input 0, and the next
/// take on the new run plays.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn a_take_outlived_by_a_restart_leaves_the_new_run_alone() {
    if !cefsrc_available() {
        return;
    }
    // Take A has found the page's start and is about to program the mixer.
    restart_under_a_held_take(
        "web_stinger_restart",
        strom::state::hold_takes_for_tests,
        strom::state::takes_held_for_tests,
    )
    .await;
}

/// The same before the page is triggered, where the take finds its element
/// gone and gives up: that must not cut the new run either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(gl)]
#[serial]
async fn a_take_restarted_before_its_trigger_leaves_the_new_run_alone() {
    if !cefsrc_available() {
        return;
    }
    restart_under_a_held_take(
        "web_stinger_restart_early",
        strom::state::hold_page_triggers_for_tests,
        strom::state::page_triggers_held_for_tests,
    )
    .await;
}

/// Restart the flow under a take held by `hold`, and check the new run.
async fn restart_under_a_held_take(
    name: &str,
    hold: fn(FlowId, bool) -> u32,
    held: fn(FlowId) -> u32,
) {
    let mut r = start(name, "cpu", &covering_page(), 1000, 30).await;
    let mut events = r.state.events().subscribe();

    hold(r.flow_id, true);
    let take_a = {
        let (state, flow) = (r.state.clone(), r.flow_id);
        tokio::spawn(async move { state.stinger_take(&flow, VM, None, None).await })
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while held(r.flow_id) == 0 {
        assert!(Instant::now() < deadline, "take A never got there");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    bounded("stop_flow", r.state.stop_flow(&r.flow_id))
        .await
        .unwrap();
    bounded("start_flow", r.state.start_flow(&r.flow_id))
        .await
        .unwrap();
    hold(r.flow_id, false);

    let err = bounded("take A", take_a)
        .await
        .unwrap()
        .expect_err("take A lost its flow");
    assert!(err.to_string().contains("restarted"), "{err}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let program_changed = loop {
        match tokio::time::timeout_at(deadline.into(), events.recv()).await {
            Ok(Ok(StromEvent::StingerFailed {
                program_changed, ..
            })) => break program_changed,
            Ok(_) => continue,
            Err(_) => panic!("no StingerFailed for take A"),
        }
    };
    assert!(!program_changed, "take A changed the new run's program");

    // Take A would have cut at about 1.6 s into the new run: watch past that.
    r.tap = {
        let pipelines = bounded("pipelines_read", r.state.pipelines_read()).await;
        pipelines
            .get(&r.flow_id)
            .and_then(|m| m.pipeline().by_name("pgm_tap"))
            .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
            .expect("pgm_tap")
    };
    let tap = r.tap.clone();
    let watching = tokio::task::spawn_blocking(move || {
        let mut holes = Vec::new();
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            if let Some(sample) = tap.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                holes.push(rgba(&sample, 630, 350));
            }
        }
        holes
    });
    let holes = bounded("watching the new run", watching).await.unwrap();
    // A starting mixer can put out black before input 0's first frame.
    let black = holes.iter().take_while(|p| **p == [0, 0, 0, 255]).count();
    assert!(black <= MAX_STARTUP_BLACK, "{black} black frames at start");
    let programs: Vec<_> = holes[black..].iter().map(|p| program(*p)).collect();
    assert!(!programs.is_empty(), "the new run sent no program frames");
    assert!(
        programs.iter().all(|p| *p == Some(0)),
        "the new run's program changed with no take ({black} black frames skipped): {:?}",
        histogram(&programs)
    );

    // Take B on the new run plays.
    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    while !bounded("stinger_state", r.state.stinger_state(&r.flow_id, VM))
        .await
        .unwrap()
        .ready
    {
        assert!(Instant::now() < deadline, "the page never came back");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (frames, _) = take(&r).await;
    assert_eq!(
        frames.last().and_then(|f| program(f.hole)),
        Some(1),
        "take B must cut to input 1"
    );
    bounded("stop_flow", r.state.stop_flow(&r.flow_id))
        .await
        .expect("stop_flow");
}

async fn running_time_ns(r: &Running) -> u64 {
    let pipelines = bounded("pipelines_read", r.state.pipelines_read()).await;
    let now = pipelines
        .get(&r.flow_id)
        .and_then(|m| m.pipeline().current_running_time())
        .expect("running time");
    now.nseconds()
}

/// Splits a take's "cut at page ms" into what the take planned and when the
/// page's clock started, to tell them apart when a cut is out (#1856). All
/// times are in ms of running time: the planned start is the take call plus
/// the report's `take_to_air_ms`, and a marker frame's timestamp less the
/// page ms it shows is where the page's clock started. A value that changes
/// within a take is a page frame that was held.
fn late_take_timing(
    called_ns: u64,
    take_to_air_ms: f64,
    frames: &[Frame],
    page_ms: impl Fn([u8; 4]) -> Option<i64>,
) -> String {
    let called = called_ns as f64 / 1e6;
    let start = called + take_to_air_ms;
    let cut = frames.last().map(|f| (f.pts as f64 / 1e6 - start).round());
    let zeros: Vec<i64> = frames
        .iter()
        .filter_map(|f| {
            let ms = page_ms(f.marker)?;
            Some((f.pts as f64 / 1e6 - ms as f64 - start).round() as i64)
        })
        .collect();
    format!(
        "called {} ms into an output frame, planned start {take_to_air_ms:.0} ms after the call, \
         cut {cut:?} ms after that start, page clock zero after that start \
         per marker frame {zeros:?}",
        (called_ns % FRAME_NS) / 1_000_000
    )
}

/// Wall-clock ms since the epoch, the clock a page's `Date.now()` reads.
fn wall_ms() -> u64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as u64
}

/// When the late page was triggered and started, by its own wall clock
/// (#1856): `popstate` (the navigation reached the document), `hashchange`
/// (the page's clock started) and its first animation frame, in ms after the
/// take call at `called_wall_ms`, and how long before the call the document
/// was created (a same-document navigation keeps it). Read from the frames
/// still queued after the cut, so a page that started too late to show its
/// marker before the cut is still read.
fn page_stamps(
    r: &Running,
    called_wall_ms: u64,
    page_ms: impl Fn([u8; 4]) -> Option<i64>,
) -> String {
    const WRAP: i64 = 1 << 24;
    let mut stamps = None;
    while let Some(sample) = r.tap.try_pull_sample(gst::ClockTime::from_mseconds(1)) {
        if stamps.is_none() && page_ms(rgba(&sample, 20, 11)).is_some() {
            stamps = Some([140, 240, 340, 440].map(|x| {
                let [red, g, b, _] = rgba(&sample, x, 22);
                (i64::from(red) << 16) | (i64::from(g) << 8) | i64::from(b)
            }));
        }
    }
    let Some(stamps) = stamps else {
        return "no marker frame after the cut either".to_string();
    };
    // The page sends each stamp modulo 2^24; 0 is one it never took.
    let [popstate, hashchange, first_frame, created] = stamps.map(|v| {
        (v != 0).then(|| (v - called_wall_ms as i64 + WRAP / 2).rem_euclid(WRAP) - WRAP / 2)
    });
    format!(
        "ms after the take call: popstate {popstate:?}, hashchange {hashchange:?}, \
         first animation frame {first_frame:?}; document created {:?} ms before the call",
        created.map(|ms| -ms)
    )
}

/// The wall-clock ms at which the page's `cefsrc` last had its `url` set, 0
/// before it has. A take triggers the page that way, so this splits the time
/// from the take call to the page's `popstate` into Strom's part and
/// Chromium's (#1856).
async fn watch_url_sets(r: &Running) -> Arc<AtomicU64> {
    let pipelines = bounded("pipelines_read", r.state.pipelines_read()).await;
    let cefsrc = pipelines
        .get(&r.flow_id)
        .and_then(|m| m.find_gst_element("web:cefsrc"))
        .expect("the page's cefsrc");
    let set_at = Arc::new(AtomicU64::new(0));
    let stamp = Arc::clone(&set_at);
    cefsrc.connect_notify(Some("url"), move |_, _| {
        stamp.store(wall_ms(), Ordering::Relaxed);
    });
    set_at
}

/// The page ms the marker of [`late_painting_page`] shows, if it shows one.
fn late_page_ms(marker: [u8; 4]) -> Option<i64> {
    let [red, g, b, _] = marker;
    (b == 255 && g % 16 == 0).then(|| ((red as i64) << 4) + (g as i64) / 16)
}

/// Take the late page once, print its timing and its stamps under `label`, and
/// return the page ms the cut landed on.
async fn late_take(r: &Running, url_set: &AtomicU64, label: &str) -> Option<i64> {
    url_set.store(0, Ordering::Relaxed);
    let called_ns = running_time_ns(r).await;
    let called_wall_ms = wall_ms();
    let (frames, report) = take(r).await;
    let timing = late_take_timing(called_ns, report.take_to_air_ms, &frames, late_page_ms);
    let _ = writeln!(std::io::stderr(), "late page {label}: {timing}");
    let stamps = page_stamps(r, called_wall_ms, late_page_ms);
    let set_at = url_set.load(Ordering::Relaxed);
    let set_after = (set_at != 0).then(|| set_at as i64 - called_wall_ms as i64);
    let _ = writeln!(
        std::io::stderr(),
        "late page {label} stamps: {stamps}; url set on cefsrc {set_after:?} ms after the take call"
    );
    frames.last().and_then(|f| late_page_ms(f.marker))
}

/// A page whose animation opens without changing a pixel paints its first
/// frame 300 ms in. Anchored on that frame the cut would land 300 ms late,
/// so the take is timed from the trigger instead. The page stamps its own
/// elapsed time, so the frame the program changes on says where by the
/// page's clock the cut landed.
///
/// One warm-up take runs first and is not asserted. On the first take after
/// the page loads, Chromium can be slow with the page's first navigation or
/// animation frame, which a take timed from the trigger cannot see, so the
/// cut lands early by the page's clock. That is accepted for such a page
/// (#1856).
#[test]
#[serial_test::serial(gl)]
#[serial]
fn a_late_painting_page_is_timed_from_the_take() {
    rig::run_scenario(a_late_painting_page_is_timed_from_the_take_body);
}

async fn a_late_painting_page_is_timed_from_the_take_body() {
    if !cefsrc_available() {
        return;
    }
    const TOLERANCE_MS: i64 = 67;
    let r = start("web_stinger_late", "cpu", &late_painting_page(), 1300, 30).await;
    let url_set = watch_url_sets(&r).await;
    // Printed, not asserted: see the doc comment above.
    late_take(&r, &url_set, "warm-up take").await;
    let mut landed = Vec::new();
    for n in 1..=takes() {
        landed.push(late_take(&r, &url_set, &format!("take {n}")).await);
    }
    bounded("stop_flow", r.state.stop_flow(&r.flow_id))
        .await
        .expect("stop_flow");
    let off: Vec<Option<i64>> = landed
        .iter()
        .map(|l| l.map(|ms| ms - CUT_MS as i64))
        .collect();
    eprintln!(
        "late page: cut landed at page ms {landed:?}; off by {off:?} ms ({})",
        histogram(&off)
    );
    assert!(
        off.iter()
            .all(|o| o.is_some_and(|o| o.abs() <= TOLERANCE_MS)),
        "every take must cut within {TOLERANCE_MS} ms of {CUT_MS} ms by the page's clock; \
         off by {off:?}"
    );
}
