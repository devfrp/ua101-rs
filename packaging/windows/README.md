# Windows

## Install

Download **`ua101-setup-windows-x86_64.exe`** from the
[releases](https://github.com/devfrp/ua101-rs/releases/latest) and run it.
It asks for administrator rights once, then:

- installs the panel (`ua101-panel.exe`) and the command-line tool
  (`ua101.exe`) in `Program Files\UA-101`, with Start menu shortcuts;
- installs **UsbDk**, the USB driver the programs need (bundled in
  `ua101.exe`, nothing is downloaded).

No separate installer is required: `ua101-windows-x86_64.exe` alone is
enough. Run `ua101 install-driver` once (one administrator prompt), plug
the UA-101 in and switch it on.

## The USB driver: UsbDk

A user-space program cannot stream isochronous audio through WinUSB:
`WinUsb_WriteIsochPipe` sends `MaximumBytesPerInterval` bytes per packet,
while the UA-101 needs packets of 0 to 7 frames at 44.1 kHz (and 0 to 8 at
88.2 kHz), sized from the previous packet's feedback. UsbDk
(<https://github.com/daynix/UsbDk>) detaches the unit from its Windows
driver and gives this program direct access to its endpoints, control
requests, MIDI and isochronous streams.

`ua101 install-driver` extracts the UsbDk 1.0.22 x64 MSI bundled in
`ua101.exe` and runs it; Windows asks for administrator approval once.
UsbDk is licensed under Apache-2.0; the MSI is redistributed unmodified
from the official release, and `UsbDk-NOTICE.txt` records its origin and
SHA-256.

Uninstalling the panel leaves UsbDk installed, since other tools may use
it. To remove it, uninstall *UsbDk* from *Settings › Apps*.

## What works on Windows

| Feature                     | Status                                                   |
|-----------------------------|----------------------------------------------------------|
| Detection, descriptors      | yes                                                      |
| Mixer, device panel         | yes                                                      |
| Direct monitor (vendor req) | no: the inferred request stalls the unit (see `docs/protocol.md`) |
| MIDI in/out (bulk)          | yes                                                      |
| Audio streaming             | yes: 10 outputs, 12 inputs, with `ua101` and `ua101-panel` |
| Audio bridge (`ua101d`)     | experimental, source builds only: WASAPI render loopback → UA-101 outputs; UA-101 inputs → a chosen render endpoint (or metered only) |
| Windows sound device        | no: applications cannot select the unit yet              |

The UA-101 does not appear as a Windows sound card: Windows offers no
user-space API for isochronous USB audio, so `ua101` and `ua101-panel`
open the unit directly. Play a WAV file with `ua101 play file.wav`, record
all inputs with `ua101 record take.wav`, or use the panel's test tone and
meters.

In a source build, `ua101d` can instead own the unit and bridge applications
to it: it captures a Windows render endpoint in WASAPI loopback and plays it
to the UA-101 outputs, while `ua101-panel` connects to the daemon through the
named pipe `\\.\pipe\ua101d` (status `UA101D`) and shows the audio levels.
`ua101d.exe` is not yet bundled by the installer. Run
`ua101d --playback-device "Speakers 01"` (or without the option for the
system default endpoint). Add `--inputs-device "Speakers 02"` (with
`--inputs-offset N` to pick the first UA-101 input channel) to play the
UA-101 inputs into a render endpoint; without it they are metered in the
panel. `ua101d --list-devices` lists endpoints and their mix formats,
`--test-tone 5` checks the playback path and `--test-capture 5
--capture-device NAME [--capture-loopback]` prints peak levels. There is no
capture endpoint of our own yet, so ordinary recording applications cannot
select the UA-101 inputs as a microphone; they can be captured from the
chosen render endpoint in loopback mode. While the daemon runs, UsbDk
detaches the unit from Roland's driver, so the UA-101 endpoints that driver
exposed disappear from Windows for that time.
