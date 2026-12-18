# Block Guidelines

The rules every Strom block follows: what it emits, what it accepts, and how it adapts. They apply to blocks written by people and by AI agents alike. `CLAUDE.md` imports this file, so agents read the same text.

These are rules, not a description of the code. The code is the source of truth for how each block implements them.

## Block Input Contract
- A block emits what it naturally produces. Each **consuming** block takes what arrives and adapts its own input to what it can process. A producer does not know its consumer, so it never converts on a consumer's behalf, and the operator never has to insert a converter just to make two blocks link.
- This applies to every property of what flows between blocks:
  - **Encoded or raw**: see "Output Block Inputs".
  - **Memory type** (system, GL, CUDA, ...): see "GStreamer Memory Formats".
  - **Pixel format**: a consumer that needs one format (a mixer that composites BGRA, say) converts on its own input instead of refusing what arrives.
  - **Resolution and framerate**: the consumer scales or adapts, and logs that it did so.
  - **Audio sample rate, format and channels**: a consumer that combines inputs (a mixer, a router) resamples and converts each input to its own working rate and format. That rate is a block property with a sensible default (48 kHz), not a hardcoded value.
- When the input is known at build time, adapt at build time. When it depends on what upstream negotiates (an autoplugged decoder, a caps-less `appsrc`), decide from the negotiated caps at runtime.
- A consumer that cannot adapt fails the flow with an element error that says what arrived and what it needs. It never leaves a silent `not-negotiated` or `Internal data stream error`.
- A guard test feeds the consumer something other than its preferred input, and fails if the adaptation is removed.

## Reported Latency
- A source reports the latency it can actually hold: its minimum is how late its data is, its maximum how long it can buffer before data is lost. A mixer takes the largest minimum and the smallest maximum among its inputs, so one input that understates its maximum fails the whole mixer as soon as another input has more latency. GStreamer then posts "Impossible to configure latency" on every aggregation cycle.
- A block that hands media into a flow through an `appsrc` (a pipeline of its own, a callback, a network session) builds it with `blocks::live_bridge_appsrc`. A live `appsrc` at its defaults reports a maximum of 0, even though it queues seconds of data.
- When a mixer fails its latency configuration, fix the input that reports the wrong latency. Do not raise queue sizes in front of the mixer to hide it.

## Sinks That Block
- **A sink that can block on the network (a caller that connects or reconnects inside `render`) must not stall the flow.** Strom links one block output to several blocks through a `tee` without queues, so a sink that blocks holds up everything upstream: a live mixer stalls, the other outputs stop, and the backlog bursts out when the sink unblocks. Give such a sink a thread of its own and let it drop only its own data: a `queue` with `leaky=downstream` in front of it. That is a documented requirement in the sense of the queue rule in `CLAUDE.md`; justify each limit you change in the code. The SRT outputs in caller mode do this (#1259).
- This queue is a targeted fix for the SRT outputs in caller mode and for AES67 Output (#926), whose clock-synced `udpsink` holds the pushing thread for the pipeline latency: a sink blocks on the clock as well as on the network, and on a mixer's `main_out` the mixer's own monitor branch went silent. AES67 Output builds its queue with `srt_sink::sink_queue`, the same bounds and drop accounting. The root cause, a `tee` without a queue per branch, lets any network sink that blocks in `render` (RTMP, WHIP, ...) stall the flow, and is tracked separately. Do not copy the queue into every output block as a general fix.
- **That queue must never drop while the sink is connected and keeping up.** A syncing sink holds each buffer for the pipeline latency, which any other branch of the flow can raise, so the queue holds that much media in normal operation. Bound it by time only, derived from the pipeline latency (the SRT outputs use `max(latency + 2 s, 3 s)`, updated from the LATENCY event), with `max-size-bytes=0` and `max-size-buffers=0`: a byte or buffer count stands for a different time at every bitrate. Fixed limits (1 s, 10 MB) dropped media continuously from a connected output once the flow had more than 1 s of latency or ran above ~80 Mbit/s. Make sure every buffer reaching the queue has a timestamp, or the time bound does not hold. Count what the queue drops and log it per output: a drop while connected is a warning. Buffers a flush or a stop discards are not drops. The buffer probes that count only touch atomics; read queue properties and log from the `overrun` handler, an event probe or a timer.
- Guard tests: one builds the real block with nobody to connect to, tees a live source into it and into a counting sink, and fails if the counting sink stops receiving at the source rate. Another connects the block to a real receiver with a high pipeline latency and a high bitrate, and fails on any queue overrun.

## Unconnected Outputs
- **Every `tee` a block creates sets `allow-not-linked=true`.** A flow may leave any output unconnected. Without the property, a `tee` whose branches are all unconnected returns `not-linked` upstream: the element feeding it stops, and block health reports that block instead of the unconnected output (#786).
- Checked in review for the `tee`s a block creates. `an_unwired_output_branch_is_not_reported_as_failed` guards only the `tee` Strom inserts itself when one output feeds several links.

## Files Written on Stop
- **A block that writes files through a muxer finishes the open file when its flow stops.** Stopping a flow sets the pipeline to NULL without EOS, so the muxer drops what it has taken in but not yet written (mpegtsmux keeps the tail of the last frame to fill 7 TS packets). TAMS Output's last segment then held a frame less than its timerange claimed in 3 of 8 runs. Register a drain with `BlockBuildContext::register_stop_drain` that sends EOS into the muxer and waits, bounded, until it has passed (TAMS Output: `tams::segmenter::Segmenter::drain`). A sink of your own can do the same in its PLAYING->PAUSED transition (Live Recorder's fragment sink).
- Guard test: `last_segment_after_stop_holds_what_its_timerange_claims` stops live video into the real block the way a flow stop does and fails if the last segment decodes to fewer frames than its timerange covers.

## Thread Priority
- **A block that runs a pipeline of its own gives its streaming threads the flow's priority.** The flow's thread priority, CPU affinity and thread registry follow the flow's bus. An internal pipeline has its own bus, and gets none of them unless the block hands them over. Hand them over through `SessionThreadConfig` on every pipeline the block creates: `install_on_internal_pipeline` where the block owns the bus, `install_on_webrtcsink` where webrtcsink owns it. A pipeline Strom runs outside any flow calls `thread_priority::reset_streaming_threads`, so a pooled thread a WebRTC session left elevated gets its own scheduling back.
- A guard test builds the real block with a thread registry, and fails if no streaming thread of the internal pipeline is registered under the block.

## Absolute Timestamps
- **A block that writes or reads absolute PTS declares it**, by overriding `BlockBuilder::uses_absolute_timestamps` and answering from its properties (Reference Timestamp always; EFP SRT Input when `normalize_segment=never`). At flow start Strom logs one warning per flow, naming the clock type and the declaring blocks, when any block declares and the flow's clock type has no wall-clock time (`GStreamerClockType::supports_wall_clock_pts()` is false: `Monotonic`, the default). The check runs whatever `direct_media_timing` is. The defaults stay; the warning is how an operator learns that the combination loses the time (#1103).
- A new block of this kind adopts the declaration in its own PR and does not add a clock check of its own. A warning that tells the operator to change another setting checks that the advice keeps absolute PTS.
- Checked by `absolute_pts_tests` (the decision over every clock type, and the block lookup), `configure_clock_warns_for_absolute_pts_on_monotonic_clock` and `configure_clock_does_not_warn_on_a_wall_clock` (the call at flow start, whatever `direct_media_timing` is), and one test per adopting block. Dynamic and sub-flow blocks are not covered by the flow-start check.

## GStreamer Memory Formats
- A block emits the memory type it naturally produces (system, GL, CUDA, ...). The **consuming** block adapts its own input. A producer does not know its consumer, so any producer-side download is wrong for half the graph and costs a GPU round trip per frame in the other half.
- Adapt at build time where the input is known (`glupload` on a GL consumer's inputs). Where it depends on what `decodebin` autoplugged upstream, decide from the negotiated caps — `gst::video_input_bridge` does this for WHEP Output's video input.
- Beware sinks that advertise GPU memory features they cannot actually process: `whepserversink` accepts `video/x-raw(memory:GLMemory)` and then fails encoder discovery. A successful link is not proof the consumer can use the frames.
- **A block that decodes in a pipeline of its own (an isolation pipeline behind appsink/appsrc) shares the flow's GL context with it.** GL memory is only usable in the GL context that made it, and two pipelines share no context unless the block hands it over. Install `gst::context_forward` on the internal pipeline, with the block's element in the flow as the target. It forwards GL context types only: CUDA and D3D memory cross without a shared context, and their contexts are tied to a device. A guard test builds the real block, pushes GL memory from its internal pipeline into a GL converter in the flow, and fails if the block stops forwarding: a frame from another context fails there with "input memory OpenGL context is different". Frames that cross between two flows (Inter) cannot share a context, because each flow starts and stops on its own. The consumer downloads them instead.
- Avoid `autovideoconvert` (and other auto-pluggers that choose elements by rank) in new code. It picks by fixed rank with no passthrough, so it adds work nobody asked for. Which elements it can pick depends on how the local GStreamer was built. It has also crashed and hung: behind `gldownload` on GStreamer 1.24.2 it failed 9 of 20 runs. Pick the elements explicitly from the negotiated caps instead, through helpers whose behaviour we control and test (`gst::video_adapt::decide()`). If no helper covers the case yet, extend `decide()` rather than reach for an auto-plugger.

## Output Block Inputs
- This applies to output blocks that carry encoded media (SRT, RTMP, recorder, TAMS, ...). Outputs whose target takes raw media (NDI, DeckLink, AES67) take raw only. WHEP Output is exempt from the video rule below: each viewer negotiates its own codec, and the sink encodes for it. WHIP Output is not: it publishes one session to one server, so it takes encoded video like any other output.
- **Video must arrive encoded.** Refuse raw video and name `builtin.videoenc` in the message. Never encode video inside an output block: codec, profile and bitrate are the operator's choice, made in one explicit block.
- **Audio may arrive either way.** Pass encoded audio through as it is. Encode raw audio inside the block, with defaults that suit the target.
- Check what the target actually accepts from the negotiated caps, not only the caps name. That means the codec, and also `profile` where the target restricts it.
- **A refusal fails the flow, with a message the operator can act on.** Post an element error from the block (`gst::element_error!`) saying what arrived, what the target needs, and which block property fixes it. Do not only log the refusal and leave the pad unlinked: the flow then shows only `Internal data stream error`, or a track goes missing without a word.

## Static Outputs
- **A block's static output pad ends in a `tee` with `allow-not-linked=true`**, and the external pad points at the tee's `src_%u` template (see Compositor, Audio Router, Thumbnail). Leaving an output unwired is a normal choice, and a plain element (`identity`, `queue`) in front of the pad answers its first buffer with `not-linked`, which posts a pipeline error. The tee drops it quietly. The Media Player's unwired `audio_out` did exactly that (#1032). The linker's own handling of unlinked pads covers only dynamic pads.
- A wired output still fails loudly: a tee returns the linked pad's flow result, and `allow-not-linked` only changes the case where every src pad is unlinked. An output unlinked at runtime is then dropped silently (the intended trade-off).
- GL and CUDA memory and allocation queries pass through the tee. This is covered for caps negotiation in CI and by a post-merge GPU check.
- Checked by `media_player_unwired_output_test`, which plays a Media Player with only `video_out` wired and fails on a `PipelineError`. A new block with several static outputs should get the same kind of test.

## Property Descriptions
- A property's `description` is UI text: it says what the property does, plus the unit, range or special values (`0 = off`) the operator needs to set it. Aim for under 150 characters, and never go over 200.
- Why the property exists, its trade-offs, and how it works go in the code and the PR, not in the description.
- When you find a description over 200 characters, in code you change or review, propose a shorter replacement with the new text: fix it in the PR you are working on, or report it as a review finding.
