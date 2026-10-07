//! Block builder trait for runtime GStreamer element creation.

use crate::discovery::device::GstDeviceMap;
use crate::events::EventBroadcaster;
use crate::gst::SessionThreadConfig;
use crate::whip_registry::WhipRegistry;
use crate::whip_session_manager::WhipEndpointConfig;
use gstreamer as gst;
use gstreamer::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use strom_types::{
    block::{ExternalPads, StreamMode},
    element::ElementPadRef,
    BlockHealthCause, FlowId, PropertyValue,
};
use thiserror::Error;
use tracing::{debug, info, warn};

/// Apply an ICE transport policy to an element that owns its own webrtcbin.
///
/// `whipsink`, `whepsrc` and the webrtcsink-based `whipclientsink` /
/// `whepserversink` expose `ice-transport-policy` themselves and hand the value
/// to every webrtcbin they create, as they create it. That is more robust than
/// setting it on the child from a `deep-element-added` handler, which depends
/// on the child's name and on running before that session's pipeline leaves
/// READY — the last state in which webrtcbin accepts the property.
///
/// `whipserversrc` and `whepclientsrc` have no such property, so those blocks
/// still configure the child directly.
pub fn set_ice_transport_policy(element: &gst::Element, policy: &str, label: &str) {
    if !element.has_property("ice-transport-policy") {
        debug!(
            "{}: {} has no ice-transport-policy property, leaving it to the webrtcbin handler",
            label,
            element.name()
        );
        return;
    }

    element.set_property_from_str("ice-transport-policy", policy);
    info!(
        "{}: Set ice-transport-policy={} on {}",
        label,
        policy,
        element.name()
    );
}

/// Block property name for the per-block ICE transport policy override.
///
/// Exposed by the WHIP/WHEP blocks; an empty value inherits the server-wide
/// `server.ice_transport_policy` setting.
pub const ICE_TRANSPORT_POLICY_PROPERTY: &str = "ice_transport_policy";

/// Storage for dynamically created webrtcbin elements (e.g., from webrtcsink/whepserversink).
/// Maps block_id to a list of (consumer_id, webrtcbin) pairs.
pub type DynamicWebrtcbinStore = Arc<Mutex<HashMap<String, Vec<(String, gst::Element)>>>>;

#[derive(Error, Debug)]
pub enum BlockBuildError {
    #[error("GStreamer error: {0}")]
    GStreamer(#[from] gst::glib::Error),

    #[error("GStreamer boolean error: {0}")]
    BoolError(#[from] gst::glib::BoolError),

    #[error("Failed to create element: {0}")]
    ElementCreation(String),

    #[error("Failed to link elements: {0}")]
    LinkError(String),

    #[error("Invalid property: {0}")]
    InvalidProperty(String),

    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),

    #[error("{0}")]
    MissingPlugin(String),
}

/// Function type for connecting a block-specific bus message handler.
///
/// Takes the GStreamer bus, flow ID, and event broadcaster.
/// Returns a SignalHandlerId that identifies the connected handler.
/// Uses `connect_message` which allows multiple handlers (unlike `add_watch`).
pub type BusMessageConnectFn = Box<
    dyn FnOnce(&gst::Bus, FlowId, EventBroadcaster) -> gst::glib::SignalHandlerId + Send + Sync,
>;

/// Function type for setting up block-specific GLib element signal handlers.
///
/// Called at pipeline start with the flow ID and event broadcaster.
/// The GStreamer element(s) to connect signals on are captured in the closure during build time.
pub type ElementSetupFn = Box<dyn FnOnce(FlowId, EventBroadcaster) + Send + Sync>;

/// Work a block does when its flow is stopped, before the pipeline leaves
/// PLAYING. See [`BlockBuildContext::register_stop_drain`].
pub type StopDrainFn = Box<dyn FnOnce() + Send + Sync>;

/// A block that knows something about its own liveness that the flow's
/// stalled-pad-task scan cannot see.
///
/// That scan finds a branch whose pad task was paused, which is how a *blocked*
/// chain shows up. A chain that is simply never pushed to stalls nothing: every
/// element in it sits idle and `PLAYING`, and there is no paused task to find.
/// A block that can tell the difference reports it here.
///
/// Polled from the block health task; keep it cheap and free of GStreamer
/// object references, which would keep the pipeline alive past drop.
pub trait BlockLiveness: Send + Sync {
    /// `Some` when the block is running but not delivering what it was built
    /// to deliver.
    fn failure(&self) -> Option<LivenessFailure>;
}

/// A failure reported through `BlockLiveness`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LivenessFailure {
    /// Becomes `BlockHealth::detail`, so phrase it for an operator reading a
    /// log line.
    pub detail: String,
    /// Becomes `BlockHealth::causes`.
    pub causes: Vec<BlockHealthCause>,
}

/// WHIP endpoint registration info (for WHIP Input blocks).
#[derive(Debug, Clone)]
pub struct WhipEndpointInfo {
    /// The block instance ID that owns this endpoint
    pub block_id: String,
    /// The endpoint ID (user-configurable or auto-generated UUID)
    pub endpoint_id: String,
    /// The internal localhost port where whipserversrc is listening
    pub internal_port: u16,
    /// Stream mode (audio, video, or both)
    pub mode: StreamMode,
}

/// WHEP endpoint registration info.
#[derive(Debug, Clone)]
pub struct WhepEndpointInfo {
    /// The block instance ID that owns this endpoint
    pub block_id: String,
    /// The endpoint ID (user-configurable or auto-generated UUID)
    pub endpoint_id: String,
    /// The internal localhost port where whepserversink is listening
    pub internal_port: u16,
    /// Number of independent audio tracks exposed by this endpoint (0 = no audio)
    pub num_audio_tracks: usize,
    /// Number of independent video tracks exposed by this endpoint (0 = no video)
    pub num_video_tracks: usize,
}

/// The elements the flow's links point into, by element ID.
///
/// Block expansion fills it once it has resolved the flow's links, which is
/// after every block has been built and before any setup hook runs. A builder
/// takes a handle from [`BlockBuildContext::flow_link_targets`] and reads it
/// from its setup hook. It answers "does the flow link into this input?" even
/// for a link construction could not make yet, which waits for a sometimes pad
/// in `pending_links` and is not linked in GStreamer when the hooks run.
#[derive(Debug, Clone, Default)]
pub struct FlowLinkTargets(Arc<Mutex<HashSet<String>>>);

impl FlowLinkTargets {
    /// Whether a flow link points into the element with this ID.
    pub fn contains(&self, element_id: &str) -> bool {
        self.0
            .lock()
            .map(|set| set.contains(element_id))
            .unwrap_or(false)
    }

    /// Record that a flow link points into the element with this ID.
    pub fn insert(&self, element_id: impl Into<String>) {
        if let Ok(mut set) = self.0.lock() {
            set.insert(element_id.into());
        }
    }
}

/// Context provided to block builders during build.
///
/// Contains methods for blocks to register services, endpoints, or other
/// resources that need to be set up after the pipeline is created.
/// This allows blocks to interact with the broader system without
/// coupling BlockBuildResult to specific block types.
pub struct BlockBuildContext {
    /// WHEP endpoints queued for registration
    whep_endpoints: RefCell<Vec<WhepEndpointInfo>>,
    /// WHIP endpoints queued for registration
    whip_endpoints: RefCell<Vec<WhipEndpointInfo>>,
    /// WHIP endpoint configs queued for session manager registration
    whip_endpoint_configs: RefCell<Vec<(String, WhipEndpointConfig)>>,
    /// Per-block liveness reporters queued for the block health scan
    block_liveness: RefCell<Vec<(String, Arc<dyn BlockLiveness>)>>,
    /// ICE servers for WebRTC NAT traversal (STUN/TURN URLs)
    ice_servers: Vec<String>,
    /// ICE transport policy ("all" or "relay")
    ice_transport_policy: String,
    /// Storage for dynamically created webrtcbin elements (shared with PipelineManager).
    /// Used by blocks like WHEP Output that create webrtcbins dynamically via consumer-added.
    dynamic_webrtcbins: DynamicWebrtcbinStore,
    /// WHIP endpoint registry (optional, only set when WHIP blocks need it for element recreation)
    whip_registry: Option<WhipRegistry>,
    /// Element signal setup functions queued for connection at pipeline start
    element_setups: RefCell<Vec<ElementSetupFn>>,
    /// Drains queued to run when the pipeline is stopped
    stop_drains: RefCell<Vec<StopDrainFn>>,
    /// Thread priority config for dynamically created session pipelines (WHEP/WebRTC)
    session_thread_config: SessionThreadConfig,
    /// Live `gst::Device` map shared with the long-running `DeviceDiscovery`.
    /// Builders look up local capture devices through this instead of
    /// starting transient `DeviceMonitor` instances (which crash on
    /// macOS — see Local Input block).
    local_devices: GstDeviceMap,
    /// Elements the flow links into, filled by block expansion after the build.
    flow_link_targets: FlowLinkTargets,
    /// The configured SRT relays that `srt+relay://` URIs resolve to.
    srt_relays: Vec<strom_types::relay::RelayTarget>,
}

impl BlockBuildContext {
    /// Create a new build context with the given ICE servers.
    pub fn new(ice_servers: Vec<String>, ice_transport_policy: String) -> Self {
        Self {
            whep_endpoints: RefCell::new(Vec::new()),
            whip_endpoints: RefCell::new(Vec::new()),
            whip_endpoint_configs: RefCell::new(Vec::new()),
            block_liveness: RefCell::new(Vec::new()),
            ice_servers,
            ice_transport_policy,
            dynamic_webrtcbins: Arc::new(Mutex::new(HashMap::new())),
            whip_registry: None,
            element_setups: RefCell::new(Vec::new()),
            stop_drains: RefCell::new(Vec::new()),
            session_thread_config: SessionThreadConfig::new(),
            local_devices: Arc::new(Mutex::new(HashMap::new())),
            flow_link_targets: FlowLinkTargets::default(),
            srt_relays: Vec::new(),
        }
    }

    /// Create a new build context with shared dynamic webrtcbin storage.
    pub fn new_with_webrtcbin_store(
        ice_servers: Vec<String>,
        ice_transport_policy: String,
        dynamic_webrtcbins: DynamicWebrtcbinStore,
        whip_registry: Option<WhipRegistry>,
        session_thread_config: SessionThreadConfig,
        local_devices: GstDeviceMap,
    ) -> Self {
        Self {
            whep_endpoints: RefCell::new(Vec::new()),
            whip_endpoints: RefCell::new(Vec::new()),
            whip_endpoint_configs: RefCell::new(Vec::new()),
            block_liveness: RefCell::new(Vec::new()),
            ice_servers,
            ice_transport_policy,
            dynamic_webrtcbins,
            whip_registry,
            element_setups: RefCell::new(Vec::new()),
            stop_drains: RefCell::new(Vec::new()),
            session_thread_config,
            local_devices,
            flow_link_targets: FlowLinkTargets::default(),
            srt_relays: Vec::new(),
        }
    }

    /// Set the SRT relays that `srt+relay://` URIs resolve to.
    pub fn with_srt_relays(mut self, srt_relays: Vec<strom_types::relay::RelayTarget>) -> Self {
        self.srt_relays = srt_relays;
        self
    }

    /// Check and resolve an SRT block's `srt_uri` into the URI for its
    /// `srtsrc` or `srtsink`.
    ///
    /// The URI is trimmed and checked with
    /// [`strom_types::srt_uri::validate_srt_uri`] first: what GStreamer would
    /// read differently from how it is written (a key in the wrong case, a
    /// malformed escape, a raw `#`, a passphrase libsrt refuses, ...) fails
    /// the build here with a clear message, instead of libsrt silently running
    /// with other settings or failing later. Warnings (`latency` in the URI,
    /// which the block's own property overrides) are logged.
    ///
    /// Plain URIs then pass through; `srt+relay://<id>[@<relay>]` becomes a
    /// caller URI to the named relay (`default` without `@<relay>`), with the
    /// block's own role on the relay looked up from its definition id in
    /// [`strom_types::srt_relay::SRT_RELAY_BLOCKS`]. An unknown relay name
    /// fails the build with the configured names.
    pub fn resolve_srt_uri(
        &self,
        instance_id: &str,
        uri: &str,
        block_definition_id: &str,
    ) -> Result<String, BlockBuildError> {
        use strom_types::srt_relay::{resolve_srt_uri, srt_relay_role};
        use strom_types::srt_uri::validate_srt_uri;
        let role = srt_relay_role(block_definition_id).ok_or_else(|| {
            BlockBuildError::InvalidConfiguration(format!(
                "{block_definition_id} is not an SRT relay block"
            ))
        })?;
        // GStreamer accepts the URI only if it starts with `srt://` exactly.
        let uri = uri.trim();
        let warnings = validate_srt_uri(uri)
            .map_err(|e| BlockBuildError::InvalidProperty(format!("srt_uri: {e}")))?;
        for warning in warnings {
            warn!("{instance_id}: srt_uri: {warning}");
        }
        resolve_srt_uri(uri, role, &self.srt_relays)
            .map_err(|e| BlockBuildError::InvalidProperty(format!("srt_uri: {e}")))
    }

    /// The elements the flow links into. Empty while blocks build; block
    /// expansion fills it before any setup hook runs. See [`FlowLinkTargets`].
    pub fn flow_link_targets(&self) -> FlowLinkTargets {
        self.flow_link_targets.clone()
    }

    /// Look up a live local `gst::Device` (Video/Source or Audio/Source) by
    /// the same id that `/api/discovery/devices` returns.
    /// Returns `None` if no such device is currently known.
    pub fn local_device(&self, id: &str) -> Option<gst::Device> {
        self.local_devices.lock().ok()?.get(id).cloned()
    }

    /// Get the shared dynamic webrtcbin store.
    /// Use this to pass to callbacks that create webrtcbins dynamically.
    pub fn dynamic_webrtcbin_store(&self) -> DynamicWebrtcbinStore {
        Arc::clone(&self.dynamic_webrtcbins)
    }

    /// Get the WHIP endpoint registry (if available).
    pub fn whip_registry(&self) -> Option<&WhipRegistry> {
        self.whip_registry.as_ref()
    }

    /// Get the session thread config for installing thread priority on session pipelines.
    pub fn session_thread_config(&self) -> SessionThreadConfig {
        self.session_thread_config.clone()
    }

    /// Get the configured ICE servers.
    pub fn ice_servers(&self) -> &[String] {
        &self.ice_servers
    }

    /// Get the configured ICE transport policy ("all" or "relay").
    pub fn ice_transport_policy(&self) -> &str {
        &self.ice_transport_policy
    }

    /// Resolve the ICE transport policy for a single block.
    ///
    /// A block's own `ice_transport_policy` property wins over the server-wide
    /// setting. An empty value is the default and inherits the server setting,
    /// so a flow that never touches the property behaves exactly as before.
    /// "relay" forces that one block's candidates through the configured TURN
    /// server, without pushing every other WebRTC block onto TURN too.
    ///
    /// Anything that is neither "all" nor "relay" falls back to the server
    /// setting: the value reaches webrtcbin through `set_property_from_str`,
    /// which panics on a nick the enum does not know, and properties arrive
    /// over the API where any string is possible.
    pub fn resolve_ice_transport_policy(
        &self,
        properties: &HashMap<String, PropertyValue>,
    ) -> String {
        let requested = properties
            .get(ICE_TRANSPORT_POLICY_PROPERTY)
            .and_then(|v| match v {
                PropertyValue::String(s) => Some(s.trim()),
                _ => None,
            })
            .unwrap_or("");

        let resolved = match requested {
            "" => self.ice_transport_policy.clone(),
            "all" | "relay" => requested.to_string(),
            other => {
                warn!(
                    "Unknown ice_transport_policy '{}' on block, falling back to server setting '{}'",
                    other, self.ice_transport_policy
                );
                self.ice_transport_policy.clone()
            }
        };

        // Relay-only gathers nothing but TURN candidates, so a block without a
        // TURN server offers no candidates at all and never connects. Nothing
        // downstream reports this: the block builds, the flow starts, and the
        // connection simply never establishes.
        if resolved == "relay" && self.turn_server().is_none() {
            warn!(
                "ICE transport policy is 'relay' but no TURN server is configured in ice_servers — \
                 this block gathers no candidates and will not connect"
            );
        }

        resolved
    }

    /// Get the first STUN server URL (for GStreamer elements).
    /// Returns None if no STUN server configured.
    ///
    /// Note: GStreamer expects `stun://host:port` format (with double slashes),
    /// but standard STUN URIs use `stun:host`. This method normalizes the format.
    pub fn stun_server(&self) -> Option<String> {
        self.ice_servers
            .iter()
            .find(|s| s.starts_with("stun:"))
            .map(|s| {
                // GStreamer expects stun://host:port format
                // Convert stun:host:port to stun://host:port
                if !s.starts_with("stun://") {
                    format!("stun://{}", &s[5..])
                } else {
                    s.clone()
                }
            })
    }

    /// Get the first TURN server URL (for GStreamer elements).
    /// Returns None if no TURN server configured.
    ///
    /// Note: GStreamer expects `turn://user:pass@host` format (with double slashes),
    /// but standard TURN URIs use `turn:host`. This method normalizes the format.
    pub fn turn_server(&self) -> Option<String> {
        self.ice_servers
            .iter()
            .find(|s| s.starts_with("turn:") || s.starts_with("turns:"))
            .map(|s| {
                // GStreamer expects turn://user:pass@host format
                // Convert turn:user:pass@host to turn://user:pass@host
                if s.starts_with("turn:") && !s.starts_with("turn://") {
                    format!("turn://{}", &s[5..])
                } else if s.starts_with("turns:") && !s.starts_with("turns://") {
                    format!("turns://{}", &s[6..])
                } else {
                    s.clone()
                }
            })
    }

    /// Register a WHEP endpoint (called by WHEP Output blocks during build).
    ///
    /// The endpoint will be registered with the WhepRegistry after the pipeline starts.
    pub fn register_whep_endpoint(
        &self,
        block_id: &str,
        endpoint_id: &str,
        port: u16,
        num_audio_tracks: usize,
        num_video_tracks: usize,
    ) {
        self.whep_endpoints.borrow_mut().push(WhepEndpointInfo {
            block_id: block_id.to_string(),
            endpoint_id: endpoint_id.to_string(),
            internal_port: port,
            num_audio_tracks,
            num_video_tracks,
        });
    }

    /// Take all queued WHEP endpoint registrations.
    ///
    /// Called after block expansion to process the registrations.
    pub fn take_whep_endpoints(&self) -> Vec<WhepEndpointInfo> {
        self.whep_endpoints.borrow_mut().drain(..).collect()
    }

    /// Register a WHIP endpoint (called by WHIP Input blocks during build).
    ///
    /// The endpoint will be registered with the WhipRegistry after the pipeline starts.
    pub fn register_whip_endpoint(
        &self,
        block_id: &str,
        endpoint_id: &str,
        port: u16,
        mode: StreamMode,
    ) {
        self.whip_endpoints.borrow_mut().push(WhipEndpointInfo {
            block_id: block_id.to_string(),
            endpoint_id: endpoint_id.to_string(),
            internal_port: port,
            mode,
        });
    }

    /// Take all queued WHIP endpoint registrations.
    ///
    /// Called after block expansion to process the registrations.
    pub fn take_whip_endpoints(&self) -> Vec<WhipEndpointInfo> {
        self.whip_endpoints.borrow_mut().drain(..).collect()
    }

    /// Register a WHIP endpoint configuration for the session manager.
    ///
    /// Called by WHIP Input blocks during build to store the config needed
    /// for per-session whipserversrc creation.
    pub fn register_whip_endpoint_config(&self, endpoint_id: String, config: WhipEndpointConfig) {
        self.whip_endpoint_configs
            .borrow_mut()
            .push((endpoint_id, config));
    }

    /// Take all queued WHIP endpoint configs.
    ///
    /// Called after block expansion to register configs with the session manager.
    pub fn take_whip_endpoint_configs(&self) -> Vec<(String, WhipEndpointConfig)> {
        self.whip_endpoint_configs.borrow_mut().drain(..).collect()
    }

    /// Register a liveness reporter for a block instance.
    ///
    /// Called during build by blocks whose failure modes the stalled-pad-task
    /// scan cannot see; see `BlockLiveness`.
    pub fn register_block_liveness(&self, block_id: &str, reporter: Arc<dyn BlockLiveness>) {
        self.block_liveness
            .borrow_mut()
            .push((block_id.to_string(), reporter));
    }

    /// Take all queued block liveness reporters.
    pub fn take_block_liveness(&self) -> Vec<(String, Arc<dyn BlockLiveness>)> {
        self.block_liveness.borrow_mut().drain(..).collect()
    }

    /// Register an element signal setup function to be called at pipeline start.
    ///
    /// Use this to connect GLib signals on elements that need the event broadcaster
    /// (e.g., splitmuxsink's format-location signal for recording status).
    /// The GStreamer element(s) should be captured in the closure during build time.
    ///
    /// Runs after construction has linked every block and before the pipeline leaves
    /// NULL. Recorder requests its splitmuxsink pads here and needs both halves of that
    /// window; moving this call breaks it silently.
    pub fn register_element_setup(&self, setup: ElementSetupFn) {
        self.element_setups.borrow_mut().push(setup);
    }

    /// Take all queued element signal setup functions.
    ///
    /// Called after block expansion to process the setups.
    pub fn take_element_setups(&self) -> Vec<ElementSetupFn> {
        self.element_setups.borrow_mut().drain(..).collect()
    }

    /// Register work to run when the flow is stopped, while the pipeline is
    /// still PLAYING and data still flows.
    ///
    /// Stopping a flow sets the pipeline to NULL without EOS, so a muxer drops
    /// what it has taken in but not yet written. A block that writes files
    /// uses this to send EOS through its muxer and wait until the file is
    /// complete.
    ///
    /// - Drains run before the flow's WHIP sessions and Media Players are torn
    ///   down, with the bus watch still connected: bus handlers and error
    ///   reporting see what a drain causes, and an EOS reaching the pipeline
    ///   is not reported as the flow ending.
    /// - They run only if the pipeline is PLAYING and has not posted EOS. A
    ///   flow that never started or already ended runs none. An error the flow
    ///   keeps running after does not count as its end; after one that stopped
    ///   data without an EOS, a drain waits out its own bound.
    /// - Stopping a flow completes even if the HTTP request that asked for it
    ///   is dropped: the drains, and the teardown after them, are not
    ///   cancelled with it.
    /// - Drains of one flow run in parallel, each on its own plain OS thread,
    ///   outside the tokio runtime: `Handle::current()` and `block_on` panic
    ///   there. Capture a `tokio::runtime::Handle` at build time if the drain
    ///   needs async work.
    /// - A drain must bound its own wait (a few seconds). Stopping waits for
    ///   all of them together at most 10 s, then leaves the rest behind.
    /// - Graceful shutdown of the process (SIGINT/SIGTERM) runs the drains of
    ///   every running flow in parallel, at most 10 s in all, before it exits.
    ///   The flow is not stopped: one with auto-restart starts again with the
    ///   next process. Once shutdown begins no flow starts, and a flow stopped
    ///   meanwhile waits for the shutdown drains before its pipeline goes to
    ///   NULL. A pipeline dropped any other way runs none.
    pub fn register_stop_drain(&self, drain: StopDrainFn) {
        self.stop_drains.borrow_mut().push(drain);
    }

    /// Take all queued stop drains.
    pub fn take_stop_drains(&self) -> Vec<StopDrainFn> {
        self.stop_drains.borrow_mut().drain(..).collect()
    }
}

/// Result of building a block - contains GStreamer elements with namespaced IDs and link specifications.
pub struct BlockBuildResult {
    /// GStreamer elements with their namespaced IDs (format: "block_instance_id:internal_element_id")
    pub elements: Vec<(String, gst::Element)>,

    /// Internal links between elements using structured ElementPadRef (type-safe, no string parsing)
    pub internal_links: Vec<(ElementPadRef, ElementPadRef)>,

    /// Optional bus message handler connection function.
    /// If provided, this will be called when the pipeline starts to allow the block
    /// to register its own bus message handlers using `connect_message`.
    /// Multiple blocks can register handlers since `connect_message` allows multiple handlers.
    pub bus_message_handler: Option<BusMessageConnectFn>,

    /// Pad properties to apply after linking (element_id -> pad_name -> property_name -> value).
    /// Used for properties on request pads that are created during linking (e.g., mixer sink pads).
    pub pad_properties: HashMap<String, HashMap<String, HashMap<String, PropertyValue>>>,
}

/// Trait for building GStreamer elements from block instances.
///
/// Implementors create actual GStreamer elements at runtime based on block properties.
/// Elements are namespaced with the block instance ID to avoid conflicts.
pub trait BlockBuilder: Send + Sync {
    /// Build GStreamer elements for this block instance.
    ///
    /// # Arguments
    /// * `instance_id` - Unique ID for this block instance (used for namespacing)
    /// * `properties` - Property values from the block instance
    /// * `ctx` - Build context for registering services (WHEP endpoints, etc.)
    ///
    /// # Returns
    /// A vector of (element_id, gst::Element) tuples where element_id is already namespaced.
    fn build(
        &self,
        instance_id: &str,
        properties: &HashMap<String, PropertyValue>,
        ctx: &BlockBuildContext,
    ) -> Result<BlockBuildResult, BlockBuildError>;

    /// Compute the external pads for this block instance based on its properties.
    ///
    /// This allows blocks to have dynamic pads based on their configuration.
    /// If None is returned, the block's static definition pads will be used.
    ///
    /// # Arguments
    /// * `properties` - Property values from the block instance
    ///
    /// # Returns
    /// Optional ExternalPads if this block has dynamic pads, None to use static definition pads.
    fn get_external_pads(
        &self,
        _properties: &HashMap<String, PropertyValue>,
    ) -> Option<ExternalPads> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_with_server_policy(policy: &str) -> BlockBuildContext {
        BlockBuildContext::new(vec![], policy.to_string())
    }

    fn props(policy: Option<&str>) -> HashMap<String, PropertyValue> {
        let mut map = HashMap::new();
        if let Some(p) = policy {
            map.insert(
                ICE_TRANSPORT_POLICY_PROPERTY.to_string(),
                PropertyValue::String(p.to_string()),
            );
        }
        map
    }

    #[test]
    fn unset_policy_inherits_the_server_setting() {
        let ctx = ctx_with_server_policy("all");
        assert_eq!(ctx.resolve_ice_transport_policy(&props(None)), "all");
    }

    #[test]
    fn empty_policy_inherits_the_server_setting() {
        let ctx = ctx_with_server_policy("relay");
        assert_eq!(ctx.resolve_ice_transport_policy(&props(Some(""))), "relay");
    }

    #[test]
    fn block_policy_overrides_the_server_setting() {
        let ctx = ctx_with_server_policy("all");
        assert_eq!(
            ctx.resolve_ice_transport_policy(&props(Some("relay"))),
            "relay"
        );
    }

    #[test]
    fn block_policy_can_widen_a_relay_only_server() {
        let ctx = ctx_with_server_policy("relay");
        assert_eq!(ctx.resolve_ice_transport_policy(&props(Some("all"))), "all");
    }

    #[test]
    fn surrounding_whitespace_is_ignored() {
        let ctx = ctx_with_server_policy("all");
        assert_eq!(
            ctx.resolve_ice_transport_policy(&props(Some(" relay "))),
            "relay"
        );
    }

    /// The value reaches webrtcbin via `set_property_from_str`, which panics on
    /// an unknown nick — an API caller must not be able to trigger that.
    #[test]
    fn unknown_policy_falls_back_to_the_server_setting() {
        let ctx = ctx_with_server_policy("all");
        assert_eq!(
            ctx.resolve_ice_transport_policy(&props(Some("turn-only"))),
            "all"
        );
    }

    #[test]
    fn non_string_policy_falls_back_to_the_server_setting() {
        let ctx = ctx_with_server_policy("all");
        let mut map = HashMap::new();
        map.insert(
            ICE_TRANSPORT_POLICY_PROPERTY.to_string(),
            PropertyValue::Bool(true),
        );
        assert_eq!(ctx.resolve_ice_transport_policy(&map), "all");
    }
}
