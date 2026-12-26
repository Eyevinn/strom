//! GPU capability detection and video-conversion thread tuning.
//!
//! [`detect_gpu_capabilities`] probes the OpenGL renderer once at startup, for
//! the compositor's backend choice and the system info API, and warns when
//! NVENC is present but GL renders on another GPU. Which converter or download
//! a block uses is decided per link from the negotiated caps (see
//! `gst::video_adapt`), not here.

use gstreamer as gst;
use gstreamer::prelude::*;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use strom_types::api::{GpuReprobe, GpuSessionFailure, GpuSessionInfo, GpuSessionState};
use strom_types::GlRendererInfo;
use tracing::{debug, info, warn};

/// Global GL renderer info, probed once at startup.
static GL_RENDERER_INFO: OnceLock<Option<GlRendererInfo>> = OnceLock::new();

/// Get the detected GL renderer info (None if detection failed or not yet run).
pub fn gl_renderer_info() -> Option<GlRendererInfo> {
    GL_RENDERER_INFO.get().cloned().flatten()
}

/// Returns true if a hardware-accelerated GL renderer was detected at startup.
/// Returns false if GL probe failed, hasn't run, or detected a software renderer
/// (Mesa llvmpipe/softpipe/swrast). Used by compositor auto-selection to avoid
/// choosing glvideomixerelement when it would run slower than CPU compositor.
pub fn has_hardware_gl() -> bool {
    match gl_renderer_info() {
        Some(info) => {
            let r = info.renderer.to_lowercase();
            !r.contains("llvmpipe") && !r.contains("softpipe") && !r.contains("swrast")
        }
        None => false,
    }
}

/// Probe the OpenGL renderer via GStreamer's GL context API.
///
/// Creates a minimal in-process pipeline
/// (`videotestsrc ! glupload ! video/x-raw(memory:GLMemory) ! appsink`),
/// runs it to produce one buffer, extracts the `GstGLContext` from the GL memory,
/// then queries `glGetString` on the GL thread via `thread_add`.
fn detect_gl_renderer() -> Option<GlRendererInfo> {
    use gstreamer_gl::prelude::*;
    use std::ffi::CStr;

    // GL constants
    const GL_VENDOR: u32 = 0x1F00;
    const GL_RENDERER: u32 = 0x1F01;
    const GL_VERSION: u32 = 0x1F02;
    const GL_SHADING_LANGUAGE_VERSION: u32 = 0x8B8C;

    // The GLMemory capsfilter is required: without it, GStreamer 1.28's
    // glupload negotiates DMABuf output towards an unconstrained appsink,
    // the buffer carries no GL context and the probe reports "no GL".
    let pipeline = gst::parse::launch(
        "videotestsrc num-buffers=1 ! video/x-raw,width=64,height=64 ! glupload ! \
         video/x-raw(memory:GLMemory) ! appsink name=sink",
    )
    .map_err(|e| warn!("GL probe: failed to create pipeline: {}", e))
    .ok()?;

    let pipeline = pipeline.downcast::<gst::Pipeline>().ok()?;
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);

    let sink = pipeline
        .by_name("sink")
        .and_then(|e| e.downcast::<gstreamer_app::AppSink>().ok())?;

    pipeline
        .set_state(gst::State::Playing)
        .map_err(|e| warn!("GL probe: failed to start pipeline: {}", e))
        .ok()?;

    // Pull one buffer to ensure the GL context has been created (timeout avoids
    // hanging on headless systems without a display server)
    let sample = sink.try_pull_sample(gst::ClockTime::from_seconds(5));
    if sample.is_none() {
        debug!("GL probe: no sample received within timeout (GL context may not be available)");
    }
    let gl_context = sample.as_ref().and_then(|s| {
        let buffer = s.buffer()?;
        let mem = (buffer.n_memory() > 0).then(|| buffer.peek_memory(0))?;
        let gl_mem = mem.downcast_memory_ref::<gstreamer_gl::GLBaseMemory>()?;
        Some(gl_mem.context().clone())
    });

    // Tear down pipeline regardless of result
    let _ = pipeline.set_state(gst::State::Null);

    let gl_context = match gl_context {
        Some(ctx) => ctx,
        None => {
            debug!("GL probe: could not extract GL context from buffer");
            return None;
        }
    };

    // Query GL strings on the GL thread
    let (renderer, version, vendor, glsl_version) = {
        let result =
            std::sync::Mutex::new((String::new(), String::new(), String::new(), String::new()));

        gl_context.thread_add(|ctx| {
            // glGetString function pointer from the GL context
            type GlGetString = unsafe extern "system" fn(u32) -> *const u8;
            let get_string_ptr = ctx.proc_address("glGetString");
            if get_string_ptr == 0 {
                return;
            }
            let get_string: GlGetString = unsafe { std::mem::transmute(get_string_ptr) };

            let read_str = |name: u32| -> String {
                let ptr = unsafe { get_string(name) };
                if ptr.is_null() {
                    String::new()
                } else {
                    unsafe { CStr::from_ptr(ptr as *const _) }
                        .to_string_lossy()
                        .into_owned()
                }
            };

            if let Ok(mut r) = result.lock() {
                *r = (
                    read_str(GL_RENDERER),
                    read_str(GL_VERSION),
                    read_str(GL_VENDOR),
                    read_str(GL_SHADING_LANGUAGE_VERSION),
                );
            }
        });

        result.into_inner().unwrap_or_default()
    };

    if renderer.is_empty() {
        debug!("GL probe: glGetString returned empty strings");
        return None;
    }

    let gl_info = GlRendererInfo {
        renderer,
        version,
        vendor,
        glsl_version,
    };

    info!(
        "GL renderer: {} ({}), GL {}, GLSL {}",
        gl_info.renderer, gl_info.vendor, gl_info.version, gl_info.glsl_version
    );

    Some(gl_info)
}

/// Probe the GPU once at startup, after GStreamer is initialised: the GL
/// renderer ([`gl_renderer_info`], [`has_hardware_gl`]), and on CUDA platforms
/// a warning when NVENC is present but GL renders on another GPU.
pub fn detect_gpu_capabilities() {
    // Best-effort; a failed probe leaves the renderer unknown.
    let gl_info = detect_gl_renderer();
    let _ = GL_RENDERER_INFO.set(gl_info);

    #[cfg(target_os = "macos")]
    info!(
        "macOS - video conversion uses {} with n-threads={}",
        video_convert_factory(),
        video_convert_threads()
    );

    // On WSL, GL comes from Mesa while NVENC runs on the NVIDIA card, and the
    // warning's advice (pick the high-performance GPU) cannot be followed.
    #[cfg(not(target_os = "macos"))]
    if !is_wsl() {
        let has_nvenc = gst::Registry::get()
            .find_feature("nvh264enc", gst::ElementFactory::static_type())
            .is_some();
        if has_nvenc {
            warn_if_gl_is_not_on_nvidia();
        }
    }
}

// ---------------------------------------------------------------------------
// GPU session state (ADR-021, #1335)
// ---------------------------------------------------------------------------
//
// Whether this process can open GPU sessions, judged from failures it has
// already seen: an ERROR on a flow's bus from an `nvcodec` element records a
// failure and schedules one re-probe, a short pipeline that opens a CUDA
// context and an NVENC session. `/health` does not report it; the system info
// does. Reading the state never probes.

/// Minimum time between the starts of two re-probes.
const REPROBE_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// How long a re-probe may wait for its one buffer.
const REPROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The `nvcodec` encoders and decoders. One registered means the host has a
/// GPU as far as session state is concerned.
const NVCODEC_CODECS: &[&str] = &[
    "nvh264enc",
    "nvh265enc",
    "nvav1enc",
    "nvautogpuh264enc",
    "nvautogpuh265enc",
    "nvh264dec",
    "nvh265dec",
    "nvvp8dec",
    "nvvp9dec",
    "nvav1dec",
    "nvmpeg2videodec",
    "nvmpeg4videodec",
    "nvjpegdec",
];

/// `nvcodec` elements that open a CUDA context but are not codecs.
const NVCODEC_CUDA_HELPERS: &[&str] = &[
    "cudaupload",
    "cudadownload",
    "cudaconvert",
    "cudascale",
    "cudaconvertscale",
    "cudacompositor",
];

/// Encoders the re-probe tries, in order.
const REPROBE_ENCODERS: &[&str] = &["nvh264enc", "nvh265enc", "nvav1enc"];

/// True when at least one `nvcodec` encoder or decoder is registered.
pub fn has_nvcodec_registered() -> bool {
    if gst::init().is_err() {
        return false;
    }
    let registry = gst::Registry::get();
    NVCODEC_CODECS.iter().any(|name| {
        registry
            .find_feature(name, gst::ElementFactory::static_type())
            .is_some()
    })
}

/// Whether an element comes from the `nvcodec` plugin: by its plugin name, or,
/// for a factory registered without a plugin (a test stand-in), by its factory
/// name. Pure, so #1362 can reuse it and tests can pin it.
pub fn is_nvcodec_factory(plugin_name: Option<&str>, factory_name: Option<&str>) -> bool {
    match plugin_name {
        Some(plugin) => plugin == "nvcodec",
        None => factory_name
            .is_some_and(|f| NVCODEC_CODECS.contains(&f) || NVCODEC_CUDA_HELPERS.contains(&f)),
    }
}

/// [`is_nvcodec_factory`] for a live element.
pub fn is_nvcodec_element(element: &gst::Element) -> bool {
    let factory = element.factory();
    let plugin = factory
        .as_ref()
        .and_then(|f| f.plugin())
        .map(|p| p.plugin_name().to_string());
    let factory_name = factory.as_ref().map(|f| f.name().to_string());
    is_nvcodec_factory(plugin.as_deref(), factory_name.as_deref())
}

#[derive(Default)]
struct TrackerInner {
    state: GpuSessionState,
    last_failure: Option<GpuSessionFailure>,
    last_reprobe: Option<GpuReprobe>,
    reprobe_running: bool,
    last_reprobe_started: Option<Instant>,
}

/// The GPU session state machine. The re-probe is injected into
/// [`GpuSessionTracker::handle_failure`], so the logic runs without a GPU.
pub struct GpuSessionTracker {
    has_nvcodec: bool,
    min_reprobe_interval: Duration,
    inner: Mutex<TrackerInner>,
}

impl GpuSessionTracker {
    /// `has_nvcodec` false pins the state to `no_gpu` and disables re-probes.
    pub fn new(has_nvcodec: bool, min_reprobe_interval: Duration) -> Self {
        let inner = TrackerInner {
            state: GpuSessionState::Ok,
            ..TrackerInner::default()
        };
        Self {
            has_nvcodec,
            min_reprobe_interval,
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TrackerInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The current state. Never probes.
    pub fn info(&self) -> GpuSessionInfo {
        if !self.has_nvcodec {
            return GpuSessionInfo::default();
        }
        let inner = self.lock();
        GpuSessionInfo {
            state: inner.state,
            last_failure: inner.last_failure.clone(),
            last_reprobe: inner.last_reprobe.clone(),
        }
    }

    /// Record a failure. Returns true when the caller must now run a re-probe
    /// and call [`Self::finish_reprobe`] (or [`Self::abandon_reprobe`]): none is
    /// running and the last one started at least the minimum interval ago.
    pub fn record_failure(
        &self,
        now: Instant,
        flow_id: String,
        element: String,
        error: String,
    ) -> bool {
        if !self.has_nvcodec {
            return false;
        }
        let mut inner = self.lock();
        inner.last_failure = Some(GpuSessionFailure {
            at: chrono::Local::now().to_rfc3339(),
            flow_id,
            element,
            error,
        });
        if inner.reprobe_running {
            return false;
        }
        if let Some(started) = inner.last_reprobe_started {
            if now.saturating_duration_since(started) < self.min_reprobe_interval {
                return false;
            }
        }
        inner.reprobe_running = true;
        inner.last_reprobe_started = Some(now);
        true
    }

    /// Record the result of a re-probe. A pass sets `ok` and keeps the failure
    /// visible; a failure sets `failed`.
    pub fn finish_reprobe(&self, result: Result<(), String>) {
        let mut inner = self.lock();
        inner.reprobe_running = false;
        let (ok, error) = match result {
            Ok(()) => (true, None),
            Err(e) => (false, Some(e)),
        };
        inner.state = if ok {
            GpuSessionState::Ok
        } else {
            GpuSessionState::Failed
        };
        inner.last_reprobe = Some(GpuReprobe {
            at: chrono::Local::now().to_rfc3339(),
            ok,
            error,
        });
    }

    /// Give up a claimed re-probe that could not run, without changing state.
    pub fn abandon_reprobe(&self) {
        self.lock().reprobe_running = false;
    }

    /// Record a failure and, when [`Self::record_failure`] allows it, run
    /// `probe` on its own named thread (ADR-016), off the bus thread and the
    /// async runtime. Returns the thread so a test can join it.
    pub fn handle_failure<F>(
        self: &Arc<Self>,
        flow_id: String,
        element: String,
        error: String,
        probe: F,
    ) -> Option<std::thread::JoinHandle<()>>
    where
        F: FnOnce() -> Result<(), String> + Send + 'static,
    {
        if !self.record_failure(Instant::now(), flow_id, element, error) {
            return None;
        }
        let tracker = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("gpu-reprobe".into())
            .spawn(move || {
                // A panic in the probe must not leave the running flag set.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(probe))
                    .unwrap_or_else(|_| Err("re-probe panicked".to_string()));
                tracker.finish_reprobe(result);
            });
        match spawned {
            Ok(handle) => Some(handle),
            Err(e) => {
                warn!("GPU re-probe thread could not start: {}", e);
                self.abandon_reprobe();
                None
            }
        }
    }
}

static TRACKER: OnceLock<Arc<GpuSessionTracker>> = OnceLock::new();

/// Test seam: install the process-wide tracker before anything reads it, so an
/// integration test can drive the real bus handler on a host without NVIDIA
/// hardware (the default tracker is `no_gpu` there and records nothing).
/// Returns false when a tracker is already in place. Not for production code.
#[doc(hidden)]
pub fn install_tracker_for_test(tracker: Arc<GpuSessionTracker>) -> bool {
    TRACKER.set(tracker).is_ok()
}

fn tracker() -> &'static Arc<GpuSessionTracker> {
    TRACKER.get_or_init(|| {
        Arc::new(GpuSessionTracker::new(
            has_nvcodec_registered(),
            REPROBE_MIN_INTERVAL,
        ))
    })
}

/// GPU session state for the system info. Never probes.
pub fn gpu_session_info() -> GpuSessionInfo {
    tracker().info()
}

/// Called from a flow's bus handler on every ERROR message. Cheap for anything
/// that is not an `nvcodec` element; for one that is, records the failure and
/// may start a re-probe thread. Must stay free of strong GStreamer references
/// beyond the call.
pub fn note_element_error(flow_id: strom_types::FlowId, element: &gst::Element, error: &str) {
    note_element_error_with(tracker(), flow_id, element, error, probe_nvenc_session);
}

/// [`note_element_error`] against a given tracker and probe.
pub fn note_element_error_with<F>(
    tracker: &Arc<GpuSessionTracker>,
    flow_id: strom_types::FlowId,
    element: &gst::Element,
    error: &str,
    probe: F,
) -> Option<std::thread::JoinHandle<()>>
where
    F: FnOnce() -> Result<(), String> + Send + 'static,
{
    if !is_nvcodec_element(element) {
        return None;
    }
    warn!(
        "GPU session failure on flow {} from '{}': {}",
        flow_id,
        element.name(),
        error
    );
    tracker.handle_failure(
        flow_id.to_string(),
        element.name().to_string(),
        error.to_string(),
        probe,
    )
}

/// Open a CUDA context and an NVENC session with a one-buffer pipeline,
/// bounded by [`REPROBE_TIMEOUT`], and always set it back to NULL. Runs on the
/// re-probe thread. Hardware-only: CI has no NVENC.
fn probe_nvenc_session() -> Result<(), String> {
    let registry = gst::Registry::get();
    let encoder = REPROBE_ENCODERS
        .iter()
        .find(|name| {
            registry
                .find_feature(name, gst::ElementFactory::static_type())
                .is_some()
        })
        .ok_or_else(|| "no nvcodec encoder is registered".to_string())?;

    let description = format!(
        "videotestsrc num-buffers=1 ! video/x-raw,width=320,height=240 ! {encoder} ! \
         fakesink sync=false"
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|e| format!("could not build the probe pipeline: {e}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "the probe is not a pipeline".to_string())?;
    crate::gst::thread_priority::reset_streaming_threads(&pipeline);

    let result = run_probe(&pipeline);
    // Always, whatever the result.
    let _ = pipeline.set_state(gst::State::Null);
    result
}

fn run_probe(pipeline: &gst::Pipeline) -> Result<(), String> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| "probe has no bus".to_string())?;
    let started = pipeline.set_state(gst::State::Playing);
    let timeout = gst::ClockTime::from_seconds(REPROBE_TIMEOUT.as_secs());
    let msg = bus.timed_pop_filtered(timeout, &[gst::MessageType::Error, gst::MessageType::Eos]);
    match msg.as_ref().map(|m| m.view()) {
        Some(gst::MessageView::Eos(_)) => Ok(()),
        Some(gst::MessageView::Error(err)) => Err(format!(
            "{}: {}",
            err.src().map(|s| s.name().to_string()).unwrap_or_default(),
            err.error()
        )),
        _ if started.is_err() => Err("the probe pipeline failed to start".to_string()),
        _ => Err("the probe timed out".to_string()),
    }
}

/// True inside WSL (Windows Subsystem for Linux).
#[cfg(not(target_os = "macos"))]
fn is_wsl() -> bool {
    if std::env::var("WSL_DISTRO_NAME").is_ok() || std::env::var("WSL_INTEROP").is_ok() {
        return true;
    }
    std::fs::read_to_string("/proc/version")
        .map(|v| {
            let v = v.to_lowercase();
            v.contains("microsoft") || v.contains("wsl")
        })
        .unwrap_or(false)
}

/// True when CUDA-GL interop is likely unavailable on this host, so a
/// `cudadownload` in front of a GL consumer may fail or copy through system
/// memory. Only a cheap guess for a log line, never a gate: unknown is `false`.
pub fn cuda_gl_interop_unlikely() -> bool {
    #[cfg(not(target_os = "macos"))]
    let wsl = is_wsl();
    #[cfg(target_os = "macos")]
    let wsl = false;
    cuda_gl_interop_unlikely_for(wsl, gl_renderer_info().as_ref())
}

/// The decision behind [`cuda_gl_interop_unlikely`], pure so it can be tested.
///
/// WSL always counts (its D3D layer is documented as blocking the interop).
/// Otherwise only a GL renderer that was read and is not NVIDIA counts; an
/// unread one (`None`, or both strings empty) is unknown and gives `false`.
fn cuda_gl_interop_unlikely_for(is_wsl: bool, gl: Option<&GlRendererInfo>) -> bool {
    if is_wsl {
        return true;
    }
    let Some(info) = gl else {
        return false;
    };
    if info.vendor.trim().is_empty() && info.renderer.trim().is_empty() {
        return false;
    }
    ![&info.vendor, &info.renderer]
        .iter()
        .any(|s| s.to_lowercase().contains("nvidia"))
}

/// Sanity bound on the detected core count, not a performance policy: it sits
/// above anything Apple silicon reports, and clamping is logged rather than
/// silent. Deliberately loose, because the errors are asymmetric — overshooting
/// the pool measured 1-2%, undershooting up to 24%.
#[cfg(target_os = "macos")]
const MAX_CONVERT_THREADS: u32 = 32;

/// Sanity bound for the `STROM_VIDEOCONVERT_THREADS` override, so a typo cannot
/// ask for thousands of threads.
#[cfg(target_os = "macos")]
const MAX_OVERRIDE_THREADS: u32 = 64;

/// The override is only an escape hatch if it can exceed the sanity bound.
#[cfg(target_os = "macos")]
const _: () = assert!(MAX_OVERRIDE_THREADS > MAX_CONVERT_THREADS);

/// Number of worker threads to give a software `videoconvert`.
///
/// The stock `n-threads=1` converts a whole frame on one core; a pool sized to
/// the machine measured 24% faster end to end at 1080p on a 4+4 M2.
///
/// The pool counts every performance tier macOS reports except the efficiency
/// one — 4 on an M2, 36 on an M5 Ultra. `videoconvert` cuts a frame into equal
/// stripes and cannot emit until the slowest finishes, so an efficiency core
/// becomes the straggler the whole frame waits on. Apple draws the same line,
/// describing performance cores as joining the super cores for demanding
/// multithreaded work while efficiency cores handle background tasks. Super and
/// performance cores do still differ, so a wide machine is worth measuring with
/// `STROM_VIDEOCONVERT_THREADS`.
///
/// Intel Macs report no tiers and fall back to the total logical CPU count,
/// which is correct there since all cores are equivalent.
#[cfg(target_os = "macos")]
pub fn video_convert_threads() -> u32 {
    static THREADS: OnceLock<u32> = OnceLock::new();
    *THREADS.get_or_init(|| {
        let detected = performance_core_count().unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get() as u32)
                .unwrap_or(1)
        });
        let raw = std::env::var("STROM_VIDEOCONVERT_THREADS").ok();
        resolve_thread_count(raw.as_deref(), detected)
    })
}

/// Apply the override and the ceiling to a detected core count.
///
/// Split out from [`video_convert_threads`] so the parsing and clamping can be
/// tested without the process-wide `OnceLock` or the environment, and so the
/// behaviour on machines wider than this one is pinned by a test rather than
/// left to inference.
#[cfg(target_os = "macos")]
fn resolve_thread_count(override_raw: Option<&str>, detected: u32) -> u32 {
    if let Some(raw) = override_raw {
        match raw.trim().parse::<u32>() {
            // The override deliberately bypasses MAX_CONVERT_THREADS so a
            // wider machine can be measured past the sanity bound without a
            // rebuild.
            Ok(n) if (1..=MAX_OVERRIDE_THREADS).contains(&n) => return n,
            _ => warn!(
                "ignoring STROM_VIDEOCONVERT_THREADS={:?} - expected an integer in 1..={}",
                raw, MAX_OVERRIDE_THREADS
            ),
        }
    }
    if detected > MAX_CONVERT_THREADS {
        warn!(
            "detected {} fast cores, capping the videoconvert pool at {} - set STROM_VIDEOCONVERT_THREADS to override",
            detected, MAX_CONVERT_THREADS
        );
    }
    detected.clamp(1, MAX_CONVERT_THREADS)
}

/// Count the logical CPUs in every performance tier that is not an efficiency
/// tier.
///
/// macOS numbers its core tiers fastest-first and names each. A part can have
/// more than one fast tier — an M5 Ultra is 12 super cores plus 24 performance
/// cores — so tier 0 alone would be 12 there and discard 24 fast cores.
///
/// Matching the tier to *exclude* is the durable form: "Efficiency" is stable
/// while the fast tiers gain names. A rename fails open — efficiency
/// cores get counted, costing the 1-2% that overshooting costs rather than most
/// of the machine.
///
/// Returns `None` on Intel Macs, where these keys are absent.
#[cfg(target_os = "macos")]
fn performance_core_count() -> Option<u32> {
    let levels = sysctl_u32("hw.nperflevels")?;
    let tiers: Vec<(String, u32)> = (0..levels)
        .map(|i| {
            (
                sysctl_string(&format!("hw.perflevel{}.name", i)).unwrap_or_default(),
                sysctl_u32(&format!("hw.perflevel{}.logicalcpu", i)).unwrap_or(0),
            )
        })
        .collect();

    debug!("CPU performance tiers: {:?}", tiers);
    let n = fast_cores_from_tiers(&tiers);
    (n > 0).then_some(n)
}

/// Sum the tiers that are not efficiency tiers.
///
/// Split from the syscalls so the tier policy can be tested against machines
/// that are not to hand.
#[cfg(target_os = "macos")]
fn fast_cores_from_tiers(tiers: &[(String, u32)]) -> u32 {
    tiers
        .iter()
        .filter(|(name, _)| !name.to_ascii_lowercase().contains("efficiency"))
        .map(|(_, count)| count)
        .sum()
}

/// Read an integer sysctl by name.
#[cfg(target_os = "macos")]
fn sysctl_u32(name: &str) -> Option<u32> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut value: i32 = 0;
    let mut size = std::mem::size_of::<i32>();
    // SAFETY: `value` and `size` describe the same object, and `cname` is a
    // NUL-terminated C string that outlives the call.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            &mut value as *mut i32 as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && value > 0).then_some(value as u32)
}

/// Read a string sysctl by name.
#[cfg(target_os = "macos")]
fn sysctl_string(name: &str) -> Option<String> {
    let cname = std::ffi::CString::new(name).ok()?;
    let mut size: usize = 0;

    // SAFETY: a null data pointer asks sysctlbyname for the size only.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size == 0 {
        return None;
    }

    let mut buf = vec![0u8; size];
    // SAFETY: `buf` has `size` bytes and `size` is updated with what was written.
    let rc = unsafe {
        libc::sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }

    buf.truncate(size.min(buf.len()));
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Some(String::from_utf8_lossy(&buf[..end]).into_owned())
}

/// The element factory blocks use to convert raw video between pixel formats.
///
/// On macOS this is `stromvimageconvert` (Accelerate/vImage on the format pairs
/// it covers, `GstVideoConverter` on the rest) unless it fails to register or
/// `STROM_DISABLE_VIMAGE` turns it off (see [`vimage_disabled`]), which exists
/// so the two can be benchmarked against each other from one binary. Elsewhere
/// it is `videoconvert`.
pub fn video_convert_factory() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        static FACTORY: OnceLock<&'static str> = OnceLock::new();
        FACTORY.get_or_init(|| {
            let setting = strom_types::env::var_opt("STROM_DISABLE_VIMAGE");
            if vimage_disabled(setting.as_deref()) {
                "videoconvert"
            } else if crate::gst::vimage::register() {
                crate::gst::vimage::ELEMENT_NAME
            } else {
                warn!(
                    "macOS - {} unavailable, falling back to videoconvert",
                    crate::gst::vimage::ELEMENT_NAME
                );
                "videoconvert"
            }
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        "videoconvert"
    }
}

/// Whether a `STROM_DISABLE_VIMAGE` value turns vImage off: any value but a
/// blank one, `0` or `false`.
#[cfg(target_os = "macos")]
fn vimage_disabled(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

/// Apply tuning properties to a freshly created video conversion or scaling
/// element.
///
/// `videoconvert` and `videoscale` ship with `n-threads=1`, so a 1080p colour
/// conversion or resize runs on a single core however many the machine has.
/// Every `videoconvert` and `videoscale` a block builds routes through here,
/// so the default is set in exactly one place.
///
/// This is macOS-only on purpose. The thread count above is an Apple-silicon
/// heuristic. On Linux in particular a container's visible CPU count routinely
/// overstates its cgroup quota, so picking a pool size there without measuring
/// risks oversubscribing shared hosts. Elsewhere this is a no-op.
pub fn configure_video_convert(element: &gst::Element) {
    #[cfg(target_os = "macos")]
    {
        // Only `videoconvert`, `videoscale` and `stromvimageconvert` carry the
        // property. On `stromvimageconvert` it sizes the `GstVideoConverter` fallback —
        // the vImage path runs Accelerate's own pool and ignores it.
        if element.has_property("n-threads") {
            element.set_property("n-threads", video_convert_threads());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = element;
    }
}

/// Warn when NVENC is present but OpenGL renders on another GPU.
///
/// GL frames then have to cross from that GPU to the NVIDIA card before every
/// encode, and the GL mixer runs on the slower GPU. The usual cause is a laptop
/// with an integrated GPU that the driver picked for this process.
#[cfg(not(target_os = "macos"))]
fn warn_if_gl_is_not_on_nvidia() {
    let Some(info) = gl_renderer_info() else {
        return;
    };
    let on_nvidia = [&info.vendor, &info.renderer]
        .iter()
        .any(|s| s.to_lowercase().contains("nvidia"));
    if !on_nvidia {
        warn!(
            "NVENC is available but OpenGL runs on {} ({}), not the NVIDIA GPU - GL frames are copied between GPUs. \
             On a machine with two GPUs, set Strom to use the high-performance GPU in the graphics settings",
            info.renderer, info.vendor
        );
    }
}

// Every test here is macOS-only: the helpers under test are no-ops elsewhere.
#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// `configure_video_convert` must raise the thread count off the stock
    /// default of 1. Dropping the property, or a call site's use of this
    /// helper, leaves `n-threads` at 1 and fails this test.
    ///
    /// macOS-only because the helper is deliberately a no-op elsewhere.
    #[cfg(target_os = "macos")]
    #[test]
    fn configure_video_convert_sets_thread_count() {
        gst::init().expect("gst init");

        let convert = gst::ElementFactory::make("videoconvert")
            .build()
            .expect("videoconvert is in gst-plugins-base and must be present");

        assert_eq!(
            convert.property::<u32>("n-threads"),
            1,
            "upstream default changed; the premise of this fix needs rechecking"
        );

        configure_video_convert(&convert);

        assert_eq!(
            convert.property::<u32>("n-threads"),
            video_convert_threads()
        );
        assert!(
            video_convert_threads() > 1,
            "every Mac this runs on is multi-core; a pool of 1 means detection failed"
        );
    }

    /// The pool size must stay inside the documented bounds whichever branch
    /// of `video_convert_threads` supplies it.
    #[cfg(target_os = "macos")]
    #[test]
    fn video_convert_threads_is_bounded() {
        let n = video_convert_threads();
        assert!(
            (1..=MAX_OVERRIDE_THREADS).contains(&n),
            "thread count out of range: {}",
            n
        );
    }

    /// Pins what happens on machines wider than this one, which cannot
    /// exercise these paths itself.
    #[cfg(target_os = "macos")]
    #[test]
    fn thread_count_scales_with_cores() {
        // The detected count is used as-is across the whole real Apple silicon
        // range: M2 4, M3 Pro 6, M2 Max 8, M4 Pro 10, M3/M4 Max 12, M3 Ultra 24.
        for cores in [4, 6, 8, 10, 12, 16, 24] {
            assert_eq!(
                resolve_thread_count(None, cores),
                cores,
                "a {}-P-core machine should use its cores, not a capped value",
                cores
            );
        }

        // The bound is a sanity check on the syscall, not a policy: it only
        // engages past anything Apple silicon reports. An old Intel Mac Pro
        // falling back to 56 logical CPUs is the realistic case that hits it.
        assert_eq!(resolve_thread_count(None, 56), MAX_CONVERT_THREADS);
        assert_eq!(resolve_thread_count(None, u32::MAX), MAX_CONVERT_THREADS);

        // A nonsense detection still yields a usable pool.
        assert_eq!(resolve_thread_count(None, 0), 1);
    }

    /// Pins the tier policy against real Apple silicon layouts, none of which
    /// beyond this machine are to hand.
    #[cfg(target_os = "macos")]
    #[test]
    fn fast_cores_counts_every_non_efficiency_tier() {
        let m2 = [("Performance".into(), 4), ("Efficiency".into(), 4)];
        assert_eq!(fast_cores_from_tiers(&m2), 4);

        // M4: fewer performance cores than efficiency cores.
        let m4 = [("Performance".into(), 4), ("Efficiency".into(), 6)];
        assert_eq!(fast_cores_from_tiers(&m4), 4);

        // M5 Ultra: 36 cores as 12 super + 24 performance, no efficiency tier.
        // Taking level 0 alone would yield 12 and throw away 24 fast cores.
        let m5_ultra = [("Super".into(), 12), ("Performance".into(), 24)];
        assert_eq!(fast_cores_from_tiers(&m5_ultra), 36);

        // M6: 2 super + 4 performance + 6 efficiency. All three tiers coexist,
        // so "performance" is a tier in its own right and not efficiency
        // renamed; only the efficiency tier is dropped.
        let m6 = [
            ("Super".into(), 2),
            ("Performance".into(), 4),
            ("Efficiency".into(), 6),
        ];
        assert_eq!(fast_cores_from_tiers(&m6), 6);
    }

    /// If Apple renames the efficiency tier the match fails open, including
    /// those cores rather than discarding most of the machine. Overshooting the
    /// pool costs ~1-2%; undershooting costs far more.
    #[cfg(target_os = "macos")]
    #[test]
    fn fast_cores_fails_open_on_an_unrecognised_tier_name() {
        let renamed = [("Performance".into(), 4), ("E-Core".into(), 4)];
        assert_eq!(fast_cores_from_tiers(&renamed), 8);
    }

    /// The tier names really are readable on this machine, so the policy above
    /// is driven by data rather than by an assumption about the sysctl.
    #[cfg(target_os = "macos")]
    #[test]
    fn perflevel_names_are_readable() {
        let levels = sysctl_u32("hw.nperflevels").expect("macOS reports hw.nperflevels");
        assert!(levels >= 1);
        let name = sysctl_string("hw.perflevel0.name").expect("perflevel0 has a name");
        assert!(!name.is_empty(), "perflevel0.name was empty");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn disable_vimage_is_read_as_a_value() {
        for off in [
            None,
            Some(""),
            Some("  "),
            Some("0"),
            Some("false"),
            Some(" False "),
        ] {
            assert!(!vimage_disabled(off), "{off:?} must keep vImage");
        }
        for on in ["1", "true", "yes"] {
            assert!(vimage_disabled(Some(on)), "{on:?} must disable vImage");
        }
    }

    /// The override is the escape hatch for a machine wider than this one, so
    /// it must beat the sanity bound — and must not be trusted blindly.
    #[cfg(target_os = "macos")]
    #[test]
    fn thread_count_override_bypasses_the_bound() {
        assert_eq!(resolve_thread_count(Some("16"), 4), 16);
        assert_eq!(resolve_thread_count(Some(" 24 "), 4), 24);

        // Past MAX_CONVERT_THREADS, which detection alone can never reach.
        assert_eq!(
            resolve_thread_count(Some(&MAX_OVERRIDE_THREADS.to_string()), 4),
            MAX_OVERRIDE_THREADS
        );

        // Garbage, zero and absurd values fall back to detection rather than
        // taking the process down or spawning thousands of threads.
        for bad in ["", "  ", "no", "-1", "0", "65", "999999", "4.5"] {
            assert_eq!(
                resolve_thread_count(Some(bad), 4),
                4,
                "STROM_VIDEOCONVERT_THREADS={:?} should have been rejected",
                bad
            );
        }
    }
}

#[cfg(test)]
mod interop_tests {
    use super::*;

    fn gl(vendor: &str, renderer: &str) -> GlRendererInfo {
        GlRendererInfo {
            renderer: renderer.to_string(),
            version: String::new(),
            vendor: vendor.to_string(),
            glsl_version: String::new(),
        }
    }

    #[test]
    fn wsl_is_unlikely_whatever_the_renderer() {
        assert!(cuda_gl_interop_unlikely_for(true, None));
        assert!(cuda_gl_interop_unlikely_for(
            true,
            Some(&gl(
                "NVIDIA Corporation",
                "NVIDIA GeForce RTX 3080/PCIe/SSE2"
            ))
        ));
    }

    #[test]
    fn non_nvidia_renderer_is_unlikely() {
        assert!(cuda_gl_interop_unlikely_for(
            false,
            Some(&gl("Mesa", "llvmpipe (LLVM 15.0.6, 256 bits)"))
        ));
        assert!(cuda_gl_interop_unlikely_for(
            false,
            Some(&gl("Intel", "Mesa Intel(R) UHD Graphics 630"))
        ));
    }

    #[test]
    fn nvidia_renderer_is_not_flagged() {
        assert!(!cuda_gl_interop_unlikely_for(
            false,
            Some(&gl(
                "NVIDIA Corporation",
                "NVIDIA GeForce RTX 3080/PCIe/SSE2"
            ))
        ));
        // Either string naming NVIDIA is enough, as in the NVENC check.
        assert!(!cuda_gl_interop_unlikely_for(
            false,
            Some(&gl("", "NVIDIA GeForce RTX 3080"))
        ));
    }

    #[test]
    fn unknown_renderer_gives_no_warning() {
        assert!(!cuda_gl_interop_unlikely_for(false, None));
        assert!(!cuda_gl_interop_unlikely_for(false, Some(&gl("", ""))));
    }
}

/// The GPU session state machine, with the re-probe injected (#1335). No GPU
/// and no GStreamer element needed.
#[cfg(test)]
mod gpu_session_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const INTERVAL: Duration = Duration::from_secs(30);

    fn tracker(has_nvcodec: bool) -> Arc<GpuSessionTracker> {
        Arc::new(GpuSessionTracker::new(has_nvcodec, INTERVAL))
    }

    fn fail(t: &Arc<GpuSessionTracker>, probe: Result<(), String>) {
        let handle = t
            .handle_failure(
                "flow-a".into(),
                "enc:nvh264enc0".into(),
                "Could not initialize supporting library".into(),
                move || probe,
            )
            .expect("a re-probe runs");
        handle.join().unwrap();
    }

    #[test]
    fn no_nvcodec_reports_no_gpu_and_never_probes() {
        let t = tracker(false);
        assert_eq!(t.info().state, GpuSessionState::NoGpu);
        let ran = Arc::new(AtomicUsize::new(0));
        let r = ran.clone();
        let handle = t.handle_failure("f".into(), "e".into(), "x".into(), move || {
            r.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        assert!(handle.is_none());
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        assert_eq!(t.info(), GpuSessionInfo::default());
    }

    #[test]
    fn a_host_with_nvcodec_and_no_failure_is_ok() {
        let info = tracker(true).info();
        assert_eq!(info.state, GpuSessionState::Ok);
        assert!(info.last_failure.is_none() && info.last_reprobe.is_none());
    }

    #[test]
    fn failure_then_failing_probe_is_failed() {
        let t = tracker(true);
        fail(&t, Err("no CUDA context".into()));
        let info = t.info();
        assert_eq!(info.state, GpuSessionState::Failed);
        let failure = info.last_failure.expect("failure kept");
        assert_eq!(failure.flow_id, "flow-a");
        assert_eq!(failure.element, "enc:nvh264enc0");
        let probe = info.last_reprobe.expect("re-probe recorded");
        assert!(!probe.ok);
        assert_eq!(probe.error.as_deref(), Some("no CUDA context"));
    }

    #[test]
    fn failure_then_passing_probe_is_ok_and_keeps_the_failure() {
        let t = tracker(true);
        fail(&t, Ok(()));
        let info = t.info();
        assert_eq!(info.state, GpuSessionState::Ok);
        assert!(info.last_failure.is_some());
        assert!(info.last_reprobe.expect("re-probe recorded").ok);
    }

    #[test]
    fn failed_clears_only_when_a_later_probe_passes() {
        let t = tracker(true);
        fail(&t, Err("broken".into()));
        // The next failure is past the rate limit.
        let later = Instant::now() + INTERVAL * 2;
        assert!(t.record_failure(later, "f".into(), "e".into(), "x".into()));
        assert_eq!(t.info().state, GpuSessionState::Failed);
        t.finish_reprobe(Ok(()));
        assert_eq!(t.info().state, GpuSessionState::Ok);
    }

    #[test]
    fn one_reprobe_at_a_time_and_rate_limited() {
        let t = tracker(true);
        let t0 = Instant::now();
        assert!(t.record_failure(t0, "f".into(), "e".into(), "1".into()));
        // Running: a second failure is recorded but starts nothing.
        assert!(!t.record_failure(t0, "f".into(), "e".into(), "2".into()));
        assert_eq!(t.info().last_failure.unwrap().error, "2");
        t.finish_reprobe(Err("broken".into()));
        // Finished, but inside the interval.
        assert!(!t.record_failure(t0 + INTERVAL / 2, "f".into(), "e".into(), "3".into()));
        // Past the interval.
        assert!(t.record_failure(t0 + INTERVAL, "f".into(), "e".into(), "4".into()));
    }

    #[test]
    fn a_panicking_probe_does_not_wedge_the_tracker() {
        let t = tracker(true);
        let handle = t
            .handle_failure("f".into(), "e".into(), "x".into(), || panic!("probe"))
            .expect("runs");
        handle.join().unwrap();
        assert_eq!(t.info().state, GpuSessionState::Failed);
        assert!(t.record_failure(
            Instant::now() + INTERVAL,
            "f".into(),
            "e".into(),
            "y".into()
        ));
    }

    #[test]
    fn reading_the_state_does_not_probe() {
        let t = tracker(true);
        for _ in 0..3 {
            let _ = t.info();
        }
        // Nothing claimed: the first failure still gets its re-probe.
        assert!(t.record_failure(Instant::now(), "f".into(), "e".into(), "x".into()));
    }

    #[test]
    fn nvcodec_classification() {
        assert!(is_nvcodec_factory(Some("nvcodec"), Some("anything")));
        assert!(!is_nvcodec_factory(Some("coreelements"), Some("nvh264enc")));
        assert!(is_nvcodec_factory(None, Some("nvh264enc")));
        assert!(is_nvcodec_factory(None, Some("cudadownload")));
        assert!(!is_nvcodec_factory(None, Some("x264enc")));
        assert!(!is_nvcodec_factory(None, None));
    }
}
