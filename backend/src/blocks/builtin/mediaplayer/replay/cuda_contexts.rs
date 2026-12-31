//! Count the CUDA contexts a player's decoder sessions make (#2116).
//!
//! An element that makes a CUDA context says so with a `HAVE_CONTEXT`
//! message; one that is handed a context posts none. Each session notes what
//! its own bus carries, and the figure goes when the session's note is
//! dropped. Counting only: no context is kept, passed on or changed here.
//!
//! Sessions that share a context (`cuda_share`) post one `HAVE_CONTEXT`
//! between them: it is counted with the session that made it, while that
//! session is open.

use gstreamer as gst;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use strom_types::FlowId;

const CUDA_CONTEXT_TYPE: &str = "gst.cuda.context";

/// The CUDA device a context is for, when the context says it.
type Device = Option<u32>;

/// The contexts of one session: the last one posted for each device, by
/// address (no reference is held).
type Seen = BTreeMap<Device, usize>;

#[derive(Default)]
struct Sessions {
    next: u64,
    open: HashMap<u64, Seen>,
    /// The flow whose sessions share contexts.
    flow: Option<FlowId>,
}

/// The CUDA contexts of the sessions that count here.
#[derive(Clone, Default)]
pub struct CudaContexts(Arc<Mutex<Sessions>>);

impl CudaContexts {
    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Have the sessions that count here share CUDA contexts with the others
    /// of `flow`.
    pub(super) fn share_in(&self, flow: FlowId) {
        self.sessions().flow = Some(flow);
    }

    /// The flow to share in, when there is one.
    pub(super) fn flow(&self) -> Option<FlowId> {
        self.sessions().flow
    }

    /// Start counting a session.
    pub(super) fn session(&self) -> SessionContexts {
        let mut sessions = self.sessions();
        let id = sessions.next;
        sessions.next += 1;
        sessions.open.insert(id, Seen::new());
        SessionContexts {
            contexts: self.clone(),
            id,
        }
    }

    /// Distinct contexts per device among the sessions that are open.
    pub fn per_device(&self) -> BTreeMap<Option<u32>, usize> {
        let mut distinct: BTreeMap<Device, BTreeSet<usize>> = BTreeMap::new();
        for seen in self.sessions().open.values() {
            for (device, context) in seen {
                distinct.entry(*device).or_default().insert(*context);
            }
        }
        distinct.into_iter().map(|(d, c)| (d, c.len())).collect()
    }

    /// `cuda_contexts=<total> cuda_contexts_per_device=[<device> <n>, …]`, a
    /// device that was not said as `?`.
    pub(super) fn figures(&self) -> String {
        let per_device = self.per_device();
        let total: usize = per_device.values().sum();
        let each: Vec<String> = per_device
            .iter()
            .map(|(device, n)| match device {
                Some(d) => format!("{} {}", d, n),
                None => format!("? {}", n),
            })
            .collect();
        format!(
            "cuda_contexts={} cuda_contexts_per_device=[{}]",
            total,
            each.join(", ")
        )
    }
}

/// One session's part of a [`CudaContexts`], until dropped.
pub(super) struct SessionContexts {
    contexts: CudaContexts,
    id: u64,
}

impl SessionContexts {
    /// What notes this session's messages, for its bus sync handler. It does
    /// nothing once the session's part is dropped.
    pub(super) fn noter(&self) -> impl Fn(&gst::Message) + Send + Sync + 'static {
        let contexts = self.contexts.clone();
        let id = self.id;
        move |msg| {
            let gst::MessageView::HaveContext(m) = msg.view() else {
                return;
            };
            let context = m.context();
            if context.context_type() != CUDA_CONTEXT_TYPE {
                return;
            }
            let device = context.structure().get::<u32>("cuda-device-id").ok();
            let context: &gst::ContextRef = &context;
            let address = context as *const gst::ContextRef as usize;
            if let Some(seen) = contexts.sessions().open.get_mut(&id) {
                seen.insert(device, address);
            }
        }
    }
}

impl Drop for SessionContexts {
    fn drop(&mut self) {
        self.contexts.sessions().open.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_the_total_and_each_device() {
        gst::init().unwrap();
        let contexts = CudaContexts::default();
        assert_eq!(
            contexts.figures(),
            "cuda_contexts=0 cuda_contexts_per_device=[]"
        );
        let sessions = [contexts.session(), contexts.session(), contexts.session()];
        for (session, device) in sessions.iter().zip([Some(0u32), Some(1), None]) {
            let mut context = gst::Context::new(CUDA_CONTEXT_TYPE, true);
            if let Some(d) = device {
                context
                    .get_mut()
                    .unwrap()
                    .structure_mut()
                    .set("cuda-device-id", d);
            }
            session.noter()(&gst::message::HaveContext::builder(context).build());
        }
        // The messages are gone, and with them the contexts: addresses may
        // repeat, but never merge two devices.
        assert_eq!(
            contexts.figures(),
            "cuda_contexts=3 cuda_contexts_per_device=[? 1, 0 1, 1 1]"
        );
    }
}
