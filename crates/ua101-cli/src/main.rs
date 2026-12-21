//! `ua101`: command-line front end of the Rust UA-101 driver.

use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use ua101_usb::{
    MidiPort, StreamConfig, Ua101, list_devices,
    protocol::{
        descriptors::StreamFormat,
        mixer::{
            self, BLOCK_ADDRESS, BLOCK_SIZE, PATCH_BAY_GROUPS, PATCH_BAY_PAIRS, PATCH_BAY_SOURCES,
            patch_bay_source,
        },
        monitor::MonitorTarget,
        pcm::{S24_MAX, f32_to_s24, s16_to_s24},
    },
};

#[derive(Parser)]
#[command(
    name = "ua101",
    version,
    about = "Rust user-space driver for the Roland/EDIROL UA-101"
)]
struct Cli {
    /// Pick the N-th connected UA-101 (0-based).
    #[arg(long, global = true, default_value_t = 0)]
    device: usize,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List connected UA-101 units.
    List,
    /// Show descriptors and stream formats.
    Info {
        /// Also dump the raw configuration descriptor.
        #[arg(long)]
        raw: bool,
    },
    /// Switch direct (hardware) input monitoring. Experimental: the request
    /// encoding is inferred from Roland's ASIO driver and stalls the unit
    /// tested, so this usually fails.
    Monitor {
        state: OnOff,
        /// Input number (1-based). All inputs when omitted.
        #[arg(long)]
        input: Option<u16>,
    },
    /// Print incoming MIDI messages.
    MidiIn {
        /// Stop after this many seconds (runs until Ctrl-C when omitted).
        #[arg(long)]
        seconds: Option<f64>,
    },
    /// Send MIDI bytes given in hex, e.g. `90 3c 64`.
    MidiOut {
        #[arg(required = true)]
        bytes: Vec<String>,
    },
    /// Read device/mixer memory with a Roland RQ1 request on the control
    /// cable, e.g. `param-read "00 02 00 00" 16`.
    ParamRead {
        /// 4-byte address in hex.
        address: String,
        /// Number of bytes to read.
        #[arg(default_value_t = 1)]
        size: u32,
        /// Milliseconds to wait for replies.
        #[arg(long, default_value_t = 300)]
        timeout_ms: u64,
    },
    /// Write device/mixer memory with a Roland DT1 message. Experimental:
    /// the parameter map is still being documented.
    ParamWrite {
        /// 4-byte address in hex.
        address: String,
        /// Data bytes in hex.
        #[arg(required = true)]
        data: Vec<String>,
    },
    /// The unit's hardware patch bay: what each OUTPUT pair listens to.
    /// The byte layout is confirmed on hardware; the meaning of the source
    /// codes is inferred from the Windows control panel (see
    /// `docs/protocol.md`).
    PatchBay {
        #[command(subcommand)]
        action: PatchBayAction,
    },
    /// Record every input to a 24-bit WAV file.
    Record {
        output: PathBuf,
        #[arg(long, default_value_t = 10.0)]
        seconds: f64,
    },
    /// Play a WAV file (16/24/32-bit integer or 32-bit float).
    Play {
        input: PathBuf,
        /// First output the file's channel 1 goes to (1-based).
        #[arg(long, default_value_t = 1)]
        output: u8,
    },
    /// Play a sine test tone.
    Tone {
        #[arg(long, default_value_t = 440.0)]
        freq: f64,
        #[arg(long, default_value_t = 3.0)]
        seconds: f64,
        /// Level in dBFS.
        #[arg(long, default_value_t = -18.0, allow_negative_numbers = true)]
        level: f64,
        /// Output channel (1-based). All outputs when omitted.
        #[arg(long)]
        output: Option<u8>,
    },
    /// Install the UsbDk driver that gives this tool access to the UA-101 on
    /// Windows. Bundled in this executable (UsbDk is Apache-2.0, from
    /// https://github.com/daynix/UsbDk); Windows asks for administrator
    /// approval once.
    #[cfg(windows)]
    InstallDriver,
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

/// What to do with the unit's hardware patch bay: show the routing (`get`)
/// or route one output pair to a source (`set`).
#[derive(Subcommand)]
enum PatchBayAction {
    /// Show the routing of every output pair, read from the unit's mixer
    /// block (the observed RQ1 path).
    Get,
    /// Route one output pair to a source. The unit does not acknowledge
    /// writes, so the value is verified afterwards by reading the block
    /// back through the observed RQ1 path. The byte layout is confirmed
    /// on hardware; the meaning of the codes is inferred from the Windows
    /// control panel (see `docs/protocol.md`).
    Set {
        /// Group to write, 0–2.
        group: u8,
        /// Output pair within the group, 0–4: 1-2, 3-4, 5-6, 7-8, 9-10.
        pair: u8,
        /// Source code, 0–11; see the tables in `docs/protocol.md` for what
        /// each code routes.
        source: u8,
    },
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let cli = Cli::parse();
    match cli.command {
        Command::List => list(),
        Command::Info { raw } => info(&open(cli.device)?, raw),
        Command::Monitor { state, input } => monitor(&open(cli.device)?, state, input),
        Command::MidiIn { seconds } => midi_in(&open(cli.device)?, seconds),
        Command::MidiOut { bytes } => midi_out(&open(cli.device)?, &bytes),
        Command::ParamRead {
            address,
            size,
            timeout_ms,
        } => param_read(&open(cli.device)?, &address, size, timeout_ms),
        Command::ParamWrite { address, data } => param_write(&open(cli.device)?, &address, &data),
        Command::PatchBay { action } => patch_bay(&open(cli.device)?, action),
        Command::Record { output, seconds } => record(&open(cli.device)?, &output, seconds),
        Command::Play { input, output } => play(&open(cli.device)?, &input, output),
        Command::Tone {
            freq,
            seconds,
            level,
            output,
        } => tone(&open(cli.device)?, freq, seconds, level, output),
        #[cfg(windows)]
        Command::InstallDriver => install_driver(),
    }
}

fn open(index: usize) -> Result<Ua101> {
    let devices = list_devices()?;
    let Some(info) = devices.into_iter().nth(index) else {
        bail!("no UA-101 found (USB 0582:007d). Is it connected and powered?");
    };
    #[cfg(windows)]
    const HINT: &str = "cannot open the UA-101. Run `ua101 install-driver` once to install UsbDk";
    #[cfg(target_os = "linux")]
    const HINT: &str = "cannot open the UA-101. On Linux, install the udev rule \
                        (see packaging/linux/60-ua101.rules)";
    #[cfg(not(any(windows, target_os = "linux")))]
    const HINT: &str = "cannot open the UA-101";
    Ua101::open(info).context(HINT)
}

/// UsbDk 1.0.22 x64 installer, bundled so no download is needed. UsbDk is
/// licensed under Apache-2.0 (see `assets/UsbDk-NOTICE.txt`); the MSI is
/// redistributed unmodified from
/// <https://github.com/daynix/UsbDk/releases/tag/v1.00-22>.
#[cfg(windows)]
const USBDK_MSI: &[u8] = include_bytes!("../assets/UsbDk_1.0.22_x64.msi");

#[cfg(windows)]
fn usbdk_installed() -> bool {
    let exists = |var: &str, rel: &str| {
        std::env::var_os(var)
            .map(|dir| PathBuf::from(dir).join(rel).exists())
            .unwrap_or(false)
    };
    exists("ProgramFiles", r"UsbDk Runtime Library\UsbDkHelper.dll")
        || exists("SystemRoot", r"System32\UsbDkHelper.dll")
}

#[cfg(windows)]
fn install_driver() -> Result<()> {
    if usbdk_installed() {
        println!("UsbDk is already installed.");
        return Ok(());
    }
    let path = std::env::temp_dir().join("UsbDk_1.0.22_x64.msi");
    std::fs::write(&path, USBDK_MSI).context("cannot write the UsbDk installer to %TEMP%")?;
    println!("Installing UsbDk 1.0.22 (Apache-2.0, https://github.com/daynix/UsbDk).");
    println!("Windows asks for administrator approval once.");
    let status = std::process::Command::new("msiexec.exe")
        .arg("/i")
        .arg(&path)
        .arg("/qb")
        .status()
        .context("cannot start msiexec.exe")?;
    let _ = std::fs::remove_file(&path);
    match status.code() {
        Some(0) => {}
        // ERROR_SUCCESS_REBOOT_REQUIRED: the MSI installed fine.
        Some(3010) => println!("UsbDk installed; Windows asks for a reboot before it is active."),
        code => bail!("the UsbDk installer failed (msiexec exit code {code:?})"),
    }
    println!("UsbDk installed. Unplug and replug the UA-101, then run `ua101 list`.");
    Ok(())
}

fn list() -> Result<()> {
    let devices = list_devices()?;
    if devices.is_empty() {
        println!("no UA-101 connected");
    }
    for (i, d) in devices.iter().enumerate() {
        println!(
            "[{i}] {} {} serial {} speed {:?}",
            d.manufacturer_string().unwrap_or("Roland"),
            d.product_string().unwrap_or("UA-101"),
            d.serial_number().unwrap_or("?"),
            d.speed()
        );
    }
    Ok(())
}

fn print_format(name: &str, f: &Result<StreamFormat, impl std::fmt::Display>) {
    match f {
        Ok(f) => println!(
            "{name:9} interface {} alt {}: {} ch, {}-bit in {} bytes, {} Hz, endpoint 0x{:02x} \
             (max {} B/packet = {} frames, bInterval {})",
            f.interface,
            f.alt_setting,
            f.channels,
            f.bit_resolution,
            f.subframe_size,
            f.sample_rate,
            f.endpoint.address,
            f.endpoint.bytes_per_interval(),
            f.max_frames_per_packet(),
            f.endpoint.interval
        ),
        Err(e) => println!("{name:9} unavailable: {e}"),
    }
}

fn info(dev: &Ua101, raw: bool) -> Result<()> {
    let i = dev.info();
    println!(
        "{} {} (serial {}), bcdDevice {:04x}, speed {:?}",
        i.manufacturer_string().unwrap_or("Roland"),
        i.product_string().unwrap_or("UA-101"),
        i.serial_number().unwrap_or("?"),
        i.device_version(),
        dev.speed()
    );
    println!(
        "sample rate: {} Hz (set with the switch on the unit)",
        dev.sample_rate()
    );
    print_format("playback", &dev.playback_format());
    print_format("capture", &dev.capture_format());
    if raw {
        for (n, chunk) in dev.config_descriptor().chunks(16).enumerate() {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            println!("{:04x}: {}", n * 16, hex.join(" "));
        }
    }
    Ok(())
}

fn monitor(dev: &Ua101, state: OnOff, input: Option<u16>) -> Result<()> {
    let target = match input {
        None => MonitorTarget::All,
        Some(0) => bail!("inputs are numbered from 1"),
        Some(n) => MonitorTarget::Input(n - 1),
    };
    let on = matches!(state, OnOff::On);
    dev.set_direct_monitor(target, on)?;
    println!(
        "direct monitor {target:?} -> {}",
        if on { "on" } else { "off" }
    );
    Ok(())
}

fn midi_in(dev: &Ua101, seconds: Option<f64>) -> Result<()> {
    let mut port = dev.open_midi()?;
    let deadline = seconds.map(|s| Instant::now() + Duration::from_secs_f64(s));
    println!("listening for MIDI (Ctrl-C to quit)...");
    while deadline.is_none_or(|d| Instant::now() < d) {
        for p in port.receive_packets(Duration::from_millis(200))? {
            let (cable, data) = ua101_usb::protocol::midi::decode_packet(&p).unwrap_or((0, &[]));
            let hex: Vec<String> = data.iter().map(|b| format!("{b:02x}")).collect();
            println!("cable {cable}: {}", hex.join(" "));
        }
    }
    Ok(())
}

fn parse_hex(bytes: &[String]) -> Result<Vec<u8>> {
    bytes
        .iter()
        .flat_map(|s| s.split_whitespace())
        .map(|b| u8::from_str_radix(b.trim_start_matches("0x"), 16))
        .collect::<Result<Vec<u8>, _>>()
        .context("bytes must be hexadecimal, e.g. `90 3c 64`")
}

fn parse_address(s: &str) -> Result<[u8; 4]> {
    let v = parse_hex(&[s.to_string()])?;
    let a: [u8; 4] = v
        .try_into()
        .map_err(|_| anyhow::anyhow!("an address is 4 hex bytes, e.g. \"00 02 00 00\""))?;
    if a.iter().any(|&b| b > 0x7f) {
        bail!("address bytes are 7-bit (00-7f)");
    }
    Ok(a)
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn param_read(dev: &Ua101, address: &str, size: u32, timeout_ms: u64) -> Result<()> {
    let address = parse_address(address)?;
    let mut port = dev.open_midi()?;
    let replies = port.read_parameters(address, size, Duration::from_millis(timeout_ms))?;
    if replies.is_empty() {
        println!("no reply");
    }
    for (addr, data) in replies {
        println!("{}: {}", hex(&addr), hex(&data));
    }
    Ok(())
}

fn param_write(dev: &Ua101, address: &str, data: &[String]) -> Result<()> {
    let address = parse_address(address)?;
    let data = parse_hex(data)?;
    let mut port = dev.open_midi()?;
    port.write_parameters(address, &data)?;
    println!("wrote {} at {}", hex(&data), hex(&address));
    Ok(())
}

/// Reads the 256-byte mixer block over the control cable, picking the reply
/// that starts at `BLOCK_ADDRESS`. Fails when the unit does not answer with a
/// full block.
fn read_mixer_block(port: &mut MidiPort) -> Result<Vec<u8>> {
    let replies =
        port.read_parameters(BLOCK_ADDRESS, BLOCK_SIZE as u32, Duration::from_millis(500))?;
    for (addr, data) in replies {
        if addr == BLOCK_ADDRESS && data.len() >= BLOCK_SIZE {
            return Ok(data);
        }
    }
    bail!("the unit did not answer the mixer block request")
}

/// The unit's hardware patch bay, mirrored in the mixer block (bytes `07`–`15`).
/// `get` reads the block back through the observed RQ1 path; `set` sends the
/// sub-command 20 DT1 and verifies it by reading the block back. The byte
/// layout is confirmed on hardware (write + read-back round-trip); the
/// meaning of the source codes is inferred from the Windows control panel,
/// so `set` reports what the unit actually reads back instead of claiming
/// success.
fn patch_bay(dev: &Ua101, action: PatchBayAction) -> Result<()> {
    let mut port = dev.open_midi()?;
    match action {
        PatchBayAction::Get => {
            let block = read_mixer_block(&mut port)?;
            println!(
                "hardware patch bay (codes inferred from the control panel, see docs/protocol.md):"
            );
            for group in 0..PATCH_BAY_GROUPS as u8 {
                for pair in 0..PATCH_BAY_PAIRS as u8 {
                    let source = patch_bay_source(&block, group, pair)
                        .context("the mixer block is too small for the patch bay")?;
                    println!("  group {group}, pair {pair} -> source {source}");
                }
            }
        }
        PatchBayAction::Set {
            group,
            pair,
            source,
        } => {
            if group >= PATCH_BAY_GROUPS as u8 {
                bail!("group must be 0..={}", PATCH_BAY_GROUPS - 1);
            }
            if pair >= PATCH_BAY_PAIRS as u8 {
                bail!("pair must be 0..={}", PATCH_BAY_PAIRS - 1);
            }
            if source >= PATCH_BAY_SOURCES as u8 {
                bail!("source must be 0..={}", PATCH_BAY_SOURCES - 1);
            }
            port.send_control(&mixer::set_patch_bay(group, pair, source))?;
            // The unit does not acknowledge writes, so verify by reading the
            // block back. This is best effort: report what the unit reports.
            match read_mixer_block(&mut port) {
                Ok(block) => match patch_bay_source(&block, group, pair) {
                    Some(read) if read == source => println!(
                        "routed group {group}, pair {pair} to source {source} (confirmed by read-back)"
                    ),
                    Some(read) => println!(
                        "wrote source {source}, but the unit reads back {read}; the write did \
                         not take effect"
                    ),
                    None => println!("wrote source {source}, but no patch bay byte came back"),
                },
                Err(e) => println!("wrote source {source}, but the read-back failed: {e:#}"),
            }
        }
    }
    Ok(())
}

fn midi_out(dev: &Ua101, bytes: &[String]) -> Result<()> {
    let data = parse_hex(bytes)?;
    let mut port = dev.open_midi()?;
    port.send(&data, Duration::from_secs(1))?;
    println!("sent {} byte(s)", data.len());
    Ok(())
}

fn report(stats: ua101_usb::StreamStats) {
    println!(
        "captured {} frames, played {} frames, {} overrun, {} underrun, {} packet errors",
        stats.capture_frames,
        stats.playback_frames,
        stats.capture_overruns,
        stats.playback_underruns,
        stats.packet_errors
    );
}

fn record(dev: &Ua101, path: &PathBuf, seconds: f64) -> Result<()> {
    let mut stream = dev.start_stream(StreamConfig::default())?;
    let channels = stream.capture_format().channels as u16;
    let rate = stream.sample_rate();
    let spec = hound::WavSpec {
        channels,
        sample_rate: rate,
        bits_per_sample: 24,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    let wanted = (seconds * rate as f64) as u64 * channels as u64;
    let mut written = 0u64;
    println!(
        "recording {channels} channels at {rate} Hz to {}",
        path.display()
    );
    while written < wanted {
        if !stream.is_running() {
            break;
        }
        let rx = stream.capture();
        let n = rx.slots();
        if n == 0 {
            thread::sleep(Duration::from_millis(5));
            continue;
        }
        let chunk = rx.read_chunk(n.min((wanted - written) as usize))?;
        let (a, b) = chunk.as_slices();
        for &s in a.iter().chain(b) {
            writer.write_sample(s)?;
        }
        written += (a.len() + b.len()) as u64;
        chunk.commit_all();
    }
    writer.finalize()?;
    report(stream.stop()?);
    Ok(())
}

/// Pushes interleaved device frames produced by `fill` until it returns
/// `false`, then waits for the ring to drain.
fn play_frames(dev: &Ua101, mut fill: impl FnMut(&mut [i32]) -> bool) -> Result<()> {
    let mut stream = dev.start_stream(StreamConfig::default())?;
    let channels = stream.playback_format().channels as usize;
    let mut frame = vec![0i32; channels];
    let mut more = true;
    while more {
        if !stream.is_running() {
            break;
        }
        let tx = stream.playback();
        let room = tx.slots() / channels;
        if room == 0 {
            thread::sleep(Duration::from_millis(2));
            continue;
        }
        for _ in 0..room {
            frame.fill(0);
            if !fill(&mut frame) {
                more = false;
                break;
            }
            for &s in &frame {
                let _ = tx.push(s);
            }
        }
    }
    // Wait for the ring to drain, then for the in-flight URBs (~8 ms).
    let capacity = stream.playback().buffer().capacity();
    while stream.is_running() && stream.playback().slots() < capacity {
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(50));
    report(stream.stop()?);
    Ok(())
}

fn play(dev: &Ua101, path: &PathBuf, first_output: u8) -> Result<()> {
    let format = dev.playback_format()?;
    let mut reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    if spec.sample_rate != format.sample_rate {
        bail!(
            "{} is {} Hz but the UA-101 runs at {} Hz (set the rate switch on the unit)",
            path.display(),
            spec.sample_rate,
            format.sample_rate
        );
    }
    let offset = first_output.max(1) as usize - 1;
    let file_ch = spec.channels as usize;
    if offset + file_ch > format.channels as usize {
        bail!(
            "{file_ch} channel(s) starting at output {} exceed the {} outputs",
            first_output,
            format.channels
        );
    }
    let samples: Box<dyn Iterator<Item = i32>> = match (spec.sample_format, spec.bits_per_sample) {
        (hound::SampleFormat::Float, _) => Box::new(
            reader
                .samples::<f32>()
                .map(|s| f32_to_s24(s.unwrap_or(0.0))),
        ),
        (hound::SampleFormat::Int, 16) => {
            Box::new(reader.samples::<i16>().map(|s| s16_to_s24(s.unwrap_or(0))))
        }
        (hound::SampleFormat::Int, 24) => Box::new(reader.samples::<i32>().map(|s| s.unwrap_or(0))),
        (hound::SampleFormat::Int, 32) => {
            Box::new(reader.samples::<i32>().map(|s| s.unwrap_or(0) >> 8))
        }
        (_, bits) => bail!("unsupported WAV sample size: {bits} bits"),
    };
    let mut samples = samples.peekable();
    println!(
        "playing {} ({file_ch} ch) on outputs {}-{}",
        path.display(),
        offset + 1,
        offset + file_ch
    );
    play_frames(dev, |frame| {
        if samples.peek().is_none() {
            return false;
        }
        for c in 0..file_ch {
            frame[offset + c] = samples.next().unwrap_or(0);
        }
        true
    })
}

fn tone(dev: &Ua101, freq: f64, seconds: f64, level_db: f64, output: Option<u8>) -> Result<()> {
    let format = dev.playback_format()?;
    let rate = format.sample_rate as f64;
    let total = (seconds * rate) as u64;
    let amp = 10f64.powf(level_db / 20.0).min(1.0) * S24_MAX as f64;
    let target = match output {
        Some(0) => bail!("outputs are numbered from 1"),
        Some(n) if n > format.channels => bail!("the UA-101 has {} outputs", format.channels),
        Some(n) => Some(n as usize - 1),
        None => None,
    };
    println!("{freq} Hz at {level_db} dBFS for {seconds} s");
    let mut n = 0u64;
    play_frames(dev, |frame| {
        if n >= total {
            return false;
        }
        let s = (amp * (std::f64::consts::TAU * freq * n as f64 / rate).sin()) as i32;
        match target {
            Some(c) => frame[c] = s,
            None => frame.fill(s),
        }
        n += 1;
        true
    })
}
