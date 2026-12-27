//! System playback only. Each audio worker owns and drops its device on its own
//! thread. One packet always contains 20 ms of interleaved stereo PCM16.
const SAMPLES: usize = 960 * 2;

#[cfg(target_os = "linux")]
mod pulse;
#[cfg(target_os = "linux")]
pub use pulse::{Player, Recorder};

#[cfg(target_os = "windows")]
mod wasapi;
#[cfg(target_os = "windows")]
pub use wasapi::{Player, Recorder};
