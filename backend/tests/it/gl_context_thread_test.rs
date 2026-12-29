//! The GL context thread of a flow's block is filed under the flow and the
//! block, and the GL elements' buffer rates are logged (#1978).

use crate::common;

use gstreamer as gst;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use strom::process_threads::{ProcessThreadSampler, MIN_WINDOW};
use strom::thread_registry::ThreadRegistry;
use strom_types::{Flow, PropertyValue as PV};

const BLOCK: &str = "vm_gl_threads";
const GL_ELEMENTS: &[&str] = &["glvideomixerelement", "glshader", "glupload", "gldownload"];

#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogCapture {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

/// A GPU mixer with two live test sources into fakesinks.
fn mixer_flow() -> Flow {
    let mut flow = Flow::new("gl_context_thread");
    let props = [
        ("compositor_preference", PV::String("gpu".into())),
        ("num_inputs", PV::UInt(2)),
        ("pgm_resolution", PV::String("320x180".into())),
        ("multiview_resolution", PV::String("320x180".into())),
    ];
    flow.blocks.push(strom_types::BlockInstance {
        id: BLOCK.to_string(),
        block_definition_id: "builtin.vision_mixer".to_string(),
        name: None,
        properties: props.map(|(k, v)| (k.to_string(), v)).into(),
        position: strom_types::block::Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    let element = |id: &str, ty: &str, prop: &str| strom_types::Element {
        id: id.to_string(),
        element_type: ty.to_string(),
        properties: [(prop.to_string(), PV::Bool(prop == "is-live"))].into(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    };
    let mut links = Vec::new();
    for i in 0..2 {
        let id = format!("src{i}");
        flow.elements.push(element(&id, "videotestsrc", "is-live"));
        links.push((format!("{id}:src"), format!("{BLOCK}:video_in_{i}")));
    }
    for (sink, pad) in [("pgmsink", "pgm_out"), ("mvsink", "multiview_out")] {
        flow.elements.push(element(sink, "fakesink", "sync"));
        links.push((format!("{BLOCK}:{pad}"), format!("{sink}:sink")));
    }
    for (from, to) in links {
        flow.links.push(strom_types::Link { from, to });
    }
    flow
}

/// Whether thread `id` is a GL context thread. Only Linux can tell.
fn is_gl_thread(id: u64) -> bool {
    !cfg!(target_os = "linux")
        || std::fs::read_to_string(format!("/proc/self/task/{id}/comm"))
            .is_ok_and(|name| name.trim() == "gstglcontext")
}

/// A line that gives an element of the mixer a rate above zero.
fn busy_element_logged(log: &str, flow: &str) -> bool {
    let start = format!("GL activity, flow {flow}, block {BLOCK}: ");
    log.lines()
        .any(|l| l.contains(&start) && !l.ends_with(" 0.0 buffers/s"))
}

fn scenario(progress: &common::bounded::Progress) {
    // As `media_download_test` captures: scoped to this thread, with a second
    // live dispatcher so callsite interest is not cached from another one. The
    // GL watch takes over the dispatcher of the thread that starts the flow.
    let capture = LogCapture::default();
    let writer = capture.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let _guard = tracing::subscriber::set_default(subscriber);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let _entered = runtime.enter();

    strom::gpu::detect_gpu_capabilities();
    let flow = mixer_flow();
    let flow_id = flow.id;
    let registry = ThreadRegistry::new();
    progress.at("build");
    let mut manager = common::manager::build(&flow).expect("build the mixer flow");
    manager.set_thread_registry(registry.clone());
    progress.at("start");
    manager.start().expect("start the mixer flow");

    progress.at("waiting for the GL thread and the log");
    let gl_entry = || {
        registry.get_all().into_iter().find(|t| {
            t.flow_id == flow_id
                && t.block_id.as_deref() == Some(BLOCK)
                && is_gl_thread(t.thread_id())
        })
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let flow_text = flow_id.to_string();
    while gl_entry().is_none() || !busy_element_logged(&capture.text(), &flow_text) {
        assert!(
            Instant::now() < deadline,
            "GL thread filed: {}, busy element logged: {}; {:?}",
            gl_entry().is_some(),
            busy_element_logged(&capture.text(), &flow_text),
            registry.labels()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let entry = gl_entry().expect("filed");

    if cfg!(target_os = "linux") {
        progress.at("sampling");
        let mut sampler = ProcessThreadSampler::new();
        sampler.refresh(&registry);
        std::thread::sleep(MIN_WINDOW);
        let report = sampler.refresh(&registry).expect("second sample");
        let shown = report
            .threads
            .iter()
            .find(|t| t.thread_id == entry.thread_id())
            .expect("the GL thread is in the report");
        assert_eq!(shown.flow_id, Some(flow_id));
        assert_eq!(shown.block_id.as_deref(), Some(BLOCK));
        assert!(shown.element_name.is_some());
    }

    progress.at("stop");
    manager.stop().expect("stop the mixer flow");
    assert!(
        registry.labels().is_empty(),
        "entries outlived the flow: {:?}",
        registry.labels()
    );
}

#[test]
#[serial_test::serial(gl)]
fn a_mixers_gl_thread_is_filed_under_its_flow_and_block() {
    gst::init().unwrap();
    if !common::gl_available(GL_ELEMENTS) {
        return;
    }
    common::bounded::run_bounded(scenario);
}
