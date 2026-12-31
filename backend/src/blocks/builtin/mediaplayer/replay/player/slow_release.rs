//! Tests only: a stand-in for pictures that are slow to free, as many pictures
//! in device memory are (#1865). Every picture read for a transition of the
//! player named takes a set time to free, or every picture its lanes decode.

use gstreamer as gst;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

type Players = Mutex<Vec<(&'static str, Arc<Freed>)>>;

/// Stands for a context of the whole process, such as a device's: the frees
/// of the shared mode go through it one at a time, whichever thread makes
/// them. Only these tests have it.
static DEVICE: Mutex<()> = Mutex::new(());

fn device() -> MutexGuard<'static, ()> {
    DEVICE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Players whose pictures read for a transition are slow.
static SLOW: Players = Mutex::new(Vec::new());
/// Players whose decoded pictures are slow.
static SLOW_DECODED: Players = Mutex::new(Vec::new());

/// The players whose reads for a transition waited for room, once a wait.
static WAITS: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub(super) fn note_wait(block_id: &str) {
    let mut waits = WAITS.lock().unwrap_or_else(|p| p.into_inner());
    waits.push(block_id.to_string());
}

/// How often the player of block `block_id` has waited, in this process.
pub fn waits(block_id: &str) -> usize {
    let waits = WAITS.lock().unwrap_or_else(|p| p.into_inner());
    waits.iter().filter(|id| *id == block_id).count()
}

/// The pictures of one player that have been freed.
pub struct Freed {
    delay: Duration,
    /// Frees hold [`DEVICE`].
    shared: bool,
    all: AtomicUsize,
    on_tick: AtomicUsize,
}

impl Freed {
    /// All of them, and those freed on an output tick thread.
    pub fn counts(&self) -> (usize, usize) {
        (
            self.all.load(Ordering::SeqCst),
            self.on_tick.load(Ordering::SeqCst),
        )
    }
}

/// Make the pictures of the player of block `block_id` take `delay` to free.
/// The id is the test's own: it holds for the rest of the process.
pub fn slow(block_id: &'static str, delay: Duration) -> Arc<Freed> {
    register(&SLOW, block_id, delay, false)
}

/// The same for the pictures the lanes of that player decode.
pub fn slow_decoded(block_id: &'static str, delay: Duration) -> Arc<Freed> {
    register(&SLOW_DECODED, block_id, delay, false)
}

/// [`slow`] and [`slow_decoded`] through one lock of the process: the counts
/// of the transitions' pictures, and of the decoded ones.
pub fn slow_shared(
    block_id: &'static str,
    delay: Duration,
    decoded_delay: Duration,
) -> (Arc<Freed>, Arc<Freed>) {
    (
        register(&SLOW, block_id, delay, true),
        register(&SLOW_DECODED, block_id, decoded_delay, true),
    )
}

fn register(
    players: &Players,
    block_id: &'static str,
    delay: Duration,
    shared: bool,
) -> Arc<Freed> {
    let freed = Arc::new(Freed {
        delay,
        shared,
        all: AtomicUsize::new(0),
        on_tick: AtomicUsize::new(0),
    });
    let mut slow = players.lock().unwrap_or_else(|p| p.into_inner());
    slow.push((block_id, Arc::clone(&freed)));
    freed
}

/// The memory that goes with one picture.
struct Slow([u8; 1], Arc<Freed>);

impl AsRef<[u8]> for Slow {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Slow {
    fn drop(&mut self) {
        {
            let _device = self.1.shared.then(device);
            std::thread::sleep(self.1.delay);
        }
        let thread = std::thread::current();
        if thread.name().is_some_and(|n| n.starts_with("replay-tick-")) {
            self.1.on_tick.fetch_add(1, Ordering::SeqCst);
        }
        self.1.all.fetch_add(1, Ordering::SeqCst);
    }
}

/// Give each of a transition's `pictures` such memory, when `block_id` is one
/// asked for.
pub(super) fn apply<'a>(block_id: &str, pictures: impl Iterator<Item = &'a mut gst::Buffer>) {
    mark(&SLOW, block_id, pictures);
}

/// The same for decoded pictures.
pub(super) fn apply_decoded<'a>(
    block_id: &str,
    pictures: impl Iterator<Item = &'a mut gst::Buffer>,
) {
    mark(&SLOW_DECODED, block_id, pictures);
}

fn mark<'a>(
    players: &Players,
    block_id: &str,
    pictures: impl Iterator<Item = &'a mut gst::Buffer>,
) {
    let freed = players
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(id, _)| *id == block_id)
        .map(|(_, f)| Arc::clone(f));
    let Some(freed) = freed else {
        return;
    };
    for picture in pictures {
        let parent = gst::Buffer::from_slice(Slow([0], Arc::clone(&freed)));
        gst::ParentBufferMeta::add(picture.make_mut(), &parent);
    }
}
