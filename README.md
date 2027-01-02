# ua101-rs

A **cross-platform Rust driver** for the **Roland / EDIROL UA-101** USB
audio interface. Roland no longer ships up-to-date drivers for it.

It runs entirely in user space and contains no C code. The protocol was
reconstructed by static analysis of Roland's original Windows driver, then
checked against the descriptors of a real unit. See [`docs/protocol.md`](docs/protocol.md).

Website: <https://devfrp.github.io/ua101-rs/> (source in `site/`).

![The ua101-panel console](docs/img/panel.png)

## Status

| Feature                          | Linux | macOS | Windows |
|----------------------------------|:-----:|:-----:|:-------:|
| Detection, descriptors           | ✅    | ✅    | ✅ (UsbDk) |
| Direct monitoring (experimental) | 🚧    | 🚧    | 🚧      |
| MIDI in/out                      | ✅    | ✅    | ✅      |
| Audio, 10 outputs / 12 inputs    | ✅ (usbfs) | 🚧 IOKit isoch | ✅ (UsbDk) |
| System audio device (`ua101d` driver daemon) | ✅ PipeWire/ALSA, 10 out / 12 in | 🚧 | 🧪 WASAPI bridge to existing endpoints (source builds) |
| Mixer / device panel (Roland SysEx)           | ✅ (addresses partly inferred) | ✅ | ✅ |
| Level meters (inputs, outputs, MONITOR OUT)   | ✅ (`ua101d`) | 🚧 | ✅ (panel, `ua101d`) |
| Real-time audio threads (RealtimeKit / MMCSS) | ✅ | – | ✅ (Pro Audio) |
| Patch bay with virtual cables (`ua101d`)      | 🧪 | 🚧 | 🚧 |

✅ implemented · 🧪 implemented, not yet verified on hardware · 🚧 to do. On Linux, playback and 12-channel recording
through `ua101d` and PipeWire have been verified on a real unit at 44.1 kHz
(bit-exact levels), with no glitch under CPU load since v0.2.0. On Windows,
playback and 12-channel recording were verified on the same unit at
44.1 kHz through UsbDk. Direct monitoring is not available yet: the request
inferred from Roland's driver stalls the unit (see *Direct monitoring* in
`docs/protocol.md`). The other rate positions and some mixer addresses
(SOLO, the unit's own patch bay) are still to be verified (see *Open
questions* in `docs/protocol.md`).

## Installation

### Linux (any distribution)

```sh
curl -fsSL https://raw.githubusercontent.com/devfrp/ua101-rs/main/packaging/linux/install.sh | sh
```

The script:

- detects the architecture (x86_64, aarch64) and the libc (glibc or musl);
- installs the panel's runtime libraries with the distribution's package
  manager (apt, dnf, pacman, zypper, xbps);
- checks the archive's SHA-256;
- installs `ua101`, `ua101-panel`, the `ua101d` daemon with its user
  service, the `snd-aloop` settings and a udev rule that gives access to
  the card without root.

Options: `sh -s -- --cli-only`, `--no-deps`, `--version vX.Y.Z`, `--no-daemon`,
`--prefix ~/.local`, `--blacklist-kernel` (stops the in-kernel `snd-ua101`
driver from claiming the card), `--uninstall`.

> Linux already includes a kernel driver (`snd-ua101`). `ua101` detaches it
> from the interfaces it uses and reattaches it on exit.

### Windows

Download **`ua101-setup-windows-x86_64.exe`** from the
[releases](https://github.com/devfrp/ua101-rs/releases/latest) and run it,
with the UA-101 plugged in and switched on. It asks for administrator
rights once, installs the panel and the command-line tool, and installs
the bundled **UsbDk** driver that gives them access to the unit (nothing
is downloaded).

Without the installer: download `ua101-windows-x86_64.exe` and run
`ua101-windows-x86_64.exe install-driver` once. Details in
[`packaging/windows/README.md`](packaging/windows/README.md).

### macOS

Download `ua101-macos-universal.dmg` (Intel + Apple Silicon) and drag
**UA-101 Panel** into *Applications*. The app is not notarized, so the first
time, right-click it and choose *Open*, or run
`xattr -dr com.apple.quarantine "/Applications/UA-101 Panel.app"`.

For a driver validated on Apple silicon Macs (M1 and later), see
[delta90h/ua101-mac](https://github.com/delta90h/ua101-mac). Thanks to
@delta90h for it.

## The control panel

`ua101-panel` shows the unit's two monitor mixers as one console that
scales with the window:

- the header bar: sample rate, the CLOCK and DIRECT MONITOR state reported
  by the unit, the connection status, and the PATCH BAY, MEMORY and DEVICE
  buttons (DEVICE holds the test tone, the device list, the SysEx console
  and the other settings);
- one card per section, INPUT MONITOR (blue), OUTPUT MONITOR (orange) and
  MONITOR OUT (green). Each strip has MUTE, SOLO (not yet available: its
  address is unknown), a pan bar, a fader from −∞ to +6 dB with its value
  below, and an LED meter. A round button between two strips links the
  pair;
- ALL TO MAIN and NONE send every output to MONITOR OUT, or none.

Faders and pan respond to drag, the mouse wheel and a double click
(0 dB, centre). With `ua101d` running, the input and output meters show
what goes through the daemon, and MONITOR OUT shows the unit's monitor mix,
which it returns on capture channels 11–12.

## The driver daemon (Linux)

`ua101d` plays the role of Roland's Windows driver. It owns the unit, runs
the audio streams, keeps the mixer state (saved to disk; re-sent when the
unit is plugged in only with `--restore`, since some mixer addresses are
still unconfirmed), and gives the panel a control channel. Applications reach the
card through the `snd-aloop` loopback card `UA101RS`:

- **device 0** of `UA101RS` is the UA-101 for applications and
  PipeWire/JACK: 10 outputs, 12 inputs (shown as "UA-101" in PipeWire);
- device 1 is reserved for the daemon.

The WirePlumber rule `packaging/linux/51-ua101.conf` (installed by the
installer) selects the pro-audio profile with the right channel counts and
hides the daemon's device; the loopback refuses any other format.

The installer sets everything up. By hand:

```sh
sudo modprobe snd-aloop id=UA101RS pcm_substreams=1
ua101d                        # or: systemctl --user enable --now ua101d
```

While `ua101d` runs, `ua101-panel` connects to it automatically (status
`UA101D` in the master section) and the card stays available to the system.
The control socket is `$XDG_RUNTIME_DIR/ua101d.sock`; its line protocol is
documented in `crates/ua101d/src/control.rs`.

`ua101d` asks RealtimeKit (`rtkit-daemon`, the service PipeWire uses) for
real-time priority on its audio threads. Without it, audio crackles as soon
as the CPU is busy. The log says `real-time priority 20 (SCHED_RR)` for each
thread when it works, and reports any glitch (xrun, USB error) once a
second (`audio glitches in the last second: …`):

```sh
journalctl --user -u ua101d -f
```

The loopback card runs on the system clock and the UA-101 on its own, so
the two drift apart slowly (about 50 ppm on the unit tested). `ua101d`
follows the drift on an average over one second and corrects it by
stretching a single period by one frame, which cannot be heard. These
corrections are logged at debug level (`RUST_LOG=debug`).

### Patch bay

*Device › PATCH BAY…* in the panel opens a patch bay with virtual cables.
To route an input to an output, drag from an INPUT jack to an OUTPUT jack.
Each cable carries one channel. One input can feed several outputs. To
unplug a cable, or move it to another output, drag its output end. An output
with a cable plays its input instead of the computer's audio. Outputs
without a cable are not affected. While the patch bay is OFF it does
nothing, so it is never in the way.

The routing runs in `ua101d`'s USB engine, which keeps about 8 ms of
playback queued. It is saved in `~/.local/state/ua101d/patchbay.txt`.
Scripts can also use it through the socket: `route OUT IN`, `patch on|off|clear`.
This patch bay is software only. The unit's own patch bay (sub-command 20)
is routed per channel pair; the CLI reads and writes it with
`ua101 patch-bay get` / `ua101 patch-bay set group pair source`. The
byte layout is confirmed on hardware (write and read-back round-trip);
the meaning of the source codes is still inferred from the control panel.

## The driver daemon on Windows (experimental)

From a source build, `ua101d` also runs on Windows. It owns the unit through
UsbDk, serves the same control channel on the named pipe `\\.\pipe\ua101d`,
and `ua101-panel` connects to it automatically (status `UA101D`).

Applications → UA-101: the daemon captures one render endpoint in shared-mode
WASAPI loopback and sends it to the UA-101 outputs. Choose it with
`--playback-device NAME` (friendly name or substring; omitted selects the
system default render endpoint).

UA-101 → applications: `--inputs-device NAME` selects a render endpoint to
which the daemon plays the captured UA-101 inputs (resampled to the endpoint
mix format; `--inputs-offset N` selects the first UA-101 input channel,
0-based, default 0). Without `--inputs-device` the inputs are only metered in
the panel. Rendering into a render endpoint was verified through WASAPI
loopback at 44.1 kHz and 48 kHz; it does not by itself create a capture
endpoint that ordinary recording applications can select. That needs a
loopback virtual audio driver of our own, which is not available yet (a
kernel-mode driver requires signing / test signing), so `ua101d.exe` is not
yet included in the installer either.

```sh
ua101d --playback-device "Speakers 01" --inputs-device "Speakers 02" --inputs-offset 8
```

`ua101d --list-devices` lists the active render and capture endpoints with
their mix formats. Diagnostic modes: `--test-tone 5` plays a 440 Hz tone into
the `--playback-device` endpoint, and `--test-capture 5 --capture-device NAME
[--capture-loopback]` prints per-channel peak levels every 250 ms (from a
capture endpoint, or from a render endpoint in loopback mode). While the
daemon runs, UsbDk detaches the unit from Roland's driver, so the UA-101
endpoints it exposed disappear from Windows for that time.

## Usage

```sh
ua101 list                          # connected units
ua101 info --raw                    # formats, endpoints, raw descriptor
ua101 monitor on --input 1          # direct monitoring of input 1
ua101 patch-bay get                 # the unit's hardware patch bay
ua101 patch-bay set 0 0 2           # route group 0, pair 0 to source 2
ua101 midi-in --seconds 30          # print incoming MIDI
ua101 midi-out 90 3c 64             # send a Note On
ua101 tone --output 1 --freq 1000   # test tone
ua101 play file.wav --output 3      # play on outputs 3 and up
ua101 record take.wav --seconds 60  # record all 12 inputs
```

The sample rate is set with the switch on the unit. The driver reads it
from the descriptors.

## Building from source

```sh
cargo build --release              # whole workspace
cargo test --workspace             # tests (no hardware needed)
cargo run -p ua101-cli -- info     # CLI
cargo run -p ua101-panel           # graphical panel
```

Requires Rust 1.85 or later (1.87 for `ua101d`, 1.95 for the panel). On Linux, building the
panel needs the `libxkbcommon`, `wayland`, `libGL` and `libX11` development
headers.

## Architecture

```
crates/
  ua101-protocol   no_std, no dependencies: descriptors, sample format,
                   packet sizing, vendor request, USB-MIDI
  ua101-usb        driver: control, bulk and one isochronous backend per OS
                   (Linux: usbfs, Windows: UsbDk), full-duplex engine with
                   ring buffers
  ua101-cli        `ua101` binary (embeds the UsbDk installer on Windows)
  ua101-panel      `ua101-panel` binary (egui): the console, patch bay and
                   dialogs
  ua101d           driver daemon: audio bridge to snd-aloop (pure-Rust ALSA
                   ioctls) on Linux or WASAPI loopback on Windows, with
                   clock-drift correction, real-time threads (RealtimeKit /
                   MMCSS), MIDI/mixer control, state mirror, control socket
                   or named pipe
packaging/         Linux installer, udev rule, macOS bundle, Windows installer
docs/protocol.md   USB protocol and evidence
```

## Releasing

```sh
git tag -a v0.2.0 -m v0.2.0 && git push origin v0.2.0
```

The `release.yml` workflow builds Linux (x86_64, aarch64, musl), Windows
(`.exe`) and macOS (universal `.app` in a `.dmg`), then publishes the
files and `SHA256SUMS` in the GitHub release. A tag with a suffix, such as
`v0.3.0-beta`, is published as a pre-release, so the installer's default
stays on the latest stable release.


## Code signing policy

Windows releases are signed so that Windows (SmartScreen, Smart App
Control) does not block them. Free code signing provided by
[SignPath.io](https://about.signpath.io), certificate by
[SignPath Foundation](https://signpath.org).

- Every signed file is built by the `release.yml` workflow from the tagged
  source in this repository; nothing built elsewhere is signed.
- Committers and reviewers: [devfrp](https://github.com/devfrp).
- Approvers: [devfrp](https://github.com/devfrp).
- Privacy: these programs send no information to any other networked
  system. They only talk to the UA-101 over USB.

Until signing is enabled (the `SIGNPATH_API_TOKEN` secret), releases are
unsigned. The SignPath artifact configurations are in
`packaging/windows/signpath/`.

## Legal

This project is an independent reimplementation made for interoperability.
It neither contains nor redistributes any Roland files: the original driver
packages are excluded from the repository. On Windows it bundles the
unmodified UsbDk installer (Apache-2.0, see
`crates/ua101-cli/assets/UsbDk-NOTICE.txt`). "Roland", "EDIROL" and "UA-101"
are trademarks of Roland Corporation, which is not affiliated with this
project.

## License

Your choice of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).
© 2026 devfrp.
