//! Block definitions and instances for reusable element groupings.

pub use crate::property_condition::{
    effective_properties, write_refusal, IgnoredValue, PropertyCondition,
};
use crate::{discovery::DeviceCategory, MediaType, PropertyValue};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, HashMap};

/// Enum value with optional label for display
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct EnumValue {
    /// The actual value stored/used
    pub value: String,

    /// Optional human-readable label for UI display
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,

    /// Offer this value only while the condition holds. A stored value whose
    /// condition is false fails the block build. See [`PropertyCondition`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_when: Option<PropertyCondition>,
}

/// Stream content selector for blocks that handle both audio and video.
///
/// Used by blocks like WHEP, WHIP, and DeckLink Input to indicate which
/// kinds of media tracks the block should expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    /// Audio only
    Audio,
    /// Video only
    Video,
    /// Both audio and video
    #[default]
    AudioVideo,
}

impl StreamMode {
    pub fn has_audio(&self) -> bool {
        matches!(self, StreamMode::Audio | StreamMode::AudioVideo)
    }

    pub fn has_video(&self) -> bool {
        matches!(self, StreamMode::Video | StreamMode::AudioVideo)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            StreamMode::Audio => "audio",
            StreamMode::Video => "video",
            StreamMode::AudioVideo => "audio_video",
        }
    }

    /// Parse a stream mode from a string. Unknown values fall back to `Video`
    /// (preserves the historical WHEP default).
    pub fn parse(s: &str) -> Self {
        match s {
            "audio" => StreamMode::Audio,
            "audio_video" => StreamMode::AudioVideo,
            _ => StreamMode::Video,
        }
    }
}

/// Property type enumeration for exposed properties
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "lowercase")]
pub enum PropertyType {
    #[default]
    String,
    Multiline,
    Int,
    UInt,
    Float,
    Bool,
    Enum {
        values: Vec<EnumValue>,
    },
    /// Network interface selector - frontend fetches available interfaces from API
    NetworkInterface,
    /// Local capture/playback device selector. Frontend fetches the live
    /// device list from `/api/discovery/devices?category=<category>` and
    /// renders a dropdown of `DeviceResponse`s.
    Device {
        /// Which `DeviceCategory` to fetch and display (video source,
        /// audio source, audio sink, network source).
        category: DeviceCategory,
    },
}

/// Block definition - metadata for creating block instances.
///
/// Note: Built-in blocks use the BlockBuilder trait to create GStreamer elements directly.
/// User-defined blocks are not yet supported.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlockDefinition {
    /// Unique identifier for this block definition
    pub id: String,

    /// Human-readable name (e.g., "AES67 Input")
    pub name: String,

    /// Description of what this block does
    pub description: String,

    /// Category for organization (e.g., "Inputs", "Outputs", "Codecs")
    pub category: String,

    /// Exposed properties that users can configure
    pub exposed_properties: Vec<ExposedProperty>,

    /// External pads exposed by this block
    pub external_pads: ExternalPads,

    /// Whether this is a built-in block (read-only) or user-defined
    pub built_in: bool,

    /// Visual representation settings
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_metadata: Option<BlockUIMetadata>,
}

/// Property exposed by a block to the outside
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ExposedProperty {
    /// Name of the exposed property (used as key)
    pub name: String,

    /// Human-readable label for display in UI (e.g., "Auth Token" instead of "auth_token")
    pub label: String,

    /// Description for users
    pub description: String,

    /// Type of property
    pub property_type: PropertyType,

    /// Default value
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_value: Option<PropertyValue>,

    /// Mapping to internal element property
    pub mapping: PropertyMapping,

    /// Whether this property updates the pipeline in real-time without requiring a flow save.
    /// Live properties show a LIVE badge in the UI and send updates directly to running elements.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,

    /// Whether live writes to this property should also be persisted to the
    /// block instance's properties map (so they survive pipeline restart).
    ///
    /// `None` (default) means persist. Set explicitly to `Some(false)` for
    /// transient properties — e.g. solo states like `chN_pfl`/`chN_afl` —
    /// that should reset on restart and not dirty the flow on every toggle.
    ///
    /// `Option` is used here (rather than a bare `bool` with a serde default)
    /// to keep existing struct-literal call sites compiling — they get the
    /// default behaviour without an added field. Read via `persist()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persist: Option<bool>,

    /// Show and apply this property only while the condition holds. While it
    /// is false the UI hides the property and the block is built as if it
    /// were unset; the stored value is kept. See [`PropertyCondition`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_when: Option<PropertyCondition>,
}

impl ExposedProperty {
    /// Effective persist flag (defaults to `true` when unset).
    pub fn persist(&self) -> bool {
        self.persist.unwrap_or(true)
    }
}

/// Maps an exposed property to one or more internal element properties
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PropertyMapping {
    /// Which internal element's property to set
    pub element_id: String,

    /// Property name on that element
    pub property_name: String,

    /// Optional transformation (for future use)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<String>,
}

/// External pads that the block exposes
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ExternalPads {
    /// Input pads (mapped to internal element pads)
    pub inputs: Vec<ExternalPad>,

    /// Output pads (mapped to internal element pads)
    pub outputs: Vec<ExternalPad>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ExternalPad {
    /// External name for this pad
    pub name: String,

    /// Optional display label (shown in graph editor)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,

    /// Media type (audio, video, generic)
    pub media_type: MediaType,

    /// Which internal element and pad this maps to
    pub internal_element_id: String,
    pub internal_pad_name: String,
}

impl ExternalPad {
    /// Create a new ExternalPad without a label
    pub fn new(
        name: impl Into<String>,
        media_type: MediaType,
        internal_element_id: impl Into<String>,
        internal_pad_name: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            label: None,
            media_type,
            internal_element_id: internal_element_id.into(),
            internal_pad_name: internal_pad_name.into(),
        }
    }

    /// Create a new ExternalPad with a label
    pub fn with_label(
        name: impl Into<String>,
        label: impl Into<String>,
        media_type: MediaType,
        internal_element_id: impl Into<String>,
        internal_pad_name: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            label: Some(label.into()),
            media_type,
            internal_element_id: internal_element_id.into(),
            internal_pad_name: internal_pad_name.into(),
        }
    }
}

/// Block instance in a flow
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlockInstance {
    /// Unique ID for this instance
    pub id: String,

    /// Reference to the block definition
    pub block_definition_id: String,

    /// User-assigned name for this instance
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Property values for this instance
    #[serde(serialize_with = "sorted_properties")]
    pub properties: HashMap<String, PropertyValue>,

    /// Position in the visual editor
    pub position: Position,

    /// Runtime data (not persisted to storage, only available when flow is running)
    /// Used for things like generated SDP for AES67 blocks
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub runtime_data: Option<HashMap<String, String>>,

    /// Computed external pads for this instance based on properties
    /// If None, falls back to the pads from the block definition
    /// This allows blocks to have dynamic pads based on their configuration
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub computed_external_pads: Option<ExternalPads>,
}

/// Position in the visual editor
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Position {
    pub x: f32,
    pub y: f32,
}

/// UI metadata for block rendering
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlockUIMetadata {
    /// Icon or visual identifier (emoji or name)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,

    /// Width in the editor (in grid units)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<f32>,

    /// Height in the editor (in grid units)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<f32>,

    // Light mode colors (all optional, use defaults if unset)
    /// Fill/background color in light mode (hex color)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_fill_color: Option<String>,

    /// Stroke/border color in light mode (hex color)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_stroke_color: Option<String>,

    /// Text color in light mode (hex color)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_text_color: Option<String>,

    // Dark mode colors (all optional, use defaults if unset)
    /// Fill/background color in dark mode (hex color)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark_fill_color: Option<String>,

    /// Stroke/border color in dark mode (hex color)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark_stroke_color: Option<String>,

    /// Text color in dark mode (hex color)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dark_text_color: Option<String>,
}

/// Request to create a new block definition (currently not supported for user-defined blocks)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CreateBlockRequest {
    pub name: String,
    pub description: String,
    pub category: String,
    pub exposed_properties: Vec<ExposedProperty>,
    pub external_pads: ExternalPads,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_metadata: Option<BlockUIMetadata>,
}

/// Response containing a block definition
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlockResponse {
    pub block: BlockDefinition,
}

/// Response containing a list of blocks
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlockListResponse {
    pub blocks: Vec<BlockDefinition>,
}

/// Response containing block categories
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct BlockCategoriesResponse {
    pub categories: Vec<String>,
}

/// Default WebRTC jitterbuffer latency in milliseconds.
/// GStreamer's default is 200ms; we use 40ms for lower latency on LAN.
pub const DEFAULT_JITTERBUFFER_LATENCY_MS: i64 = 40;

/// WHEP Input: how long a video stream may send nothing before it gives up
/// its video output, in milliseconds. Default, and the range the block clamps to.
pub const DEFAULT_WHEP_VIDEO_STREAM_TIMEOUT_MS: u64 = 2000;
pub const MIN_WHEP_VIDEO_STREAM_TIMEOUT_MS: u64 = 100;
pub const MAX_WHEP_VIDEO_STREAM_TIMEOUT_MS: u64 = 60_000;

/// WHEP Input `video_assignment` values.
pub const WHEP_VIDEO_ASSIGNMENT_FILL: &str = "fill";
pub const WHEP_VIDEO_ASSIGNMENT_NEWEST: &str = "newest";

/// Default SRT URI for output (listener mode).
pub const DEFAULT_SRT_OUTPUT_URI: &str = "srt://:5000?mode=listener";

/// Default SRT URI for input (caller connecting to the output listener).
pub const DEFAULT_SRT_INPUT_URI: &str = "srt://127.0.0.1:5000?mode=caller";

/// Default RTMP URL for output.
///
/// Deliberately a loopback address: a default that reached a real server would
/// publish a programme by accident on the first flow start.
pub const DEFAULT_RTMP_LOCATION: &str = "rtmp://127.0.0.1:1935/live/stream";

/// Default SRT latency in milliseconds.
pub const DEFAULT_SRT_LATENCY_MS: i32 = 125;

/// Default for the SRT `keep-listening` property on inputs/outputs:
/// stay alive across peer disconnects so reconnects don't need a flow restart.
pub const DEFAULT_SRT_KEEP_LISTENING: bool = true;

/// Default for the SRT `auto-reconnect` property on inputs/outputs:
/// reconnect automatically on connection failure.
pub const DEFAULT_SRT_AUTO_RECONNECT: bool = true;

/// Default for the SRT `wait-for-connection` property on inputs/outputs:
/// do NOT block pipeline state changes waiting for a peer. Upstream srtsrc
/// defaults to `true` but that deadlocks PAUSED→PLAYING when the peer is
/// offline; we override to `false` consistently across all SRT blocks.
pub const DEFAULT_SRT_WAIT_FOR_CONNECTION: bool = false;

/// Default tsdemux latency in milliseconds.
/// GStreamer's default is 700ms (for PCR synchronization). We use 0ms for
/// live pipelines because this property only affects the reported latency in
/// GStreamer's latency query, not internal buffering. SRT already handles
/// jitter, so tsdemux doesn't need to add additional latency margin.
pub const DEFAULT_TSDEMUX_LATENCY_MS: i32 = 0;

/// Default for the MPEG-TS/SRT input's `map_audio_by_pid`: off, so the first
/// audio streams to arrive take the audio outputs in order.
pub const DEFAULT_MPEGTSSRT_MAP_AUDIO_BY_PID: bool = false;
/// Default for the MPEG-TS/SRT input block's `encoded_audio_outputs` property.
pub const DEFAULT_MPEGTSSRT_ENCODED_AUDIO_OUTPUTS: bool = false;
/// `encoded_audio_codec`: `audio_enc_out_k` carries the stream as it arrived.
pub const DEFAULT_MPEGTSSRT_ENCODED_AUDIO_CODEC: &str = "as_arrived";

/// Default for retiming a demuxed MPEG-TS stream from when its data arrives
/// (with `ignore-pcr`), instead of from the first PES tsdemux parsed.
pub const DEFAULT_TS_ARRIVAL_RETIMING: bool = true;

/// Default margin, in milliseconds, that a retimed MPEG-TS stream keeps inside
/// its latency budget: the latest stream is due this long before its deadline,
/// the arrival minus the SRT latency. Covers jitter within one stream.
pub const DEFAULT_TS_ARRIVAL_MARGIN_MS: i64 = 100;

/// Default MTU for EFP fragmentation (bytes).
pub const DEFAULT_EFP_MTU: u32 = 1400;

/// Default EFP bucket timeout (units of 10ms).
pub const DEFAULT_EFP_BUCKET_TIMEOUT: u32 = 5;

/// Default EFP head-of-line timeout (units of 10ms).
pub const DEFAULT_EFP_HOL_TIMEOUT: u32 = 5;

/// Default audiobuffersplit output buffer duration in milliseconds.
/// Compacts small AES67 buffers (typically 1ms) into larger chunks to reduce
/// downstream wakeups and context switches.
pub const DEFAULT_AES67_INPUT_BUFFER_DURATION_MS: i64 = 20;

/// Default RTP payload type for AES67 output.
/// 96 is the first dynamic payload type (RFC 3551), which AES67 requires for
/// L16/L24 streams that are not covered by a static payload type assignment.
pub const DEFAULT_AES67_OUTPUT_PAYLOAD_TYPE: i64 = 96;

/// Default Opus encoder complexity (0-10). GStreamer defaults to 10 (max CPU).
/// 5 is a good balance between quality and CPU for real-time use cases.
pub const DEFAULT_OPUS_COMPLEXITY: i32 = 5;

/// Default Opus encoder bitrate in bps.
pub const DEFAULT_OPUS_BITRATE: i32 = 64000;

/// Common video resolutions for use in block property dropdowns.
/// Ordered from largest to smallest.
pub const COMMON_VIDEO_RESOLUTIONS: &[(&str, &str)] = &[
    ("7680x4320", "8K UHD (7680x4320)"),
    ("4096x2160", "4K DCI (4096x2160)"),
    ("3840x2160", "4K UHD (3840x2160)"),
    ("2560x1440", "QHD / 1440p (2560x1440)"),
    ("1920x1080", "Full HD (1920x1080)"),
    ("1600x900", "HD+ (1600x900)"),
    ("1280x720", "HD (1280x720)"),
    ("720x576", "PAL SD (720x576)"),
    ("720x480", "NTSC SD (720x480)"),
    ("640x480", "VGA (640x480)"),
    ("640x360", "nHD (640x360)"),
    ("320x240", "QVGA (320x240)"),
];

/// Get common video resolutions as EnumValue list for block properties.
/// Set `include_empty` to true to add an empty "-" option at the start.
pub fn common_video_resolution_enum_values(include_empty: bool) -> Vec<EnumValue> {
    let mut values = Vec::new();

    if include_empty {
        values.push(EnumValue {
            value: String::new(),
            label: Some("-".to_string()),
            visible_when: None,
        });
    }

    for (value, label) in COMMON_VIDEO_RESOLUTIONS {
        values.push(EnumValue {
            value: (*value).to_string(),
            label: Some((*label).to_string()),
            visible_when: None,
        });
    }

    values
}

/// Common video pixel formats for use in block property dropdowns.
/// Grouped by color model: YUV 4:2:0, YUV 4:2:2, YUV 4:4:4, RGB/BGR, padded RGB, grayscale.
pub const COMMON_VIDEO_PIXEL_FORMATS: &[(&str, &str)] = &[
    // YUV 4:2:0
    ("I420", "I420 (YUV 4:2:0 planar)"),
    ("A420", "A420 (YUV 4:2:0 + alpha)"),
    ("YV12", "YV12 (YUV 4:2:0 planar)"),
    ("NV12", "NV12 (YUV 4:2:0 semi-planar)"),
    ("NV21", "NV21 (YUV 4:2:0 semi-planar)"),
    // YUV 4:2:2
    ("YUY2", "YUY2 (YUV 4:2:2 packed)"),
    ("UYVY", "UYVY (YUV 4:2:2 packed)"),
    ("A422", "A422 (YUV 4:2:2 + alpha)"),
    ("v210", "v210 (10-bit YUV 4:2:2)"),
    // YUV 4:4:4
    ("AYUV", "AYUV (YUV 4:4:4 + alpha packed)"),
    ("A444", "A444 (YUV 4:4:4 + alpha planar)"),
    // RGB / BGR
    ("RGB", "RGB"),
    ("BGR", "BGR"),
    ("RGBA", "RGBA"),
    ("BGRA", "BGRA"),
    ("ARGB", "ARGB"),
    ("ABGR", "ABGR"),
    // Padded RGB (no alpha channel, padded to 32-bit)
    ("RGBx", "RGBx"),
    ("BGRx", "BGRx"),
    ("xRGB", "xRGB"),
    ("xBGR", "xBGR"),
    // Grayscale
    ("GRAY8", "GRAY8 (8-bit grayscale)"),
];

/// Get common video pixel formats as EnumValue list for block properties.
/// Set `include_empty` to true to add an empty "-" option at the start.
pub fn common_video_pixel_format_enum_values(include_empty: bool) -> Vec<EnumValue> {
    let mut values = Vec::new();

    if include_empty {
        values.push(EnumValue {
            value: String::new(),
            label: Some("-".to_string()),
            visible_when: None,
        });
    }

    for (value, label) in COMMON_VIDEO_PIXEL_FORMATS {
        values.push(EnumValue {
            value: (*value).to_string(),
            label: Some((*label).to_string()),
            visible_when: None,
        });
    }

    values
}

/// Common video framerates for use in block property dropdowns.
/// Each entry is (fraction_string, label) where fraction_string is "N/D" format.
pub const COMMON_VIDEO_FRAMERATES: &[(&str, &str)] = &[
    ("10/1", "10 fps"),
    ("15/1", "15 fps"),
    ("24000/1001", "23.976 fps"),
    ("24/1", "24 fps"),
    ("25/1", "25 fps"),
    ("30000/1001", "29.97 fps"),
    ("30/1", "30 fps"),
    ("50/1", "50 fps"),
    ("60000/1001", "59.94 fps"),
    ("60/1", "60 fps"),
    ("120/1", "120 fps"),
];

/// Get common video framerates as EnumValue list for block properties.
/// Set `include_empty` to true to add an empty "-" option at the start.
pub fn common_video_framerate_enum_values(include_empty: bool) -> Vec<EnumValue> {
    let mut values = Vec::new();

    if include_empty {
        values.push(EnumValue {
            value: String::new(),
            label: Some("-".to_string()),
            visible_when: None,
        });
    }

    for (value, label) in COMMON_VIDEO_FRAMERATES {
        values.push(EnumValue {
            value: (*value).to_string(),
            label: Some((*label).to_string()),
            visible_when: None,
        });
    }

    values
}

/// Common audio sample rates for use in block property dropdowns.
/// Each entry is (rate in Hz, label).
pub const COMMON_AUDIO_SAMPLE_RATES: &[(u32, &str)] = &[
    (8000, "8 kHz - Telephony"),
    (11025, "11.025 kHz - Low Quality"),
    (16000, "16 kHz - Wideband"),
    (22050, "22.05 kHz - Medium Quality"),
    (32000, "32 kHz - Miniature Disc"),
    (44100, "44.1 kHz - CD Quality"),
    (48000, "48 kHz - Professional"),
    (88200, "88.2 kHz - High-Res 2x CD"),
    (96000, "96 kHz - High-Res Professional"),
    (176400, "176.4 kHz - Very High-Res 4x CD"),
    (192000, "192 kHz - Very High-Res Professional"),
];

/// Default sample rate for blocks that run all their audio at one rate
/// (the audio mixer, the live audio router).
pub const DEFAULT_AUDIO_SAMPLE_RATE: u32 = 48_000;

/// Get common audio sample rates as EnumValue list for block properties.
/// Values are the rate in Hz as a decimal string. Set `include_empty` to true
/// to add an empty "-" option at the start.
pub fn common_audio_sample_rate_enum_values(include_empty: bool) -> Vec<EnumValue> {
    let mut values = Vec::new();

    if include_empty {
        values.push(EnumValue {
            value: String::new(),
            label: Some("-".to_string()),
            visible_when: None,
        });
    }

    for (rate, label) in COMMON_AUDIO_SAMPLE_RATES {
        values.push(EnumValue {
            value: rate.to_string(),
            label: Some((*label).to_string()),
            visible_when: None,
        });
    }

    values
}

/// Look up a sample rate in `COMMON_AUDIO_SAMPLE_RATES`. Accepts the enum's
/// string form ("48000") or an integer. Returns `None` for an empty, unknown
/// or malformed value.
pub fn parse_common_audio_sample_rate(value: &PropertyValue) -> Option<u32> {
    let rate = match value {
        PropertyValue::String(s) => s.trim().parse::<u32>().ok()?,
        PropertyValue::Int(i) => u32::try_from(*i).ok()?,
        PropertyValue::UInt(u) => u32::try_from(*u).ok()?,
        _ => return None,
    };
    COMMON_AUDIO_SAMPLE_RATES
        .iter()
        .any(|(r, _)| *r == rate)
        .then_some(rate)
}

/// An audio channel choice as audio channel properties store it: `"N"` for a
/// channel count, or `"N:0xMASK"` for a count with an explicit GStreamer
/// `channel-mask` (`0x0` = unpositioned, `0x3f` = 5.1, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioChannelConfig {
    pub channels: u32,
    pub channel_mask: Option<u64>,
}

/// Parse `"N"` or `"N:0xMASK"` into an [`AudioChannelConfig`]. Returns `None`
/// for an empty or malformed value, or a zero channel count.
pub fn parse_audio_channel_config(value: &str) -> Option<AudioChannelConfig> {
    let (channels, mask) = match value.trim().split_once(':') {
        Some((channels, mask)) => {
            let hex = mask.trim().strip_prefix("0x")?;
            (channels, Some(u64::from_str_radix(hex, 16).ok()?))
        }
        None => (value.trim(), None),
    };
    let channels = channels.trim().parse::<u32>().ok().filter(|c| *c > 0)?;
    Some(AudioChannelConfig {
        channels,
        channel_mask: mask,
    })
}

/// Channel choices for a block's audio channel property, as `(value, label)`
/// in the form [`parse_audio_channel_config`] reads. Plain counts of 3 or more
/// are parallel channels with no speaker layout; the surround choices carry
/// one.
pub const AUDIO_CHANNEL_CHOICES: &[(&str, &str)] = &[
    ("1", "1 (Mono)"),
    ("2", "2 (Stereo)"),
    ("4", "4 (multichannel)"),
    ("6", "6 (multichannel)"),
    ("8", "8 (multichannel)"),
    ("16", "16 (multichannel)"),
    ("4:0x33", "4 - Quad Surround"),
    ("6:0x3f", "6 - 5.1 Surround"),
    ("8:0xc3f", "8 - 7.1 Surround"),
];

/// [`AUDIO_CHANNEL_CHOICES`] as `EnumValue`s, led by an empty "Default
/// (device)" choice when `device_default` is set.
pub fn audio_channel_enum_values(device_default: bool) -> Vec<EnumValue> {
    let default = device_default.then(|| EnumValue {
        value: String::new(),
        label: Some("Default (device)".to_string()),
        visible_when: None,
    });
    default
        .into_iter()
        .chain(
            AUDIO_CHANNEL_CHOICES
                .iter()
                .map(|(value, label)| EnumValue {
                    value: (*value).to_string(),
                    label: Some((*label).to_string()),
                    visible_when: None,
                }),
        )
        .collect()
}

/// Pixel formats accepted by `decklinkvideosrc` and `decklinkvideosink`'s
/// `video-format` property. These are GstDecklinkVideoFormat enum nicks, not
/// GStreamer caps `format=` strings — see `COMMON_VIDEO_PIXEL_FORMATS` for the
/// caps-format equivalents.
pub const DECKLINK_VIDEO_FORMATS: &[(&str, &str)] = &[
    ("auto", "Auto"),
    ("8bit-yuv", "8-bit YUV (UYVY)"),
    ("10bit-yuv", "10-bit YUV (v210)"),
    ("8bit-argb", "8-bit ARGB"),
    ("8bit-bgra", "8-bit BGRA"),
    ("10bit-rgb", "10-bit RGB (r210)"),
    ("12bit-rgb", "12-bit RGB"),
    ("12bit-rgble", "12-bit RGB LE"),
];

/// Get DeckLink video formats as `EnumValue` list for block properties.
pub fn decklink_video_format_enum_values() -> Vec<EnumValue> {
    DECKLINK_VIDEO_FORMATS
        .iter()
        .map(|(value, label)| EnumValue {
            value: (*value).to_string(),
            label: Some((*label).to_string()),
            visible_when: None,
        })
        .collect()
}

/// Parse a resolution string like "1920x1080" into (width, height).
/// Returns None if parsing fails.
pub fn parse_resolution_string(s: &str) -> Option<(u32, u32)> {
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split('x').collect();
    if parts.len() == 2 {
        if let (Ok(w), Ok(h)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
            return Some((w, h));
        }
    }
    None
}

/// Serialize a HashMap with sorted keys for deterministic JSON output.
pub(crate) fn sorted_properties<S>(
    map: &HashMap<String, PropertyValue>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let sorted: BTreeMap<_, _> = map.iter().collect();
    sorted.serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_channel_config_parses_count_and_mask() {
        type Expected = Option<(u32, Option<u64>)>;
        let cases: &[(&str, Expected)] = &[
            ("2", Some((2, None))),
            ("6", Some((6, None))),
            ("4:0x0", Some((4, Some(0)))),
            ("6:0x3f", Some((6, Some(0x3f)))),
            ("8:0xc3f", Some((8, Some(0xc3f)))),
            ("", None),
            ("0", None),
            ("six", None),
            ("6:3f", None),
            ("6:0xzz", None),
        ];
        for (value, expected) in cases {
            let parsed = parse_audio_channel_config(value).map(|c| (c.channels, c.channel_mask));
            assert_eq!(parsed, *expected, "{:?}", value);
        }
    }

    #[test]
    fn parse_common_audio_sample_rate_accepts_listed_rates_only() {
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::String("44100".into())),
            Some(44100)
        );
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::Int(48000)),
            Some(48000)
        );
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::UInt(96000)),
            Some(96000)
        );
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::String(String::new())),
            None
        );
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::String("12345".into())),
            None
        );
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::Int(-1)),
            None
        );
        assert_eq!(
            parse_common_audio_sample_rate(&PropertyValue::Float(48000.0)),
            None
        );
    }

    #[test]
    fn default_audio_sample_rate_is_a_common_rate() {
        assert!(COMMON_AUDIO_SAMPLE_RATES
            .iter()
            .any(|(r, _)| *r == DEFAULT_AUDIO_SAMPLE_RATE));
    }
}
