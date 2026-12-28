//! GStreamer's GL context threads (`gstglcontext`): file each one in the
//! [`ThreadRegistry`], and log how busy the GL elements are (#1978).
//!
//! A GL context thread posts no `StreamStatus`, so the registry never hears of
//! it. A [`GlWatch`] looks at the GL elements of one pipeline instead, asks
//! each context for its thread once, on that thread, and claims the thread for
//! the flow and block of every element that uses the context.
//!
//! The watch runs on a thread of its own: `GLContext::thread_add` waits for the
//! GL thread, so a stuck one must not reach a streaming thread, a bus handler
//! or a flow's start or stop.

use crate::thread_handle::ThreadHandle;
use crate::thread_registry::{GlClaim, ThreadRegistry};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_gl::prelude::*;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use strom_types::FlowId;
use tracing::{debug, warn, Level};

/// The first wait between two looks at the pipeline. It doubles up to
/// [`SLOWEST_SCAN`], so a context made at start is filed soon after.
const FIRST_SCAN: Duration = Duration::from_millis(100);
const SLOWEST_SCAN: Duration = Duration::from_secs(2);
/// The window of the first buffer rate of an element, and of the later ones.
const FIRST_REPORT: Duration = Duration::from_secs(2);
const REPORT: Duration = Duration::from_secs(10);

/// Watches the GL elements of one pipeline until dropped. Dropping it takes its
/// claims out of the registry and never waits for the GL thread.
pub struct GlWatch {
    shared: Arc<Shared>,
    /// Dropping it wakes the watch thread, which then ends.
    _wake: mpsc::Sender<()>,
}

struct Shared {
    /// Held while the thread looks at the pipeline and while it claims, so
    /// that once [`GlWatch`] is dropped the thread holds no reference to the
    /// pipeline or its elements and claims nothing more.
    stopped: Mutex<bool>,
    registry: ThreadRegistry,
    owner: u64,
}

impl Shared {
    fn stopped(&self) -> MutexGuard<'_, bool> {
        self.stopped.lock().unwrap_or_else(|p| p.into_inner())
    }
}

impl GlWatch {
    /// Watch `pipeline` of flow `flow_id`. `block_id` is the block whose own
    /// pipeline this is; `None` for the flow's pipeline, where an element's
    /// name says which block it is in.
    pub fn start(
        pipeline: &gst::Pipeline,
        flow_id: FlowId,
        block_id: Option<&str>,
        registry: ThreadRegistry,
    ) -> Option<Self> {
        static NEXT_OWNER: AtomicU64 = AtomicU64::new(0);
        let shared = Arc::new(Shared {
            stopped: Mutex::new(false),
            registry,
            owner: NEXT_OWNER.fetch_add(1, Ordering::Relaxed),
        });
        let (wake, woken) = mpsc::channel::<()>();
        let watcher = Watcher {
            pipeline: pipeline.downgrade(),
            flow_id,
            block_id: block_id.map(str::to_string),
            shared: Arc::clone(&shared),
            contexts: Vec::new(),
            counters: HashMap::new(),
        };
        // The log goes where the caller's goes.
        let dispatch = tracing::dispatcher::get_default(tracing::Dispatch::clone);
        let spawned = std::thread::Builder::new()
            .name("strom-gl-watch".into())
            .spawn(move || tracing::dispatcher::with_default(&dispatch, || watcher.run(woken)));
        match spawned {
            Ok(_) => Some(Self {
                shared,
                _wake: wake,
            }),
            Err(e) => {
                warn!("GL thread watch of flow {} not started: {}", flow_id, e);
                None
            }
        }
    }
}

impl Drop for GlWatch {
    fn drop(&mut self) {
        let mut stopped = self.shared.stopped();
        *stopped = true;
        self.shared.registry.release_gl_claims(self.shared.owner);
    }
}

/// A context whose thread is known.
struct KnownContext {
    context: gst::glib::WeakRef<gstreamer_gl::GLContext>,
    handle: ThreadHandle,
    name: String,
}

/// One GL element as a scan saw it. Holds nothing of the pipeline but the
/// context.
struct Seen {
    element_name: String,
    block_id: Option<String>,
    context: gstreamer_gl::GLContext,
}

struct Watcher {
    pipeline: gst::glib::WeakRef<gst::Pipeline>,
    flow_id: FlowId,
    block_id: Option<String>,
    shared: Arc<Shared>,
    contexts: Vec<KnownContext>,
    /// By element path.
    counters: HashMap<String, Counter>,
}

impl Watcher {
    fn run(mut self, woken: mpsc::Receiver<()>) {
        let mut wait = FIRST_SCAN;
        while let Err(RecvTimeoutError::Timeout) = woken.recv_timeout(wait) {
            let Some(seen) = self.scan() else {
                break;
            };
            self.claim(seen);
            self.report();
            wait = (wait * 2).min(SLOWEST_SCAN);
        }
    }

    /// The GL elements that have a context, and a buffer counter on each new
    /// one. `None` when the watch is over. Waits for nothing on a GL thread.
    fn scan(&mut self) -> Option<Vec<Seen>> {
        let stopped = self.shared.stopped();
        if *stopped {
            return None;
        }
        let pipeline = self.pipeline.upgrade()?;
        let mut seen = Vec::new();
        for item in pipeline.iterate_recurse() {
            let element = match item {
                Ok(element) => element,
                // The walk starts over after this.
                Err(gst::IteratorError::Resync) => {
                    seen.clear();
                    continue;
                }
                Err(gst::IteratorError::Error) => break,
            };
            if !is_gl_element(&element) {
                continue;
            }
            let block_id = self.block_id.clone().or_else(|| block_of(&element));
            let path = element.path_string().to_string();
            if let Entry::Vacant(entry) = self.counters.entry(path) {
                if let Some(counter) = Counter::install(&element, block_id.as_deref()) {
                    entry.insert(counter);
                }
            }
            if let Some(context) = element.property::<Option<gstreamer_gl::GLContext>>("context") {
                seen.push(Seen {
                    element_name: element.name().to_string(),
                    block_id,
                    context,
                });
            }
        }
        Some(seen)
    }

    /// Ask each new context for its thread, then claim the threads in use.
    fn claim(&mut self, seen: Vec<Seen>) {
        self.contexts.retain(|k| k.context.upgrade().is_some());
        let mut claims = Vec::with_capacity(seen.len());
        for element in seen {
            let known = self
                .contexts
                .iter()
                .find(|k| k.context.upgrade().as_ref() == Some(&element.context));
            let (handle, context_name) = match known {
                Some(k) => (k.handle.clone(), k.name.clone()),
                None => {
                    let mut handle = None;
                    element
                        .context
                        .thread_add(|_| handle = Some(ThreadHandle::current()));
                    let Some(handle) = handle else {
                        continue;
                    };
                    let name = element.context.name().to_string();
                    self.contexts.push(KnownContext {
                        context: element.context.downgrade(),
                        handle: handle.clone(),
                        name: name.clone(),
                    });
                    (handle, name)
                }
            };
            claims.push(GlClaim {
                handle,
                context_name,
                flow_id: self.flow_id,
                block_id: element.block_id,
                element_name: element.element_name,
            });
        }
        let stopped = self.shared.stopped();
        if !*stopped {
            self.shared
                .registry
                .set_gl_claims(self.shared.owner, claims);
        }
    }

    fn report(&mut self) {
        let now = Instant::now();
        for counter in self.counters.values_mut() {
            let elapsed = now.duration_since(counter.since);
            if elapsed < counter.window {
                continue;
            }
            let count = counter.buffers.load(Ordering::Relaxed);
            debug!(
                "GL activity, flow {}, block {}: {} {:.1} buffers/s",
                self.flow_id,
                counter.block_id.as_deref().unwrap_or("-"),
                counter.element_name,
                (count - counter.reported) as f64 / elapsed.as_secs_f64()
            );
            counter.reported = count;
            counter.since = now;
            counter.window = REPORT;
        }
    }
}

/// Whether `element` has a readable `context` property that is a GL context,
/// as the GL base classes do.
fn is_gl_element(element: &gst::Element) -> bool {
    element.find_property("context").is_some_and(|p| {
        p.flags().contains(gst::glib::ParamFlags::READABLE)
            && p.value_type().is_a(gstreamer_gl::GLContext::static_type())
    })
}

/// The block `element` is in: the `block_id:` prefix of its name, or of a bin's
/// around it.
fn block_of(element: &gst::Element) -> Option<String> {
    let mut current = element.clone().upcast::<gst::Object>();
    // Not the pipeline at the top, whose name says nothing about blocks.
    while let Some(parent) = current.parent() {
        if let Some((block, _)) = current.name().split_once(':') {
            return Some(block.to_string());
        }
        current = parent;
    }
    None
}

/// The buffers one element has put out (taken in, for a sink).
struct Counter {
    element_name: String,
    block_id: Option<String>,
    buffers: Arc<AtomicU64>,
    reported: u64,
    since: Instant,
    window: Duration,
}

impl Counter {
    /// A per-buffer probe, so only when the log it feeds is on.
    fn install(element: &gst::Element, block_id: Option<&str>) -> Option<Self> {
        if !tracing::enabled!(Level::DEBUG) {
            return None;
        }
        let pad = element
            .static_pad("src")
            .or_else(|| element.static_pad("sink"))?;
        let buffers = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&buffers);
        // One relaxed atomic add, nothing else.
        pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
            move |_, _| {
                count.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            },
        )?;
        Some(Self {
            element_name: element.name().to_string(),
            block_id: block_id.map(str::to_string),
            buffers,
            reported: 0,
            since: Instant::now(),
            window: FIRST_REPORT,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-buffer probe is there only when the log that reads it is.
    #[test]
    fn no_probe_is_installed_when_the_log_is_off() {
        gst::init().unwrap();
        // A second live dispatcher keeps callsite interest from being cached
        // from whichever thread came first.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        let element = gst::ElementFactory::make("identity").build().unwrap();
        let installed = |level: Level| {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(level)
                .with_writer(std::io::sink)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                Counter::install(&element, None).is_some()
            })
        };
        assert!(!installed(Level::INFO));
        assert!(installed(Level::DEBUG));
    }
}
