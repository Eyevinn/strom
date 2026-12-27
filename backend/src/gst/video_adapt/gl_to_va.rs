//! [`Adapter::GlToVa`]: GL memory into a VA-API or Quick Sync encoder through
//! DMABuf, with no copy through system memory (#1889).
//!
//! `glshader ! gldownload ! capsfilter(DMABuf) ! vapostproc !
//! capsfilter(VAMemory)`. Each input has its own `glshader` in front of its
//! `gldownload`: two `gldownload` exporting DMABuf behind one `tee` share a
//! buffer pool and crash (docs/UPSTREAM_NOTES.md).
//!
//! Off unless [`GL_TO_VA_ENV`] turns it on: a crash here takes every flow
//! with it, and no CI or beta host has the hardware to run it.

use super::adapter::make;
use super::{
    factory_template, in_memory, offers_only, Adapter, GL_DOWNLOAD_FACTORY, GL_MEMORY_FEATURE,
};
use gstreamer as gst;

/// Environment variable that turns the bridge on: `on`/`enable`. Unset,
/// `off`/`disable` or anything else leaves it off. Read once per process.
pub const GL_TO_VA_ENV: &str = "STROM_GL_TO_VA";

/// The element that isolates each input's `gldownload` buffer pool.
pub const GL_SHADER_FACTORY: &str = "glshader";

/// The element that takes DMABuf into VA memory.
pub const VA_POSTPROC_FACTORY: &str = "vapostproc";

/// The caps feature that marks a buffer as living in VA memory.
pub const VA_MEMORY_FEATURE: &str = "memory:VAMemory";

/// The caps feature that marks a buffer as a DMABuf.
pub const DMABUF_MEMORY_FEATURE: &str = "memory:DMABuf";

/// Parse a [`GL_TO_VA_ENV`] value. Unset or blank is off. Case and surrounding
/// spaces are ignored. An unknown value is returned as the error.
pub fn parse_gl_to_va(value: Option<&str>) -> Result<bool, String> {
    let Some(raw) = value else {
        return Ok(false);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "off" | "disable" => Ok(false),
        "on" | "enable" => Ok(true),
        _ => Err(raw.to_string()),
    }
}

/// True when GStreamer `major.minor` negotiates DMABuf with a DRM format
/// (`format=DMA_DRM`), which the bridge needs.
pub fn gl_to_va_is_supported(major: u32, minor: u32) -> bool {
    (major, minor) >= (1, 24)
}

/// [`GL_TO_VA_ENV`] from the environment, read on the first call. An invalid
/// value warns and counts as off.
pub fn gl_to_va_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let raw = std::env::var(GL_TO_VA_ENV).ok();
        let enabled = parse_gl_to_va(raw.as_deref()).unwrap_or_else(|invalid| {
            tracing::warn!(
                "Ignoring {}={:?}: expected on/enable or off/disable. Using off",
                GL_TO_VA_ENV,
                invalid
            );
            false
        });
        if enabled {
            let (major, minor, _, _) = gst::version();
            if !gl_to_va_is_supported(major, minor) {
                tracing::warn!(
                    "{} is on but needs GStreamer 1.24 or later, this is {}.{}: GL memory is \
                     downloaded to system memory as before",
                    GL_TO_VA_ENV,
                    major,
                    minor
                );
            }
        }
        enabled
    })
}

/// What the selection needs to know about the bridge, passed in so that tests
/// can stand in every part of it.
pub(super) struct VaBridge {
    /// [`gl_to_va_enabled`].
    pub enabled: bool,
    /// The running GStreamer's major and minor version.
    pub gst_version: (u32, u32),
    /// `vapostproc`'s pad template in a direction. `None` when it is not
    /// installed.
    pub vapostproc: fn(gst::PadDirection) -> Option<gst::Caps>,
}

impl VaBridge {
    /// The bridge as this process has it.
    pub(super) fn from_process() -> Self {
        let (major, minor, _, _) = gst::version();
        VaBridge {
            enabled: gl_to_va_enabled(),
            gst_version: (major, minor),
            vapostproc: |direction| factory_template(VA_POSTPROC_FACTORY, direction),
        }
    }

    /// True when `producer` should reach a consumer that takes `takes` through
    /// [`Adapter::GlToVa`]: GL memory only, into a consumer that takes VA
    /// memory and no GL memory, with every element of the chain able to do its
    /// part. `templates` gives `glshader`'s sink template as the adapter's.
    pub(super) fn picks(
        &self,
        producer: &gst::CapsRef,
        takes: &gst::CapsRef,
        available: &dyn Fn(&str) -> bool,
        templates: &dyn Fn(Adapter) -> Option<gst::Caps>,
    ) -> bool {
        let (major, minor) = self.gst_version;
        if !self.enabled
            || !gl_to_va_is_supported(major, minor)
            || !offers_only(producer, GL_MEMORY_FEATURE)
            || takes.is_any()
            || takes.can_intersect(producer)
            || takes
                .iter_with_features()
                .any(|(_, features)| features.contains(GL_MEMORY_FEATURE))
        {
            return false;
        }
        let takes_va = in_memory(takes, Some(VA_MEMORY_FEATURE));
        if takes_va.is_empty()
            || !available(GL_DOWNLOAD_FACTORY)
            || !Adapter::GlToVa.factories().iter().all(|f| available(f))
            || !templates(Adapter::GlToVa).is_some_and(|sink| producer.can_intersect(&sink))
        {
            return false;
        }
        let takes_dmabuf = (self.vapostproc)(gst::PadDirection::Sink)
            .is_some_and(|sink| !in_memory(&sink, Some(DMABUF_MEMORY_FEATURE)).is_empty());
        takes_dmabuf
            && (self.vapostproc)(gst::PadDirection::Src).is_some_and(|src| {
                in_memory(&src, Some(VA_MEMORY_FEATURE)).can_intersect(&takes_va)
            })
    }
}

/// The `AB24` (8-bit RGBA) entries of the DMABuf `drm-format`s in `template`,
/// with whatever modifiers the driver lists.
fn ab24_drm_formats(template: &gst::CapsRef) -> Vec<String> {
    let mut formats: Vec<String> = Vec::new();
    for (structure, features) in template.iter_with_features() {
        if !features.contains(DMABUF_MEMORY_FEATURE) {
            continue;
        }
        let Ok(value) = structure.value("drm-format") else {
            continue;
        };
        let listed: Vec<String> = if let Ok(one) = value.get::<String>() {
            vec![one]
        } else if let Ok(list) = value.get::<gst::List>() {
            list.iter().filter_map(|v| v.get::<String>().ok()).collect()
        } else {
            Vec::new()
        };
        for format in listed {
            let ab24 = format == "AB24" || format.starts_with("AB24:");
            if ab24 && !formats.contains(&format) {
                formats.push(format);
            }
        }
    }
    formats
}

/// What `gldownload` is asked to output, in order of preference: a DMABuf in
/// one of the `AB24` formats `vapostproc` lists, any DMABuf, then system
/// memory (software GL exports no DMABuf). Left to itself `gldownload` offers
/// 10-bit `AR30` first.
pub(super) fn gl_to_va_dmabuf_pref_caps(vapostproc_sink: &gst::CapsRef) -> gst::Caps {
    let formats = ab24_drm_formats(vapostproc_sink);
    let mut caps = gst::Caps::new_empty();
    {
        let caps = caps.get_mut().expect("new caps are writable");
        if !formats.is_empty() {
            caps.append_structure_full(
                gst::Structure::builder("video/x-raw")
                    .field("format", "DMA_DRM")
                    .field("drm-format", gst::List::new(formats))
                    .build(),
                Some(gst::CapsFeatures::new([DMABUF_MEMORY_FEATURE])),
            );
        }
        caps.append_structure_full(
            gst::Structure::builder("video/x-raw").build(),
            Some(gst::CapsFeatures::new([DMABUF_MEMORY_FEATURE])),
        );
        caps.append_structure(gst::Structure::builder("video/x-raw").build());
    }
    caps
}

/// A capsfilter named `<name>` with `caps`.
fn filter(name: String, caps: gst::Caps) -> Result<gst::Element, String> {
    gst::ElementFactory::make("capsfilter")
        .name(name)
        .property("caps", caps)
        .build()
        .map_err(|e| format!("capsfilter could not be created: {}", e))
}

/// The elements of [`Adapter::GlToVa`], in link order, named after
/// `name_prefix`. Built by walking [`Adapter::factories`], so that the order
/// the tests check is the order that is linked. The second capsfilter keeps the
/// consumer's `videoconvert` in passthrough: it lists system memory ahead of
/// everything else.
pub(super) fn gl_to_va_elements(name_prefix: &str) -> Result<Vec<gst::Element>, String> {
    let sink = factory_template(VA_POSTPROC_FACTORY, gst::PadDirection::Sink)
        .ok_or_else(|| format!("{} is not installed", VA_POSTPROC_FACTORY))?;
    let va_memory = gst::Caps::builder("video/x-raw")
        .features([VA_MEMORY_FEATURE])
        .build();
    // One for each `capsfilter` in the chain, in link order.
    let mut filters = [
        ("dmabuf", gl_to_va_dmabuf_pref_caps(&sink)),
        ("va_memory", va_memory),
    ]
    .into_iter();
    Adapter::GlToVa
        .factories()
        .iter()
        .map(|&factory| {
            if factory != "capsfilter" {
                return make(factory, name_prefix);
            }
            let (suffix, caps) = filters
                .next()
                .ok_or_else(|| "no caps for a capsfilter in the GL to VA chain".to_string())?;
            filter(format!("{}_{}", name_prefix, suffix), caps)
        })
        .collect()
}
