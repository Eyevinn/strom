//! GStreamer texts may quote a URI with its passphrase. The flow's bus handler
//! masks them before they are sent as `PipelineError`, `PipelineWarning` and
//! `PipelineInfo` (#1728). An error's reason, from its debug string, follows
//! its text in `PipelineError` and is masked too (#1766).

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use strom::blocks::BlockRegistry;
use strom::events::EventBroadcaster;
use strom::gst::pipeline::PipelineManager;
use strom_types::{Element, Flow, Link, StromEvent};
use tempfile::NamedTempFile;

fn element(id: &str, element_type: &str) -> Element {
    Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: HashMap::new(),
        position: [0.0, 0.0].into(),
        pad_properties: HashMap::new(),
    }
}

fn quoting(what: &str) -> String {
    format!("{what} srt://192.0.2.1:9000?mode=caller&passphrase=hunter2-{what}: refused")
}

fn shown(what: &str) -> String {
    format!("{what} srt://192.0.2.1:9000?mode=caller&passphrase=***: refused")
}

#[tokio::test(flavor = "multi_thread")]
async fn bus_texts_are_sent_without_the_srt_passphrase() {
    gst::init().unwrap();
    let main_loop = gstreamer::glib::MainLoop::new(None, false);
    let running = main_loop.clone();
    let main_loop_thread = std::thread::spawn(move || running.run());

    let mut flow = Flow::new("redaction");
    flow.elements = vec![element("src", "audiotestsrc"), element("sink", "fakesink")];
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    let events = EventBroadcaster::with_capacity(256);
    let mut event_rx = events.subscribe();
    let registry_file = NamedTempFile::new().unwrap();
    let registry = BlockRegistry::new(registry_file.path());
    let mut manager = PipelineManager::new(
        &flow,
        events,
        &registry,
        vec![],
        "all".to_string(),
        None,
        std::env::temp_dir(),
        Arc::new(std::sync::Mutex::new(HashMap::new())),
        Vec::new(),
    )
    .expect("build pipeline");
    manager.start().expect("start pipeline");

    let bus = manager.pipeline().bus().expect("bus");
    let sink = manager.pipeline().by_name("sink").expect("sink");
    bus.post(
        gst::message::Info::builder(gst::CoreError::Failed, &quoting("info"))
            .src(&sink)
            .build(),
    )
    .expect("post info");
    bus.post(
        gst::message::Warning::builder(gst::ResourceError::OpenRead, &quoting("warning"))
            .src(&sink)
            .build(),
    )
    .expect("post warning");
    bus.post(
        gst::message::Error::builder(gst::ResourceError::OpenRead, &quoting("error"))
            .src(&sink)
            .debug(&quoting("reason"))
            .build(),
    )
    .expect("post error");

    let mut texts: HashMap<&str, String> = HashMap::new();
    let received = tokio::time::timeout(Duration::from_secs(10), async {
        while texts.len() < 3 {
            match event_rx.recv().await.expect("event stream") {
                StromEvent::PipelineInfo { message, .. } => texts.insert("info", message),
                StromEvent::PipelineWarning { warning, .. } => texts.insert("warning", warning),
                StromEvent::PipelineError { error, .. } => texts.insert("error", error),
                _ => None,
            };
        }
    })
    .await;

    manager.stop().expect("stop");
    drop(manager);
    main_loop.quit();
    main_loop_thread.join().unwrap();

    received.unwrap_or_else(|_| panic!("waiting for the bus events, got {texts:?}"));
    for what in ["info", "warning"] {
        assert_eq!(texts[what], shown(what));
    }
    assert_eq!(
        texts["error"],
        format!("{}: {}", shown("error"), shown("reason"))
    );
}
