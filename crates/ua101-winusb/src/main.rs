//! `ua101-winusb`: binds Windows' in-box WinUSB driver to the UA-101, so
//! that `ua101-panel` and `ua101` can open it, or removes that binding.
//!
//! The UA-101 declares vendor class `0xff` for the whole device, so Windows
//! sees one device, `USB\VID_0582&PID_007D`, not one per interface. The
//! tool does what Device Manager does when you pick *Universal Serial Bus
//! devices › WinUSB Device* by hand: it moves the device to the USBDevice
//! class, lists the drivers of `%WINDIR%\INF\winusb.inf` (signed by
//! Microsoft, so no certificate is involved) and installs WinUSB on it.
//!
//! ```text
//! ua101-winusb            bind (shows a message with the result)
//! ua101-winusb --quiet    bind, message only when something is wrong
//! ua101-winusb --unbind   remove the binding; Windows forgets the device
//! ```
//!
//! It needs administrator rights (asked through its manifest) and logs to
//! `%ProgramData%\ua101\ua101-winusb.log`.

#[cfg(windows)]
mod setup;

/// Hardware id prefix of the UA-101.
pub const HARDWARE_ID: &str = "USB\\VID_0582&PID_007D";

/// Whether one of a device's hardware ids is the UA-101's.
pub fn is_ua101(hardware_ids: &[String]) -> bool {
    hardware_ids
        .iter()
        .any(|id| id.to_ascii_uppercase().starts_with(HARDWARE_ID))
}

/// Splits a `REG_MULTI_SZ` (UTF-16, NUL-separated, double-NUL ended).
pub fn split_multi_sz(buf: &[u16]) -> Vec<String> {
    buf.split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let quiet = args.iter().any(|a| a == "--quiet");
    let unbind = args.iter().any(|a| a == "--unbind");
    let (code, message) = if unbind {
        setup::unbind_all()
    } else {
        setup::bind_all()
    };
    setup::log(&message);
    if !quiet || code != 0 {
        setup::message_box(&message, code != 0);
    }
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("ua101-winusb is only needed on Windows.");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_the_ua101() {
        let ids = split_multi_sz(
            &"USB\\VID_0582&PID_007D&REV_0105\0USB\\VID_0582&PID_007D\0\0"
                .encode_utf16()
                .collect::<Vec<_>>(),
        );
        assert_eq!(ids.len(), 2);
        assert!(is_ua101(&ids));
        assert!(is_ua101(&["usb\\vid_0582&pid_007d&mi_02".into()]));
        assert!(!is_ua101(&["USB\\VID_0582&PID_0074".into()]));
        assert!(!is_ua101(&[]));
    }
}
