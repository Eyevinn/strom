//! The bounded-scenario helper (`common::bounded`) fails a stuck scenario and
//! names the stage it is stuck in (#1653), with the state of every element of
//! its pipeline when asked to (#1523).

use crate::common::bounded::{pipeline_report, run_within};

use std::time::Duration;

use gstreamer as gst;
use gstreamer::prelude::*;

#[test]
#[should_panic(expected = "still in stage \"blocking past the bound\"")]
fn a_scenario_stuck_past_its_bound_fails_naming_the_stage() {
    run_within(Duration::from_secs(2), |progress| {
        progress.at("blocking past the bound");
        // Stands in for a call that never returns. It does return in the end,
        // so a helper without a bound fails this test instead of hanging it.
        std::thread::sleep(Duration::from_secs(10));
    });
}

#[test]
fn a_stuck_scenario_reports_the_elements_inside_the_bins_of_its_pipeline() {
    gst::init().unwrap();
    let failure = std::panic::catch_unwind(|| {
        run_within(Duration::from_secs(2), |progress| {
            let pipeline = gst::Pipeline::new();
            let bin = gst::Bin::with_name("inner_bin");
            let element = gst::ElementFactory::make("identity")
                .name("inner_identity")
                .build()
                .expect("identity");
            bin.add(&element).unwrap();
            pipeline.add(&bin).unwrap();
            progress.on_timeout(pipeline_report(&pipeline));
            std::thread::sleep(Duration::from_secs(10));
        });
    })
    .expect_err("the scenario is stuck past its bound");
    let message = failure
        .downcast_ref::<String>()
        .expect("a formatted panic message");
    assert!(
        message.contains("inner_identity [identity]: current Null, pending VoidPending"),
        "{message}"
    );
}
