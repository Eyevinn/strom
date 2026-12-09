//! Strip Switcher block: a cut-only program switcher that also makes a strip.
//!
//! N video inputs in, two videos out (and, with `audio`, the program's audio):
//! - `pgm_out`: the selected input, scaled to `pgm_resolution` at
//!   `pgm_framerate`. Cut only: no transitions, preview bus, FX, keys or PiP.
//! - `strip_out`: the first `strip_inputs` inputs as tiles in 1 or 2 rows, one
//!   video. The other inputs are program-only (clip players, say).
//!
//! With `audio` on the block also has `audio_in_<i>` pads, one per input, and
//! `audio_pgm_out`: the audio of the input on program, cut with the video by the
//! same `program` change. The strip stays video only. Off (the default) the
//! block has no audio pads and is as it was.
//!
//! The block exists so a monitor of many sources costs one encode, not one per
//! source, and so the program and the strip are cut from the same frames.
//! Labels, tally and anything else drawn over the strip belong to the client,
//! which gets the tile rectangles from the strip-layout API.
//!
//! ```text
//! queue_i -> input_i -> videoconvert_i -> tee_i
//!   tee_i.src_0 -> strip compositor (tile i)            [inputs in the strip]
//!   tee_i.src_1 -> pgm_queue_i -> selector.sink_i
//! selector -> pgm_convert -> pgm_scale -> pgm_rate -> pgm_caps   => pgm_out
//! audio_queue_i -> convert -> resample -> 48 kHz stereo F32 -> audio_selector
//! audio_selector => audio_pgm_out                                [audio=true]
//! strip compositor -> strip_caps                                 => strip_out
//! ```
//!
//! Backend: the CPU `compositor` and `input-selector`. A GL backend is future work.

mod builder;
mod definition;
pub mod layout;

pub use builder::{
    program_of, set_program, Settings, StripSwitcherBuilder, ACTIVE_INPUT_PROPERTY,
    AUDIO_SELECTOR_ID, SELECTOR_ID,
};
pub use definition::get_blocks;

/// Block definition id.
pub const BLOCK_ID: &str = "builtin.strip_switcher";
