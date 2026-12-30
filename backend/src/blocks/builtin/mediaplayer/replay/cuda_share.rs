//! Share one CUDA context among the decoder sessions of a flow on one GPU
//! (#2116).
//!
//! Each decoder session is a pipeline of its own, so without this each CUDA
//! decoder makes a context of its own. A decoder asks for one with a
//! `NEED_CONTEXT` message. The session answers it from its bus sync handler
//! with the context that the first session of the same flow and device made
//! and said with `HAVE_CONTEXT`.
//!
//! Only the sessions share: nothing here reads or sets a context of the flow's
//! own pipeline (see [`crate::gst::context_forward`]). A session whose device
//! cannot be told is given nothing, and its decoder makes its own context.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use strom_types::FlowId;
use tracing::{debug, info};

const CUDA_CONTEXT_TYPE: &str = "gst.cuda.context";

/// The property of a CUDA element, and the field of a CUDA context, that say
/// the device.
const DEVICE: &str = "cuda-device-id";

/// How long a session waits for the context another one is making before its
/// decoder makes its own.
const MAKE_WAIT: Duration = Duration::from_secs(2);

/// What is shared is per flow and device.
type Key = (FlowId, u32);

#[derive(Default)]
enum Made {
    #[default]
    Nothing,
    /// The session with this id was told to make it.
    Making(u64),
    Context(gst::Context),
}

/// The context of one key. The sessions that use it hold it; the map does
/// not, so the context goes with the last of them.
#[derive(Default)]
struct Slot {
    made: Mutex<Made>,
    changed: Condvar,
}

impl Slot {
    /// The context for `session`, or `None` when its decoder is to make one:
    /// because it is the first, or because the one another session is making
    /// has not come within [`MAKE_WAIT`].
    fn get_or_claim(&self, session: u64) -> Option<gst::Context> {
        let deadline = Instant::now() + MAKE_WAIT;
        let mut made = lock(&self.made);
        loop {
            match &*made {
                Made::Context(context) => return Some(context.clone()),
                Made::Making(maker) if *maker == session => return None,
                Made::Making(_) => {}
                Made::Nothing => break,
            }
            let now = Instant::now();
            if now >= deadline {
                info!("Replay: no shared CUDA context in time, the decoder makes its own");
                return None;
            }
            made = self
                .changed
                .wait_timeout(made, deadline - now)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        *made = Made::Making(session);
        None
    }

    /// Keep `context`, unless one is kept already.
    fn keep(&self, context: gst::Context) {
        let mut made = lock(&self.made);
        if !matches!(*made, Made::Context(_)) {
            *made = Made::Context(context);
            self.changed.notify_all();
        }
    }

    /// `session` will not make the context it was told to.
    fn give_up(&self, session: u64) {
        let mut made = lock(&self.made);
        if matches!(*made, Made::Making(maker) if maker == session) {
            *made = Made::Nothing;
            self.changed.notify_all();
        }
    }
}

static SLOTS: LazyLock<Mutex<HashMap<Key, Weak<Slot>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Drop the entries whose sessions are all gone.
fn prune(slots: &mut HashMap<Key, Weak<Slot>>) {
    slots.retain(|_, slot| slot.strong_count() > 0);
}

fn slot(key: Key) -> Arc<Slot> {
    let mut slots = lock(&SLOTS);
    prune(&mut slots);
    if let Some(slot) = slots.get(&key).and_then(Weak::upgrade) {
        return slot;
    }
    let slot = Arc::<Slot>::default();
    slots.insert(key, Arc::downgrade(&slot));
    slot
}

/// The device an element is for, when it says.
fn device_of(element: &gst::Element) -> Option<u32> {
    let spec = element.find_property(DEVICE)?;
    if !spec.flags().contains(gst::glib::ParamFlags::READABLE) {
        return None;
    }
    let value = element.property_value(DEVICE);
    if let Ok(device) = value.get::<u32>() {
        return Some(device);
    }
    let device = value.get::<i32>().ok()?;
    u32::try_from(device).ok()
}

/// One session's part in the sharing.
struct Joined {
    id: u64,
    flow: FlowId,
    /// Known once the session's decoder has asked for a context.
    slot: Mutex<Option<(u32, Arc<Slot>)>>,
}

impl Joined {
    fn see(&self, msg: &gst::Message) {
        match msg.view() {
            gst::MessageView::NeedContext(m) if m.context_type() == CUDA_CONTEXT_TYPE => {
                let Some(element) = msg.src().and_then(|s| s.downcast_ref::<gst::Element>()) else {
                    return;
                };
                let Some(device) = device_of(element) else {
                    debug!("Replay: a decoder's CUDA device is not known, nothing is shared");
                    return;
                };
                let slot = {
                    let mut joined = lock(&self.slot);
                    let (of, slot) =
                        joined.get_or_insert_with(|| (device, slot((self.flow, device))));
                    if *of != device {
                        return;
                    }
                    Arc::clone(slot)
                };
                // No lock of ours is held but the slot's, which waiting frees.
                if let Some(context) = slot.get_or_claim(self.id) {
                    element.set_context(&context);
                }
            }
            gst::MessageView::HaveContext(m) => {
                let context = m.context();
                if context.context_type() != CUDA_CONTEXT_TYPE {
                    return;
                }
                let Ok(device) = context.structure().get::<u32>(DEVICE) else {
                    return;
                };
                if let Some((of, slot)) = lock(&self.slot).as_ref() {
                    if *of == device {
                        slot.keep(context);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Drop for Joined {
    fn drop(&mut self) {
        let joined = lock(&self.slot).take();
        if let Some((_, slot)) = joined {
            slot.give_up(self.id);
            drop(slot);
            prune(&mut lock(&SLOTS));
        }
    }
}

/// A decoder session's handle on the shared context, which it keeps alive
/// until dropped.
pub(super) struct SessionShare(Arc<Joined>);

impl SessionShare {
    /// A session of the flow `flow`.
    pub(super) fn new(flow: FlowId) -> Self {
        Self(Arc::new(Joined {
            id: NEXT_SESSION.fetch_add(1, Ordering::Relaxed),
            flow,
            slot: Mutex::new(None),
        }))
    }

    /// What answers and notes this session's messages, for its bus sync
    /// handler. It holds the session's part weakly.
    pub(super) fn answerer(&self) -> impl Fn(&gst::Message) + Send + Sync + 'static {
        let joined = Arc::downgrade(&self.0);
        move |msg| {
            if let Some(joined) = joined.upgrade() {
                joined.see(msg);
            }
        }
    }

    /// The decoder has opened: if it was to make the context and has not said
    /// one, it will not, and the next session need not wait for it.
    pub(super) fn opened(&self) {
        let slot = lock(&self.0.slot).as_ref().map(|(_, s)| Arc::clone(s));
        if let Some(slot) = slot {
            slot.give_up(self.0.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocks::builtin::mediaplayer::replay::cuda_contexts::CudaContexts;
    use crate::blocks::builtin::mediaplayer::replay::decode::{
        DecoderSession, FrameMemory, PipelineThreads,
    };

    /// A stand-in for a CUDA decoder, which needs an NVIDIA GPU that CI does
    /// not have. On NULL to READY it asks for a context and, when given none,
    /// makes one and says so, as the nvcodec elements do.
    mod stand_in {
        use gstreamer as gst;
        use gstreamer::glib;
        use gstreamer::prelude::*;
        use gstreamer::subclass::prelude::*;

        mod imp {
            use super::*;
            use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
            use std::sync::LazyLock;

            /// Told apart by this field.
            static MADE: AtomicU64 = AtomicU64::new(0);

            pub struct CudaStandIn {
                sinkpad: gst::Pad,
                srcpad: gst::Pad,
                device: AtomicU32,
                pub make_ms: AtomicU64,
                /// Ask, and then neither make nor say a context.
                pub silent: AtomicBool,
            }

            #[glib::object_subclass]
            impl ObjectSubclass for CudaStandIn {
                const NAME: &'static str = "StromTestCudaStandIn";
                type Type = super::CudaStandIn;
                type ParentType = gst::Element;

                fn with_class(klass: &Self::Class) -> Self {
                    let sink_templ = klass.pad_template("sink").unwrap();
                    let src_templ = klass.pad_template("src").unwrap();
                    Self {
                        sinkpad: gst::Pad::builder_from_template(&sink_templ)
                            .flags(gst::PadFlags::PROXY_CAPS)
                            .build(),
                        srcpad: gst::Pad::builder_from_template(&src_templ).build(),
                        device: AtomicU32::new(0),
                        make_ms: AtomicU64::new(0),
                        silent: AtomicBool::new(false),
                    }
                }
            }

            impl ObjectImpl for CudaStandIn {
                fn properties() -> &'static [glib::ParamSpec] {
                    static PROPS: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
                        vec![glib::ParamSpecUInt::builder("cuda-device-id").build()]
                    });
                    PROPS.as_ref()
                }

                fn set_property(&self, _id: usize, value: &glib::Value, _: &glib::ParamSpec) {
                    let device = value.get::<u32>().unwrap_or_default();
                    self.device.store(device, Ordering::SeqCst);
                }

                fn property(&self, _id: usize, _: &glib::ParamSpec) -> glib::Value {
                    self.device.load(Ordering::SeqCst).to_value()
                }

                fn constructed(&self) {
                    self.parent_constructed();
                    let obj = self.obj();
                    obj.add_pad(&self.sinkpad).unwrap();
                    obj.add_pad(&self.srcpad).unwrap();
                }
            }

            impl GstObjectImpl for CudaStandIn {}

            impl ElementImpl for CudaStandIn {
                fn pad_templates() -> &'static [gst::PadTemplate] {
                    static TEMPLATES: LazyLock<Vec<gst::PadTemplate>> = LazyLock::new(|| {
                        let caps = gst::Caps::new_any();
                        vec![
                            gst::PadTemplate::new(
                                "sink",
                                gst::PadDirection::Sink,
                                gst::PadPresence::Always,
                                &caps,
                            )
                            .unwrap(),
                            gst::PadTemplate::new(
                                "src",
                                gst::PadDirection::Src,
                                gst::PadPresence::Always,
                                &caps,
                            )
                            .unwrap(),
                        ]
                    });
                    TEMPLATES.as_ref()
                }

                fn change_state(
                    &self,
                    transition: gst::StateChange,
                ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
                    if transition == gst::StateChange::NullToReady {
                        self.ensure_context();
                    }
                    self.parent_change_state(transition)
                }
            }

            impl CudaStandIn {
                fn ensure_context(&self) {
                    let obj = self.obj();
                    if obj.context(super::CUDA).is_some() {
                        return;
                    }
                    let need = gst::message::NeedContext::builder(super::CUDA)
                        .src(&*obj)
                        .build();
                    let _ = obj.post_message(need);
                    if obj.context(super::CUDA).is_some() || self.silent.load(Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(
                        self.make_ms.load(Ordering::SeqCst),
                    ));
                    let context = super::context(
                        self.device.load(Ordering::SeqCst),
                        MADE.fetch_add(1, Ordering::SeqCst),
                    );
                    obj.set_context(&context);
                    let have = gst::message::HaveContext::builder(context)
                        .src(&*obj)
                        .build();
                    let _ = obj.post_message(have);
                }
            }
        }

        glib::wrapper! {
            pub struct CudaStandIn(ObjectSubclass<imp::CudaStandIn>)
                @extends gst::Element, gst::Object;
        }

        pub const CUDA: &str = "gst.cuda.context";

        pub fn context(device: u32, made: u64) -> gst::Context {
            let mut context = gst::Context::new(CUDA, true);
            if let Some(c) = context.get_mut() {
                let s = c.structure_mut();
                s.set("cuda-device-id", device);
                s.set("made", made);
            }
            context
        }

        pub fn new(device: u32) -> gst::Element {
            let element: CudaStandIn = glib::Object::new();
            element.set_property("cuda-device-id", device);
            element.upcast()
        }

        /// One that takes `ms` to make its context.
        pub fn slow(device: u32, ms: u64) -> gst::Element {
            let element = new(device);
            if let Some(e) = element.downcast_ref::<CudaStandIn>() {
                e.imp()
                    .make_ms
                    .store(ms, std::sync::atomic::Ordering::SeqCst);
            }
            element
        }

        /// One that asks for a context and never says one.
        pub fn silent(device: u32) -> gst::Element {
            let element = new(device);
            if let Some(e) = element.downcast_ref::<CudaStandIn>() {
                e.imp()
                    .silent
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            element
        }
    }

    use stand_in::CUDA;

    /// The counts of the players of one new flow.
    fn flow() -> (FlowId, CudaContexts) {
        gst::init().unwrap();
        let id = FlowId::new_v4();
        (id, player_of(id))
    }

    /// The count of one more player of the flow.
    fn player_of(flow: FlowId) -> CudaContexts {
        let contexts = CudaContexts::default();
        contexts.share_in(flow);
        contexts
    }

    fn open_in(dec: &gst::Element, memory: FrameMemory, contexts: &CudaContexts) -> DecoderSession {
        DecoderSession::with_decoder(
            dec.clone(),
            memory,
            None,
            &PipelineThreads::Outside,
            contexts,
        )
        .expect("session")
    }

    fn open(dec: &gst::Element, contexts: &CudaContexts) -> DecoderSession {
        open_in(dec, FrameMemory::Cuda, contexts)
    }

    /// Which context the element has.
    fn made(element: &impl IsA<gst::Element>) -> Option<u64> {
        element
            .context(CUDA)
            .and_then(|c| c.structure().get::<u64>("made").ok())
    }

    fn entries(flow: FlowId) -> usize {
        lock(&SLOTS).keys().filter(|(f, _)| *f == flow).count()
    }

    fn count(contexts: &CudaContexts) -> usize {
        contexts.per_device().values().sum()
    }

    #[test]
    fn the_sessions_of_a_flow_on_one_device_share_a_context() {
        let (id, contexts) = flow();
        let other_player = player_of(id);
        let decoders = [stand_in::new(0), stand_in::new(0), stand_in::new(0)];
        let _a = open(&decoders[0], &contexts);
        let _b = open(&decoders[1], &contexts);
        let _c = open(&decoders[2], &other_player);
        assert!(made(&decoders[0]).is_some());
        assert_eq!(made(&decoders[1]), made(&decoders[0]));
        assert_eq!(made(&decoders[2]), made(&decoders[0]), "the other player");
        assert_eq!(count(&contexts), 1);
        assert_eq!(count(&other_player), 0, "it was handed the context");
    }

    #[test]
    fn two_flows_do_not_share() {
        let (_, first) = flow();
        let (_, second) = flow();
        let (x, y) = (stand_in::new(0), stand_in::new(0));
        let _a = open(&x, &first);
        let _b = open(&y, &second);
        assert_ne!(made(&x), made(&y));
        assert_eq!(count(&first) + count(&second), 2);
    }

    #[test]
    fn each_device_has_a_context_of_its_own() {
        let (_, contexts) = flow();
        let (x, y) = (stand_in::new(0), stand_in::new(1));
        let _a = open(&x, &contexts);
        let _b = open(&y, &contexts);
        assert_ne!(made(&x), made(&y));
        let on_1 = y.context(CUDA).expect("a context");
        assert_eq!(
            on_1.structure().get::<u32>("cuda-device-id").ok(),
            Some(1)
        );
        assert_eq!(
            contexts.per_device().into_iter().collect::<Vec<_>>(),
            vec![(Some(0), 1), (Some(1), 1)]
        );
    }

    #[test]
    fn the_flows_own_context_is_not_touched() {
        let (_, contexts) = flow();
        let flow_bin = gst::Pipeline::new();
        let anchor = gst::ElementFactory::make("fakesink").build().unwrap();
        flow_bin.add(&anchor).unwrap();
        flow_bin.set_context(&stand_in::context(1, u64::MAX));
        let decoders = [stand_in::new(0), stand_in::new(0)];
        let _sessions: Vec<_> = decoders
            .iter()
            .map(|d| {
                DecoderSession::with_decoder(
                    d.clone(),
                    FrameMemory::Cuda,
                    Some(&anchor),
                    &PipelineThreads::Outside,
                    &contexts,
                )
                .expect("session")
            })
            .collect();
        assert_eq!(made(&decoders[1]), made(&decoders[0]));
        assert_eq!(made(&anchor), Some(u64::MAX));
        assert_eq!(made(&flow_bin), Some(u64::MAX));
    }

    #[test]
    fn a_decoder_whose_device_is_not_known_is_given_nothing() {
        let (_, contexts) = flow();
        let known = stand_in::new(0);
        let _a = open(&known, &contexts);
        // identity has no cuda-device-id.
        let unknown = gst::ElementFactory::make("identity").build().unwrap();
        let _b = open(&unknown, &contexts);
        unknown
            .post_message(
                gst::message::NeedContext::builder(CUDA)
                    .src(&unknown)
                    .build(),
            )
            .unwrap();
        assert!(unknown.context(CUDA).is_none());
    }

    #[test]
    fn system_and_gl_sessions_do_not_share() {
        for memory in [FrameMemory::System, FrameMemory::Gl] {
            let (id, contexts) = flow();
            let (x, y) = (stand_in::new(0), stand_in::new(0));
            let _a = open_in(&x, memory, &contexts);
            let _b = open_in(&y, memory, &contexts);
            assert_ne!(made(&x), made(&y), "{}", memory.name());
            assert_eq!(entries(id), 0, "{}", memory.name());
        }
    }

    #[test]
    fn the_context_goes_with_the_last_session_of_its_flow() {
        let (id, contexts) = flow();
        let (other_id, other) = flow();
        let x = stand_in::new(0);
        let a = open(&x, &contexts);
        let y = stand_in::new(0);
        let b = open(&y, &contexts);
        let z = stand_in::new(0);
        let kept = open(&z, &other);
        let mut context = x.context(CUDA).expect("a context");
        let first = made(&x);

        // The session that made it goes: the context stays for the others.
        drop(a);
        drop(x);
        let w = stand_in::new(0);
        let c = open(&w, &contexts);
        assert_eq!(made(&y), first);
        assert_eq!(made(&w), first);

        drop((b, c));
        drop((y, w));
        assert_eq!(entries(id), 0);
        assert!(
            context.get_mut().is_some(),
            "the last reference to the context is this one"
        );
        assert_eq!(entries(other_id), 1, "the other flow's is untouched");
        drop(kept);
        assert_eq!(entries(other_id), 0);
    }

    #[test]
    fn sessions_starting_at_once_make_one_context() {
        let (_, contexts) = flow();
        let decoders: Vec<_> = (0..4).map(|_| stand_in::slow(0, 200)).collect();
        let start = &std::sync::Barrier::new(decoders.len());
        let shared = &contexts;
        let sessions: Vec<DecoderSession> = std::thread::scope(|scope| {
            let threads: Vec<_> = decoders
                .iter()
                .map(|d| {
                    scope.spawn(move || {
                        start.wait();
                        open(d, shared)
                    })
                })
                .collect();
            threads
                .into_iter()
                .map(|t| t.join().expect("opened"))
                .collect()
        });
        assert!(made(&decoders[0]).is_some());
        for d in &decoders {
            assert_eq!(made(d), made(&decoders[0]));
        }
        assert_eq!(count(&contexts), 1);
        drop(sessions);
    }

    #[test]
    fn a_decoder_that_says_no_context_does_not_hold_up_the_next() {
        let (_, contexts) = flow();
        let quiet = stand_in::silent(0);
        let _a = open(&quiet, &contexts);
        let (x, y) = (stand_in::new(0), stand_in::new(0));
        let started = Instant::now();
        let _b = open(&x, &contexts);
        assert!(started.elapsed() < MAKE_WAIT, "waited for the quiet one");
        let _c = open(&y, &contexts);
        assert!(made(&x).is_some());
        assert_eq!(made(&y), made(&x));
    }
}
