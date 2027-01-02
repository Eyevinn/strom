//! Shared types for the Strom GStreamer flow engine.
//!
//! This crate contains domain models and API types shared between
//! the backend and frontend components.

/// Default port for the Strom backend server.
pub const DEFAULT_PORT: u16 = 8080;

/// Buffer age threshold for latency warnings (milliseconds).
/// Used by automatic buffer age probes and UI color indicators.
pub const BUFFER_AGE_WARNING_THRESHOLD_MS: u64 = 3000;

pub mod api;
pub mod audio_bridge;
pub mod audioprocessor;
pub mod auth;
pub mod block;
pub mod capabilities;
pub mod clock_health;
pub mod devtools;
pub mod discovery;
pub mod effects;
pub mod element;
pub mod env;
pub mod events;
pub mod flow;
pub mod media_download;
pub mod mediaplayer;
pub mod mixer;
pub mod network;
pub mod ports;
pub mod process_threads;
pub mod property_condition;
pub mod relay;
pub mod replay;
pub mod routing;
pub mod srt_relay;
pub mod srt_uri;
pub mod state;
pub mod stats;
pub mod stinger;
pub mod system_monitor;
pub mod tai;
pub mod tams;
pub mod thread_stats;
pub mod videoenc;
pub mod vision_mixer;
pub mod whep;
pub mod whip;

// Re-export commonly used types
pub use block::{
    common_audio_sample_rate_enum_values, common_video_framerate_enum_values,
    common_video_pixel_format_enum_values, common_video_resolution_enum_values,
    decklink_video_format_enum_values, parse_audio_channel_config, parse_common_audio_sample_rate,
    parse_resolution_string, AudioChannelConfig, BlockDefinition, BlockInstance, BlockListResponse,
    BlockResponse, CreateBlockRequest, EnumValue, ExposedProperty, ExternalPad, ExternalPads,
    PropertyCondition, PropertyMapping, PropertyType, COMMON_AUDIO_SAMPLE_RATES,
    COMMON_VIDEO_RESOLUTIONS, DECKLINK_VIDEO_FORMATS, DEFAULT_AES67_INPUT_BUFFER_DURATION_MS,
    DEFAULT_AUDIO_SAMPLE_RATE, DEFAULT_EFP_BUCKET_TIMEOUT, DEFAULT_EFP_HOL_TIMEOUT,
    DEFAULT_EFP_MTU, DEFAULT_OPUS_BITRATE, DEFAULT_OPUS_COMPLEXITY, DEFAULT_RTMP_LOCATION,
    DEFAULT_SRT_AUTO_RECONNECT, DEFAULT_SRT_INPUT_URI, DEFAULT_SRT_KEEP_LISTENING,
    DEFAULT_SRT_LATENCY_MS, DEFAULT_SRT_OUTPUT_URI, DEFAULT_SRT_WAIT_FOR_CONNECTION,
    DEFAULT_TS_ARRIVAL_MARGIN_MS, DEFAULT_TS_ARRIVAL_RETIMING,
};
pub use element::{Element, ElementId, Link, MediaType, PropertyValue};
pub use events::{AudioOutputMapping, ContainedFailure, StromEvent, WhipSessionEndReason};
pub use flow::{
    BlockHealth, BlockHealthCause, BlockHealthStatus, CpuAffinity, Flow, FlowId, ThreadPriority,
    ThreadPriorityStatus, WhipStallFault, WhipStallMedium,
};
pub use network::{
    Ipv4AddressInfo, Ipv6AddressInfo, NetworkInterfaceInfo, NetworkInterfacesResponse,
};
pub use ports::{
    AssignPortsRequest, CreateReservationRequest, PortEntry, PortInUse, PortPoolStatus,
    PortReservation, PortSpan, PortState, RenewReservationRequest,
};
pub use process_threads::{ProcessThreadCpu, ProcessThreadStats};
pub use state::PipelineState;
pub use stats::{
    BlockStats, BlockStatsResponse, FlowStats, FlowStatsAvailability, RtpJitterbufferStats,
    RtpSessionStats, StatMetadata, StatValue, Statistic,
};
pub use system_monitor::{GlRendererInfo, GpuStats, SystemStats};
pub use thread_stats::{ThreadCpuStats, ThreadStats};
