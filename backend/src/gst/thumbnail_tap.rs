//! Reusable thumbnail tap for GStreamer video chains.
//!
//! Provides a tee-based tap that sits passively in a video chain.
//! When thumbnails are requested, it lazily attaches a processing branch
//! on the running pipeline. The branch auto-detaches after an idle timeout.
//!
//! Processing branch (when active):
//! ```text
//! [tee] ─┬─ (passthrough)
//!         └─ queue ─[pad probe: rate limit]─→ [scale and convert]
//!            → capsfilter(RGBA,WxH,PAR 1/1) → appsink
//! ```
//!
//! W and H keep the shape the source is shown in (its size and pixel aspect
//! ratio, read from the tee's caps when the branch attaches) and fit inside
//! the configured width and height, see [`fit_size`]. A portrait source gives
//! a portrait thumbnail; no bars are drawn. A source that changes size while
//! the branch is attached keeps the old shape until the branch is re-attached.
//!
//! The tap is a consumer of whatever the tee carries. The scale-and-convert
//! chain is what [`video_adapt::decide`] calls for with
//! `Consumer::ScaleConvert`, from the tee's negotiated caps, for an output of
//! RGBA at the thumbnail's size in system memory: for GL memory in any format
//! or texture target, `glcolorconvert ! glcolorscale ! glcolorconvert`, then
//! the download, so only the small frame crosses the bus; for GPU memory
//! whose scaler is missing, its download, then `videoscale ! videoconvert`;
//! for system memory, `videoscale ! videoconvert`. What it cannot read (GPU
//! memory nothing here downloads, anything but raw video) is refused before
//! anything is attached to the tee. So is DMABuf, although `decide` has a
//! chain for it: attaching that chain to a running pipeline made the decoder
//! stop its source on Intel VA (#1972). A thumbnail of DMABuf is #2036.
//!
//! Frame rate is limited via a pad probe on the queue src pad that drops
//! buffers arriving sooner than `update_interval`. This is invisible to
//! caps negotiation (unlike videorate). The appsink callback does
//! lightweight JPEG encoding on the already-scaled frame.

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use image::RgbImage;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, error, warn};

use crate::gst::thumbnail::ThumbnailError;
use crate::gst::video_adapt::{self, Consumer, Refusal, DMABUF_MEMORY_FEATURE};

/// Configuration for a thumbnail tap.
#[derive(Debug, Clone)]
pub struct ThumbnailTapConfig {
    /// Target thumbnail width in pixels.
    pub width: u32,
    /// Target thumbnail height in pixels.
    pub height: u32,
    /// JPEG quality (0-100).
    pub jpeg_quality: u8,
    /// Detach the branch after this duration of inactivity.
    pub idle_timeout: Duration,
    /// Minimum interval between frame captures in the appsink callback.
    pub update_interval: Duration,
    /// Oldest picture the tap still serves. A source that stops sending
    /// frames leaves its last picture behind; past this age the tap answers
    /// Timeout instead of passing it off as live. A few `update_interval`s,
    /// so a late grab or two do not make the picture flicker. Sources that
    /// stand still but keep sending (a paused player repeats its frame) stay
    /// fresh. Raised to at least two `update_interval`s, the tap's own gap
    /// between pictures.
    ///
    /// A source that sends frames less often than `max_age` (a slideshow, a
    /// timelapse, a screen share or NDI source that only sends on change)
    /// alternates between a picture and Timeout, although it runs. The tap
    /// cannot tell it from a source that stopped.
    pub max_age: Duration,
}

impl Default for ThumbnailTapConfig {
    fn default() -> Self {
        Self {
            width: 320,
            height: 180,
            jpeg_quality: 75,
            idle_timeout: Duration::from_secs(10),
            update_interval: Duration::from_secs(1),
            max_age: Duration::from_secs(3),
        }
    }
}

/// Internal mutable state for a thumbnail tap.
struct TapState {
    /// Whether the processing branch is currently attached.
    active: bool,
    /// When a thumbnail was last requested (used for idle timeout).
    last_request: Instant,
    /// GStreamer elements in the processing branch (for cleanup).
    branch_elements: Vec<gst::Element>,
    /// The tee request pad connected to the branch.
    tee_src_pad: Option<gst::Pad>,
    /// Cached JPEG bytes and the time they were generated.
    cached_jpeg: Option<(Vec<u8>, Instant)>,
    /// The tee caps last refused, so a polling client logs the refusal once.
    refused_caps: Option<gst::Caps>,
}

impl TapState {
    fn new() -> Self {
        Self {
            active: false,
            last_request: Instant::now(),
            branch_elements: Vec::new(),
            tee_src_pad: None,
            cached_jpeg: None,
            refused_caps: None,
        }
    }
}

/// A thumbnail tap that sits passively in a video chain via a tee element.
///
/// When thumbnails are requested, it lazily attaches a processing branch
/// that uses GStreamer-native elements for format conversion and scaling.
/// The branch auto-detaches after a configurable idle timeout.
pub struct ThumbnailTap {
    tee: gst::Element,
    pipeline: gst::Pipeline,
    config: ThumbnailTapConfig,
    state: Arc<Mutex<TapState>>,
    /// Orders attaching and detaching. Detaching stops the branch without
    /// the state lock: the appsink callback takes that lock to store a frame,
    /// and stopping waits for the callback.
    lifecycle: Mutex<()>,
    name_prefix: String,
}

impl ThumbnailTap {
    /// Create a new thumbnail tap with an existing tee element.
    ///
    /// The tee must already be added to the pipeline and linked into
    /// the video chain. It should have `allow-not-linked=true`.
    pub fn new_with_tee(
        pipeline: &gst::Pipeline,
        name_prefix: &str,
        tee: gst::Element,
        mut config: ThumbnailTapConfig,
    ) -> Self {
        // A picture is grabbed once per update_interval; a shorter max_age
        // would answer Timeout between two grabs of a running source.
        config.max_age = config.max_age.max(config.update_interval.saturating_mul(2));
        Self {
            tee,
            pipeline: pipeline.clone(),
            config,
            state: Arc::new(Mutex::new(TapState::new())),
            lifecycle: Mutex::new(()),
            name_prefix: name_prefix.to_string(),
        }
    }

    /// Request a thumbnail. Activates the branch if needed. Returns JPEG bytes.
    pub fn get_thumbnail(&self) -> Result<Vec<u8>, ThumbnailError> {
        let mut state = self.state.lock().unwrap();
        state.last_request = Instant::now();

        // Activate branch if not active
        if !state.active {
            drop(state); // Release lock before activation
            self.activate_branch()?;
            // After activation, there's no frame yet
            return Err(ThumbnailError::Timeout);
        }

        // Return the cached JPEG while it is younger than `max_age`: a grab
        // or two late is better than a flicker, but a picture from a source
        // that stopped would pass for a live one.
        if let Some((ref jpeg, captured)) = state.cached_jpeg {
            if captured.elapsed() <= self.config.max_age {
                return Ok(jpeg.clone());
            }
        }

        // Branch active but no frame captured yet, or none for `max_age`
        Err(ThumbnailError::Timeout)
    }

    /// Check idle timeout and detach branch if no requests for `idle_timeout`.
    pub fn maybe_deactivate(&self) {
        let state = self.state.lock().unwrap();
        if state.active && state.last_request.elapsed() > self.config.idle_timeout {
            drop(state);
            if let Err(e) = self.deactivate_branch() {
                warn!(
                    "Failed to deactivate thumbnail branch for {}: {}",
                    self.name_prefix, e
                );
            }
        }
    }

    /// Attach the processing branch to the tee on the running pipeline.
    fn activate_branch(&self) -> Result<(), ThumbnailError> {
        let _lifecycle = self.lifecycle.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        if state.active {
            return Ok(());
        }

        // Don't activate until the pipeline is fully in PLAYING state.
        let pipeline_state = self.pipeline.current_state();
        let tee_caps = self.tee.static_pad("sink").and_then(|p| p.current_caps());
        let has_caps = tee_caps.is_some();

        debug!(
            "activate_branch check for {}: pipeline_state={:?}, tee_has_caps={}, tee_name={}",
            self.name_prefix,
            pipeline_state,
            has_caps,
            self.tee.name()
        );

        let (_, _, pending_state) = self.pipeline.state(gst::ClockTime::ZERO);
        let ok = pipeline_state == gst::State::Playing
            || (pipeline_state == gst::State::Paused && pending_state == gst::State::Playing);
        if !ok {
            debug!(
                "Skipping activation for {}: pipeline not Playing (state={:?}, pending={:?})",
                self.name_prefix, pipeline_state, pending_state
            );
            return Err(ThumbnailError::PipelineNotRunning);
        }

        let Some(tee_caps) = tee_caps else {
            debug!(
                "Skipping activation for {}: no caps on tee sink",
                self.name_prefix
            );
            return Err(ThumbnailError::PipelineNotRunning);
        };

        // The thumbnail: RGBA at its size, in system memory, for the JPEG
        // encoder. Its size has the shape the source is shown in and fits the
        // configured box; square pixels, so the scaler does not stretch it.
        let (out_width, out_height) = thumbnail_size(&tee_caps, &self.config);
        let caps_str = format!(
            "video/x-raw,format=RGBA,width={},height={},pixel-aspect-ratio=1/1",
            out_width, out_height
        );
        let caps = gst::Caps::from_str(&caps_str)
            .map_err(|e| ThumbnailError::FrameMapping(format!("caps: {}", e)))?;

        // What the tee carries decides the branch, as for Video Format: GPU
        // memory is scaled where it is when its scaler takes it (GL in any
        // format or texture target goes through `glcolorconvert` first), then
        // downloaded small; otherwise it is downloaded first and scaled on
        // the CPU. What the CPU cannot read is refused here, before anything
        // is attached. A branch that cannot take the tee's caps would only
        // have its link refused.
        //
        // DMABuf is refused without asking `decide`: attaching its chain to
        // the running tee made `vah264dec` fail its allocation and stop the
        // source, programme output with it (#1972, #2036).
        let dmabuf = tee_caps
            .features(0)
            .is_some_and(|features| features.contains(DMABUF_MEMORY_FEATURE));
        let decided = if dmabuf {
            Err(Refusal::UnsupportedMemory {
                feature: DMABUF_MEMORY_FEATURE.to_string(),
            })
        } else {
            video_adapt::decide(
                &tee_caps,
                Consumer::ScaleConvert(&caps),
                video_adapt::factory_available,
            )
        };
        let adapters = match decided {
            Ok(adapters) => {
                state.refused_caps = None;
                adapters
            }
            Err(refusal) => {
                if state.refused_caps.as_ref() != Some(&tee_caps) {
                    warn!(
                        "Thumbnail for {} not attached: the tee carries {} ({})",
                        self.name_prefix, tee_caps, refusal
                    );
                    state.refused_caps = Some(tee_caps.clone());
                }
                return Err(ThumbnailError::UnsupportedFormat(format!(
                    "{}: {}",
                    tee_caps, refusal
                )));
            }
        };

        debug!(
            "Activating thumbnail branch for {} ({}x{})",
            self.name_prefix, out_width, out_height
        );

        let prefix = &self.name_prefix;

        // Create elements.
        // Queue overrides: leaky + single-buffer so the thumbnail branch never
        // backpressures the main video chain and always processes the latest frame.
        let queue = gst::ElementFactory::make("queue")
            .name(format!("{}_thumb_queue", prefix))
            .property_from_str("leaky", "downstream")
            .property("max-size-buffers", 1u32)
            .property("max-size-time", 0u64)
            .property("max-size-bytes", 0u32)
            .build()
            .map_err(|e| ThumbnailError::FrameMapping(format!("queue: {}", e)))?;

        let adapter_prefix = format!("{}_thumb", prefix);

        let branch_elements = video_adapt::build_elements(&adapters, &adapter_prefix)
            .map_err(ThumbnailError::FrameMapping)?;
        for element in &branch_elements {
            // Threads the CPU conversion on macOS; a no-op elsewhere.
            crate::gpu::configure_video_convert(element);
        }

        let capsfilter = gst::ElementFactory::make("capsfilter")
            .name(format!("{}_thumb_caps", prefix))
            .property("caps", &caps)
            .build()
            .map_err(|e| ThumbnailError::FrameMapping(format!("capsfilter: {}", e)))?;

        // `async` off: the branch joins a pipeline that is already running, and
        // a sink still wanting a preroll answers that state change with ASYNC,
        // taking the pipeline back to PAUSED until a frame arrives. Activation
        // is allowed during that wait, and a branch attached inside one never
        // completes its own state change: it takes a single buffer, then blocks
        // its streaming thread.
        let appsink = gst_app::AppSink::builder()
            .name(format!("{}_thumb_sink", prefix))
            .max_buffers(1)
            .drop(true)
            .sync(false)
            .async_(false)
            .build();

        // Set up appsink callback — pad probe on queue src limits fps,
        // so every frame that arrives here should be encoded.
        // Weak: the appsink is one of the branch elements the state holds, so
        // a strong handle here would keep the branch alive after the pipeline
        // is gone, if it was never detached.
        let callback_state = Arc::downgrade(&self.state);
        let jpeg_quality = self.config.jpeg_quality;
        let callback_prefix = self.name_prefix.clone();
        let frame_count = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let first_frame_time = Arc::new(Mutex::new(None::<Instant>));

        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let count = frame_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let mut first = first_frame_time.lock().unwrap();
                    let start = *first.get_or_insert_with(Instant::now);
                    let elapsed = start.elapsed().as_secs_f64();
                    if count.is_multiple_of(10) {
                        let fps = if elapsed > 0.0 {
                            count as f64 / elapsed
                        } else {
                            0.0
                        };
                        debug!(
                            "Thumbnail tap {}: {} frames in {:.1}s ({:.2} fps)",
                            callback_prefix, count, elapsed, fps
                        );
                    }

                    let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                    let buffer = sample.buffer().ok_or(gst::FlowError::Error)?;
                    let caps = sample.caps().ok_or(gst::FlowError::Error)?;

                    let video_info =
                        gst_video::VideoInfo::from_caps(caps).map_err(|_| gst::FlowError::Error)?;

                    let frame =
                        gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &video_info)
                            .map_err(|_| gst::FlowError::Error)?;

                    // Frame is already RGBA at target size thanks to the pipeline
                    match encode_rgba_frame_as_jpeg(&frame, jpeg_quality) {
                        Ok(jpeg) => {
                            let Some(callback_state) = callback_state.upgrade() else {
                                return Err(gst::FlowError::Flushing);
                            };
                            let mut state = callback_state.lock().unwrap();
                            state.cached_jpeg = Some((jpeg, Instant::now()));
                        }
                        Err(e) => {
                            error!(
                                "JPEG encoding failed in thumbnail tap {}: {}",
                                callback_prefix, e
                            );
                        }
                    }

                    Ok(gst::FlowSuccess::Ok)
                })
                .build(),
        );

        // Build the full element chain:
        //   queue [pad probe] → [what decide() called for] → capsfilter → appsink
        let mut elements: Vec<gst::Element> = vec![queue.clone()];
        elements.extend(branch_elements.iter().cloned());
        elements.push(capsfilter.clone());
        elements.push(appsink.upcast_ref::<gst::Element>().clone());

        // Add all elements to the pipeline, with rollback on failure
        let mut added: Vec<gst::Element> = Vec::new();
        let add_result = (|| -> Result<(), ThumbnailError> {
            for elem in &elements {
                self.pipeline.add(elem).map_err(|e| {
                    ThumbnailError::FrameMapping(format!(
                        "Failed to add {} to pipeline: {}",
                        elem.name(),
                        e
                    ))
                })?;
                added.push(elem.clone());
            }

            // Link the chain sequentially
            for pair in elements.windows(2) {
                pair[0].link(&pair[1]).map_err(|e| {
                    ThumbnailError::FrameMapping(format!(
                        "Failed to link {}→{}: {}",
                        pair[0].name(),
                        pair[1].name(),
                        e
                    ))
                })?;
            }

            // Rate-limit via pad probe on queue src: drop buffers that arrive
            // sooner than update_interval since the last passed buffer.
            // This is invisible to caps negotiation (unlike videorate).
            let probe_interval_ms = self.config.update_interval.as_millis() as u64;
            let probe_epoch = Instant::now();
            let probe_last_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let queue_src = queue
                .static_pad("src")
                .ok_or_else(|| ThumbnailError::PadNotFound("queue src".to_string()))?;
            queue_src.add_probe(gst::PadProbeType::BUFFER, move |_pad, _info| {
                let now_ms = probe_epoch.elapsed().as_millis() as u64;
                let last = probe_last_ms.load(std::sync::atomic::Ordering::Relaxed);
                if now_ms.saturating_sub(last) < probe_interval_ms {
                    return gst::PadProbeReturn::Drop;
                }
                probe_last_ms.store(now_ms, std::sync::atomic::Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });

            // Start the branch from the sink up, and only then let the tee
            // feed it. An element not running yet answers a push with
            // FLUSHING, and the tee hands that upstream (allow-not-linked
            // forgives only NOT_LINKED): the tapped chain's source pauses its
            // task without an error, and picture and thumbnail stand still.
            for elem in elements.iter().rev() {
                elem.sync_state_with_parent().map_err(|e| {
                    ThumbnailError::FrameMapping(format!(
                        "Failed to sync {} state: {}",
                        elem.name(),
                        e
                    ))
                })?;
            }

            // Request a high-numbered pad (src_999) to avoid colliding with
            // pipeline-assigned pads (src_0, src_1, ...) regardless of activation order.
            // This is intentional — auto-assigned pads would work but a fixed name
            // makes the branch easily identifiable in debug graphs and logs.
            let tee_pad = self
                .tee
                .request_pad_simple("src_999")
                .ok_or_else(|| ThumbnailError::PadNotFound("tee src_999".to_string()))?;
            let queue_sink = queue
                .static_pad("sink")
                .ok_or_else(|| ThumbnailError::PadNotFound("queue sink".to_string()))?;
            tee_pad.link(&queue_sink).map_err(|e| {
                ThumbnailError::FrameMapping(format!("Failed to link tee→queue: {}", e))
            })?;

            Ok(())
        })();

        if let Err(e) = add_result {
            // Rollback: release the tee pad, if it was requested, so the next
            // attempt can request it again, and remove any elements we added.
            if let Some(tee_pad) = self.tee.static_pad("src_999") {
                if let Some(peer) = tee_pad.peer() {
                    let _ = tee_pad.unlink(&peer);
                }
                self.tee.release_request_pad(&tee_pad);
            }
            for elem in &added {
                let _ = elem.set_state(gst::State::Null);
                let _ = self.pipeline.remove(elem);
            }
            return Err(e);
        }

        // Retrieve the tee src pad for later cleanup
        let tee_src_pad = self
            .tee
            .static_pad("src_999")
            .ok_or_else(|| ThumbnailError::PadNotFound("tee src_999 after link".to_string()))?;

        state.branch_elements = elements;
        state.tee_src_pad = Some(tee_src_pad);
        state.active = true;

        debug!("Thumbnail branch activated for {}", self.name_prefix);
        Ok(())
    }

    /// Detach the processing branch from the tee.
    fn deactivate_branch(&self) -> Result<(), ThumbnailError> {
        let _lifecycle = self.lifecycle.lock().unwrap();

        // Take the branch out of the state and release the state lock before
        // stopping it: a frame still in the branch reaches the appsink
        // callback, which needs that lock, and stopping waits for it.
        let (branch_elements, tee_src_pad) = {
            let mut state = self.state.lock().unwrap();
            if !state.active {
                return Ok(());
            }
            state.active = false;
            (
                std::mem::take(&mut state.branch_elements),
                state.tee_src_pad.take(),
            )
        };

        debug!("Deactivating thumbnail branch for {}", self.name_prefix);

        // Unlink tee src pad from queue sink
        if let Some(ref tee_src_pad) = tee_src_pad {
            if let Some(peer) = tee_src_pad.peer() {
                let _ = tee_src_pad.unlink(&peer);
            }
            // Release the request pad
            self.tee.release_request_pad(tee_src_pad);
        }

        // Set all branch elements to Null and remove from pipeline
        for elem in &branch_elements {
            let _ = elem.set_state(gst::State::Null);
        }
        for elem in &branch_elements {
            let _ = self.pipeline.remove(elem);
        }
        // The picture showed what the branch saw; without the branch it
        // goes stale and would pass for a live one after the next attach.
        // Cleared once the branch is stopped: its last frame may still have
        // landed while it stopped.
        self.state.lock().unwrap().cached_jpeg = None;

        debug!("Thumbnail branch deactivated for {}", self.name_prefix);
        Ok(())
    }
}

impl std::fmt::Debug for ThumbnailTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbnailTap")
            .field("name_prefix", &self.name_prefix)
            .field("config", &self.config)
            .finish()
    }
}

/// The thumbnail's size for the tee's negotiated caps: see [`fit_size`].
///
/// Falls back to the configured size when the caps carry no usable size, which
/// is what the tap always did.
fn thumbnail_size(tee_caps: &gst::Caps, config: &ThumbnailTapConfig) -> (u32, u32) {
    let fallback = (config.width, config.height);
    let Some(s) = tee_caps.structure(0) else {
        return fallback;
    };
    let (Ok(width), Ok(height)) = (s.get::<i32>("width"), s.get::<i32>("height")) else {
        return fallback;
    };
    let par = s
        .get::<gst::Fraction>("pixel-aspect-ratio")
        .unwrap_or_else(|_| gst::Fraction::new(1, 1));
    let (Ok(width), Ok(height), Ok(par_n), Ok(par_d)) = (
        u32::try_from(width),
        u32::try_from(height),
        u32::try_from(par.numer()),
        u32::try_from(par.denom()),
    ) else {
        return fallback;
    };
    fit_size(
        (width, height),
        (par_n, par_d),
        (config.width, config.height),
    )
}

/// The largest even size that keeps the shape a `source` frame of `par`
/// (pixel aspect ratio, numerator and denominator) is shown in and fits inside
/// `bounds` (width and height).
///
/// Even, because converters and encoders downstream are happiest with it; the
/// size is rounded to the nearest even number and never goes past `bounds`
/// (an odd bound is rounded down) nor below 2, except for a bound of 1. A zero
/// in the source or the PAR gives `bounds`, as before the shape was kept.
pub(crate) fn fit_size(source: (u32, u32), par: (u32, u32), bounds: (u32, u32)) -> (u32, u32) {
    let (max_w, max_h) = (u128::from(bounds.0), u128::from(bounds.1));
    // The shape the frame is shown in: display width : display height.
    let display_w = u128::from(source.0) * u128::from(par.0);
    let display_h = u128::from(source.1) * u128::from(par.1);
    if display_w == 0 || display_h == 0 || max_w == 0 || max_h == 0 {
        return bounds;
    }
    let (w, h) = if display_w * max_h >= display_h * max_w {
        // As wide as the box or wider: the width limits.
        (max_w, max_w * display_h / display_w)
    } else {
        (max_h * display_w / display_h, max_h)
    };
    (even_within(w, bounds.0), even_within(h, bounds.1))
}

/// `value` rounded to the nearest even number, at least 2 and at most `max`
/// (rounded down to even). Only a `max` of 1 gives an odd size. `max` is not 0.
fn even_within(value: u128, max: u32) -> u32 {
    let rounded = value.saturating_add(1) / 2 * 2;
    let capped = if rounded > u128::from(max) {
        max & !1
    } else {
        // At most `max`, so it fits.
        u32::try_from(rounded).unwrap_or(max)
    };
    if capped < 2 {
        max.min(2)
    } else {
        capped
    }
}

/// Encode an RGBA video frame as JPEG.
///
/// The frame is expected to be RGBA format (already scaled by the GStreamer
/// pipeline). The JPEG has the frame's own size, as negotiated. Alpha is
/// stripped during encoding.
fn encode_rgba_frame_as_jpeg(
    frame: &gst_video::VideoFrameRef<&gst::BufferRef>,
    quality: u8,
) -> Result<Vec<u8>, ThumbnailError> {
    let width = frame.width();
    let height = frame.height();
    let data = frame
        .plane_data(0)
        .map_err(|e| ThumbnailError::FrameMapping(format!("Failed to get plane data: {}", e)))?;
    let stride = frame.plane_stride()[0] as usize;

    // Strip alpha: RGBA → RGB
    let mut rgb_data = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height as usize {
        let row_start = y * stride;
        for x in 0..width as usize {
            let px = row_start + x * 4;
            rgb_data.push(data[px]);
            rgb_data.push(data[px + 1]);
            rgb_data.push(data[px + 2]);
        }
    }

    let img = RgbImage::from_raw(width, height, rgb_data)
        .ok_or_else(|| ThumbnailError::FrameMapping("Failed to create RGB image".to_string()))?;

    let mut buffer = std::io::Cursor::new(Vec::new());
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buffer, quality);
    encoder
        .encode(
            img.as_raw(),
            img.width(),
            img.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| ThumbnailError::JpegEncoding(e.to_string()))?;

    Ok(buffer.into_inner())
}

/// Shared storage for thumbnail taps, indexed by block_id, then by input index.
pub type ThumbnailTapStore = Arc<Mutex<HashMap<String, Vec<ThumbnailTap>>>>;

use std::collections::HashMap;

/// Create a new empty thumbnail tap store.
pub fn new_tap_store() -> ThumbnailTapStore {
    Arc::new(Mutex::new(HashMap::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detaching must not wait on a frame the branch is still encoding.
    /// The appsink callback stores its JPEG under the tap's state lock; a
    /// detach that held that lock while stopping the branch waited for
    /// the streaming thread, which waited for the lock: the tap, and every
    /// request for it, hung for good. A source that never waits and no
    /// rate limit keep a frame in the branch at every detach.
    #[test]
    fn test_detaching_never_waits_on_the_branch() {
        const ATTACHES: usize = 20;

        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "videotestsrc ! video/x-raw,width=320,height=180 ! \
             tee name=t allow-not-linked=true ! queue ! fakesink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let tee = pipeline.by_name("t").unwrap();
        let config = ThumbnailTapConfig {
            update_interval: Duration::ZERO,
            ..Default::default()
        };
        let tap = Arc::new(ThumbnailTap::new_with_tee(
            &pipeline,
            "detach_test",
            tee,
            config,
        ));
        pipeline.set_state(gst::State::Playing).unwrap();
        let (res, _, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        assert!(res.is_ok());

        let mut hung_at = None;
        for attempt in 0..ATTACHES {
            tap.activate_branch().unwrap();

            // Detach once frames reach the callback.
            let deadline = Instant::now() + Duration::from_millis(500);
            while tap.state.lock().unwrap().cached_jpeg.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            tap.state.lock().unwrap().cached_jpeg = None;

            let (done, detached) = std::sync::mpsc::channel();
            let detaching = tap.clone();
            std::thread::spawn(move || {
                let _ = detaching.deactivate_branch();
                let _ = done.send(());
            });
            if detached.recv_timeout(Duration::from_secs(5)).is_err() {
                hung_at = Some(attempt);
                break;
            }
        }
        if hung_at.is_none() {
            pipeline.set_state(gst::State::Null).unwrap();
        }

        assert_eq!(hung_at, None, "detaching the branch hung");
    }

    /// A picture belongs to the branch that made it. Once the branch is
    /// detached the tee's frames go nowhere, so after the next attach the
    /// old picture is no proof that anything still flows: a chain that
    /// stopped meanwhile must answer Timeout, not its last frame from
    /// before.
    #[test]
    fn test_reattached_tap_does_not_serve_a_picture_from_before() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=180,framerate=30/1 ! \
             tee name=t allow-not-linked=true ! queue ! fakesink sync=true",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let tee = pipeline.by_name("t").unwrap();
        let tap =
            ThumbnailTap::new_with_tee(&pipeline, "stale_test", tee.clone(), Default::default());
        pipeline.set_state(gst::State::Playing).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut picture = tap.get_thumbnail();
        while picture.is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            picture = tap.get_thumbnail();
        }
        assert!(picture.is_ok(), "no picture while the chain runs");

        tap.deactivate_branch().unwrap();
        // The chain stops: no frame reaches the tee any more.
        tee.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !tap.state.lock().unwrap().active && Instant::now() < deadline {
            let _ = tap.get_thumbnail();
            std::thread::sleep(Duration::from_millis(20));
        }
        let picture = tap.get_thumbnail();
        pipeline.set_state(gst::State::Null).unwrap();

        assert!(
            matches!(picture, Err(ThumbnailError::Timeout)),
            "reattached tap answered {:?} without a new frame",
            picture.map(|jpeg| jpeg.len())
        );
    }

    /// Attaching the branch must never stop the chain it taps. A tee pad
    /// linked to a branch that is not running yet answers the tee's push
    /// with FLUSHING, and the tee hands that upstream: the source pauses
    /// its task without an error, the chain stands still and the branch,
    /// active, waits for a frame that never comes (504 for as long as it is
    /// polled). A source that never waits makes the window between
    /// linking and starting the branch easy to hit.
    #[test]
    fn test_attaching_never_stops_the_tapped_chain() {
        use std::sync::atomic::{AtomicU64, Ordering};

        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "videotestsrc ! video/x-raw,width=64,height=36 ! \
             tee name=t allow-not-linked=true ! queue ! fakesink name=out sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let passed = Arc::new(AtomicU64::new(0));
        let counter = passed.clone();
        pipeline
            .by_name("out")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let tee = pipeline.by_name("t").unwrap();
        let tap = ThumbnailTap::new_with_tee(&pipeline, "attach_test", tee, Default::default());
        pipeline.set_state(gst::State::Playing).unwrap();
        let (res, _, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        assert!(res.is_ok());

        let flows = |passed: &AtomicU64| {
            let before = passed.load(Ordering::Relaxed);
            let deadline = Instant::now() + Duration::from_secs(2);
            while passed.load(Ordering::Relaxed) == before && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            passed.load(Ordering::Relaxed) != before
        };
        let mut stopped_at = None;
        for attempt in 0..200 {
            tap.activate_branch().unwrap();
            if !flows(&passed) {
                stopped_at = Some(attempt);
                break;
            }
            tap.deactivate_branch().unwrap();
        }
        pipeline.set_state(gst::State::Null).unwrap();

        assert_eq!(
            stopped_at, None,
            "the chain stopped after attaching the branch"
        );
    }

    /// A tee carrying DMABuf gets no branch: attaching one made a VA decoder
    /// stop its source (#1972). The buffers here are system memory under
    /// DMABuf caps, which `fakesink` takes; CI has no real DMABuf.
    #[test]
    fn test_dmabuf_is_refused_before_anything_is_attached() {
        use std::sync::atomic::{AtomicU64, Ordering};

        gst::init().unwrap();
        for format in [
            "format=DMA_DRM,drm-format=NV12:0x0100000000000009",
            "format=NV12",
        ] {
            let pipeline = gst::parse::launch(
                "appsrc name=src is-live=true format=time do-timestamp=true ! \
                 tee name=t allow-not-linked=true ! queue ! fakesink name=out sync=false",
            )
            .unwrap()
            .downcast::<gst::Pipeline>()
            .unwrap();
            let src = pipeline
                .by_name("src")
                .unwrap()
                .downcast::<gst_app::AppSrc>()
                .unwrap();
            let caps = gst::Caps::from_str(&format!(
                "video/x-raw(memory:DMABuf),{format},width=64,height=36,framerate=30/1"
            ))
            .unwrap();
            src.set_caps(Some(&caps));
            let passed = Arc::new(AtomicU64::new(0));
            let counter = passed.clone();
            pipeline
                .by_name("out")
                .unwrap()
                .static_pad("sink")
                .unwrap()
                .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    gst::PadProbeReturn::Ok
                });
            // Push one buffer and wait for it to reach the sink.
            let flows = || {
                let before = passed.load(Ordering::Relaxed);
                if src
                    .push_buffer(gst::Buffer::with_size(64 * 36 * 3 / 2).unwrap())
                    .is_err()
                {
                    return false;
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while passed.load(Ordering::Relaxed) == before && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(1));
                }
                passed.load(Ordering::Relaxed) != before
            };
            let tee = pipeline.by_name("t").unwrap();
            let tap = ThumbnailTap::new_with_tee(
                &pipeline,
                "dmabuf_test",
                tee.clone(),
                Default::default(),
            );
            pipeline.set_state(gst::State::Playing).unwrap();
            assert!(flows(), "no buffer before the request ({format})");
            let (res, _, _) = pipeline.state(gst::ClockTime::from_seconds(5));
            assert!(res.is_ok());

            let children = pipeline.children().len();
            let picture = tap.get_thumbnail();
            let children_after = pipeline.children().len();
            let tee_pad = tee.static_pad("src_999");
            let flows_after = flows();
            pipeline.set_state(gst::State::Null).unwrap();

            assert!(
                matches!(
                    &picture,
                    Err(ThumbnailError::UnsupportedFormat(reason))
                        if reason.contains("memory:DMABuf cannot be read on the CPU")
                ),
                "DMABuf ({format}) answered {:?}",
                picture.map(|jpeg| jpeg.len())
            );
            assert_eq!(children_after, children, "elements were added ({format})");
            assert!(tee_pad.is_none(), "a tee pad was requested ({format})");
            assert!(flows_after, "the tapped chain stopped ({format})");
        }
    }

    /// `max_age` never undercuts the tap's own grab interval.
    #[test]
    fn test_max_age_covers_two_grabs() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let tee = gst::ElementFactory::make("tee").build().unwrap();
        let config = ThumbnailTapConfig {
            update_interval: Duration::from_secs(5),
            ..Default::default()
        };
        let tap = ThumbnailTap::new_with_tee(&pipeline, "age_floor", tee, config);
        assert_eq!(tap.config.max_age, Duration::from_secs(10));
    }

    /// Poll `tap` until it serves a picture or `within` passes.
    fn first_picture(tap: &ThumbnailTap, within: Duration) -> Result<Vec<u8>, ThumbnailError> {
        let deadline = Instant::now() + within;
        let mut picture = tap.get_thumbnail();
        while picture.is_err() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            picture = tap.get_thumbnail();
        }
        picture
    }

    /// A tap that is attached and polled must not keep serving its last
    /// picture once the source stops sending frames: the picture would pass
    /// for a live one. A source that keeps sending stays served past
    /// `max_age`.
    #[test]
    fn test_tap_does_not_serve_a_picture_after_frames_stop() {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=320,height=180,framerate=30/1 ! \
             tee name=t allow-not-linked=true ! queue ! fakesink sync=true",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let tee = pipeline.by_name("t").unwrap();
        let config = ThumbnailTapConfig {
            update_interval: Duration::from_millis(100),
            max_age: Duration::from_millis(1000),
            ..Default::default()
        };
        let tap = ThumbnailTap::new_with_tee(&pipeline, "age_test", tee.clone(), config);
        pipeline.set_state(gst::State::Playing).unwrap();

        let picture = first_picture(&tap, Duration::from_secs(5));
        assert!(picture.is_ok(), "no picture while the chain runs");

        // Frames keep coming: served well past max_age.
        let mut gaps = 0;
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            if tap.get_thumbnail().is_err() {
                gaps += 1;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        // The source stops: no frame reaches the tee any more.
        tee.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            let _ = tap.get_thumbnail();
            std::thread::sleep(Duration::from_millis(50));
        }
        let stale = tap.get_thumbnail();
        pipeline.set_state(gst::State::Null).unwrap();

        assert_eq!(gaps, 0, "a running source went without a picture");
        assert!(
            matches!(stale, Err(ThumbnailError::Timeout)),
            "tap answered {:?} with no frame for longer than max_age",
            stale.map(|jpeg| jpeg.len())
        );
    }

    /// The thumbnail keeps the shape the source is shown in and fits the box.
    #[test]
    fn test_fit_size_keeps_the_shape() {
        const BOX: (u32, u32) = (320, 180);
        // 16:9 fills the box.
        assert_eq!(fit_size((1920, 1080), (1, 1), BOX), (320, 180));
        // Portrait 9:16: the height limits; 101.25 rounds to the even 102.
        assert_eq!(fit_size((1080, 1920), (1, 1), BOX), (102, 180));
        // 4:3 is pillarboxed by the box, not stretched into it.
        assert_eq!(fit_size((640, 480), (1, 1), BOX), (240, 180));
        // Square.
        assert_eq!(fit_size((1000, 1000), (1, 1), BOX), (180, 180));
        // Wider than 16:9: the width limits, 320 / 2.4 = 133.3 -> 134.
        assert_eq!(fit_size((2400, 1000), (1, 1), BOX), (320, 134));
        // A small source is scaled up to the box, as it always was.
        assert_eq!(fit_size((64, 36), (1, 1), BOX), (320, 180));
    }

    /// The pixel aspect ratio is part of the shape: PAL 720x576 with a 16:15
    /// pixel is shown 4:3, anamorphic 1440x1080 with a 4:3 pixel is 16:9.
    #[test]
    fn test_fit_size_uses_the_pixel_aspect_ratio() {
        const BOX: (u32, u32) = (320, 180);
        assert_eq!(fit_size((720, 576), (16, 15), BOX), (240, 180));
        assert_eq!(fit_size((1440, 1080), (4, 3), BOX), (320, 180));
        // Wide pixels on a portrait frame: 540x960 with 2:1 is 1080:960.
        assert_eq!(fit_size((540, 960), (2, 1), BOX), (202, 180));
        // Without the PAR the same frame is portrait.
        assert_eq!(fit_size((540, 960), (1, 1), BOX), (102, 180));
    }

    /// Sizes are even, inside the box and never 0, whatever the input.
    #[test]
    fn test_fit_size_is_even_bounded_and_never_zero() {
        // An extreme strip rounds up to 2, not 0 or 1.
        assert_eq!(fit_size((10_000, 1), (1, 1), (320, 180)), (320, 2));
        assert_eq!(fit_size((1, 10_000), (1, 1), (320, 180)), (2, 180));
        // An odd box: the result stays inside it.
        assert_eq!(fit_size((1920, 1080), (1, 1), (321, 181)), (320, 180));
        assert_eq!(fit_size((1000, 1000), (1, 1), (101, 101)), (100, 100));
        // A box of 1 is kept, not 0.
        assert_eq!(fit_size((1000, 1000), (1, 1), (1, 1)), (1, 1));
        // Nothing to read from: the box, as before.
        assert_eq!(fit_size((0, 1080), (1, 1), (320, 180)), (320, 180));
        assert_eq!(fit_size((1920, 1080), (0, 1), (320, 180)), (320, 180));
        assert_eq!(fit_size((1920, 1080), (1, 0), (320, 180)), (320, 180));
        // Huge values do not overflow.
        let (w, h) = fit_size((u32::MAX, u32::MAX), (u32::MAX, 1), (320, 180));
        assert!(w <= 320 && h <= 180 && w > 0 && h > 0);
    }

    /// `thumbnail_size` reads size and PAR from the tee's caps and falls back
    /// to the configured size when it cannot.
    #[test]
    fn test_thumbnail_size_from_caps() {
        gst::init().unwrap();
        let config = ThumbnailTapConfig::default();
        let caps = |s: &str| gst::Caps::from_str(s).unwrap();
        assert_eq!(
            thumbnail_size(&caps("video/x-raw,width=1080,height=1920"), &config),
            (102, 180)
        );
        assert_eq!(
            thumbnail_size(
                &caps("video/x-raw,width=720,height=576,pixel-aspect-ratio=16/15"),
                &config,
            ),
            (240, 180)
        );
        assert_eq!(thumbnail_size(&caps("video/x-raw"), &config), (320, 180));
    }

    /// The JPEG that a tap makes for a source of `caps`, decoded for its size.
    fn thumbnail_size_of(caps: &str) -> (u32, u32) {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc is-live=true ! {caps} ! \
             tee name=t allow-not-linked=true ! queue ! fakesink sync=true"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let tee = pipeline.by_name("t").unwrap();
        let config = ThumbnailTapConfig {
            update_interval: Duration::from_millis(100),
            ..Default::default()
        };
        let tap = ThumbnailTap::new_with_tee(&pipeline, "shape_test", tee, config);
        pipeline.set_state(gst::State::Playing).unwrap();
        let picture = first_picture(&tap, Duration::from_secs(10));
        pipeline.set_state(gst::State::Null).unwrap();
        let jpeg = picture.expect("no picture while the chain runs");
        let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .expect("the thumbnail is a JPEG");
        (img.width(), img.height())
    }

    /// Guard for #1160: a portrait source gave a 320x180 landscape thumbnail
    /// (squashed). Through the real tap, in system memory.
    #[test]
    fn test_portrait_source_gives_a_portrait_thumbnail() {
        let (w, h) = thumbnail_size_of("video/x-raw,width=1080,height=1920,framerate=30/1");
        assert!(h > w, "not portrait: {w}x{h}");
        assert!(h <= 180 && w <= 320, "outside the box: {w}x{h}");
        let aspect = w as f64 / h as f64;
        assert!(
            (aspect - 9.0 / 16.0).abs() < 0.02,
            "{w}x{h} is not 9:16 within rounding"
        );
    }

    /// Guard for #1160: a 4:3 source with a non-square pixel is shown 4:3.
    #[test]
    fn test_non_square_pixels_give_the_display_shape() {
        let (w, h) = thumbnail_size_of(
            "video/x-raw,width=720,height=576,framerate=25/1,pixel-aspect-ratio=16/15",
        );
        assert_eq!((w, h), (240, 180));
    }
}
