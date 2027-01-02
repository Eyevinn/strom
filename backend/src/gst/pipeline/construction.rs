use super::{PipelineError, PipelineManager, QoSAggregator};
use crate::blocks::builtin::branch_guard::{
    branch_guard_mixer_output, branch_guard_mixer_output_flushing,
};
use crate::blocks::builtin::html_input;
use crate::blocks::BlockRegistry;
use crate::events::EventBroadcaster;
use crate::whip_registry::WhipRegistry;
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer_net as gst_net;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use strom_types::{BlockDefinition, Element, Flow, PipelineState};
use tracing::{debug, error, info, warn};

/// Whether `element` is a sink (its factory klass advertises "Sink").
fn is_sink_element(element: &gst::Element) -> bool {
    element
        .factory()
        .and_then(|f| f.metadata("klass").map(|k| k.contains("Sink")))
        .unwrap_or(false)
}

/// Install a probe on `pad` that drops upstream QoS events.
///
/// Used on qos-enabled sink pads to stop the per-buffer upstream QoS event
/// storm from propagating (and leaking) into the rest of the pipeline. See the
/// call site in `add_element` for the rationale. MPEG-TS/SRT Output uses it on
/// its `srtsink` too (#1876).
///
/// Returns `Handled`, not `Drop`. gstreamer-rs takes the event out of the
/// probe info and frees it itself either way; after `Drop`, GStreamer before
/// 1.26 then unrefs the (now NULL) event once more in
/// `gst_pad_push_event_unchecked` and logs `gst_mini_object_unref: assertion
/// 'mini_object != NULL' failed` — once per QoS event, i.e. per buffer at
/// every qos-enabled sink. `Handled` means "consumed by the probe": the core
/// does not touch the event again, and the push still counts as a success.
pub(crate) fn drop_upstream_qos_events(pad: &gst::Pad) {
    pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_pad, info| {
        if let Some(gst::PadProbeData::Event(ref event)) = info.data {
            if event.type_() == gst::EventType::Qos {
                return gst::PadProbeReturn::Handled;
            }
        }
        gst::PadProbeReturn::Pass
    });
}

/// Drop the upstream QoS events of `element` if it is a qos-enabled sink.
///
/// Blocks build their elements themselves and bypass `add_element`, so the
/// sinks they enable QoS on (RTMP, SRT) need this here as well. There it is
/// more than a leak: behind a muxer a sink's QoS events carry the running
/// time of whichever stream the muxer let through last. When the video
/// arrives late against the clock (a loaded mixer, a slow source), the muxer
/// times the video out and passes the audio, the sink reports the audio's
/// running time, and the encoder's `videoconvert` drops every video frame as
/// too late. The stream then carries no video at all for as long as the
/// video stays that far behind.
fn drop_sink_qos_events(element: &gst::Element) {
    if !is_sink_element(element) || !element.has_property("qos") || !element.property::<bool>("qos")
    {
        return;
    }
    for pad in element.sink_pads() {
        drop_upstream_qos_events(&pad);
    }
}

impl PipelineManager {
    /// Create a new pipeline from a flow definition. `srt_relays` are the
    /// configured SRT relays that `srt+relay://` URIs in SRT blocks resolve to.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        flow: &Flow,
        events: EventBroadcaster,
        _block_registry: &BlockRegistry,
        ice_servers: Vec<String>,
        ice_transport_policy: String,
        whip_registry: Option<WhipRegistry>,
        media_path: std::path::PathBuf,
        local_devices: crate::discovery::device::GstDeviceMap,
        srt_relays: Vec<strom_types::relay::RelayTarget>,
    ) -> Result<Self, PipelineError> {
        info!("Creating pipeline for flow: {} ({})", flow.name, flow.id);
        info!(
            "Flow has {} elements, {} blocks, {} links",
            flow.elements.len(),
            flow.blocks.len(),
            flow.links.len()
        );

        let pipeline = gst::Pipeline::builder()
            .name(format!("flow-{}", flow.id))
            .build();
        info!("Created GStreamer pipeline object");

        // Create shared storage for dynamically created webrtcbins (from consumer-added callbacks)
        let dynamic_webrtcbins: crate::blocks::DynamicWebrtcbinStore =
            Arc::new(Mutex::new(HashMap::new()));

        // Create shared thread config for session pipelines (populated in start())
        let session_thread_config = crate::gst::SessionThreadConfig::new();

        let probe_manager =
            crate::gst::buffer_age_probe::ProbeManager::new(flow.id, events.clone());

        let mut manager = Self {
            flow_id: flow.id,
            flow_name: flow.name.clone(),
            pipeline,
            elements: HashMap::new(),
            events,
            pending_links: Vec::new(),
            unformed_links: Default::default(),
            properties: flow.properties.clone(),
            pad_properties: HashMap::new(),
            block_message_handlers: Vec::new(),
            start_errors: Default::default(),
            bus_signal_watches: 0,
            block_message_connect_fns: Vec::new(),
            element_setup_fns: Vec::new(),
            stop_drain_fns: Vec::new(),
            absolute_pts_warning: None,
            stopping: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            flow_ended: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            thread_priority_state: None,
            thread_registry: None,
            gl_watch: None,
            assigned_cpus: None,
            session_thread_config: session_thread_config.clone(),
            cached_state: std::sync::Arc::new(std::sync::RwLock::new(PipelineState::Null)),
            qos_aggregator: QoSAggregator::new(),
            qos_broadcast_task: None,
            block_health: std::sync::Arc::new(std::sync::RwLock::new(Vec::new())),
            block_health_task: None,
            ptp_clock: None,
            ptp_stats: std::sync::Arc::new(std::sync::RwLock::new(None)),
            ntp_clock: None,
            ptp_stats_callback: None,
            dynamic_pad_tees: std::sync::Arc::new(std::sync::RwLock::new(HashMap::new())),
            whep_endpoints: Vec::new(),
            whip_endpoints: Vec::new(),
            whip_session_manager: None,
            session_watches: Vec::new(),
            whip_endpoint_configs: Vec::new(),
            dynamic_webrtcbins: Arc::clone(&dynamic_webrtcbins),
            thumbnail_taps: crate::gst::new_tap_store(),
            thumbnail_deactivation_task: None,
            probe_manager,
            blocks: flow.blocks.clone(),
            block_definitions: HashMap::new(),
            volume_ramps: crate::gst::volume_ramp::VolumeRampManager::new(),
            return_taps: Default::default(),
            null_state_wedged: false,
        };

        // Expand blocks into GStreamer elements
        info!("Starting block expansion (block_in_place)...");
        let flow_id = flow.id;
        let blocks_for_defs = flow.blocks.clone();
        let registry_ref = _block_registry;
        let (expanded, block_definitions) = tokio::task::block_in_place(|| {
            info!("Inside block_in_place, calling block_on...");
            tokio::runtime::Handle::current().block_on(async {
                info!("Inside block_on, calling expand_blocks...");
                let result = super::super::block_expansion::expand_blocks(
                    &blocks_for_defs,
                    &flow.links,
                    &flow_id,
                    &media_path,
                    ice_servers,
                    ice_transport_policy,
                    dynamic_webrtcbins,
                    whip_registry,
                    session_thread_config,
                    local_devices,
                    srt_relays,
                )
                .await;
                info!("expand_blocks completed");

                // Resolve block definitions for automatic probe attachment
                let mut defs: HashMap<String, BlockDefinition> = HashMap::new();
                for block in &blocks_for_defs {
                    if !defs.contains_key(&block.block_definition_id) {
                        if let Some(def) = registry_ref.get_by_id(&block.block_definition_id).await
                        {
                            defs.insert(block.block_definition_id.clone(), def);
                        }
                    }
                }

                result.map(|expanded| (expanded, defs))
            })
        })?;
        info!("Block expansion completed");
        manager.block_definitions = block_definitions;

        // Add regular elements from flow
        debug!(
            "Adding {} regular elements from flow...",
            flow.elements.len()
        );
        for (idx, element) in flow.elements.iter().enumerate() {
            debug!(
                "Adding element {}/{}: {} (type: {})",
                idx + 1,
                flow.elements.len(),
                element.id,
                element.element_type
            );
            manager.add_element(element)?;
            debug!("Successfully added element: {}", element.id);
        }
        debug!("All regular elements added");

        // Add GStreamer elements from expanded blocks
        let block_element_count = expanded.gst_elements.len();
        debug!("Adding {} block elements...", block_element_count);
        let mut idx = 0;
        for (element_id, gst_element) in expanded.gst_elements {
            idx += 1;
            debug!(
                "Adding block element {}/{}: {}",
                idx, block_element_count, element_id
            );
            manager.pipeline.add(&gst_element).map_err(|e| {
                PipelineError::ElementCreation(format!(
                    "Failed to add block element {} to pipeline: {}",
                    element_id, e
                ))
            })?;
            drop_sink_qos_events(&gst_element);
            manager.elements.insert(element_id.clone(), gst_element);
            debug!("Successfully added block element: {}", element_id);
        }
        debug!("All block elements added");

        // Store bus message handler connection functions from blocks
        debug!(
            "Storing {} bus message handler(s) from blocks",
            expanded.bus_message_handlers.len()
        );
        manager.block_message_connect_fns = expanded.bus_message_handlers;

        // Store element signal setup functions from blocks
        if !expanded.element_setups.is_empty() {
            debug!(
                "Storing {} element signal setup(s) from blocks",
                expanded.element_setups.len()
            );
        }
        manager.element_setup_fns = expanded.element_setups;
        manager.stop_drain_fns = expanded.stop_drains;

        // Merge pad properties from blocks with existing pad properties
        info!(
            "Merging {} element(s) with pad properties from blocks",
            expanded.pad_properties.len()
        );
        if !expanded.pad_properties.is_empty() {
            for (elem_id, pads) in &expanded.pad_properties {
                info!("Element {}: {} pad(s) with properties", elem_id, pads.len());
            }
        }
        manager.pad_properties.extend(expanded.pad_properties);

        // Store WHEP endpoints from blocks
        if !expanded.whep_endpoints.is_empty() {
            info!(
                "Storing {} WHEP endpoint(s) from blocks",
                expanded.whep_endpoints.len()
            );
        }
        manager.whep_endpoints = expanded.whep_endpoints;

        // Store WHIP endpoints from blocks
        if !expanded.whip_endpoints.is_empty() {
            info!(
                "Storing {} WHIP endpoint(s) from blocks",
                expanded.whip_endpoints.len()
            );
        }
        manager.whip_endpoints = expanded.whip_endpoints;
        manager.whip_endpoint_configs = expanded.whip_endpoint_configs;
        manager.session_watches = expanded.session_watches;

        // Analyze links and auto-insert tee elements where needed
        // Each consumer of a mixer's outputs gets a guard first, so the
        // tee, if one is needed, feeds the guards (#1429).
        let guarded = Self::guard_mixer_output_consumers(expanded.links, &flow.blocks);
        for guard_id in &guarded.guards {
            let contain_flushing = guarded.contain_flushing.contains(guard_id);
            manager.add_mixer_output_guard(guard_id, contain_flushing)?;
        }
        let all_links = manager.drop_repeated_links(&guarded.links);
        debug!("Analyzing links and inserting tee elements if needed...");
        let processed_links = Self::insert_tees_if_needed(&all_links);
        info!(
            "Link analysis complete: {} links, {} tees",
            processed_links.links.len(),
            processed_links.tees.len()
        );

        // Create tee elements
        info!("Creating {} tee elements...", processed_links.tees.len());
        for (idx, tee_id) in processed_links.tees.keys().enumerate() {
            info!(
                "Creating tee {}/{}: {}",
                idx + 1,
                processed_links.tees.len(),
                tee_id
            );
            manager.add_tee_element(tee_id)?;
            info!("Successfully created tee: {}", tee_id);
        }
        info!("All tee elements created");

        // Link elements according to processed links
        debug!("Linking {} elements...", processed_links.links.len());
        for (idx, link) in processed_links.links.iter().enumerate() {
            debug!(
                "Linking {}/{}: {} -> {}",
                idx + 1,
                processed_links.links.len(),
                link.from,
                link.to
            );
            if let Err(e) = manager.try_link_elements(link) {
                info!(
                    "Could not link immediately: {} -> {} (error: {}). Will retry when pad becomes available.",
                    link.from, link.to, e
                );
                // Nothing retries a link whose source pad is already there.
                let (from_ref, _) = link.to_pad_refs();
                let pad_name = from_ref.pad_name.as_deref().unwrap_or("src");
                if manager
                    .elements
                    .get(&from_ref.element_id)
                    .is_some_and(|src| Self::source_pad_is_available(src, pad_name))
                {
                    let declared = Self::declared_link(link, &processed_links.tees);
                    // The failure lands on the block this end belongs to (a
                    // guard is named for the consumer); the message names the
                    // link the flow declares.
                    let block = super::health::owning_block(&declared.to_pad_refs().0.element_id)
                        .to_string();
                    manager.unformed_links.record_for_block(
                        &block,
                        &Self::unguarded_link(declared, &guarded.guards, &all_links),
                        pad_name,
                        false,
                    );
                }
                // Store as pending link
                manager.pending_links.push(link.clone());
            } else {
                info!("Successfully linked: {} -> {}", link.from, link.to);
            }
        }
        debug!(
            "Linking phase complete ({} pending links)",
            manager.pending_links.len()
        );

        // Set up dynamic pad handlers for all elements that might have dynamic pads
        debug!("Setting up dynamic pad handlers...");
        manager.setup_dynamic_pad_handlers(&processed_links.tees);
        debug!("Dynamic pad handlers set up");

        // Note: Pad properties are applied in start() after reaching READY state
        // This ensures aggregator request pads are fully initialized before accessing them

        // Enable QoS on all pads (both with and without user-defined properties)
        debug!("Enabling QoS on all pads...");
        manager.enable_qos_on_all_pads();
        debug!("QoS enabled on all pads");

        // Note: Bus watch is set up when pipeline starts, not here
        info!("Pipeline created successfully for flow: {}", flow.name);
        Ok(manager)
    }

    /// Add an element to the pipeline.
    pub(super) fn add_element(&mut self, element_def: &Element) -> Result<(), PipelineError> {
        debug!(
            "Creating element {} (type: {})",
            element_def.id, element_def.element_type
        );

        // Loading the qsv plugin crashes on some Intel drivers (#1163).
        if let Some(refusal) = crate::gst::qsv_refusal(&element_def.element_type) {
            error!("Refusing element {}: {}", element_def.id, refusal);
            return Err(PipelineError::ElementCreation(format!(
                "{}: {}",
                element_def.id, refusal
            )));
        }

        // Create the element
        let element = gst::ElementFactory::make(&element_def.element_type)
            .name(&element_def.id)
            .build()
            .map_err(|e| {
                error!("Failed to create element {}: {}", element_def.id, e);
                PipelineError::ElementCreation(format!(
                    "{}: {} - {}",
                    element_def.id, element_def.element_type, e
                ))
            })?;

        // Enable QoS by default if the element supports it. QoS drop statistics
        // are surfaced as StromEvent::QoSStats; they come from QoS *bus messages*
        // (posted by sinks on dropped buffers), not from the upstream QoS *events*.
        if element.has_property("qos") {
            element.set_property("qos", true);
            debug!("Enabled QoS on element {}", element_def.id);

            // A qos-enabled sink emits one upstream QoS event per buffer. These
            // events are not freed by every element in the WebRTC/RTP receive
            // chains and accumulate — a per-buffer GstEvent leak that slowly eats
            // memory (~580 leaked QoS events/s measured under load). They serve no
            // purpose propagating upstream in our pipelines (a live source cannot
            // be throttled by a local QoS event), and dropping them does not
            // affect QoSStats (bus-message based). Kill them at the source: drop
            // the upstream QoS events on the sink's own sink pad.
            if is_sink_element(&element) {
                if let Some(sink_pad) = element.static_pad("sink") {
                    drop_upstream_qos_events(&sink_pad);
                }
            }
        }

        // Default is-live=true for test sources (unless explicitly set by user)
        if (element_def.element_type == "videotestsrc"
            || element_def.element_type == "audiotestsrc")
            && !element_def.properties.contains_key("is-live")
        {
            element.set_property("is-live", true);
            debug!("Enabled is-live on test source {}", element_def.id);
        }

        // A raw cefsrc gets a browser context of its own, the same as the HTML
        // Input block, so HTML sources in different flows do not share a
        // cookie jar. A flow that sets isolated-context itself decides.
        if element_def.element_type == "cefsrc"
            && !element_def
                .properties
                .contains_key(html_input::ISOLATED_CONTEXT_PROPERTY)
        {
            let flow_id = self.flow_id.to_string();
            html_input::isolate_browser(
                &element,
                &format!("cefsrc {} in flow {}", element_def.id, flow_id),
                |root| html_input::element_profile_dir(root, &flow_id, &element_def.id),
            );
        }

        // Strict about this machine and its network unless the flow says
        // otherwise, the same default as the HTML Input block.
        if element_def.element_type == "cefsrc"
            && !element_def
                .properties
                .contains_key(html_input::CEFSRC_STRICT_NETWORK_PROPERTY)
        {
            html_input::restrict_network(
                &element,
                &format!("cefsrc {} in flow {}", element_def.id, self.flow_id),
                true,
            );
        }

        // Set properties
        if !element_def.properties.is_empty() {
            debug!(
                "Setting {} properties for element {}",
                element_def.properties.len(),
                element_def.id
            );
        }
        for (prop_name, prop_value) in &element_def.properties {
            // Pipeline isn't running yet — no stream-time available — so any
            // volume_ramp routing inside set_property falls back to a direct
            // set. Pass None to make that explicit.
            self.set_property(&element, &element_def.id, prop_name, prop_value, None)?;
        }

        // Named once its URL is final, so remote control can find its page.
        if element_def.element_type == "cefsrc" {
            crate::cef_pages::name_page(
                &element,
                crate::cef_pages::PageOwner::Element {
                    flow_id: self.flow_id,
                    element_id: element_def.id.clone(),
                },
            );
        }

        // Store pad properties for later application (after pads are created)
        if !element_def.pad_properties.is_empty() {
            debug!(
                "Storing {} pad properties for element {}",
                element_def.pad_properties.len(),
                element_def.id
            );
            self.pad_properties
                .insert(element_def.id.clone(), element_def.pad_properties.clone());
        }

        // Add to pipeline
        self.pipeline.add(&element).map_err(|e| {
            error!("Failed to add {} to pipeline: {}", element_def.id, e);
            PipelineError::ElementCreation(format!(
                "Failed to add {} to pipeline: {}",
                element_def.id, e
            ))
        })?;

        self.elements.insert(element_def.id.clone(), element);
        Ok(())
    }

    /// Add the guard that stands between a vision mixer's output and one of
    /// its consumers (#1429).
    ///
    /// `guard_id` starts with the consumer's id, not the mixer's: Open Live
    /// attributes a warning to the part before the first colon, and ends the
    /// production on an error from the mixer's block. The guard posts one
    /// warning when it latches, which the bus handler sends as a
    /// `PipelineWarning`, and stays off until the flow restarts.
    pub(super) fn add_mixer_output_guard(
        &mut self,
        guard_id: &str,
        contain_flushing: bool,
    ) -> Result<(), PipelineError> {
        debug!("Creating mixer output guard: {}", guard_id);

        let made = if contain_flushing {
            branch_guard_mixer_output_flushing(guard_id)
        } else {
            branch_guard_mixer_output(guard_id)
        };
        let guard = made.map_err(|e| {
            PipelineError::ElementCreation(format!("Failed to create guard {}: {}", guard_id, e))
        })?;

        self.pipeline.add(&guard).map_err(|e| {
            PipelineError::ElementCreation(format!(
                "Failed to add guard {} to pipeline: {}",
                guard_id, e
            ))
        })?;

        self.elements.insert(guard_id.to_string(), guard);
        Ok(())
    }

    /// Add a tee element to the pipeline.
    pub(super) fn add_tee_element(&mut self, tee_id: &str) -> Result<(), PipelineError> {
        debug!("Creating auto-inserted tee element: {}", tee_id);

        let tee = gst::ElementFactory::make("tee")
            .name(tee_id)
            .build()
            .map_err(|e| {
                PipelineError::ElementCreation(format!("Failed to create tee {}: {}", tee_id, e))
            })?;

        // Configure tee to allow branches to not be linked without affecting other branches
        // This prevents one branch from blocking others when it goes to PAUSED
        tee.set_property("allow-not-linked", true);

        self.pipeline.add(&tee).map_err(|e| {
            PipelineError::ElementCreation(format!(
                "Failed to add tee {} to pipeline: {}",
                tee_id, e
            ))
        })?;

        self.elements.insert(tee_id.to_string(), tee);
        Ok(())
    }

    /// Configure the pipeline clock based on flow properties.
    ///
    /// For direct media timing (AES67), we always set:
    /// - base_time = 0
    /// - start_time = None (GST_CLOCK_TIME_NONE)
    ///
    /// This ensures that RTP timestamps directly correspond to the reference clock,
    /// which is required for `a=mediaclk:direct=0` signaling in SDP (RFC 7273).
    pub(super) fn configure_clock(&mut self) -> Result<(), PipelineError> {
        use strom_types::flow::GStreamerClockType;

        match self.properties.clock_type {
            GStreamerClockType::Ptp => {
                let domain = self.properties.ptp_domain.unwrap_or(0);
                info!(
                    "Configuring PTP clock for pipeline '{}' with domain {}",
                    self.flow_name, domain
                );

                // Initialize PTP clock (on all interfaces)
                // This is a global init, so it's OK if it was already initialized
                if let Err(e) = gst_net::PtpClock::init(None, &[]) {
                    warn!(
                        "PTP clock initialization warning (may already be initialized): {}",
                        e
                    );
                }

                // Create a PTP clock instance for this domain
                let ptp_clock = gst_net::PtpClock::new(None, domain as u32).map_err(|e| {
                    PipelineError::StateChange(format!("Failed to create PTP clock: {}", e))
                })?;

                // Force the pipeline to use the PTP clock (use_clock, not set_clock!)
                // use_clock() forces the pipeline to always use this clock, even if
                // other clock providers are added. set_clock() would allow the pipeline
                // to auto-select a different clock during state changes.
                self.pipeline.use_clock(Some(&ptp_clock));

                // Log initial PTP state
                let synced = ptp_clock.is_synced();
                let gm_id = ptp_clock.grandmaster_clock_id();
                let master_id = ptp_clock.master_clock_id();
                info!(
                    "PTP clock configured: domain={}, synced={}, grandmaster={}, master={}",
                    domain,
                    synced,
                    strom_types::flow::PtpInfo::format_clock_id(gm_id),
                    strom_types::flow::PtpInfo::format_clock_id(master_id)
                );

                // Set up callback for grandmaster changes
                let flow_name = self.flow_name.clone();
                ptp_clock.connect_grandmaster_clock_id_notify(move |clock| {
                    let gm_id = clock.grandmaster_clock_id();
                    let synced = clock.is_synced();
                    info!(
                        "[{}] PTP grandmaster changed: {}, synced={}",
                        flow_name,
                        strom_types::flow::PtpInfo::format_clock_id(gm_id),
                        synced
                    );
                });

                // Store PTP clock reference for later queries
                self.ptp_clock = Some(ptp_clock);

                // Set up PTP statistics callback
                let ptp_stats = self.ptp_stats.clone();
                let stats_flow_name = self.flow_name.clone();
                let stats_domain = domain;
                let stats_callback = gst_net::PtpClock::add_statistics_callback(
                    move |callback_domain, stats| {
                        // Only process stats for our domain
                        if callback_domain != stats_domain {
                            return glib::ControlFlow::Continue;
                        }

                        // Check if this is a TIME_UPDATED event (has the fields we want)
                        let name = stats.name();
                        if name == "GstPtpStatisticsTimeUpdated" {
                            // Extract statistics from the GstStructure
                            let mean_path_delay_ns = stats.get::<u64>("mean-path-delay-avg").ok();
                            let clock_offset_ns = stats.get::<i64>("discontinuity").ok();
                            let r_squared = stats.get::<f64>("r-squared").ok();
                            let clock_rate = stats.get::<f64>("rate").ok();

                            // Update stored stats
                            if let Ok(mut guard) = ptp_stats.write() {
                                let now = std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0);

                                *guard = Some(strom_types::flow::PtpStats {
                                    mean_path_delay_ns,
                                    clock_offset_ns,
                                    r_squared,
                                    clock_rate,
                                    last_update: Some(now),
                                });
                            }

                            // Log significant clock corrections (> 100µs)
                            if let Some(offset) = clock_offset_ns {
                                if offset.abs() > 100_000 {
                                    tracing::debug!(
                                        "[{}] PTP clock correction: {}µs, path_delay: {}µs, r²: {:.4}",
                                        stats_flow_name,
                                        offset / 1000,
                                        mean_path_delay_ns.unwrap_or(0) / 1000,
                                        r_squared.unwrap_or(0.0)
                                    );
                                }
                            }
                        }

                        glib::ControlFlow::Continue
                    },
                );
                self.ptp_stats_callback = Some(stats_callback);
                info!("PTP statistics callback registered for domain {}", domain);
            }
            GStreamerClockType::Monotonic => {
                info!("Using Monotonic clock for pipeline '{}'", self.flow_name);
                // SystemClock::obtain() returns the global singleton (default clock-type=MONOTONIC).
                // Safe to reuse here because we never modify clock-type on the singleton —
                // other clock types create fresh SystemClock instances below.
                let clock = gst::SystemClock::obtain();
                self.pipeline.use_clock(Some(&clock));
            }
            GStreamerClockType::Realtime => {
                info!(
                    "Using Realtime (UTC) clock for pipeline '{}'",
                    self.flow_name
                );
                // Create a NEW SystemClock instance instead of using the singleton;
                // setting `clock-type` on the singleton would break every other pipeline
                // that holds a reference to it (Monotonic flows would suddenly see UTC).
                let clock: gst::SystemClock = glib::Object::builder()
                    .property("clock-type", gst::ClockType::Realtime)
                    .build();
                self.pipeline.use_clock(Some(&clock));
            }
            GStreamerClockType::Tai => {
                info!("Using TAI clock for pipeline '{}'", self.flow_name);
                // Create a NEW SystemClock instance; see Realtime branch for rationale.
                let clock: gst::SystemClock = glib::Object::builder()
                    .property("clock-type", gst::ClockType::Tai)
                    .build();
                self.pipeline.use_clock(Some(&clock));
            }
            GStreamerClockType::Ntp => {
                let server = self
                    .properties
                    .ntp_server
                    .clone()
                    .unwrap_or_else(|| "pool.ntp.org".to_string());
                let port = self.properties.ntp_port.unwrap_or(123);
                info!(
                    "Using NTP clock for pipeline '{}' (server={}, port={})",
                    self.flow_name, server, port
                );

                let ntp_clock = gst_net::NtpClock::new(
                    Some(&format!("strom-ntp-{}", self.flow_name)),
                    &server,
                    port as i32,
                    gst::ClockTime::ZERO,
                );
                self.pipeline.use_clock(Some(&ntp_clock));
                self.ntp_clock = Some(ntp_clock);
            }
        }

        // Independent of direct media timing: blocks that write or read absolute
        // timestamps need a clock whose time means something off this machine.
        self.absolute_pts_warning = absolute_pts_warning_for_blocks(
            &self.flow_name,
            self.properties.clock_type,
            &self.blocks,
        );
        if let Some(message) = &self.absolute_pts_warning {
            warn!("{}", message);
        }

        // Direct media timing (opt-in per flow). When enabled, the pipeline's
        // base_time is forced to zero and start_time disabled so buffer PTS
        // corresponds directly to the selected pipeline clock — required for
        // AES67 (`mediaclk:direct=0`) whether the reference is PTP or a
        // `phc2sys`-disciplined TAI system clock. Not appropriate for pipelines
        // that include elements assuming `running_time` starts near zero
        // (MPEG-TS demuxers, WHEP session sinks, etc.).
        if self.properties.effective_direct_media_timing() {
            if !self.properties.clock_type.supports_wall_clock_pts() {
                warn!(
                    "Pipeline '{}': direct_media_timing=true but clock_type={:?} does not expose a wall-clock; direct timing is unlikely to be useful here",
                    self.flow_name, self.properties.clock_type
                );
            }
            self.pipeline.set_base_time(gst::ClockTime::ZERO);
            self.pipeline.set_start_time(gst::ClockTime::NONE);
            info!(
                "Pipeline '{}' configured for direct media timing: base_time=0, start_time=None",
                self.flow_name
            );
        }

        Ok(())
    }
}

/// The warning for a flow's blocks: asks each block's builder whether it declares
/// absolute timestamps (`BlockBuilder::uses_absolute_timestamps`) and builds the
/// message from the declaring block ids. A block type with no builtin builder
/// (a user-defined block) is skipped, with a `debug!`.
fn absolute_pts_warning_for_blocks(
    flow_name: &str,
    clock_type: strom_types::flow::GStreamerClockType,
    blocks: &[strom_types::block::BlockInstance],
) -> Option<String> {
    let mut declaring: Vec<&str> = Vec::new();
    for block in blocks {
        match crate::blocks::builtin::get_builder(&block.block_definition_id) {
            Some(builder) => {
                if builder.uses_absolute_timestamps(&block.properties) {
                    declaring.push(block.id.as_str());
                }
            }
            None => debug!(
                "Flow '{}': block '{}' ({}) has no built-in builder; not checked for absolute timestamps",
                flow_name, block.id, block.block_definition_id
            ),
        }
    }
    absolute_pts_clock_warning(flow_name, clock_type, &declaring)
}

/// The warning for a flow whose clock type cannot carry wall-clock PTS while
/// blocks declare that they write or read absolute timestamps. `None` when no
/// block declares or the clock type supports wall-clock PTS.
fn absolute_pts_clock_warning(
    flow_name: &str,
    clock_type: strom_types::flow::GStreamerClockType,
    declaring_block_ids: &[&str],
) -> Option<String> {
    if declaring_block_ids.is_empty() || clock_type.supports_wall_clock_pts() {
        return None;
    }
    Some(format!(
        "Flow '{}': clock_type={:?} has no wall-clock time, but block(s) [{}] write or read \
         absolute timestamps. Those timestamps are local to this machine (seconds since boot) \
         and mean nothing elsewhere. Use realtime, tai, ntp or ptp for this flow.",
        flow_name,
        clock_type,
        declaring_block_ids.join(", ")
    ))
}

#[cfg(test)]
mod absolute_pts_tests {
    use super::{absolute_pts_clock_warning, absolute_pts_warning_for_blocks};
    use strom_types::flow::GStreamerClockType;

    #[test]
    fn warns_only_when_a_block_declares_and_the_clock_has_no_wall_clock() {
        for clock in GStreamerClockType::all() {
            let none = absolute_pts_clock_warning("f", *clock, &[]);
            assert!(none.is_none(), "{clock:?}: no declaring block, no warning");

            let some = absolute_pts_clock_warning("f", *clock, &["ts1", "rx"]);
            assert_eq!(
                some.is_some(),
                !clock.supports_wall_clock_pts(),
                "{clock:?}: warning iff the clock has no wall-clock time"
            );
        }
    }

    fn instance(id: &str, definition: &str) -> strom_types::block::BlockInstance {
        strom_types::block::BlockInstance {
            id: id.to_string(),
            block_definition_id: definition.to_string(),
            name: None,
            properties: std::collections::HashMap::new(),
            position: strom_types::block::Position { x: 0.0, y: 0.0 },
            runtime_data: None,
            computed_external_pads: None,
        }
    }

    #[test]
    fn block_lookup_finds_reference_timestamp_and_skips_unknown_types() {
        let blocks = [
            instance("user", "user.custom_block"),
            instance("ts1", "builtin.reference_timestamp"),
        ];
        let msg = absolute_pts_warning_for_blocks("f", GStreamerClockType::Monotonic, &blocks)
            .expect("reference timestamp on monotonic warns");
        assert!(msg.contains("[ts1]"), "{msg}");
        assert!(!msg.contains("user"), "{msg}");
        assert!(
            absolute_pts_warning_for_blocks("f", GStreamerClockType::Realtime, &blocks).is_none()
        );
    }

    #[test]
    fn warning_names_flow_clock_and_declaring_blocks() {
        let msg =
            absolute_pts_clock_warning("my-flow", GStreamerClockType::Monotonic, &["ts1", "rx"])
                .expect("monotonic with a declaring block warns");
        assert!(msg.contains("my-flow"), "{msg}");
        assert!(msg.contains("Monotonic"), "{msg}");
        assert!(msg.contains("ts1, rx"), "{msg}");
    }
}
