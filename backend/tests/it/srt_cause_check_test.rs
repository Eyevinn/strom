//! TEMPORARY cause check for #1756, never merged. Does a relay flow start while
//! another thread builds and drops SRT blocks? The churn creates and destroys
//! SRT elements, and with them GStreamer's SRT start-up and cleanup.

use crate::common;
use crate::common::srt_debug::DebugCapture;

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use strom::blocks::builtin::get_builder;
use strom::blocks::BlockBuildContext;
use strom::relay::Relays;
use strom_types::relay::{RelayProtocol, RelayTarget};
use strom_types::PropertyValue;

/// How many relay flow starts are tried.
const ITERATIONS: usize = 30;

/// The longest one call on the flow may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Await `call`, failing with its name if it takes longer than [`CALL_TIMEOUT`].
async fn bounded<T>(what: &str, call: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(CALL_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| panic!("{what}: not done within {CALL_TIMEOUT:?}"))
}

fn srt_properties(srt_uri: &str) -> HashMap<String, PropertyValue> {
    HashMap::from([(
        "srt_uri".to_string(),
        PropertyValue::String(srt_uri.to_string()),
    )])
}

/// A flow with one MPEG-TS/SRT Input block on the relay, its outputs unlinked.
fn relay_input_flow() -> strom_types::Flow {
    let mut flow = strom_types::Flow::new("srt_cause_check_flow");
    flow.blocks.push(strom_types::BlockInstance {
        id: "relay_in".to_string(),
        block_definition_id: "builtin.mpegtssrt_input".to_string(),
        name: None,
        properties: srt_properties("srt+relay://cam1"),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

/// Build and drop an MPEG-TS/SRT Input block until `done`.
fn churn_srt_blocks(done: &AtomicBool, builds: &AtomicUsize) {
    let properties = srt_properties("srt://127.0.0.1:9?mode=caller");
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let builder = get_builder("builtin.mpegtssrt_input").expect("mpegtssrt_input builder");
    while !done.load(Ordering::SeqCst) {
        let built = builder.build("churn", &properties, &ctx);
        assert!(built.is_ok(), "the churn block does not build");
        drop(built);
        builds.fetch_add(1, Ordering::SeqCst);
    }
}

// No `serial(srt)` on purpose: the overlap of SRT elements is what is tested.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_flow_starts_while_srt_blocks_are_built_and_dropped() {
    common::init_static_plugins();
    let state = common::state::new();
    state.configure_relays(Relays::from_targets(
        RelayProtocol::Srt,
        vec![RelayTarget {
            name: "default".to_string(),
            public: format!("127.0.0.1:{}", common::listener_port()),
            internal: None,
        }],
    ));
    let flow = relay_input_flow();
    let flow_id = flow.id;
    bounded("upsert_flow", state.upsert_flow(flow))
        .await
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let builds = Arc::new(AtomicUsize::new(0));
    let churn = {
        let (done, builds) = (done.clone(), builds.clone());
        std::thread::spawn(move || churn_srt_blocks(&done, &builds))
    };

    let mut failed = Vec::new();
    for i in 0..ITERATIONS {
        let before = builds.load(Ordering::SeqCst);
        let capture = DebugCapture::start();
        let result = bounded("start_flow", state.start_flow(&flow_id)).await;
        let during = builds.load(Ordering::SeqCst) - before;
        // Not `eprintln!`, which libtest captures on a passing test (#1528).
        let _ = match &result {
            Ok(_) => writeln!(
                std::io::stderr(),
                "iteration {i}: started; {during} block build(s) meanwhile"
            ),
            Err(e) => writeln!(
                std::io::stderr(),
                "iteration {i}: FAILED; {during} block build(s) meanwhile: {e:?}\n{}",
                capture.report()
            ),
        };
        drop(capture);
        if result.is_err() {
            failed.push(i);
        }
        // A failed start may leave nothing to stop.
        let stopped = bounded("stop_flow", state.stop_flow(&flow_id)).await;
        if result.is_ok() {
            stopped.unwrap();
        }
    }

    done.store(true, Ordering::SeqCst);
    churn.join().expect("churn thread");
    assert!(builds.load(Ordering::SeqCst) > 0, "no block was built");
    assert!(
        failed.is_empty(),
        "{} of {ITERATIONS} starts failed, iterations {failed:?}",
        failed.len()
    );
}
