//! A flow that fails to start says which block failed and why (#1362).
//!
//! `start()` used to report only "Failed to reach READY: ..."; the element's
//! own error went to the bus and the WebSocket event, never to the caller.
//! `start_flow` puts the text of the error `start()` returns in
//! `ErrorResponse.details`, so these tests read it from `start()`.
//!
//! The element is a stand-in under its own factory name, whose NULL to READY
//! transition posts a `LibraryError::Init` error and fails. The case where the
//! element is an nvcodec one is in `start_error_gpu_cause_test`, a test target
//! of its own because it registers a stand-in under a real nvcodec name.
//!
//! The reason in the element's debug string is in the error and in the log
//! line `start_flow` writes, with secrets masked in it and in the message
//! (#1682).

use crate::common;
use gstreamer as gst;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use strom::state::AppState;
use strom_types::{Element, Flow, PropertyValue};

#[path = "../common/failing_start_stand_in.rs"]
mod stand_in;

const FACTORY: &str = "stromtestfailingstart";

fn failing_flow(element_id: &str) -> Flow {
    let mut flow = Flow::new("start_error_names_block");
    flow.elements.push(Element {
        id: element_id.to_string(),
        element_type: FACTORY.to_string(),
        properties: HashMap::new(),
        position: [100.0, 200.0].into(),
        pad_properties: HashMap::new(),
    });
    flow
}

/// Initialise GStreamer, the stand-in and the main loop the bus needs.
fn set_up() {
    gst::init().unwrap();
    assert!(
        stand_in::register(FACTORY),
        "the failing-start stand-in is in place"
    );
    static LOOP: std::sync::Once = std::sync::Once::new();
    LOOP.call_once(strom::gst::start_glib_main_loop);
}

/// Start `flow` and return the text of the error.
fn start_error(flow: &Flow) -> String {
    set_up();
    let mut manager = common::manager::build(flow).expect("build the pipeline");
    let error = manager
        .start()
        .expect_err("a flow whose element fails READY does not start");
    let _ = manager.stop();
    error.to_string()
}

// Multi-thread runtime: building a `PipelineManager` expands blocks inside
// `tokio::task::block_in_place`, which panics outside one.
/// An element named as a block's element is: `block_id:element`. The error
/// names the block and carries the element's text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_names_the_block_and_the_error_text() {
    let text = start_error(&failing_flow("enc_pgm:enc"));
    assert!(
        text.contains(&format!("block 'enc_pgm': {}", stand_in::ERROR_TEXT)),
        "the start error does not name the block and the cause: {text}"
    );
    assert!(
        !text.contains("GPU"),
        "an element that is not from nvcodec is not reported as a GPU failure: {text}"
    );
}

/// An element placed in the flow directly is named by its own id.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_names_an_element_outside_a_block() {
    let text = start_error(&failing_flow("enc"));
    assert!(
        text.contains(&format!("element 'enc': {}", stand_in::ERROR_TEXT)),
        "the start error does not name the element and the cause: {text}"
    );
}

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Start a flow whose element posts `message` with the debug string `debug`,
/// through `AppState::start_flow`. Returns the error text, which is the
/// `details` of the API error, and the start failure's log line.
///
/// The log capture is thread-local, so the runtime is driven by `block_on` on
/// this thread. The second dispatcher keeps another test's thread from caching
/// the callsite as disabled; see `header_value_never_reaches_the_log`.
fn start_flow_failure(message: &str, debug: &str) -> (String, String) {
    set_up();
    let capture = LogCapture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::ERROR)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut flow = failing_flow("enc_pgm:enc");
    for (name, value) in [("error-text", message), ("error-debug", debug)] {
        flow.elements[0]
            .properties
            .insert(name.to_string(), PropertyValue::String(value.to_string()));
    }
    let flow_id = flow.id;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let error = runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::with_json_storage(
            dir.path().join("flows.json"),
            dir.path().join("blocks.json"),
            dir.path().join("media"),
            vec![],
            "all".to_string(),
            vec![],
            false,
            false,
        );
        state.upsert_flow(flow).await.expect("upsert the flow");
        state
            .start_flow(&flow_id)
            .await
            .expect_err("a flow whose element fails READY does not start")
            .to_string()
    });

    let logged = String::from_utf8_lossy(&capture.0.lock().unwrap()).into_owned();
    let line = logged
        .lines()
        .find(|line| line.contains(&format!("Failed to start flow {flow_id}: ")))
        .unwrap_or_else(|| panic!("no start failure line in the log: {logged}"))
        .to_string();
    (error, line)
}

/// A cause that is only in the debug string, without the source location and
/// element path GStreamer puts in front of it.
#[test]
fn the_debug_reason_is_in_the_error_and_the_log_line() {
    let (error, line) = start_flow_failure("Could not open resource.", "bind: address in use");
    for text in [&error, &line] {
        assert!(
            text.contains("block 'enc_pgm': Could not open resource.: bind: address in use"),
            "the cause is missing: {text}"
        );
        assert!(
            !text.contains("/GstPipeline") && !text.contains("failing_start_stand_in"),
            "the source location or element path is still there: {text}"
        );
    }
}

#[test]
fn secrets_are_masked_in_the_message_and_the_debug_reason() {
    let (error, line) = start_flow_failure(
        "message srt://192.0.2.1:9000?mode=caller&passphrase=hunter2-message: refused",
        "debug srt://192.0.2.1:9000?mode=caller&passphrase=hunter2-debug: refused",
    );
    for text in [&error, &line] {
        assert!(!text.contains("hunter2"), "a passphrase is shown: {text}");
        for what in ["message", "debug"] {
            let shown = format!("{what} srt://192.0.2.1:9000?mode=caller&passphrase=***: refused");
            assert!(text.contains(&shown), "{what} text is missing: {text}");
        }
    }
}
