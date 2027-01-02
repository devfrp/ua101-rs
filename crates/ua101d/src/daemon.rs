//! The daemon: owns the UA-101 like Roland's kernel driver does, exposes its
//! audio through the `snd-aloop` loopback card (Linux) or WASAPI loopback of
//! a render endpoint (Windows), and serves the control channel.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use log::{error, info, warn};
use ua101_usb::{
    MidiPort, Patchbay, StreamConfig, Ua101, list_devices,
    protocol::{
        mixer::{self, MixerState},
        sysex,
    },
};

use crate::{
    bridge::{self, Levels, PumpConfig, PumpStats, SharedLevels},
    control::{self, Clients, PatchCommand, Request, State},
    pcm::Config,
};

#[cfg(target_os = "linux")]
use crate::{
    alsa::{self, Direction, Pcm},
    rtkit,
};

#[cfg(target_os = "windows")]
use crate::wasapi;

#[derive(Parser, Debug)]
#[command(
    name = "ua101d",
    version,
    about = "User-space driver daemon for the Roland/EDIROL UA-101"
)]
pub struct Args {
    /// ALSA id of the snd-aloop card that carries the audio
    /// (`modprobe snd-aloop id=UA101RS pcm_substreams=1`).
    #[cfg(target_os = "linux")]
    #[arg(long, default_value = "UA101RS")]
    card_id: String,
    /// Windows audio render endpoint whose audio is sent to the UA-101
    /// (friendly name or substring, e.g. "Speakers 01" for the ASIOVADPRO
    /// virtual cable). Default: the system default output.
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "NAME")]
    playback_device: Option<String>,
    /// Windows render endpoint that receives the UA-101 inputs (friendly name
    /// or substring), so applications can record them through a virtual
    /// cable. Omitted: the inputs are only metered in the panel.
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "NAME")]
    inputs_device: Option<String>,
    /// Windows: first UA-101 input channel (0-based) sent to --inputs-device.
    #[cfg(target_os = "windows")]
    #[arg(long, default_value_t = 0)]
    inputs_offset: usize,
    /// Windows: list the active WASAPI render and capture endpoints and exit.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    list_devices: bool,
    /// Windows: play a 440 Hz test tone into the selected endpoint for the
    /// given number of seconds and exit (checks the loopback path).
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "SECONDS")]
    test_tone: Option<u32>,
    /// Windows capture endpoint probed by --test-capture (friendly name or
    /// substring; default: system default capture endpoint).
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "NAME")]
    capture_device: Option<String>,
    /// Windows: capture the selected capture endpoint for the given number
    /// of seconds and print per-channel peak levels every 250 ms.
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "SECONDS")]
    test_capture: Option<u32>,
    /// With --test-capture: capture the selected render endpoint in loopback
    /// mode instead of a capture endpoint.
    #[cfg(target_os = "windows")]
    #[arg(long)]
    capture_loopback: bool,
    /// Frames per audio period.
    #[arg(long, default_value_t = 256)]
    period: u32,
    /// Periods per audio buffer.
    #[arg(long, default_value_t = 4)]
    periods: u32,
    /// Control socket (default: $XDG_RUNTIME_DIR/ua101d.sock) or Windows
    /// named pipe (default: \\.\pipe\ua101d).
    #[arg(long)]
    socket: Option<PathBuf>,
    /// Re-send the saved mixer settings when the unit connects. Off by
    /// default until every mixer address is confirmed on hardware: a wrong
    /// value would silence the monitor mix at every start.
    #[arg(long)]
    restore: bool,
}

static STOP: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "linux")]
extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int);
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
fn install_signal_handlers() {
    #[allow(unsafe_code)]
    unsafe extern "system" fn on_ctrl(_ctrl: u32) -> i32 {
        STOP.store(true, Ordering::SeqCst);
        1
    }
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

struct Shared {
    clients: Clients,
    requests: Receiver<Request>,
    state: State,
    state_path: PathBuf,
    levels: SharedLevels,
    info: String,
    /// Full monitor-mixer state, re-sent whenever the unit needs it.
    mixer: MixerState,
    /// Software patch bay, shared with the USB engine.
    patchbay: Arc<Patchbay>,
    /// Output channels of the running stream (10 on the UA-101).
    outputs: usize,
}

/// Requests the 256-byte mixer block and waits up to one second for it.
fn read_mixer_block(midi: &mut MidiPort) -> Option<Vec<u8>> {
    let request = sysex::rq1(mixer::BLOCK_ADDRESS, mixer::BLOCK_SIZE as u32);
    midi.send_control(&request).ok()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        for (a, d) in midi.receive_control(Duration::from_millis(50)).ok()? {
            if a == mixer::BLOCK_ADDRESS && d.len() >= mixer::BLOCK_SIZE {
                return Some(d);
            }
        }
    }
    None
}

/// SOFT CTRL status address reported by the unit (`00 01 00 05`).
const SOFT_CTRL: [u8; 4] = [0x00, 0x01, 0x00, 0x05];

/// Sends the whole mixer state and mirrors it for clients. Like the Windows
/// driver, this runs when the session starts and whenever the unit reports
/// that SOFT CTRL was switched on: the unit then takes its monitor mix from
/// the computer and starts silent.
fn push_mixer(midi: &mut MidiPort, shared: &mut Shared) -> usize {
    let mut sent = 0;
    let mut messages = Vec::new();
    shared.mixer.for_each_message(|m| messages.push(m));
    for m in messages {
        if midi.send_control(&m).is_ok() {
            sent += 1;
            if let Ok(d) = sysex::parse_dt1(m.as_bytes()) {
                shared.clients.broadcast(&format!(
                    "dt1 {} {}",
                    control::hex(&d.address),
                    control::hex(d.data)
                ));
                shared.state.insert(d.address, d.data.to_vec());
            }
        }
    }
    sent
}

impl Shared {
    fn hello(&self, id: u64) {
        self.clients.send_to(id, &self.info);
        for (a, d) in &self.state {
            self.clients
                .send_to(id, &format!("dt1 {} {}", control::hex(a), control::hex(d)));
        }
        self.clients
            .send_to(id, &control::patch_line(&self.patchbay, self.outputs));
    }

    fn patch(&mut self, cmd: PatchCommand) {
        let p = &self.patchbay;
        match cmd {
            PatchCommand::Enable(on) => p.set_enabled(on),
            PatchCommand::Clear => p.clear(),
            PatchCommand::Route(o, i) => {
                if o >= self.outputs || !p.set_route(o, i) {
                    self.clients.broadcast("err no such output");
                    return;
                }
            }
        }
        let line = control::patch_line(p, self.outputs);
        control::save_patch(&control::patch_path(), &line);
        self.clients.broadcast(&line);
    }

    fn set_info(&mut self, info: String) {
        self.info = info;
        self.clients.broadcast(&self.info);
    }
}

#[cfg(target_os = "windows")]
fn windows_utility(args: &Args) -> Result<()> {
    if args.list_devices {
        for entry in wasapi::list_devices()? {
            println!("{:<8} {:<42} {}", entry.flow, entry.name, entry.format);
        }
    }
    if let Some(seconds) = args.test_tone {
        wasapi::play_tone(args.playback_device.as_deref(), seconds)?;
    }
    if let Some(seconds) = args.test_capture {
        wasapi::probe_capture(
            args.capture_device.as_deref(),
            seconds,
            args.capture_loopback,
        )?;
    }
    Ok(())
}

pub fn run() -> Result<()> {
    let args = Args::parse();
    #[cfg(target_os = "windows")]
    if args.list_devices || args.test_tone.is_some() || args.test_capture.is_some() {
        return windows_utility(&args);
    }
    install_signal_handlers();

    let socket = args
        .socket
        .clone()
        .unwrap_or_else(ua101_usb::daemon_socket_path);
    let clients = Clients::default();
    let (tx, requests) = mpsc::channel();
    control::listen(&socket, clients.clone(), tx)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    info!("control socket: {}", socket.display());

    let state_path = control::state_path();
    let state = if args.restore {
        control::load_state(&state_path)
    } else {
        State::new()
    };
    let mut shared = Shared {
        clients,
        requests,
        state,
        state_path,
        levels: Arc::new(Mutex::new(Levels::default())),
        info: "info connected=0".into(),
        mixer: MixerState::initial(),
        patchbay: Arc::default(),
        outputs: 10,
    };
    if let Ok(line) = std::fs::read_to_string(control::patch_path()) {
        if control::apply_patch_line(&shared.patchbay, line.trim()) {
            info!("patch bay: {}", line.trim());
        }
    }
    // Saved settings (with --restore) override the initial mixer state.
    let saved: Vec<_> = shared.state.iter().map(|(a, d)| (*a, d.clone())).collect();
    for (a, d) in saved {
        shared.mixer.apply(a, &d);
    }

    let mut waiting_logged = false;
    while !STOP.load(Ordering::SeqCst) {
        if list_devices().map(|d| d.is_empty()).unwrap_or(true) {
            if !waiting_logged {
                info!("waiting for a UA-101…");
                waiting_logged = true;
            }
            idle(&mut shared, Duration::from_millis(500));
            continue;
        }
        waiting_logged = false;
        match session(&args, &mut shared) {
            Ok(()) => info!("session ended"),
            Err(e) => {
                error!("{e:#}");
                shared
                    .clients
                    .broadcast(&format!("err {}", format!("{e:#}").replace('\n', " ")));
                idle(&mut shared, Duration::from_secs(2));
            }
        }
        shared.set_info("info connected=0".into());
    }
    #[cfg(unix)]
    let _ = std::fs::remove_file(&socket);
    info!("stopped");
    Ok(())
}

/// Serves clients while no unit is connected.
fn idle(shared: &mut Shared, duration: Duration) {
    let end = Instant::now() + duration;
    while Instant::now() < end && !STOP.load(Ordering::SeqCst) {
        while let Ok(req) = shared.requests.try_recv() {
            match req {
                Request::Hello(id) => shared.hello(id),
                Request::Patch(c) => shared.patch(c),
                Request::Write(..) | Request::Read(..) => {
                    shared.clients.broadcast("err no UA-101 connected")
                }
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Gives the USB streaming thread real-time priority once it runs.
fn promote_engine(ctl: &ua101_usb::StreamControl) {
    #[cfg(target_os = "linux")]
    {
        for _ in 0..50 {
            if let Some(tid) = ctl.engine_thread_id() {
                rtkit::promote("ua101-stream", tid);
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        warn!("ua101-stream: thread id unknown, left at normal priority");
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = ctl;
        info!("ua101-stream: Windows stream thread raises itself to MMCSS Pro Audio");
    }
}

fn spawn_pump<F>(name: &str, f: F) -> Result<JoinHandle<std::io::Result<()>>>
where
    F: FnOnce() -> std::io::Result<()> + Send + 'static,
{
    let label = name.to_string();
    Ok(thread::Builder::new().name(name.into()).spawn(move || {
        #[cfg(target_os = "linux")]
        rtkit::promote(&label, rtkit::current_tid());
        #[cfg(target_os = "windows")]
        {
            let _ = &label;
            // The pumps wake every millisecond to keep the USB ring fed;
            // normal priority lets a busy system starve them past the ring
            // cushion.
            // SAFETY: the pseudo-handle refers to the calling thread.
            unsafe {
                windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
                );
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        let _ = label;
        f()
    })?)
}

fn session(args: &Args, shared: &mut Shared) -> Result<()> {
    #[cfg(target_os = "linux")]
    let card = alsa::find_card(&args.card_id).ok_or_else(|| {
        anyhow!(
            "no ALSA loopback card with id {:?}; load it with \
             `sudo modprobe snd-aloop id={} pcm_substreams=1`",
            args.card_id,
            args.card_id
        )
    })?;

    let dev = Ua101::open_first().context("cannot open the UA-101")?;
    let stream = dev
        .start_stream(StreamConfig {
            ring_frames: 16_384,
            patchbay: shared.patchbay.clone(),
            ..StreamConfig::default()
        })
        .context("cannot start USB streaming")?;
    let (ctl, cap_rx, play_tx) = stream.split();
    promote_engine(&ctl);
    let play = *ctl.playback_format();
    let capt = *ctl.capture_format();
    let rate = capt.sample_rate;
    shared.outputs = play.channels as usize;
    let mut midi = dev.open_midi().context("cannot open the control port")?;

    let pcm_cfg = |channels: u8| Config {
        channels: channels as u32,
        rate,
        period: args.period,
        periods: args.periods,
    };

    // Like the Windows driver: read the unit's mixer memory and adopt it.
    // Only a silent unit (fresh power-on with SOFT CTRL) gets our state.
    match read_mixer_block(&mut midi) {
        Some(block) => {
            let device = MixerState::from_block(&block);
            shared.clients.broadcast(&format!(
                "dt1 {} {}",
                control::hex(&mixer::BLOCK_ADDRESS),
                control::hex(&block)
            ));
            shared.state.insert(mixer::BLOCK_ADDRESS, block);
            match device {
                Some(d) if !d.is_silent() => {
                    info!("read the mixer state from the unit");
                    shared.mixer = d;
                }
                _ => {
                    let sent = push_mixer(&mut midi, shared);
                    info!("unit mixer was silent: sent the mixer state ({sent} parameters)");
                }
            }
        }
        None => {
            let sent = push_mixer(&mut midi, shared);
            info!("no mixer block from the unit: sent the mixer state ({sent} parameters)");
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let to_stats = Arc::new(PumpStats::default());
    let from_stats = Arc::new(PumpStats::default());

    #[cfg(target_os = "linux")]
    let (to_thread, from_thread) = {
        // Device 1 of the loopback card is ours; applications use device 0.
        let to_pcm = Pcm::open(card, 1, Direction::Capture, pcm_cfg(play.channels))
            .context("cannot open the loopback capture side")?;
        let from_pcm = Pcm::open(card, 1, Direction::Playback, pcm_cfg(capt.channels))
            .context("cannot open the loopback playback side")?;
        let period = to_pcm.config().period as usize;
        let to_thread = {
            let (stop, levels, stats) = (stop.clone(), shared.levels.clone(), to_stats.clone());
            spawn_pump("ua101d-to-device", move || {
                bridge::to_device(
                    to_pcm,
                    play_tx,
                    stop,
                    levels,
                    PumpConfig {
                        period,
                        target_periods: 4,
                        stats,
                    },
                )
            })?
        };
        let from_thread = {
            let (stop, levels, stats) = (stop.clone(), shared.levels.clone(), from_stats.clone());
            spawn_pump("ua101d-from-device", move || {
                bridge::from_device(
                    from_pcm,
                    cap_rx,
                    stop,
                    levels,
                    PumpConfig {
                        period,
                        target_periods: 4,
                        stats,
                    },
                )
            })?
        };
        (to_thread, from_thread)
    };

    #[cfg(target_os = "windows")]
    let (to_thread, from_thread) = {
        let period = pcm_cfg(play.channels).period.max(1) as usize;
        let (to_ready_tx, to_ready_rx) = mpsc::channel::<std::io::Result<()>>();
        let (from_ready_tx, from_ready_rx) = mpsc::channel::<std::io::Result<()>>();
        let to_thread = {
            let (stop, levels, stats) = (stop.clone(), shared.levels.clone(), to_stats.clone());
            let device = args.playback_device.clone();
            let cfg = pcm_cfg(play.channels);
            let ready = to_ready_tx;
            spawn_pump("ua101d-to-device", move || {
                // WASAPI is opened on this thread so the COM apartment and
                // its interface pointers stay on the thread that uses them.
                let source = match wasapi::Loopback::open(device.as_deref(), cfg) {
                    Ok(source) => {
                        let _ = ready.send(Ok(()));
                        source
                    }
                    Err(e) => {
                        let _ = ready.send(Err(std::io::Error::new(e.kind(), e.to_string())));
                        return Err(e);
                    }
                };
                bridge::to_device_polled(
                    source,
                    play_tx,
                    stop,
                    levels,
                    PumpConfig {
                        period,
                        target_periods: 4,
                        stats,
                    },
                )
            })?
        };
        let from_thread = {
            let (stop, levels, stats) = (stop.clone(), shared.levels.clone(), from_stats.clone());
            let cfg = pcm_cfg(capt.channels);
            let device = args.inputs_device.clone();
            let offset = args.inputs_offset;
            let ready = from_ready_tx;
            spawn_pump("ua101d-from-device", move || {
                let pump = PumpConfig {
                    period: cfg.period.max(1) as usize,
                    target_periods: 4,
                    stats,
                };
                if let Some(device) = device.as_deref() {
                    let renderer = match wasapi::Renderer::open(Some(device), cfg, offset) {
                        Ok(renderer) => {
                            let _ = ready.send(Ok(()));
                            renderer
                        }
                        Err(e) => {
                            let _ = ready.send(Err(std::io::Error::new(e.kind(), e.to_string())));
                            return Err(e);
                        }
                    };
                    bridge::from_device(renderer, cap_rx, stop, levels, pump)
                } else {
                    let _ = ready.send(Ok(()));
                    // Without a destination endpoint the captured frames are
                    // metered and dropped while pacing the pump.
                    let pcm = wasapi::Discard::new(cfg)?;
                    bridge::from_device_discard(pcm, cap_rx, stop, levels, pump)
                }
            })?
        };
        let wait = |rx: Receiver<std::io::Result<()>>, what: &str| -> Result<()> {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(anyhow!("cannot open the Windows {what} endpoint: {e}")),
                Err(_) => Err(anyhow!("Windows {what} endpoint did not open in time")),
            }
        };
        let opened = wait(to_ready_rx, "playback").and_then(|()| wait(from_ready_rx, "inputs"));
        if let Err(e) = opened {
            stop.store(true, Ordering::SeqCst);
            let _ = to_thread.join();
            let _ = from_thread.join();
            return Err(e);
        }
        (to_thread, from_thread)
    };

    #[cfg(target_os = "linux")]
    info!(
        "running: {rate} Hz, {} outputs, {} inputs, loopback card {card} ({})",
        play.channels, capt.channels, args.card_id
    );
    #[cfg(target_os = "windows")]
    info!(
        "running: {rate} Hz, {} outputs, {} inputs, Windows audio bridge",
        play.channels, capt.channels
    );
    shared.set_info(format!(
        "info rate={rate} inputs={} outputs={} connected=1",
        capt.channels, play.channels
    ));

    let mut last_levels = Instant::now();
    let mut glitches = Glitches::default();
    let mut last_glitch_check = Instant::now();
    let mut result = Ok(());
    while !STOP.load(Ordering::SeqCst) {
        if last_glitch_check.elapsed() >= Duration::from_secs(1) {
            last_glitch_check = Instant::now();
            let now = Glitches::read(&ctl.stats(), &to_stats, &from_stats);
            if let Some(report) = now.since(&glitches) {
                warn!("audio glitches in the last second: {report}");
            }
            if let Some(report) = now.drift_since(&glitches) {
                log::debug!("clock drift corrections in the last second: {report}");
            }
            glitches = now;
        }
        if !ctl.is_running() {
            result = Err(anyhow!("USB stream stopped (unit disconnected?)"));
            break;
        }
        if to_thread.is_finished() || from_thread.is_finished() {
            result = Err(anyhow!("loopback bridge stopped"));
            break;
        }
        match midi.receive_control(Duration::from_millis(20)) {
            Ok(msgs) => {
                let mut soft_ctrl_on = false;
                for (a, d) in msgs {
                    shared.clients.broadcast(&format!(
                        "dt1 {} {}",
                        control::hex(&a),
                        control::hex(&d)
                    ));
                    if a == SOFT_CTRL && d.first() == Some(&1) {
                        soft_ctrl_on = true;
                    }
                    if a == mixer::BLOCK_ADDRESS {
                        if let Some(m) = MixerState::from_block(&d) {
                            shared.mixer = m;
                        }
                    }
                    shared.state.insert(a, d);
                }
                if soft_ctrl_on {
                    let sent = push_mixer(&mut midi, shared);
                    info!("SOFT CTRL on: sent the mixer state ({sent} parameters)");
                }
            }
            Err(e) => {
                result = Err(anyhow!("control port: {e}"));
                break;
            }
        }
        while let Ok(req) = shared.requests.try_recv() {
            match req {
                Request::Hello(id) => shared.hello(id),
                Request::Patch(c) => shared.patch(c),
                Request::Read(a, size) => {
                    let m = sysex::rq1(a, size);
                    if let Err(e) = midi.send_control(&m) {
                        shared.clients.broadcast(&format!("err read failed: {e}"));
                    }
                }
                Request::Write(a, d) => match midi.write_parameters(a, &d) {
                    Ok(()) => {
                        shared.clients.broadcast(&format!(
                            "dt1 {} {}",
                            control::hex(&a),
                            control::hex(&d)
                        ));
                        let persist = control::is_persistent(&a);
                        shared.mixer.apply(a, &d);
                        shared.state.insert(a, d);
                        if persist {
                            control::save_state(&shared.state_path, &shared.state);
                        }
                    }
                    Err(e) => shared.clients.broadcast(&format!("err write failed: {e}")),
                },
            }
        }
        if last_levels.elapsed() >= Duration::from_millis(50) {
            last_levels = Instant::now();
            if !shared.clients.is_empty() {
                // Build the line and reset the peaks under the lock, then
                // broadcast outside it: a slow client must never hold up the
                // audio pumps that accumulate into `levels`.
                let line = if let Ok(mut l) = shared.levels.lock() {
                    let fmt = |v: &mut Vec<f32>| {
                        let s = v
                            .iter()
                            .map(|x| format!("{x:.4}"))
                            .collect::<Vec<_>>()
                            .join(",");
                        v.iter_mut().for_each(|x| *x = 0.0);
                        s
                    };
                    Some(format!(
                        "levels in {} out {}",
                        fmt(&mut l.inputs),
                        fmt(&mut l.outputs)
                    ))
                } else {
                    None
                };
                if let Some(line) = line {
                    shared.clients.broadcast(&line);
                }
            }
        }
    }

    stop.store(true, Ordering::SeqCst);
    for (name, t) in [("to-device", to_thread), ("from-device", from_thread)] {
        match t.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("{name} pump: {e}"),
            Err(_) => warn!("{name} pump panicked"),
        }
    }
    drop(midi);
    match ctl.stop() {
        Ok(stats) => info!(
            "USB: captured {} frames, played {} frames, {} packet errors",
            stats.capture_frames, stats.playback_frames, stats.packet_errors
        ),
        Err(e) => warn!("USB stream: {e}"),
    }
    result
}

/// Glitch counters of the whole audio path, to report what changed.
#[derive(Default, Clone, Copy, PartialEq)]
struct Glitches {
    usb_underruns: u64,
    usb_overruns: u64,
    usb_packet_errors: u64,
    to_xruns: u64,
    to_drops: u64,
    to_repeats: u64,
    from_xruns: u64,
    from_drops: u64,
    from_repeats: u64,
}

impl Glitches {
    fn read(usb: &ua101_usb::StreamStats, to: &PumpStats, from: &PumpStats) -> Self {
        let r = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
        Self {
            usb_underruns: usb.playback_underruns,
            usb_overruns: usb.capture_overruns,
            usb_packet_errors: usb.packet_errors,
            to_xruns: r(&to.xruns),
            to_drops: r(&to.drops),
            to_repeats: r(&to.repeats),
            from_xruns: r(&from.xruns),
            from_drops: r(&from.drops),
            from_repeats: r(&from.repeats),
        }
    }

    /// Audible glitches since `before` (xruns and USB errors), or `None`.
    fn since(&self, before: &Self) -> Option<String> {
        Self::report(&[
            (
                "USB playback underrun frames",
                self.usb_underruns,
                before.usb_underruns,
            ),
            (
                "USB capture overrun frames",
                self.usb_overruns,
                before.usb_overruns,
            ),
            (
                "USB packet errors",
                self.usb_packet_errors,
                before.usb_packet_errors,
            ),
            ("to-device xruns", self.to_xruns, before.to_xruns),
            ("from-device xruns", self.from_xruns, before.from_xruns),
        ])
    }

    /// Clock-drift corrections since `before`, or `None`. They are smooth
    /// (one period stretched by a frame) and expected a few times a second.
    fn drift_since(&self, before: &Self) -> Option<String> {
        Self::report(&[
            ("to-device drops", self.to_drops, before.to_drops),
            ("to-device repeats", self.to_repeats, before.to_repeats),
            ("from-device drops", self.from_drops, before.from_drops),
            (
                "from-device repeats",
                self.from_repeats,
                before.from_repeats,
            ),
        ])
    }

    fn report(fields: &[(&str, u64, u64)]) -> Option<String> {
        let parts: Vec<String> = fields
            .iter()
            .filter(|(_, now, then)| now != then)
            .map(|(name, now, then)| format!("{name} +{}", now.saturating_sub(*then)))
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

#[cfg(test)]
mod glitch_tests {
    use super::Glitches;

    #[test]
    fn reports_only_what_changed() {
        let before = Glitches::default();
        assert_eq!(before.since(&before), None);
        let now = Glitches {
            to_drops: 3,
            from_xruns: 1,
            usb_underruns: 12,
            ..before
        };
        assert_eq!(
            now.since(&before).as_deref(),
            Some("USB playback underrun frames +12, from-device xruns +1")
        );
        assert_eq!(
            now.drift_since(&before).as_deref(),
            Some("to-device drops +3")
        );
    }
}
