# Upstream Notes

Bugs and odd behaviour in GStreamer (and other dependencies) that we have run into while
building Strom. **This is data collection, not a to-do list.** We do not plan to fix these
upstream ourselves. They are written down as input for anyone who wants to report or fix
them upstream.

Each entry has the same fields, filled in as far as we know them:

- **Seen on:** versions (GStreamer, plugin or library) and platform.
- **Symptom:** what happens, with numbers where we measured them.
- **Repro:** the simplest way to show it, ideally one `gst-launch-1.0` line. Say if it is
  untested.
- **Hint:** our best guess at the cause, with source file or function names if we read them.
- **Tests:** the Strom test that hits it, if any.
- **Upstream:** the upstream issue or merge request, the version that fixes it, or "not
  searched" / "not reported".
- **Found in:** the Strom issue or PR.

Each entry says what is measured and what is a guess. "Not checked" and "not recorded" mean
exactly that. Strom may work around an entry; the workaround lives in the code. Code is the
source of truth — a workaround may have changed since; read the code.

When an entry is fixed upstream, keep it and fill in the version that fixes it, so the
workaround can go once we move past that version.

---

## Core

### An inactive ghost pad fails a push with `GST_FLOW_ERROR`, not flushing
- **Seen on:** Strom's Linux CI, GStreamer 1.28.2.
- **Symptom:** a source ghost pad is given a target that is already pushing, and is activated
  afterwards. A buffer that arrives in between returns `GST_FLOW_ERROR` to the source, which
  stops with `streaming stopped, reason error (-5)`. No other element posts an error.
- **Repro:** not possible with `gst-launch-1.0`; the Strom test below pushes a buffer from the
  target's `linked` signal.
- **Hint:** read in `gstghostpad.c` and `gstpad.c` at 1.28.0, not traced: the ghost pad's
  internal pad is not flushing from construction, so it accepts the sticky events before it
  is activated, and passes them to the ghost pad, whose `gst_pad_push_event` returns FALSE
  while it is inactive. `gst_pad_send_event_unchecked` turns that into `GST_FLOW_ERROR` for
  any sticky event but caps. Activating the ghost pad before setting its target avoids it.
- **Tests:** `a_buffer_that_arrives_while_a_pad_is_exposed_does_not_stop_the_source` in
  `whep/input/stream.rs`.
- **Upstream:** not searched, not reported.
- **Found in:** [#1587](https://github.com/Eyevinn/strom/issues/1587).

### A pause sent to a changing pipeline does not reach its elements
- **Seen on:** GStreamer 1.28.8 (Homebrew, macOS).
- **Symptom:** `set_state(Paused)` on a pipeline that is on its way to PLAYING, or that lost
  its state because a sink was added while it played, returns without error and leaves sinks
  PLAYING: data keeps flowing with the pipeline reporting its target as PAUSED. The player
  pauses its appsinks itself.
- **Also seen:** GStreamer 1.28.2 (Linux, CI), audio starting 1 s after video, player paused
  within 10 ms of a load: with the player pausing its appsinks too, audio buffers (1, 29 or 70
  per run) still reached the output, in 77 of 100 runs, and no appsink reported PLAYING as its
  current or pending state 2 s later. The cause inside GStreamer is not identified. The bridge drops
  samples while the player is paused (#1469); test
  `media_player_pause_late_audio_test::pause_right_after_a_load_keeps_late_audio_silent`.
- **Also:** an `async=true` sink going from PLAYING to PAUSED is not PAUSED until another buffer
  reaches it, and a paused `clocksync` in front of it lets none through, so it stays PLAYING,
  pending PAUSED (`gstbasesink.c` and `gstclocksync.c` at 1.28.2, read, not traced). Expected
  GStreamer behaviour, not a bug. The player turns `async` off on its appsinks for the pause;
  test `bridge::tests::a_pause_completes_when_no_further_buffer_arrives`.
- **Repro:** not possible with `gst-launch-1.0`; the two tests below.
- **Hint:** read in `gstelement.c` at 1.28.8, not traced: while a change is under way,
  `gst_element_set_state_func` returns after updating the target and pending state (`was_busy`)
  if the pending state is at or below the requested one, or the next state is already the
  requested one. A pause after a sink was added while playing is the first case.
- **Tests:** `media_player_stop_test::stop_right_after_a_load_stops_both_streams` and
  `bridge::tests::a_pause_after_a_late_link_reaches_every_appsink`.
- **Upstream:** not searched.
- **Found in:** #1341.

### A relink from an IDLE probe can lose the sticky event that was being pushed
- **Seen on:** Strom's Linux CI (GStreamer 1.28.2). Not reproduced on 1.28.10 (Homebrew,
  macOS CI), where the new peer gets the caps event
  ([#1962](https://github.com/Eyevinn/strom/issues/1962)). Read in the 1.22.0 and 1.28.0
  source; not measured on 1.22.
- **Symptom:** a source pad is moved to a new peer from an `IDLE` probe while it pushes a
  sticky event. The new peer never gets that event, though the source pad still holds it. In
  WHEP Input the event was caps: the new `decodebin` got stream-start and 136 buffers but no
  caps, typefind failed on the raw RTP with "Could not determine type of stream", and the
  error ended the WHEP session.
- **Repro:** not possible with `gst-launch-1.0`. The Strom test below adds the `IDLE` probe
  from the old peer's caps event.
- **Hint:** read in `gstpad.c`, the mechanism not traced in a debug log. When the pad is in
  use, `gst_pad_add_probe` defers the `IDLE` callback to the thread that ends the push, and
  `gst_pad_push_event_unchecked` calls it before it returns to `push_sticky`. The callback's
  `gst_pad_link` marks every sticky event not received (`schedule_events`), then
  `push_sticky` and `events_foreach` store `received = TRUE` for the push to the old peer.
  `schedule_events` does not change `events_cookie`, so nothing notices.
- **Tests:** `a_decoder_linked_during_the_caps_push_still_decodes` in
  `whep/input/stream.rs`.
- **Upstream:** fixed in 1.28.5 by commit `f5fd830c`, "pad: Implement sticky event resending
  on linking" ([MR 11948](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/merge_requests/11948)):
  a relink during the push makes the pad send its sticky events again to the new peer. Not on
  the 1.26 branch. From reading the upstream commit, tags and branches, not measured; the
  1.28.10 result above agrees with it.
- **Found in:** [#1338](https://github.com/Eyevinn/strom/issues/1338).

### An IDLE pad probe's callback can run twice at once
- **Seen on:** Strom's Linux and macOS CI (1.28.x).
- **Symptom:** a probe that unlinks and relinks its pad and returns `Remove` logs `WasLinked`
  from its own link, with the two pads already linked to each other.
- **Repro:** none; it is a race.
- **Hint:** guess, `gstpad.c` not traced: `gst_pad_add_probe` calls the callback on the calling
  thread when the pad is idle, and the streaming thread calls it too as a push ends, before
  either call has returned `Remove`.
- **Tests:** `a_second_run_of_the_relink_probe_does_nothing` runs the body twice in turn; it
  does not reproduce the race.
- **Upstream:** not searched.
- **Found in:** #1990.

### `volume`: a newly attached control binding can step or leave volumes unwritten
- **Seen on:** read in the GStreamer 1.28.0 sources. Strom saw the step on a beta build
  (#1993); its GStreamer version was not recorded here.
- **Symptom:** a step in the sound at the first ramp on a `volume` element. Later ramps make
  none.
- **Repro:** untested as `gst-launch`.
- **Hint:** two things, both from reading. `volume_update_volume` (`gstvolume.c`) rules out
  passthrough when a binding is attached, but only runs when volume or mute changes, so an
  element at 1.0 stays in passthrough until a buffer syncs a different value.
  `gst_direct_control_binding_get_value_array` returns TRUE and leaves entries unwritten for
  samples before the first control point, and `volume_transform_ip` then uses what is in
  `self->volumes`.
- **Tests:** `the_first_change_after_a_start_makes_no_step` in `audio_mixer_returns_test`.
- **Upstream:** not searched.
- **Found in:** #1993. Worked around in `gst/volume_ramp.rs`.

### An inactive `GstBufferPool` frees nothing while one of its buffers is out
- **Seen on:** read in the `gstbufferpool.c` source of GStreamer 1.22.0 and 1.28.0. Not
  measured on `nvh264dec`'s CUDA pool.
- **Symptom:** `gst_buffer_pool_set_active(pool, FALSE)` with buffers still out returns TRUE
  and frees none of those already back in the pool. They are freed when the last outstanding
  buffer returns. A replay player that closes an idle decoder while it stores pictures from
  that decoder's pool would keep the pool's spare buffers (a guess, not measured).
- **Repro:** not possible with `gst-launch-1.0`; the Strom test below.
- **Hint:** `gst_buffer_pool_set_active` calls `do_stop` only when `outstanding` is 0;
  otherwise `dec_outstanding` does it for the last buffer.
- **Tests:** `a_freed_pool_buffer_leaves_the_count` and
  `a_closed_pools_buffers_are_counted_until_freed` in `mediaplayer/replay/decode.rs`.
- **Upstream:** not searched, not reported. May well be intended.
- **Found in:** [#2117](https://github.com/Eyevinn/strom/issues/2117).

## Clocks

### `GstSystemClock` with `clock-type=tai` reads monotonic time on macOS
- **Seen on:** GStreamer 1.28.6 (Homebrew, macOS). Linux not affected (it has CLOCK_TAI).
- **Symptom:** a `GstSystemClock` set to `GST_CLOCK_TYPE_TAI` returns the same value as the
  monotonic clock (seconds since boot, e.g. 393075 s), not TAI and not UTC. Measured in a unit
  test: TAI clock 393075748386958 ns, monotonic 393075748392041 ns, realtime
  1795522589320130000 ns. Nothing warns. Code that treats the reading as TAI writes timestamps
  near 1970.
- **Repro:** untested as `gst-launch`; in Rust, build a `gst::SystemClock` with
  `.property("clock-type", gst::ClockType::Tai)` and compare `time()` with a `Realtime` one.
- **Hint:** macOS has no `CLOCK_TAI`; `gstsystemclock.c` seems to fall back to the monotonic
  clock id for unknown clock types instead of the realtime one. Not read in detail.
- **Tests:** `tams::tai_mapping::tests::clock_domains` and
  `host_clocks_without_tai_offset_fall_back_to_37s` cover Strom's check for it.
- **Upstream:** not searched.
- **Found in:** TAMS Output shared timeline work (#966). Strom treats a TAI reading that is not
  1-100 s ahead of UTC as "no TAI" and uses UTC + 37 s.

## Video

### `h264parse` states field coding as `coded-picture-structure`, never as `interlace-mode`
- **Seen on:** GStreamer 1.28 (source read); 1.28.2 on Linux with Intel VA-API (reporter's measurement, not repeated by us).
- **Symptom:** `h264parse` writes `coded-picture-structure=frame` or `field` and adds no `interlace-mode`. From `tsdemux`, an interlaced stream's caps therefore have no `interlace-mode`, and code that reads a missing field as progressive (the rule for raw caps) takes it for progressive. Linked directly to `x264enc`, the encoder's `interlace-mode` passes through, which hides this. `field` follows `frame_mbs_only_flag=0`, so progressive pictures in MBAFF or PAFF coding are marked `field` too (read from source). `h265parse` writes neither field, so HEVC caps cannot say whether the stream is progressive. A test pins this for progressive input from `x265enc` through MPEG-TS.
- **Repro:** `gst-launch-1.0 -v videotestsrc num-buffers=30 ! video/x-raw,format=I420 ! interlace field-pattern=2:2 ! x264enc interlaced=true ! video/x-h264,stream-format=byte-stream ! mpegtsmux ! tsdemux ! h264parse ! fakesink`, then read the `h264parse` source caps. Untested as a command line.
- **Hint:** `gst_h264_parse_update_src_caps` in `gsth264parse.c`.
- **Tests:** `an_interlaced_stream_from_h264parse_is_not_forwarded`, `a_progressive_stream_from_h264parse_is_forwarded` and `a_progressive_stream_from_h265parse_is_not_forwarded` in `decode_chain.rs`.
- **Upstream:** not searched, not reported.
- **Found in:** [#1971](https://github.com/Eyevinn/strom/issues/1971).

### `vah264dec` keeps system memory when `decodebin` links it downstream after its first negotiation
- **Seen on:** GStreamer 1.28.2, iHD 26.4.4, Intel Arc Pro B60, Linux (reporter's measurement, not repeated by us).
- **Symptom:** inside `decodebin` with nothing answering `autoplug-query`, `vah264dec` sees ANY downstream caps and outputs system-memory NV12. After the pad is linked to `glupload`, the RECONFIGURE does not move it to `memory:DMABuf`; the log says "Input state hasn't changed, no need to (re-)open the decoder".
- **Repro:** `videotestsrc num-buffers=10 ! video/x-raw,format=NV12,width=1280,height=720 ! x264enc ! h264parse ! mpegtsmux ! decodebin ! identity ! queue ! glupload ! fakesink`, then read the `vah264dec` source caps (from the report).
- **Hint:** `gst_va_base_dec_negotiate` in `gstvabasedec.c`.
- **Tests:** none runs VA-API. `mpegtssrt_decoder_caps_test` checks, with a stand-in decoder, that Strom forwards the query.
- **Upstream:** not searched.
- **Found in:** #1888.

### `vah264dec` stops its source when a `glupload` branch is attached to a `tee` carrying its DMABuf
- **Seen on:** GStreamer 1.28.2, iHD 1.24.0, Mesa 26.2.4, Intel Arc Pro B60 VF, Linux (reporter's measurement, not repeated by us).
- **Symptom:** a branch with `glupload` is linked to a running `tee` that carries `memory:DMABuf` from `vah264dec`. The decoder logs "DMABuf caps negotiated without the mandatory support of VideoMeta", and the source stops with `not-negotiated`. The same chain built before the start runs (reporter's `gst-launch-1.0` control).
- **Repro:** none without attaching at run time. In Strom before the fix: MPEG-TS/SRT Input (`decode=true`) → Video Thumbnail → GPU Vision Mixer, then request the thumbnail.
- **Hint:** a guess, not traced: the new allocation query through the `tee` is answered without `GstVideoMeta` while the attached branch has not negotiated yet. It may be how Strom attaches rather than an upstream bug.
- **Tests:** `test_dmabuf_is_refused_before_anything_is_attached` in `thumbnail_tap.rs` checks the refusal, not the decoder.
- **Upstream:** not searched, not reported.
- **Found in:** [#1972](https://github.com/Eyevinn/strom/issues/1972); a way to take DMABuf is [#2036](https://github.com/Eyevinn/strom/issues/2036).

### Replay transitions on CUDA frames fail with "Failed to convert video buffer" (NVIDIA L4)
- **Seen on:** GStreamer 1.28.2, Linux, NVIDIA L4.
- **Symptom:** replay transitions on CUDA frames (`cudadownload !
  video/x-raw(memory:GLMemory) ! glcolorconvert ! ... ! cudaupload`) fail in playback and export
  with "Failed to convert video buffer". Measured with frames from `nvh264dec`: the element is the
  `glcolorconvert` behind `cudadownload` (`convert_a` or `convert_b`), and with
  `GST_DEBUG=glconvert:2` it logs `gstglcolorconvert.c:3708:_do_convert: input must be
  GstGLMemory`.
- **Repro:** not reduced. A transition in a replay playlist or export with CUDA frames.
- **Hint:** `cudadownload` handed on a buffer under `memory:GLMemory` caps that was not GL memory
  (read from the error). Why is not known; guess: CUDA-GL interop or the GL context. From reading
  the 1.28.2 source, not run: `video/x-raw` system caps do not force system memory between
  `gldownload` or `glupload` and the CUDA elements. `gldownload` passes GL memory through and
  `glupload` proposes a GL pool, so a route that only changes the caps would likely still use
  interop.
- **Tests:** `replay::video_gl::tests::cuda_frames_enter_gl_through_glupload` checks the route's
  description only; nothing runs it (needs an NVIDIA GPU).
- **Upstream:** not searched.
- **Found in:** #1846. Strom puts `glupload` between `cudadownload` and `glcolorconvert`, as on a
  flow's GL inputs; not yet confirmed on the L4. The way out (`glcolorconvert ! cudaupload`) is
  unchanged: the failing runs did not get that far.

### `glupload` hands out external-oes textures for tiled DMABuf, which `gldownload` cannot map
- **Seen on:** GStreamer 1.28.2, Intel VA (Arc Pro B60, iHD 1.24.0, Mesa 26.2.4), Linux `xe`.
- **Symptom:** measured on hardware: `vah264dec ! video/x-raw(memory:DMABuf),format=DMA_DRM`
  (`drm-format=NV12:0x0100000000000009`) into `glupload ! gldownload` gives
  `format=RGBA, texture-target=external-oes`, and every frame fails with "Cannot map External OES
  textures"; a `videoconvert` behind it warns "invalid video buffer received" and the picture is
  solid green. Chains with `glcolorconvert` after `glupload` showed
  the source picture on the same host.
- **Repro:** `gst-launch-1.0 filesrc location=in.h264 ! h264parse ! vah264dec ! 'video/x-raw(memory:DMABuf),format=DMA_DRM' ! glupload ! gldownload ! videoconvert ! fakesink`.
  Untested as written; measured inside a Strom flow.
- **Hint:** a guess: `glupload` imports this modifier only as an external-only EGLImage, and
  `gldownload` passes the texture on without a conversion, so nothing can read it back.
- **Tests:** `dmabuf_is_converted_to_2d_before_its_download` (the chain only; CI has no real
  DMABuf).
- **Upstream:** not searched, not reported.
- **Found in:** [#2036](https://github.com/Eyevinn/strom/issues/2036),
  [#2095](https://github.com/Eyevinn/strom/pull/2095).

### `gldownload` of RGBA is slow on Mesa's Intel driver
- **Seen on:** GStreamer 1.28.2, Mesa 26.2.4, Intel Arc Pro B60 (Battlemage) SR-IOV virtual
  function, `xe` kernel driver, Ubuntu 26.04. Measured by the reporter of #1718; other GPUs not
  checked.
- **Symptom:** downloading one 1280x720 RGBA frame takes 13.5 ms (29.9 ms at 1920x1080).
  Converted to NV12 with `glcolorconvert` first, conversion and download take 1.8 ms (3.4 ms).
  The CPU stays mostly idle and nothing warns.
- **Repro:** not run by us. Compare the running time of
  `gst-launch-1.0 gltestsrc num-buffers=600 ! 'video/x-raw(memory:GLMemory),format=RGBA,width=1280,height=720' ! gldownload ! video/x-raw ! fakesink sync=false`
  with and without `glcolorconvert ! 'video/x-raw(memory:GLMemory),format=NV12' !` in front of
  `gldownload`.
- **Hint:** a guess: RGBA textures are read back through a slower path than the one- and
  two-channel textures of NV12.
- **Tests:** none for the speed. `videoenc_gl_nv12_test` checks that the Video Encoder converts
  first.
- **Upstream:** not searched, not reported.
- **Found in:** #1718.

### Two `gldownload` exporting DMABuf behind one `tee` segfault
- **Seen on:** GStreamer 1.28.2, Mesa 26.2.4, iHD 26.4.4, Intel Arc Pro B60 (Battlemage)
  SR-IOV virtual function, `xe` kernel driver. Measured by the reporter of #1889; other GPUs
  and drivers not checked.
- **Symptom:** `SIGSEGV` (exit 139) on a `queueN:src` thread. With `glshader` in front of each
  `gldownload`, 600 of 600 frames passed (also the reporter's measurement).
- **Repro:** not run by us. From #1889:
  `gst-launch-1.0 -f gltestsrc num-buffers=60 ! 'video/x-raw(memory:GLMemory),format=RGBA,width=1280,height=720,framerate=60/1,texture-target=2D' ! tee name=t t. ! queue ! gldownload ! 'video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=AB24:0x0100000000000009' ! vapostproc ! 'video/x-raw(memory:VAMemory)' ! fakesink t. ! queue ! gldownload ! 'video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=AB24:0x0100000000000009' ! vapostproc ! 'video/x-raw(memory:VAMemory)' ! fakesink`
- **Hint:** a guess from the reporter's `GST_DEBUG=gldownloadelement:7` log: each `gldownload`
  proposes its own DMABuf-backed GL pool upstream (`gstgldownloadelement.c`), and behind a
  `tee` the upstream element allocates from one branch's pool and hands those buffers to both
  `gldownload` threads.
- **Also reported:** unconstrained `gldownload ! vapostproc` picks 10-bit `AR30` for 8-bit
  RGBA input, which was slower, less accurate in colour and crashed behind `glvideomixer`.
- **Tests:** none; CI has no VA device. Strom puts a `glshader` in front of each `gldownload`
  (`STROM_GL_TO_VA`), and asks for `AB24` first.
- **Upstream:** not searched, not reported.
- **Found in:** #1889.

### `glcolorconvert` before 1.24 converts RGB to YUV with BT.601 whatever the output says
- **Seen on:** read in the sources of 1.22.0 and 1.24.0 (`gstglcolorconvert.c`); not run.
- **Symptom:** expected: RGB to NV12 in HD gives BT.601 values under caps that read as BT.709,
  so colours shift.
- **Repro:** untested. On 1.22, convert HD colour bars with `glcolorconvert` to NV12 and compare
  with `videoconvert`.
- **Hint:** 1.22 picks the RGB to YUV matrix from the *input* colorimetry, which for RGB is
  never BT.709. 1.24 picks it from the output colorimetry.
- **Tests:** `videoenc_gl_nv12_test` compares the colours; Strom does not convert RGB to NV12
  in GL below 1.24.
- **Upstream:** fixed in 1.24.
- **Found in:** #1718.

### iHD `vah264enc` on Battlemage: wrong colours when the height is not a multiple of 32
- **Seen on:** GStreamer 1.28.2, iHD 26.4.4, kernel 7.3.10 (`xe`), Ubuntu 26.04 container, on
  Arc Pro B60 and B50 SR-IOV virtual functions. Other Battlemage cards, a whole GPU, other
  Intel GPUs, H.265 and AV1 not checked.
- **Symptom:** at 1280x720 the chroma sits 32 lines too high, with a green band at the bottom.
  Mean error per chroma byte against the source (colour bars, decoded in software): 11.72,
  against 0.01 for `x264enc` and `qsvh264enc`. 1920x1080 is correct. Nothing is logged.
- **Repro:** `gst-launch-1.0 videotestsrc num-buffers=60 ! video/x-raw,format=NV12,width=1280,height=720 ! vah264enc ! h264parse ! avdec_h264 ! videoconvert ! pngenc snapshot=true ! filesink location=out.png`
- **Hint:** a guess: it matches intel/media-driver#2120, a wrong chroma offset in the iHD
  driver where the height aligned to 16 and to 32 differ.
- **Tests:** none runs the driver; CI has no Intel GPU.
  `videoenc::tests::battlemage_on_linux_selects_qsv_over_va_for_h264` covers the workaround's
  choice (`backend/src/gst/intel_qsv_battlemage.rs`; remove it, or gate it on the driver
  version, once fixed).
- **Upstream:** [intel/media-driver#2120](https://github.com/intel/media-driver/issues/2120).
  No fixed release known.
- **Found in:** [#1719](https://github.com/Eyevinn/strom/issues/1719)

### `videoscale`: borders are pink in YUV formats deeper than 8 bits
- **Seen on:** GStreamer 1.28.8 (Windows MSI). Not seen on 1.26.10, but the trigger path
  was different there. 1.22 not checked.
- **Symptom:** with `add-borders=true` (the default), the borders `videoscale` adds when it
  letterboxes or pillarboxes are RGB (255, 125, 255) instead of black in every YUV format
  deeper than 8 bits we tried: `P010_10LE`, `v210`, `I420_10LE`, `A444_16LE`. 8-bit YUV and
  RGB get black borders.
- **Repro:** a 4:3 source in a >8-bit YUV format scaled to 16:9. Untested sketch of a
  `gst-launch` line:
  `videotestsrc ! video/x-raw,format=A444_16LE,width=320,height=240 ! videoscale ! video/x-raw,width=1280,height=720 ! videoconvert ! autovideosink`.
- **Hint:** probably the border fill colour for high-bit-depth YUV (black computed for 8 bits
  and not scaled to the format's depth, or chroma left at 0 instead of mid-scale), not the
  scaler itself.
- **Upstream:** a quick search found no report. Not reported.
- **Found in:** [#1156](https://github.com/Eyevinn/strom/issues/1156)

### GL elements pick a pixel aspect ratio of 1/2147483647 for caps that state none
- **Seen on:** GStreamer 1.28.2 (Ubuntu 26.04, Mesa software GL, CI). Other versions not
  checked.
- **Symptom:** raw caps without `pixel-aspect-ratio` (which means 1/1) go through
  `glupload ! glcolorconvert` to a downstream that offers a range of ratios, and the output
  gets the lowest one. `glvideomixerelement` with `sizing-policy=keep-aspect-ratio` then
  computes a tile of no width and logs `gst_video_meta_transform_matrix_init: assertion
  'out_rectangle->w > 0' failed` for every frame.
- **Cause (from reading the 1.28.2 source, not traced in a debugger):**
  `gst_gl_color_convert_fixate_caps` intersects the offered caps with the input caps, which
  are empty when the formats differ, and fixates what was offered; fixating a fraction range
  takes its low end.
- **Workaround:** the Strip Switcher adds `pixel-aspect-ratio=1/1` to caps that state none, at
  the sink pad of each input's `glupload`
  (`backend/src/blocks/builtin/strip_switcher/gl_bus.rs`).
- **Upstream:** not searched.
- **Found in:** [#1625](https://github.com/Eyevinn/strom/issues/1625)

### `autovideoconvert` behind `gldownload` crashes or hangs
- **Seen on:** GStreamer 1.24.2 (Ubuntu 24.04, surfaceless EGL). Later versions not checked.
- **Symptom:** 9 of 20 runs crashed or hung with
  `gst_pad_set_chain_function_full: assertion 'GST_IS_PAD (pad)' failed`. The same pipeline
  with `videoconvert` passed 20 of 20.
- **Hint:** the assertion suggests `autovideoconvert` sets up pad functions on a child that is
  already gone or not yet created, i.e. a race in how it (re)builds its internal chain.
- **Upstream:** not searched.
- **Found in:** the memory-format work behind `gst::video_adapt::decide()`
  ([#682](https://github.com/Eyevinn/strom/issues/682)).

### `autovideoconvert` cannot cover every memory transition
- **Seen on:** GStreamer 1.24–1.26 (Ubuntu, the Strom container image, the Windows MSI).
- **Symptom:** odd behaviour rather than a bug. Selection is by fixed rank with no
  passthrough, so it inserts work when nothing needs converting, and CUDA → CUDA fails.
  `cudaconvert`/`cudascale` exist only in builds with NVIDIA Performance Primitives, and
  were missing on every NVIDIA host we measured; a template whose elements are missing is
  dropped silently. D3D11 → system memory has no path. CUDA is routed through GL, so it
  needs an EGL display.
- **Upstream:** not reported.
- **Found in:** [#682](https://github.com/Eyevinn/strom/issues/682)

### `whepserversink` (webrtcsink) accepts GL memory it cannot encode
- **Seen on:** gst-plugins-rs, versions not recorded. Seen on Linux and macOS.
- **Symptom:** the video request pads advertise `video/x-raw(memory:GLMemory)`, so GL frames
  negotiate all the way to the sink. Encoder discovery then finds no encoder that takes them,
  and video goes missing while audio keeps working. On macOS this is the normal case, since
  `vtdec_hw` outputs GL memory. D3D11 memory is also accepted, but the sink picks the
  highest-ranked encoder for the codec, which on an NVIDIA host does not take D3D11 memory.
- **Hint:** the sink's pad template should only advertise memory features that at least one
  available encoder chain can consume, or discovery should insert a download.
- **Upstream:** not searched.
- **Found in:** the WHEP Output input bridge (`gst::video_input_bridge`).

### `GstVideoEncoder`: `min-force-key-unit-interval` also delays scheduled keyframe requests
- **Seen on:** GStreamer 1.28.6 (Homebrew, macOS), `x264enc`. Linux not checked.
- **Symptom:** the base-class property is meant to keep a burst of requests (WebRTC PLIs) from
  forcing back-to-back keyframes, but it holds back every upstream force-key-unit request that
  comes within the interval of the last forced keyframe, also one that asks for a keyframe at a
  given running time. Such a request is not dropped: it is honoured on the first frame after the
  interval has run out. A recorder that asks for a keyframe on each point of a 1 s grid, behind
  an encoder with the interval at 1 s, had segment boundaries 84–215 ms past the grid, with
  nothing in the log at the default level.
- **Repro:** untested as `gst-launch`. `x264enc min-force-key-unit-interval=1000000000` in front
  of `splitmuxsink` with `split-at-running-time` every second, or any element that sends
  `GstForceKeyUnit` with a running time once a second; compare keyframe times with the grid.
- **Hint:** read in `gst_video_encoder_chain` (`gst-libs/gst/video/gstvideoencoder.c`, 1.28.6).
  `throttled` is true while `last_force_key_unit_request` or `last_key_unit` plus the interval
  is past the frame's running time, whether the queued request has a running time or not. A
  throttled request stays in `priv->force_key_unit` and is matched on a later frame; the
  "Not requesting a new key unit yet due to throttling" line is at DEBUG.
- **Tests:** `videoenc::tests::block_holds_back_early_keyframe_requests` (the Strom floor that
  replaces the property). The grid test lives with TAMS Output, which is not on main yet.
- **Upstream:** not searched.
- **Found in:** [#1284](https://github.com/Eyevinn/strom/pull/1284). The Video Encoder block
  now sets the property to 0 and limits only requests without a running time, in an upstream
  event probe (`backend/src/blocks/builtin/videoenc/keyframe_requests.rs`).

### `gst_pad_set_offset` re-sends stream-start, and `GstVideoDecoder` drains on it
- **Seen on:** GStreamer 1.28.8 (macOS, Homebrew) and the Ubuntu 26.04 GStreamer in Strom's
  Docker image (Linux arm64). Read in the 1.22.0, 1.24.2 and 1.28.0 source.
- **Symptom:** changing a pad's offset while data flows makes the pad push every sticky event
  again: stream-start, caps, segment and tags, with their old sequence numbers. A
  `GstVideoDecoder` downstream drains on each stream-start. `avdec_h264` and `avdec_h265`
  then decode the frames up to the next keyframe without their references, flagged
  `CORRUPTED`, and they show gray. Measured in Strom's SRT input, which moves the offset
  every few seconds: 3 to 30% of program frames gray over 120 s runs (Linux, H.264 and
  HEVC). Only the segment carries anything new.
- **Repro:** untested as one line. A pad probe on `tsdemux`'s video pad that calls
  `set_offset` with a new value every second, in front of `h264parse ! avdec_h264`, fed an
  H.264 stream with long GOPs; count buffers flagged `CORRUPTED` after the decoder.
- **Hint:** `gst_pad_set_offset` (`gstpad.c`) marks every sticky event not received and sets
  `GST_PAD_FLAG_PENDING_EVENTS`. The stream-start case in
  `gst_video_decoder_sink_event_default` (`gstvideodecoder.c`) calls
  `gst_video_decoder_drain_out`, and gst-libav's drain flushes the codec. Re-sending is
  documented ("resend all sticky events with updated offset"), so the cost is the decoder
  treating an identical stream-start as a new stream. A probe that drops the repeat must
  return `HANDLED`: on `DROP`, `push_sticky` leaves the event pending and re-sends it before
  every buffer.
- **Tests:** `mpegtssrt_arrival_retiming_test::offset_changes_do_not_restart_the_decoder`
  and its B-frame and passthrough variants.
- **Upstream:** not searched.
- **Found in:** [#1325](https://github.com/Eyevinn/strom/issues/1325)

### `nvcodec` has no NVDEC 4:2:2 decode
- **Seen on:** GStreamer 1.24, 1.26, 1.28 and main (sources read).
- **Symptom:** H.264 4:2:2 10-bit falls back to CPU decode, even on Blackwell GPUs whose NVDEC
  supports it (Video Codec SDK 13.0).
- **Hint:** `gstnvdecoder.cpp` keeps `cudaVideoChromaFormat_422` inside `#if 0`; the chroma
  and surface format mappers have no 4:2:2 branch; the vendored `cuviddec.h` predates SDK 13;
  `nvh264dec`'s sink caps list no `high-4:2:2` or `high-10` profile, so decodebin skips it.
  10-bit 4:2:2 also needs a raw format gst-plugins-base does not have (P210/P216). 8-bit
  4:2:2 could map to the existing NV16.
- **Upstream:** [gstreamer#4940](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/issues/4940)
  (open, framed around the encoder).
- **Found in:** [#711](https://github.com/Eyevinn/strom/issues/711)

### `decodebin3` picks `vtdec_hw` for ProRes where VideoToolbox has no ProRes decoder
- **Seen on:** Homebrew GStreamer 1.28.6 on the GitHub macOS runner (virtual Apple M1).
  A real Mac decodes ProRes fine.
- **Symptom:** `vtdec_hw` (rank primary+1) is picked, `VTDecompressionSessionCreate` returns
  -12906, then every frame fails with -12902. There is no fallback to `avdec_prores`.
- **Hint:** `vtdec_hw` could probe whether a session can be created for the codec before
  accepting caps, so autoplugging moves on to the next decoder.
- **Upstream:** not searched.

### `vtdec_hw`: sometimes drops the last frame of a short stream at EOS
- **Seen on:** GStreamer 1.28.6, macOS 27.2 (Apple silicon). Other versions not checked.
- **Symptom:** the replay mode of the media player decodes 1 s MPEG-TS segments (50 frames,
  1080p50 H.264, closed GOP, no B-frames) in one short pipeline each, up to 8 at a time in
  one process. About 2 % of segment decodes with `vtdec_hw` gave 49 frames; the missing
  frame was always the last one (15 of 15 logged cases). The same segment decodes to 50
  frames on other runs. With `avdec_h264` in the same setup: 0 of about 740 decodes short.
- **Repro:** not reproduced outside Strom: `filesrc ! tsdemux ! h264parse ! vtdec_hw !
  videoconvert ! fakesink` gave 50 frames in 16 of 16 runs, and in 32 of 32 with 8
  `gst-launch-1.0` processes in parallel. So it may need several VideoToolbox sessions in
  one process.
- **Hint:** a guess: the frame still in flight in VideoToolbox when EOS arrives is not
  always output by the drain in `finish`/`drain` (`gst_vtdec_drain` /
  `VTDecompressionSessionWaitForAsynchronousFrames`).
- **Tests:** none; seen in the replay engine's warning "segment ... gave 49 frames".
- **Upstream:** not searched.
- **Found in:** [#1292](https://github.com/Eyevinn/strom/pull/1292), the replay engine (media
  player timeline mode).

### `vtenc_h264`: fails at random on 16-bit input (-12905)
- **Seen on:** Homebrew GStreamer 1.28.8, macOS 27.2.1, M4 Max. Other versions not checked.
- **Symptom:** `Failed to encode frame N: -12905` (`kVTPixelTransferNotSupportedErr`) from
  `gst_vtenc_session_output_callback`, and the encoder stops for good. Mostly in the first
  second or just after the picture changes. In flows with a GPU vision mixer, three encoders,
  WHEP and SRT outputs and an HTML graphic, 18 of 29 short runs lost an encoder with
  `ARGB64_BE` input and 0 of 29 with NV12, run side by side (720p30 and 1080p30).
- **Repro:** not reproduced outside Strom. Three encoders fed `ARGB64_BE` by `videotestsrc` in
  one `gst-launch-1.0` did not fail, and neither did a Strom flow with only the mixer and the
  encoders.
- **Hint:** `vtenc` lists no 8-bit RGB, so `videoconvert` picks a 16-bit format for RGBA:
  `ARGB64_BE` in the failing flows, `AYUV64` from a plain RGBA source. The macOS
  log has `signalled err=-12902` in the Strom process 3 to 11 ms before each failure checked,
  which points at VideoToolbox's own conversion to 4:2:0, before the encoder. Why it fails is
  not known. `vtenc` restarts its session on -12912 and -12915 only.
- **Tests:** `vtenc_h264_encodes_from_nv12` checks that the Video Encoder block gives NV12. No
  test shows the failure itself.
- **Upstream:** not searched.

### `vtenc` before 1.28.10: no NV12 on macOS 27.3
- **Seen on:** Homebrew GStreamer 1.28.9, macOS 27.3, M5 Max. Not on 1.28.8 with macOS 27.2.1.
- **Symptom:** `CVPixelBufferCreateWithPlanarBytes failed: -6661` on the first frame of every
  encoder, with NV12 or P010 input. Formats with one plane (UYVY, AYUV64, ARGB64_BE) work.
- **Repro:** `gst-launch-1.0 videotestsrc num-buffers=60 ! video/x-raw,format=NV12 !
  vtenc_h264_hw ! fakesink`
- **Hint:** `vtenc` passes an unrelated pointer with the frame's size, and macOS 27.3 checks them.
- **Workaround:** `vtenc_h264_input_caps` leaves the 16-bit input there and logs a warning.
- **Tests:** `nv12_is_refused_only_by_old_vtenc_on_new_macos`.
- **Upstream:** fixed in 1.28.10, which passes size 0. Remove the check when that is the minimum.

### `vtenc`: ABR rate control ignores the bitrate target
- **Seen on:** GStreamer 1.28 on Apple Silicon (720p30, 5 Mbit/s target).
- **Symptom:** in ABR mode the encoder ran at about 95 Mbit/s against a 5 Mbit/s target.
- **Hint:** `vtenc` always sets `kVTCompressionPropertyKey_Quality` (property default 0.5)
  after `AverageBitRate`, and VideoToolbox then encodes at constant quality. A
  `VTCompressionSession` with the same settings minus `Quality` follows the target. CBR uses
  `ConstantBitRate` and is honoured.
- **Upstream:** not searched.

### `avfvideosrc`: reports one frame of latency, frames arrive 37–114 ms after capture
- **Seen on:** Homebrew GStreamer 1.28.6, MacBook Pro (Apple Silicon) built-in camera,
  1280x720 at 30 fps.
- **Symptom:** the source answers the latency query with one frame (33.3 ms) as both minimum
  and maximum. Its own `AVF clock diff` debug line (capture timestamp to delegate callback)
  measured 37–53 ms at best and up to 114 ms, the same in milliseconds from 15 to 30 fps. The
  capture timestamps were evenly spaced (one frame duration);
  the delivery to the callback jittered (21–45 ms between callbacks). A syncing sink downstream
  saw the frames late and QoS dropped up to ~5 frames a second upstream. How large the delay
  was changed from run to run and minute to minute.
- **Repro:** `GST_DEBUG=avfvideosrc:5 gst-launch-1.0 avfvideosrc ! video/x-raw,width=1280,height=720,framerate=30/1 ! queue ! videoconvert ! x264enc tune=zerolatency speed-preset=ultrafast ! mpegtsmux ! srtsink uri=srt://127.0.0.1:5099 sync=true qos=true`
  with an SRT listener on port 5099; count `qos` bus messages from `videoconvert` (`-m`).
  The drops come and go with the camera's delivery delay.
- **Hint:** `avfvideosrc.m` sets `latency` to one frame duration in `setCaps` and reports it
  as min and max. `getSampleBuffer` already computes the delivery delay per frame
  (`input_clock_diff`), so it could report that instead, or post a latency message when it
  grows.
- **Tests:** `avf_capture_latency_raises_live_minimum` (the Strom workaround, not the
  upstream element).
- **Upstream:** not reported. Searched 2026-11-10: no issue or MR about this. The one-frame
  report dates from 2014. The capture-time timestamps came in 2015 ("subtract time spent in AVF
  queues"), and the latency report did not change with them. Main is unchanged. Related:
  [gst-plugins-bad#517](https://gitlab.freedesktop.org/gstreamer/gst-plugins-bad/-/issues/517)
  (no latency message after renegotiation),
  [gstreamer#103](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/issues/103) (queue
  design of OS-thread sources). `mfvideosrc` on Windows does report a latency from its
  measured capture delay.
- **Found in:** #1183.

### `avfdeviceprovider` / `avfvideosrc`: a camera is bound by list position, and the list reorders
- **Seen on:** GStreamer 1.28.9 (bundled in a macOS app), Apple Silicon MacBook Pro,
  macOS 27.2.1, with the built-in camera and a USB camera (Logitech). The 1.28 branch source
  reads the same. 1.22 not checked.
- **Symptom:** a `GstDevice` from `avfdeviceprovider` opens a different camera than the
  one it describes. In Strom, a Local Input bound to the USB camera streamed the built-in
  camera, and the running element reported `device-name` "MacBook Pro Camera". Measured
  by the reporter: the first start after Strom started always opened the right camera (8 of
  8). Later starts in the same process opened the wrong one 7 of 9 times, but only when the
  built-in camera was listed first at discovery. No device was added or removed in between.
- **Repro:** untested sketch, on a Mac with two cameras: list `Video/Source` devices with a
  `GstDeviceMonitor` and keep them; create an element from the second device, run it to
  PLAYING and stop it; create an element from the same `GstDevice` again and read
  `device-name` once it runs.
- **Hint:** the provider has no start/stop, so it only probes. `gst_avf_device_provider_probe`
  stores each camera's position in `[AVCaptureDevice devicesWithMediaType:]` as
  `device-index`; `gst_avf_device_create_element` sets only that index. `avfvideosrc`
  calls `devicesWithMediaType:` again when it opens the device and takes the device at that
  index. On current macOS the order of that deprecated list is not stable during the
  lifetime of a process (upstream #4318 and #1761 say so). That a capture session reorders
  it is our guess from the counts above, not measured. The provider already puts the stable
  id in the device properties as `avf.unique_id`, but the element cannot be opened by it.
- **Tests:** none: CI runners have no cameras.
- **Upstream:** fixed in 1.29.2 (so 1.30):
  [gstreamer!11158](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/merge_requests/11158)
  adds a `unique-id` property to `avfvideosrc`, makes the provider select by it and deprecates
  `device-index`; it fixes
  [gstreamer#1761](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/issues/1761)
  (see also [gstreamer#4318](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/issues/4318)).
  [gstreamer!11452](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/merge_requests/11452)
  (1.29.3) makes the provider report devices added and removed. Not in the 1.28 branch as of
  2026-11-27.
- **Found in:** [#1278](https://github.com/Eyevinn/strom/issues/1278).

### GL on macOS: every GL context gives the process a Dock icon
- **Seen on:** GStreamer 1.28.6 (Homebrew, macOS on Apple Silicon) and 1.28.9 (the Open Live
  Ingest bundle). Other versions not checked; the call is unchanged on `main`.
- **Symptom:** a process without a window becomes a `Foreground` app with a Dock icon as
  soon as it creates a GL context, even one that never shows a window. `LSUIElement` in a
  bundle's `Info.plist` does not prevent it. Measured with `lsappinfo info -only
  applicationtype -app <pid>`: `UIElement` before, `Foreground` after.
- **Repro:** measured.
  `gst-launch-1.0 videotestsrc is-live=true ! video/x-raw,width=64,height=64,framerate=5/1 ! glupload ! fakesink`
  reports `Foreground` after a few seconds; the same line without `glupload` reports
  `UIElement`.
- **Hint:** read in the source, not traced: `gst_gl_window_cocoa_create_window`
  (`gst-libs/gst/gl/cocoa/gstglwindow_cocoa.m`), which runs on the main thread for every
  `GstGLContextCocoa`, ends with
  `[NSApp setActivationPolicy:NSApplicationActivationPolicyRegular]`, whether or not the
  window is ever shown. `gst_macos_main` (`gst/gstmacos.m`) sets Accessory before that. Setting
  Regular only when the window is shown would fix it upstream.
- **Tests:** `macos_dock_test` (headless Strom stays `UIElement` after the startup GL probe
  and a GL flow). Strom works around it in headless mode by setting Accessory again from a
  main run loop observer.
- **Upstream:** not searched. Not reported.
- **Found in:** [#1279](https://github.com/Eyevinn/strom/issues/1279).

### `Xvfb` crashes at start on an NVIDIA GPU server when libglvnd picks NVIDIA's EGL
- **Seen on:** the `strom-full` image (Ubuntu 26.04), NVIDIA L4, driver 580.196.11. Xvfb, Mesa
  and `libnvidia-egl-gbm` versions not recorded.
- **Symptom:** measured: `Xvfb :99 -screen 0 1920x1080x24` crashes at container start, with
  `libnvidia-egl-gbm.so.1` frames under Mesa's `swrast_dri.so` in the backtrace, and `cefsrc`
  cannot start. Without a GPU the same image runs Xvfb.
- **Repro:** start the image with `--gpus all` on such a server and look for `Xvfb` in `ps`. Not
  reproduced outside that server.
- **Hint:** guess, read from the backtrace: the image has an NVIDIA EGL vendor file for
  libglvnd (`10_nvidia.json`), so once the driver is mounted, the EGL that Xvfb's software GLX
  loads is NVIDIA's, which crashes in its GBM platform library. Not confirmed, and it is not
  known which of Mesa, libglvnd and the driver is at fault. The workaround, Mesa's vendor file
  in `__EGL_VENDOR_LIBRARY_FILENAMES` for Xvfb only, is not yet verified on a GPU.
- **Tests:** `xvfb_start_test` checks how Xvfb is started, with stand-ins; it cannot reproduce
  the crash.
- **Upstream:** not searched, not reported.
- **Found in:** [#2059](https://github.com/Eyevinn/strom/issues/2059).

## HTTP

### libsoup HTTP/2: a paused download reads the whole file into memory
- **Seen on:** libsoup 3.6.6 with GStreamer 1.28.6 (macOS). Linux not checked; the cause is
  in libsoup's own code.
- **Symptom:** `souphttpsrc` in PAUSED on a file from an HTTP/2 server keeps downloading.
  A 344 MB file was received in full within 45 s of pausing, and memory grew with it. The
  same over HTTP/1.1 (`SOUP_FORCE_HTTP1=1`) stopped at about 1 MB.
- **Repro:** `souphttpsrc location=<large file on an HTTP/2 server> ! fakesink`, set to
  PAUSED, watch bytes received.
- **Hint:** `soup-client-message-io-http2.c` adds every DATA frame to an unbounded queue
  (`soup_body_input_stream_http2_add_data`), creates the nghttp2 session without
  `NGHTTP2_OPT_NO_AUTO_WINDOW_UPDATE` and never calls `nghttp2_session_consume()`, so
  window credit goes back to the server on receipt, not when the data is read.
  `souphttpsrc` also has no property for the HTTP version, although libsoup has a
  per-message `soup_message_set_force_http1`. Strom sets `SOUP_FORCE_HTTP1` for the whole
  process.
- **Upstream:** not reported.
- **Found in:** [#1225](https://github.com/Eyevinn/strom/pull/1225)

### `reqwesthttpsrc`: turns non-seekable on a `206` without `Accept-Ranges`
- **Seen on:** gst-plugins-rs with GStreamer 1.28.6 (macOS).
- **Symptom:** its HTTP/2 flow control is correct (2 MB received while paused), but playback
  of a `.mov` never starts. After `qtdemux` seeks to `moov` at the end of the file, the
  source reports itself non-seekable.
- **Hint:** it recomputes `seekable` on every response and requires `Accept-Ranges: bytes`.
  The server sent that header on `200` but not on `206`. A `206 Partial Content` answer is
  itself proof that ranges work.
- **Upstream:** not reported.
- **Found in:** [#1225](https://github.com/Eyevinn/strom/pull/1225)

### `curlhttpsrc`: buffers the whole file while paused
- **Seen on:** GStreamer 1.28.6 (macOS).
- **Symptom:** like libsoup over HTTP/2, a paused `curlhttpsrc` downloads the whole file,
  over both HTTP/1.1 and HTTP/2.
- **Upstream:** not searched.
- **Found in:** [#1225](https://github.com/Eyevinn/strom/pull/1225)

### `flvdemux` 1.28: all AAC after a repeated `onMetaData` is dropped
- **Seen on:** GStreamer 1.28.10 (Debian sid). The same loss on Strom's Linux CI (1.28.2).
  1.22.0 (Debian 12) reads the same kind of file whole.
- **Symptom:** an FLV with AAC at 48 kHz gives a few audio buffers, then none; video comes
  through. No bus message, only `got AAC audio packet before codec data` in the debug log.
- **Repro:** mux H.264 (`x264enc`) and 48 kHz AAC (`avenc_aac`) with `flvmux`, then
  `filesrc ! flvdemux ! audio/mpeg ! aacparse ! avdec_aac`. 10 of 95 audio frames came out.
  With every `onMetaData` tag after the first removed from the file, all 95 came out.
- **Hint:** `gstflvdemux.c` (1.28.2): `audiosamplerate` in `onMetaData` overwrites the
  track's rate (48000). The next AAC tag header says 44100, as FLV always does for AAC, so
  `gst_flv_demux_parse_tag_audio` takes the settings as changed and clears the codec data.
- **Effect in Strom:** `flvmux` in the RTMP Output repeats `onMetaData` mid-stream, so a
  receiver that reads it with this `flvdemux` loses the audio. Not changed in the product.
- **Tests:** `aac_delay_outputs_test` removes the repeated tags before it reads back.
- **Upstream:** not searched, not reported.
- **Found in:** [#1759](https://github.com/Eyevinn/strom/issues/1759).

## Transport

### `tsdemux`: timestamps move early behind a hole in the PCR
- **Seen on:** GStreamer 1.22.0 (Debian 12). The same frames came out wrong on Strom's Linux
  CI (GStreamer 1.28). A beta build (1.28.2) showed a matching shift; that this is its cause
  is a guess, its segments' PCR layout was not read.
- **Symptom:** MPEG-TS from `appsrc format=bytes` with a continuous PCR that has a step over
  about 500 ms (`mpegtsmux` writes it on the video packets, so missing video leaves one).
  Every stream comes out early behind it. 50 fps H.264 with 24 frames missing (520 ms
  step): video and audio 20 ms early. More missing frames, a larger shift. A 500 ms step
  was right.
- **Repro:** mux 50 fps H.264 that lacks 30 frames in a row with `mpegtsmux`, then compare
  the PTS out of `tsdemux` with the PTS in the PES headers.
- **Hint:** guess: `mpegtspacketizer.c` takes a long PCR step for a discontinuity and
  estimates the time behind it. Source not read. `ignore-pcr=true` is no way out with byte
  input: every PTS came out empty.
- **Also seen:** TAMS Output segments of a file with 25 video frames (500 ms) missing, on
  Strom's Linux CI. Counting decoded samples, sound came 20 to 60 ms later behind the gap
  than the file has it; by `tsdemux` timestamps the offset to the picture was unchanged. That
  the PCR on the video PID is the cause is inferred from this entry, not measured there.
- **Also seen:** the same Linux CI, a source file read through `filesrc ! tsdemux`, PCR on the
  video PID, 25 video frames (50 fps) missing in each of two places. The PES headers had no
  repeated video PTS; `tsdemux` gave several frames one PTS behind each hole. The Media
  Player, which reads the file with it, put pictures 20 ms early behind the first hole and
  80 ms behind the second. The sound's timestamps moved with them while its samples did not,
  so by sample count the sound at the player's outputs was 20 ms, then 80 ms, further behind
  the picture. With the PCR on a PID of its own the same file imported in step
  ([#1922](https://github.com/Eyevinn/strom/pull/1922), head `adb9304e`). The stored
  segments of that run had repeated video PTS and were 80 ms short (head `1660bd1c`).
- **Tests:** `an_offline_export_keeps_sound_and_picture_in_step_after_a_gap` in
  `replay/mod.rs`, `tams_import_gap_test.rs`.
- **Upstream:** not searched, not reported.
- **Found in:** [#1666](https://github.com/Eyevinn/strom/issues/1666),
  [#1727](https://github.com/Eyevinn/strom/issues/1727). Workarounds (both in
  `mediaplayer/pcr.rs`): replay clears every PCR but the first in an object whose PCR has a
  step over 400 ms and is otherwise continuous. A Media Player playlist that plays once
  (`eos_at_end` without `loop_playlist`) clears every PCR but the first as `tsdemux` reads
  its source, and keeps the one that starts a new time base; it cannot seek, and may report
  no duration. Other playlists seek by those PCRs and keep them, so the fault remains
  there. Live Recorder and TAMS Output give the PCR a PID of its own
  (`prog-map`), so missing video leaves no hole in the clock of the PID the PMT names.

### `mpegtsmux`: with a `PCR_n` PID in `prog-map`, the first PCR goes on PID 0
- **Seen on:** Strom's Linux CI, GStreamer 1.28.2 (PR #1735, `Check (Linux)`: every segment carries PCRs on PIDs 0, 65, 66 and 256).
- **Symptom:** the first PCR-only packet is on PID 0, not on the PCR PID. The video and audio
  packets carry PCRs too. A file of one video frame then has no PCR on the PID its PMT names,
  and `tsdemux` got no frame out of it (inferred from the code and a failing test).
- **Repro:** mux one H.264 frame with `prog-map="program_map,PCR_1=256"` and demux the file.
- **Hint (UNVERIFIED, from reading `tsmux.c`, not reproduced):** `tsmux_write_stream_packet` may write
  the header from `program->pi` before setting `program->pi.pid = pcr_pid`.
- **Tests:** `tams_import_gap_test.rs`, `ts_rebase.rs`.
- **Upstream:** not searched, not reported.
- **Found in:** [#1727](https://github.com/Eyevinn/strom/issues/1727). Workaround: TAMS Output
  moves that packet to the PCR PID in the finished segment (`ts_rebase::name_first_pcr`). Live
  Recorder sets `PCR_1` too and has no workaround; very short files from it are not measured.

### `tsdemux`: PTS wrap puts timestamps 26.5 h ahead in `ignore-pcr` mode
- **Seen on:** GStreamer 1.28.2 (Ubuntu 26.04) and earlier.
- **Symptom:** after the 33-bit PTS wraps, every timestamp is a whole 26.5 h epoch ahead.
  A live MPEG-TS HLS source (`hlsdemux2` runs `tsdemux` with `ignore-pcr`) freezes once
  every 26.5 h, with no error.
- **Upstream:** fixed in a972093b, in 1.28.5 and later. Our Docker image carries a patched
  `libgstmpegtsdemux.so` until the distro ships it.
- **Found in:** [#1101](https://github.com/Eyevinn/strom/issues/1101),
  [#1132](https://github.com/Eyevinn/strom/pull/1132)

### `tsdemux`: a second stream-start with the same stream id and group id on macOS
- **Seen on:** the `Build (macOS)` CI runner, image `macos-26-arm64`, GStreamer from Homebrew:
  1.28.9 in the failing job, 1.28.10_2 in the passing diagnostic job (both from the job logs).
  Not seen on Linux CI.
- **Symptom:** measured at `837ab108` (job 155708839120): during the start-up offset changes the
  video pad's output carries a second stream-start with a new seqnum (28311, the first was
  28086) but the same stream id and the same group id as the first. It reaches the output at
  video buffer 1. Two fixes to Strom's repeat filter (`ccf54062`, `837ab108`) both still failed the test. The
  decoder `decodebin` picked was `vtdec_hw`, but the second stream-start was already on the
  demuxer pad. Not measured: why this happens only on macOS. A diagnostic run at `699d0a77`
  (run 50480487506, job 155762038244, debug target and link trace on) passed all three
  `offset_changes_*` tests, and its trace shows the filter dropping every repeat, so the
  failure did not reproduce there and the cause is not shown.
- **Repro:** the Strom test below, on a macOS runner. Not reduced to `gst-launch-1.0`, and not
  run on a Mac by hand. It streams MPEG-TS over SRT into the MPEG-TS SRT input block in decode
  mode, makes the sender stall so the block changes the pad offset, and counts stream-starts
  after the demuxer.
- **Hint:** all UNVERIFIED. Related to the entry above: `gst_pad_set_offset` re-sends the sticky
  events, and Strom's `ResentStickyFilter` is meant to drop that repeat. One reading is that
  `on_linked()` clears the filter's remembered identity when decodebin links or re-links the
  demux pad between the two stream-starts, so the repeat looks new
  (`strom:backend/src/gst/ts_arrival_clock.rs:542-547,640 @ 837ab108`). If so this is a Strom
  ordering problem on that runner, not a `tsdemux` bug; it is filed here until someone with a
  Mac can show which.
- **Tests:** `mpegtssrt_arrival_retiming_test::offset_changes_do_not_restart_the_decoder` is
  skipped on macOS (`backend/tests/it/mpegtssrt_arrival_retiming_test.rs:642` on `main`).
  Its B-frame and passthrough variants run there and pass.
- **Upstream:** not reported.
- **Found in:** [#1484](https://github.com/Eyevinn/strom/issues/1484), tried in
  [#1496](https://github.com/Eyevinn/strom/pull/1496) (not merged). Runs: 50480487506 (job
  155762038244, passed); job 155708839120 (failed). Related entry: "`gst_pad_set_offset`
  re-sends stream-start, and `GstVideoDecoder` drains on it" ([#1325](https://github.com/Eyevinn/strom/issues/1325)).

### `tsdemux`: `ignore-pcr` anchors every stream once, on the first PES parsed
- **Seen on:** GStreamer 1.28.6 (macOS, Homebrew), read in the 1.28 source. Linux not run.
- **Symptom:** with `ignore-pcr=true`, the running time of every stream is the arrival of
  the first PES with a PTS, plus that stream's PTS minus the first PES's PTS. A sender that
  sends one stream earlier against its PTS than another (video ahead of AAC packed several
  frames per PES) has the other stream stamped before its arrival, for the whole
  connection. Measured with ffmpeg as the sender: audio 190 ms before its arrival, video
  on time; with `-pes_payload_size 6000`, audio up to 430 ms before. A live mixer drops it.
- **Repro:** untested as one line: a continuous ffmpeg MPEG-TS stream (H.264 + AAC,
  `-pes_payload_size 6000`) behind an SRT listener, and
  `srtsrc uri=srt://127.0.0.1:<port>?mode=caller ! tsdemux ignore-pcr=true ! ...`;
  compare each stream's running time with the pipeline clock as it leaves `tsdemux`.
- **Hint:** `mpegts_packetizer_pts_to_ts_internal` in `mpegtspacketizer.c`: with
  `pcr_pid == 0x1fff` it takes `base_time = last_in_time` and `base_pcrtime = pts` from
  the first PTS it converts, for every stream, and only moves them by whole spans of 5 s.
- **Tests:** `mpegtssrt_arrival_retiming_test` (Strom retimes from arrival instead).
- **Upstream:** not searched. Possibly intended: without a PCR there is no clock to follow.
- **Found in:** [#1265](https://github.com/Eyevinn/strom/issues/1265)

### `srtsrc`: stamps a connect burst up to its send time and reports the configured latency
- **Seen on:** GStreamer 1.28.6 with libsrt 1.5.7 (macOS, Homebrew). Linux not run.
- **Symptom:** `srtsrc` stamps a buffer `now - (srt_time - srctime)`. While data flows
  evenly the stamp is within ~5 ms of the clock (measured), so the buffer is stamped at
  delivery, yet the latency query reports the configured `latency` on top. The burst a
  caller sends when it connects after encoding for a while is stamped up to 1.3 s behind
  the clock (measured). The negotiated SRT latency (the larger of the two peers') is not
  what the query reports either.
- **Repro:** `GST_DEBUG=srtsrc:6`, compare `delay:` in the log with the configured
  latency, then connect a caller that started 2 s before the listener.
- **Hint:** `gst_srt_src_fill` in `gstsrtsrc.c`, and what libsrt puts in
  `SRT_MSGCTRL.srctime` on receive. A guess: libsrt 1.5 gives the packet's play time, so
  the delay is close to 0 except for packets already overdue. Not checked in libsrt.
- **Tests:** `mpegtssrt_arrival_retiming_test` (Strom takes arrival from the pipeline clock).
- **Upstream:** not searched.
- **Found in:** [#1265](https://github.com/Eyevinn/strom/issues/1265)

### `srtsrc`: a stop right after a caller leaves hangs with `keep-listening`
- **Seen on:** GStreamer 1.28.6 with libsrt 1.5.7 (macOS, Homebrew). Linux not run.
- **Symptom:** a listener `srtsrc` with `keep-listening=true`, set to `NULL` within moments
  of its caller disconnecting, can hang in `set_state` for good. Seen once in about 15
  runs of a test that stops the caller and then the receiver at once: the streaming thread
  waits in `gst_srt_object_wait_caller`, the stopping thread in `gst_pad_stop_task`.
- **Repro:** untested as one line: the test below without its 500 ms pause, in a loop.
- **Hint:** `gst_srt_src_fill` in `gstsrtsrc.c`: on a read of 0 bytes with `keep-listening`
  it calls `gst_srt_src_stop` and `gst_srt_src_start`, and `gst_srt_object_open_internal`
  calls `g_cancellable_reset`. A stop whose `gst_srt_object_unlock` cancelled before that
  reset is wiped, and `wait_caller` then waits on `sock_cond` with nobody to signal it. A
  guess from the source; the race window was not measured.
- **Tests:** `mpegtssrt_arrival_retiming_test` pauses 500 ms between the two stops.
- **Upstream:** not searched.
- **Found in:** [#1265](https://github.com/Eyevinn/strom/issues/1265)

### `srtsrc`: a caller that dies uncleanly takes the next caller down with it
- **Seen on:** GStreamer 1.28.6 (macOS, Strom's MPEG-TS/SRT Input block, measured) and
  GStreamer 1.26.10 (Windows, plain `srtsrc`, measured). Linux not run.
- **Symptom:** a listener `srtsrc` with `keep-listening=true` keeps reading a caller that
  was killed without an SRT shutdown until SRT's peer idle timeout, about 5 s. A
  replacement caller that connects meanwhile completes its handshake but is never read,
  and is dropped when the source restarts. Measured with plain `srtsrc` on Windows: caller
  B delivered zero bytes in a 12 s window; about 4.8 s after B's connection request
  `gst_srt_object_read()` logged `Error on SRT socket: Unknown or erroneous (0)`, the
  listener reopened, and B exited with an I/O error about 7 s after it started. In Strom
  the loss is about 7 s, not about 1 s. A clean close from the caller is not affected. A
  shorter `peeridletimeo` only shortens the loss; it does not fix it.
- **Repro:** from the issue thread (Windows, GStreamer 1.26.10): run
  `gst-launch-1.0 srtsrc uri="srt://127.0.0.1:<port>?mode=listener" latency=200 keep-listening=true auto-reconnect=true wait-for-connection=false ! fdsink fd=1 sync=false`,
  send an MPEG-TS stream to it with FFmpeg as caller A, confirm data flows, kill A without
  a shutdown handshake, and at once start caller B against the same listener. Not run on
  Linux or with a one-line caller.
- **Hint:** from reading the 1.28.6 source, not measured on 1.28.6. In `gstsrtobject.c`
  `thread_func()` accepts a caller, and for a source the accept loop then ends.
  `gst_srt_object_read()` keeps reading that caller until it disconnects or times out. A
  read error returns 0 to `gst_srt_src_fill()`, and in `gstsrtsrc.c` a zero-length read
  calls `gst_srt_src_stop()`, after which `keep-listening` starts the source again.
  Stopping closes the listener and its connections, so B's pending connection goes with
  it. The commenter suggests that a failed caller should be retired without closing the listener, so
  a queued caller can be accepted. Whether a new caller should replace a live one at once
  is a separate policy question.
- **Tests:** none.
- **Upstream:** not reported. The owner found no upstream issue (comment on #968); not searched further.
- **Found in:** [#968](https://github.com/Eyevinn/strom/issues/968)

### `srtsink`: a caller without a peer blocks the streaming thread
- **Seen on:** GStreamer 1.28.2 (Linux) and 1.28.6 (macOS, Homebrew). 1.22 read in the source, not run.
- **Symptom:** an `srtsink` in caller mode with `auto-reconnect=true` (the default) holds
  the buffer it is rendering for as long as it has no peer. Measured: a live 100 buffers/s
  source teed into the sink and into a `fakesink` delivered 2-13 buffers in 10 s to the
  `fakesink`. In the field a production flow stood still for 76 s, then burst its backlog
  when a receiver connected.
- **Repro:** untested as one line, the test below is the repro:
  `audiotestsrc is-live=true ! tee name=t ! fakesink silent=false -v t. ! audioconvert ! avenc_aac ! aacparse ! mpegtsmux ! srtsink uri="srt://127.0.0.1:<port with no listener>?mode=caller"`,
  and watch the `fakesink` stop.
- **Hint:** read in the 1.28.6 source (`gstsrtobject.c`), not stepped through. The
  reconnect runs inside `render`: `gst_srt_object_write_one` closes the socket, opens a new
  one and retries the same buffer (`goto retry`) for as long as there is no peer. The
  connect itself is non-blocking; the time goes into the loop around `srt_epoll_wait`. With
  `wait-for-connection=true` it waits `poll-timeout` (1 s) per round. With
  `wait-for-connection=false` (what Strom sets) it polls with a 0 timeout, but the
  `SRT_ETIMEOUT` → `continue` comes before the "Not connected yet. Dropping the buffer"
  branch, so that branch is not reached while connecting and the loop spins until the
  connect times out (`SRTO_CONNTIMEO`, 3 s) and the next reconnect starts. In 1.22.0 the
  `wait-for-connection=false` check comes first and drops the buffer at once, so 1.22 may
  not block there (read, not run).
- **The spin burns a core:** measured on 1.28.2 (Linux, libsrt 1.5.4). A caller behind
  Strom's leaky queue, `wait-for-connection=false`, with no peer on the SRT relay, kept the
  queue's thread at 100 % CPU for as long as the output had no peer. `perf` shows it in
  `srt_epoll_wait` throwing and catching the libsrt timeout exception, called from
  `srtsink`'s `render`. Repro, run: `audiotestsrc is-live=true ! avenc_aac ! aacparse !
  mpegtsmux ! queue leaky=downstream ! srtsink uri="srt://<relay>?mode=caller&streamid=<unpaired id>"
  wait-for-connection=false` puts the queue thread at 99.9 %; with `=true` no thread is
  above 5 %. Against a UDP port that never answers (macOS, 1.28.6) neither setting spun.
  That is unexplained: from the source, any caller socket that is connecting should spin
  until `SRTO_CONNTIMEO`. The 0 ms poll first appears in 1.24.0 (read in the 1.22.0,
  1.22.12, 1.24.0, 1.26.0, 1.28.2, 1.28.6 and main source; the loop is the same from 1.24.0
  to main). Strom sets `wait-for-connection=true` on every calling `srtsink` from 1.24 on;
  the queue in front of it already takes the blocking. On 1.22 the block setting stays,
  since 1.22 drops the buffer instead.
- **No connection signal in caller mode:** `caller-added` / `caller-removed` are only
  emitted for callers a listener accepts. The `stats` property of a caller is the libsrt
  socket statistics plus a `bytes-sent-total` counter, with no connection state; the only
  sign of a lost peer is the "Trying to reconnect" element warning on the bus. Checked in the
  1.22.0 and 1.28.6 source and with `gst-inspect-1.0 srtsink` (1.28.6).
- **Tests:** `srt_output_peerless_caller_test`, `srt_output_latency_test`,
  `srt_sink::tests::a_calling_sink_waits_for_its_connection`.
- **Upstream:** not searched. Strom puts a leaky queue, bounded by time from the pipeline
  latency, in front of a calling `srtsink`.
- **Found in:** [#1259](https://github.com/Eyevinn/strom/issues/1259)

### libsrt / `srtsink`: a connection that just succeeded is closed as "broken"
- **Seen on:** libsrt 1.5.4 inside strom-full 0.8.1 with GStreamer 1.28.2 (Linux). The
  libsrt code is the same in 1.5.6 and on `master` (read, not run).
- **Symptom:** a calling `srtsink` that has just reconnected logs "Socket is broken or
  closed. Trying to reconnect" about 2 ms after it opened the new socket. It closes that
  socket and opens another one, although the connection to the peer had just succeeded.
  Measured: in the libsrt log, the streaming thread's "broken" comes 13 µs **before**
  libsrt's own "Connection established" for the same socket. The peer sees a session that
  ends at once. Hit 2 times in about 30 attempts when a receiver connected through an SRT
  relay just before the sink's next reconnect, so the answer came right after the sink
  reconnected.
- **Repro:** not as one line. A calling `srtsink` with no peer (it reconnects every 3 s),
  and a peer that becomes available 30–50 ms before one of those reconnects, so the
  handshake completes right after the new socket opens. Log with
  `GST_DEBUG=srtobject:6,srtlib:6`.
- **Hint:** read in the source. In `CUDT::postConnect` (core.cpp, "And, I am connected
  too"), libsrt sets `m_bConnecting = false`, then calls `locateSocket()` (which takes the
  global control lock), and only then sets `m_bConnected = true`. During that gap
  `CUDTSocket::getStatus()` (api.cpp) returns `SRTS_BROKEN` through its "connecting timed
  out" branch (`SRTS_CONNECTING && !m_bConnecting && !m_bConnected`), although its own
  comment says that branch must not catch the regular CONNECTING → CONNECTED transition.
  `gst_srt_object_write_one` (gstsrtobject.c) checks `srt_getsockstate()` after `epoll`
  wakes it on the new socket, gets `SRTS_BROKEN`, and closes the socket. A guess: the
  window is widest right after a reconnect, when closing the old socket contends for the
  same lock.
- **Tests:** none (timing-dependent).
- **Upstream:** not reported. Possible fixes: libsrt sets `m_bConnected` before clearing
  `m_bConnecting`, or `getStatus()` tells the transition apart from a timeout. In
  GStreamer, `write_one` could re-check before treating a socket opened moments ago as
  broken.
- **Found in:** the SRT relay work, [#1258](https://github.com/Eyevinn/strom/pull/1258).
  Peers that reconnect by themselves only see one dropped attempt.

### `srtsrc` / `srtsink`: URI problems are ignored without a word
- **Seen on:** GStreamer 1.22 and 1.28 (read in `gstsrtobject.c` and `gsturi.c`, not
  run); libsrt 1.5.4 for the passphrase limit.
- **Symptom:** much of what can be wrong in the `uri` property is dropped silently, and
  the element runs with other settings than the URI says:
  a key in another case (`PassPhrase=`, `Mode=`) or a `mode` value in another case
  (`mode=Listener`) is ignored; a value with a malformed escape (`%zz`, `%2`) or `%00` is
  not set (so an encrypted URI runs unencrypted); a raw `#` starts the fragment, so a
  `streamid=#!::r=...` arrives empty; of a key given twice the last wins; a scheme other
  than exactly `srt://` (`SRT://`, leading space) makes `set_uri` fail with only a
  `g_warning`. Setting `uri` also resets `latency` to 125, so a `latency=` in the URI is
  lost whenever the `latency` property is set after `uri`.
- **Repro:** untested sketch:
  `srtsrc uri="srt://:5000?mode=listener&PassPhrase=0123456789abc" ! fakesink` accepts an
  unencrypted caller.
- **Hint:** `gst_srt_object_set_uri` matches keys with `g_strcmp0`, mode values with
  `g_enum_get_value_by_nick`, and skips anything it does not know; the query table comes
  from `gst_uri_from_string` (`g_uri_unescape_segment`/`_string`, NULL on a bad escape).
  libsrt takes a passphrase of 10 to 80 bytes and refuses others only when the socket
  option is set.
- **Tests:** `strom-types` `srt_uri::tests::validate_*`, `srt_uri_validation_test`.
- **Upstream:** not searched. Strom checks every `srt_uri` with
  `strom_types::srt_uri::validate_srt_uri`: the SRT blocks refuse to build on an error and
  log the ignored `latency`, and the GUI shows both.
- **Found in:** the SRT relay work on `feat/srt-relay`.

### `rtpjitterbuffer`: packets held for the length of a mute gap
- **Seen on:** versions not recorded.
- **Symptom:** after a gap with no RTP packets (a muted sender), the jitterbuffer holds
  packets for about as long as the gap lasted instead of outputting them.
- **Hint:** `calculate_packet_spacing` reads the RTP timestamp jump across the gap as a huge
  packet spacing, which corrupts the lost-timer scheduling.
- **Upstream:** [gst-plugins-good!951](https://gitlab.freedesktop.org/gstreamer/gst-plugins-good/-/merge_requests/951).
  Strom sets `drop-on-latency` on `rtpbin` to break the stall.

### `GstRTPBaseDepayload`: abort when a fragmentation unit is interrupted
- **Seen on:** GStreamer 1.24 and later (header-extension aggregation does not exist before
  1.24).
- **Symptom:** the process aborts with
  `gstrtpbasedepayload.c:942: 'gst_buffer_list_length (priv->hdrext_buffers) == 0' should be TRUE`.
  It is a `g_assert_true`, so it takes down every pipeline in the process.
- **Hint:** `rtph264depay` calls `gst_rtp_base_depayload_delayed()` on an interrupted FU and
  then `finish_fragmentation_unit()`, which in access-unit mode can absorb the truncated NAL
  without pushing. The header-extension cache is still populated when the base class asserts
  it is empty. Strom turns aggregation off on every depayloader.
- **Upstream:** [gstreamer#5057](https://gitlab.freedesktop.org/gstreamer/gstreamer/-/issues/5057)
  (open).

### Live `appsrc` reports a maximum latency of 0
- **Seen on:** all versions we have used.
- **Symptom:** odd default rather than a bug. A live `appsrc` with `min-latency`/`max-latency`
  unset answers a LATENCY query with max 0, even though it can queue seconds of data. A
  downstream aggregator with another input whose minimum is larger then fails with
  "Impossible to configure latency" on every aggregation cycle, which burns CPU.
- **Hint:** a live `appsrc` could derive its maximum from `max-time`/`max-bytes` when
  `max-latency` is unset.
- **Upstream:** not reported. Strom builds its bridge `appsrc`s with explicit latencies.
- **Found in:** [#1072](https://github.com/Eyevinn/strom/pull/1072)

### `srtsrc`/`srtsink`: rendezvous binds to the peer's address
- **Seen on:** GStreamer 1.28.6 (Homebrew, macOS). The code is the same in 1.22.
- **Symptom:** measured. `mode=rendezvous` without `localaddress=` fails to start with
  `Cannot bind to 192.0.2.1:5000 - Connection setup failure`: the element binds the local
  socket to the peer's address from the URI.
- **Repro:** `gst-launch-1.0 srtsrc uri="srt://192.0.2.1:5000?mode=rendezvous" ! fakesink`.
  Adding `&localaddress=0.0.0.0` makes it bind.
- **Hint:** `gst_srt_object_validate_parameters()` in `ext/srt/gstsrtobject.c` defaults
  `localaddress` to the URI host for listener *and* rendezvous; only the listener case wants
  that.
- **Tests:** none run the element. `strom_types::srt_uri::parse_srt_uri` mirrors the
  port it binds.
- **Upstream:** not searched.
- **Found in:** #1257 (capabilities review).

### `srtsrc`/`srtsink`: segfault on a URI query key without a value
- **Seen on:** measured: GStreamer 1.28.6 (Homebrew, macOS) crashes. 1.22.0 (Debian 12
  arm64) does not crash on the same URI, although the code path is the same (not checked why).
- **Symptom:** measured. `srt://:5000?latency` or `?localport` (no `=`), or a value with an
  invalid escape (`localport=6%zz`), crashes the process (exit 139) when the element starts.
  `?mode` alone only logs a `g_enum_get_value_by_nick` critical.
- **Repro:** `gst-launch-1.0 srtsrc uri="srt://:5000?latency" ! fakesink`.
- **Hint:** `gst_uri_get_query_table()` stores a NULL value for such a key, and
  `gst_srt_object_set_uri()` passes it to `g_ascii_strtoll()` and friends unchecked.
- **Tests:** none run the element. `validate_srt_uri` refuses a key without `=` and a
  malformed escape, so the SRT blocks fail to build instead (`srt_uri_validation_test`).
  `check_srt_uri_query` also guards Media Player `srt://` entries and the stinger analysis
  (`srt_uri_key_without_value_test`).
- **Upstream:** not searched.
- **Found in:** #1257 (capabilities review).

### `whepserversink` and `whipserversrc` (signallers): a second ICE gathering `complete` aborts the process
- **Seen on:** gst-plugin-webrtc 0.15.4. Seen in the field (Linux) and reproduced on macOS.
- **Symptom:** when a viewer's webrtcbin reports `ice-gathering-state` `complete` a second time,
  the signaller panics with "SDP answer Sender needs to be valid". The panic is in a GObject
  signal callback, which cannot unwind, so the whole process aborts; other threads that wait for
  the signaller's settings lock panic on `PoisonError`. Seen when viewers connect and drop within
  a second.
- **Repro:** untested as `gst-launch`. POST a WHEP offer to `whepserversink`, and after the
  answer has gone out, emit `notify::ice-gathering-state` on that viewer's webrtcbin again.
- **Hint:** read in `src/whep_signaller/server.rs` of the gst-plugin-webrtc 0.15.4 crate
  (around line 112). The signaller connects a `notify::ice-gathering-state` handler to every
  viewer's webrtcbin. Each time it reads `complete`, it takes the sender that carries the SDP
  answer to the waiting POST out of `settings.sdp_response` with `.expect(...)`, while it holds
  the settings lock. The sender is there once per session, and webrtcbin can go from `complete`
  back to `gathering` and reach `complete` again. The WHIP server signaller
  (`src/whip_signaller/imp.rs`, around line 681) has the same `.expect` on `sdp_answer`, under
  the same lock, in the `notify::ice-gathering-state` handler it connects in `webrtcbin-ready`
  (read, not run). WHIP Input (`whipserversrc`) is guarded the same way since #1289: its
  signaller connects the handler in `webrtcbin-ready` and `webrtcsrc` has no `consumer-added`, so
  the guard is connected from a `deep-element-added` handler on the session's `whipserversrc`,
  which GStreamer emits for the webrtcbin when `webrtcsrc` adds the session bin, before
  `webrtcbin-ready` (read in gst-plugins-rs 0.15.4 `webrtcsrc/imp.rs` 2128-2133 and GStreamer
  1.28.2 `gstbin.c` 1109-1148; not measured on the floor, 1.22).
- **Tests:** `whep_output_repeated_ice_complete_test::second_ice_gathering_complete_does_not_abort`
  (a test binary of its own, since the panic aborts the process) and
  `whip_input_repeated_ice_complete_test::second_ice_gathering_complete_does_not_abort` for
  WHIP Input. WHEP Output works around it:
  it stops the emission on every `complete` after the first, in a handler connected in
  `consumer-added`, before the signaller's own
  (`backend/src/blocks/builtin/whep/output/ice_complete_guard.rs`); WHIP Input does the same in
  `backend/src/blocks/builtin/whip/input/ice_complete_guard.rs`.
- **Upstream:** not searched.
- **Found in:** #1283 (WHEP), #1289 (WHIP).

### `whepserversink` (webrtcsink): a viewer that never connects keeps its session forever
- **Seen on:** gst-plugin-webrtc 0.15.4, GStreamer 1.28.2 (Linux, Docker), GLib 2.88; leak
  measured on macOS with GStreamer 1.28.
- **Symptom:** a viewer that POSTs an offer, gets its answer and goes away without DELETE
  before its connection comes up keeps its session (webrtcbin, ICE agent, two threads, about 20
  file descriptors measured on macOS) for the life of the pipeline: 10 such viewers held 200 fds
  after 60 s. In production, viewers that connected and dropped within a second piled these up
  until the process hit its fd limit. The next viewer's webrtcbin thread then ended the process:
  `trap int3 ... in libglib-2.0.so.0.8800.0` on a thread named `webrtcbin-<session id>`, three
  times in 20 minutes. Resolved (Ubuntu 26.04 libglib 2.88.0, build id c26be71d...): the
  offset is the `G_BREAKPOINT` in `_g_log_abort` (`gmessages.c:452`), a fatal `g_log`. That
  the fatal message was `g_error ("Creating pipes for GWakeup: ...")` (EMFILE from
  `g_main_context_new()`, the first call on webrtcbin's `:pc` and `:ice` threads) is a guess:
  stderr was lost and the fd count at the time was not recorded.
- **Repro:** POST a WHEP offer whose SDP has no candidates (browsers send one when they POST
  before gathering) to `whepserversink` and never connect; count the process's open fds.
- **Hint:** webrtcsink removes a session only on `session-ended` from the signaller (DELETE) or
  on peer `connection-state` `failed` (`src/webrtcsink/imp.rs`, around line 3290). The server
  never learned a candidate of the viewer, so its ICE agent has no pair to check and never
  fails. There is no connect timeout.
- **Tests:** `whep_output_unconnected_viewer_test::viewer_that_never_connects_is_ended`. Strom
  works around it: WHEP Output ends every session whose peer connection has not come up 30 s
  after its answer went out (60 s after the offer if no answer went out) by emitting
  `session-ended` on the signaller, as DELETE does. Strom also raises its soft `RLIMIT_NOFILE`
  towards the hard limit at startup.
- **Upstream:** not searched.
- **Found in:** [#1290](https://github.com/Eyevinn/strom/pull/1290)

### `whepserversink` (webrtcsink): the WHEP server does not listen until codec discovery is done
- **Seen on:** gst-plugin-webrtc 0.15.4 (source read). The delay was measured on Strom's Windows
  CI runner with GStreamer 1.28; the plugin version in those runs was not recorded.
- **Symptom:** after the pipeline goes to PLAYING, connections to the signaller's `host-addr`
  are refused until every input has been through codec discovery. With raw 1920x1080p30 video
  on a GitHub Windows runner, the test that does this took 6.6 s and 9.3 s in two passing runs,
  and in eight runs nothing was listening 10 s after the first connect. Pre-encoded H.264 in
  the same runs was served within the 10 s.
- **Repro:** not tried with `gst-launch-1.0`; feed `whepserversink` raw 1080p video and connect
  to its `host-addr` in a loop from the moment the pipeline starts.
- **Hint:** read in `src/webrtcsink/imp.rs`: `should_start_signaller` requires
  `codec_discovery_done`, and for raw input `lookup_caps` runs one discovery pipeline, with a
  real encoder, per codec. That discovery is what takes the time on the runner is a guess from
  the source and the timing, not traced.
- **Tests:** `whep_output_profile_filter_test::level_3_1_offer_gets_1080p_video_encoded_by_the_block`
  waits longer on Windows.
- **Upstream:** not searched.
- **Found in:** [#1789](https://github.com/Eyevinn/strom/issues/1789)

### `whepsrc` (webrtcsrc, WHEP signaller): not finalized after NULL and removal
- **Seen on:** gst-plugin-webrtc 0.15.4, GStreamer 1.28 (Linux CI image). Other platforms and
  1.22 not checked.
- **Symptom:** a `whepsrc` that connected to a WHEP server and played for 2 s, then was set to
  NULL, removed from its pipeline and dropped by the test, is still alive 10 s later: its own
  ref count is 7 (one held by the report itself), it has no parent, and its inner `webrtcbin`
  has a ref count of 10. Measured once on CI with no Strom block code in the pipeline. Whether
  it is ever finalized after more than 10 s is not checked. In Strom's WHEP Input, which
  rebuilds the session's `whepsrc` on reconnect, every reconnect leaves one such element (and
  its `webrtcbin`) behind.
- **Repro:** in Rust, play a bare pipeline `whepsrc whep-endpoint=http://192.0.2.1:8000/whep/x`
  against a `whepserversink`, link each added pad to a `fakesink`, wait for webrtcbin's
  `connection-state` to be `connected`, then set the `whepsrc` to NULL, remove it, drop it and
  watch a `WeakRef` to it. Not tried as a `gst-launch` line.
- **Hint:** a guess: references held inside the element after NULL, such as the signaller's
  session objects or async tasks (a pending DELETE), or handlers on its children that capture
  the parent. The source was not read.
- **Tests:** `whep_input_reconnect_test::upstream_a_bare_whepsrc_is_not_finalized_after_null_and_removal`
  passes while upstream leaks the element and fails once upstream finalizes it, so a fix is
  noticed. `whep_input_reconnects_after_the_server_restarts_twice` requires only that the old
  session is NULL and out of the pipeline, and `whep_input_failed_attempts_test` measures what
  failed attempts against a server that is down cost in memory, threads and file descriptors.
  A SIGSEGV seen when such an element's last reference was dropped is the next entry.
- **Upstream:** not searched.
- **Found in:** [#1414](https://github.com/Eyevinn/strom/pull/1414), for
  [#1356](https://github.com/Eyevinn/strom/issues/1356).

### `whepsrc`: SIGSEGV on the last unref of a connected element after NULL
- **Seen on:** gst-plugin-webrtchttp 0.15.4, GStreamer 1.28.2 (Linux CI image). Seen once, on a
  `main` push run
  ([job](https://github.com/Eyevinn/strom/actions/runs/52913114419/job/163815296093)). Other
  platforms and 1.22 not checked.
- **Symptom:** the test process died of SIGSEGV at flow teardown, after a WHEP Input had lost
  its session, rebuilt it and received media again. The flow was stopped and then dropped. The
  last reference to the block's wrapper bin went, `gst_bin_remove` finalized the current
  session's `whepsrc`, and dropping that element's inner `Element` field ran a further
  `g_object_unref`, `gst_bin_remove` and `g_object_unref`, which faulted in
  `g_list_delete_link` under two nested `g_slist_foreach` calls. The frames between these are
  `<unknown>`: the distribution libraries have no symbols. No Strom code is below the Rust
  drop frames. The same test passed on the next push run.
- **Repro:** none. Not tried as a `gst-launch` line, and not repeated.
- **Hint:** a guess: the child being disposed is inside `webrtcbin` (perhaps `rtpbin`). Earlier
  memory corruption by other code is not ruled out.
- **Tests:** `whep_input_reconnect_test::whepsrc_in_a_flow_reconnects_without_an_auto_tee`,
  intermittently. The test binaries' crash report gives object and offset for every frame and
  the runtime versions, so a repeat can be resolved.
- **Upstream:** not searched.
- **Found in:** [#1691](https://github.com/Eyevinn/strom/issues/1691)

### webrtcsink fixes its payloader table at registration, so plugin order decides AV1
- **Seen on:** gst-plugin-webrtc 0.15.4 and gst-plugin-rtp 0.15.4 linked statically,
  GStreamer 1.28 (ubuntu:26.04 CI image). Not seen where `rtpav1pay` is already in the
  registry when the webrtc plugin registers (probably Windows and macOS, UNVERIFIED).
- **Symptom:** `whepserversink` with AV1 input posts "There is no codec present that can
  handle the stream's type" on the first caps: "Failed to look up output caps: Unsupported
  caps: video/x-av1 ...". H.264, H.265 and VP9 work (their payloaders are in
  gst-plugins-good). Measured, CI run 50491628319.
- **Repro:** register `gstrswebrtc` before `gstrsrtp` in one process, then run a WHEP output
  with `video/x-av1` input. Untested as `gst-launch`.
- **Hint (read in the source, not run):** `utils.rs` `CODECS` is a `LazyLock` that lists
  payloaders once (`Codec::new` -> `get_payloader_for_codec`, utils.rs:465-475, 587, 1002-1021). The
  first element registration reaches it, through `ObjectImpl::properties()` (webrtcsink/imp.rs:5061)
  and the pad template (imp.rs:5851); that this happens inside `gst_element_register` is
  UNVERIFIED. `rtpav1pay` (gst-plugin-rtp av1/pay/imp.rs:585, rank MARGINAL) is then missing,
  AV1 has no `encoding_info`, `list_encoders_and_payloaders` (utils.rs:1108) drops it and
  `lookup_caps` (imp.rs:4532, 4555) bails with "Unsupported caps".
- **Tests:** `whep_output_starts_and_follows_a_size_change_av1`.
- **Upstream:** not searched, not reported.
- **Found in:** #1252, #1514. Strom registers the RTP plugin first
  (`strom::gst::register_static_plugins`).

### `whipserversrc` (webrtcsrc, WHIP server signaller): stopping it from a tokio worker aborts the process
- **Seen on:** gst-plugin-webrtc 0.15.4, tokio 1.54.1, GStreamer 1.28 (Linux CI image). Other
  platforms and 1.22 not checked.
- **Symptom:** `set_state(Null)` on a pipeline holding a `whipserversrc`, called from a thread
  that drives a tokio runtime (a `#[tokio::test(flavor = "multi_thread")]` body), panics with
  "Cannot start a runtime from within a runtime". The panic is raised inside GStreamer's
  `extern "C"` state-change callback, so it cannot unwind: "panic in a function that cannot
  unwind", SIGABRT, and the whole test binary stops. Seen once, CI job 156744291449, test
  `whip_output_flow_reports_no_pipeline_error_while_reconnecting`.
- **Repro:** untested as `gst-launch` (it needs a tokio caller). In Rust: inside a multi-thread
  tokio test, play a pipeline `whipserversrc ! fakesink`, then set it to NULL on the test's own
  thread.
- **Hint (from the backtrace, source not read further):** the state change reaches
  `webrtcsrc/imp.rs:2267`, `:1704`, `:1967`, then the WHIP signaller's stop, which calls
  `Runtime::block_on` on the plugin's runtime at `whip_signaller/imp.rs:1162`. tokio refuses
  `block_on` on a thread that already runs a runtime.
- **Tests:** `whip_output_reconnect_test` stops its server and client pipelines on a plain
  `std::thread`, which is the workaround. Not checked: whether any Strom product path stops a
  `whipserversrc` from a tokio worker (the WHIP Input block's own shutdown path was not read for
  this entry).
- **Upstream:** not searched, not reported.
- **Found in:** #1593, for #1564.

### `whipserversrc` (webrtcsrc): an offer with no codec it may take is answered as accepted, with no pad
- **Seen on:** gst-plugin-webrtc 0.15.4, Linux beta build. GStreamer version not recorded.
- **Symptom:** with `video-codecs=["H264"]`, an offer whose video is only VP8, VP9 or H.265 gets
  an answer that lists that codec as `recvonly`. The publisher connects and sends (about 245
  frames measured), no `video_0` pad appears, and after a while the connection goes to
  "disconnected". Neither side reports an error.
- **Repro:** untested as `gst-launch`. POST a VP8-only offer to a `whipserversrc` with
  `video-codecs` set to `H264`.
- **Hint:** read in `src/webrtcsrc/imp.rs` of the 0.15.4 crate, not traced: only payloads in the
  configured list are kept, and when none is left it logs "Not using media ... doesn't match our
  codec restrictions" and leaves the transceiver alone. Since GStreamer 1.26 webrtcbin creates the
  transceiver from the offer itself, which would explain the accepting answer (guess).
- **Tests:** none run the upstream behaviour. WHIP Input refuses such an offer before forwarding
  it (`whip_input_codec_refusal_test`).
- **Upstream:** not searched, not reported.
- **Found in:** #1700.

## Data flow

### Attaching a branch to a running DMABuf `tee` loses `GstVideoMeta`
- **Seen on:** GStreamer 1.28.2, Intel VA (`vah264dec`, iHD 1.24.0), Linux `xe`. In CI, with
  stand-ins for DMABuf, on the Linux image (GStreamer 1.28).
- **Symptom:** measured on hardware by the reporter of #1972: linking `queue ! glupload ...` to
  a running `tee` that carries `video/x-raw(memory:DMABuf), format=DMA_DRM` makes `vah264dec`
  log "DMABuf caps negotiated without the mandatory support of VideoMeta", and the source stops
  with `not-negotiated`. The same branch built before PLAYING runs. Measured in CI (run for
  [#2097](https://github.com/Eyevinn/strom/pull/2097), Strom's answer on the branch removed):
  with the branch attached, an ALLOCATION query through the `tee` returns `true` without
  `GstVideoMeta`, although the other branch proposes it.
- **Repro:** not with `gst-launch-1.0`, the attach has to be at runtime. CI has no real DMABuf:
  it pushes a system-memory buffer under DMABuf caps and stands in for `glupload`'s CAPS answer.
- **Hint:** a guess, not traced on the failing host. `tee` keeps a meta only if every branch
  proposes it, so the new branch probably does not propose `GstVideoMeta` when the decoder asks
  again. Why is not known. One reading, that the new `glupload` has no caps yet, fails the query
  and so `tee` drops every meta, was not reproduced: in `gsttee.c` 1.28.2 a failing branch makes
  the `tee` query return `false`, and in CI it returned `true`. Read in the source:
  `decide_allocation` in `gstvabasedec.c` requires `GstVideoMeta` for DMA_DRM caps. Strom
  answers the query on the branch's entry pad, which does not depend on the cause.
- **Tests:** `a_dmabuf_tee_keeps_video_meta_with_the_thumbnail_attached`.
- **Upstream:** not searched, not reported.
- **Found in:** [#1972](https://github.com/Eyevinn/strom/issues/1972),
  [#2036](https://github.com/Eyevinn/strom/issues/2036).

### `matroskamux` writes a block before its cluster's time, and `matroskademux` plays one before zero at zero
- **Seen on:** GStreamer on the macOS CI runner (Homebrew, version not recorded) and on the
  Windows CI runner (version not recorded; -2 ms measured, #1863).
- **Symptom:** audio from just before a video keyframe is written into the cluster the keyframe
  starts, with a negative relative time (-19 ms measured). That is valid Matroska. A file whose
  cluster times are moved so that this cluster is at 0, as when a recording is split, then holds
  a block before zero, which demuxes at 0: it plays late by as much.
- **Repro:** none with `gst-launch-1.0`; it takes a split that rebases cluster times.
- **Hint:** `gst_matroska_mux_write_data` starts a cluster at the keyframe's time and writes
  older buffers of other tracks after it; `matroskademux` sets a time below zero to 0
  (`matroska-demux.c`, read at 1.22.0 and 1.28.2). Strom moves a file's zero back to the
  earliest block of its first cluster.
- **Also:** the block that starts a cluster can be stored 1 ms after the cluster's time (audio at
  0.556 ms stored at 1 in a cluster at 0, on the Linux CI runner). A guess: block times are
  rounded to the nearest millisecond and the cluster's is not. A test must allow for it.
- **Tests:** `live_recorder_test::fragment_sink::an_mkv_file_starts_at_its_earliest_block` and,
  through `matroskamux` with late audio,
  `live_recorder_test::file_start_time::mkv_files_with_b_frames_start_at_their_earliest_block`.
- **Upstream:** not reported.
- **Found in:** #1836.

### `whipserversrc` (webrtcsrc): a second `webrtcbin` source pad is left unlinked and stops the video
- **Seen on:** gst-plugin-webrtc 0.15.4 (statically linked) on Strom's Linux CI, GStreamer
  1.28. The same test has delivered no frames at all on macOS once; that log has not been tied
  to this.
- **Symptom:** decoded video from a `whipclientsink` publisher stops for good after 4 to 6
  frames. Measured: a RED packet (payload type 96, next to H.264 on 97) reaches the session's
  `rtpptdemux`, `webrtcbin` adds a second source pad `src_1`, nothing links it
  (`whipserversrc` exposes `video_0` only), and its last flow result is `not-linked`. In the
  same millisecond `rtpjitterbuffer` stops pushing; about 30 ms later `nicesrc` stops reading
  and the socket's receive queue fills. ICE and DTLS stay connected and nothing is posted on
  the bus. Cycles without a RED pad passed.
- **Repro:** not possible with `gst-launch-1.0`; the test below puts the RED payload type on one
  H.264 packet of a live session.
- **Hint:** `rtpptdemux` returns its pad's flow return as it is (`gst_rtp_pt_demux_chain`, read
  at 1.28.2), and `webrtcsrc`'s `handle_webrtc_src_pad` adds a ghost pad with no target for a
  pad it has no source pad for ("Unused webrtcbin pad", read at 0.15.4). Guess: the
  jitterbuffer's task pauses on the `not-linked` (source not read). Not known: how a RED packet
  gets past `rtpreddec` in the runs that failed, and whether other publishers send one that
  does.
- **Tests:** `a_webrtcbin_pad_nobody_exposes_does_not_stop_the_video` in
  `whip_input_unused_pad_test.rs`.
- **Upstream:** not searched, not reported.
- **Found in:** [#1730](https://github.com/Eyevinn/strom/issues/1730). Workaround: WHIP Input
  drains a session `webrtcbin` source pad that is still unlinked after `webrtcsrc` has handled
  it (`blocks/builtin/whip/input/unlinked_pad_drain.rs`). WHEP Input also builds on `webrtcsrc`
  and has not been checked.

### `GstAggregator` stops on `not-negotiated` without posting to the bus
- **Seen on:** GStreamer 1.28.8 (macOS, Homebrew).
- **Symptom:** after a downstream `not-negotiated`, the aggregator pauses its source pad
  task and posts nothing. No element changes state, so the pipeline reports `PLAYING`
  while that branch carries nothing. Measured with a `videotestsrc` input: the source
  posts `Internal data stream error` (not-negotiated) and names itself, so the only
  error points at the wrong element.
- **Repro:** not one `gst-launch` line, the caps have to change while running:
  `videotestsrc is-live=true ! compositor ! capsfilter ! fakesink`, then set the
  `capsfilter` to `video/x-bayer`.
- **Hint:** `gstaggregator.c`: on a flow return other than OK or EOS, `gst_aggregator_loop`
  marks the sink pads flushing and `gst_aggregator_aggregate_func` pauses the task. It
  pushes EOS for `GST_FLOW_ERROR` only, and posts nothing for `not-negotiated` (read in
  the 1.29.2.1 development source, not the 1.28.8 build).
- **Tests:** `aggregator_stall_posts_nothing_itself_and_leaves_pipeline_playing`.
- **Upstream:** not searched.
- **Found in:** [#786](https://github.com/Eyevinn/strom/pull/786).

### AAC encoders do not signal their delay, and `avenc_aac` has rank NONE
- **Seen on:** beta build `c596c417` (Linux, Docker image): sound 33 ms late against the
  picture after one AAC encode (Strom #1701). Source read on the GStreamer 1.28 branch.
  For `faac`: GStreamer 1.28.10 and faac 3.0.1 from Homebrew, `macos-26-arm64` CI runner.
- **Symptom:** an AAC encoder puts priming samples before the audio and gives the first
  packet the PTS of the first input sample. Without an edit list (MPEG-TS) the decoded sound
  is late by the delay. `gstavaudenc.c` registers `avenc_aac` with `GST_RANK_NONE`, so
  choosing an encoder by rank skips it, and without `fdkaacenc` the Audio Encoder block gets
  `voaacenc`. The blocks that encode raw audio themselves (Live Recorder, MPEG-TS/SRT
  Output, RTMP Output) create `avenc_aac` by name. Sound into a Live Recorder measured
  21.0 ms late on macOS (Strom #1759), which fits 1024 samples at 48 kHz; that this is
  FFmpeg's priming was not read from its source. Homebrew's GStreamer on macOS has `faac`
  and neither `voaacenc` nor `fdkaacenc` (seen on 1.28.7, Strom #1747), so the block picks
  `faac` there. `faac` is late by 1024 samples through the block, measured at 44.1 kHz
  (23.2 ms) and 48 kHz (21.3 ms), each at 64 and 192 kbps (Strom #1747,
  [job 160252738728](https://github.com/Eyevinn/strom/actions/runs/51834782365/job/160252738728)).
  Other rates, and `faac` on Linux or Windows, are not measured.
- **Repro:** `backend/tests/it/audioenc_delay_test.rs`; for `avenc_aac`,
  `backend/tests/it/aac_delay_outputs_test.rs` and `aac_delay_srt_output_test.rs`.
- **Hint:** `gstfdkaacenc.c` lists "Signal encoder delay" as not done; `gstvoaacenc.c` does
  nothing about it. 1600 samples for `voaacenc` matches the 33 ms measured at 48 kHz, and
  2048 is libfdk-aac's AAC-LC delay (not measured here). That the beta image picked
  `voaacenc` is inferred from the ranks and the figure, not read from its log. For `faac`,
  neither `gstfaac.c` nor libfaac was read; that 1024 samples is its priming is a guess.
- **Tests:** `aac_from_the_audio_encoder_block_is_not_late_by_the_encoder_delay`,
  `beep_stays_with_the_picture_in_the_segment_tams_output_stores` and
  `beep_stays_with_the_picture_in_the_mp4_the_recorder_writes`; the
  `raw_audio_in_*_is_not_late_by_the_encoder_delay` tests. For `faac`,
  `faac_from_the_audio_encoder_block_is_not_late_by_the_encoder_delay` prints the figures
  and, where the block picks `faac`, checks the correction.
- **Upstream:** not searched.
- **Found in:** [#1701](https://github.com/Eyevinn/strom/issues/1701). Workaround: the Audio
  Encoder block and the three outputs shift the encoder's output by the delay with a pad
  offset (`backend/src/gst/aac_delay.rs`). The Audio Encoder block's own `avenc_aac` path
  is left as it is.

## Muxing

### `isofmp4mux` (gst-plugin-isobmff): `add_elst_info` subtracts with overflow on a clipped AAC buffer
- **Seen on:** `Eyevinn/gst-plugin-isobmff` tag `v0.15.4-strom1` (commit 67c5539, the workspace pin), with `gstreamer-rs` 0.25.3, on the `Build (macOS)` CI runner (GitHub-hosted, Homebrew GStreamer; 1.28.10 in job 160364382907, not read for the earlier runs). Not seen on `Check (Linux)` (1.28.2 in job 160363333250).
- **Symptom:** two muxer threads panic with `attempt to subtract with overflow` at `gstreamer-0.25.3/src/format/clock_time.rs:623`, from `add_elst_info` (`src/isobmff/fmp4mux/imp.rs:584`) <- `pop_buffer` (`:1008`) <- `queue_available_buffers` (`:1473`) <- `aggregate` (`:5133`). The aggregator then stops, nothing is recorded, and the Live Recorder cases time out. Measured: three of three PR runs (job 156224460862 and two others) panic the same way.

  **Measured** muxer input, one run per platform on Strom commit c4451bee (macOS job 160364382907, Linux job 160363333250): audio buffer 0 into `isofmp4mux:sink_1` in `mp4_first_file_starts_at_the_earliest_track` (AAC-LC, 44100 Hz, mono).

  | | macOS | Linux |
  |---|---|---|
  | PTS = DTS | 0:00:00.000287667 | 0:00:00.000423772 |
  | duration | 0:00:00.023219954 | 0:00:00.023219954 |
  | size | 196 | 302 |
  | flags | `DISCONT` | `DISCONT` |
  | `AudioClippingMeta` (start, end), `Default` format | 1275069150, 912488033 | none |

  Also measured: audio buffers 1 and 2 carry no clipping meta on either platform; the video buffers logged in the mp4 and mkv cases carry none; on macOS, audio buffer 0 into `matroskamux` carries the same two numbers, and that case passed.
- **Repro:** untested. Sketch: `audiotestsrc is-live=true ! audioconvert ! audioresample ! avenc_aac ! aacparse ! isofmp4mux` with a video pad, on macOS.
- **Hint:** guess, from reading `add_elst_info`. The function takes the buffer's `AudioClippingMeta` and, when the meta has an `end` value, computes `duration = buffer.end_pts - end` on `ClockTime`, which panics when `end` is larger than `end_pts`. For a clip in samples that is a duration to remove, not a position, so it looks like a mix-up of a trim length and a timestamp; it would underflow on any buffer whose end PTS is smaller than the clip, such as the first ones of a live stream. The measured `end` on macOS is far larger than any trim of one AAC frame, so the meta itself may be wrong too. A further guess: written as little-endian bytes, the two numbers are `DE 02 00 4C 61 76 63 36`, which looks like the start of an FFmpeg AAC fill element carrying "Lavc6", so the meta may hold payload bytes rather than a real trim. Which element attaches the meta is not established. Why only macOS is not known. No Strom-side input fix is known.
- **Tests:** `backend/tests/it/recorder_codec_change_test.rs`, the four Live Recorder cases (skipped on macOS CI); the same family as the macOS skips in `live_recorder_test.rs`. `backend/tests/it/vision_mixer_bframe_join_srt_test.rs`, all four cases (skipped on macOS CI; job 157210314302 shows the same panic and no file recorded). `live_recorder_test::file_start_time::mp4_first_file_starts_at_the_earliest_track` is not skipped, and failed on macOS with this panic in job 160364382907.
- **Upstream:** not searched, not reported.
- **Found in:** strom#1571, strom#1636. Workaround: none in the code; the cases described under **Tests** as skipped on macOS run on Linux. `mp4_first_file_starts_at_the_earliest_track` and, where they run, the four Live Recorder cases of `recorder_codec_change_test` log the muxer's input (lines starting `#1571`).

### `isofmp4mux` (gst-plugin-isobmff): releasing a request pad mid-stream stops all output
- **Seen on:** `Eyevinn/gst-plugin-isobmff` tag `v0.15.4-strom1` (commit 67c5539, the workspace pin); one beta run of the Live Recorder, GStreamer version not read.
- **Symptom:** after a video request pad is released while the muxer is running, nothing more is written, the other tracks included. No error reaches the bus. Measured once: video 9.70 s and audio 9.73 s in the file of a flow that ran about 14 s longer.
- **Repro:** untested. Sketch: a live video and audio into `isofmp4mux`, then unlink and `release_request_pad` the video pad after a few fragments.
- **Hint:** from reading the source, not traced at run time: `release_pad` (`src/isobmff/fmp4mux/imp.rs`) removes the pad but leaves its stream in `state.streams`. That stream has no buffers and its pad never reports EOS, and video streams sort first, so a timeout drain asks for more data for ever.
- **Tests:** `backend/tests/it/recorder_codec_change_test.rs`, the refused Live Recorder case reads the file back.
- **Upstream:** not searched, not reported.
- **Found in:** strom#931. Workaround: the Live Recorder keeps the pad and ends the track with EOS.

### `multifilesink`: `next-file=max-duration` assumes PTS never steps back
- **Seen on:** read in the 1.22.0 source; not observed or measured.
- **Symptom (expected):** a buffer with a PTS below that of the file's first buffer starts a
  new file at once. A file whose first buffer has no PTS is never split by time.
- **Repro:** none, untested.
- **Hint:** `gst/multifile/gstmultifilesink.c`: the `max-duration` case computes
  `GST_BUFFER_PTS (buffer) - file_pts` unsigned, and sets `file_pts` only when a file opens.
- **Tests:** none hits it: `mpegtsmux` stamps its output from the DTS of the PCR stream, so
  B-frames do not step it back (`ts_passthrough_splits_by_time`).
- **Upstream:** not searched.
- **Found in:** https://github.com/Eyevinn/strom/issues/1684

### `splitmuxsink`: a fragment is closed one GOP after its last frame
- **Seen on:** GStreamer 1.28.2 (Linux, Docker) and 1.28.6 (Homebrew, macOS); the code is
  the same in both.
- **Symptom:** with `split-at-running-time` scheduled and a keyframe forced at the split, the
  file that ends at the split is finalized only when the keyframe *after* the next GOP has
  arrived. With 500 ms segments and a 0.5 s GOP, `format-location-full` for the next fragment
  (emitted after the previous file is finalized) came p50 510 ms after the end of the segment
  (n = 564, four angles, macOS). Registration in TAMS followed at p50 541 ms. The data is
  complete at the split; nothing more is written to the file in that GOP.
- **Repro:** untested as `gst-launch`. A live H.264 source with `key-int-max=25` at 50 fps into
  `splitmuxsink` with `split-at-running-time` on each 500 ms; log the wall time of
  `format-location-full` against the running time of the first buffer.
- **Hint:** read in `gst/multifile/gstsplitmuxsink.c` (1.28.2). The reference pad collects a
  GOP until the next keyframe (`handle_mq_input`, `SPLITMUX_INPUT_STATE_COLLECTING_GOP_START`,
  around line 3310). `check_completed_gop` (around line 2788) needs both the GOP and the start
  of the one after it (`gop && next_gop`) before it calls `handle_gathered_gop` (line 2668).
  Only there `need_new_fragment` (line 2521) compares `gop->start_time` with the requested
  split time. So the GOP that *starts* at the split is judged when it is complete, one GOP
  after the split, and only then `SPLITMUX_OUTPUT_COMMAND_FINISH_FRAGMENT` is queued and the
  output side (`SPLITMUX_OUTPUT_STATE_ENDING_FILE`, around line 1363) sends EOS to the muxer.
  `split-now` and `split-after` set flags that are also read only in `need_new_fragment`, so
  they do not help. `max-size-time` is judged in the same place. `mpegtsmux` is not the cause:
  `gst_base_ts_mux_aggregate_buffer` writes each buffer's packets at once and holds back at
  most `alignment` packets (`gst_base_ts_mux_push_packets`, `gstbasetsmux.c`); `filesink` has
  `sync=false`.
- **Tests:** `tams_output_test::close_at_boundary::a_segment_is_registered_as_soon_as_it_ends`
  (fails with `splitmuxsink`: median 510 ms).
- **Upstream:** not searched.
- **Found in:** TAMS Output now cuts segments itself (`backend/src/tams/segmenter.rs`).

### `gst_element_link`: `appsrc` with H.264 caps links to `mp4mux`'s `audio_%u` pad
- **Seen on:** GStreamer 1.28.6 (Homebrew, macOS).
- **Symptom:** `appsrc` (caps `video/x-h264, stream-format=avc`) linked to `mp4mux` with
  `gst_element_link` gets an `audio_0` pad. The caps event is then refused and the source
  stops with `not-negotiated`.
- **Repro:** untested as `gst-launch`; in Rust, `appsrc.link(&mp4mux)` with H.264 caps set on
  the `appsrc`.
- **Hint:** not read. Requesting the pad from the template whose caps intersect works.
- **Tests:** `tams_output_test::close_at_boundary::mp4_segments_are_complete_files`.
- **Upstream:** not searched.
- **Found in:** TAMS Output segmenter.

### `splitmuxsink`: robust muxing overwrites the muxer's `reserved-max-duration` with `max-size-time`
- **Seen on:** GStreamer 1.22 and 1.28 (source read, branches `1.22` and `1.28` of gst-plugins-good). Measured: draft PR [#1403](https://github.com/Eyevinn/strom/pull/1403) (fix disabled), Check (Linux) run 49917683760, read the muxer's `reserved-max-duration` back as 2000000000 ns (= `max-size-time`, 2 s) while PLAYING with `use-robust-muxing`. Platform: the Linux CI image (`.github/ci-images/linux.Dockerfile`, `ubuntu:26.04` packages; exact GStreamer version not read from the log here). The Strom test reads the value back while PLAYING.
- **Symptom:** an `mp4mux` given a long `reserved-max-duration` (Strom sets 12 h) and handed to a `splitmuxsink` with `use-robust-muxing` and `max-size-time` ends up reserving one split. Once the reference (primary video) stream has ended, `splitmuxsink` makes no more split decisions (they are all taken on that stream's GOPs), so audio that goes on arriving fills one file past its header reservation: "Not enough free reserved header space", which fails the Strom flow. Reported on the issue as reproducing 5 of 5 with a 2 s split and a 9 s video stall.
- **Repro:** untested as `gst-launch`: `splitmuxsink muxer=<mp4mux reserved-max-duration=43200000000000> use-robust-muxing=true max-size-time=2000000000`, one video and one audio pad, EOS on the video pad, audio for more than a few seconds.
- **Hint:** `update_muxer_properties` in `gstsplitmuxsink.c` (1.28 around `:738-765`, called at `:845` and `:3981`; 1.22 around `:718-745`, `:825`, `:3733`) sets `reserved-max-duration` from the time threshold when robust muxing is on. Guess: the intent is a header sized for one fragment, which is right only while the reference stream keeps cutting files.
- **Tests:** `backend/tests/it/recorder_stall_test.rs`, module `reserved_header`.
- **Upstream:** not searched.
- **Found in:** strom#932. Workaround: the Recorder (`backend/src/blocks/builtin/recorder/reservation.rs`) sets the muxer's reservation to `max-size-time` plus one hour and puts it back from a `notify` handler whenever `splitmuxsink` lowers it. Audio-only stretches past that hour are not handled.

### A bin with `async-handling` can be left short of its target state for good
- **Seen on:** GStreamer 1.28 in CI (Linux) and 1.28.10 (conda-forge, Linux), `splitmuxsink` with
  `async-handling=true`.
- **Symptom:** the pipeline stays `PAUSED` with `PLAYING` pending and never posts EOS, although
  EOS reached the file sink inside `splitmuxsink`. `splitmuxsink` is `PAUSED` with `PLAYING`
  pending, and the pipeline posts `ASYNC_DONE` over and over (947622 of them in 30 s). About one
  run in twenty of a 50-buffer audio-only recording in CI; within 30 recordings when the test is
  pinned to one busy CPU. Measured.
- **Repro:** untested, and not `gst-launch`: unlock such a bin in a pipeline still going to
  `PAUSED` and call `gst_element_sync_state_with_parent` from a streaming thread.
- **Hint:** measured with `GST_DEBUG=bin:5,GST_STATES:4`: the continuation is scheduled, the
  pipeline sets the sink to `PAUSED`, then `state continue aborted due to intervening change`.
  Read in `gstbin.c` (1.28.2): the bin takes the
  `ASYNC_DONE` of its first preroll and queues `gst_bin_continue_func`, which returns without
  doing anything if `state_cookie` changed, as it does when the parent asks for `PAUSED` and
  then `PLAYING`. A later `set_state` finds a state still pending and returns `ASYNC`, so nothing
  continues it. A parent whose child answers `ASYNC` without having posted `ASYNC_START` commits
  and retries at once, hence the flood of `ASYNC_DONE`.
- **Tests:** `recorder_test::activation_during_preroll`.
- **Upstream:** not searched.
- **Found in:** strom#1749. Workaround: the Recorder never sets its sink further than the pipeline
  has asked of its children (`activate_recording_sink` in
  `backend/src/blocks/builtin/recorder.rs`).

### A pipeline at PLAYING can hold every sink's EOS and not post its own
- **Seen on:** GStreamer 1.28.10 (conda-forge, Linux), test processes pinned to one busy CPU.
- **Symptom:** pipeline and `splitmuxsink` are `PLAYING`, `splitmuxsink` has posted EOS to the
  pipeline, and the pipeline posts none. 4 stalls in about 700 runs of up to 92 short recordings.
  Measured.
- **Repro:** none outside the Recorder tests. A loop with no late-joining sink, `splitmuxsink` with
  and without `async-handling`, did not stall in about 25000 recordings each.
- **Hint:** a guess. `gst_bin_post_message` posts a `state-changed` first and sets `posted_playing`
  after, so an older message posted by a second state-continue thread could clear the flag that
  `bin_do_eos` needs. The flag was not observed.
- **Tests:** `recorder_test::activation_during_preroll` and `unfed_track` can hit it.
- **Upstream:** not searched.
- **Found in:** strom#1749. No workaround.

### `splitmuxsink`: a file sink that cannot open its file pauses the source behind a `tee`
- **Seen on:** GStreamer 1.28.2 (Strom beta build at `aeaa62dc`).
- **Symptom:** an `mp4` recording into a folder that does not exist logs "Could not open file" and
  "Could not start new output sink", and a source feeding the branch through a `tee` pauses a few
  seconds later without an error of its own.
- **Repro:** untested as `gst-launch`: `videotestsrc is-live=true ! x264enc ! h264parse !
  splitmuxsink location=/no/such/folder/f%05d.mp4`.
- **Hint:** measured in CI: the push into the failed branch returns `FLUSHING` to the recorder's
  input, which a `tee` hands on to the source. With the input guard containing it, the other leg
  of the `tee` received 60 buffers in the next 2 s. Also measured: a pipeline holding the failed
  `splitmuxsink` did not reach `NULL`: the sink stays in `READY` with `PAUSED` pending, and
  `set_state(NULL)` on the pipeline fails with the other elements still `PLAYING`. Inferred from
  the bus errors: on the way down the pipeline asks the sink for `PAUSED`, which opens the file
  again and fails.
- **Tests:** `recorder_branch_failure_test::an_mp4_recorder_that_cannot_open_its_file_does_not_stop_the_others`
  reports what the branch did.
- **Upstream:** not searched.
- **Found in:** strom#1353. Workaround: the recording guard treats `FLUSHING` as a failure of the
  branch (`backend/src/blocks/builtin/branch_guard.rs`), and a flow stop locks such a sink and sets it
  to `NULL` by itself (`set_pipeline_null` in `backend/src/gst/pipeline/lifecycle.rs`). Not yet
  repeated on a beta build.

### `valve` renegotiates everything upstream on each change of `drop`
- **Seen on:** read in the 1.28 sources; the step below in Strom's Linux CI.
- **Symptom:** in a live audio mixer, opening a closed `valve` for the second time sometimes
  gave a step from silence to near full level on the bus (measured: 0.29 and 0.46 of a 0.5
  tone). That the event below is the cause of the step is a guess.
- **Repro:** not tried with `gst-launch-1.0`.
- **Hint:** `gst_valve_set_property` in `gstvalve.c` pushes `gst_event_new_reconfigure` out of
  the sink pad whenever `drop` changes, also with `drop-mode=forward-sticky-events`. `tee` and
  transform elements pass it on; they and the source then renegotiate on the next buffer, and a
  serialized ALLOCATION query waits behind the data in each `queue` (`gstqueue.c`).
- **Tests:** `audio_mixer_idle_send_test`, which checks that the event does not go upstream.
- **Upstream:** not searched.
- **Found in:** #1977.

## Switching

### `glcolorscale` in passthrough offers only the downstream size, and refuses new input caps
- **Seen on:** GStreamer 1.28.2, `Check (Linux)`, surfaceless EGL (llvmpipe). Other versions not checked.
- **Symptom:** `glcolorscale ! capsfilter` with a fixed size, its input already at that size. A CAPS
  query at the sink pad returns that size only. Behind a `tee`, another branch's source then fails
  to renegotiate to any other size: `not negotiated` from `gst_base_transform_reconfigure_unlocked`
  (measured). By reading, new input caps of another size are also refused when the capsfilter has
  already taken its new size (not run without the workaround).
- **Repro:** the Strom test below. Not reduced to `gst-launch`.
- **Hint:** read in the 1.28.2 source. `gst_gl_filter_transform_caps` returns the caps unchanged
  while `gst_base_transform_is_passthrough`, and `glcolorscale` sets `passthrough_on_same_caps`.
  `GstBaseTransform` updates passthrough only when it configures new caps, after
  `find_transform` has used the old value.
- **Tests:** `strip_switcher_size_change_test` (the control runs and the program-size run).
- **Upstream:** not searched.
- **Found in:** strom#1938. Workaround: `gl_bus` in the Strip Switcher answers the query and turns
  passthrough off before new caps.

### A CAPS query through a `capsfilter` whose caps change meanwhile can come back empty
- **Seen on:** not measured by itself. GStreamer 1.28.2 source.
- **Symptom:** (guess) an upstream `GstBaseTransform` that renegotiates while another thread sets
  the capsfilter's `caps` posts `not negotiated`, although both the old and the new caps would do
  through the scaler in front of the filter.
- **Repro:** none.
- **Hint:** `gst_base_transform_query_caps` asks its peer with a filter and then transforms the
  answer. A capsfilter reads its `filter_caps` once for each of the two transforms, so a change in
  between intersects the old size with the new one.
- **Tests:** `strip_switcher_size_change_test` (the runs with changing inputs on the buses) failed
  in CI without the workaround; that this race is why is not shown.
- **Upstream:** not searched.
- **Found in:** strom#1938. Workaround: queries from the inputs do not reach the capsfilter.

### `input-selector`: a cut deadlocks when an upstream event meets a push held under the reader lock
- **Seen on:** GStreamer 1.28.9 (Homebrew, macOS, Apple M5). Linux not tried.
- **Symptom:** `PATCH` of a Strip Switcher's `program`/`preview` and every later read of the
  block's properties never returned; the flow's video and audio stopped. Measured with two
  selectors over the same seven inputs, `mpegtsmux` behind the second, about a minute into
  cuts every 3 s (the first run hung, thread sample taken). The same shape stopped a
  four-switcher topology on its second cut.
- **Repro:** not reduced. Untested as `gst-launch`: two `input-selector`s fed from one `tee`,
  one feeding a `mpegtsmux`, cuts of the second selector while the muxer asks upstream for a
  keyframe.
- **Hint:** from the thread sample. `gst_selector_pad_chain` holds the selector's reader lock
  across its downstream push. A cut makes the next buffer's thread wait for the writer lock
  (`gst_input_selector_maybe_commit_active_pad`), and the pthread rwlock then holds back new
  readers. The muxer's aggregate thread was pushing an upstream event (a keyframe request)
  that reaches `gst_input_selector_event` and wants the reader lock. The push that holds the
  reader lock sits in the muxer pad, waiting for that same aggregate thread. Guess: any
  aggregator behind a selector can close this cycle.
- **Tests:** none for the cycle (it needs a muxer and a cut at the wrong moment). The Strip
  Switcher builder tests cover the topology that avoids it.
- **Upstream:** not searched.
- **Found in:** Strip Switcher with two buses and strip sets. Workaround: a leaky `queue`
  behind each selector's source pad, so the push under the lock never waits. Built for every
  selector of the block, with one bus as with two: the cycle was only seen with two buses, but
  its mechanism (one selector, an aggregator behind it that sends events upstream, and a cut)
  does not need a second one, and a block with one bus has not been shown safe without it.

### `input-selector` with `sync-streams=true`: an input with no data stalls the other pads' upstream
- **Seen on:** GStreamer 1.28.9 (Homebrew, macOS, Apple M5).
- **Symptom:** with the active pad receiving nothing (a paused player), the other pads wait in
  the chain for the active pad's running time. Their queues stop draining, a serialized query
  (the allocation query) sent through the input's `tee` waits for such a queue, and the whole
  upstream chain of that input stalls. Measured: program audio of a Strip Switcher with two
  buses stopped for good after the first cut to a paused player (0 AAC packets in 8 s).
- **Repro:** untested as `gst-launch`: audio source, `tee`, `queue`, `input-selector
  sync-streams=true` with a second pad that never gets data.
- **Hint:** not read. `gst_queue_handle_sink_query` waits for a serialized query to drain.
- **Tests:** none.
- **Upstream:** not searched.
- **Found in:** Strip Switcher with two buses. Workaround: `sync-streams` off on the
  selectors of such a block.

## Playback

### `uridecodebin3` started straight to PLAYING can lose its video pad
- **Seen on:** GStreamer 1.28.10 (conda-forge), Linux, on a loaded machine. About one run in 30
  of `playback_carries_on_in_time_after_a_file_switch` as it was before #1874, which started
  the pipeline that way (18 of 512, counted with temporary tracing added to the code; 3 of 116
  without it).
- **Symptom:** the pipeline reaches PLAYING and audio starts, but the video pad is never added:
  none after 4 s, until the source is set up again. No error is posted. The last flow return on
  the video branch (demuxer, parsebin multiqueue, decodebin3 sink pad) is `flushing`.
- **Repro:** a Matroska file with raw video and audio, `uridecodebin3` in a pipeline, one
  `set_state(PLAYING)` from NULL, with all CPU cores busy. Untested as `gst-launch`.
- **Hint:** guess: the PAUSED-to-PLAYING pass runs while the source is still setting up.
- **Tests:** none for the upstream behaviour. The Media Player starts to PAUSED, waits for the
  source and then goes to PLAYING.
- **Upstream:** not searched.
- **Found in:** #1874, in a test that started the player's pipeline without going through the
  player.

### GL window of a `vtdec` context is never released in a process with no main run loop
- **Seen on:** GStreamer 1.28.6 (Homebrew, macOS). Linux is flat (measured, GStreamer 1.24.2).
  Windows was not measured.
- **Symptom:** every file switch that creates a new GL context leaves one `GstGLWindowCocoa`
  alive, and with it a `GMainContext` whose wakeup is a pipe pair: two FDs per switch. Measured
  in a test process: 600 back-to-back switches took the open FDs from 16 to 1220. With 500 ms
  between switches the count stayed at 24, because the previous context is still alive and each
  new `vtdec` reuses it.
- **Repro:** `uridecodebin3 ! fakesink`, READY, set the uri, PLAYING, a hundred times in a
  process that runs no Cocoa run loop: FDs 8 -> 213. With a `CFRunLoop` running on the main
  thread: 8 -> 11. Measured, no Strom code involved.
- **Hint:** guess from a `leaks` tracer snapshot (one live `GstGLWindowCocoa` per switch and
  nothing else of note). On a fast switch the old decoder and its GL context are gone before the
  new `vtdec` negotiates, so each switch creates a context and a Cocoa window. The window is
  released through the main dispatch queue, which nothing services in such a process. Strom runs
  a Cocoa run loop on the main thread in production (`gstreamer::macos_main` headless, winit with
  the GUI), where the windows are released.
- **Tests:** `media_player_fd_test` guards FD growth on Linux only. It does not run on macOS,
  where it would fail for this reason.
- **Upstream:** not searched.
- **Found in:** #1044 (Media Player file switches under the storm test of #963). No change in the
  player. Keeping the internal pipeline's GL context across switches would also save a context,
  thread and window per fast switch; not done.

### `GstStream` left alive after each file switch (GStreamer 1.24)
- **Seen on:** GStreamer 1.24.2, Ubuntu 24.04. GStreamer 1.28.6 on macOS showed none. GStreamer
  1.28 on Linux (CI, run 49981774432): no `GstStream` alive after the stop, 10 calm switches
  400 ms apart (test `file_switches_leave_no_gststream_alive_after_the_stop`).
- **Symptom:** the `leaks` tracer shows one `GstStream` per file switch still alive after the
  flow stopped, each with its caps, tag list and a small buffer. Also on calm switches: 20
  switches 500 ms apart left 20 streams. A few KB per switch, no FDs. Measured.
- **Repro:** the Media Player in a flow, `GST_TRACERS=leaks`, switch files, stop the flow, list
  live objects. Untested as `gst-launch`.
- **Hint:** the leak seen on 1.24.2 does not reproduce on 1.28 in this test, which points at a
  GStreamer issue fixed between the two. Which upstream change fixed it is not known.
- **Tests:** `media_player_stream_leak_test` (own test binary, Linux), asserts no `GstStream` is
  alive after the stop.
- **Upstream:** not searched. Not reproduced on 1.28, so nothing to report there.
- **Found in:** #1044.
