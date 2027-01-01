//! User-space USB driver for the Roland/EDIROL UA-101.
//!
//! * Enumeration and descriptors go through [`nusb`] on Linux and macOS and
//!   through UsbDk on Windows, where the whole device is redirected to this
//!   process (WinUSB cannot express the stream's variable-size isochronous
//!   packets).
//! * Vendor control requests and bulk MIDI use the same abstraction.
//! * Isochronous audio streaming is implemented on Linux (`usbfs`) and
//!   Windows (UsbDk). macOS (IOKit) returns [`Error::Unsupported`] for now.
//!
//! ```no_run
//! use ua101_usb::Ua101;
//! let dev = Ua101::open_first()?;
//! println!("{} Hz", dev.sample_rate());
//! # Ok::<(), ua101_usb::Error>(())
//! ```

mod device;
mod error;
mod midi;
pub mod stream;

#[cfg(target_os = "linux")]
mod usbfs;

#[cfg(target_os = "windows")]
mod windows;

#[cfg(not(target_os = "windows"))]
pub use device::reattach_kernel_driver;
pub use device::{DeviceInfo, Ua101, list_devices};
pub use error::{Error, Result};
pub use midi::MidiPort;
pub use stream::{
    DuplexStream, PATCHBAY_OUTPUTS, Patchbay, StreamConfig, StreamControl, StreamStats,
};

pub use nusb::Speed;

/// Path of the `ua101d` control socket shared by the daemon and its clients:
/// `$XDG_RUNTIME_DIR/ua101d.sock`, or `/tmp/ua101d-$USER.sock`.
#[cfg(unix)]
pub fn daemon_socket_path() -> std::path::PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => std::path::PathBuf::from(dir).join("ua101d.sock"),
        None => {
            let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
            std::path::PathBuf::from(format!("/tmp/ua101d-{user}.sock"))
        }
    }
}

/// Windows: the `ua101d` control endpoint is the named pipe
/// `\\.\pipe\ua101d`.
#[cfg(windows)]
pub fn daemon_socket_path() -> std::path::PathBuf {
    std::path::PathBuf::from(r"\\.\pipe\ua101d")
}
pub use ua101_protocol as protocol;
