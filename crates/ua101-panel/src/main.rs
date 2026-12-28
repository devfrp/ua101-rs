//! UA-101 control panel, laid out like Roland's original one: monitor
//! mixer strips, a device panel with the unit's front-panel state, patch
//! bay and device memory dialogs.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(unix)]
mod daemon;
mod desk;
mod link;
mod meters;
mod patchbay;
mod theme;

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use eframe::egui::{self, RichText};
use link::{ControlLink, Event};
use meters::Meters;
use ua101_usb::{
    DeviceInfo, StreamConfig, Ua101, list_devices,
    protocol::{
        mixer::{self, Bus, FrontPanel, MemoryOp},
        pcm::S24_MAX,
        sysex,
    },
};

/// Fader range in dB. The bottom position means -inf (muted).
const FADER_MIN_DB: f32 = -60.0;
const FADER_MAX_DB: f32 = 6.0;
/// Device value for 0 dB: the level heard as normal on hardware.
const VOLUME_UNITY: f32 = mixer::VOLUME_UNITY as f32;

/// Converts a fader position in dB to the 24-bit device gain.
fn volume_raw(db: f32) -> u32 {
    if db <= FADER_MIN_DB {
        0
    } else {
        (VOLUME_UNITY * 10f32.powf(db / 20.0))
            .round()
            .clamp(0.0, mixer::VOLUME_MAX as f32) as u32
    }
}

/// Converts a 24-bit device gain to a fader position in dB.
fn volume_db(raw: u32) -> f32 {
    if raw == 0 {
        FADER_MIN_DB
    } else {
        (20.0 * (raw as f32 / VOLUME_UNITY).log10()).clamp(FADER_MIN_DB, FADER_MAX_DB)
    }
}

/// Pan control (-64 left … 0 centre … +63 right) to the 16-bit device value.
fn pan_raw(pan: i32) -> u16 {
    (mixer::PAN_CENTER as i32 + pan * 256).clamp(0, 0x7fff) as u16
}

fn pan_from_raw(raw: u16) -> i32 {
    ((raw as i32 - mixer::PAN_CENTER as i32) / 256).clamp(-64, 63)
}

fn format_db(db: f32) -> String {
    if db <= FADER_MIN_DB {
        "-∞".into()
    } else if db.abs() < 0.05 {
        "0.0".into()
    } else {
        format!("{db:+.1}")
    }
}
const LOG_LINES: usize = 200;

/// What to do when the unit is found but cannot be opened.
#[cfg(windows)]
const DRIVER_HINT: &str = "install UsbDk with `ua101 install-driver` (or reinstall UA-101 Panel)";
#[cfg(not(windows))]
const DRIVER_HINT: &str = "Linux: install the udev rule";

fn main() -> eframe::Result {
    env_logger::init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("UA-101 Control Panel")
            .with_inner_size([1320.0, 620.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "UA-101 Control Panel",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_theme(egui::Theme::Dark);
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(Panel::new(cc.egui_ctx.clone())))
        }),
    )
}

#[derive(Clone, Copy)]
struct Strip {
    /// Audible (not muted). For OUTPUT strips: sent to MONITOR OUT.
    on: bool,
    pan: i32,
    /// Fader position in dB (`FADER_MIN_DB` = -inf).
    volume_db: f32,
}

/// Local mirror of the mixer, indexed by [`Bus::index`]. The unit does not
/// report mixer values, so this starts from defaults.
struct Mixer {
    strips: [Vec<Strip>; 3],
    links: [Vec<bool>; 3],
}

/// Source codes the hardware patch bay offers per group, exactly as the
/// Windows control panel offers them (`docs/protocol.md`). The tables have
/// 11, 11 and 12 entries; group 0 and 1 do not offer source 0.
const HW_CHOICES: [&[u8]; mixer::PATCH_BAY_GROUPS] = [
    &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
    &[1, 7, 8, 9, 10, 11, 2, 3, 4, 5, 6],
    &[0, 1, 7, 8, 9, 10, 11, 2, 3, 4, 5, 6],
];

/// Label of a patch bay source code (inferred from the Windows control
/// panel; see `docs/protocol.md`).
fn source_label(code: u8) -> &'static str {
    match code {
        0 => "None",
        1 => "Monitor Mix",
        2..=6 => match code - 2 {
            0 => "WAVE OUT 1-2",
            1 => "WAVE OUT 3-4",
            2 => "WAVE OUT 5-6",
            3 => "WAVE OUT 7-8",
            _ => "WAVE OUT 9-10",
        },
        7..=11 => match code - 7 {
            0 => "INPUT 1-2",
            1 => "INPUT 3-4",
            2 => "INPUT 5-6",
            3 => "INPUT 7-8",
            _ => "INPUT 9-10",
        },
        _ => "?",
    }
}

/// Label of a patch bay output pair (0–4 = OUTPUT 1-2 … 9-10).
fn pair_label(pair: u8) -> &'static str {
    match pair {
        0 => "OUTPUT 1-2",
        1 => "OUTPUT 3-4",
        2 => "OUTPUT 5-6",
        3 => "OUTPUT 7-8",
        _ => "OUTPUT 9-10",
    }
}

impl Mixer {
    fn new() -> Self {
        // Same starting point as the daemon.
        let init = mixer::MixerState::initial();
        let mk = |b: Bus| -> Vec<Strip> {
            init.channels[b.index() as usize][..b.channels() as usize]
                .iter()
                .map(|c| Strip {
                    on: !c.mute,
                    pan: pan_from_raw(c.pan),
                    volume_db: volume_db(c.volume),
                })
                .collect()
        };
        let lk = |b: Bus| init.links[b.index() as usize][..b.channels() as usize / 2].to_vec();
        Self {
            strips: [mk(Bus::MonitorOut), mk(Bus::Input), mk(Bus::Output)],
            links: [lk(Bus::MonitorOut), lk(Bus::Input), lk(Bus::Output)],
        }
    }
}

struct Tone {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<String>,
    /// Capture and playback peak levels, updated by the tone thread.
    inputs: meters::Levels,
    outputs: meters::Levels,
}

impl Tone {
    fn input_level(&self, channel: usize) -> f32 {
        meters::read(&self.inputs, channel)
    }

    fn output_level(&self, channel: usize) -> f32 {
        meters::read(&self.outputs, channel)
    }
}

#[derive(Default)]
struct Dialogs {
    patch_bay: bool,
    memory: bool,
    reset: bool,
    about: bool,
    developer: bool,
    tone: bool,
}

struct Panel {
    ctx: egui::Context,
    devices: Vec<DeviceInfo>,
    selected: usize,
    device: Option<Arc<Ua101>>,
    link: Option<ControlLink>,
    meters: Option<Meters>,
    front: FrontPanel,
    mixer: Mixer,
    patchbay: patchbay::PatchbayUi,
    /// The unit's hardware patch bay sources, `[group][pair]`, from the last
    /// mixer block read from the unit; `None` until the first block reply.
    hw_block: Option<[[u8; mixer::PATCH_BAY_PAIRS]; mixer::PATCH_BAY_GROUPS]>,
    /// Source chosen in each group's dropdown, for the group's selected pair.
    hw_pick: [u8; mixer::PATCH_BAY_GROUPS],
    /// The patch bay cell the user selected: `(group, pair)`.
    hw_sel: Option<(u8, u8)>,
    /// A patch bay write awaiting read-back verification: `(group, pair, source)`.
    hw_verify: Option<(u8, u8, u8)>,
    dialogs: Dialogs,
    always_on_top: bool,
    status: String,
    log: VecDeque<String>,
    dev_address: String,
    dev_data: String,
    tone: Option<Tone>,
    tone_freq: f64,
    tone_db: f64,
    tone_output: usize,
    /// Connection to `ua101d`, when it runs. The panel then never takes
    /// the device itself.
    #[cfg(unix)]
    daemon: Option<daemon::DaemonLink>,
    daemon_connected: bool,
    daemon_rate: Option<u32>,
    levels_in: Vec<f32>,
    levels_out: Vec<f32>,
    /// Peak hold and clip light of each strip's meter.
    holds: Vec<desk::Hold>,
}

impl Panel {
    fn new(ctx: egui::Context) -> Self {
        let mut p = Self {
            ctx,
            devices: Vec::new(),
            selected: 0,
            device: None,
            link: None,
            meters: None,
            front: FrontPanel::default(),
            mixer: Mixer::new(),
            patchbay: patchbay::PatchbayUi::new(Bus::Output.channels() as usize),
            hw_block: None,
            hw_pick: [HW_CHOICES[0][0], HW_CHOICES[1][0], HW_CHOICES[2][0]],
            hw_sel: None,
            hw_verify: None,
            dialogs: Dialogs::default(),
            always_on_top: false,
            status: String::new(),
            log: VecDeque::new(),
            dev_address: "00 01 00 04".into(),
            dev_data: "01".into(),
            tone: None,
            tone_freq: 440.0,
            tone_db: -24.0,
            tone_output: 0,
            #[cfg(unix)]
            daemon: None,
            daemon_connected: false,
            daemon_rate: None,
            levels_in: Vec::new(),
            levels_out: Vec::new(),
            holds: Vec::new(),
        };
        p.detect();
        p
    }

    fn log(&mut self, line: String) {
        if self.log.len() >= LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }

    fn using_daemon(&self) -> bool {
        #[cfg(unix)]
        {
            self.daemon.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn detect(&mut self) {
        self.disconnect();
        self.device = None;
        #[cfg(unix)]
        {
            if self.daemon.is_none() {
                self.daemon = daemon::DaemonLink::connect(self.ctx.clone());
            }
            if self.daemon.is_some() {
                self.status = "Connected to ua101d: the card stays available to the system.".into();
                return;
            }
        }
        match list_devices() {
            Ok(d) => self.devices = d,
            Err(e) => {
                self.status = format!("USB error: {e}");
                return;
            }
        }
        self.selected = self.selected.min(self.devices.len().saturating_sub(1));
        let Some(info) = self.devices.get(self.selected).cloned() else {
            self.status = "No UA-101 connected".into();
            return;
        };
        match Ua101::open(info) {
            Ok(d) => {
                self.device = Some(Arc::new(d));
                self.status = "UA-101 found. Press CONNECT to control the mixer.".into();
            }
            Err(e) => self.status = format!("Cannot open the UA-101: {e} ({})", DRIVER_HINT),
        }
    }

    fn connect(&mut self) {
        let Some(dev) = &self.device else { return };
        match dev.open_midi() {
            Ok(port) => {
                self.link = Some(ControlLink::start(port, self.ctx.clone()));
                // The unit does not push its mixer state, so read the whole
                // block once: the strips and the hardware patch bay mirror
                // what the unit actually holds.
                self.request_block();
                self.status =
                    "Connected. Move a switch on the unit to refresh the device panel.".into();
            }
            Err(e) => self.status = format!("Cannot open the control port: {e} ({DRIVER_HINT})"),
        }
    }

    /// Asks the unit for the complete mixer block. The unit answers with one
    /// DT1 of at least [`mixer::BLOCK_SIZE`] bytes at [`mixer::BLOCK_ADDRESS`];
    /// `apply_state` mirrors it into the strips and the hardware patch bay.
    fn request_block(&mut self) {
        self.send(sysex::rq1(mixer::BLOCK_ADDRESS, mixer::BLOCK_SIZE as u32));
    }

    fn disconnect(&mut self) {
        self.stop_tone();
        if let Some(m) = self.meters.take() {
            let _ = m.stop();
        }
        self.link = None;
    }

    fn send(&mut self, msg: sysex::Message) {
        #[cfg(unix)]
        if let Some(d) = &mut self.daemon {
            if let Ok(dt) = sysex::parse_dt1(msg.as_bytes()) {
                self.log
                    .push_back(format!("TX {} = {}", hex(&dt.address), hex(dt.data)));
                if !d.write(dt.address, dt.data) {
                    self.status = "Lost the connection to ua101d".into();
                    self.daemon = None;
                }
            } else if let Some((addr, size)) = rq1_parts(msg.as_bytes()) {
                // Reads go over the socket's line protocol; the answer comes
                // back as a `dt1` line and lands in `apply_state`.
                self.log
                    .push_back(format!("TX rq1 {} {}", hex(&addr), size));
                if !d.command(&format!("rq1 {} {}", hex(&addr), size)) {
                    self.status = "Lost the connection to ua101d".into();
                    self.daemon = None;
                }
            }
            return;
        }
        match &self.link {
            Some(l) => l.send(msg),
            None => self.status = "Not connected: press CONNECT first.".into(),
        }
    }

    /// Sends a patch bay change to `ua101d`, which routes the audio.
    #[cfg_attr(not(unix), allow(unused_variables))]
    fn patch_command(&mut self, c: patchbay::PatchChange) {
        use patchbay::PatchChange;
        let line = match c {
            PatchChange::Enable(true) => "patch on".to_string(),
            PatchChange::Enable(false) => "patch off".to_string(),
            PatchChange::Clear => "patch clear".to_string(),
            PatchChange::Route(o, i) => format!("route {} {}", o + 1, i.map_or(0, |i| i + 1)),
        };
        self.log(format!("TX {line}"));
        #[cfg(unix)]
        if let Some(d) = &mut self.daemon
            && !d.command(&line)
        {
            self.status = "Lost the connection to ua101d".into();
            self.daemon = None;
        }
    }

    /// Updates the local mixer mirror from a parameter value.
    fn apply_state(&mut self, a: [u8; 4], d: &[u8]) {
        // Complete mixer block read from the unit.
        if a == mixer::BLOCK_ADDRESS {
            if let Some(m) = mixer::MixerState::from_block(d) {
                for bus in Bus::ALL {
                    let i = bus.index() as usize;
                    for (ch, st) in self.mixer.strips[i].iter_mut().enumerate() {
                        let c = m.channels[i][ch];
                        st.on = !c.mute;
                        st.pan = pan_from_raw(c.pan);
                        st.volume_db = volume_db(c.volume);
                    }
                    for (p, l) in self.mixer.links[i].iter_mut().enumerate() {
                        *l = m.links[i][p];
                    }
                }
            }
            // Mirror the hardware patch bay itself: the cells only change
            // when the unit reports a new value, never optimistically.
            if d.len() >= mixer::BLOCK_SIZE {
                let mut block = [[0u8; mixer::PATCH_BAY_PAIRS]; mixer::PATCH_BAY_GROUPS];
                for g in 0..mixer::PATCH_BAY_GROUPS as u8 {
                    for p in 0..mixer::PATCH_BAY_PAIRS as u8 {
                        block[g as usize][p as usize] =
                            mixer::patch_bay_source(d, g, p).unwrap_or(0);
                    }
                }
                self.hw_block = Some(block);
                // A pending write is verified against this read-back. The
                // unit does not acknowledge writes, so report what the unit
                // reads back instead of claiming success.
                if let Some((g, p, want)) = self.hw_verify.take() {
                    self.status = match mixer::patch_bay_source(d, g, p) {
                        Some(read) if read == want => format!(
                            "Patch bay group {g}, pair {p}: source {read} ({}): confirmed by read-back",
                            source_label(read)
                        ),
                        Some(read) => format!(
                            "Patch bay group {g}, pair {p}: wrote source {want} ({}), but the unit reads back {read} ({}); the write did not take effect",
                            source_label(want),
                            source_label(read)
                        ),
                        None => format!(
                            "Patch bay group {g}, pair {p}: wrote source {want} ({}), but no patch bay byte came back",
                            source_label(want)
                        ),
                    };
                }
            }
            return;
        }
        if a[0] != 0 || !(0x03..=0x05).contains(&a[1]) || d.is_empty() {
            return;
        }
        let bus = (a[1] - 0x03) as usize;
        let ch = a[2] as usize;
        match a[3] {
            mixer::slot::MUTE => {
                if let Some(s) = self.mixer.strips[bus].get_mut(ch) {
                    s.on = d[0] == 0;
                }
            }
            mixer::slot::LINK => {
                if let Some(l) = self.mixer.links[bus].get_mut(ch / 2) {
                    *l = d[0] != 0;
                }
            }
            mixer::slot::PAN if d.len() >= 4 => {
                if let Some(s) = self.mixer.strips[bus].get_mut(ch) {
                    s.pan = pan_from_raw(mixer::from_nibbles(&d[..4]) as u16);
                }
            }
            mixer::slot::VOLUME if d.len() >= 6 => {
                if let Some(s) = self.mixer.strips[bus].get_mut(ch) {
                    s.volume_db = volume_db(mixer::from_nibbles(&d[..6]));
                }
            }
            _ => {}
        }
    }

    #[cfg(unix)]
    fn poll_daemon(&mut self) {
        let mut events = Vec::new();
        if let Some(d) = &self.daemon {
            while let Ok(e) = d.events.try_recv() {
                events.push(e);
            }
        }
        for e in events {
            match e {
                daemon::DaemonEvent::Info { rate, connected } => {
                    self.daemon_connected = connected;
                    self.daemon_rate = rate;
                    self.status = if connected {
                        "ua101d: UA-101 running; the card is available to the system.".into()
                    } else {
                        "ua101d is running but no UA-101 is connected.".into()
                    };
                }
                daemon::DaemonEvent::Data(a, d) => {
                    self.log(format!("RX {} = {}", hex(&a), hex(&d)));
                    self.front.apply(a, &d);
                    self.apply_state(a, &d);
                }
                daemon::DaemonEvent::Levels { inputs, outputs } => {
                    let decay = |cur: &mut Vec<f32>, new: Vec<f32>| {
                        cur.resize(new.len(), 0.0);
                        for (c, n) in cur.iter_mut().zip(new) {
                            *c = n.max(*c * 0.8);
                        }
                    };
                    decay(&mut self.levels_in, inputs);
                    decay(&mut self.levels_out, outputs);
                }
                daemon::DaemonEvent::Patch { on, routes } => {
                    self.patchbay.set_state(on, &routes);
                }
                daemon::DaemonEvent::Error(e) => self.status = format!("ua101d: {e}"),
                daemon::DaemonEvent::Closed => {
                    self.daemon = None;
                    self.daemon_connected = false;
                    self.status = "ua101d stopped. Rescan to use the device directly.".into();
                }
            }
        }
    }

    fn poll_link(&mut self) {
        #[cfg(unix)]
        self.poll_daemon();
        let mut events = Vec::new();
        if let Some(l) = &self.link {
            while let Ok(e) = l.events.try_recv() {
                events.push(e);
            }
        }
        for e in events {
            match e {
                Event::Data(a, d) => {
                    self.log(format!("RX {} = {}", hex(&a), hex(&d)));
                    self.front.apply(a, &d);
                    self.apply_state(a, &d);
                }
                Event::Sent(m) => self.log(format!("TX {m:?}")),
                Event::Error(err) => {
                    self.status = format!("Connection lost: {err}");
                    self.link = None;
                }
            }
        }
        if self.link.as_ref().is_some_and(|l| !l.is_alive()) {
            self.link = None;
        }
    }

    fn toggle_meters(&mut self) {
        if let Some(m) = self.meters.take() {
            let err = m.stop();
            if !err.is_empty() {
                self.status = err;
            }
            return;
        }
        if self.tone.is_some() {
            self.status = "Stop the test tone before starting the SIGNAL meters.".into();
            return;
        }
        let Some(dev) = self.device.clone() else {
            return;
        };
        match Meters::start(&dev, self.ctx.clone()) {
            Ok(m) => self.meters = Some(m),
            Err(e) => self.status = format!("Cannot start the meters: {e}"),
        }
    }

    fn start_tone(&mut self) {
        let Some(dev) = self.device.clone() else {
            return;
        };
        if self.meters.is_some() {
            self.status = "Stop the SIGNAL meters before playing a tone.".into();
            return;
        }
        let mut stream = match dev.start_stream(StreamConfig::default()) {
            Ok(s) => s,
            Err(e) => {
                self.status = format!("Cannot start audio: {e}");
                return;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, freq, output) = (stop.clone(), self.tone_freq, self.tone_output);
        let amp = 10f64.powf(self.tone_db / 20.0).min(1.0) * S24_MAX as f64;
        let play_channels = stream.playback_format().channels as usize;
        let cap_channels = stream.capture_format().channels as usize;
        let inputs = meters::new_levels(cap_channels);
        let outputs = meters::new_levels(play_channels);
        let (in_lv, out_lv) = (inputs.clone(), outputs.clone());
        let ctx = self.ctx.clone();
        let thread = thread::spawn(move || {
            let channels = stream.playback_format().channels as usize;
            let rate = stream.sample_rate() as f64;
            let mut n = 0u64;
            let mut in_peaks = vec![0f32; cap_channels];
            let mut out_peaks = vec![0f32; play_channels];
            let mut last_levels = Instant::now();
            while !flag.load(Ordering::Relaxed) && stream.is_running() {
                // Drain the capture ring so it never overruns and meter the
                // inputs (including the monitor mix on channels 11-12).
                {
                    let rx = stream.capture();
                    let captured = rx.slots() / cap_channels * cap_channels;
                    if captured > 0
                        && let Ok(chunk) = rx.read_chunk(captured)
                    {
                        let (a, b) = chunk.as_slices();
                        for (i, &s) in a.iter().chain(b).enumerate() {
                            let v = s.unsigned_abs() as f32 / 8_388_608.0;
                            let c = i % cap_channels;
                            if v > in_peaks[c] {
                                in_peaks[c] = v;
                            }
                        }
                        chunk.commit_all();
                    }
                }
                let tx = stream.playback();
                let frames = tx.slots() / channels;
                if frames == 0 {
                    thread::sleep(Duration::from_millis(2));
                } else {
                    for _ in 0..frames {
                        let s =
                            (amp * (std::f64::consts::TAU * freq * n as f64 / rate).sin()) as i32;
                        let v = s.unsigned_abs() as f32 / 8_388_608.0;
                        for (c, peak) in out_peaks.iter_mut().enumerate() {
                            let on = output == 0 || output == c + 1;
                            let _ = tx.push(if on { s } else { 0 });
                            if on && v > *peak {
                                *peak = v;
                            }
                        }
                        n += 1;
                    }
                }
                if last_levels.elapsed() >= Duration::from_millis(30) {
                    meters::publish(&in_lv, &mut in_peaks);
                    meters::publish(&out_lv, &mut out_peaks);
                    ctx.request_repaint();
                    last_levels = Instant::now();
                }
            }
            in_peaks.fill(0.0);
            out_peaks.fill(0.0);
            meters::publish(&in_lv, &mut in_peaks);
            meters::publish(&out_lv, &mut out_peaks);
            match stream.stop() {
                Ok(st) => format!(
                    "Tone stopped: {} frames played, {} underrun frames, {} packet errors",
                    st.playback_frames, st.playback_underruns, st.packet_errors
                ),
                Err(e) => format!("Audio stopped: {e}"),
            }
        });
        self.tone = Some(Tone {
            stop,
            thread,
            inputs,
            outputs,
        });
    }

    fn stop_tone(&mut self) {
        if let Some(t) = self.tone.take() {
            t.stop.store(true, Ordering::Relaxed);
            self.status = t
                .thread
                .join()
                .unwrap_or_else(|_| "Audio thread crashed".into());
        }
    }

    // ----------------------------------------------------------------- UI

    /// Sends every OUTPUT (WAVE) strip to MONITOR OUT, or none of them.
    fn set_all_main(&mut self, on: bool) {
        let idx = Bus::Output.index() as usize;
        let mut sends = Vec::new();
        for (ch, st) in self.mixer.strips[idx].iter_mut().enumerate() {
            st.on = on;
            sends.push(mixer::set_mute(Bus::Output, ch as u8, !on));
        }
        self.status = if on {
            "All outputs are sent to MONITOR OUT.".into()
        } else {
            "No output is sent to MONITOR OUT.".into()
        };
        for m in sends {
            self.send(m);
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let mut sends = Vec::new();

        let mut open = self.dialogs.patch_bay;
        let mut patch_changes = Vec::new();
        egui::Window::new("PATCH BAY")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                let inputs = if self.levels_in.is_empty() {
                    12
                } else {
                    self.levels_in.len()
                };
                let available = self.using_daemon() && self.daemon_connected;
                patch_changes = self.patchbay.show(ui, inputs, &self.levels_in, available);

                // The unit's own hardware patch bay. Writes go out as a DT1
                // but the unit does not acknowledge them, so the panel reads
                // the block back and reports what the unit actually holds.
                // Source names are inferred from the Windows control panel;
                // see docs/protocol.md for the evidence levels.
                ui.separator();
                ui.heading("Hardware patch bay");
                ui.label(
                    RichText::new(
                        "The unit's own routing: one source per output pair. \
                         The unit does not acknowledge writes, so the panel \
                         reads the block back and reports the result. Source \
                         names are inferred from the control panel.",
                    )
                    .color(theme::TEXT_DIM),
                );

                let (group, pair) = self.hw_sel.unwrap_or((0, 0));
                let choices = HW_CHOICES[group as usize];
                let picked = self.hw_pick[group as usize];

                egui::Grid::new("hw_patch_bay")
                    .num_columns(2)
                    .spacing(egui::vec2(8.0, 6.0))
                    .show(ui, |ui| {
                        egui::ComboBox::from_label("Group")
                            .selected_text(format!("Group {group}"))
                            .show_ui(ui, |ui| {
                                for g in 0..mixer::PATCH_BAY_GROUPS as u8 {
                                    let selected = ui.selectable_value(
                                        &mut self.hw_sel,
                                        Some((g, pair)),
                                        format!("Group {g}"),
                                    );
                                    if selected.clicked() {
                                        self.hw_pick[g as usize] = HW_CHOICES[g as usize][0];
                                    }
                                }
                            });
                        ui.end_row();

                        egui::ComboBox::from_label("Pair")
                            .selected_text(pair_label(pair))
                            .show_ui(ui, |ui| {
                                for p in 0..mixer::PATCH_BAY_PAIRS as u8 {
                                    ui.selectable_value(
                                        &mut self.hw_sel,
                                        Some((group, p)),
                                        pair_label(p),
                                    );
                                }
                            });
                        ui.end_row();

                        ui.label("Source");
                        egui::ComboBox::from_id_salt("hw_source")
                            .selected_text(source_label(picked))
                            .show_ui(ui, |ui| {
                                for &code in choices {
                                    let selected = ui.selectable_value(
                                        &mut self.hw_pick[group as usize],
                                        code,
                                        source_label(code),
                                    );
                                    let _ = selected;
                                }
                            });
                        ui.end_row();
                    });

                match self.hw_block {
                    Some(b) => {
                        let current = b[group as usize][pair as usize];
                        ui.label(format!(
                            "Unit now reads: source {current} ({})",
                            source_label(current)
                        ));
                    }
                    None => {
                        ui.label(
                            RichText::new(
                                "No block read yet: connect the unit to see its current sources.",
                            )
                            .color(theme::TEXT_DIM),
                        );
                    }
                }

                if ui.button("Write source").clicked() {
                    sends.push(mixer::set_patch_bay(group, pair, picked));
                    sends.push(sysex::rq1(mixer::BLOCK_ADDRESS, mixer::BLOCK_SIZE as u32));
                    self.hw_verify = Some((group, pair, picked));
                    self.status =
                        "Writing the patch bay source; reading the block back to verify".into();
                }
            });
        for c in patch_changes {
            self.patch_command(c);
        }
        self.dialogs.patch_bay = open;

        let mut open = self.dialogs.memory;
        egui::Window::new("Memory of Device")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label("Experimental: addresses from the driver, effect not yet verified.");
                ui.horizontal(|ui| {
                    if ui.button("Load Memory of Device").clicked() {
                        sends.push(mixer::memory(MemoryOp::Load, 0));
                    }
                    if ui.button("Store Memory of Device").clicked() {
                        sends.push(mixer::memory(MemoryOp::Store, 0));
                    }
                });
            });
        self.dialogs.memory = open;

        let mut open = self.dialogs.reset;
        egui::Window::new("Reset Device")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label("Restore the device settings to the initial condition.");
                ui.label("Experimental: address from the driver, effect not yet verified.");
                if ui.button("Reset").clicked() {
                    sends.push(mixer::memory(MemoryOp::Reset, 0));
                    self.mixer = Mixer::new();
                }
            });
        self.dialogs.reset = open;

        let mut open = self.dialogs.about;
        egui::Window::new("About")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!("ua101-panel {}", env!("CARGO_PKG_VERSION")));
                ui.label("Rust user-space driver for the Roland/EDIROL UA-101.");
                if let Some(d) = &self.device {
                    ui.label(format!(
                        "Device: {} (bcdDevice {:04x})",
                        d.info().serial_number().unwrap_or("?"),
                        d.info().device_version()
                    ));
                }
            });
        self.dialogs.about = open;

        let mut open = self.dialogs.developer;
        egui::Window::new("SysEx console")
            .open(&mut open)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.label("Send a DT1 on the control cable (cable 1).");
                ui.horizontal(|ui| {
                    ui.label("Address");
                    ui.text_edit_singleline(&mut self.dev_address);
                    ui.label("Data");
                    ui.text_edit_singleline(&mut self.dev_data);
                });
                if ui.button("Send DT1").clicked() {
                    match (parse_hex(&self.dev_address), parse_hex(&self.dev_data)) {
                        (Some(a), Some(d)) if a.len() == 4 && !d.is_empty() => {
                            sends.push(sysex::dt1([a[0], a[1], a[2], a[3]], &d));
                        }
                        _ => self.status = "Address must be 4 hex bytes, data at least 1".into(),
                    }
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for l in &self.log {
                            ui.monospace(l);
                        }
                    });
            });
        self.dialogs.developer = open;

        let mut open = self.dialogs.tone;
        let mut toggle = false;
        egui::Window::new("Test tone")
            .open(&mut open)
            .resizable(false)
            .show(ctx, |ui| {
                if !cfg!(any(target_os = "linux", windows)) {
                    ui.label("Audio streaming is not available on this platform yet.");
                    return;
                }
                ui.add_enabled_ui(self.tone.is_none(), |ui| {
                    ui.add(
                        egui::Slider::new(&mut self.tone_freq, 20.0..=20_000.0)
                            .logarithmic(true)
                            .text("Hz"),
                    );
                    ui.add(egui::Slider::new(&mut self.tone_db, -60.0..=-6.0).text("dBFS"));
                    egui::ComboBox::from_label("Output")
                        .selected_text(if self.tone_output == 0 {
                            "All".to_string()
                        } else {
                            format!("OUTPUT {}", self.tone_output)
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.tone_output, 0, "All");
                            for o in 1..=10 {
                                ui.selectable_value(
                                    &mut self.tone_output,
                                    o,
                                    format!("OUTPUT {o}"),
                                );
                            }
                        });
                });
                if ui
                    .button(if self.tone.is_some() { "Stop" } else { "Play" })
                    .clicked()
                {
                    toggle = true;
                }
            });
        self.dialogs.tone = open;
        if toggle {
            if self.tone.is_some() {
                self.stop_tone();
            } else {
                self.start_tone();
            }
        }

        for m in sends {
            self.send(m);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_hex(s: &str) -> Option<Vec<u8>> {
    s.split_whitespace()
        .map(|b| {
            u8::from_str_radix(b.trim_start_matches("0x"), 16)
                .ok()
                .filter(|v| *v < 0x80)
        })
        .collect()
}

/// Splits an RQ1 read request into its address and size: the frame is the
/// usual Roland layout, with the four address bytes at `[6..10]` and the
/// size stored as four 7-bit bytes, most significant first (the inverse of
/// [`sysex::encode_7bit_u32`]). The panel only builds RQ1s itself, so this
/// does not re-verify the checksum.
#[cfg(unix)]
fn rq1_parts(msg: &[u8]) -> Option<([u8; 4], u32)> {
    if msg.len() != 16
        || msg[0] != 0xf0
        || msg[1] != sysex::ROLAND_ID
        || msg[2] != sysex::DEVICE_ID
        || msg[3] != sysex::MODEL_ID[0]
        || msg[4] != sysex::MODEL_ID[1]
        || msg[5] != sysex::CMD_RQ1
        || msg[15] != 0xf7
    {
        return None;
    }
    let addr = [msg[6], msg[7], msg[8], msg[9]];
    let size = ((msg[10] as u32) << 21)
        | ((msg[11] as u32) << 14)
        | ((msg[12] as u32) << 7)
        | msg[13] as u32;
    Some((addr, size))
}

impl eframe::App for Panel {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_link();
        let ctx = ui.ctx().clone();
        egui::Panel::bottom("status")
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(12, 4)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(&self.status)
                            .size(11.0)
                            .color(theme::TEXT_DIM),
                    );
                    if self.front.soft_ctrl == Some(false) {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.colored_label(
                                theme::YELLOW,
                                "SOFT CTRL is off: the unit ignores the monitor mixer",
                            );
                        });
                    }
                });
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| self.desk(ui));
        self.dialogs(&ctx);
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.disconnect();
    }
}
