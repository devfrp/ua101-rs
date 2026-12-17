//! Windows USB access through [UsbDk](https://github.com/daynix/UsbDk).
//!
//! WinUSB cannot express the UA-101's variable-size isochronous OUT packets:
//! `WinUsb_WriteIsochPipe` always sends `MaximumBytesPerInterval` bytes per
//! interval, while 44.1/88.2 kHz playback needs alternating 5/6 (11/12)
//! frame packets. UsbDk exposes raw URBs, including per-packet isochronous
//! lengths, so it is the only signed, redistributable driver that can run
//! the device's implicit-feedback stream.
//!
//! The driver detaches the whole device from Windows for the lifetime of a
//! redirect handle. All control, MIDI and audio traffic therefore goes
//! through this module on Windows.

#![allow(unsafe_code)]

use std::{fmt, mem::zeroed, ptr, sync::OnceLock, time::Duration};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    System::{
        IO::{CancelIoEx, OVERLAPPED},
        LibraryLoader::{GetProcAddress, LoadLibraryW},
        Threading::{CreateEventW, SetEvent, WaitForSingleObject},
    },
};

use crate::{Error, Result};

const MAX_DEVICE_ID_LEN: usize = 200;
const USB_DEVICE_DESCRIPTOR_LEN: usize = 18;

const TRANSFER_SUCCESS: i32 = 1;
const TRANSFER_SUCCESS_ASYNC: i32 = 2;

const CONTROL_TRANSFER: u64 = 0;
const BULK_TRANSFER: u64 = 1;
const ISOCHRONOUS_TRANSFER: u64 = 3;

/// `USBD_STATUS_SUCCESS`. UsbDk reports a control-pipe STALL as API-level
/// success, so the authoritative transfer result is this `USBD_STATUS` code
/// (see `CompleteTransferRequest` in UsbDk's `RedirectorStrategy.cpp`).
/// UsbDk stores the 32-bit code in a 64-bit field and the installed driver
/// sign-extends it, so only the low 32 bits are meaningful.
const USBD_STATUS_SUCCESS: u32 = 0;

/// `USB_DK_DEVICE_ID`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DeviceId {
    device_id: [u16; MAX_DEVICE_ID_LEN],
    instance_id: [u16; MAX_DEVICE_ID_LEN],
}

impl DeviceId {
    pub fn instance(&self) -> String {
        utf16z(&self.instance_id)
    }
}

impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceId")
            .field("device_id", &utf16z(&self.device_id))
            .field("instance_id", &utf16z(&self.instance_id))
            .finish()
    }
}

/// `USB_DEVICE_DESCRIPTOR`, stored packed inside `USB_DK_DEVICE_INFO`.
#[repr(C, packed)]
#[derive(Clone, Copy)]
struct DeviceDescriptor {
    b_length: u8,
    b_descriptor_type: u8,
    bcd_usb: u16,
    b_device_class: u8,
    b_device_sub_class: u8,
    b_device_protocol: u8,
    b_max_packet_size0: u8,
    id_vendor: u16,
    id_product: u16,
    bcd_device: u16,
    i_manufacturer: u8,
    i_product: u8,
    i_serial_number: u8,
    b_num_configurations: u8,
}

/// `USB_DK_DEVICE_INFO`.
#[repr(C)]
struct DeviceInfoRaw {
    id: DeviceId,
    filter_id: u64,
    port: u64,
    speed: u64,
    device_descriptor: DeviceDescriptor,
}

/// `USB_DK_CONFIG_DESCRIPTOR_REQUEST`.
#[repr(C)]
struct ConfigDescriptorRequest {
    id: DeviceId,
    index: u64,
}

/// `USB_DK_ISO_TRANSFER_RESULT`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IsoResult {
    pub actual_length: u64,
    pub transfer_result: u64,
}

/// `USB_DK_GEN_TRANSFER_RESULT`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GenResult {
    bytes_transferred: u64,
    usbd_status: u64,
}

/// `USB_DK_TRANSFER_RESULT`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TransferResult {
    gen_result: GenResult,
    isochronous_results_array: u64,
}

/// `USB_DK_TRANSFER_REQUEST`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TransferRequest {
    endpoint_address: u64,
    buffer: u64,
    buffer_length: u64,
    transfer_type: u64,
    isochronous_packets_array_size: u64,
    isochronous_packets_array: u64,
    result: TransferResult,
}

type UsbDkGetDevicesList = unsafe extern "system" fn(*mut *mut DeviceInfoRaw, *mut u32) -> i32;
type UsbDkReleaseDevicesList = unsafe extern "system" fn(*mut DeviceInfoRaw);
type UsbDkGetConfigDescriptor =
    unsafe extern "system" fn(*mut ConfigDescriptorRequest, *mut *mut u8, *mut u32) -> i32;
type UsbDkReleaseConfigDescriptor = unsafe extern "system" fn(*mut u8);
type UsbDkStartRedirect = unsafe extern "system" fn(*mut DeviceId) -> HANDLE;
type UsbDkStopRedirect = unsafe extern "system" fn(HANDLE) -> i32;
type UsbDkPipe = unsafe extern "system" fn(HANDLE, *mut TransferRequest, *mut OVERLAPPED) -> i32;
type UsbDkAbortPipe = unsafe extern "system" fn(HANDLE, u64) -> i32;
type UsbDkSetAltsetting = unsafe extern "system" fn(HANDLE, u64, u64) -> i32;
type UsbDkGetSystemHandle = unsafe extern "system" fn(HANDLE) -> HANDLE;

struct Api {
    get_devices_list: UsbDkGetDevicesList,
    release_devices_list: UsbDkReleaseDevicesList,
    get_config_descriptor: UsbDkGetConfigDescriptor,
    release_config_descriptor: UsbDkReleaseConfigDescriptor,
    start_redirect: UsbDkStartRedirect,
    stop_redirect: UsbDkStopRedirect,
    write_pipe: UsbDkPipe,
    read_pipe: UsbDkPipe,
    abort_pipe: UsbDkAbortPipe,
    set_altsetting: UsbDkSetAltsetting,
    get_system_handle: UsbDkGetSystemHandle,
}

// Function pointers are immutable and thread-safe; the DLL is never unloaded.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    match API.get_or_init(load_api) {
        Ok(api) => Ok(api),
        Err(e) => Err(Error::Windows(e.clone())),
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn load_module() -> Option<HANDLE> {
    // The MSI installs the helper next to the runtime library. libusb expects
    // it in System32, but accept the Program Files location too.
    let mut candidates = vec![wide("UsbDkHelper.dll")];
    if let Ok(program_files) = std::env::var("ProgramFiles") {
        candidates.push(wide(&format!(
            "{program_files}\\UsbDk Runtime Library\\UsbDkHelper.dll"
        )));
    }
    if let Ok(root) = std::env::var("SystemRoot") {
        candidates.push(wide(&format!("{root}\\System32\\UsbDkHelper.dll")));
    }
    for name in candidates {
        // SAFETY: `name` is NUL-terminated.
        let handle = unsafe { LoadLibraryW(name.as_ptr()) };
        if !handle.is_null() {
            return Some(handle.cast());
        }
    }
    None
}

#[allow(clippy::type_complexity)]
unsafe fn symbol<T: Copy>(module: HANDLE, name: &str) -> Option<T> {
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    // SAFETY: the module handle is valid and `bytes` is NUL-terminated.
    let proc = unsafe { GetProcAddress(module.cast(), bytes.as_ptr()) }?;
    // SAFETY: the caller passes the function pointer type declared by UsbDk.
    Some(unsafe { std::mem::transmute_copy(&proc) })
}

fn missing(name: &str) -> String {
    format!("UsbDkHelper.dll does not export {name}")
}

fn load_api() -> std::result::Result<Api, String> {
    let module = load_module().ok_or_else(|| {
        "UsbDk is not installed. Run \"ua101 install-driver\" as administrator, \
         then reconnect the UA-101."
            .to_string()
    })?;
    // SAFETY: all names and signatures come from UsbDkHelper.h.
    unsafe {
        Ok(Api {
            get_devices_list: symbol(module, "UsbDk_GetDevicesList")
                .ok_or_else(|| missing("UsbDk_GetDevicesList"))?,
            release_devices_list: symbol(module, "UsbDk_ReleaseDevicesList")
                .ok_or_else(|| missing("UsbDk_ReleaseDevicesList"))?,
            get_config_descriptor: symbol(module, "UsbDk_GetConfigurationDescriptor")
                .ok_or_else(|| missing("UsbDk_GetConfigurationDescriptor"))?,
            release_config_descriptor: symbol(module, "UsbDk_ReleaseConfigurationDescriptor")
                .ok_or_else(|| missing("UsbDk_ReleaseConfigurationDescriptor"))?,
            start_redirect: symbol(module, "UsbDk_StartRedirect")
                .ok_or_else(|| missing("UsbDk_StartRedirect"))?,
            stop_redirect: symbol(module, "UsbDk_StopRedirect")
                .ok_or_else(|| missing("UsbDk_StopRedirect"))?,
            write_pipe: symbol(module, "UsbDk_WritePipe")
                .ok_or_else(|| missing("UsbDk_WritePipe"))?,
            read_pipe: symbol(module, "UsbDk_ReadPipe").ok_or_else(|| missing("UsbDk_ReadPipe"))?,
            abort_pipe: symbol(module, "UsbDk_AbortPipe")
                .ok_or_else(|| missing("UsbDk_AbortPipe"))?,
            set_altsetting: symbol(module, "UsbDk_SetAltsetting")
                .ok_or_else(|| missing("UsbDk_SetAltsetting"))?,
            get_system_handle: symbol(module, "UsbDk_GetRedirectorSystemHandle")
                .ok_or_else(|| missing("UsbDk_GetRedirectorSystemHandle"))?,
        })
    }
}

fn last_error(what: &str) -> String {
    // SAFETY: reads the calling thread's last-error value.
    let code = unsafe { GetLastError() };
    format!("{what} failed (error 0x{code:08x})")
}

fn utf16z(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// One UA-101 found through UsbDk.
#[derive(Clone)]
pub struct DeviceInfo {
    id: DeviceId,
    vendor_id: u16,
    product_id: u16,
    bcd_device: u16,
    serial: String,
    speed: u64,
}

impl fmt::Debug for DeviceInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceInfo")
            .field("id", &self.id)
            .field("vendor_id", &format_args!("0x{:04x}", self.vendor_id))
            .field("product_id", &format_args!("0x{:04x}", self.product_id))
            .field("bcd_device", &format_args!("0x{:04x}", self.bcd_device))
            .field("serial", &self.serial)
            .field("speed", &self.speed)
            .finish()
    }
}

impl DeviceInfo {
    pub fn vendor_id(&self) -> u16 {
        self.vendor_id
    }

    pub fn product_id(&self) -> u16 {
        self.product_id
    }

    pub fn serial_number(&self) -> Option<&str> {
        (!self.serial.is_empty()).then_some(&self.serial)
    }

    pub fn product_string(&self) -> Option<&str> {
        None
    }

    pub fn manufacturer_string(&self) -> Option<&str> {
        None
    }

    pub fn device_version(&self) -> u16 {
        self.bcd_device
    }

    pub fn speed(&self) -> Option<nusb::Speed> {
        match self.speed {
            1 => Some(nusb::Speed::Low),
            2 => Some(nusb::Speed::Full),
            3 => Some(nusb::Speed::High),
            4 => Some(nusb::Speed::Super),
            5 => Some(nusb::Speed::SuperPlus),
            _ => None,
        }
    }

    /// Linux-only notion; zero on Windows.
    pub fn busnum(&self) -> u8 {
        0
    }

    /// Linux-only notion; zero on Windows.
    pub fn device_address(&self) -> u8 {
        0
    }

    pub fn instance_id(&self) -> String {
        self.id.instance()
    }
}

/// Lists every UA-101 UsbDk can see.
pub fn list_devices() -> Result<Vec<DeviceInfo>> {
    let api = api()?;
    let mut devices = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: valid out pointers.
    if unsafe { (api.get_devices_list)(&mut devices, &mut count) } == 0 {
        return Err(Error::Windows(last_error("UsbDk_GetDevicesList")));
    }
    let mut found = Vec::new();
    if !devices.is_null() {
        // SAFETY: UsbDk returns `count` initialized entries.
        let slice = unsafe { std::slice::from_raw_parts(devices, count as usize) };
        for raw in slice {
            // SAFETY: the descriptor is a packed 18-byte USB descriptor.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    ptr::addr_of!(raw.device_descriptor).cast::<u8>(),
                    USB_DEVICE_DESCRIPTOR_LEN,
                )
            };
            let vendor_id = u16::from_le_bytes([bytes[8], bytes[9]]);
            let product_id = u16::from_le_bytes([bytes[10], bytes[11]]);
            if !ua101_protocol::is_ua101(vendor_id, product_id) {
                continue;
            }
            let instance = raw.id.instance();
            let serial = instance.rsplit('\\').next().unwrap_or("").to_string();
            found.push(DeviceInfo {
                id: raw.id,
                vendor_id,
                product_id,
                bcd_device: u16::from_le_bytes([bytes[12], bytes[13]]),
                serial,
                speed: raw.speed,
            });
        }
        // SAFETY: releases the array allocated by UsbDk.
        unsafe { (api.release_devices_list)(devices) };
    }
    Ok(found)
}

/// Copies the active configuration descriptor of `info`.
pub fn config_descriptor(info: &DeviceInfo) -> Result<Vec<u8>> {
    let api = api()?;
    let mut request = ConfigDescriptorRequest {
        id: info.id,
        index: 0,
    };
    let mut descriptor = ptr::null_mut();
    let mut length = 0u32;
    // SAFETY: valid request and out pointers.
    if unsafe { (api.get_config_descriptor)(&mut request, &mut descriptor, &mut length) } == 0 {
        return Err(Error::Windows(last_error(
            "UsbDk_GetConfigurationDescriptor",
        )));
    }
    if descriptor.is_null() || length == 0 {
        return Ok(Vec::new());
    }
    // SAFETY: UsbDk returned `length` bytes at `descriptor`.
    let bytes = unsafe { std::slice::from_raw_parts(descriptor, length as usize) }.to_vec();
    // SAFETY: releases the buffer allocated by UsbDk.
    unsafe { (api.release_config_descriptor)(descriptor) };
    Ok(bytes)
}

/// An exclusively redirected UA-101.
pub struct Device {
    api: &'static Api,
    handle: HANDLE,
    system: HANDLE,
}

// The redirector handle supports concurrent I/O from several threads.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    pub fn open(info: DeviceInfo) -> Result<Self> {
        let api = api()?;
        let mut id = info.id;
        // SAFETY: `id` is a valid UsbDk device id.
        let handle = unsafe { (api.start_redirect)(&mut id) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(Error::Windows(format!(
                "cannot redirect the UA-101: {}. Close any other program using it \
                 (Roland's driver may need to be replaced), then retry.",
                last_error("UsbDk_StartRedirect")
            )));
        }
        // SAFETY: the handle was just returned by UsbDk.
        let system = unsafe { (api.get_system_handle)(handle) };
        Ok(Self {
            api,
            handle,
            system,
        })
    }

    pub fn set_alt(&self, interface: u8, alt: u8) -> Result<()> {
        // SAFETY: the redirect handle is valid.
        if unsafe { (self.api.set_altsetting)(self.handle, interface as u64, alt as u64) } == 0 {
            return Err(Error::Windows(format!(
                "setting interface {interface} alt {alt}: {}",
                last_error("UsbDk_SetAltsetting")
            )));
        }
        Ok(())
    }

    /// Sends a vendor/standard control OUT request. `setup` is the 8-byte
    /// `bmRequestType, bRequest, wValue, wIndex, wLength` packet.
    pub fn control_out(&self, setup: [u8; 8], data: &[u8]) -> Result<()> {
        let mut buffer = Vec::with_capacity(8 + data.len());
        buffer.extend_from_slice(&setup);
        buffer.extend_from_slice(data);
        let mut request = TransferRequest {
            buffer: buffer.as_mut_ptr() as u64,
            buffer_length: buffer.len() as u64,
            transfer_type: CONTROL_TRANSFER,
            ..Default::default()
        };
        self.synchronous(&mut request, false, Duration::from_secs(2))?;
        // UsbDk reports the data-stage length only, so a no-data control OUT
        // legitimately transfers 0 bytes; the byte count cannot judge success.
        // UsbDk also reports a control-pipe STALL as API-level success, so the
        // authoritative result is the USBD_STATUS code.
        // UsbDk stores the 32-bit status in a 64-bit field and sign-extends
        // it, so only the low half is meaningful.
        let usbd_status = (request.result.gen_result.usbd_status & 0xffff_ffff) as u32;
        if usbd_status != USBD_STATUS_SUCCESS {
            return Err(Error::Windows(format!(
                "control OUT failed (USBD_STATUS {usbd_status:#010x})"
            )));
        }
        Ok(())
    }

    /// Sends a control IN request and returns the data length. Used by the
    /// hardware probe; the audio and MIDI paths never need it.
    #[cfg(test)]
    pub fn control_in(&self, setup: [u8; 8], data: &mut [u8]) -> Result<usize> {
        let mut buffer = vec![0u8; 8 + data.len()];
        buffer[..8].copy_from_slice(&setup);
        let mut request = TransferRequest {
            buffer: buffer.as_mut_ptr() as u64,
            buffer_length: buffer.len() as u64,
            transfer_type: CONTROL_TRANSFER,
            ..Default::default()
        };
        self.synchronous(&mut request, true, Duration::from_secs(2))?;
        // UsbDk stores the 32-bit status in a 64-bit field and sign-extends
        // it, so only the low half is meaningful.
        let usbd_status = (request.result.gen_result.usbd_status & 0xffff_ffff) as u32;
        if usbd_status != USBD_STATUS_SUCCESS {
            return Err(Error::Windows(format!(
                "control IN failed (USBD_STATUS {usbd_status:#010x})"
            )));
        }
        // UsbDk reports the data-stage length only; the stage sits right after
        // the 8-byte setup packet in the caller buffer.
        let n = request.result.gen_result.bytes_transferred as usize;
        let n = n.min(data.len());
        data[..n].copy_from_slice(&buffer[8..8 + n]);
        Ok(n)
    }

    /// Sends a no-data control OUT and returns the raw 64-bit status and
    /// byte count without judging success. Used by the diagnostic test.
    #[cfg(test)]
    pub fn control_out_debug(&self, setup: [u8; 8]) -> (u64, u64) {
        let mut request = TransferRequest {
            buffer: setup.as_ptr() as u64,
            buffer_length: 8,
            transfer_type: CONTROL_TRANSFER,
            ..Default::default()
        };
        let _ = self.synchronous(&mut request, false, Duration::from_secs(2));
        (
            request.result.gen_result.usbd_status,
            request.result.gen_result.bytes_transferred,
        )
    }

    pub fn bulk_out(&self, endpoint: u8, data: &[u8], timeout: Duration) -> Result<()> {
        let mut buffer = data.to_vec();
        let mut request = TransferRequest {
            endpoint_address: endpoint as u64,
            buffer: buffer.as_mut_ptr() as u64,
            buffer_length: buffer.len() as u64,
            transfer_type: BULK_TRANSFER,
            ..Default::default()
        };
        self.synchronous(&mut request, false, timeout)?;
        Ok(())
    }

    pub fn bulk_in(&self, endpoint: u8, data: &mut [u8], timeout: Duration) -> Result<usize> {
        let mut request = TransferRequest {
            endpoint_address: endpoint as u64,
            buffer: data.as_mut_ptr() as u64,
            buffer_length: data.len() as u64,
            transfer_type: BULK_TRANSFER,
            ..Default::default()
        };
        self.synchronous(&mut request, true, timeout)
    }

    fn synchronous(
        &self,
        request: &mut TransferRequest,
        direction_in: bool,
        timeout: Duration,
    ) -> Result<usize> {
        // SAFETY: null attributes/name create an anonymous auto-reset event.
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if event.is_null() {
            return Err(Error::Windows(last_error("CreateEventW")));
        }
        let mut overlapped: OVERLAPPED = unsafe { zeroed() };
        overlapped.hEvent = event;
        request.result = TransferResult::default();
        // SAFETY: request and overlapped are valid for the duration of the
        // call; UsbDk copies the request into the kernel.
        let status = unsafe {
            if direction_in {
                (self.api.read_pipe)(self.handle, request, &mut overlapped)
            } else {
                (self.api.write_pipe)(self.handle, request, &mut overlapped)
            }
        };
        let result = match status {
            TRANSFER_SUCCESS => Ok(request.result.gen_result.bytes_transferred as usize),
            TRANSFER_SUCCESS_ASYNC => {
                // SAFETY: the event belongs to this overlapped I/O.
                let wait = unsafe {
                    WaitForSingleObject(event, timeout.as_millis().min(u32::MAX as u128) as u32)
                };
                match wait {
                    WAIT_OBJECT_0 => Ok(request.result.gen_result.bytes_transferred as usize),
                    WAIT_TIMEOUT => {
                        // SAFETY: cancels the pending I/O on the redirector.
                        unsafe { CancelIoEx(self.system, &overlapped) };
                        // SAFETY: the event is valid.
                        unsafe { WaitForSingleObject(event, 1000) };
                        if direction_in {
                            Ok(0)
                        } else {
                            Err(Error::Windows("control/bulk OUT timed out".into()))
                        }
                    }
                    _ => Err(Error::Windows(last_error("WaitForSingleObject"))),
                }
            }
            _ => Err(Error::Windows(last_error(if direction_in {
                "UsbDk_ReadPipe"
            } else {
                "UsbDk_WritePipe"
            }))),
        };
        // SAFETY: the event is no longer used.
        unsafe { CloseHandle(event) };
        result
    }

    pub fn abort(&self, endpoint: u8) {
        // SAFETY: the redirect handle is valid.
        unsafe { (self.api.abort_pipe)(self.handle, endpoint as u64) };
    }

    pub fn submit(&self, transfer: &mut Transfer) -> Result<()> {
        transfer.result = TransferResult::default();
        // SAFETY: the transfer owns its buffers and overlapped structure.
        let status = unsafe {
            if transfer.direction_in {
                (self.api.read_pipe)(self.handle, &mut transfer.request, &mut transfer.overlapped)
            } else {
                (self.api.write_pipe)(self.handle, &mut transfer.request, &mut transfer.overlapped)
            }
        };
        match status {
            TRANSFER_SUCCESS => {
                // The driver finished before returning. Signal the
                // transfer's event so the completion loop reaps it exactly
                // like an asynchronous one.
                // SAFETY: the event belongs to this transfer.
                unsafe { SetEvent(transfer.event) };
                Ok(())
            }
            TRANSFER_SUCCESS_ASYNC => Ok(()),
            _ => Err(Error::Windows(last_error(if transfer.direction_in {
                "UsbDk_ReadPipe (isochronous)"
            } else {
                "UsbDk_WritePipe (isochronous)"
            }))),
        }
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by StartRedirect and is closed once.
        unsafe { (self.api.stop_redirect)(self.handle) };
    }
}

/// One isochronous transfer (a URB) with its own completion event.
pub struct Transfer {
    buffer: Vec<u8>,
    sizes: Vec<u64>,
    results: Vec<IsoResult>,
    request: TransferRequest,
    overlapped: OVERLAPPED,
    event: HANDLE,
    direction_in: bool,
    result: TransferResult,
}

// The raw pointers live in heap buffers owned by the transfer; the engine
// keeps the box alive until completion.
unsafe impl Send for Transfer {}

impl Transfer {
    pub fn new(endpoint: u8, direction_in: bool, capacity: usize, packets: usize) -> Result<Self> {
        if packets == 0 || packets > 64 {
            return Err(Error::Windows("invalid isochronous packet count".into()));
        }
        // SAFETY: null attributes/name create an anonymous auto-reset event.
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if event.is_null() {
            return Err(Error::Windows(last_error("CreateEventW")));
        }
        let mut overlapped: OVERLAPPED = unsafe { zeroed() };
        overlapped.hEvent = event;
        let mut transfer = Self {
            buffer: vec![0; capacity],
            sizes: vec![0; packets],
            results: vec![IsoResult::default(); packets],
            request: TransferRequest::default(),
            overlapped,
            event,
            direction_in,
            result: TransferResult::default(),
        };
        transfer.request = TransferRequest {
            endpoint_address: endpoint as u64,
            buffer: transfer.buffer.as_mut_ptr() as u64,
            buffer_length: 0,
            transfer_type: ISOCHRONOUS_TRANSFER,
            isochronous_packets_array_size: packets as u64,
            isochronous_packets_array: transfer.sizes.as_mut_ptr() as u64,
            result: TransferResult {
                isochronous_results_array: transfer.results.as_mut_ptr() as u64,
                ..Default::default()
            },
        };
        Ok(transfer)
    }

    /// Sets the size of each packet and the total buffer length.
    pub fn prepare(&mut self, sizes: &[u64]) {
        assert!(sizes.len() <= self.sizes.len(), "too many packets");
        let total: u64 = sizes.iter().sum();
        assert!(
            total as usize <= self.buffer.len(),
            "isoch buffer too small"
        );
        self.sizes[..sizes.len()].copy_from_slice(sizes);
        self.request.buffer = self.buffer.as_mut_ptr() as u64;
        self.request.buffer_length = total;
        self.request.isochronous_packets_array_size = sizes.len() as u64;
        self.request.isochronous_packets_array = self.sizes.as_mut_ptr() as u64;
        self.request.result = TransferResult {
            isochronous_results_array: self.results.as_mut_ptr() as u64,
            ..Default::default()
        };
        self.result = TransferResult::default();
    }

    pub fn event(&self) -> HANDLE {
        self.event
    }

    pub fn complete(&mut self) {
        self.result = self.request.result;
    }

    pub fn status(&self) -> u64 {
        // Only the low 32 bits are meaningful (sign-extension artifact,
        // see USBD_STATUS_SUCCESS).
        self.result.gen_result.usbd_status & 0xffff_ffff
    }

    pub fn packet_actual_length(&self, index: usize) -> usize {
        self.results
            .get(index)
            .map_or(0, |r| r.actual_length as usize)
    }

    /// Number of isochronous packets in this transfer.
    pub fn packet_count(&self) -> usize {
        self.sizes.len()
    }

    /// The requested size of packet `index` (the capture result length for
    /// IN transfers, the playback size for OUT transfers).
    pub fn packet_size(&self, index: usize) -> usize {
        self.sizes.get(index).copied().unwrap_or(0) as usize
    }

    pub fn packet_ok(&self, index: usize) -> bool {
        // Cancelled packets carry a failure-looking status but their data
        // is still valid; libusb treats them as completed.
        self.results
            .get(index)
            .is_some_and(|r| matches!(r.transfer_result, 0 | 0xc000_0120 | 0xc000_0703))
    }

    /// Copies `data` into the transfer buffer before submission.
    pub fn fill(&mut self, data: &[u8]) {
        assert!(data.len() <= self.buffer.len(), "isoch buffer too small");
        self.buffer[..data.len()].copy_from_slice(data);
    }

    pub fn buffer(&self) -> &[u8] {
        &self.buffer
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        // SAFETY: the event is owned by this transfer.
        unsafe { CloseHandle(self.event) };
    }
}

#[cfg(test)]
mod tests {
    /// Hardware probe: prints the device, config descriptor and one capture
    /// URB. Run with `cargo test -p ua101-usb -- --ignored usbdk_probe`.
    #[test]
    #[ignore]
    fn usbdk_probe() {
        let devices = super::list_devices().expect("UsbDk device list");
        println!("devices: {devices:?}");
        let info = devices.into_iter().next().expect("a UA-101");
        let config = super::config_descriptor(&info).expect("configuration descriptor");
        println!("config descriptor: {} bytes", config.len());
        let dev = super::Device::open(info).expect("redirect");
        let mut descriptor = [0u8; 18];
        let n = dev
            .control_in([0x80, 6, 0, 1, 0, 0, 18, 0], &mut descriptor)
            .expect("device descriptor");
        println!("control IN: {n} bytes: {descriptor:02x?}");
        dev.set_alt(0, 1).expect("playback alt 1");
        dev.set_alt(1, 1).expect("capture alt 1");
        let mut transfer =
            Box::new(super::Transfer::new(0x81, true, 336 * 8, 8).expect("transfer"));
        transfer.prepare(&[336; 8]);
        dev.submit(&mut transfer).expect("submit capture");
        assert_eq!(
            unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(transfer.event(), 1000)
            },
            0
        );
        transfer.complete();
        println!("status 0x{:08x}", transfer.status());
        for i in 0..8 {
            println!(
                "packet {i}: {} bytes (requested {}), ok {}",
                transfer.packet_actual_length(i),
                transfer.packet_size(i),
                transfer.packet_ok(i)
            );
        }
        dev.set_alt(0, 0).expect("playback alt 0");
        dev.set_alt(1, 0).expect("capture alt 0");
    }

    /// Status-decode probe: verifies the control path with a known-good
    /// request, then compares the monitor request against a deliberately
    /// invalid vendor request. Run with
    /// `cargo test -p ua101-usb -- --ignored usbdk_status_probe`.
    #[test]
    #[ignore]
    fn usbdk_status_probe() {
        let devices = super::list_devices().expect("UsbDk device list");
        let info = devices.into_iter().next().expect("a UA-101");
        let dev = super::Device::open(info).expect("redirect");
        // 1. Known-good standard request: 18-byte device descriptor IN.
        let mut descriptor = [0u8; 18];
        let n = dev
            .control_in([0x80, 6, 0, 1, 0, 0, 18, 0], &mut descriptor)
            .expect("device descriptor");
        println!(
            "GET_DESCRIPTOR: {n} bytes, first 8: {:02x?}",
            &descriptor[..8]
        );
        // 2. Read the currently-selected configuration (standard IN). A value
        // of 0 means the unit is unconfigured, which is exactly what makes a
        // device STALL vendor and interface control OUT requests.
        let mut cfg = [0u8; 1];
        let n = dev
            .control_in([0x80, 0x08, 0, 0, 0, 0, 1, 0], &mut cfg)
            .expect("GET_CONFIGURATION");
        println!("GET_CONFIGURATION before: {n} byte(s), config = {}", cfg[0]);
        // 3. Discriminator: SET_CONFIGURATION(1). If the unit was left
        // unconfigured (or in a stale state by the Roland driver), selecting
        // the configuration is what unblocks the control OUT path. A no-op
        // re-select of the active config must still succeed.
        let (status, bytes) =
            dev.control_out_debug([0x00, 0x09, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00]);
        println!("SET_CONFIGURATION(1): raw status {status:#018x}, bytes {bytes}");
        let mut cfg = [0u8; 1];
        let _ = dev.control_in([0x80, 0x08, 0, 0, 0, 0, 1, 0], &mut cfg);
        println!("GET_CONFIGURATION after: config = {}", cfg[0]);
        // 3. Standard recovery: CLEAR_FEATURE(ENDPOINT_HALT) on EP0. Harmless
        // if EP0 is not stalled; if the Roland driver left EP0 OUT halted,
        // this is what unblocks it.
        let (status, bytes) =
            dev.control_out_debug([0x02, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        println!("CLEAR_FEATURE(HALT) EP0: raw status {status:#018x}, bytes {bytes}");
        // 4. SET_INTERFACE with the correct recipient (interface, 0x01).
        // The earlier probe used 0x00 (device), which the device must reject.
        for iface in [0u16, 1] {
            let req = [0x01, 0x0b, 0x00, 0x00, iface as u8, 0, 0, 0];
            let (status, bytes) = dev.control_out_debug(req);
            println!("SET_INTERFACE iface {iface} alt 0: raw status {status:#018x}, bytes {bytes}");
        }
        // 5. Direct monitor on, every input, recipient device: 40 02 00 80 00 00 00 00.
        let (status, bytes) =
            dev.control_out_debug([0x40, 0x02, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00]);
        println!("monitor on (all, dev): raw status {status:#018x}, bytes {bytes}");
        // 6. Same but recipient interface (0x41), wIndex = interface 1.
        let (status, bytes) =
            dev.control_out_debug([0x41, 0x02, 0x00, 0x80, 0x01, 0x00, 0x00, 0x00]);
        println!("monitor on (all, iface 1): raw status {status:#018x}, bytes {bytes}");
        // 7. Deliberately invalid vendor request: 40 99 00 00 00 00 00 00.
        let (status, bytes) =
            dev.control_out_debug([0x40, 0x99, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        println!("invalid request: raw status {status:#018x}, bytes {bytes}");
    }
}
