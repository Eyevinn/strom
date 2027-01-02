//! Guards the test layout: with `autotests = false` in `backend/Cargo.toml`,
//! Cargo builds only the test targets listed there, so a test file that is
//! neither listed nor a module of `tests/it/main.rs` is never compiled and its
//! tests never run, without a word.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn rs_stems(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.expect("directory entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "rs"))
        .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn every_test_file_is_built() {
    let backend = Path::new(env!("CARGO_MANIFEST_DIR"));
    let cargo_toml = std::fs::read_to_string(backend.join("Cargo.toml")).expect("read Cargo.toml");
    let main_rs =
        std::fs::read_to_string(backend.join("tests/it/main.rs")).expect("read tests/it/main.rs");

    let unbuilt_targets: Vec<String> = rs_stems(&backend.join("tests"))
        .into_iter()
        .filter(|stem| !cargo_toml.contains(&format!("path = \"tests/{stem}.rs\"")))
        .collect();
    assert!(
        unbuilt_targets.is_empty(),
        "backend/tests/ files with no [[test]] target in backend/Cargo.toml, so never built: \
         {unbuilt_targets:?}. Move each into tests/it/ (the default), or give it a target and \
         say there why it needs a process of its own."
    );

    let unbuilt_modules: Vec<String> = rs_stems(&backend.join("tests/it"))
        .into_iter()
        .filter(|stem| stem != "main" && !main_rs.contains(&format!("pub mod {stem};")))
        .collect();
    assert!(
        unbuilt_modules.is_empty(),
        "tests/it/ files not declared in tests/it/main.rs, so never built: {unbuilt_modules:?}. \
         Add `pub mod <name>;` for each."
    );
}

/// A test in the shared `it` binary that ends the process takes every other
/// test down with it, even after it has passed (#1422). Such a test needs its
/// own `[[test]]` target.
#[test]
fn no_test_in_the_shared_binary_ends_the_process() {
    let needles = [concat!("process::", "exit"), concat!("process::", "abort")];
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it");
    let mut offenders = Vec::new();
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        let is_rs = path.extension().is_some_and(|ext| ext == "rs");
        if !is_rs || path.ends_with("test_layout_test.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for needle in needles {
            if text.contains(needle) {
                offenders.push(format!("{} contains `{needle}`", path.display()));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "tests/it/ is one binary shared by every integration test; a test that ends the process \
         kills the rest. Give it its own [[test]] target in backend/Cargo.toml: {offenders:?}"
    );
}

/// Test functions in `tests/it/` that name an SRT element or URI but open no
/// socket, so they need no `serial(srt)`: `(file, function, why)`. A function
/// is `"*"` for every test in the file.
const SRT_WITHOUT_SOCKET: &[(&str, &str, &str)] = &[
    (
        "bus_message_redaction_test.rs",
        "bus_texts_are_sent_without_the_srt_passphrase",
        "audiotestsrc to fakesink; the srt:// URI is only text in posted bus messages",
    ),
    ("srt_uri_key_without_value_test.rs", "*", "builds only"),
    ("srt_uri_validation_test.rs", "*", "builds only"),
    (
        "efpsrt_data_roundtrip_test.rs",
        "output_block_exposes_a_data_input_per_data_track",
        "builds only",
    ),
    (
        "efpsrt_data_roundtrip_test.rs",
        "input_block_exposes_a_data_output_per_data_track",
        "builds only",
    ),
    (
        "efpsrt_data_roundtrip_test.rs",
        "a_negative_track_count_falls_back_to_the_default",
        "builds only",
    ),
    (
        "efpsrt_data_roundtrip_test.rs",
        "default_properties_build_no_data_path",
        "builds only",
    ),
    (
        "efpsrt_data_roundtrip_test.rs",
        "input_block_builds_with_an_empty_data_stream_ids_list",
        "builds only",
    ),
    (
        "efpsrt_data_roundtrip_test.rs",
        "input_block_rejects_a_bad_data_stream_ids_list",
        "builds only",
    ),
    (
        "mpegtssrt_input_audio_pid_order_test.rs",
        "no_audio_map_handler_without_map_audio_by_pid",
        "builds only",
    ),
    (
        "mpegtssrt_multi_video_test.rs",
        "mpegtssrt_output_builds_every_input_it_exposes",
        "builds only",
    ),
    (
        "mpegtssrt_multi_video_test.rs",
        "efpsrt_output_builds_every_input_it_exposes",
        "builds only",
    ),
    (
        "output_refusal_test.rs",
        "recorder_refuses_raw_video_by_failing_the_flow",
        "a recorder flow, no SRT element",
    ),
    (
        "output_refusal_test.rs",
        "recorder_refuses_raw_audio_by_failing_the_flow",
        "a recorder flow, no SRT element",
    ),
    (
        "srt_relay_test.rs",
        "*",
        "rewrites the URI at build; the three that start a flow carry the key",
    ),
    (
        "start_error_names_block_test.rs",
        "*",
        "the URIs are texts a stand-in posts; no SRT element",
    ),
    (
        "output_refusal_test.rs",
        "audio_bridge_output_takes_raw_audio_without_error",
        "audio sources into an Audio Bridge Output, no SRT element",
    ),
    (
        "output_refusal_test.rs",
        "audio_bridge_output_refuses_encoded_audio_by_failing_the_flow",
        "audio sources into an Audio Bridge Output, no SRT element",
    ),
    (
        "output_refusal_test.rs",
        "audio_bridge_output_carries_raw_audio_that_follows_a_refusal",
        "audio sources into an Audio Bridge Output, no SRT element",
    ),
];

/// `(function, has serial(key))` for each test function in `text`. Each key is
/// on an attribute line of its own.
fn test_functions(text: &str, key: &str) -> Vec<(String, bool)> {
    let attribute = format!("#[serial_test::serial({key})]");
    let mut found = Vec::new();
    let (mut is_test, mut serialised) = (false, false);
    for line in text.lines().map(str::trim) {
        if line.starts_with("#[test]") || line.starts_with("#[tokio::test") {
            is_test = true;
        } else if line.starts_with(&attribute) {
            serialised = true;
        } else if line.starts_with("#[") || line.starts_with("//") || line.is_empty() {
            continue;
        } else {
            let name = line
                .split("fn ")
                .nth(1)
                .and_then(|rest| rest.split('(').next());
            if let (true, Some(name)) = (is_test, name) {
                found.push((name.to_string(), serialised));
            }
            (is_test, serialised) = (false, false);
        }
    }
    found
}

/// libsrt sockets opened by tests running side by side in the one `it`
/// process fail on macOS ("Invalid socket ID" from `srtsrc`, #1336). A test
/// that opens an SRT socket carries `#[serial_test::serial(srt)]`; a test in a
/// file that names SRT without opening one is listed in `SRT_WITHOUT_SOCKET`.
#[test]
fn every_srt_test_is_serialised() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it");
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read tests/it") {
        let path = entry.expect("directory entry").path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        if !path.extension().is_some_and(|e| e == "rs") || file == "test_layout_test.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read test file");
        if !["srt://", "srtsrc", "srtsink"]
            .iter()
            .any(|n| text.contains(n))
        {
            continue;
        }
        for (name, serialised) in test_functions(&text, "srt") {
            let exempt = SRT_WITHOUT_SOCKET
                .iter()
                .any(|(f, n, _)| *f == file && (*n == "*" || *n == name));
            if !serialised && !exempt {
                missing.push(format!("{file}::{name}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "tests that name SRT without `#[serial_test::serial(srt)]` (#1336): {missing:?}. A test \
         that opens an SRT socket takes the key. One that only builds a block goes in \
         SRT_WITHOUT_SOCKET in test_layout_test.rs, with the reason."
    );
}

/// The string literals between an opening bracket, which `code` starts after,
/// and the bracket that closes it, with the whole of that argument text.
fn call_arguments(code: &str) -> (&str, Vec<&str>) {
    let mut literals = Vec::new();
    let mut depth = 0usize;
    let mut string_start = None;
    let mut escaped = false;
    for (i, c) in code.char_indices() {
        if let Some(start) = string_start {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                literals.push(&code[start..i]);
                string_start = None;
            }
            continue;
        }
        match c {
            '"' => string_start = Some(i + 1),
            '(' => depth += 1,
            ')' if depth == 0 => return (&code[..i], literals),
            ')' => depth -= 1,
            _ => {}
        }
    }
    (code, literals)
}

fn names_an_issue(reason: &str) -> bool {
    reason
        .split('#')
        .skip(1)
        .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// The lines of `text` with a CI skip or a macOS `ignore`, each with whether
/// its reason, the last string literal in it, names an issue. A match on the
/// text, so it does not see a reason passed in a constant.
fn skip_reasons(text: &str) -> Vec<(usize, bool)> {
    let code: Vec<&str> = text
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("//") {
                ""
            } else {
                l
            }
        })
        .collect();
    let code = code.join("\n");
    let mut found = Vec::new();
    for needle in ["skip_known_ci_failure(", "cfg_attr("] {
        for (at, _) in code.match_indices(needle) {
            if code[..at].ends_with("fn ") {
                continue;
            }
            let (arguments, literals) = call_arguments(&code[at + needle.len()..]);
            if needle == "cfg_attr("
                && !(arguments.contains("target_os = \"macos\"") && arguments.contains("ignore"))
            {
                continue;
            }
            let named = literals.last().is_some_and(|r| names_an_issue(r));
            found.push((code[..at].matches('\n').count() + 1, named));
        }
    }
    found.sort_unstable();
    found
}

fn rs_files_under(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries = std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rs_files_under(&path, files);
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
}

/// A test that is skipped or ignored on a runner is off until someone takes it
/// back, so its reason names the issue that tracks that (#1438). Whether the
/// issue is still open cannot be checked here.
#[test]
fn every_skip_reason_names_an_issue() {
    let backend = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rs_files_under(&backend.join("src"), &mut files);
    rs_files_under(&backend.join("tests"), &mut files);

    let mut seen = 0;
    let mut missing = Vec::new();
    for path in files {
        if path.ends_with("test_layout_test.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let file = path.strip_prefix(backend).unwrap_or(&path).display();
        for (line, named) in skip_reasons(&text) {
            seen += 1;
            if !named {
                missing.push(format!("{file}:{line}"));
            }
        }
    }
    assert!(seen > 0, "no skip found: this check no longer sees them");
    missing.sort_unstable();
    assert!(
        missing.is_empty(),
        "skips whose reason names no issue (#1438): {missing:?}. Put `#<number>` of an open \
         issue in the reason of the `skip_known_ci_failure` call or the macOS `ignore`; open \
         one if none exists."
    );
}

/// The check above reads the reason, not the rest of the call.
#[test]
fn skip_reason_check_reads_the_reason() {
    let named = [
        r##"common::skip_known_ci_failure(&["macos"], "panics (add_elst_info); twice, #1")"##,
        r##"#[cfg_attr(target_os = "macos", ignore = "fails on the runner, #1")]"##,
    ];
    for code in named {
        assert_eq!(skip_reasons(code), [(1, true)], "{code}");
    }
    let unnamed = [
        r##"common::skip_known_ci_failure(&["macos"], "fails") // #1"##,
        r##"common::skip_known_ci_failure(
            &["macos"],
            "fails",
        ) { log("#1") }"##,
        r##"#[cfg_attr(target_os = "macos", ignore)]"##,
    ];
    for code in unnamed {
        assert_eq!(skip_reasons(code), [(1, false)], "{code}");
    }
}

/// Test functions in a GL-probing file of `tests/it/` that do not probe GL
/// themselves, so they need no `serial(gl)`: `(file, function, why)`.
const GL_WITHOUT_PROBE: &[(&str, &str, &str)] = &[
    (
        "stalled_scenario_test.rs",
        "a_blocked_thread_in_a_tokio_body_is_reported_with_its_frame",
        "the deadline helpers only, no GStreamer",
    ),
    (
        "stalled_scenario_test.rs",
        "a_pending_await_in_a_tokio_body_is_reported_with_its_stage",
        "the deadline helpers only, no GStreamer",
    ),
    (
        "failed_start_teardown_test.rs",
        "failed_start_unregisters_the_flows_media_players",
        "Media Player flows, no probe",
    ),
    (
        "failed_start_teardown_test.rs",
        "teardown_releases_the_media_players_internal_pipeline",
        "Media Player flows, no probe",
    ),
    (
        "stinger_test.rs",
        "a_classic_take_with_no_graphic_says_what_it_read",
        "formats synthetic frames, no GStreamer",
    ),
    (
        "stinger_test.rs",
        "a_stalled_call_is_reported_with_its_name_and_deadline",
        "the deadline helper only, no GStreamer",
    ),
    (
        "stinger_test.rs",
        "a_stalled_bounded_call_panics_with_its_name",
        "the deadline helper only, no GStreamer",
    ),
    (
        "vision_mixer_source_resize_test.rs",
        "failed_start_panic_names_the_failing_element",
        "core elements only, through the file's own `Running`, which does not probe",
    ),
    (
        "vision_mixer_start_failure_test.rs",
        "failure_text_says_when_no_bus_error_arrived",
        "formats a string",
    ),
];

/// Whether a test file can reach `detect_gpu_capabilities()`: it names it, uses
/// the stinger rig, or uses a `vision_mixer_input_format` helper that starts a
/// flow. A new shared helper that probes is added here.
fn probes_gl(text: &str) -> bool {
    text.contains("detect_gpu_capabilities")
        || text.contains("crate::stinger")
        || (text.contains("vision_mixer_input_format")
            && ["Running", "assert_input_reaches_pgm"]
                .iter()
                .any(|n| text.contains(n)))
}

/// `detect_gpu_capabilities()` creates an EGL display and context, and Mesa
/// races when GL tests do that side by side in the one `it` process (#1095,
/// #1602, #1643, #1646). A test in a file that can reach it carries
/// `#[serial_test::serial(gl)]`, or is listed in `GL_WITHOUT_PROBE`.
#[test]
fn every_gl_probing_test_is_serialised() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it");
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read tests/it") {
        let path = entry.expect("directory entry").path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        if !path.extension().is_some_and(|e| e == "rs") || file == "test_layout_test.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read test file");
        if !probes_gl(&text) {
            continue;
        }
        for (name, serialised) in test_functions(&text, "gl") {
            let exempt = GL_WITHOUT_PROBE
                .iter()
                .any(|(f, n, _)| *f == file && *n == name);
            if !serialised && !exempt {
                missing.push(format!("{file}::{name}"));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "tests that can probe GL without `#[serial_test::serial(gl)]` (#1646): {missing:?}. A \
         test that reaches `detect_gpu_capabilities()` takes the key, on a line of its own. One \
         that does not goes in GL_WITHOUT_PROBE in test_layout_test.rs, with the reason."
    );
}

/// Files in `tests/it/` that may bind port 0 and keep only the number:
/// `(file, why)`.
const PORT_NUMBER_ONLY_ALLOWED: &[(&str, &str)] = &[];

/// `code` up to the first `;` or `{` outside brackets, or up to the bracket
/// that closes the expression around it.
fn statement(code: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in code.char_indices() {
        match c {
            ';' | '{' if depth == 0 => return &code[..i],
            ')' | ']' | '}' if depth == 0 => return &code[..i],
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            _ => {}
        }
    }
    code
}

/// `code` up to the `}` that closes the block it is in.
fn rest_of_block(code: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in code.char_indices() {
        match c {
            '}' if depth == 0 => return &code[..i],
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => {}
        }
    }
    code
}

/// Whether the address passed to `bind(`, which `code` starts after, is port 0:
/// `"host:0"` or `(host, 0)`.
fn binds_port_zero(code: &str) -> bool {
    let mut depth = 0usize;
    let argument: String = code
        .chars()
        .take_while(|c| {
            match c {
                '(' => depth += 1,
                ')' if depth == 0 => return false,
                ')' => depth -= 1,
                _ => {}
            }
            true
        })
        .filter(|c| !c.is_whitespace())
        .collect();
    let argument = argument.trim_end_matches([')', ',']);
    argument.ends_with(":0\"") || argument.ends_with(",0")
}

fn is_identifier(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The name a `let` statement binds. `None` for a pattern.
fn let_name(statement: &str) -> Option<&str> {
    let rest = statement.trim_start().strip_prefix("let ")?;
    let rest = rest.strip_prefix("mut ").unwrap_or(rest);
    let end = rest.find(|c: char| !is_identifier(c))?;
    Some(&rest[..end]).filter(|name| !name.is_empty())
}

/// Whether the socket bound to `name` is only asked for its address in `code`,
/// so nothing keeps it for longer than that.
fn only_asked_for_its_address(code: &str, name: &str) -> bool {
    let mut asked = false;
    for (at, _) in code.match_indices(name) {
        let (before, after) = (&code[..at], &code[at + name.len()..]);
        if before.ends_with(|c: char| is_identifier(c) || c == '.')
            || after.starts_with(is_identifier)
        {
            continue;
        }
        if after.trim_start().starts_with(".local_addr(") {
            asked = true;
        } else if !before.ends_with("drop(") {
            return false;
        }
    }
    asked
}

/// The lines of `text` that bind a socket to port 0 and keep only the port
/// number: the address is read in the same statement, or the name the socket is
/// bound to is used for nothing else. A match on the text, so it does not see
/// an address passed in a variable.
fn port_number_only_binds(text: &str) -> Vec<usize> {
    let code: Vec<&str> = text
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("//") {
                ""
            } else {
                l
            }
        })
        .collect();
    let code = code.join("\n");
    let mut lines = Vec::new();
    for needle in ["TcpListener::bind(", "UdpSocket::bind("] {
        for (at, _) in code.match_indices(needle) {
            if !binds_port_zero(&code[at + needle.len()..]) {
                continue;
            }
            let start = code[..at].rfind([';', '{', '}']).map_or(0, |i| i + 1);
            let bind = statement(&code[start..]);
            let dropped = bind.contains(".local_addr(")
                || let_name(bind).is_some_and(|name| {
                    only_asked_for_its_address(rest_of_block(&code[start + bind.len()..]), name)
                });
            if dropped {
                lines.push(code[..at].matches('\n').count() + 1);
            }
        }
    }
    lines.sort_unstable();
    lines
}

/// Port 0 hands out ephemeral ports, which every test running beside this one
/// draws from too. A port that is read and released can be handed to another
/// test before it is used: the listener then fails to start (#1681), or another
/// test's requests arrive at it (#1711).
#[test]
fn no_test_keeps_only_the_number_of_a_port_zero_socket() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/it");
    let mut offenders = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("read tests/it") {
        let path = entry.expect("directory entry").path();
        let file = path.file_name().unwrap().to_string_lossy().into_owned();
        if !path.extension().is_some_and(|e| e == "rs")
            || file == "test_layout_test.rs"
            || PORT_NUMBER_ONLY_ALLOWED.iter().any(|(f, _)| *f == file)
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read test file");
        for line in port_number_only_binds(&text) {
            offenders.push(format!("{file}:{line}"));
        }
    }
    assert!(
        offenders.is_empty(),
        "tests that bind port 0, read the port and release the socket (#1681, #1711): \
         {offenders:?}. A listener started later takes `common::listener_port()` (or \
         `tcp_listener_port()`); a port with nothing listening is a fixed one, such as \
         127.0.0.1:9. An exception goes in PORT_NUMBER_ONLY_ALLOWED in test_layout_test.rs, \
         with the reason."
    );
}

/// The check above tells a released socket from one that is kept.
#[test]
fn port_zero_check_flags_released_sockets_only() {
    let released = [
        r#"let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();"#,
        r#"let addr = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();"#,
        r#"let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };"#,
        r#"let socket = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);"#,
    ];
    for code in released {
        assert_eq!(port_number_only_binds(code).len(), 1, "not flagged: {code}");
    }
    let kept = [
        r#"let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let base = listener.local_addr().unwrap();
        runtime.spawn(async move { axum::serve(listener, app).await });"#,
        r#"let tcp = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        (tcp, port)"#,
        r#"let socket = UdpSocket::bind(("127.0.0.1", port)).unwrap();
        let addr = socket.local_addr().unwrap();"#,
    ];
    for code in kept {
        assert!(port_number_only_binds(code).is_empty(), "flagged: {code}");
    }
}
