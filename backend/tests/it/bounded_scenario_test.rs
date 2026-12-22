//! The bounded-scenario helper (`common::bounded`) fails a stuck scenario and
//! names the stage it is stuck in (#1653).

use crate::common::bounded::run_within;

use std::time::Duration;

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
