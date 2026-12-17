#[cfg(not(target_os = "windows"))]
use std::time::Duration;

use nusb::Speed;
#[cfg(not(target_os = "windows"))]
use nusb::{
    MaybeFuture,
    transfer::{ControlOut, ControlType, Recipient},
};
use ua101_protocol::{
    DEFAULT_SAMPLE_RATE, INTF_CAPTURE, INTF_PLAYBACK, STREAMING_ALT_SETTING,
    descriptors::{ParseError, StreamFormat, parse_stream_format},
    monitor::VendorRequest,
};
#[cfg(not(target_os = "windows"))]
use ua101_protocol::{INTF_MIDI, is_ua101};

use crate::{DuplexStream, Error, MidiPort, Result, StreamConfig};

#[cfg(not(target_os = "windows"))]
const CONTROL_TIMEOUT: Duration = Duration::from_millis(1000);

#[cfg(target_os = "windows")]
pub use crate::windows::DeviceInfo;
/// Enumeration information for one UA-101.
///
/// On Windows the device is reached through UsbDk, which has its own
/// enumeration data; elsewhere this is [`nusb::DeviceInfo`].
#[cfg(not(target_os = "windows"))]
pub use nusb::DeviceInfo;

/// Gives the card back to the in-kernel `snd-ua101` driver (Linux; no-op
/// elsewhere).
///
/// That driver probes from interface 0 and claims interfaces 1 and 2 itself.
/// When any interface is detached it releases the whole card, so
/// reattaching only the interface that was used leaves the card unbound
/// until it is replugged. Reconnecting interfaces 0, 1, 2 in order restores
/// it. Interfaces still claimed by this process are left alone by the
/// kernel.
#[cfg(not(target_os = "windows"))]
pub fn reattach_kernel_driver(device: &nusb::Device) {
    for intf in [INTF_PLAYBACK, INTF_CAPTURE, INTF_MIDI] {
        let _ = device.attach_kernel_driver(intf);
    }
}

/// Lists every connected UA-101.
#[cfg(not(target_os = "windows"))]
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    Ok(nusb::list_devices()
        .wait()?
        .filter(|d| is_ua101(d.vendor_id(), d.product_id()))
        .collect())
}

/// Lists every UA-101 UsbDk can see.
#[cfg(target_os = "windows")]
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    crate::windows::list_devices()
}

/// An opened UA-101.
///
/// On Linux and macOS opening the device claims no interface, so it can
/// coexist with a kernel driver until streaming or MIDI is started. On
/// Windows opening redirects the whole device to this process through
/// UsbDk, which detaches Roland's driver for as long as the handle lives.
pub struct Ua101 {
    info: DeviceInfo,
    #[cfg(not(target_os = "windows"))]
    device: nusb::Device,
    #[cfg(target_os = "windows")]
    device: std::sync::Arc<crate::windows::Device>,
    config: Vec<u8>,
    playback: Result<StreamFormat, ParseError>,
    capture: Result<StreamFormat, ParseError>,
}

impl Ua101 {
    /// Opens the first UA-101 found.
    pub fn open_first() -> Result<Self> {
        let info = list_devices()?.into_iter().next().ok_or(Error::NotFound)?;
        Self::open(info)
    }

    /// Opens a specific device returned by [`list_devices`].
    pub fn open(info: DeviceInfo) -> Result<Self> {
        #[cfg(not(target_os = "windows"))]
        let (device, config) = {
            let device = info.open().wait()?;
            let config = device.active_configuration()?.as_bytes().to_vec();
            (device, config)
        };
        #[cfg(target_os = "windows")]
        let (device, config) = {
            // Read the descriptors before redirecting: the request only
            // needs the PnP device, and Roland's failed driver does not
            // matter. StartRedirect then gives us exclusive access.
            let config = crate::windows::config_descriptor(&info)?;
            let device = std::sync::Arc::new(crate::windows::Device::open(info.clone())?);
            (device, config)
        };
        let playback = parse_stream_format(&config, INTF_PLAYBACK, STREAMING_ALT_SETTING);
        let capture = parse_stream_format(&config, INTF_CAPTURE, STREAMING_ALT_SETTING);
        Ok(Self {
            info,
            device,
            config,
            playback,
            capture,
        })
    }

    /// Enumeration information.
    pub fn info(&self) -> &DeviceInfo {
        &self.info
    }

    /// The underlying `nusb` device (Linux and macOS).
    #[cfg(not(target_os = "windows"))]
    pub fn usb(&self) -> &nusb::Device {
        &self.device
    }

    /// The UsbDk redirect handle (Windows).
    #[cfg(target_os = "windows")]
    pub(crate) fn windows_device(&self) -> &std::sync::Arc<crate::windows::Device> {
        &self.device
    }

    /// Raw bytes of the active configuration descriptor.
    pub fn config_descriptor(&self) -> &[u8] {
        &self.config
    }

    /// Playback stream format parsed from interface 0, alternate setting 1.
    pub fn playback_format(&self) -> Result<StreamFormat, ParseError> {
        self.playback
    }

    /// Capture stream format parsed from interface 1, alternate setting 1.
    pub fn capture_format(&self) -> Result<StreamFormat, ParseError> {
        self.capture
    }

    /// Negotiated bus speed, when the OS reports it.
    pub fn speed(&self) -> Option<Speed> {
        #[cfg(not(target_os = "windows"))]
        {
            self.info.speed().or_else(|| self.device.speed())
        }
        #[cfg(target_os = "windows")]
        {
            self.info.speed()
        }
    }

    /// `true` unless the OS reports a speed below high speed.
    pub fn is_high_speed(&self) -> bool {
        !matches!(self.speed(), Some(Speed::Low | Speed::Full))
    }

    /// Sample rate reported by the descriptors. The rate is chosen with the
    /// switch on the hardware; the Windows driver falls back to 96 kHz.
    pub fn sample_rate(&self) -> u32 {
        self.capture
            .or(self.playback)
            .map(|f| f.sample_rate)
            .ok()
            .filter(|&r| r != 0)
            .unwrap_or(DEFAULT_SAMPLE_RATE)
    }

    /// Product string from enumeration, if available.
    pub fn product_string(&self) -> Option<&str> {
        self.info.product_string()
    }

    /// Sends a vendor request with no data stage.
    pub fn send_vendor_request(&self, req: VendorRequest) -> Result<()> {
        #[cfg(not(target_os = "windows"))]
        {
            let data = ControlOut {
                control_type: ControlType::Vendor,
                recipient: Recipient::Device,
                request: req.request,
                value: req.value,
                index: req.index,
                data: &[],
            };
            self.device.control_out(data, CONTROL_TIMEOUT).wait()?;
        }
        #[cfg(target_os = "windows")]
        {
            use ua101_protocol::monitor::REQUEST_TYPE_VENDOR_OUT;
            debug_assert_eq!(req.request_type, REQUEST_TYPE_VENDOR_OUT);
            let value = req.value.to_le_bytes();
            let index = req.index.to_le_bytes();
            let setup = [
                req.request_type,
                req.request,
                value[0],
                value[1],
                index[0],
                index[1],
                0,
                0,
            ];
            self.device.control_out(setup, &[])?;
        }
        Ok(())
    }

    /// Switches direct (hardware) monitoring. See
    /// [`ua101_protocol::monitor`]: the request encoding is inferred from
    /// Roland's ASIO driver.
    pub fn set_direct_monitor(
        &self,
        target: ua101_protocol::monitor::MonitorTarget,
        enabled: bool,
    ) -> Result<()> {
        self.send_vendor_request(ua101_protocol::monitor::direct_monitor_request(
            target, enabled,
        ))
    }

    /// Claims the MIDI interface (detaching the kernel driver on Linux).
    pub fn open_midi(&self) -> Result<MidiPort> {
        MidiPort::open(&self.device, &self.config)
    }

    /// Starts full-duplex isochronous streaming.
    pub fn start_stream(&self, config: StreamConfig) -> Result<DuplexStream> {
        let playback = self.playback?;
        let capture = self.capture?;
        crate::stream::start(self, playback, capture, config)
    }
}
