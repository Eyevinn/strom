//! Thread registry for tracking GStreamer streaming threads.
//!
//! This module maintains a mapping between native thread IDs and the
//! GStreamer elements that own them, enabling CPU usage correlation.

use crate::thread_handle::ThreadHandle;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use strom_types::FlowId;

/// One registration in the test-only record: (element name, block id).
#[cfg(test)]
type Registration = (String, Option<String>);

/// Information about a registered GStreamer streaming thread.
#[derive(Debug, Clone)]
pub struct ThreadInfo {
    /// Owned handle to the thread, safe to sample for as long as it is held
    /// (see [`ThreadHandle`]).
    pub handle: ThreadHandle,
    /// Name of the GStreamer element that owns this thread
    pub element_name: String,
    /// Flow ID this thread belongs to
    pub flow_id: FlowId,
    /// Block ID if the element is inside a block
    pub block_id: Option<String>,
    /// Logical CPUs this thread is pinned to (None if affinity is off)
    pub pinned_cpus: Option<Vec<usize>>,
}

impl ThreadInfo {
    /// Native thread ID (OS-specific), used as the registry key and shown in
    /// the UI.
    pub fn thread_id(&self) -> u64 {
        self.handle.id()
    }
}

/// One use of a GL context thread: a GL element of one flow that runs on it.
#[derive(Debug, Clone)]
pub struct GlClaim {
    /// Captured on the GL thread.
    pub handle: ThreadHandle,
    /// The GL context object's name.
    pub context_name: String,
    pub flow_id: FlowId,
    pub block_id: Option<String>,
    pub element_name: String,
}

/// What a registered thread is shown as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLabel {
    pub element_name: String,
    /// `None` for a GL context thread that several flows use.
    pub flow_id: Option<FlowId>,
    pub block_id: Option<String>,
}

/// The label of a GL thread from all its claims. Used by several flows: no
/// flow. By several blocks of one flow: no block. In both cases it is named by
/// its context, otherwise by the first of its elements.
fn gl_label(claims: &[&GlClaim]) -> Option<ThreadLabel> {
    let first = claims
        .iter()
        .min_by(|a, b| a.element_name.cmp(&b.element_name))?;
    let one_flow = claims.iter().all(|c| c.flow_id == first.flow_id);
    let one_block = one_flow && claims.iter().all(|c| c.block_id == first.block_id);
    Some(ThreadLabel {
        element_name: if one_block {
            first.element_name.clone()
        } else {
            first.context_name.clone()
        },
        flow_id: one_flow.then_some(first.flow_id),
        block_id: first.block_id.clone().filter(|_| one_block),
    })
}

/// Registry for tracking active GStreamer streaming threads.
///
/// This registry is updated by the thread priority handler when threads
/// enter or leave their streaming loops (via StreamStatus messages).
#[derive(Debug, Clone)]
pub struct ThreadRegistry {
    threads: Arc<RwLock<HashMap<u64, ThreadInfo>>>,
    /// The claims on GL context threads, by the watch that made them
    /// (`gst::gl_context_threads`). A context may be used by several.
    gl: Arc<RwLock<HashMap<u64, Vec<GlClaim>>>>,
    /// Every registration ever made, as (element name, block id), kept for
    /// tests that cannot catch a short-lived thread while it is registered.
    /// Not shared with production code: the field exists only in test builds.
    #[cfg(test)]
    filed: Arc<RwLock<Vec<Registration>>>,
}

impl ThreadRegistry {
    /// Create a new empty thread registry.
    pub fn new() -> Self {
        Self {
            threads: Arc::new(RwLock::new(HashMap::new())),
            gl: Arc::default(),
            #[cfg(test)]
            filed: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Register a thread that has entered its streaming loop.
    ///
    /// `handle` must have been captured on that thread; the registry owns it
    /// from here, which is what keeps it valid to sample.
    pub fn register(
        &self,
        handle: ThreadHandle,
        element_name: String,
        flow_id: FlowId,
        block_id: Option<String>,
        pinned_cpus: Option<Vec<usize>>,
    ) {
        let thread_id = handle.id();
        tracing::debug!(
            "Registered thread {} for element '{}' in flow {}",
            thread_id,
            element_name,
            flow_id
        );
        #[cfg(test)]
        self.filed
            .write()
            .push((element_name.clone(), block_id.clone()));
        let mut threads = self.threads.write();
        threads.insert(
            thread_id,
            ThreadInfo {
                handle,
                element_name,
                flow_id,
                block_id,
                pinned_cpus,
            },
        );
    }

    /// Unregister a thread that has left its streaming loop.
    pub fn unregister(&self, thread_id: u64) {
        let mut threads = self.threads.write();
        if let Some(info) = threads.remove(&thread_id) {
            tracing::debug!(
                "Unregistered thread {} (element '{}', flow {})",
                thread_id,
                info.element_name,
                info.flow_id
            );
        }
    }

    /// Unregister all threads belonging to a specific flow.
    ///
    /// This should be called when a flow is stopped to clean up any
    /// threads that didn't properly send Leave messages.
    pub fn unregister_flow(&self, flow_id: &FlowId) {
        self.gl.write().retain(|_, claims| {
            claims.retain(|c| &c.flow_id != flow_id);
            !claims.is_empty()
        });
        let mut threads = self.threads.write();
        let before_count = threads.len();
        threads.retain(|_, info| &info.flow_id != flow_id);
        let removed = before_count - threads.len();
        if removed > 0 {
            tracing::debug!(
                "Unregistered {} threads for flow {} (cleanup)",
                removed,
                flow_id
            );
        }
    }

    /// Replace what `owner` claims of GL context threads.
    pub fn set_gl_claims(&self, owner: u64, claims: Vec<GlClaim>) {
        let mut gl = self.gl.write();
        if claims.is_empty() {
            gl.remove(&owner);
        } else {
            gl.insert(owner, claims);
        }
    }

    /// Drop every GL claim of `owner`.
    pub fn release_gl_claims(&self, owner: u64) {
        self.gl.write().remove(&owner);
    }

    /// Each claimed GL thread with its label and a handle to it.
    fn gl_threads(&self) -> Vec<(ThreadHandle, ThreadLabel)> {
        let gl = self.gl.read();
        let mut by_thread: HashMap<u64, Vec<&GlClaim>> = HashMap::new();
        for claim in gl.values().flatten() {
            by_thread.entry(claim.handle.id()).or_default().push(claim);
        }
        by_thread
            .values()
            .filter_map(|claims| Some((claims[0].handle.clone(), gl_label(claims)?)))
            .collect()
    }

    /// The registered threads that belong to one flow. A GL context thread
    /// that several flows use is not among them: see [`Self::labels`].
    pub fn get_all(&self) -> Vec<ThreadInfo> {
        let mut all: Vec<ThreadInfo> = self.threads.read().values().cloned().collect();
        for (handle, label) in self.gl_threads() {
            let Some(flow_id) = label.flow_id else {
                continue;
            };
            all.push(ThreadInfo {
                handle,
                element_name: label.element_name,
                flow_id,
                block_id: label.block_id,
                pinned_cpus: None,
            });
        }
        all
    }

    /// The label of every registered thread, by native thread ID.
    pub fn labels(&self) -> HashMap<u64, ThreadLabel> {
        let mut labels: HashMap<u64, ThreadLabel> = self
            .gl_threads()
            .into_iter()
            .map(|(handle, label)| (handle.id(), label))
            .collect();
        for (id, info) in self.threads.read().iter() {
            labels.insert(
                *id,
                ThreadLabel {
                    element_name: info.element_name.clone(),
                    flow_id: Some(info.flow_id),
                    block_id: info.block_id.clone(),
                },
            );
        }
        labels
    }

    /// How many registrations under `block_id` have been made since the
    /// registry was created, whether or not the threads are still registered.
    #[cfg(test)]
    pub fn filed_under_ever(&self, block_id: &str) -> usize {
        self.filed
            .read()
            .iter()
            .filter(|(_, b)| b.as_deref() == Some(block_id))
            .count()
    }

    /// Get the number of registered threads.
    pub fn len(&self) -> usize {
        self.threads.read().len()
    }

    /// Check if the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.threads.read().is_empty()
    }
}

impl Default for ThreadRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    /// A handle to a thread that has already exited, which is the interesting
    /// case: on macOS the registry entry is the only thing keeping its mach
    /// port name from being freed and recycled.
    fn handle_from_finished_thread() -> ThreadHandle {
        std::thread::spawn(ThreadHandle::current).join().unwrap()
    }

    #[test]
    fn test_register_unregister() {
        let registry = ThreadRegistry::new();
        let flow_id = Uuid::new_v4();
        let handle = handle_from_finished_thread();
        let thread_id = handle.id();

        registry.register(handle, "element0".to_string(), flow_id, None, None);
        assert_eq!(registry.len(), 1);

        let threads = registry.get_all();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].thread_id(), thread_id);
        assert_eq!(threads[0].element_name, "element0");
        assert_eq!(threads[0].flow_id, flow_id);

        registry.unregister(thread_id);
        assert!(registry.is_empty());
    }

    fn claim(handle: &ThreadHandle, flow_id: FlowId, block: &str, element: &str) -> GlClaim {
        GlClaim {
            handle: handle.clone(),
            context_name: "glcontext0".to_string(),
            flow_id,
            block_id: Some(block.to_string()),
            element_name: element.to_string(),
        }
    }

    /// Several flows: no flow. Several blocks of one flow: no block. The entry
    /// stays until its last user is gone (#1978).
    #[test]
    fn a_shared_gl_thread_is_filed_under_what_its_users_share() {
        let registry = ThreadRegistry::new();
        let (flow1, flow2) = (Uuid::new_v4(), Uuid::new_v4());
        let (done, parked) = std::sync::mpsc::channel::<()>();
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            tx.send(ThreadHandle::current()).unwrap();
            let _ = parked.recv();
        });
        let handle = rx.recv().unwrap();
        let id = handle.id();
        let label = |element: &str, flow_id, block: Option<&str>| ThreadLabel {
            element_name: element.to_string(),
            flow_id,
            block_id: block.map(str::to_string),
        };

        registry.set_gl_claims(1, vec![claim(&handle, flow1, "a", "a:glshader")]);
        assert_eq!(
            registry.labels()[&id],
            label("a:glshader", Some(flow1), Some("a"))
        );
        assert_eq!(registry.get_all().len(), 1);

        // A second block of the same flow.
        registry.set_gl_claims(2, vec![claim(&handle, flow1, "b", "b:glshader")]);
        assert_eq!(
            registry.labels()[&id],
            label("glcontext0", Some(flow1), None)
        );
        assert_eq!(registry.get_all()[0].block_id, None);

        // A second flow.
        registry.set_gl_claims(3, vec![claim(&handle, flow2, "a", "a:glshader")]);
        assert_eq!(registry.labels()[&id], label("glcontext0", None, None));
        assert!(
            registry.get_all().is_empty(),
            "a thread under no flow must not reach ThreadStats"
        );
        #[cfg(target_os = "linux")]
        {
            let mut sampler = crate::process_threads::ProcessThreadSampler::new();
            sampler.refresh(&registry);
            std::thread::sleep(crate::process_threads::MIN_WINDOW);
            let report = sampler.refresh(&registry).expect("second sample");
            let entry = report
                .threads
                .iter()
                .find(|t| t.thread_id == id)
                .expect("the parked thread");
            assert_eq!(entry.element_name.as_deref(), Some("glcontext0"));
            assert_eq!((entry.flow_id, entry.block_id.clone()), (None, None));
        }

        registry.unregister_flow(&flow1);
        assert_eq!(
            registry.labels()[&id],
            label("a:glshader", Some(flow2), Some("a"))
        );
        registry.release_gl_claims(3);
        assert!(registry.labels().is_empty());

        drop(done);
        thread.join().unwrap();
    }

    #[test]
    fn test_unregister_flow() {
        let registry = ThreadRegistry::new();
        let flow1 = Uuid::new_v4();
        let flow2 = Uuid::new_v4();

        registry.register(
            handle_from_finished_thread(),
            "elem1".to_string(),
            flow1,
            None,
            None,
        );
        registry.register(
            handle_from_finished_thread(),
            "elem2".to_string(),
            flow1,
            None,
            None,
        );
        registry.register(
            handle_from_finished_thread(),
            "elem3".to_string(),
            flow2,
            None,
            None,
        );

        assert_eq!(registry.len(), 3);

        registry.unregister_flow(&flow1);
        assert_eq!(registry.len(), 1);

        let threads = registry.get_all();
        assert_eq!(threads[0].flow_id, flow2);
    }

    /// A registered thread's mach port name must stay allocated for as long as
    /// the registry holds it, so a sampler that reaches the entry after the
    /// thread has exited cannot hit a name the kernel has handed to another —
    /// possibly guarded — port.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_registered_thread_keeps_its_port_name_after_exiting() {
        use crate::thread_handle::{
            handle_and_keepalive_from_finished_thread, mach_port_name_is_allocated,
            mach_port_user_refs,
        };

        let registry = ThreadRegistry::new();
        let (handle, keepalive) = handle_and_keepalive_from_finished_thread();
        let name = handle.mach_port();
        let thread_id = handle.id();
        let before = mach_port_user_refs(name).expect("name allocated while handles live");

        registry.register(handle, "elem".to_string(), Uuid::new_v4(), None, None);

        assert!(
            mach_port_name_is_allocated(name),
            "registry entry did not keep port name {:#x} allocated",
            name
        );

        registry.unregister(thread_id);

        assert_eq!(
            mach_port_user_refs(name),
            Some(before - 1),
            "unregister leaked the port reference for name {:#x}",
            name
        );
        drop(keepalive);
    }

    /// `get_all` hands out clones that the sampler holds across its mach calls,
    /// so those clones must keep the port alive even if the thread unregisters
    /// in between.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_snapshot_outlives_a_concurrent_unregister() {
        use crate::thread_handle::{
            handle_and_keepalive_from_finished_thread, mach_port_name_is_allocated,
            mach_port_user_refs,
        };

        let registry = ThreadRegistry::new();
        let (handle, keepalive) = handle_and_keepalive_from_finished_thread();
        let name = handle.mach_port();
        let thread_id = handle.id();
        let before = mach_port_user_refs(name).expect("name allocated while handles live");
        registry.register(handle, "elem".to_string(), Uuid::new_v4(), None, None);

        let snapshot = registry.get_all();
        registry.unregister(thread_id);

        assert!(
            mach_port_name_is_allocated(name),
            "a snapshot taken before unregister did not keep port name {:#x} alive",
            name
        );

        drop(snapshot);
        assert_eq!(
            mach_port_user_refs(name),
            Some(before - 1),
            "dropping the last snapshot leaked the reference for name {:#x}",
            name
        );
        drop(keepalive);
    }

    /// Every unregister path releases the reference, including dropping the
    /// registry outright and overwriting an entry with the same key.
    #[test]
    #[cfg(target_os = "macos")]
    fn every_removal_path_releases_the_port_reference() {
        use crate::thread_handle::{
            handle_and_keepalive_from_finished_thread, mach_port_user_refs,
        };

        let flow_id = Uuid::new_v4();

        // unregister_flow
        let registry = ThreadRegistry::new();
        let (handle, keepalive) = handle_and_keepalive_from_finished_thread();
        let name = handle.mach_port();
        let before = mach_port_user_refs(name).expect("name allocated while handles live");
        registry.register(handle, "elem".to_string(), flow_id, None, None);
        registry.unregister_flow(&flow_id);
        assert_eq!(
            mach_port_user_refs(name),
            Some(before - 1),
            "unregister_flow leaked the reference for name {:#x}",
            name
        );
        drop(keepalive);

        // Dropping the registry.
        let registry = ThreadRegistry::new();
        let (handle, keepalive) = handle_and_keepalive_from_finished_thread();
        let name = handle.mach_port();
        let before = mach_port_user_refs(name).expect("name allocated while handles live");
        registry.register(handle, "elem".to_string(), flow_id, None, None);
        drop(registry);
        assert_eq!(
            mach_port_user_refs(name),
            Some(before - 1),
            "dropping the registry leaked the reference for name {:#x}",
            name
        );
        drop(keepalive);

        // Re-registering the same thread must not leak the displaced entry.
        let registry = ThreadRegistry::new();
        let (handle, keepalive) = handle_and_keepalive_from_finished_thread();
        let name = handle.mach_port();
        let thread_id = handle.id();
        let before = mach_port_user_refs(name).expect("name allocated while handles live");
        registry.register(handle.clone(), "first".to_string(), flow_id, None, None);
        registry.register(handle, "second".to_string(), flow_id, None, None);
        assert_eq!(registry.len(), 1);
        registry.unregister(thread_id);
        assert_eq!(
            mach_port_user_refs(name),
            Some(before - 1),
            "overwriting an entry leaked the reference for name {:#x}",
            name
        );
        drop(keepalive);
    }
}
