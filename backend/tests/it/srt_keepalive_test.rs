//! Dropping the last SRT element a block created must not clean up libsrt: an
//! element created while `srt_cleanup()` runs can fail to open (#2204).
//!
//! It reads GStreamer's own debug lines, so it does not depend on timing. An
//! SRT element that something else in this process keeps alive would also
//! prevent the clean-up; `serial(srt)` keeps other SRT tests from running
//! beside it.

use crate::common;
use crate::common::srt_debug::DebugCapture;

use std::collections::HashMap;
use strom::blocks::builtin::get_builder;
use strom_types::PropertyValue;

#[test]
#[serial_test::serial(srt)]
fn dropping_the_last_srt_block_keeps_libsrt_started() {
    common::init_static_plugins();
    let properties = HashMap::from([(
        "srt_uri".to_string(),
        PropertyValue::String("srt://127.0.0.1:9?mode=caller".to_string()),
    )]);
    let capture = DebugCapture::start();
    let ctx = common::block::context();
    let built = get_builder("builtin.mpegtssrt_input")
        .expect("MPEG-TS/SRT Input builder")
        .build("srt_in", &properties, &ctx)
        .expect("MPEG-TS/SRT Input builds");
    drop(built);
    drop(ctx);
    let report = capture.report();

    // The control: without it, a capture that saw nothing would pass.
    assert!(
        report.contains("Destroying srtobject"),
        "the block's SRT element was not seen being destroyed\n{report}"
    );
    assert!(
        !report.contains("Cleaning up SRT"),
        "libsrt was cleaned up when the block was dropped\n{report}"
    );
}
