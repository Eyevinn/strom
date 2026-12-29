//! Strip Switcher block: a cut-only program switcher that also makes a strip.
//!
//! N video inputs in, two videos out (and, with `audio`, the program's audio):
//! - `pgm_out`: the selected input, scaled to `pgm_resolution` at
//!   `pgm_framerate`. Cut only: no transitions, FX, keys or PiP (a second bus is
//!   optional, see Buses below).
//! - `strip_out`: the first `strip_inputs` inputs as tiles in 1 or 2 rows, one
//!   video. The other inputs are bus-only (a media player cued to a clip, say).
//!
//! With `audio` on the block also has `audio_in_<i>` pads, one per input, and
//! `audio_pgm_out`: the audio of the input on program, cut with the video by the
//! same `program` change. The strip stays video only. Off (the default) the
//! block has no audio pads and is as it was.
//!
//! With `audio_out_tracks` = N (0..=8, default 0; needs `audio`) each input also
//! has `audio_in_<i>_<k>` and each bus `audio_pgm_out_<k>` (and
//! `audio_prv_out_<k>`), one per track `k`, cut in the same cut. See `audio`.
//!
//! # Buses and strip sets
//!
//! - `buses` (1 or 2, default 1). With 2 the block has a second, independent
//!   selector over the same inputs: the pad `prv_out` (the same scaling, rate
//!   and caps as `pgm_out`; only the selected input is scaled) and, with
//!   `audio`, `audio_prv_out`. The live property `preview` is the input on the
//!   second bus, with the same bounds as `program`.
//! - `strip_sets` (default 1) and the live property `strip_set`: for a strip that
//!   pages through more sources than it has tiles. The strip keeps
//!   `strip_inputs` tiles, and tile `i` shows input `strip_set * strip_inputs + i`.
//!   With more than one set each tile has a small selector in front of it.
//!   Switching the set is one live call. The strip-layout API is the same
//!   whatever the set. `strip_sets * strip_inputs` must not exceed `num_inputs`;
//!   inputs after the last set are bus-only.
//! - Up to 40 inputs (four sets of the strip's ten tiles).
//! - One `PATCH .../blocks/<id>/properties` with any of `program`, `preview` and
//!   `strip_set` applies them in one call, in that order, and answers with the
//!   resulting values of all three: `{"properties": {"program": 3, "preview": 0}}`.
//!   A value that is out of bounds is listed in `rejected`; the others still apply.
//!
//! No selector feeds another: every selector (the buses, the audio buses, the
//! tiles) is fed from its input's own tee, the buses through a queue that drops
//! the oldest frames when not read (so a stalled consumer loses frames, and the
//! program audio loses audio, instead of holding the cut back). A design with switchers in series (selectors
//! cascaded) deadlocked in GStreamer's input-selector: a selector committing
//! its pad pushes an event upstream, into the selector in front of it, while
//! another thread waits for a lock the first holds. Every selector, with one
//! bus and one set as with more, has a leaky queue behind its source pad and runs
//! with `sync-streams` off, because input-selector holds a lock across its push
//! (see docs/UPSTREAM_NOTES.md, Switching). The queues in front of the sink
//! pads are there as well.
//!
//! # Hidden inputs are not processed
//!
//! An input is *shown* when it is on `program`, on `preview`, or a tile of the
//! current strip set (with one set: one of the first `strip_inputs` inputs). The
//! video buffers of an input that is not shown are dropped at the sink pad of
//! `input_<i>`, before the download and conversion (`cpu`) or the upload
//! (`gpu`), so a hidden input costs none of them. Events still pass. The set
//! of shown inputs is computed at build and on every `program`, `preview` and
//! `strip_set` change; a gate opens before the selector switches to its input
//! and shuts when no bus and no tile uses the input. See `input_gate`.
//!
//! The block exists so a monitor of many sources costs one encode, not one per
//! source, and so the program and the strip are cut from the same frames.
//! Labels, tally and anything else drawn over the strip belong to the client,
//! which gets the tile rectangles from the strip-layout API.
//!
//! ```text
//! queue_i -> input_i -> videoconvert_i -> tee_i        [no tee with one branch]
//!   (backend = gpu: upload_i -> glconvert_i -> glcaps_i instead of videoconvert_i)
//!   tee_i.src_0 -> strip compositor (tile i)           [strip_sets = 1, in the strip]
//!   tee_i.src_0 -> strip_sel_<i mod strip_inputs>.sink_<i div strip_inputs> [strip_sets > 1]
//!   tee_i -> pgm_queue_i -> selector.sink_i
//!   tee_i -> prv_queue_i -> selector_prv.sink_i                    [buses = 2]
//! selector -> pgm_convert -> pgm_scale -> pgm_rate -> pgm_caps   => pgm_out
//! selector_prv -> prv_convert -> prv_scale -> prv_rate -> prv_caps => prv_out
//! strip_sel_t -> strip compositor (tile t)                       [strip_sets > 1]
//! audio_queue_i -> convert -> resample -> audio_rate stereo F32 -> audio_selector
//!   (buses = 2: -> audio_tee_i -> audio_{pgm,prv}_queue_i -> audio_selector[_prv])
//! audio_selector => audio_pgm_out, audio_selector_prv => audio_prv_out [audio=true]
//! the same again per track k: audio_in_<i>_<k> -> ... -> audio_selector[_prv]_<k>
//!   => audio_pgm_out_<k>, audio_prv_out_<k>              [audio_out_tracks > k]
//! strip compositor -> strip_caps                                 => strip_out
//! ```
//!
//! # Backend
//!
//! The property `backend` is `auto` (the default), `cpu` or `gpu`; any other
//! value is refused.
//!
//! - `auto`: `gpu` when the host has all the GL elements and hardware OpenGL
//!   (not a software renderer such as llvmpipe), otherwise `cpu`. It never fails
//!   the build for missing GL, and logs its choice at info. A block with no
//!   `backend` value is `auto`.
//! - `cpu`: the strip is composed by the CPU `compositor`, and the selectors and
//!   the scaling stay in system memory. GPU frames are downloaded in front of
//!   each input's `videoconvert`.
//! - `gpu`: the strip is composed by `glvideomixerelement`: each tile has a
//!   `glupload` and a `glcolorconvert` in front of its mixer pad, and the strip
//!   is downloaded with `gldownload` behind the mixer. The program and preview
//!   buses run on GL memory: an upload per input and bus after its leaky queue,
//!   the selector and the cut on GL memory, and behind the selector's queue a GL
//!   scaler that keeps the aspect ratio, then `gldownload` (see `gl_bus`). The
//!   outputs (`pgm_out`, `prv_out`, `strip_out`) are in system memory on both
//!   backends, as with the `compositor` block's GPU backend. `gpu` on a host
//!   without the GL elements fails the build; it does not fall back to `cpu`
//!   (only `auto` does).
//!
//! The gate in front of each input is the same on both: a hidden input is
//! dropped before any upload, download or conversion. See `backend`.

mod audio;
mod backend;
mod builder;
mod definition;
mod gl_bus;
mod input_gate;
pub mod layout;

pub use backend::{missing_on_this_host, resolve, Backend, Resolved};
pub use builder::{
    apply_rank, order_patch, program_of, set_program, Settings, StripSwitcherBuilder,
    ACTIVE_INPUT_PROPERTY, AUDIO_PREVIEW_SELECTOR_ID, AUDIO_SELECTOR_ID, PREVIEW_SELECTOR_ID,
    SELECTOR_ID, STRIP_MIXER_ID, STRIP_SET_PROPERTY,
};
pub use definition::get_blocks;

/// Block definition id.
pub const BLOCK_ID: &str = "builtin.strip_switcher";
