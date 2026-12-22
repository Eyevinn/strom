//! Guards the test layout: with `autotests = false` in `backend/Cargo.toml`,
//! Cargo builds only the test targets listed there, so a test file that is
//! neither listed nor a module of `tests/it/main.rs` is never compiled and its
//! tests never run, without a word.

use std::collections::BTreeSet;
use std::path::Path;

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

/// Test functions in a GL-probing file of `tests/it/` that do not probe GL
/// themselves, so they need no `serial(gl)`: `(file, function, why)`.
const GL_WITHOUT_PROBE: &[(&str, &str, &str)] = &[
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
