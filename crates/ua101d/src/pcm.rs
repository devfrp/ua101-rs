//! Common audio-endpoint types shared by the Linux ALSA and Windows WASAPI
//! backends. Samples are interleaved 32-bit little-endian integers, the
//! format the USB bridge moves.

use std::io;

/// Negotiated endpoint configuration.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub channels: u32,
    pub rate: u32,
    pub period: u32,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub periods: u32,
}

/// A blocking PCM endpoint the bridge pumps audio through.
pub trait PcmIo {
    fn config(&self) -> Config;

    /// Over/underruns recovered since the endpoint was opened.
    fn xruns(&self) -> u64;

    /// Writes interleaved frames (`samples.len()` must be a multiple of the
    /// channel count).
    fn write(&self, samples: &[i32]) -> io::Result<usize>;

    /// Reads interleaved frames into `samples`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn read(&self, samples: &mut [i32]) -> io::Result<usize>;

    /// Drops buffered audio and restarts the endpoint.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn prepare(&self) -> io::Result<()>;
}
