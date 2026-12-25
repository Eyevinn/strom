use super::*;
use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use gstreamer as gst;
use serde_json::json;
use strom_types::api::UpdateFlowPropertiesRequest;
use strom_types::block::{BlockInstance, Position};
use strom_types::{Element, Link};

use super::test_logs::{assert_no_secret, capture};
use crate::api::flows::{create_flow, update_flow, update_flow_properties};
use crate::blocks::builtin::get_builder;
use crate::blocks::builtin::mediaplayer::{
    MediaPlayerBuilder, MediaPlayerKey, MEDIA_PLAYER_REGISTRY,
};
use crate::blocks::builtin::mpegtssrt::MpegTsSrtOutputBuilder;
use crate::blocks::builtin::mpegtssrt_input::MpegTsSrtInputBuilder;
use crate::blocks::builtin::whep::WHEPInputBuilder;
use crate::blocks::builtin::whip::WHIPOutputBuilder;
use crate::blocks::{BlockBuildContext, BlockBuilder, BlockRegistry};
use crate::events::EventBroadcaster;
use crate::gst::PipelineManager;
use crate::json_rejection::JsonBody;
use crate::mcp::handler::{JsonRpcRequest, McpHandler};
use crate::state::AppState;

fn string(text: &str) -> PropertyValue {
    PropertyValue::String(text.to_string())
}

fn properties(pairs: &[(&str, &str)]) -> HashMap<String, PropertyValue> {
    pairs
        .iter()
        .map(|(name, text)| (name.to_string(), string(text)))
        .collect()
}

fn element(id: &str, element_type: &str) -> Element {
    Element {
        id: id.to_string(),
        element_type: element_type.to_string(),
        properties: HashMap::new(),
        pad_properties: HashMap::new(),
        position: (0.0, 0.0),
    }
}

/// A flow with a secret of each form in its element, pad and block properties.
fn flow_with_secrets() -> Flow {
    let mut flow = Flow::new("secrets");
    let mut sink = element("sink", "fakesink");
    sink.properties = properties(&[("location", "rtmp://example.com/live/hunter2-element")]);
    sink.pad_properties.insert(
        "sink".to_string(),
        properties(&[("passphrase", "hunter2-pad")]),
    );
    flow.elements.push(sink);
    flow.blocks.push(BlockInstance {
        id: "b0".to_string(),
        block_definition_id: "builtin.rtmp_output".to_string(),
        name: None,
        properties: properties(&[
            (
                "srt_uri",
                "srt://user:hunter2-user@192.0.2.1:9000?passphrase=hunter2-pass&streamid=hunter2-sid",
            ),
            ("location", "rtmp://example.com/live/hunter2-key"),
            (
                "whip_endpoint",
                "https://example.com/hunter2-path/webRTC/publish",
            ),
            ("url", "https://example.com/page?token=hunter2-query"),
            ("auth_token", "hunter2-token"),
        ]),
        position: Position { x: 0.0, y: 0.0 },
        runtime_data: None,
        computed_external_pads: None,
    });
    flow
}

#[test]
fn srt_uris_have_one_set_of_rules() {
    for uri in [
        "srt://192.0.2.1:9000?mode=caller&passphrase=hunter2&streamid=hunter2",
        "srt://user:hunter2@example.com:9000",
        "srt+relay://hunter2@eu-north?passphrase=hunter2&latency=1",
        "SRT://:5000?mode=listener",
    ] {
        assert_eq!(url(uri), redact_srt_uri(uri));
        assert!(!url(uri).contains("hunter2"), "{}", url(uri));
    }
}

#[test]
fn urls_are_masked() {
    for (raw, shown) in [
        (
            "https://user:hunter2@example.com/a.mp4?X-Amz-Signature=hunter2",
            "https://***@example.com/a.mp4?***",
        ),
        (
            "http://example.com/a#access_token=hunter2",
            "http://example.com/a#***",
        ),
        ("rtsp://user:p/w@192.0.2.1/cam", "rtsp://***@192.0.2.1/cam"),
        ("https://user:p?w@example.com/a", "https://***"),
        ("https://example.com/a?user=a@b", "https://***"),
        (
            "turn://user:hunter2@example.com:3478",
            "turn://***@example.com:3478",
        ),
        (
            "https://user:hunter2@example.com/a@2x/b.mp4",
            "https://***@example.com/a@2x/b.mp4",
        ),
        ("user:hunter2@example.com", "***"),
        ("example.com/a?token=hunter2", "***"),
    ] {
        assert_eq!(url(raw), shown, "{raw}");
    }
}

#[test]
fn rtmp_urls_are_masked() {
    for (raw, shown) in [
        (
            "rtmp://user:hunter2@example.com/live/key?token=1",
            "rtmp://***@example.com/live/***?***",
        ),
        (
            "rtmps://example.com/live/a/b",
            "rtmps://example.com/live/***",
        ),
        ("rtmp://example.com/key", "rtmp://example.com/***"),
        ("rtmp://example.com/key/", "rtmp://example.com/***"),
        ("rtmp://example.com/live/ke@y", "rtmp://***"),
        ("example.com/live/key", "***"),
    ] {
        assert_eq!(rtmp_url(raw), shown, "{raw}");
    }
}

#[test]
fn origin_shows_only_where_a_url_goes() {
    for (raw, shown) in [
        (
            "https://example.com:8443/hunter2/webRTC/publish?x=1",
            "https://example.com:8443/***",
        ),
        (
            "https://user:hunter2@example.com",
            "https://***@example.com",
        ),
        ("https://user:p/w@example.com/a", "https://***"),
        ("example.com/hunter2", "***"),
    ] {
        assert_eq!(origin(raw), shown, "{raw}");
    }
}

#[test]
fn what_holds_no_secret_is_unchanged() {
    for plain in [
        "",
        "videotestsrc",
        "/media/clip@2x.mp4",
        "file:///media/what?#@.mp4",
        "http://192.0.2.1:8080/path/index.m3u8",
        "https://[2001:db8::1]:443/a",
        "rtmp://127.0.0.1:1935",
        "srt://192.0.2.1:9000?mode=caller&latency=120",
        "srt+relay://***",
        // An `@` in the path is not userinfo.
        "https://example.com/clip@2x.mp4",
        "http://192.0.2.1/clips/a@2x/b.mp4",
        "rtsp://localhost:8554/a@2x",
        "https://[2001:db8::1]:443/a@2x",
    ] {
        assert_eq!(url(plain), plain);
    }
    assert_eq!(origin("https://example.com/"), "https://example.com/");
    for (name, plain) in [
        ("pbkeylen", "32"),
        ("pattern", "smpte"),
        ("description", "key: value @ 25 fps?"),
        ("playlist", r#"["a.mp4","http://192.0.2.1/b.mp4"]"#),
    ] {
        let plain = string(plain);
        assert!(matches!(value(name, &plain), Cow::Borrowed(_)), "{name}");
    }
    let number = PropertyValue::Int(7);
    assert!(matches!(value("latency", &number), Cow::Borrowed(_)));
}

#[test]
fn property_values_are_masked_by_name_and_by_form() {
    let shown = |name: &str, text: &str| format!("{:?}", value(name, &string(text)));
    for name in ["passphrase", "auth_token", "stream-key", "user-pw", "key"] {
        assert!(!shown(name, "hunter2").contains("hunter2"), "{name}");
    }
    let endpoint = shown("whep-endpoint", "https://example.com/hunter2/whep");
    let playlist = shown(
        "playlist",
        r#"["a.mp4","https://example.com/b.mp4?sig=hunter2"]"#,
    );
    let launch = shown("launch", "uri=srt://h:1?passphrase=hunter2");
    for masked in [endpoint, playlist, launch] {
        assert!(!masked.contains("hunter2"), "{masked}");
    }
}

#[test]
fn flow_dump_has_no_secrets() {
    let mut flow_in = flow_with_secrets();
    flow_in.properties.description = Some("https://example.com/?token=hunter2".to_string());
    let dump = format!("{:?}", flow(&flow_in));
    assert!(!dump.contains("hunter2"), "{dump}");
    assert!(dump.contains("rtmp://example.com/live/***"), "{dump}");
}

/// Pseudo-random strings built from the parts the rules look for.
#[test]
fn no_input_panics() {
    const PARTS: &[&str] = &[
        "srt",
        "srt+relay",
        "rtmp",
        "http",
        "file",
        "://",
        ":",
        "/",
        "?",
        "#",
        "&",
        "=",
        "@",
        "[",
        "]",
        "%",
        "%e",
        "%c3%b6",
        " ",
        "\n",
        "\"",
        "\\",
        "a",
        "1",
        "ö",
        "€",
        "🎥",
        "passphrase",
    ];
    let mut state: u64 = 0x2545_F491_4F6C_DD1D;
    let mut next = |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % bound as u64) as usize
    };
    for _ in 0..20_000 {
        let mut input = String::new();
        for _ in 0..next(16) {
            input.push_str(PARTS[next(PARTS.len())]);
        }
        url(&input);
        rtmp_url(&input);
        origin(&input);
        redact_srt_uri(&input);
        is_secret_name(&input);
        value(&input, &string(&input));
        value("endpoint", &string(&input));
    }
}

/// The flow handlers, the pad properties a start applies and a live update
/// of them. All of it runs on this thread, where the log lines are captured:
/// `PipelineManager::new` needs the multi-threaded runtime for its
/// `block_in_place`, which does not move the test off its thread.
#[tokio::test(flavor = "multi_thread")]
async fn flow_requests_and_pad_properties_are_logged_without_secrets() {
    gst::init().unwrap();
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
    let (logs, _guard) = capture();

    // Stored, never started.
    let stored = flow_with_secrets();
    let _ = create_flow(State(state.clone()), JsonBody(stored.clone()))
        .await
        .expect("create");
    let _ = update_flow(
        State(state.clone()),
        Path(stored.id),
        JsonBody(stored.clone()),
    )
    .await
    .expect("update");
    let mut flow_properties = stored.properties.clone();
    flow_properties.description = Some("https://example.com/?token=hunter2-desc".to_string());
    let _ = update_flow_properties(
        State(state.clone()),
        Path(stored.id),
        JsonBody(UpdateFlowPropertiesRequest {
            properties: flow_properties,
        }),
    )
    .await
    .expect("update properties");

    // Running, with a secret on a pad.
    let mut running = Flow::new("running");
    let mut source = element("src", "audiotestsrc");
    source
        .properties
        .insert("is-live".to_string(), PropertyValue::Bool(true));
    let mut sink = element("sink", "fakesink");
    sink.pad_properties.insert(
        "sink".to_string(),
        properties(&[("passphrase", "hunter2-live")]),
    );
    running.elements = vec![source, sink];
    running.links = vec![Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    }];
    let _ = create_flow(State(state.clone()), JsonBody(running.clone()))
        .await
        .expect("create");
    state.start_flow(&running.id).await.expect("start");
    let updated = update_flow(
        State(state.clone()),
        Path(running.id),
        JsonBody(running.clone()),
    )
    .await;
    state.stop_flow(&running.id).await.expect("stop");
    let _ = updated.expect("live update");

    let logs = logs.text();
    for line in [
        "Create flow request body",
        "Update flow request body",
        "Update flow properties request body",
        "Setting pad property",
        "Set pad property",
        "Applying live update",
        "Updating pad property sink:sink:passphrase to",
    ] {
        assert!(logs.contains(line), "no '{line}' line in:\n{logs}");
    }
    assert_no_secret(&logs);
}

// `PipelineManager::new` needs the multi-threaded runtime. The writes are
// synchronous, so they log on this thread, where the lines are captured.
#[tokio::test(flavor = "multi_thread")]
async fn element_property_writes_are_logged_without_secrets() {
    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut flow = Flow::new("element");
    flow.elements.push(element("file", "filesrc"));
    let manager = PipelineManager::new(
        &flow,
        EventBroadcaster::default(),
        &BlockRegistry::new(dir.path().join("blocks.json")),
        vec![],
        "all".to_string(),
        None,
        dir.path().to_path_buf(),
        Arc::new(std::sync::Mutex::new(HashMap::new())),
        Vec::new(),
    )
    .expect("pipeline");
    let (logs, _guard) = capture();

    manager
        .update_element_property(
            "file",
            "location",
            &string("rtmp://example.com/live/hunter2"),
            None,
        )
        .expect("set location");

    let logs = logs.text();
    for line in [
        "Updating property file.location",
        "Setting property: file.location",
        "Successfully updated element property file.location",
    ] {
        assert!(logs.contains(line), "no '{line}' line in:\n{logs}");
    }
    assert_no_secret(&logs);
}

#[tokio::test]
async fn an_mcp_property_write_is_logged_without_secrets() {
    gst::init().unwrap();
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
    let request: JsonRpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "update_element_property",
            "arguments": {
                "flow_id": "00000000-0000-0000-0000-000000000001",
                "element_id": "sink",
                "property_name": "location",
                "value": "rtmp://example.com/live/hunter2",
            },
        },
    }))
    .unwrap();
    let (logs, _guard) = capture();

    McpHandler::handle_request(&state, request).await;

    let logs = logs.text();
    assert!(logs.contains("MCP: Updating property"), "{logs}");
    assert_no_secret(&logs);
}

#[test]
fn srt_blocks_log_no_secrets() {
    gst::init().unwrap();
    let props = properties(&[(
        "srt_uri",
        "srt://192.0.2.1:9000?mode=caller&passphrase=hunter2-pass&streamid=hunter2-sid",
    )]);
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let (logs, _guard) = capture();

    MpegTsSrtInputBuilder
        .build("srt_in", &props, &ctx)
        .expect("input");
    MpegTsSrtOutputBuilder
        .build("srt_out", &props, &ctx)
        .expect("output");

    let logs = logs.text();
    assert!(logs.contains("SRT source configured"), "{logs}");
    assert!(logs.contains("SRT sink configured"), "{logs}");
    assert_no_secret(&logs);
}

/// As `register_static_plugins`, for the plugins the WHIP and WHEP blocks use;
/// another test of this binary may have registered them already.
fn register_webrtc_plugins() {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        let _ = gstrsrtp::plugin_register_static();
        let _ = gstrswebrtc::plugin_register_static();
        let _ = gstwebrtchttp::plugin_register_static();
    });
}

/// The TURN password, static or minted (#1256), is not in the configuration
/// lines of the two blocks that log their TURN server.
#[tokio::test]
async fn whip_input_and_whep_output_log_the_turn_server_without_its_password() {
    gst::init().unwrap();
    register_webrtc_plugins();
    let ctx = BlockBuildContext::new(
        vec!["turn:user:hunter2-turn@192.0.2.20:3478".to_string()],
        "all".to_string(),
    );
    let (logs, _guard) = capture();

    for block in ["builtin.whip_input", "builtin.whep_output"] {
        get_builder(block)
            .expect("builder")
            .build("turn_log", &HashMap::new(), &ctx)
            .unwrap_or_else(|e| panic!("{block}: {e}"));
    }

    let logs = logs.text();
    for line in ["WHIP Input configured", "WHEP Output configured"] {
        assert!(logs.contains(line), "no '{line}' line in:\n{logs}");
    }
    assert!(logs.contains("turn://***@192.0.2.20:3478"), "{logs}");
    assert_no_secret(&logs);
}

#[tokio::test]
async fn whip_and_whep_blocks_log_only_the_origin_of_an_endpoint() {
    gst::init().unwrap();
    register_webrtc_plugins();
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let endpoint = "https://example.com/hunter2/webRTC/publish";
    let builders: [(&dyn BlockBuilder, &str, &str); 4] = [
        (&WHIPOutputBuilder, "whip_endpoint", "whipsink"),
        (&WHIPOutputBuilder, "whip_endpoint", "whipclientsink"),
        (&WHEPInputBuilder, "whep_endpoint", "whepsrc"),
        (&WHEPInputBuilder, "whep_endpoint", "whepclientsrc"),
    ];

    // Every implementation is built before any is judged, so that a failure
    // names all of those that leak.
    let mut wrong = Vec::new();
    for (builder, name, implementation) in builders {
        let props = properties(&[(name, endpoint), ("implementation", implementation)]);
        let (logs, _guard) = capture();

        builder
            .build(implementation, &props, &ctx)
            .unwrap_or_else(|e| panic!("{implementation}: {e}"));

        let logs = logs.text();
        if !logs.contains("configured: endpoint=https://example.com/***")
            || logs.contains("hunter2")
        {
            wrong.push(format!("{implementation}: {logs}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn media_player_logs_its_uris_without_secrets() {
    gst::init().unwrap();
    // No element handles this scheme: nothing is connected to.
    let playlist = json!([
        "nohandler://user:hunter2-first@192.0.2.1/a.mp4",
        "nohandler://192.0.2.1/b.mp4?token=hunter2-second",
    ])
    .to_string();
    let flow_id = uuid::Uuid::new_v4();
    let props = properties(&[("playlist", &playlist), ("_flow_id", &flow_id.to_string())]);
    let ctx = BlockBuildContext::new(vec![], "all".to_string());
    let (logs, _guard) = capture();

    MediaPlayerBuilder
        .build("player", &props, &ctx)
        .expect("media player");
    let key = MediaPlayerKey {
        flow_id,
        block_id: "player".to_string(),
    };
    let player = MEDIA_PLAYER_REGISTRY.get(&key).expect("registered");
    // Fails for want of a handler, after the line under test.
    let _ = player.goto(1);

    let logs = logs.text();
    assert!(logs.contains("Initial URI"), "{logs}");
    assert!(logs.contains("Loading file"), "{logs}");
    assert_no_secret(&logs);
}
