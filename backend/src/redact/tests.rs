use super::*;
use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use gstreamer as gst;
use serde_json::json;
use strom_types::api::{ParseGstLaunchRequest, UpdateFlowPropertiesRequest};
use strom_types::block::{BlockInstance, Position};
use strom_types::{Element, Link};

use super::test_logs::{assert_no_secret, capture};
use crate::api::flows::{create_flow, update_flow, update_flow_properties};
use crate::api::gst_launch::parse_gst_launch;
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
use crate::json_rejection::{JsonBody, ValidatedJson};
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
            "https://***@example.com/***?***",
        ),
        (
            "http://example.com/a#access_token=hunter2",
            "http://example.com/***#***",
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
            "https://***@example.com/***",
        ),
        // An `@` in the path is not userinfo: the host shows.
        ("https://example.com/clip@2x.mp4", "https://example.com/***"),
        ("http://192.0.2.1/clips/a@2x/b.mp4", "http://192.0.2.1/***"),
        ("rtsp://localhost:8554/a@2x", "rtsp://localhost:8554/***"),
        (
            "https://[2001:db8::1]:443/a@2x",
            "https://[2001:db8::1]:443/***",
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
        "https://[2001:db8::1]:443/live",
        "rtmp://127.0.0.1:1935",
        "srt://192.0.2.1:9000?mode=caller&latency=120",
        "srt+relay://***",
    ] {
        assert_eq!(url(plain), plain);
    }
    assert_eq!(origin("https://example.com/"), "https://example.com/");
    for (name, plain) in [
        ("pbkeylen", "32"),
        ("pattern", "smpte"),
        ("description", "size: value @ 25 fps?"),
        (
            "playlist",
            r#"["a.mp4","http://192.0.2.1/live/index.m3u8"]"#,
        ),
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

// Free text. The vectors below are those of #1192, by shrippen.

/// Inputs and the secrets in them that must not survive.
const LEAKS: &[(&str, &[&str])] = &[
    // An `@` in the query.
    ("https://h/a?foo@bar&token=SEKRET", &["SEKRET"]),
    ("https://h/a?mail@x.de=1&token=SEKRET", &["SEKRET"]),
    ("https://h?my@token=SEKRET", &["SEKRET"]),
    (
        "https://user:p@ss@h?x@y&passphrase=SEKRET",
        &["SEKRET", "p@ss"],
    ),
    ("srt://h?passphrase=SEKRET&x=@", &["SEKRET"]),
    ("srt://h:9000?streamid=#!::u=a@b,r=SEKRET", &["SEKRET"]),
    (
        "srt://192.0.2.1:9000?streamid=#!::u=a@b,r=x&passphrase=SEKRET",
        &["SEKRET"],
    ),
    (
        "srt://192.0.2.1:9000?passphrase=top@SEKRET&latency=120",
        &["SEKRET"],
    ),
    ("srt://[::1]?passphrase=p@SEKRET", &["SEKRET"]),
    ("srt://ü?ä@ö&token=SEKRET", &["SEKRET"]),
    // Userinfo with `@`, `/`, `?`, `[`, quotes, backslashes.
    ("rtmp://u:SEKRET@h/app/KEYX?x@y", &["SEKRET", "KEYX"]),
    ("rtmp://h?a@b/KEYX", &["KEYX"]),
    ("http://h/@/x?token=SEKRET", &["SEKRET"]),
    (
        "srt://user:pa?ss=SEKA@h:9000?passphrase=SEKB",
        &["SEKA", "SEKB"],
    ),
    ("srt://user:SEKRET?R@h:9000", &["SEKRET"]),
    ("srt://u:SEKA?ss=x@h:9000", &["SEKA"]),
    ("srt://u:SEKA/b@h:9000", &["SEKA"]),
    ("srt://user:1234?x=SEKRET@h:9000", &["SEKRET"]),
    ("srt://user:?x=SEKRET@h:9000", &["SEKRET"]),
    ("srt://:12?x=SEKRET@h", &["SEKRET"]),
    ("srt://user:12/w?x=SEKRET@h", &["SEKRET"]),
    ("srt://u:[x]?a=SEKRET@h", &["SEKRET"]),
    ("srt://u:[SEKRET]@h", &["SEKRET"]),
    ("srt://us(SEKRET)er:9000", &["SEKRET"]),
    ("srt://u:p@ss?w=SEKRET@h", &["SEKRET"]),
    ("srt://u:SEKRET@[::1]:9000?x@y", &["SEKRET"]),
    ("srt://ü:SEKA@hö?passphrase=SEKB", &["SEKA", "SEKB"]),
    ("https://u%3ASEKRET@h/x", &["SEKRET"]),
    ("http://u:SEKRET@[fe80::1%eth0]:8080/x", &["SEKRET"]),
    ("turn://user:SEKRET@turn.example.com:3478", &["SEKRET"]),
    ("rtmp://user:p/ss@host/live/KEYX", &["p/ss", "KEYX"]),
    ("rtmp://user:1234?x=SEKRET@h/app/KEYX", &["SEKRET", "KEYX"]),
    (
        "rtmps://alice:SEKRET@example.com/live/KEYX",
        &["SEKRET", "KEYX"],
    ),
    ("srt://user:'SEKRET@h:9000?mode=caller", &["SEKRET"]),
    ("srt://u:12'SEKRET@h:9000", &["SEKRET"]),
    ("uri=srt://u:1'SEKRET@h", &["SEKRET"]),
    ("srt://:'SEKRET@h:9000", &["SEKRET"]),
    ("srt://h:9000'SEKRET@x", &["SEKRET"]),
    ("https://user:\"SEKRET@h/x", &["SEKRET"]),
    ("srt://user:\"SEKRET@h", &["SEKRET"]),
    ("srt://\\SEKRET@h", &["SEKRET"]),
    ("srt://u:`SEKRET@h", &["SEKRET"]),
    ("srt://u:<SEKRET@h", &["SEKRET"]),
    ("srt://u:ab/c\"SEKRET@h", &["SEKRET"]),
    ("String(\"srt://u:12\\\"SEKRET@h:9000\")", &["SEKRET"]),
    ("\"srt://u:pa\"SEKRET@h\"", &["SEKRET"]),
    ("\"srt://user\"SEKRET@h\"", &["SEKRET"]),
    ("uri=\"srt://u:'SEKA SEKB'@h\"", &["SEKA", "SEKB"]),
    ("us@er://x", &["us@"]),
    // Without `//`.
    ("rtmp:/user:SEKRET@host/live/KEYX", &["SEKRET", "KEYX"]),
    ("turn:user:SEKRET@turn.example.com", &["SEKRET"]),
    // Query values and keys.
    ("srt://h:9000?mode=caller&passphrase=SEKRET", &["SEKRET"]),
    ("srt://[::1]:9000?passphrase=SEKRET", &["SEKRET"]),
    ("srt://h:9000?a=1?passphrase=SEKRET", &["SEKRET"]),
    ("https://h/a#x?token=SEKRET", &["SEKRET"]),
    ("https://h/x?token=SEKA%40SEKB", &["SEKA", "SEKB"]),
    ("https://h/x?auth_token=SEKRET", &["SEKRET"]),
    ("https://h/x?X-Amz-Signature=SEKRET&x=1", &["SEKRET"]),
    ("srt://u:p@h:9000?x=1'Y&passphrase=SEKRET", &["SEKRET"]),
    ("uri=srt://h?cb=https://u:SEKRET@x/y", &["SEKRET"]),
    ("https://h/?next=srt://h?passphrase=SEKRET", &["SEKRET"]),
    ("uri=srt://h?passphrase=ab'SEKRET x", &["SEKRET"]),
    ("uri=srt://h?passphrase=\"SEKA SEKB\"", &["SEKA", "SEKB"]),
    (
        "{\"uri\":\"srt://h:1?passphrase=SEKRET\",\"latency\":120}",
        &["SEKRET"],
    ),
    (
        "{\"uri\":\"srt://h?passphrase=ab\\\"SEKRET\",\"x\":1}",
        &["SEKRET"],
    ),
    ("<srt://h:1?streamid=SEKRET>", &["SEKRET"]),
    (
        "Could not open srt://192.0.2.1:9000?passphrase=SEKRET: refused",
        &["SEKRET"],
    ),
    (
        "srtsink uri=srt://h:1?streamid=SEKA passphrase=SEKB latency=120",
        &["SEKA", "SEKB"],
    ),
    // RTMP stream keys.
    ("rtmp://h/live/KEYX", &["KEYX"]),
    ("rtmp://h/live/KEYX: Connection refused", &["KEYX"]),
    ("rtmp://u:SEKA@h/app/KEYX?x=SEKB", &["SEKA", "SEKB", "KEYX"]),
    ("rtmp://ü/ä/KEYX?ö@ü", &["KEYX"]),
    ("rtmp?://h/app/KEYX", &["KEYX"]),
    ("rtmp:/h/KEYX?r=http://x", &["KEYX"]),
    ("String(\"rtmp://h/live/KEYX\")", &["KEYX"]),
    // A URL in quotes is the quoted run, blanks and all.
    ("srtsink uri=\"srt://h:9000?passphrase=SEKA SEKB\" sync=false", &["SEKA", "SEKB"]),
    ("uri='srt://h:9000?mode=caller&passphrase=SEKA SEKB'", &["SEKA", "SEKB"]),
    ("uri=\"srt://u:SEKA SEKB@h:9000\"", &["SEKA", "SEKB"]),
    ("\"srt://u:12 SEKRET@h:9000\"", &["SEKRET"]),
    ("location=\"rtmp://h/live/SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("whip-endpoint=\"https://h/whip/ep?token=SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("\"srt://h:9000?passphrase=SEKA&x=1 SEKB\"", &["SEKA", "SEKB"]),
    ("String(\"srt://h:9000?passphrase=SEKA SEKB\")", &["SEKA", "SEKB"]),
    (
        "{\"srt_uri\": String(\"srt://h:9000?mode=caller&passphrase=SEKA SEKB\")}",
        &["SEKA", "SEKB"],
    ),
    ("x \"srt://h:9000?passphrase=SEKA SEKB", &["SEKA", "SEKB"]),
    (
        "gst-launch-1.0 srtsink \"uri=srt://h:9000?mode=caller&passphrase=SEKA SEKB\"",
        &["SEKA", "SEKB"],
    ),
    ("\"uri=srt://h:9000?passphrase=SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("'location=rtmp://h/live/SEKA SEKB' x", &["SEKA", "SEKB"]),
    ("uri=`srt://h?passphrase=SEKA SEKB`", &["SEKA", "SEKB"]),
    ("uri='srt://h?passphrase=SEKA's SEKB'", &["SEKA", "SEKB"]),
    // A quote around the whole argument holds a secret value too.
    (
        "gst-launch-1.0 srtsrc \"passphrase=SEKA SEKB\" uri=srt://h:9000 ! fakesink",
        &["SEKA", "SEKB"],
    ),
    ("srtsrc 'passphrase=SEKA SEKB' latency=120", &["SEKA", "SEKB"]),
    ("srtsink \"streamid=#!::r=live,passphrase=SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("\"name=out uri=srt://h:9000?passphrase=SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("\"name=out passphrase=SEKA SEKB\" x", &["SEKA", "SEKB"]),
    ("srtsrc 'passphrase=SEKA's SEKB' x", &["SEKA", "SEKB"]),
    ("\"srt://u:pa\"-SEKRET@h\"", &["SEKRET"]),
    // A key in the path of an HTTP endpoint (Cloudflare Stream WHIP).
    (
        "whipclientsink0: Unexpected status 401 for https://customer-abc.cloudflarestream.com/SEKRETKEY0123/webRTC/publish",
        &["SEKRETKEY0123"],
    ),
    ("error sending request for url (https://h/SEKRETKEY/webRTC/publish)", &["SEKRETKEY"]),
    ("wss://h/SEKRETKEY", &["SEKRETKEY"]),
    // Pairs: names, several in a word, a secret name before `://`.
    ("auth_token=SEKRET", &["SEKRET"]),
    ("auth-token=SEKRET", &["SEKRET"]),
    ("stream_key=SEKRET", &["SEKRET"]),
    ("streamKey=SEKRET", &["SEKRET"]),
    ("X-Amz-Signature=SEKRET", &["SEKRET"]),
    ("pass%70hrase=SEKRET", &["SEKRET"]),
    ("pass%77ord=SEKRET", &["SEKRET"]),
    ("(passphrase=SEKRET)", &["SEKRET"]),
    ("latency=120&passphrase=SEKRET", &["SEKRET"]),
    ("mode=caller;passphrase=SEKRET", &["SEKRET"]),
    ("opts=latency=1,streamid=SEKRET", &["SEKRET"]),
    ("a=b,passphrase=SEKRET", &["SEKRET"]),
    ("caps=application/x-srt,passphrase=SEKRET", &["SEKRET"]),
    ("passphrase=SEKRET://x", &["SEKRET"]),
    ("token=ab:SEKRET//x://y", &["SEKRET"]),
    ("{\"details\":\"passphrase=SEKRET\"}", &["SEKRET"]),
    // Quotes and backslashes in values.
    ("passphrase=ab\\SEKRET x", &["SEKRET"]),
    ("passphrase=\\SEKRET", &["SEKRET"]),
    ("passphrase=ab'SEKRET x", &["SEKRET"]),
    ("e: \"passphrase=ab\\\"SEKRET\" x\"", &["SEKRET"]),
    ("passphrase='SEKA\\'SEKB' x", &["SEKA", "SEKB"]),
    ("token=\"SEKA\\\"SEKB\" x", &["SEKA", "SEKB"]),
    ("passphrase=\\\\\"SEKA SEKB\\\\\"", &["SEKA", "SEKB"]),
    (
        "srtsink passphrase=\"two SEKA words\" latency=120",
        &["SEKA"],
    ),
    (
        "{\"e\":\"passphrase=\\\"a\\\\\\\"SEKA\\\" SEKB\"}",
        &["SEKA"],
    ),
    ("passphrase=\"SEKRET", &["SEKRET"]),
    ("x passphrase=\"ü SEKRET ö\" y", &["SEKRET"]),
    ("PassPhrase='SEKA SEKB'", &["SEKA", "SEKB"]),
    ("name=\"v\" passphrase=\"SEKRET\" after \"q\"", &["SEKRET"]),
    ("a passphrase='SEKRET' b 'c' d", &["SEKRET"]),
    ("auth-token='SEKA SEKB'", &["SEKA", "SEKB"]),
    ("passphrase=(string)\"SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("passphrase=ab\"SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("é?passphrase=\"SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("passphrase=\"abc\"SEKRET", &["SEKRET"]),
    ("passphrase= SEKRET", &["SEKRET"]),
    // gst-launch allows blanks on both sides of `=`.
    ("srtsink passphrase = SEKRET ! fakesink", &["SEKRET"]),
    ("srtsink passphrase =SEKRET", &["SEKRET"]),
    ("srtsink streamid = SEKRET", &["SEKRET"]),
    ("whipclientsink signaller::auth-token = SEKRET", &["SEKRET"]),
    ("srtsink passphrase = \"SEKA SEKB\" latency=1", &["SEKA", "SEKB"]),
    ("srtsink passphrase =\"SEKA SEKB\" latency=1", &["SEKA", "SEKB"]),
    ("Authorization = Bearer SEKRET", &["SEKRET"]),
    // `name: value` and quoted names.
    ("\"passphrase\"=\"SEKRET\"", &["SEKRET"]),
    ("'passphrase'='SEKRET'", &["SEKRET"]),
    ("{\"passphrase\":\"SEKRET\",\"x\":1}", &["SEKRET"]),
    ("\"passphrase\": \"SEKA SEKB\"", &["SEKA", "SEKB"]),
    ("Foo { passphrase: \"SEKRET\" }", &["SEKRET"]),
    ("Authorization: Bearer SEKRET", &["SEKRET"]),
    ("Authorization:Bearer SEKRET", &["SEKRET"]),
    ("Authorization=Bearer SEKRET", &["SEKRET"]),
    ("srt://h?md5=SEKRET&expires=1", &["SEKRET"]),
    ("srt://h?wowzatokenhash=SEKRET", &["SEKRET"]),
    ("hdnts=exp=1~hmac=SEKRET", &["SEKRET"]),
    // Nothing to leak, nothing may panic.
    ("token=\"", &[]),
    ("token=\\\"", &[]),
    ("a=\"ü", &[]),
    ("ü=\"ä", &[]),
    ("é://x", &[]),
    ("ü@é:ö", &[]),
    ("\"'\\", &[]),
    ("?a@b", &[]),
    ("?@", &[]),
    ("@", &[]),
    ("@?", &[]),
    ("?", &[]),
    ("", &[]),
    ("://", &[]),
    ("?://@", &[]),
    ("h/live/KEYX?cb=http://x", &[]),
    // A mask must not end before the end of the word `mask_word` masked.
    ("srtsrc 'passphrase=SEKA'\\''SEKB' latency=1", &["SEKA", "SEKB"]),
    ("srtsrc 'passphrase=SEKA'\"'\"'SEKB'", &["SEKA", "SEKB"]),
    ("srtsrc \"passphrase=SEKA\"'SEKB'", &["SEKA", "SEKB"]),
    ("'passphrase=SEKA'SEKB'SEKC'", &["SEKA", "SEKB", "SEKC"]),
    // A shell-quoted value with a blank and an apostrophe.
    ("passphrase='SEKA SEKB'\\''SEKC' x", &["SEKA", "SEKB", "SEKC"]),
    (
        "'passphrase=SEKA'\"'\"'SEKB SEKC'\"'\"'SEKD' x",
        &["SEKA", "SEKB", "SEKC", "SEKD"],
    ),
    // A stray quote before a quoted secret.
    ("the '90s and 'passphrase=SEKA SEKB' x", &["SEKA", "SEKB"]),
    ("location=/a/\"x.ts and \"passphrase=SEKA SEKB\" x", &["SEKA", "SEKB"]),
    ("the '90s uri='srt://h?passphrase=SEKA SEKB'", &["SEKA", "SEKB"]),
    ("\"open {\"details\":\"passphrase=SEKA SEKB\"} x", &["SEKA", "SEKB"]),
    ("location=/a/\"x.ts {\"details\":\"token=SEKA SEKB\"}", &["SEKA", "SEKB"]),
    // A raw blank in a password.
    ("srt://u:SEKA SEKB@h:9000", &["SEKA", "SEKB"]),
    ("Could not open srt://u:SEKA SEKB SEKC@h:9000: refused", &["SEKA", "SEKB", "SEKC"]),
    ("srt://u:SEKA's SEKB's SEKC@h", &["SEKA", "SEKB", "SEKC"]),
    ("\"open srt://u:SEKA's SEKB\"SEKC's SEKD@h:9000) done", &["SEKA", "SEKB", "SEKC", "SEKD"]),
    // A raw `&` in a secret value: behind it only known names show.
    ("srt://h?passphrase=SEKA&SEKB=SEKC", &["SEKA", "SEKB", "SEKC"]),
    ("srt://h?passphrase=SEKA&latency=1&SEKB=SEKC", &["SEKA", "SEKB", "SEKC"]),
    ("srt://h?passphrase=SEKA&SEKBtoken=SEKC", &["SEKA", "SEKB", "SEKC"]),
    // A token in the path of another scheme, an `@` in a path.
    ("rtsp://h:554/SEKRET0123456789/stream", &["SEKRET"]),
    ("srt://h:9000/SEKRETabcdefghij1", &["SEKRET"]),
    ("rtsp://u:p@h/live/Abcdefghijklmnop: 404", &["Abcdefghijklmnop"]),
    ("rtmp://h/live/SEKA@SEKB", &["SEKA", "SEKB"]),
    ("https://h/whip/SEKA@SEKB/x", &["SEKA", "SEKB"]),
    ("https://h/whip/SEKA@SEK.B/x", &["SEKA", "SEK.B"]),
    (
        "https://mediamtx:8889/whip/SEKA@SEK.B/x",
        &["SEKA", "SEK.B"],
    ),
    ("https://u:p@h/whip/SEKA@SEK.B/x", &["SEKA", "SEK.B"]),
    // HTTP path words: anything else masks the rest.
    ("https://h/whip/SEKRET/whip", &["SEKRET"]),
    ("https://h/live/SEKRET.m3u8", &["SEKRET"]),
    ("https://h/index.SEKRET", &["SEKRET"]),
    ("https://h/segment_SEKRET.ts", &["SEKRET"]),
    ("https://h/stream-SEKRET/whip", &["SEKRET"]),
    ("https://h/whip/12345678901", &["12345678901"]),
    ("https://h/v12345678901", &["12345678901"]),
    (
        "https://h/live/live-1234567890-9876543210-5555555555",
        &["9876543210", "5555555555"],
    ),
    ("https://h/live/chunk-12345-678901.m4s", &["678901"]),
    ("wss://h/whip/SEKRET", &["SEKRET"]),
    ("https://h/whip?token=SEKRET", &["SEKRET"]),
    // A shell quote in a quoted value: the rest of the text is masked.
    ("srtsrc 'passphrase=\"SEKA\"'\\''s SEKB' x", &["SEKA", "SEKB"]),
    (
        "srtsrc 'passphrase=SEKA\"SEKB\"SEKC'\\'', SEKD' x",
        &["SEKA", "SEKB", "SEKC", "SEKD"],
    ),
    // A header value runs to the end of its line.
    ("auth-token: SEKA SEKB", &["SEKA", "SEKB"]),
    ("x-auth-token: SEKA SEKB, SEKC", &["SEKA", "SEKB", "SEKC"]),
    ("Authorization: Bearer SEKA SEKB", &["SEKA", "SEKB"]),
    // Behind a blank in quotes only a known pair ends a value.
    ("\"passphrase=SEKA SEKB latencyx=1\"", &["SEKA", "SEKB"]),
    ("\"passphrase=SEKA SEKBtoken=x\"", &["SEKA", "SEKB"]),
    ("\"srt://h?passphrase=SEKA SEKB&latency=1\"", &["SEKA", "SEKB"]),
    // A quoted value ends at its partner only where a value ends.
    ("passphrase=\"SEKA\",SEKB x", &["SEKA", "SEKB"]),
    ("{\"passphrase\":\"SEKA\"SEKB}", &["SEKA", "SEKB"]),
    ("'passphrase=SEKA',SEKB x", &["SEKA", "SEKB"]),
    ("\"passphrase=SEKA\"}SEKB", &["SEKA", "SEKB"]),
    ("Foo { passphrase: \"SEKA\"SEKB, x: 1 }", &["SEKA", "SEKB"]),
];
/// Ordinary lines that must come back unchanged.
const UNCHANGED: &[&str] = &[
    "flow started id=abc name=\"Main\" latency=120",
    "srt://192.0.2.1:9000?mode=caller&latency=120",
    "srt://:9000?mode=listener&latency=200&pbkeylen=16",
    "key-int-max=60 bitrate=4000 pbkeylen=16",
    "Could not connect to srt://h:9000: Connection refused",
    "<srt://h:9000>",
    "pad src (caps=\"video/x-raw, width=1920\")",
    "Element { name: \"srtsink0\", uri: \"srt://h:9000?mode=caller\" }",
    "{\"uri\":\"srt://h:9000?mode=caller\",\"latency\":120}",
    "srt://kamera-büro.local:9000?latency=200",
    "http://[fe80::1%eth0]:8080",
    "Failed to open srt://h:9000?mode=caller&latency=120: Connection refused",
    "rtmp://a.rtmp.youtube.com/live2: Connection refused",
    "srtsink uri=\"srt://h:9000?mode=caller\" sync=false",
    "srtsink \"uri=srt://h:9000?mode=caller\" sync=false",
    "name=\"a\" uri=srt://h:9000 sync=false",
    "can't open srt://h:9000: Connection refused",
    "https://example.com/ refused",
    "rtmps://example.com/live",
    "Loading file: file:///home/user/My%20Video.mp4",
    "mail from user@example.com at 12:30:00 user=alice",
    "state changed to PLAYING",
    "latency = 120 pbkeylen =16",
    // HTTP path words and file names, other paths without tokens.
    "GET https://h:8443/live/index.m3u8: 404 Not Found",
    "https://h/hls/stream0/segment_001.ts not found",
    "https://h/hls/segment_1730000000.ts not found",
    "Element { name: \"whep\", uri: \"https://h/whep/resource\" }",
    "rtsp://h:554/Streaming/Channels/101",
    "rtsp://h/cam/realmonitor?channel=1&subtype=0",
    "file:///home/user/2026-10-31T12-30-00_recording.mp4",
    // A quote that ends behind a blank still closes.
    "{\"a\":\"b \",\"uri\":\"srt://h:9000\"}",
];

/// Vectors of [`LEAKS`] whose secret a URL rule keeps. None since #1761.
const KEPT_BY_URL_RULES: &[&str] = &[];

/// Lines of [`UNCHANGED`] that a URL rule masks a part of. None since #1761.
const MASKED_BY_URL_RULES: &[&str] = &[];

/// `s`, `{:?}` of it and `{:?}` of that.
fn dumps(s: &str) -> [String; 3] {
    let once = format!("{s:?}");
    let twice = format!("{once:?}");
    [s.to_string(), once, twice]
}

#[test]
fn shared_vectors_leak_nothing() {
    let mut wrong = Vec::new();
    for (raw, secrets) in LEAKS {
        let leaks = |input: &str| {
            let shown = text(input);
            secrets.iter().any(|secret| shown.contains(secret))
        };
        if KEPT_BY_URL_RULES.contains(raw) {
            // Fails when a rule changes, so that the list does not go stale.
            if !leaks(raw) {
                wrong.push(format!("no longer kept, unlist: {raw:?}"));
            }
            continue;
        }
        for input in dumps(raw) {
            if leaks(&input) {
                wrong.push(format!("{input:?} -> {:?}", text(&input)));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn shared_vectors_keep_ordinary_lines() {
    for line in UNCHANGED {
        if MASKED_BY_URL_RULES.contains(line) {
            assert_ne!(text(line), *line, "no longer masked, unlist");
            continue;
        }
        for input in dumps(line) {
            assert_eq!(text(&input), input.as_str());
            assert!(matches!(text(&input), Cow::Borrowed(_)), "{input}");
        }
    }
}

/// The URL shapes of #1761, which the URL rules once kept: a key in a path,
/// and SRT queries and addresses that are not well formed.
#[test]
fn keys_in_paths_and_odd_srt_uris_are_masked() {
    for (raw, shown) in [
        ("wss://h/SEKRETKEY", "wss://h/***"),
        ("rtsp://h:554/SEKRET0123456789/stream", "rtsp://h:554/***"),
        ("srt://h:9000/SEKRETabcdefghij1", "srt://h:9000/***"),
        (
            "rtsp://u:p@h/live/Abcdefghijklmnop: 404",
            "rtsp://***@h/live/***",
        ),
        ("https://h/whip/SEKA@SEKB/x", "https://***"),
        ("https://h/whip/SEKA@SEK.B/x", "https://***"),
        ("https://mediamtx:8889/whip/SEKA@SEK.B/x", "https://***"),
        ("https://u:p@h/whip/SEKA@SEK.B/x", "https://***"),
        ("https://h/whip/SEKRET/whip", "https://h/whip/***"),
        ("https://h/live/SEKRET.m3u8", "https://h/live/***"),
        ("https://h/index.SEKRET", "https://h/***"),
        ("https://h/segment_SEKRET.ts", "https://h/***"),
        ("https://h/stream-SEKRET/whip", "https://h/***"),
        ("https://h/whip/12345678901", "https://h/whip/***"),
        ("https://h/v12345678901", "https://h/***"),
        (
            "https://h/live/live-1234567890-9876543210-5555555555",
            "https://h/live/***",
        ),
        (
            "https://h/live/chunk-12345-678901.m4s",
            "https://h/live/***",
        ),
        ("wss://h/whip/SEKRET", "wss://h/whip/***"),
        ("srt://ü?ä@ö&token=SEKRET", "srt://ü?***&***"),
        ("srt://user:1234?x=SEKRET@h:9000", "srt://user:1234?***"),
        ("srt://user:?x=SEKRET@h:9000", "srt://user:?***"),
        ("srt://:12?x=SEKRET@h", "srt://:12?***"),
        ("srt://us(SEKRET)er:9000", "srt://***"),
        ("srt://u:p@ss?w=SEKRET@h", "srt://***@ss?***"),
        ("srt://h:9000?a=1?passphrase=SEKRET", "srt://h:9000?***"),
        ("srt://h?md5=SEKRET&expires=1", "srt://h?***&***"),
        ("srt://h?wowzatokenhash=SEKRET", "srt://h?***"),
        (
            "srt://h?passphrase=SEKA&SEKB=SEKC",
            "srt://h?passphrase=***&***",
        ),
        (
            "srt://h?passphrase=SEKA&latency=1&SEKB=SEKC",
            "srt://h?passphrase=***&latency=1&***",
        ),
        (
            "srt://h?passphrase=SEKA&SEKBtoken=SEKC",
            "srt://h?passphrase=***&***",
        ),
        // What is shown is shown only as far as it cannot be a key.
        ("rtmp://h/SEKRET", "rtmp://h/***"),
        ("rtmp://h/live1234", "rtmp://h/***"),
        ("https://h/12345", "https://h/***"),
        ("https://h/stream-1234567890", "https://h/***"),
        ("rtsp://h/cam?channel=SEKRET", "rtsp://h/cam?***"),
        ("rtsp://h/cam?channel=1&token=SEKRET", "rtsp://h/cam?***"),
    ] {
        assert_eq!(url(raw), shown, "{raw}");
    }
}

/// The vectors of [`LEAKS`] that the URL rules kept before #1761.
const ONCE_KEPT: &[&str] = &[
    // A secret in the path.
    "whipclientsink0: Unexpected status 401 for https://customer-abc.cloudflarestream.com/SEKRETKEY0123/webRTC/publish",
    "error sending request for url (https://h/SEKRETKEY/webRTC/publish)",
    "wss://h/SEKRETKEY",
    "rtsp://h:554/SEKRET0123456789/stream",
    "srt://h:9000/SEKRETabcdefghij1",
    "rtsp://u:p@h/live/Abcdefghijklmnop: 404",
    "https://h/whip/SEKA@SEKB/x",
    "https://h/whip/SEKA@SEK.B/x",
    "https://mediamtx:8889/whip/SEKA@SEK.B/x",
    "https://u:p@h/whip/SEKA@SEK.B/x",
    "https://h/whip/SEKRET/whip",
    "https://h/live/SEKRET.m3u8",
    "https://h/index.SEKRET",
    "https://h/segment_SEKRET.ts",
    "https://h/stream-SEKRET/whip",
    "https://h/whip/12345678901",
    "https://h/v12345678901",
    "https://h/live/live-1234567890-9876543210-5555555555",
    "https://h/live/chunk-12345-678901.m4s",
    "wss://h/whip/SEKRET",
    // SRT: other parameters, a raw `&` or `?`, an odd authority.
    "srt://ü?ä@ö&token=SEKRET",
    "srt://user:1234?x=SEKRET@h:9000",
    "srt://user:?x=SEKRET@h:9000",
    "srt://:12?x=SEKRET@h",
    "srt://us(SEKRET)er:9000",
    "srt://u:p@ss?w=SEKRET@h",
    "srt://h:9000?a=1?passphrase=SEKRET",
    "srt://h?md5=SEKRET&expires=1",
    "srt://h?wowzatokenhash=SEKRET",
    "srt://h?passphrase=SEKA&SEKB=SEKC",
    "srt://h?passphrase=SEKA&latency=1&SEKB=SEKC",
    "srt://h?passphrase=SEKA&SEKBtoken=SEKC",
];

/// Their secrets are masked through [`text`] and [`value`] alike, as they are
/// and as `{:?}` dumps.
#[test]
fn keys_in_urls_are_masked_in_text_and_property_values() {
    for raw in ONCE_KEPT {
        let (_, secrets) = LEAKS
            .iter()
            .find(|(vector, _)| vector == raw)
            .expect("a vector of LEAKS");
        for input in dumps(raw) {
            let shown = [
                text(&input).into_owned(),
                format!("{:?}", value("location", &string(&input))),
            ];
            for shown in shown {
                assert!(
                    !secrets.iter().any(|secret| shown.contains(secret)),
                    "{input:?} -> {shown}"
                );
            }
        }
    }
}

#[test]
fn free_text_masks_urls_and_pairs() {
    for (raw, shown) in [
        (
            "Could not open srt://192.0.2.1:9000?passphrase=hunter2: refused",
            "Could not open srt://192.0.2.1:9000?passphrase=***: refused",
        ),
        (
            "srtsink uri=srt://h:1?streamid=feed passphrase=hunter2 latency=120",
            "srtsink uri=srt://h:1?streamid=*** passphrase=*** latency=120",
        ),
        (
            "srtsink passphrase=\"two secret words\" latency=120",
            "srtsink passphrase=*** latency=120",
        ),
        ("Authorization: Bearer abc next", "Authorization: ***"),
        (
            "srtsink passphrase = hunter2 ! fakesink",
            "srtsink passphrase = *** ! fakesink",
        ),
        (
            "srtsink passphrase =hunter2 latency = 120",
            "srtsink passphrase =*** latency = 120",
        ),
        (
            "srtsink uri=\"srt://h:1?passphrase=two words\" sync=false",
            "srtsink uri=\"srt://h:1?passphrase=***\" sync=false",
        ),
        (
            "{\"passphrase\":\"abc\",\"latency\":120}",
            "{\"passphrase\":***,\"latency\":120}",
        ),
        ("srt://u:a b@h:9000 refused", "srt://*** refused"),
    ] {
        assert_eq!(text(raw), shown, "{raw}");
    }
}

/// Each secret behind the first one in a word is masked too.
#[test]
fn a_second_secret_in_a_word_is_masked() {
    for raw in [
        "{\"passphrase\":\"a\",\"token\":\"hunter2\"}",
        "passphrase=\"a\",token=hunter2",
        "\"srt://h?passphrase=a\",\"srt://h?passphrase=hunter2\"",
    ] {
        assert!(!text(raw).contains("hunter2"), "{raw} -> {}", text(raw));
    }
}

/// A property value that is more than a URL keeps the text around its secrets.
#[test]
fn a_property_value_with_free_text_keeps_the_rest() {
    let launch = string("srtsink uri=srt://h:1?passphrase=hunter2 sync=false");
    let PropertyValue::String(shown) = value("launch", &launch).into_owned() else {
        panic!("not a string");
    };
    assert_eq!(shown, "srtsink uri=srt://h:1?passphrase=*** sync=false");
}

#[tokio::test]
async fn gst_launch_parsing_logs_no_secrets() {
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

    // No such element: the parser's error is logged too.
    let pipeline = "gst-launch-1.0 nosuchelement uri=srt://h:1?passphrase=hunter2".to_string();
    let refused = parse_gst_launch(
        State(state),
        ValidatedJson(ParseGstLaunchRequest { pipeline }),
    )
    .await;

    assert!(refused.is_err());
    let logs = logs.text();
    for line in [
        "Parsing gst-launch pipeline",
        "Cleaned pipeline",
        "Failed to parse pipeline",
    ] {
        assert!(logs.contains(line), "no '{line}' line in:\n{logs}");
    }
    assert_no_secret(&logs);
}

/// The parser's error for a URI with no element to read it quotes the URI, so
/// the line that reports the failed parse has to be masked too.
#[tokio::test]
async fn gst_launch_parse_errors_are_logged_without_secrets() {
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

    let pipeline = "nosuchscheme://192.0.2.1:1?passphrase=hunter2 ! fakesink".to_string();
    let refused = parse_gst_launch(
        State(state),
        ValidatedJson(ParseGstLaunchRequest { pipeline }),
    )
    .await;

    assert!(refused.is_err());
    let logs = logs.text();
    let parse_error = logs
        .lines()
        .find(|line| line.contains("Failed to parse pipeline"))
        .unwrap_or_default();
    // Without the URI in the error this test would guard nothing.
    assert!(
        parse_error.contains("no source element for URI"),
        "no parse error that quotes the URI in:\n{logs}"
    );
    assert_no_secret(&logs);
}

/// A launch string that parses, so the values of its elements' properties are
/// read and logged. The `location` is a URI, not a file path.
#[tokio::test]
async fn gst_launch_property_values_are_logged_without_secrets() {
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

    let pipeline = "filesrc location=srt://h:1?passphrase=hunter2 ! fakesink".to_string();
    let parsed = parse_gst_launch(
        State(state),
        ValidatedJson(ParseGstLaunchRequest { pipeline }),
    )
    .await;

    assert!(parsed.is_ok());
    let logs = logs.text();
    assert!(
        logs.contains("Property 'location' differs from default"),
        "no property line in:\n{logs}"
    );
    assert_no_secret(&logs);
}

/// The debug string of a bus error or warning is logged, not sent. The bus
/// watch is attached to a main context of this test's own, so the handler runs
/// on this thread, where the lines are captured.
#[tokio::test(flavor = "multi_thread")]
async fn bus_debug_strings_are_logged_without_the_srt_passphrase() {
    use gst::prelude::*;

    gst::init().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut flow = Flow::new("bus");
    flow.elements = vec![element("src", "audiotestsrc"), element("sink", "fakesink")];
    flow.links.push(Link {
        from: "src:src".to_string(),
        to: "sink:sink".to_string(),
    });
    let mut manager = PipelineManager::new(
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

    let debug = "Could not open srt://192.0.2.1:9000?passphrase=hunter2: refused";
    let context = gst::glib::MainContext::new();
    context
        .with_thread_default(|| {
            manager.start().expect("start");
            let bus = manager.pipeline().bus().expect("bus");
            let sink = manager.pipeline().by_name("sink").expect("sink");
            bus.post(
                gst::message::Warning::builder(gst::ResourceError::OpenRead, "slow")
                    .debug(debug)
                    .src(&sink)
                    .build(),
            )
            .expect("post warning");
            bus.post(
                gst::message::Error::builder(gst::ResourceError::OpenRead, "open failed")
                    .debug(debug)
                    .src(&sink)
                    .build(),
            )
            .expect("post error");
            while context.iteration(false) {}
            manager.stop().expect("stop");
        })
        .expect("own main context");

    let logs = logs.text();
    assert_no_secret(&logs);
    let shown = "Could not open srt://192.0.2.1:9000?passphrase=***: refused";
    for line in ["Pipeline warning in flow", "Pipeline error in flow"] {
        assert!(
            logs.lines().any(|l| l.contains(line) && l.contains(shown)),
            "no '{line}' line with the masked debug string in:\n{logs}"
        );
    }
}

/// Pseudo-random lines of quotes, backslashes, pairs and URLs. `mask_text`,
/// not `text`, whose guard would hide a panic.
#[test]
fn free_text_never_panics() {
    const TOKENS: &[&str] = &[
        "\"",
        "'",
        "`",
        "\\",
        " ",
        " ",
        "a",
        "it's",
        "=",
        ":",
        "@",
        "?",
        "&",
        ",",
        ")",
        "!",
        "%",
        "%e",
        "[",
        "]",
        "/",
        "://",
        "srt://h:9000",
        "srt://u:p@h",
        "https://h/p?x=1",
        "rtmp://h/live/k",
        "passphrase=",
        "uri=",
        "token:",
        "Bearer ",
        "?passphrase=",
        "ü",
        "€",
        "🎥",
        "\n",
    ];
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move |bound: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % bound as u64) as usize
    };
    for _ in 0..50_000 {
        let input: String = (0..1 + next(24))
            .map(|_| TOKENS[next(TOKENS.len())])
            .collect();
        let run = std::panic::catch_unwind(|| {
            let _ = mask_text(&input);
        });
        assert!(run.is_ok(), "panicked on {input:?}");
    }
}

/// Long inputs. The first is quadratic without [`Index`]: every URL in it
/// looks for an `@` in the rest of its line.
#[test]
fn free_text_takes_linear_time() {
    let n = 1 << 18;
    let inputs = [
        "srt://u:a ".repeat(n),
        "\"srt://h?passphrase=a\",".repeat(n / 16),
        "passphrase=a,".repeat(n / 8),
        format!("\"{}\"", " 'srt://h:9000' srt://h:9000".repeat(n / 32)),
        "'a ".repeat(n / 2),
        "a=".repeat(n),
        "token = a ".repeat(n / 8),
        "\\\"".repeat(n),
    ];
    for input in inputs {
        let start = std::time::Instant::now();
        let _ = mask_text(&input);
        let took = start.elapsed();
        let head: String = input.chars().take(40).collect();
        assert!(took.as_secs() < 10, "{took:?} for {head:?}");
    }
}
