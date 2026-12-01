//! SetupAPI calls that install or remove the WinUSB binding.

use std::{io::Write, mem::size_of, ptr};

use windows_sys::{
    Win32::{
        Devices::DeviceAndDriverInstallation::*,
        Foundation::{GetLastError, INVALID_HANDLE_VALUE},
        UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MessageBoxW},
    },
    core::GUID,
};

use crate::{is_ua101, split_multi_sz};

/// Class of WinUSB devices (`USBDevice`), as written in winusb.inf.
const USBDEVICE_CLASS: &str = "{88BAE032-5A81-49f0-BC3D-A4FF138216D6}";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn last_error(what: &str) -> String {
    // SAFETY: reads the calling thread's last-error value.
    let code = unsafe { GetLastError() };
    format!("{what} failed (error 0x{code:08x})")
}

/// Device information set of every present USB device; freed on drop.
struct DevInfo(HDEVINFO);

impl DevInfo {
    fn usb_present() -> Result<Self, String> {
        let usb = wide("USB");
        // SAFETY: valid NUL-terminated enumerator; no class GUID.
        let h = unsafe {
            SetupDiGetClassDevsW(
                ptr::null(),
                usb.as_ptr(),
                ptr::null_mut(),
                DIGCF_ALLCLASSES | DIGCF_PRESENT,
            )
        };
        if h == INVALID_HANDLE_VALUE as HDEVINFO {
            return Err(last_error("SetupDiGetClassDevs"));
        }
        Ok(Self(h))
    }

    /// The UA-101s in the set.
    fn ua101s(&self) -> Vec<SP_DEVINFO_DATA> {
        let mut found = Vec::new();
        for index in 0.. {
            let mut dev = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ClassGuid: GUID::from_u128(0),
                DevInst: 0,
                Reserved: 0,
            };
            // SAFETY: dev has its cbSize set.
            if unsafe { SetupDiEnumDeviceInfo(self.0, index, &mut dev) } == 0 {
                break;
            }
            if is_ua101(&self.multi_sz(&dev, SPDRP_HARDWAREID)) {
                found.push(dev);
            }
        }
        found
    }

    fn property(&self, dev: &SP_DEVINFO_DATA, prop: u32) -> Vec<u16> {
        let mut buf = vec![0u16; 1024];
        let mut needed = 0u32;
        // SAFETY: the buffer size is given in bytes.
        let ok = unsafe {
            SetupDiGetDeviceRegistryPropertyW(
                self.0,
                dev,
                prop,
                ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                (buf.len() * 2) as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Vec::new();
        }
        buf.truncate(needed as usize / 2);
        buf
    }

    fn multi_sz(&self, dev: &SP_DEVINFO_DATA, prop: u32) -> Vec<String> {
        split_multi_sz(&self.property(dev, prop))
    }

    fn service(&self, dev: &SP_DEVINFO_DATA) -> String {
        self.multi_sz(dev, SPDRP_SERVICE)
            .into_iter()
            .next()
            .unwrap_or_default()
    }

    /// Installs the in-box WinUSB driver on `dev`.
    fn install_winusb(&self, dev: &mut SP_DEVINFO_DATA) -> Result<bool, String> {
        // 1. Put the device in the USBDevice class, whose drivers include
        //    "WinUSB Device".
        let class = wide(USBDEVICE_CLASS);
        // SAFETY: REG_SZ buffer and its size in bytes, NUL included.
        if unsafe {
            SetupDiSetDeviceRegistryPropertyW(
                self.0,
                dev,
                SPDRP_CLASSGUID,
                class.as_ptr().cast(),
                (class.len() * 2) as u32,
            )
        } == 0
        {
            return Err(last_error("Setting the USBDevice class"));
        }

        // 2. Look for drivers in winusb.inf only.
        // SAFETY: zero is a valid bit pattern for this plain C struct.
        let mut params: SP_DEVINSTALL_PARAMS_W = unsafe { std::mem::zeroed() };
        params.cbSize = size_of::<SP_DEVINSTALL_PARAMS_W>() as u32;
        // SAFETY: params has its cbSize set.
        if unsafe { SetupDiGetDeviceInstallParamsW(self.0, dev, &mut params) } == 0 {
            return Err(last_error("SetupDiGetDeviceInstallParams"));
        }
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let inf = wide(&format!("{windir}\\INF\\winusb.inf"));
        if inf.len() > params.DriverPath.len() {
            return Err("Windows directory path too long".into());
        }
        params.DriverPath[..inf.len()].copy_from_slice(&inf);
        params.Flags |= DI_ENUMSINGLEINF;
        params.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
        // SAFETY: params filled in above.
        if unsafe { SetupDiSetDeviceInstallParamsW(self.0, dev, &params) } == 0 {
            return Err(last_error("SetupDiSetDeviceInstallParams"));
        }

        // 3. List its drivers and select the WinUSB one.
        // SAFETY: valid set and element.
        if unsafe { SetupDiBuildDriverInfoList(self.0, dev, SPDIT_CLASSDRIVER) } == 0 {
            return Err(last_error("Listing the drivers of winusb.inf"));
        }
        // SAFETY: zero is a valid bit pattern for this plain C struct.
        let mut drv: SP_DRVINFO_DATA_V2_W = unsafe { std::mem::zeroed() };
        drv.cbSize = size_of::<SP_DRVINFO_DATA_V2_W>() as u32;
        let mut chosen = false;
        for index in 0.. {
            // SAFETY: drv has its cbSize set.
            if unsafe { SetupDiEnumDriverInfoW(self.0, dev, SPDIT_CLASSDRIVER, index, &mut drv) }
                == 0
            {
                break;
            }
            let desc = String::from_utf16_lossy(&drv.Description);
            log(&format!("driver {index}: {}", desc.trim_end_matches('\0')));
            if desc.to_ascii_lowercase().contains("winusb") {
                chosen = true;
                break;
            }
        }
        if !chosen {
            return Err("winusb.inf offers no WinUSB driver for this device".into());
        }
        // SAFETY: drv was filled by SetupDiEnumDriverInfo.
        if unsafe { SetupDiSetSelectedDriverW(self.0, dev, &mut drv) } == 0 {
            return Err(last_error("SetupDiSetSelectedDriver"));
        }

        // 4. Install it.
        let mut reboot = 0;
        // SAFETY: the selected driver belongs to this element.
        if unsafe { DiInstallDevice(ptr::null_mut(), self.0, dev, &drv, 0, &mut reboot) } == 0 {
            return Err(last_error("Installing WinUSB"));
        }
        Ok(reboot != 0)
    }

    /// Removes `dev`; Windows detects it again without a driver.
    fn remove(&self, dev: &SP_DEVINFO_DATA) -> Result<(), String> {
        // SAFETY: valid set and element.
        if unsafe { SetupDiCallClassInstaller(DIF_REMOVE, self.0, dev) } == 0 {
            return Err(last_error("Removing the device"));
        }
        Ok(())
    }
}

impl Drop for DevInfo {
    fn drop(&mut self) {
        // SAFETY: the handle came from SetupDiGetClassDevs.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

const NOT_FOUND: &str = "No UA-101 found. Plug it in, switch it on, then run \
                         \"UA-101: install the USB driver\" from the Start menu.";

/// Binds WinUSB to every UA-101 present. Returns an exit code and a
/// message for the user.
pub fn bind_all() -> (i32, String) {
    let set = match DevInfo::usb_present() {
        Ok(s) => s,
        Err(e) => return (1, e),
    };
    let mut devices = set.ua101s();
    if devices.is_empty() {
        return (2, NOT_FOUND.into());
    }
    let mut reboot = false;
    for dev in &mut devices {
        let service = set.service(dev);
        log(&format!("UA-101 found, driver: {service:?}"));
        if service.eq_ignore_ascii_case("winusb") {
            continue;
        }
        match set.install_winusb(dev) {
            Ok(r) => reboot |= r,
            Err(e) => {
                return (
                    1,
                    format!(
                        "Could not install the WinUSB driver for the UA-101: {e}.\n\n\
                         You can still bind it by hand with Zadig (see the README)."
                    ),
                );
            }
        }
    }
    let mut msg = String::from(
        "The UA-101 now uses the WinUSB driver. Start the UA-101 Panel to control it.",
    );
    if reboot {
        msg.push_str("\n\nWindows asks for a restart to finish.");
    }
    (0, msg)
}

/// Removes the binding: the UA-101 is forgotten and found again without a
/// driver (or with Roland's, if it is installed).
pub fn unbind_all() -> (i32, String) {
    let set = match DevInfo::usb_present() {
        Ok(s) => s,
        Err(e) => return (1, e),
    };
    let devices = set.ua101s();
    if devices.is_empty() {
        return (0, "No UA-101 is plugged in: nothing to remove.".into());
    }
    for dev in &devices {
        if !set.service(dev).eq_ignore_ascii_case("winusb") {
            continue;
        }
        if let Err(e) = set.remove(dev) {
            return (1, format!("Could not remove the WinUSB driver: {e}."));
        }
    }
    (
        0,
        "The UA-101 no longer uses WinUSB. Unplug it and plug it in again.".into(),
    )
}

/// Appends a line to `%ProgramData%\ua101\ua101-winusb.log`.
pub fn log(line: &str) {
    let dir = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
    let dir = std::path::Path::new(&dir).join("ua101");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ua101-winusb.log"))
    {
        let _ = writeln!(f, "{line}");
    }
    println!("{line}");
}

pub fn message_box(text: &str, warning: bool) {
    let text = wide(text);
    let title = wide("UA-101 USB driver");
    let icon = if warning {
        MB_ICONWARNING
    } else {
        MB_ICONINFORMATION
    };
    // SAFETY: valid NUL-terminated strings.
    unsafe { MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | icon) };
}
