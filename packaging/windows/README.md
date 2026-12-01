# Windows

## Install

Download **`ua101-setup-windows-x86_64.exe`** from the
[releases](https://github.com/devfrp/ua101-rs/releases/latest) and run it.
It asks for administrator rights, then:

- installs the panel (`ua101-panel.exe`), the command-line tool
  (`ua101.exe`) and the driver tool (`ua101-winusb.exe`) in
  `Program Files\UA-101`, with Start menu shortcuts;
- binds Windows' own **WinUSB** driver to the UA-101 if it is plugged in.

Plug the UA-101 in and switch it on before you run the installer. If it was
not plugged in, run **UA-101: install the USB driver** from the Start menu
later.

Uninstalling from *Settings › Apps* removes the programs and the WinUSB
binding.

## How the driver binding works

A user-space driver talks to the device through Microsoft's generic WinUSB
driver, which is part of Windows (8 and later): nothing is downloaded and
no certificate is installed. The UA-101 declares a vendor-specific class
for the whole device, so Windows sees it as one device,
`USB\VID_0582&PID_007D`, not one device per interface.

`ua101-winusb.exe` does what Device Manager does when you pick
*Universal Serial Bus devices › WinUSB Device* for the UA-101 by hand. It
logs what it did to `%ProgramData%\ua101\ua101-winusb.log`.

```text
ua101-winusb            bind WinUSB to the UA-101
ua101-winusb --unbind   remove the binding (Windows forgets the device)
```

If the binding fails, the log says why. You can then bind it by hand:
Device Manager › the UA-101 › *Update driver* › *Browse my computer* ›
*Let me pick* › *Universal Serial Bus devices* › *WinUSB Device*, or with
[Zadig](https://zadig.akeo.ie/) (*Options › List All Devices*, select the
UA-101, **WinUSB**, *Replace Driver*).

Roland's own driver and WinUSB cannot be used at the same time. To go back
to Roland's driver, run **UA-101: remove the USB driver** and reinstall
Roland's package.

## What works on Windows

| Feature                     | Status                                         |
|-----------------------------|------------------------------------------------|
| Detection, descriptors      | yes                                            |
| Mixer, device panel         | yes                                            |
| Direct monitor (vendor req) | yes (request encoding inferred)                |
| MIDI in/out (bulk)          | yes                                            |
| Audio streaming             | not yet: needs the WinUSB isochronous backend  |

The UA-101 does not appear as a Windows sound device yet.
