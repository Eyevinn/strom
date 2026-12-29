//! Diagnostic for #2086: what a `volume` element does around a write to it, for
//! the step test in `audio_mixer_returns_test`.
//!
//! The step that test sometimes finds is the size of the whole change, at a
//! source buffer boundary: one buffer left `volume` at the old value and the
//! next at the target, so the ramp, laid out from the element's position, had
//! ended before the first buffer that took it. This records the position the
//! write read and, for each buffer around it, its stream time, when and at what
//! running time it went into and out of `volume`, and the gain it left with.
//! It does not judge the audio.
//!
//! The probes run on the streaming thread whose timing is under study, so they
//! take no lock of their own and allocate nothing: they write into slots made
//! before the flow starts, and the line is formatted on the test's thread.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

/// The smallest input sample a gain is worked out from.
const MIN_INPUT: f64 = 0.05;

/// The buffers reported: those that reached `volume` this long around a write.
const REPORT_BEFORE_MS: f64 = 50.0;
const REPORT_AFTER_MS: f64 = 100.0;

/// How many buffers are recorded from the start of the flow. Later ones are
/// not.
const SLOTS: usize = 4096;

/// A time or sample index a slot does not have.
const NONE: u64 = u64::MAX;

/// `Slot::left` until the buffer is out, and then whether it is flagged `GAP`.
const NOT_OUT: u64 = 0;
const OUT: u64 = 1;
const OUT_GAP: u64 = 2;

/// One buffer's passage through `volume`. Times are in ns, gains and samples
/// are `f64` bits.
#[derive(Default)]
struct Slot {
    pts: AtomicU64,
    duration: AtomicU64,
    stream_time: AtomicU64,
    /// The sink pad: when, from `Recorder::epoch`, and the running time.
    arrived: AtomicU64,
    arrived_running_time: AtomicU64,
    /// The first and last input sample of at least `MIN_INPUT`, index and
    /// value. Copied, as `volume` may write its output over its input.
    first_index: AtomicU64,
    first_input: AtomicU64,
    last_index: AtomicU64,
    last_input: AtomicU64,
    /// The same buffer on the src pad. Valid once `left` is not `NOT_OUT`.
    left: AtomicU64,
    departed: AtomicU64,
    departed_running_time: AtomicU64,
    first_gain: AtomicU64,
    last_gain: AtomicU64,
}

/// What the probes write and the test reads. The pads of one element are
/// served by one thread at a time, so there is one writer.
struct Recorder {
    epoch: Instant,
    slots: Box<[Slot]>,
    /// The slots whose sink pad half is written.
    count: AtomicU64,
}

impl Recorder {
    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    fn at(&self, nanoseconds: u64) -> Instant {
        self.epoch + Duration::from_nanos(nanoseconds)
    }
}

/// The position and running time of `volume`, read on the test's thread.
#[derive(Clone, Copy)]
pub(crate) struct Reading {
    at: Instant,
    position: Option<gst::ClockTime>,
    running_time: Option<gst::ClockTime>,
}

/// A watched `volume` element.
pub(crate) struct Watch {
    volume: gst::Element,
    recorder: Arc<Recorder>,
}

/// The sample formats read here.
#[derive(Clone, Copy)]
enum Format {
    F32,
    F64,
    S16,
    S32,
}

impl Format {
    fn of(pad: &gst::Pad) -> Option<Format> {
        let caps = pad.current_caps()?;
        match caps.structure(0)?.get::<&str>("format").ok()? {
            "F32LE" => Some(Format::F32),
            "F64LE" => Some(Format::F64),
            "S16LE" => Some(Format::S16),
            "S32LE" => Some(Format::S32),
            _ => None,
        }
    }

    fn width(self) -> usize {
        match self {
            Format::S16 => 2,
            Format::F32 | Format::S32 => 4,
            Format::F64 => 8,
        }
    }

    /// The sample at `index`, all channels interleaved.
    fn sample(self, data: &[u8], index: usize) -> Option<f64> {
        let width = self.width();
        let bytes = data.get(index * width..(index + 1) * width)?;
        Some(match self {
            Format::F32 => f64::from(f32::from_le_bytes(bytes.try_into().ok()?)),
            Format::F64 => f64::from_le_bytes(bytes.try_into().ok()?),
            Format::S16 => f64::from(i16::from_le_bytes(bytes.try_into().ok()?)) / 32768.0,
            Format::S32 => {
                f64::from(i32::from_le_bytes(bytes.try_into().ok()?)) / 2_147_483_648.0
            }
        })
    }
}

fn nanoseconds(time: Option<gst::ClockTime>) -> u64 {
    time.map_or(NONE, |time| time.nseconds())
}

fn clock_time(nanoseconds: u64) -> Option<gst::ClockTime> {
    (nanoseconds != NONE).then(|| gst::ClockTime::from_nseconds(nanoseconds))
}

fn running_time(pad: &gst::Pad) -> u64 {
    nanoseconds(
        pad.parent_element()
            .and_then(|element| element.current_running_time()),
    )
}

/// Fill the sink pad half of the next slot.
fn arrive(recorder: &Recorder, pad: &gst::Pad, buffer: &gst::BufferRef) {
    let count = recorder.count.load(Ordering::Relaxed);
    let Some(slot) = recorder.slots.get(count as usize) else {
        return;
    };
    let stream_time = pad
        .sticky_event::<gst::event::Segment>(0)
        .and_then(|event| {
            event
                .segment()
                .downcast_ref::<gst::ClockTime>()
                .and_then(|segment| segment.to_stream_time(buffer.pts()))
        });
    let mut first = None;
    let mut last = None;
    if let (Some(format), Ok(map)) = (Format::of(pad), buffer.map_readable()) {
        let data = map.as_slice();
        let loud = |index: usize| {
            format
                .sample(data, index)
                .filter(|sample| sample.abs() >= MIN_INPUT)
                .map(|sample| (index, sample))
        };
        let samples = data.len() / format.width();
        first = (0..samples).find_map(loud);
        last = (0..samples).rev().find_map(loud);
    }
    let index = |found: Option<(usize, f64)>| found.map_or(NONE, |(index, _)| index as u64);
    let input = |found: Option<(usize, f64)>| found.map_or(0, |(_, input)| input.to_bits());

    slot.pts.store(nanoseconds(buffer.pts()), Ordering::Relaxed);
    slot.duration
        .store(nanoseconds(buffer.duration()), Ordering::Relaxed);
    slot.stream_time
        .store(nanoseconds(stream_time), Ordering::Relaxed);
    slot.arrived.store(recorder.now(), Ordering::Relaxed);
    slot.arrived_running_time
        .store(running_time(pad), Ordering::Relaxed);
    slot.first_index.store(index(first), Ordering::Relaxed);
    slot.first_input.store(input(first), Ordering::Relaxed);
    slot.last_index.store(index(last), Ordering::Relaxed);
    slot.last_input.store(input(last), Ordering::Relaxed);
    recorder.count.store(count + 1, Ordering::Release);
}

/// Fill the src pad half of the slot of the buffer that arrived last.
fn depart(recorder: &Recorder, pad: &gst::Pad, buffer: &gst::BufferRef) {
    let departed = recorder.now();
    let departed_running_time = running_time(pad);
    let count = recorder.count.load(Ordering::Relaxed) as usize;
    let Some(slot) = count.checked_sub(1).and_then(|i| recorder.slots.get(i)) else {
        return;
    };
    if slot.pts.load(Ordering::Relaxed) != nanoseconds(buffer.pts())
        || slot.left.load(Ordering::Relaxed) != NOT_OUT
    {
        return;
    }
    let format = Format::of(pad);
    let map = buffer.map_readable().ok();
    let gain = |index: &AtomicU64, input: &AtomicU64| {
        let index = index.load(Ordering::Relaxed);
        let input = f64::from_bits(input.load(Ordering::Relaxed));
        let output = match (format, &map) {
            (Some(format), Some(map)) if index != NONE => {
                format.sample(map.as_slice(), index as usize)
            }
            _ => None,
        };
        output.map_or(f64::NAN, |output| output / input).to_bits()
    };
    slot.departed.store(departed, Ordering::Relaxed);
    slot.departed_running_time
        .store(departed_running_time, Ordering::Relaxed);
    slot.first_gain.store(
        gain(&slot.first_index, &slot.first_input),
        Ordering::Relaxed,
    );
    slot.last_gain
        .store(gain(&slot.last_index, &slot.last_input), Ordering::Relaxed);
    let gap = buffer.flags().contains(gst::BufferFlags::GAP);
    slot.left
        .store(if gap { OUT_GAP } else { OUT }, Ordering::Release);
}

/// Record the buffers that go into and out of `volume`, from now on. Probes,
/// because only they run on the streaming thread while a buffer is at the
/// element.
pub(crate) fn watch(volume: &gst::Element) -> Watch {
    let recorder = Arc::new(Recorder {
        epoch: Instant::now(),
        slots: (0..SLOTS).map(|_| Slot::default()).collect(),
        count: AtomicU64::new(0),
    });
    let probe = |name: &str, record: fn(&Recorder, &gst::Pad, &gst::BufferRef)| {
        let recorder = Arc::clone(&recorder);
        volume
            .static_pad(name)
            .expect("volume has a sink and a src pad")
            .add_probe(gst::PadProbeType::BUFFER, move |pad, info| {
                if let Some(gst::PadProbeData::Buffer(ref buffer)) = info.data {
                    record(&recorder, pad, buffer);
                }
                gst::PadProbeReturn::Ok
            });
    };
    probe("sink", arrive);
    probe("src", depart);
    Watch {
        volume: volume.clone(),
        recorder,
    }
}

fn ms(time: Option<gst::ClockTime>) -> String {
    match time {
        Some(time) => format!("{:.2}", time.nseconds() as f64 / 1e6),
        None => "-".to_string(),
    }
}

fn gain(bits: u64) -> String {
    let gain = f64::from_bits(bits);
    if gain.is_nan() {
        "-".to_string()
    } else {
        format!("{gain:.4}")
    }
}

/// Milliseconds from `from` to `to`, negative if `to` is earlier.
fn since(from: Instant, to: Instant) -> f64 {
    let after = to.saturating_duration_since(from);
    let before = from.saturating_duration_since(to);
    (after.as_secs_f64() - before.as_secs_f64()) * 1e3
}

impl Watch {
    /// The element's position and running time now.
    pub(crate) fn read(&self) -> Reading {
        Reading {
            at: Instant::now(),
            position: self.volume.query_position::<gst::ClockTime>(),
            running_time: self.volume.current_running_time(),
        }
    }

    /// Write the one line of a write made between `before` and `after`. Each
    /// buffer is `[pts+duration stream time, in <time>/<running time> out
    /// <time>/<running time> gain first..last]`.
    pub(crate) fn report(&self, what: &str, before: Reading, after: Reading) {
        use std::io::Write;

        let written = before.at;
        let show = |reading: Reading| {
            let at = since(written, reading.at);
            let position = ms(reading.position);
            let running_time = ms(reading.running_time);
            format!("{at:+.3}/{position}/{running_time}")
        };
        let before = show(before);
        let after = show(after);
        let element = self.volume.name();
        let mut line = format!(
            "first ramp position diag: {what} on {element}; times are ms, from the write where \
             signed; before the write (time/position/running time) {before}, after it {after}; \
             buffers"
        );
        let recorder = &self.recorder;
        let count = recorder.count.load(Ordering::Acquire) as usize;
        for slot in recorder.slots.iter().take(count) {
            let load = |value: &AtomicU64| value.load(Ordering::Relaxed);
            let arrived = since(written, recorder.at(load(&slot.arrived)));
            if !(-REPORT_BEFORE_MS..=REPORT_AFTER_MS).contains(&arrived) {
                continue;
            }
            let pts = ms(clock_time(load(&slot.pts)));
            let duration = ms(clock_time(load(&slot.duration)));
            let stream_time = ms(clock_time(load(&slot.stream_time)));
            let running_time = ms(clock_time(load(&slot.arrived_running_time)));
            line += &format!(
                " [{pts}+{duration} stream {stream_time} in {arrived:+.3}/{running_time}"
            );
            let left = slot.left.load(Ordering::Acquire);
            if left == NOT_OUT {
                line += " not out]";
                continue;
            }
            let departed = since(written, recorder.at(load(&slot.departed)));
            let running_time = ms(clock_time(load(&slot.departed_running_time)));
            let first = gain(load(&slot.first_gain));
            let last = gain(load(&slot.last_gain));
            let flag = if left == OUT_GAP { " GAP" } else { "" };
            line += &format!(" out {departed:+.3}/{running_time} gain {first}..{last}{flag}]");
        }
        if count >= SLOTS {
            line += " (slots full, later buffers not recorded)";
        }
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}
