//! What failed reconnect attempts cost WHEP Input (#1356).
//!
//! A WHEP Input whose server is down would rebuild its `whepsrc` on every attempt,
//! and keeps doing so until the flow stops: about 3,000 attempts a day at the
//! longest backoff (30 s). Upstream keeps the old `whepsrc` of an attempt alive
//! after NULL and removal (`docs/UPSTREAM_NOTES.md`), so this test measures what
//! that costs: per attempt, the change in resident memory, threads and open
//! file descriptors of the process, printed so CI logs show the numbers.
//!
//! A retry first probes that the server answers and builds nothing while it does
//! not, so a down server costs no thread or descriptor. The test counts attempts
//! with `attempts_for_test`, fails when threads or descriptors grow, and fails
//! when any attempt built a session.
//!
//! The test fails when threads or file descriptors grow monotonically across the
//! measured attempts. Memory is reported, not judged: no limit has been set for
//! it.
//!
//! It lives in its own test binary because all three counts belong to the whole
//! process: in the shared `it` binary, other tests start threads and open
//! sockets while this one counts. It also shortens the reconnect schedule of
//! every WHEP Input in its process.

#![cfg(target_os = "linux")]

pub mod common;

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use strom::blocks::builtin::get_builder;
use strom::blocks::builtin::whep::input::{attempts_for_test, set_timing_for_test};
use strom_types::PropertyValue;

const REQUIRED: &[&str] = &[
    "nicesrc",
    "nicesink",
    "decodebin",
    "liveadder",
    "tee",
    "fakesink",
];

/// Attempts measured. A day of 30 s retries is about 3,000.
const MEASURED: usize = 20;

/// Attempts before the first measured one: thread pools and caches fill once.
const WARM_UP: u64 = 2;

/// A session that has not connected after this long counts as lost.
const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(300);

/// Wait before each attempt.
const BACKOFF: Duration = Duration::from_millis(50);

/// Counts of this process at one moment.
#[derive(Clone, Copy, Debug)]
struct Sample {
    rss_kb: i64,
    threads: i64,
    fds: i64,
}

fn status_field(status: &str, name: &str) -> i64 {
    status
        .lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| panic!("{} missing from /proc/self/status", name))
}

fn sample() -> Sample {
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    // Includes the one the directory read holds itself, the same in every count.
    let fds = std::fs::read_dir("/proc/self/fd")
        .expect("/proc/self/fd")
        .count() as i64;
    Sample {
        rss_kb: status_field(&status, "VmRSS:"),
        threads: status_field(&status, "Threads:"),
        fds,
    }
}

/// A port nothing listens on: bound once to get a free one, then released.
fn closed_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .expect("bind")
        .local_addr()
        .expect("local_addr")
        .port()
}

/// The WHEP Input pipeline, built through the real builder and started as the
/// pipeline manager does, both outputs ending in a `fakesink`. The sinks do not
/// wait for data (`async=false`): with no media the pipeline must still reach
/// PLAYING, which is when the reconnect supervisor starts timing sessions.
fn start_client(url: &str) -> gst::Pipeline {
    start_client_with(url, false)
}

/// As [`start_client`]; `async_sinks` leaves the sinks at their default, which
/// wait for data before the pipeline counts as prerolled.
fn start_client_with(url: &str, async_sinks: bool) -> gst::Pipeline {
    common::init_static_plugins();
    let props: HashMap<String, PropertyValue> = [
        (
            "whep_endpoint".to_string(),
            PropertyValue::String(url.to_string()),
        ),
        (
            "implementation".to_string(),
            PropertyValue::String("whepsrc".to_string()),
        ),
        ("num_video_tracks".to_string(), PropertyValue::UInt(1)),
    ]
    .into();
    let builder = get_builder("builtin.whep_input").expect("whep_input builder");
    let pads = builder
        .get_external_pads(&props)
        .expect("WHEP Input has dynamic pads");

    let ctx = common::block::context();
    let built = builder
        .build("cli", &props, &ctx)
        .expect("WHEP Input builds");
    let pipeline = gst::Pipeline::new();
    let by_id = common::block::install(&pipeline, &built);

    for pad in &pads.outputs {
        if pad.name != "video_out" && pad.name != "audio_out" {
            continue;
        }
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .property("async", async_sinks)
            .build()
            .expect("fakesink");
        pipeline.add(&sink).unwrap();
        by_id[&format!("cli:{}", pad.internal_element_id)]
            .link_pads(Some(&pad.internal_pad_name), &sink, None)
            .expect("link block output");
    }

    common::block::run_setups(&ctx);
    pipeline
        .set_state(gst::State::Playing)
        .expect("WHEP Input pipeline starts");
    pipeline
}

/// Number of the session the block currently has: the whepsrc inside the
/// block's bin is named `<id>_session_<n>`. The first is 0; each rebuild adds one.
fn session_number(pipeline: &gst::Pipeline) -> Option<u64> {
    let wrapper = pipeline
        .by_name("cli:whepsrc")?
        .downcast::<gst::Bin>()
        .ok()?;
    wrapper.children().iter().find_map(|c| {
        c.name()
            .rsplit_once("_session_")
            .and_then(|(_, n)| n.parse().ok())
    })
}

/// Every step up or level, and more than half an increase per attempt over all.
fn grows_monotonically(series: &[i64]) -> bool {
    let never_down = series.windows(2).all(|w| w[1] >= w[0]);
    let net = series.last().unwrap() - series.first().unwrap();
    never_down && net as usize >= series.len() / 2
}

/// Both tests share process-wide counters and timing, so they run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// A flow that starts while the server is down, with the default (async) sinks,
/// must still time out its first session and retry. The pipeline may not reach
/// PLAYING here, since nothing ever arrives to preroll the sinks; the supervisor
/// has to count the attempt timer from the start of the state change instead.
/// With the supervisor judging only `current_state() == PLAYING` no attempt is
/// ever made if the pipeline stays short of PLAYING; this test then times out.
#[test]
fn flow_started_against_a_down_server_with_async_sinks_still_retries() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    strom::gpu::detect_gpu_capabilities();
    set_timing_for_test(ATTEMPT_TIMEOUT, BACKOFF);

    let url = format!("http://127.0.0.1:{}/whep/endpoint", closed_port());
    let base = attempts_for_test();
    let pipeline = start_client_with(&url, true);

    let deadline = Instant::now() + Duration::from_secs(60);
    while attempts_for_test() - base < 3 {
        assert!(
            Instant::now() < deadline,
            "only {} reconnect attempts in 60 s with async sinks (pipeline state {:?})",
            attempts_for_test() - base,
            pipeline.current_state()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = pipeline.set_state(gst::State::Null);
    // Let the supervisor see the flow gone and end before the next test counts.
    std::thread::sleep(Duration::from_millis(500));
}

#[test]
fn failed_attempts_against_a_down_server_do_not_grow_threads_or_fds() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    common::init_static_plugins();
    if !common::plugins_available(REQUIRED) {
        return;
    }
    strom::gpu::detect_gpu_capabilities();
    set_timing_for_test(ATTEMPT_TIMEOUT, BACKOFF);

    let url = format!("http://127.0.0.1:{}/whep/endpoint", closed_port());
    let pipeline = start_client(&url);

    let first = WARM_UP + 1;
    let last = WARM_UP + MEASURED as u64;
    let mut samples: Vec<(u64, Sample)> = Vec::new();
    // Attempts are counted by the supervisor, not by sessions built: with the
    // probe no session is built while the server is down.
    let base = attempts_for_test();
    let mut seen = 0u64;
    let deadline = Instant::now() + Duration::from_secs(120);
    while seen < last {
        assert!(
            Instant::now() < deadline,
            "only {} reconnect attempts in 120 s (wanted {}); samples so far {:?}",
            seen,
            last,
            samples
        );
        std::thread::sleep(Duration::from_millis(20));
        let n = attempts_for_test() - base;
        if n <= seen {
            continue;
        }
        seen = n;
        // Let the teardown of the previous attempt settle.
        std::thread::sleep(Duration::from_millis(100));
        if n >= first {
            samples.push((n, sample()));
        }
    }
    assert_eq!(
        pipeline.current_state(),
        gst::State::Playing,
        "the pipeline left PLAYING while the server was down"
    );
    // No attempt may have built a session: the probe sees the closed port.
    let built = session_number(&pipeline);
    let _ = pipeline.set_state(gst::State::Null);
    assert_eq!(
        built,
        Some(0),
        "an attempt built a new whepsrc although the server was down"
    );

    let mut report = String::new();
    report.push_str(&format!(
        "EVIDENCE #1356 (deliberate panic): failed attempts against a closed port, {} measured \
         attempts after {} warm-up attempts, process-wide counts read from /proc/self.\n",
        samples.len(),
        WARM_UP
    ));
    report.push_str("attempt  rss_kb (change)  threads (change)  fds (change)\n");
    let mut previous: Option<Sample> = None;
    for (n, s) in &samples {
        let (dr, dt, df) = match previous {
            Some(p) => (s.rss_kb - p.rss_kb, s.threads - p.threads, s.fds - p.fds),
            None => (0, 0, 0),
        };
        report.push_str(&format!(
            "{:>7}  {:>8} ({:>+5})  {:>7} ({:>+3})  {:>4} ({:>+3})\n",
            n, s.rss_kb, dr, s.threads, dt, s.fds, df
        ));
        previous = Some(*s);
    }
    let rss: Vec<i64> = samples.iter().map(|(_, s)| s.rss_kb).collect();
    let threads: Vec<i64> = samples.iter().map(|(_, s)| s.threads).collect();
    let fds: Vec<i64> = samples.iter().map(|(_, s)| s.fds).collect();
    let steps = (samples.len() - 1) as i64;
    let rss_per_attempt = (rss.last().unwrap() - rss.first().unwrap()) / steps;
    report.push_str(&format!(
        "summary: first attempt {} rss {} kB, threads {}, fds {}; last attempt {} rss {} kB, \
         threads {}, fds {}; growth per attempt: rss {:+} kB, threads {:+}, fds {:+}; threads \
         grow monotonically: {}, fds grow monotonically: {}\n",
        samples.first().unwrap().0,
        rss.first().unwrap(),
        threads.first().unwrap(),
        fds.first().unwrap(),
        samples.last().unwrap().0,
        rss.last().unwrap(),
        threads.last().unwrap(),
        fds.last().unwrap(),
        rss_per_attempt,
        (threads.last().unwrap() - threads.first().unwrap()) / steps,
        (fds.last().unwrap() - fds.first().unwrap()) / steps,
        grows_monotonically(&threads),
        grows_monotonically(&fds)
    ));
    panic!("{}", report);
}
