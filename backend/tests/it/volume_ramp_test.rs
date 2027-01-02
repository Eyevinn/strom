//! Integration tests for the `VolumeRampManager`.
//!
//! Each test builds a minimal `audiotestsrc ! volume ! fakesink` pipeline,
//! exercises the manager directly, and asserts on the GObject `volume`
//! property the way a real consumer would observe it.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use strom::gst::volume_ramp::VolumeRampManager;

/// Block until `cond` returns true or `timeout` elapses. Tests pass as fast
/// as the pipeline is ready instead of sleeping a fixed wall-clock.
fn poll_until(cond: impl Fn() -> bool, timeout: Duration, msg: &str) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out after {:?}: {}", timeout, msg);
}

struct TestPipe {
    pipeline: gst::Pipeline,
    volume: gst::Element,
}

impl TestPipe {
    fn new() -> Self {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            // 1ms buffers so the controlled `volume` property is re-synced
            // ~1000 times per second. Larger buffer sizes make mid-fade
            // sampling flaky (the volume property only refreshes per buffer,
            // so an 8 ms sample window can fall entirely inside a 10 ms
            // buffer and miss the ramp).
            .property("samplesperbuffer", 48_i32)
            .build()
            .expect("audiotestsrc");
        let volume = gst::ElementFactory::make("volume").build().expect("volume");
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .expect("fakesink");

        pipeline.add_many([&src, &volume, &sink]).unwrap();
        gst::Element::link_many([&src, &volume, &sink]).unwrap();

        pipeline.set_state(gst::State::Playing).unwrap();

        // Wait until the volume element has a stream-time position — required
        // for the ramp manager to schedule keyframes. Buffers must be flowing.
        poll_until(
            || volume.query_position::<gst::ClockTime>().is_some(),
            Duration::from_secs(3),
            "pipeline never produced a stream-time position",
        );

        TestPipe { pipeline, volume }
    }

    fn vol(&self) -> f64 {
        self.volume.property::<f64>("volume")
    }

    fn mute(&self) -> bool {
        self.volume.property::<bool>("mute")
    }
}

impl Drop for TestPipe {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Sleep just long enough for the volume element to process at least a few
/// buffers (≥ 30ms, given our 10ms-buffer audiotestsrc). Allows the control
/// source's sync_values to update `self->volume` to the latest interpolated
/// keyframe value.
async fn settle(extra_ms: u64) {
    tokio::time::sleep(Duration::from_millis(30 + extra_ms)).await;
}

/// Regression test for the absolute-binding bug. With the default
/// `DirectControlBinding` (non-absolute), a target of 0.5 would map through
/// [min,max]=[0,10] and land at 5.0 — a +14 dB gain. This must never come
/// back.
#[tokio::test(flavor = "multi_thread")]
async fn ramp_target_lands_in_property_domain_not_normalized() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.5, 50));
    settle(80).await;

    let actual = p.vol();
    assert!(
        (actual - 0.5).abs() < 0.05,
        "expected ~0.5, got {} (ABSOLUTE-BINDING REGRESSION if much higher)",
        actual
    );
    assert!(
        actual <= 1.5,
        "volume {} > 1.5 — non-absolute binding regression (+14 dB+)",
        actual
    );
}

/// Mid-ramp updates: a second ramp starting before the first finishes should
/// pick up the interpolated value, not snap back to the original property
/// value. Verified by the start value logged in the second ramp.
#[tokio::test(flavor = "multi_thread")]
async fn mid_ramp_update_continues_smoothly() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.0, 100));
    // Halfway through the first ramp (volume should be ~0.5), which starts
    // 50 ms late.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.7, 100));
    // Wait for the second ramp to settle.
    settle(150).await;

    let actual = p.vol();
    assert!(
        (actual - 0.7).abs() < 0.05,
        "expected ~0.7 after second ramp, got {}",
        actual
    );
}

/// Mute then unmute restores the pre-mute volume.
#[tokio::test(flavor = "multi_thread")]
async fn mute_then_unmute_restores_volume() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    // Set a non-default volume first.
    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.4, 50));
    settle(80).await;
    assert!((p.vol() - 0.4).abs() < 0.05, "setup volume not at 0.4");

    // Mute — anti-click ramps to 0, then mute=true scheduled.
    assert!(mgr.apply_mute(&p.volume, "v", true, 10));
    settle(50).await; // 10ms ramp + 5ms grace + slack for the tokio task
    assert!(
        p.mute(),
        "mute property should be true after apply_mute(true)"
    );
    assert!(
        p.vol() < 0.05,
        "volume should be ~0 while muted, got {}",
        p.vol()
    );

    // Unmute — should restore to 0.4.
    assert!(mgr.apply_mute(&p.volume, "v", false, 10));
    settle(100).await; // the fade-in starts 50 ms after the unmute
    assert!(!p.mute(), "mute should be false");
    assert!(
        (p.vol() - 0.4).abs() < 0.05,
        "expected ~0.4 after unmute, got {}",
        p.vol()
    );
}

/// P0 regression: when the user changes volume during mute, unmute must
/// still produce a real fade-in from 0, not jump straight to the (mid-mute)
/// target value.
#[tokio::test(flavor = "multi_thread")]
async fn unmute_after_mid_mute_fader_change_fades_in_from_zero() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    // Initial volume.
    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.6, 50));
    settle(80).await;

    // Mute.
    assert!(mgr.apply_mute(&p.volume, "v", true, 10));
    settle(50).await;
    assert!(p.mute());

    // Change "fader" while muted — pre_mute_volumes should be updated to
    // this new target so unmute restores to 0.3, not 0.6.
    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.3, 50));
    settle(80).await;
    assert!(p.mute(), "still muted (audio silent regardless of cs)");

    // Unmute — must fade *up from 0* to 0.3. The fade is long relative to
    // the sample below because Windows timers have ~15 ms granularity: a
    // short fade can finish inside a single overshooting sleep, which reads
    // back as "no fade" and fails a correct implementation.
    assert!(mgr.apply_mute(&p.volume, "v", false, 200));

    // Sample mid-fade. The curve is dB-linear, so a fade-in from silence
    // does not reach 0.25 until ~97% along - the assertion holds anywhere in
    // the first 190 ms. If the fix is missing, unmute steps straight to 0.3
    // with no fade at all.
    tokio::time::sleep(Duration::from_millis(40)).await;
    let mid = p.vol();
    assert!(
        mid < 0.25,
        "unmute did NOT fade in (P0 regression): volume={} at +40ms of a 200ms fade (expected <0.25)",
        mid
    );

    // Settled value lands at the new pre-mute target.
    settle(220).await;
    assert!(
        (p.vol() - 0.3).abs() < 0.05,
        "expected ~0.3 after fade-in, got {}",
        p.vol()
    );
}

/// Long ramp should follow a dB-linear curve. Sample at 1/4, 1/2, 3/4 along
/// a 1.0 → 0.001 ramp and assert each waypoint is closer to dB-linear than
/// to amplitude-linear.
///
/// Linear-amp would produce: 0.75, 0.5, 0.25 at the quarters.
/// dB-linear (60 dB span over 1s) produces: ~0.18, ~0.032, ~0.0056.
#[tokio::test(flavor = "multi_thread")]
async fn long_ramp_is_db_linear_not_amp_linear() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    // Start at full, fade to near-silence over 1000ms.
    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.001, 1000));

    // Sample at ~250ms.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let q1 = p.vol();
    // dB-linear at 25%: 10^((-60 * 0.25)/20) ≈ 0.178. Linear-amp would be 0.75.
    assert!(
        q1 < 0.45,
        "at 25%: expected dB-linear (~0.18), got {} — linear-amp regression?",
        q1
    );

    // Sample at ~500ms.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let q2 = p.vol();
    assert!(
        q2 < 0.20,
        "at 50%: expected dB-linear (~0.032), got {} — linear-amp regression?",
        q2
    );

    // Settle.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        p.vol() < 0.01,
        "expected near-silence at end, got {}",
        p.vol()
    );
}

/// Ramp on a non-running pipeline (no stream-time position) returns false
/// so the caller can fall back to a direct property set. This is the path
/// taken during initial pipeline construction.
#[tokio::test(flavor = "multi_thread")]
async fn ramp_returns_false_when_no_stream_time() {
    gst::init().unwrap();
    let volume = gst::ElementFactory::make("volume").build().unwrap();
    // Element exists but is not in any pipeline → query_position is None.

    let mgr = VolumeRampManager::new();
    let ok = mgr.apply_volume_ramp(&volume, "v", 0.5, 50);
    assert!(!ok, "expected false when no stream-time available");
}

/// `clear()` drops cached control sources. The bindings remain attached to
/// the elements until those elements are dropped — that's by design; the
/// pipeline owns its elements and tears them down on Null. We verify the
/// cache is empty after clear, and that subsequent ramps re-attach cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn clear_drops_cache_and_subsequent_ramps_work() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.7, 50));
    settle(80).await;

    mgr.clear();

    // A new ramp on the same element id should still work — the manager
    // re-attaches a fresh control source. (The existing binding from before
    // clear() is still on the element, but we just keep going.)
    assert!(mgr.apply_volume_ramp(&p.volume, "v", 0.2, 50));
    settle(80).await;

    let v = p.vol();
    assert!(
        (v - 0.2).abs() < 0.1,
        "ramp after clear() did not reach target: got {}",
        v
    );
}

/// Long mute fades honor the caller-supplied ramp_ms instead of the legacy
/// hardcoded 10 ms anti-click. A 200 ms mute should still have the volume
/// well above zero at +50 ms (the old behavior would have hit zero in ~10 ms).
#[tokio::test(flavor = "multi_thread")]
async fn long_mute_ramp_takes_full_duration() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    assert!(mgr.apply_volume_ramp(&p.volume, "v", 1.0, 50));
    settle(80).await;

    // Long fade-out before mute.
    let muting = Instant::now();
    assert!(mgr.apply_mute(&p.volume, "v", true, 200));

    // ~50 ms in: well below 1.0 (fade is dB-linear) but not yet silent.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mid = p.vol();
    assert!(
        !p.mute(),
        "mute=true must not land before the fade-out has finished"
    );
    assert!(
        mid > 0.01,
        "at +50 ms of a 200 ms fade, volume must still be audible (got {})",
        mid
    );

    // mute=true lands once the element has processed the fade, which since
    // #2179 starts 10 ms (the mute lead) late, and a busy machine is later
    // still. So wait for it rather than look at one instant: looking at
    // +230 ms left 15 ms of margin and failed on Windows (#2191).
    let fade = Duration::from_millis(200);
    let mute_lead = Duration::from_millis(10);
    let slow_runner_margin = Duration::from_secs(2);
    let limit = fade + mute_lead + slow_runner_margin;
    loop {
        let muted = p.mute();
        let elapsed = muting.elapsed();
        if muted {
            assert!(
                elapsed >= fade,
                "mute=true landed after {elapsed:?}, before the 200 ms fade could have finished"
            );
            break;
        }
        assert!(
            elapsed < limit,
            "mute=true had not landed {elapsed:?} after a 200 ms mute (#2191)"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Cancel-guard: a mid-fade unmute must cancel the pending `mute=true`
/// toggle scheduled by the long fade-out, otherwise that toggle would land
/// after the unmute and silently kill the route.
#[tokio::test(flavor = "multi_thread")]
async fn unmute_during_long_mute_fade_cancels_pending_toggle() {
    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();

    assert!(mgr.apply_volume_ramp(&p.volume, "v", 1.0, 50));
    settle(80).await;

    // Start a long fade-out — schedules mute=true at +200 ms.
    assert!(mgr.apply_mute(&p.volume, "v", true, 200));

    // Unmute well before the scheduled mute=true would fire.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(mgr.apply_mute(&p.volume, "v", false, 50));

    // Wait past the original 200 ms+grace window. The previously-scheduled
    // mute=true must have observed the bumped generation and bailed out.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        !p.mute(),
        "stale scheduled mute=true must be cancelled by an intervening unmute"
    );
}

/// A running `audiotestsrc ! volume ! fakesink` whose streaming thread can be
/// held in front of `volume`, as a busy machine holds it.
struct HeldPipe {
    /// Before `pipe`, so that dropping it lets a held thread go before the
    /// pipeline is stopped.
    release: mpsc::Sender<()>,
    pipe: TestPipe,
    /// Set to hold the next buffer.
    hold: Arc<AtomicBool>,
    /// A buffer is being held.
    held: mpsc::Receiver<()>,
    /// The held buffer as it left `volume`: its GAP flag and largest sample.
    out: mpsc::Receiver<(bool, f32)>,
}

impl HeldPipe {
    fn new() -> Self {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("audiotestsrc")
            .property("is-live", true)
            .property("samplesperbuffer", 480_i32)
            .build()
            .expect("audiotestsrc");
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .field("rate", 48_000_i32)
                    .field("channels", 1_i32)
                    .build(),
            )
            .build()
            .expect("capsfilter");
        let volume = gst::ElementFactory::make("volume").build().expect("volume");
        let sink = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
            .expect("fakesink");
        pipeline.add_many([&src, &caps, &volume, &sink]).unwrap();
        gst::Element::link_many([&src, &caps, &volume, &sink]).unwrap();

        let hold = Arc::new(AtomicBool::new(false));
        let holding = Arc::new(AtomicBool::new(false));
        let (held_tx, held) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let (out_tx, out) = mpsc::channel();

        let armed = Arc::clone(&hold);
        let marked = Arc::clone(&holding);
        let release_rx = Mutex::new(release_rx);
        volume
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                if armed.swap(false, Ordering::SeqCst) {
                    marked.store(true, Ordering::SeqCst);
                    let _ = held_tx.send(());
                    let _ = release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10));
                }
                gst::PadProbeReturn::Ok
            });
        volume
            .static_pad("src")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data else {
                    return gst::PadProbeReturn::Ok;
                };
                if holding.swap(false, Ordering::SeqCst) {
                    let map = buffer.map_readable().expect("map the held buffer");
                    let peak = map
                        .as_slice()
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|bytes| f32::from_le_bytes(*bytes).abs())
                        .fold(0.0, f32::max);
                    let gap = buffer.flags().contains(gst::BufferFlags::GAP);
                    let _ = out_tx.send((gap, peak));
                }
                gst::PadProbeReturn::Ok
            });

        pipeline.set_state(gst::State::Playing).unwrap();
        poll_until(
            || volume.query_position::<gst::ClockTime>().is_some(),
            Duration::from_secs(3),
            "pipeline never produced a stream-time position",
        );

        HeldPipe {
            release,
            pipe: TestPipe { pipeline, volume },
            hold,
            held,
            out,
        }
    }

    fn hold_next_buffer(&self) {
        self.hold.store(true, Ordering::SeqCst);
        self.held
            .recv_timeout(Duration::from_secs(5))
            .expect("no buffer reached volume");
    }
}

/// `mute=true` waits until the element has processed the fade-out, however late
/// that is (#2015). Timed by the wall clock it silenced the whole of a late
/// buffer of the fade, which is a step in the audio.
#[tokio::test(flavor = "multi_thread")]
async fn mute_waits_for_a_late_fade_out() {
    let p = HeldPipe::new();
    let mgr = VolumeRampManager::new();

    p.hold_next_buffer();
    assert!(mgr.apply_mute(&p.pipe.volume, "v", true, 30));
    // Well past the 30 ms fade in wall-clock time, with none of it processed.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let muted_early = p.pipe.mute();
    p.release.send(()).expect("release the buffer");

    let (gap, peak) = p
        .out
        .recv_timeout(Duration::from_secs(5))
        .expect("the held buffer never left volume");
    assert!(
        !gap && peak > 0.3,
        "the first buffer of the fade came out silent: GAP {gap}, peak {peak}"
    );
    assert!(
        !muted_early,
        "mute=true was set before the fade was processed"
    );
    poll_until(
        || p.pipe.mute(),
        Duration::from_secs(3),
        "mute=true never landed after the fade was processed",
    );
}

/// An element that processes nothing still ends up muted.
#[tokio::test(flavor = "multi_thread")]
async fn mute_lands_on_a_stalled_element() {
    let p = HeldPipe::new();
    let mgr = VolumeRampManager::new();

    p.hold_next_buffer();
    assert!(mgr.apply_mute(&p.pipe.volume, "v", true, 30));
    poll_until(
        || p.pipe.mute(),
        Duration::from_secs(5),
        "mute=true never landed on a stalled element",
    );
    p.release.send(()).expect("release the buffer");
}

/// A measurement, not a guard: the CPU time of the thread that mutes and runs
/// the pending `mute=true` toggles. The streaming threads are not counted.
#[cfg(target_os = "linux")]
#[test]
fn cpu_time_of_mute_is_reported() {
    use std::io::Write;

    const CYCLES: u64 = 50;

    let p = TestPipe::new();
    let mgr = VolumeRampManager::new();
    // One thread, so that the spawned toggles run on the one measured.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    // The first field is the time this thread has run, in nanoseconds.
    let on_cpu = || -> Option<u64> {
        let stat = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
        stat.split_whitespace().next()?.parse().ok()
    };
    let before = on_cpu();
    runtime.block_on(async {
        for _ in 0..CYCLES {
            assert!(mgr.apply_mute(&p.volume, "v", true, 30));
            tokio::time::sleep(Duration::from_millis(60)).await;
            assert!(mgr.apply_mute(&p.volume, "v", false, 30));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let used = before.zip(on_cpu()).map(|(a, b)| b.saturating_sub(a));
    let _ = writeln!(
        std::io::stderr(),
        "mute CPU, {CYCLES} mute and unmute pairs: {:?} us each pair",
        used.map(|ns| ns / CYCLES / 1000)
    );
}

/// `is_volume_element` correctly distinguishes the volume element from
/// other audio elements that happen to expose a `volume` property.
#[tokio::test(flavor = "multi_thread")]
async fn is_volume_element_only_matches_volume_factory() {
    gst::init().unwrap();
    let volume = gst::ElementFactory::make("volume").build().unwrap();
    let testsrc = gst::ElementFactory::make("audiotestsrc").build().unwrap();
    assert!(VolumeRampManager::is_volume_element(&volume));
    assert!(
        !VolumeRampManager::is_volume_element(&testsrc),
        "audiotestsrc has a volume property but is not the volume element"
    );
}
