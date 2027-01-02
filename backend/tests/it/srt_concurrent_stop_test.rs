//! Every flow runs in one process, and SRT elements share libsrt's
//! process-wide start-up and cleanup. Stopping one flow must not break another
//! flow's SRT start (#1756).
//!
//! A green run does not prove that the race is absent: the overlap of a stop
//! and a start is left to the scheduler.

use crate::common;
use crate::common::srt_debug::DebugCapture;

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use strom_types::PropertyValue;

/// How many times flow B starts while flow A starts and stops.
const ITERATIONS: usize = 30;

/// The longest one call on a flow may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Await `call`, failing with its name if it takes longer than [`CALL_TIMEOUT`].
async fn bounded<T>(what: &str, call: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(CALL_TIMEOUT, call)
        .await
        .unwrap_or_else(|_| panic!("{what}: not done within {CALL_TIMEOUT:?}"))
}

/// A flow with one MPEG-TS/SRT Input calling an address nobody answers on, so
/// the caller just keeps retrying.
fn caller_flow(name: &str) -> strom_types::Flow {
    let srt_uri = format!("srt://127.0.0.1:{}?mode=caller", common::listener_port());
    let mut flow = strom_types::Flow::new(name);
    flow.blocks.push(strom_types::BlockInstance {
        id: "srt_in".to_string(),
        block_definition_id: "builtin.mpegtssrt_input".to_string(),
        name: None,
        properties: HashMap::from([("srt_uri".to_string(), PropertyValue::String(srt_uri))]),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[serial_test::serial(srt)]
async fn an_srt_flow_starts_while_another_starts_and_stops() {
    common::init_static_plugins();
    let state = common::state::new();
    let a = caller_flow("srt_stop_a");
    let b = caller_flow("srt_start_b");
    let (a_id, b_id) = (a.id, b.id);
    bounded("upsert_flow a", state.upsert_flow(a))
        .await
        .unwrap();
    bounded("upsert_flow b", state.upsert_flow(b))
        .await
        .unwrap();

    let done = Arc::new(AtomicBool::new(false));
    let cycles = Arc::new(AtomicUsize::new(0));
    let churn = {
        let (state, done, cycles) = (state.app(), done.clone(), cycles.clone());
        tokio::spawn(async move {
            while !done.load(Ordering::SeqCst) {
                bounded("start_flow a", state.start_flow(&a_id))
                    .await
                    .expect("flow A starts");
                bounded("stop_flow a", state.stop_flow(&a_id))
                    .await
                    .expect("flow A stops");
                cycles.fetch_add(1, Ordering::SeqCst);
            }
        })
    };

    for i in 0..ITERATIONS {
        let before = cycles.load(Ordering::SeqCst);
        let capture = DebugCapture::start();
        if let Err(e) = bounded("start_flow b", state.start_flow(&b_id)).await {
            panic!("start_flow b, iteration {i}: {e:?}\n{}", capture.report());
        }
        drop(capture);
        bounded("stop_flow b", state.stop_flow(&b_id))
            .await
            .unwrap();
        let during = cycles.load(Ordering::SeqCst) - before;
        // Not `eprintln!`, which libtest captures on a passing test (#1528).
        let _ = writeln!(
            std::io::stderr(),
            "iteration {i}: flow B started; flow A finished {during} cycle(s) meanwhile"
        );
    }

    done.store(true, Ordering::SeqCst);
    bounded("flow A loop", churn).await.expect("flow A loop");
    assert!(cycles.load(Ordering::SeqCst) > 0, "flow A never cycled");
}
