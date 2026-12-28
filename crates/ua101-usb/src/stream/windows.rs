//! Windows streaming engine on top of UsbDk isochronous URBs.
//!
//! WinUSB cannot express the UA-101's variable-size isochronous OUT packets
//! (`WinUsb_WriteIsochPipe` always sends `MaximumBytesPerInterval` per
//! interval), which the implicit-feedback stream needs at 44.1/88.2 kHz.
//! UsbDk accepts a per-packet length array, so this engine submits raw URBs
//! just like the Linux `usbfs` one.

#![allow(unsafe_code)]

use std::{
    collections::VecDeque,
    mem::ManuallyDrop,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use log::{debug, warn};
use ua101_protocol::{
    INTF_CAPTURE, INTF_PLAYBACK, STREAMING_ALT_SETTING,
    descriptors::StreamFormat,
    packets::{FrameClock, packets_per_second},
    pcm::{self, WireFormat},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentThread,
        GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
        WaitForMultipleObjects,
    },
};

use super::{Counters, PATCHBAY_OUTPUTS, Patchbay, StreamConfig};
use crate::{
    Error, Result, Ua101,
    windows::{Device, Transfer},
};

/// How long playback waits for the first capture packets before falling
/// back to the nominal rate.
const FEEDBACK_WARMUP: Duration = Duration::from_millis(200);

/// Frames of silence the patch bay keeps queued so that capture and
/// playback completions arriving in bursts do not starve it (~1 ms).
const THRU_CUSHION: usize = 48;
/// Above this many queued frames the oldest are dropped (~3 ms).
const THRU_MAX: usize = 144;

/// `WaitForMultipleObjects` accepts at most 64 handles; keep a spare so a
/// future control event can be added.
const MAX_SLOTS: usize = 63;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Capture,
    Playback,
}

struct Slot {
    transfer: Box<Transfer>,
    kind: Kind,
    in_flight: bool,
}

/// Registers the calling thread in MMCSS's "Pro Audio" class. Returns the
/// MMCSS handle when it succeeds, `None` to fall back to a plain thread
/// priority.
fn enter_pro_audio() -> Option<HANDLE> {
    let name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
    let mut task_index = 0u32;
    // SAFETY: `name` is NUL-terminated and `task_index` is a valid pointer.
    let handle = unsafe { AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut task_index) };
    (!handle.is_null()).then_some(handle)
}

pub(crate) struct Engine {
    device: Arc<Device>,
    slots: Vec<Slot>,
    playback: StreamFormat,
    capture: StreamFormat,
    play_wire: WireFormat,
    cap_wire: WireFormat,
    packets_per_urb: usize,
    play_max_frames: u32,
    clock: FrameClock,
    feedback: VecDeque<u32>,
    feedback_enabled: bool,
    feedback_cap: usize,
    /// Set once the application has queued playback data; silence sent
    /// before that is not an underrun.
    playback_primed: bool,
    cap_tx: rtrb::Producer<i32>,
    play_rx: rtrb::Consumer<i32>,
    stop: Arc<AtomicBool>,
    counters: Arc<Counters>,
    scratch: Vec<i32>,
    /// Playback packets are encoded here before being copied into the
    /// transfer that owns the URB buffer.
    encode: Vec<u8>,
    lengths: Vec<u64>,
    patchbay: Arc<Patchbay>,
    /// Captured frames waiting to be played through the patch bay.
    thru: VecDeque<i32>,
    thru_frame: Vec<i32>,
    /// Handles of in-flight transfers, rebuilt before every wait.
    /// Stored as integers so the engine stays `Send`.
    handles: Vec<usize>,
    tags: Vec<usize>,
}

impl Engine {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        device: &Ua101,
        playback: StreamFormat,
        capture: StreamFormat,
        config: &StreamConfig,
        cap_tx: rtrb::Producer<i32>,
        play_rx: rtrb::Consumer<i32>,
        stop: Arc<AtomicBool>,
        counters: Arc<Counters>,
    ) -> Result<Self> {
        let play_wire = WireFormat::from_subframe_size(playback.subframe_size)
            .ok_or(Error::UnsupportedSubframe(playback.subframe_size))?;
        let cap_wire = WireFormat::from_subframe_size(capture.subframe_size)
            .ok_or(Error::UnsupportedSubframe(capture.subframe_size))?;

        let usb = Arc::clone(device.windows_device());
        for intf in [INTF_PLAYBACK, INTF_CAPTURE] {
            usb.set_alt(intf, STREAMING_ALT_SETTING)?;
        }

        let high_speed = device.is_high_speed();
        let pps = packets_per_second(high_speed, playback.endpoint.interval);
        let clock = FrameClock::new(playback.sample_rate, pps);
        let play_max_frames = playback
            .max_frames_per_packet()
            .min(clock.max_packet_frames() + 1)
            .max(1);
        let packets_per_urb = config.packets_per_urb.clamp(1, 64);
        let urbs = config.urbs.clamp(2, MAX_SLOTS / 2);
        let feedback_enabled = capture.endpoint.interval == playback.endpoint.interval
            && capture.sample_rate == playback.sample_rate;

        let cap_packet_bytes = capture.endpoint.bytes_per_interval() as usize;
        let play_packet_bytes = play_max_frames as usize * playback.frame_bytes();
        let mut slots = Vec::with_capacity(urbs * 2);
        for _ in 0..urbs {
            slots.push(Slot {
                transfer: Box::new(Transfer::new(
                    capture.endpoint.address,
                    true,
                    cap_packet_bytes * packets_per_urb,
                    packets_per_urb,
                )?),
                kind: Kind::Capture,
                in_flight: false,
            });
        }
        for _ in 0..urbs {
            slots.push(Slot {
                transfer: Box::new(Transfer::new(
                    playback.endpoint.address,
                    false,
                    play_packet_bytes * packets_per_urb,
                    packets_per_urb,
                )?),
                kind: Kind::Playback,
                in_flight: false,
            });
        }

        debug!(
            "stream: {} Hz, {pps} packets/s, play {}ch x{}B (max {play_max_frames} frames/packet), \
             capture {}ch x{}B, feedback {feedback_enabled}",
            playback.sample_rate,
            playback.channels,
            playback.subframe_size,
            capture.channels,
            capture.subframe_size
        );

        let max_channels = playback.channels.max(capture.channels) as usize;
        Ok(Self {
            device: usb,
            slots,
            playback,
            capture,
            play_wire,
            cap_wire,
            packets_per_urb,
            play_max_frames,
            clock,
            feedback: VecDeque::with_capacity(urbs * packets_per_urb * 4),
            feedback_enabled,
            feedback_cap: urbs * packets_per_urb * 4,
            playback_primed: false,
            cap_tx,
            play_rx,
            stop,
            counters,
            scratch: vec![0; cap_packet_bytes.max(play_packet_bytes) * max_channels.max(1)],
            encode: vec![0; play_packet_bytes * packets_per_urb],
            lengths: vec![0; packets_per_urb],
            patchbay: config.patchbay.clone(),
            thru: VecDeque::with_capacity((THRU_MAX + 8) * capture.channels as usize),
            thru_frame: vec![0; capture.channels as usize],
            handles: Vec::with_capacity(MAX_SLOTS),
            tags: Vec::with_capacity(MAX_SLOTS),
        })
    }

    pub(crate) fn run(mut self) -> Result<()> {
        // SAFETY: GetCurrentThreadId has no preconditions.
        let tid = unsafe { GetCurrentThreadId() } as u64;
        self.counters
            .engine_tid
            .store(tid, std::sync::atomic::Ordering::Release);
        // USB isochronous URBs must be resubmitted within the 8 ms queue;
        // ask MMCSS for the "Pro Audio" class (like RealtimeKit on Linux).
        let mmcss = enter_pro_audio();
        if mmcss.is_none() {
            // SAFETY: the pseudo-handle refers to the calling thread.
            unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            }
        }
        let result = self.stream_loop();
        if let Err(e) = &result {
            warn!("stream stopped: {e}");
        }
        self.cancel_all();
        if let Some(handle) = mmcss {
            // SAFETY: `handle` came from AvSetMmThreadCharacteristicsW.
            unsafe { AvRevertMmThreadCharacteristics(handle) };
        }
        result
    }

    fn stream_loop(&mut self) -> Result<()> {
        for i in 0..self.slots.len() {
            if self.slots[i].kind == Kind::Capture {
                self.submit_capture(i)?;
            }
        }
        let started = Instant::now();
        let warmup_packets = self.packets_per_urb * 2;
        let mut playback_started = false;

        while !self.stop.load(Ordering::Acquire) {
            if !playback_started
                && (self.feedback.len() >= warmup_packets
                    || !self.feedback_enabled
                    || started.elapsed() >= FEEDBACK_WARMUP)
            {
                for i in 0..self.slots.len() {
                    if self.slots[i].kind == Kind::Playback {
                        self.submit_playback(i)?;
                    }
                }
                playback_started = true;
            }

            for tag in self.wait(50)? {
                self.complete(tag)?;
            }
        }
        Ok(())
    }

    /// Waits for one or more transfers to complete. Returns their slot
    /// indices (possibly empty on timeout).
    fn wait(&mut self, timeout_ms: u32) -> Result<Vec<usize>> {
        self.handles.clear();
        self.tags.clear();
        for (i, slot) in self.slots.iter().enumerate() {
            if slot.in_flight {
                self.handles.push(slot.transfer.event() as usize);
                self.tags.push(i);
            }
        }
        if self.handles.is_empty() {
            std::thread::sleep(Duration::from_millis(u64::from(timeout_ms)));
            return Ok(Vec::new());
        }
        let count = self.handles.len() as u32;
        let handles = self.handles.as_ptr().cast::<HANDLE>();
        // SAFETY: the handle array is valid for the duration of the call.
        let first = unsafe { WaitForMultipleObjects(count, handles, 0, timeout_ms) };
        if first == WAIT_TIMEOUT {
            return Ok(Vec::new());
        }
        if first == WAIT_FAILED {
            return Err(Error::Windows("WaitForMultipleObjects failed".into()));
        }
        let mut done = Vec::new();
        let mut result = first;
        while result != WAIT_TIMEOUT && result != WAIT_FAILED {
            let index = (result - WAIT_OBJECT_0) as usize;
            if index >= self.tags.len() {
                break;
            }
            done.push(self.tags[index]);
            // The events are auto-reset, so drain every completion that is
            // already pending without blocking again.
            // SAFETY: same live handles.
            result = unsafe { WaitForMultipleObjects(count, handles, 0, 0) };
        }
        Ok(done)
    }

    fn complete(&mut self, tag: usize) -> Result<()> {
        let kind = self.slots[tag].kind;
        {
            let slot = &mut self.slots[tag];
            slot.in_flight = false;
            slot.transfer.complete();
            let status = slot.transfer.status();
            if status != 0 {
                debug!("URB {tag} completed with status 0x{status:08x}");
            }
            let errors = (0..slot.transfer.packet_count())
                .filter(|&i| !slot.transfer.packet_ok(i))
                .count() as u64;
            if errors > 0 {
                self.counters
                    .packet_errors
                    .fetch_add(errors, Ordering::Relaxed);
            }
        }
        match kind {
            Kind::Capture => {
                self.consume_capture(tag);
                self.submit_capture(tag)
            }
            Kind::Playback => self.submit_playback(tag),
        }
    }

    fn consume_capture(&mut self, tag: usize) {
        let slot = &self.slots[tag];
        let frame_bytes = self.capture.frame_bytes();
        let channels = self.capture.channels as usize;
        let mut offset = 0usize;
        let mut total_frames = 0u64;
        let mut overruns = 0u64;
        let thru = self.patchbay.is_active() && channels > 0;
        if !thru {
            self.thru.clear();
        } else if self.thru.is_empty() {
            self.thru.resize(THRU_CUSHION * channels, 0);
        }
        for i in 0..slot.transfer.packet_count() {
            let start = offset;
            offset += slot.transfer.packet_size(i);
            let frames = if slot.transfer.packet_ok(i) && frame_bytes > 0 {
                slot.transfer.packet_actual_length(i) / frame_bytes
            } else {
                0
            };
            if self.feedback_enabled {
                if self.feedback.len() >= self.feedback_cap {
                    self.feedback.pop_front();
                }
                self.feedback.push_back(frames as u32);
            }
            if frames == 0 {
                continue;
            }
            let samples = frames * channels;
            let bytes = &slot.transfer.buffer()[start..start + frames * frame_bytes];
            let n = pcm::decode(self.cap_wire, bytes, &mut self.scratch[..samples]);
            if thru {
                self.thru.extend(&self.scratch[..n]);
                let excess = self.thru.len().saturating_sub(THRU_MAX * channels);
                self.thru.drain(..excess - excess % channels);
            }
            if self.cap_tx.slots() >= n {
                for &s in &self.scratch[..n] {
                    let _ = self.cap_tx.push(s);
                }
            } else {
                overruns += frames as u64;
            }
            total_frames += frames as u64;
        }
        self.counters
            .capture_frames
            .fetch_add(total_frames, Ordering::Relaxed);
        if overruns > 0 {
            self.counters
                .capture_overruns
                .fetch_add(overruns, Ordering::Relaxed);
        }
    }

    fn submit_capture(&mut self, tag: usize) -> Result<()> {
        let len = self.capture.endpoint.bytes_per_interval() as u64;
        self.lengths.fill(len);
        let slot = &mut self.slots[tag];
        slot.transfer.prepare(&self.lengths);
        self.device.submit(&mut slot.transfer)?;
        slot.in_flight = true;
        Ok(())
    }

    fn submit_playback(&mut self, tag: usize) -> Result<()> {
        let frame_bytes = self.playback.frame_bytes();
        let channels = self.playback.channels as usize;
        let mut offset = 0usize;
        let mut total_frames = 0u64;
        let mut underruns = 0u64;
        // Snapshot of the cables for this URB: output -> input + 1.
        let mut routes = [0u8; PATCHBAY_OUTPUTS];
        let cap_channels = self.capture.channels as usize;
        let thru = self.patchbay.is_active() && cap_channels > 0;
        if thru {
            for (o, r) in routes.iter_mut().enumerate().take(channels) {
                *r = self
                    .patchbay
                    .route(o)
                    .filter(|&i| i < cap_channels)
                    .map_or(0, |i| i as u8 + 1);
            }
        }
        for i in 0..self.packets_per_urb {
            let frames = self
                .feedback
                .pop_front()
                .unwrap_or_else(|| self.clock.next_packet())
                .min(self.play_max_frames) as usize;
            let samples = frames * channels;
            let available = self.play_rx.slots().min(samples);
            if available > 0 {
                self.playback_primed = true;
            }
            for (k, s) in self.scratch[..samples].iter_mut().enumerate() {
                *s = if k < available {
                    self.play_rx.pop().unwrap_or(0)
                } else {
                    0
                };
            }
            if self.playback_primed && available < samples && channels > 0 {
                underruns += ((samples - available) / channels) as u64;
            }
            if thru {
                self.play_through(&routes[..channels.min(PATCHBAY_OUTPUTS)], frames);
            }
            let bytes = frames * frame_bytes;
            pcm::encode(
                self.play_wire,
                &self.scratch[..samples],
                &mut self.encode[offset..offset + bytes],
            );
            self.lengths[i] = bytes as u64;
            offset += bytes;
            total_frames += frames as u64;
        }
        let slot = &mut self.slots[tag];
        slot.transfer.prepare(&self.lengths[..self.packets_per_urb]);
        slot.transfer.fill(&self.encode[..offset]);
        self.device.submit(&mut slot.transfer)?;
        slot.in_flight = true;
        self.counters
            .playback_frames
            .fetch_add(total_frames, Ordering::Relaxed);
        if underruns > 0 {
            self.counters
                .playback_underruns
                .fetch_add(underruns, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Replaces the cabled output channels of the first `frames` frames in
    /// `scratch` with captured input samples.
    fn play_through(&mut self, routes: &[u8], frames: usize) {
        let channels = self.playback.channels as usize;
        let cap_channels = self.thru_frame.len();
        for f in 0..frames {
            if self.thru.len() >= cap_channels {
                for s in &mut self.thru_frame {
                    *s = self.thru.pop_front().unwrap_or(0);
                }
            } else {
                self.thru_frame.fill(0);
            }
            let out = &mut self.scratch[f * channels..(f + 1) * channels];
            for (o, &r) in routes.iter().enumerate() {
                if r != 0 {
                    out[o] = self.thru_frame[r as usize - 1];
                }
            }
        }
    }

    /// Cancels every in-flight URB and waits for UsbDk to return it.
    fn cancel_all(&mut self) {
        if self.slots.iter().any(|s| s.in_flight) {
            self.device.abort(self.playback.endpoint.address);
            self.device.abort(self.capture.endpoint.address);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.slots.iter().any(|s| s.in_flight) && Instant::now() < deadline {
            let done = self.wait(50).unwrap_or_default();
            for tag in done {
                let slot = &mut self.slots[tag];
                slot.in_flight = false;
                slot.transfer.complete();
            }
        }
        // Never free memory UsbDk may still write to.
        for slot in std::mem::take(&mut self.slots) {
            if slot.in_flight {
                let _ = ManuallyDrop::new(slot);
            }
        }
        let _ = self.device.set_alt(INTF_PLAYBACK, 0);
        let _ = self.device.set_alt(INTF_CAPTURE, 0);
    }
}
