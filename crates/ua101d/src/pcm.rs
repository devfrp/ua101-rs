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

/// Converts interleaved S32_LE frames from one channel count and sample rate
/// to another (linear interpolation, integer channel offset). Used by the
/// Windows input bridge to feed the UA-101 captured inputs into a WASAPI
/// render endpoint whose mix format differs in rate and/or channel count.
pub struct Resampler {
    in_channels: usize,
    out_channels: usize,
    channel_offset: usize,
    /// Input frames consumed per output frame.
    ratio: f64,
    /// Decoded input frames, interleaved at `in_channels`, in `-1.0..=1.0`.
    pending: Vec<f32>,
    /// Position of the next output frame in `pending`, in input frames.
    pos: f64,
}

impl Resampler {
    pub fn new(
        in_channels: usize,
        out_channels: usize,
        channel_offset: usize,
        in_rate: u32,
        out_rate: u32,
    ) -> Self {
        assert!(in_channels > 0 && out_channels > 0);
        assert!(in_rate > 0 && out_rate > 0);
        Self {
            in_channels,
            out_channels,
            channel_offset,
            ratio: f64::from(in_rate) / f64::from(out_rate),
            pending: Vec::new(),
            pos: 0.0,
        }
    }

    /// Converts the interleaved S32_LE input frames in `samples` (frame
    /// aligned) and replaces `out` with the interleaved f32 output frames that
    /// can be produced. Output channel `c` carries input channel
    /// `c + channel_offset`, or silence when out of range.
    pub fn process(&mut self, samples: &[i32], out: &mut Vec<f32>) {
        out.clear();
        self.pending.reserve(samples.len());
        for &s in samples {
            self.pending.push(s as f32 / 2_147_483_648.0);
        }
        loop {
            let avail = self.pending.len() / self.in_channels;
            let i0 = self.pos.floor() as usize;
            if i0 + 2 > avail {
                break;
            }
            let frac = (self.pos - i0 as f64) as f32;
            for c in 0..self.out_channels {
                let ic = c + self.channel_offset;
                let v = if ic < self.in_channels {
                    let a = self.pending[i0 * self.in_channels + ic];
                    let b = self.pending[(i0 + 1) * self.in_channels + ic];
                    a + (b - a) * frac
                } else {
                    0.0
                };
                out.push(v);
            }
            self.pos += self.ratio;
        }
        let drop_n = (self.pos.floor() as usize).min(self.pending.len() / self.in_channels);
        if drop_n > 0 {
            self.pending.drain(..drop_n * self.in_channels);
            self.pos -= drop_n as f64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    #[test]
    fn maps_channels_with_offset_and_silences_missing_ones() {
        let mut r = Resampler::new(4, 3, 2, 44_100, 44_100);
        // Two frames of 4 channels; same rate still needs a lookahead frame,
        // so feed two identical frames and one trailing frame is kept.
        let samples = [
            1, 2, 3, 4, // frame 0
            1, 2, 3, 4, // frame 1 (lookahead for output frame 0)
            1, 2, 3, 4, // frame 2 (lookahead for output frame 1)
        ];
        let mut out = Vec::new();
        r.process(&samples, &mut out);
        let expect = |s: i32| s as f32 / 2_147_483_648.0;
        assert_eq!(out.len(), 2 * 3);
        assert_eq!(&out[..3], &[expect(3), expect(4), 0.0]);
        assert_eq!(&out[3..], &[expect(3), expect(4), 0.0]);
    }

    #[test]
    fn interpolates_between_input_frames() {
        let mut r = Resampler::new(1, 1, 0, 48_000, 96_000);
        let big: i32 = 1 << 30; // 0.5
        let mut out = Vec::new();
        r.process(&[0, big], &mut out);
        // First output at 0.0; second at 0.5 input frames = 0.25.
        assert_eq!(out.len(), 2);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[1] - 0.25).abs() < 1e-6);
    }

    #[test]
    fn converts_between_rates_over_time() {
        let mut r = Resampler::new(1, 1, 0, 44_100, 48_000);
        let mut out = Vec::new();
        let mut total_out = 0usize;
        let frames_in = 44_100;
        let block = 256;
        let mut fed = 0;
        while fed < frames_in {
            let n = block.min(frames_in - fed);
            let samples = vec![1 << 30; n];
            r.process(&samples, &mut out);
            total_out += out.len();
            fed += n;
        }
        // One lookahead frame stays pending, so about one output sample less
        // than 48000 should have been produced.
        assert!(
            (47_990..=48_000).contains(&total_out),
            "produced {total_out} frames"
        );
        assert!(out.iter().all(|v| (*v - 0.5).abs() < 1e-6));
    }
}
