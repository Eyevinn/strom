//! The gate in front of each input: an input that nothing shows is not
//! processed.
//!
//! An input is *shown* when it is on `program`, on `preview` (`buses` = 2) or a
//! tile of the current strip set. With one strip set that is the first
//! `strip_inputs` inputs; with more sets it is the inputs of `strip_set`. A
//! hidden input's video buffers are dropped by a BUFFER probe on the sink pad of
//! `input_<i>`, in front of the download and converter (`cpu`) or the upload
//! (`gpu`), so a hidden input costs a queue and a probe and no more. Events
//! (stream-start, caps, segment, EOS, flush) are not touched: a caps change on a
//! hidden input is handled when it happens, not at the moment of a cut.
//!
//! The probe is a BUFFER probe, not a `valve`: on GStreamer 1.22 a closed
//! `valve` (`drop-mode` `forward-sticky-events`) also drops flush events and
//! refuses serialized queries.
//!
//! The probe reads one `AtomicBool` and nothing else: no lock, no allocation,
//! no formatting, and it holds no GStreamer object (the closure owns an
//! `Arc<InputGates>` and an index). The state is per block instance: one
//! [`InputGates`] is shared by the block's selectors and its strip mixer, which
//! is how the live path (`set_program`, `set_strip_set`) finds it.
//!
//! A cut applies in two steps, so a gate is open before anything switches to its
//! input and shut only when nothing uses the input any more:
//! [`InputGates::open_for`] opens what the new state shows (on top of what the
//! old state showed), the selectors switch, [`InputGates::commit`] shuts the
//! rest.
//!
//! Cuts can overlap (two calls of the live path at once). A change that is
//! opened and not yet committed is *pending*: `commit` of another change keeps
//! open what a pending change shows, because that change's selector may already
//! point at it. Without that, the commit of cut A would shut the gate cut B had
//! just opened, and B's input would show no frames until B committed.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Marks "no input" for a bus the block does not have.
const NONE: usize = usize::MAX;

/// One live change of what is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Program(usize),
    Preview(usize),
    StripSet(usize),
}

pub struct InputGates {
    open: Vec<AtomicBool>,
    num_inputs: usize,
    strip_inputs: usize,
    sets: usize,
    program: AtomicUsize,
    preview: AtomicUsize,
    strip_set: AtomicUsize,
    /// The changes that are opened and not yet committed. Also serializes live
    /// changes; the probe never takes it.
    changes: Mutex<Vec<Change>>,
    /// Held for the whole of one live cut (see [`InputGates::cut`]).
    cut_lock: Mutex<()>,
}

impl InputGates {
    /// The gates of a block as it is built. `preview` is `None` with one bus.
    pub fn new(
        num_inputs: usize,
        strip_inputs: usize,
        sets: usize,
        program: usize,
        preview: Option<usize>,
        strip_set: usize,
    ) -> Arc<Self> {
        let gates = Arc::new(InputGates {
            open: (0..num_inputs).map(|_| AtomicBool::new(false)).collect(),
            num_inputs,
            strip_inputs: strip_inputs.max(1),
            sets: sets.max(1),
            program: AtomicUsize::new(program),
            preview: AtomicUsize::new(preview.unwrap_or(NONE)),
            strip_set: AtomicUsize::new(strip_set),
            changes: Mutex::new(Vec::new()),
            cut_lock: Mutex::new(()),
        });
        gates.apply(gates.state(None), false);
        gates
    }

    /// Whether input `i` is shown with program, preview and strip set as given.
    fn shown(&self, i: usize, (program, preview, set): (usize, usize, usize)) -> bool {
        if i == program || i == preview {
            return true;
        }
        if self.sets <= 1 {
            i < self.strip_inputs
        } else {
            i / self.strip_inputs == set && i < self.sets * self.strip_inputs
        }
    }

    /// The current state, with `change` applied when given.
    fn state(&self, change: Option<Change>) -> (usize, usize, usize) {
        let mut s = (
            self.program.load(Ordering::Relaxed),
            self.preview.load(Ordering::Relaxed),
            self.strip_set.load(Ordering::Relaxed),
        );
        match change {
            Some(Change::Program(v)) => s.0 = v,
            Some(Change::Preview(v)) => s.1 = v,
            Some(Change::StripSet(v)) => s.2 = v,
            None => {}
        }
        s
    }

    /// Set every gate to the state `s` shows; with `only_open` a gate that
    /// `s` shows is opened and no gate is shut.
    fn apply(&self, s: (usize, usize, usize), only_open: bool) {
        for i in 0..self.num_inputs {
            if self.shown(i, s) {
                self.open[i].store(true, Ordering::Relaxed);
            } else if !only_open {
                self.open[i].store(false, Ordering::Relaxed);
            }
        }
    }

    /// Step one of a cut: open the gates of what `change` will show. Nothing
    /// is shut yet. Call it before the selector switches, and call
    /// [`InputGates::commit`] with the same change afterwards.
    pub fn open_for(&self, change: Change) {
        let mut pending = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        self.apply(self.state(Some(change)), true);
        pending.push(change);
    }

    /// Step two of a cut: record `change` and shut the gates of the inputs no
    /// bus and no tile uses any more, and no other pending change will show.
    /// Call it after the selector switched.
    pub fn commit(&self, change: Change) {
        let mut pending = self.changes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = pending.iter().position(|p| *p == change) {
            pending.remove(at);
        }
        match change {
            Change::Program(v) => self.program.store(v, Ordering::Relaxed),
            Change::Preview(v) => self.preview.store(v, Ordering::Relaxed),
            Change::StripSet(v) => self.strip_set.store(v, Ordering::Relaxed),
        }
        // Each gate is written once, with its final value: a gate that a
        // pending change shows is never shut and reopened, as the probe on the
        // streaming thread would drop a frame in between.
        let now = self.state(None);
        for i in 0..self.num_inputs {
            let open =
                self.shown(i, now) || pending.iter().any(|p| self.shown(i, self.state(Some(*p))));
            self.open[i].store(open, Ordering::Relaxed);
        }
    }

    /// One whole live cut: [`open_for`](Self::open_for), `apply` (the selector
    /// switches), [`commit`](Self::commit), with no other cut of the block
    /// between them. `apply` must not call `cut`.
    ///
    /// Pending changes alone keep every gate a selector may point at open, but
    /// not the order: with two cuts on one bus, A and B can open, B's selector
    /// switch can run before A's, and the commits can run in the other order,
    /// so the bus ends on A's input while the state says B and A's gate is shut
    /// (#1566). One cut at a time makes the selector's last switch and the last
    /// commit the same cut. The lock is never taken by the probe.
    pub fn cut<R>(&self, change: Change, apply: impl FnOnce() -> R) -> R {
        let _one_at_a_time = self.cut_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.open_for(change);
        let r = apply();
        self.commit(change);
        r
    }

    /// Whether input `i`'s gate is open (for tests).
    #[cfg(test)]
    pub fn is_open(&self, i: usize) -> bool {
        self.open
            .get(i)
            .map(|g| g.load(Ordering::Relaxed))
            .unwrap_or(false)
    }

    /// Watch `pad` (the sink pad of input `i`'s `input_<i>`) and drop its
    /// buffers while the gate is shut.
    ///
    /// Per buffer, so: one relaxed atomic load, nothing else. Reason for a
    /// BUFFER probe: a hidden input must not reach the download and the
    /// converter, and `valve` is not safe on 1.22 (see the module header).
    pub fn install(self: &Arc<Self>, pad: &gst::Pad, i: usize) {
        let gates = Arc::clone(self);
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, _| {
                if gates.open[i].load(Ordering::Relaxed) {
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            },
        );
    }
}

/// Quark under which an element of the block keeps the block's gates.
const GATES: &str = "strom-strip-switcher-gates";

/// Let `element` (a selector or the strip mixer) find the block's gates.
pub fn attach(element: &gst::Element, gates: &Arc<InputGates>) {
    // SAFETY: the key is only ever used with `Arc<InputGates>` (see `of`).
    unsafe { element.set_data(GATES, Arc::clone(gates)) }
}

/// The gates of the block `element` belongs to, if `attach` was called on it.
pub fn of(element: &gst::Element) -> Option<Arc<InputGates>> {
    // SAFETY: only `attach` stores under this key, always an `Arc<InputGates>`.
    unsafe {
        element
            .data::<Arc<InputGates>>(GATES)
            .map(|p| Arc::clone(p.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_set(g: &InputGates) -> Vec<usize> {
        (0..g.num_inputs).filter(|i| g.is_open(*i)).collect()
    }

    #[test]
    fn one_set_shows_the_strip_inputs_and_the_buses() {
        let g = InputGates::new(8, 3, 1, 0, None, 0);
        assert_eq!(open_set(&g), [0, 1, 2]);
        let g = InputGates::new(8, 3, 1, 5, Some(7), 0);
        assert_eq!(open_set(&g), [0, 1, 2, 5, 7]);
    }

    #[test]
    fn several_sets_show_the_current_set() {
        let g = InputGates::new(8, 2, 3, 7, None, 1);
        assert_eq!(open_set(&g), [2, 3, 7]);
        // Input 6 and 7 are after the last set (3 sets of 2 = 6 inputs).
        let g = InputGates::new(8, 2, 3, 0, Some(6), 2);
        assert_eq!(open_set(&g), [0, 4, 5, 6]);
    }

    #[test]
    fn a_cut_opens_before_it_closes() {
        let g = InputGates::new(6, 2, 1, 0, Some(1), 0);
        assert_eq!(open_set(&g), [0, 1]);
        g.open_for(Change::Program(4));
        // Nothing shut yet, the new one open.
        assert_eq!(open_set(&g), [0, 1, 4]);
        g.commit(Change::Program(4));
        assert_eq!(open_set(&g), [0, 1, 4]);
        g.open_for(Change::Program(5));
        assert!(g.is_open(4) && g.is_open(5));
        g.commit(Change::Program(5));
        assert_eq!(open_set(&g), [0, 1, 5]);
    }

    /// Two cuts that overlap: the commit of A must not shut what B has opened
    /// and not yet committed (#1333). Fails if `commit` recomputes from the
    /// stored state alone.
    #[test]
    fn a_commit_keeps_open_what_another_pending_cut_opened() {
        let g = InputGates::new(6, 2, 1, 0, Some(1), 0);
        g.open_for(Change::Program(4));
        g.open_for(Change::Program(5));
        g.commit(Change::Program(4));
        assert!(g.is_open(5), "B's gate was shut by A's commit");
        assert!(g.is_open(4), "A's input is on program");
        g.commit(Change::Program(5));
        assert_eq!(open_set(&g), [0, 1, 5]);
    }

    /// Two threads cut one bus at once, 200 pairs, to two different inputs. The
    /// "selector" is an atomic the cut sets; after each pair the input it
    /// holds must be the one the gates report as program, and its gate open.
    /// `cut` must not let two cuts overlap: the apply step of one that runs
    /// inside the other's is the race (#1566).
    #[test]
    fn two_cuts_at_once_on_one_bus_leave_the_selected_input_open() {
        for round in 0..200 {
            let g = InputGates::new(6, 2, 1, 0, Some(1), 0);
            let selector = AtomicUsize::new(0);
            let inside = AtomicBool::new(false);
            let overlapped = AtomicBool::new(false);
            let barrier = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                for input in [4usize, 5] {
                    let (g, selector, inside, overlapped, barrier) =
                        (&g, &selector, &inside, &overlapped, &barrier);
                    s.spawn(move || {
                        barrier.wait();
                        g.cut(Change::Program(input), || {
                            if inside.swap(true, Ordering::SeqCst) {
                                overlapped.store(true, Ordering::SeqCst);
                            }
                            // Widen the window in which the other cut could
                            // run if it were let in.
                            for _ in 0..(round % 5) {
                                std::thread::yield_now();
                            }
                            selector.store(input, Ordering::SeqCst);
                            inside.store(false, Ordering::SeqCst);
                        });
                    });
                }
            });
            assert!(!overlapped.load(Ordering::SeqCst), "cuts overlapped");
            let on_air = selector.load(Ordering::SeqCst);
            assert_eq!(g.state(None).0, on_air, "state names another input");
            assert!(g.is_open(on_air), "round {}: program has no frames", round);
            assert_eq!(open_set(&g).len(), 3, "0 and 1 (strip) and {}", on_air);
        }
    }

    /// Two cuts at once must not run their `apply` steps at the same time. Each
    /// `apply` waits until both threads have started, then stays inside for
    /// 50 ms. Without `cut_lock` the second thread is inside `apply` during
    /// that wait every time, so `overlapped` is set; with it the second waits
    /// for the lock (#1566).
    #[test]
    fn two_cuts_never_run_their_apply_steps_at_the_same_time() {
        use std::time::{Duration, Instant};
        let g = InputGates::new(6, 2, 1, 0, Some(1), 0);
        let started = AtomicUsize::new(0);
        let inside = AtomicUsize::new(0);
        let overlapped = AtomicBool::new(false);
        std::thread::scope(|s| {
            for input in [4usize, 5] {
                let (g, started, inside, overlapped) = (&g, &started, &inside, &overlapped);
                s.spawn(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    g.cut(Change::Program(input), || {
                        if inside.fetch_add(1, Ordering::SeqCst) != 0 {
                            overlapped.store(true, Ordering::SeqCst);
                        }
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while started.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        std::thread::sleep(Duration::from_millis(50));
                        inside.fetch_sub(1, Ordering::SeqCst);
                    });
                });
            }
        });
        assert!(
            !overlapped.load(Ordering::SeqCst),
            "a second cut ran its apply step inside the first one's"
        );
    }

    /// The bad order driven through `cut` itself: A's `apply` blocks, B calls
    /// `cut`, and B's `apply` must not have run 50 ms later. Without
    /// `cut_lock` B's `apply` runs at once and the assert fails (#1566).
    #[test]
    fn a_cut_waits_while_another_is_inside_its_apply() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};
        let g = InputGates::new(6, 2, 1, 0, Some(1), 0);
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let b_started = AtomicBool::new(false);
        let b_ran = AtomicBool::new(false);
        std::thread::scope(|s| {
            let g = &g;
            s.spawn(move || {
                g.cut(Change::Program(4), || {
                    entered_tx.send(()).unwrap();
                    release_rx
                        .recv_timeout(Duration::from_secs(5))
                        .expect("cut A was never released");
                });
            });
            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("cut A never reached its apply step");
            let (b_started, b_ran) = (&b_started, &b_ran);
            s.spawn(move || {
                b_started.store(true, Ordering::SeqCst);
                g.cut(Change::Program(5), || b_ran.store(true, Ordering::SeqCst));
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while !b_started.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(50));
            let ran_early = b_ran.load(Ordering::SeqCst);
            // Release A whatever the verdict, so the scope can end.
            release_tx.send(()).unwrap();
            assert!(
                !ran_early,
                "cut B ran its apply step while cut A was inside its own"
            );
        });
        assert!(b_ran.load(Ordering::SeqCst), "cut B never ran");
    }

    #[test]
    fn overlapping_cuts_on_different_buses_and_the_strip_settle() {
        let g = InputGates::new(8, 2, 3, 0, Some(1), 0);
        g.open_for(Change::Preview(7));
        g.open_for(Change::StripSet(2));
        g.commit(Change::Preview(7));
        // Set 2 (inputs 4 and 5) is pending: still open; set 0 is still shown.
        assert_eq!(open_set(&g), [0, 1, 4, 5, 7]);
        g.commit(Change::StripSet(2));
        assert_eq!(open_set(&g), [0, 4, 5, 7]);
    }

    #[test]
    fn an_input_stays_open_while_a_bus_or_tile_uses_it() {
        let g = InputGates::new(6, 2, 3, 2, Some(2), 1);
        assert_eq!(open_set(&g), [2, 3]);
        g.open_for(Change::Preview(4));
        g.commit(Change::Preview(4));
        // Program still has 2.
        assert_eq!(open_set(&g), [2, 3, 4]);
        g.open_for(Change::StripSet(0));
        g.commit(Change::StripSet(0));
        assert_eq!(open_set(&g), [0, 1, 2, 4]);
    }

    #[test]
    fn the_probe_drops_buffers_while_shut_and_passes_events() {
        gst::init().unwrap();
        let g = InputGates::new(2, 1, 1, 0, None, 0);
        let pipeline = gst::Pipeline::new();
        let src = gst::ElementFactory::make("appsrc")
            .property("format", gst::Format::Time)
            .build()
            .unwrap();
        let id = gst::ElementFactory::make("identity").build().unwrap();
        let sink = gst::ElementFactory::make("appsink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add_many([&src, &id, &sink]).unwrap();
        gst::Element::link_many([&src, &id, &sink]).unwrap();
        // Input 1 is hidden.
        g.install(&id.static_pad("sink").unwrap(), 1);
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                c.fetch_add(1, Ordering::SeqCst);
                gst::PadProbeReturn::Ok
            });
        let appsrc = src.clone().downcast::<gstreamer_app::AppSrc>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        for _ in 0..3 {
            appsrc
                .push_buffer(gst::Buffer::from_slice([0u8; 4]))
                .unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(count.load(Ordering::SeqCst), 0, "shut: no buffer through");
        g.open_for(Change::Program(1));
        for _ in 0..3 {
            appsrc
                .push_buffer(gst::Buffer::from_slice([0u8; 4]))
                .unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(count.load(Ordering::SeqCst), 3, "open: buffers through");
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
