//! Minimal WASAPI access for the Windows audio bridge.
//!
//! The daemon owns the UA-101 through UsbDk and reaches Windows applications
//! through a WASAPI render endpoint used as a virtual cable: it captures that
//! endpoint in loopback mode (applications → UA-101 outputs) and can play a
//! test tone into it. The COM interfaces are declared here rather than pulled
//! from a wrapper crate; only the methods the bridge calls are listed.

#![allow(unsafe_code)]

use std::{
    cell::RefCell,
    ffi::c_void,
    io,
    ptr::{null, null_mut},
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows_sys::core::GUID;

use crate::{
    bridge::Source,
    pcm::{Config, PcmIo, Resampler},
};

type Hr = i32;

const S_OK: Hr = 0;
const RPC_E_CHANGED_MODE: Hr = 0x8001_0106u32 as Hr;
const E_RENDER: u32 = 0;
const E_CAPTURE: u32 = 1;
const DEVICE_STATE_ACTIVE: u32 = 1;
const AUDCLNT_SHAREMODE_SHARED: i32 = 0;
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
const AUDCLNT_BUFFERFLAGS_SILENT: u32 = 0x2;
const STGM_READ: u32 = 0;
const VT_LPWSTR: u16 = 31;
const REFTIMES_PER_MILLISEC: i64 = 10_000;

const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xBCDE_0395,
    data2: 0xE52F,
    data3: 0x467C,
    data4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E],
};
const IID_IMMDEVICE_ENUMERATOR: GUID = GUID {
    data1: 0xA956_64D2,
    data2: 0x9614,
    data3: 0x4F35,
    data4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6],
};
const IID_IAUDIOCLIENT: GUID = GUID {
    data1: 0x1CB9_AD4C,
    data2: 0xDBFA,
    data3: 0x4C32,
    data4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2],
};
const IID_IAUDIOCAPTURECLIENT: GUID = GUID {
    data1: 0xC8AD_BD64,
    data2: 0xE71E,
    data3: 0x48A0,
    data4: [0xA4, 0xDE, 0x18, 0x5C, 0x39, 0x5C, 0xD3, 0x17],
};
const IID_IAUDIORENDERCLIENT: GUID = GUID {
    data1: 0xF294_ACFC,
    data2: 0x3146,
    data3: 0x4483,
    data4: [0xA7, 0xBF, 0xAD, 0xDC, 0xA7, 0xC2, 0x60, 0xE2],
};
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID {
    data1: 0x0000_0001,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID {
    data1: 0x0000_0003,
    data2: 0x0000,
    data3: 0x0010,
    data4: [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71],
};

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PropertyKey {
    fmtid: GUID,
    pid: u32,
}

const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey {
    fmtid: GUID {
        data1: 0xA45C_254E,
        data2: 0xDF1C,
        data3: 0x4EFD,
        data4: [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    },
    pid: 14,
};
const PKEY_DEVICE_DEVICE_DESC: PropertyKey = PropertyKey {
    fmtid: PKEY_DEVICE_FRIENDLY_NAME.fmtid,
    pid: 2,
};

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PropVariant {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    data: [u64; 2],
}

// WAVEFORMATEX and WAVEFORMATEXTENSIBLE are byte-packed in the Windows SDK
// headers: sizeof(WAVEFORMATEX) is 18, not 20.
#[repr(C, packed(1))]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    format_tag: u16,
    channels: u16,
    samples_per_sec: u32,
    avg_bytes_per_sec: u32,
    block_align: u16,
    bits_per_sample: u16,
    cb_size: u16,
}

#[repr(C, packed(1))]
#[derive(Clone, Copy)]
struct WaveFormatExtensible {
    format: WaveFormatEx,
    valid_bits_per_sample: u16,
    channel_mask: u32,
    sub_format: GUID,
}

#[repr(C)]
#[allow(dead_code)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hr,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
#[allow(dead_code)]
struct ImmDeviceEnumeratorVtbl {
    base: IUnknownVtbl,
    enum_audio_endpoints: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> Hr,
    get_default_audio_endpoint:
        unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct ImmDeviceCollectionVtbl {
    base: IUnknownVtbl,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hr,
    item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct ImmDeviceVtbl {
    base: IUnknownVtbl,
    activate: unsafe extern "system" fn(
        *mut c_void,
        *const GUID,
        u32,
        *const c_void,
        *mut *mut c_void,
    ) -> Hr,
    open_property_store: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct IPropertyStoreVtbl {
    base: IUnknownVtbl,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hr,
    get_at: unsafe extern "system" fn(*mut c_void, u32, *mut PropertyKey) -> Hr,
    get_value: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut PropVariant) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct IAudioClientVtbl {
    base: IUnknownVtbl,
    initialize: unsafe extern "system" fn(
        *mut c_void,
        i32,
        u32,
        i64,
        i64,
        *const WaveFormatEx,
        *const GUID,
    ) -> Hr,
    get_buffer_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hr,
    get_stream_latency: usize,
    get_current_padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hr,
    is_format_supported: usize,
    get_mix_format: unsafe extern "system" fn(*mut c_void, *mut *mut WaveFormatEx) -> Hr,
    get_device_period: usize,
    start: unsafe extern "system" fn(*mut c_void) -> Hr,
    stop: unsafe extern "system" fn(*mut c_void) -> Hr,
    reset: usize,
    set_event_handle: usize,
    get_service: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct IAudioCaptureClientVtbl {
    base: IUnknownVtbl,
    get_buffer: unsafe extern "system" fn(
        *mut c_void,
        *mut *mut u8,
        *mut u32,
        *mut u32,
        *mut u64,
        *mut u64,
    ) -> Hr,
    release_buffer: unsafe extern "system" fn(*mut c_void, u32) -> Hr,
    get_next_packet_size: unsafe extern "system" fn(*mut c_void, *mut u32) -> Hr,
}

#[repr(C)]
#[allow(dead_code)]
struct IAudioRenderClientVtbl {
    base: IUnknownVtbl,
    get_buffer: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> Hr,
    release_buffer: unsafe extern "system" fn(*mut c_void, u32, u32) -> Hr,
}

fn hr_error(hr: Hr, what: &str) -> io::Error {
    io::Error::other(format!("{what} failed (HRESULT 0x{:08X})", hr as u32))
}

fn check_hr(hr: Hr, what: &str) -> io::Result<()> {
    if hr >= 0 {
        Ok(())
    } else {
        Err(hr_error(hr, what))
    }
}

fn bad_message(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// `CoInitializeEx(MTA)` guard for the thread that uses WASAPI.
struct ComInit(bool);

impl ComInit {
    fn new() -> io::Result<Self> {
        // SAFETY: COM has no preconditions beyond a null reserved pointer.
        let hr = unsafe { CoInitializeEx(null(), COINIT_MULTITHREADED as u32) };
        if hr == S_OK {
            Ok(Self(true))
        } else if hr == RPC_E_CHANGED_MODE {
            // Already initialized in another mode on this thread; COM is usable.
            Ok(Self(false))
        } else {
            Err(hr_error(hr, "CoInitializeEx"))
        }
    }
}

impl Drop for ComInit {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// Owned COM interface pointer.
struct Com(*mut c_void);

fn com_release(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: `ptr` is a live COM interface pointer with IUnknown as prefix.
    let vtbl = unsafe { *(ptr as *const *const IUnknownVtbl) };
    // SAFETY: the vtable slot belongs to the interface.
    unsafe { ((*vtbl).release)(ptr) };
}

impl Drop for Com {
    fn drop(&mut self) {
        com_release(self.0);
    }
}

impl Com {
    fn enum_audio_endpoints(&self, flow: u32, state_mask: u32) -> io::Result<Self> {
        // SAFETY: self.0 is a live IMMDeviceEnumerator.
        let vtbl = unsafe { &**(self.0 as *const *const ImmDeviceEnumeratorVtbl) };
        let mut out: *mut c_void = null_mut();
        // SAFETY: matches IMMDeviceEnumerator::EnumAudioEndpoints.
        let hr = unsafe { (vtbl.enum_audio_endpoints)(self.0, flow, state_mask, &mut out) };
        check_hr(hr, "IMMDeviceEnumerator::EnumAudioEndpoints")?;
        if out.is_null() {
            return Err(bad_message("EnumAudioEndpoints returned no collection"));
        }
        Ok(Self(out))
    }

    fn default_audio_endpoint(&self, flow: u32, role: u32) -> io::Result<Self> {
        // SAFETY: self.0 is a live IMMDeviceEnumerator.
        let vtbl = unsafe { &**(self.0 as *const *const ImmDeviceEnumeratorVtbl) };
        let mut out: *mut c_void = null_mut();
        // SAFETY: matches IMMDeviceEnumerator::GetDefaultAudioEndpoint.
        let hr = unsafe { (vtbl.get_default_audio_endpoint)(self.0, flow, role, &mut out) };
        check_hr(hr, "IMMDeviceEnumerator::GetDefaultAudioEndpoint")?;
        if out.is_null() {
            return Err(bad_message(
                "IMMDeviceEnumerator::GetDefaultAudioEndpoint returned null",
            ));
        }
        Ok(Self(out))
    }

    fn collection_count(&self) -> io::Result<u32> {
        // SAFETY: self.0 is a live IMMDeviceCollection.
        let vtbl = unsafe { &**(self.0 as *const *const ImmDeviceCollectionVtbl) };
        let mut count: u32 = 0;
        // SAFETY: matches IMMDeviceCollection::GetCount.
        let hr = unsafe { (vtbl.get_count)(self.0, &mut count) };
        check_hr(hr, "IMMDeviceCollection::GetCount")?;
        Ok(count)
    }

    fn collection_item(&self, index: u32) -> io::Result<Self> {
        // SAFETY: self.0 is a live IMMDeviceCollection.
        let vtbl = unsafe { &**(self.0 as *const *const ImmDeviceCollectionVtbl) };
        let mut out: *mut c_void = null_mut();
        // SAFETY: matches IMMDeviceCollection::Item.
        let hr = unsafe { (vtbl.item)(self.0, index, &mut out) };
        check_hr(hr, "IMMDeviceCollection::Item")?;
        if out.is_null() {
            return Err(bad_message("IMMDeviceCollection::Item returned null"));
        }
        Ok(Self(out))
    }

    fn device_activate(&self, iid: &GUID) -> io::Result<Self> {
        // SAFETY: self.0 is a live IMMDevice.
        let vtbl = unsafe { &**(self.0 as *const *const ImmDeviceVtbl) };
        let mut out: *mut c_void = null_mut();
        // SAFETY: matches IMMDevice::Activate with no activation parameters.
        let hr = unsafe { (vtbl.activate)(self.0, iid, CLSCTX_ALL, null(), &mut out) };
        check_hr(hr, "IMMDevice::Activate")?;
        if out.is_null() {
            return Err(bad_message("IMMDevice::Activate returned null"));
        }
        Ok(Self(out))
    }

    fn open_property_store(&self) -> io::Result<Self> {
        // SAFETY: self.0 is a live IMMDevice.
        let vtbl = unsafe { &**(self.0 as *const *const ImmDeviceVtbl) };
        let mut out: *mut c_void = null_mut();
        // SAFETY: matches IMMDevice::OpenPropertyStore.
        let hr = unsafe { (vtbl.open_property_store)(self.0, STGM_READ, &mut out) };
        check_hr(hr, "IMMDevice::OpenPropertyStore")?;
        if out.is_null() {
            return Err(bad_message("OpenPropertyStore returned null"));
        }
        Ok(Self(out))
    }

    fn store_get_value(&self, key: &PropertyKey, value: &mut PropVariant) -> io::Result<()> {
        // SAFETY: self.0 is a live IPropertyStore.
        let vtbl = unsafe { &**(self.0 as *const *const IPropertyStoreVtbl) };
        // SAFETY: matches IPropertyStore::GetValue.
        let hr = unsafe { (vtbl.get_value)(self.0, key, value) };
        check_hr(hr, "IPropertyStore::GetValue")
    }

    fn client_initialize(
        &self,
        format: *const WaveFormatEx,
        flags: u32,
        buffer_ms: u32,
    ) -> io::Result<()> {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        // SAFETY: matches IAudioClient::Initialize; `format` points to the
        // WAVEFORMATEX block returned by GetMixFormat and kept alive by the
        // caller's RawFormat guard.
        let hr = unsafe {
            (vtbl.initialize)(
                self.0,
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                i64::from(buffer_ms) * REFTIMES_PER_MILLISEC,
                0,
                format,
                null(),
            )
        };
        check_hr(hr, "IAudioClient::Initialize")
    }

    fn client_get_buffer_size(&self) -> io::Result<u32> {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        let mut frames: u32 = 0;
        // SAFETY: matches IAudioClient::GetBufferSize.
        let hr = unsafe { (vtbl.get_buffer_size)(self.0, &mut frames) };
        check_hr(hr, "IAudioClient::GetBufferSize")?;
        Ok(frames)
    }

    fn client_current_padding(&self) -> io::Result<u32> {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        let mut frames: u32 = 0;
        // SAFETY: matches IAudioClient::GetCurrentPadding.
        let hr = unsafe { (vtbl.get_current_padding)(self.0, &mut frames) };
        check_hr(hr, "IAudioClient::GetCurrentPadding")?;
        Ok(frames)
    }

    fn client_mix_format(&self) -> io::Result<RawFormat> {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        let mut raw: *mut WaveFormatEx = null_mut();
        // SAFETY: matches IAudioClient::GetMixFormat.
        let hr = unsafe { (vtbl.get_mix_format)(self.0, &mut raw) };
        check_hr(hr, "IAudioClient::GetMixFormat")?;
        if raw.is_null() {
            return Err(bad_message("GetMixFormat returned a null format"));
        }
        Ok(RawFormat(raw))
    }

    fn client_start(&self) -> io::Result<()> {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        // SAFETY: matches IAudioClient::Start.
        let hr = unsafe { (vtbl.start)(self.0) };
        check_hr(hr, "IAudioClient::Start")
    }

    fn client_stop(&self) {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        // SAFETY: matches IAudioClient::Stop; errors on an already stopped
        // client are ignored.
        let _ = unsafe { (vtbl.stop)(self.0) };
    }

    fn client_service(&self, iid: &GUID) -> io::Result<Self> {
        // SAFETY: self.0 is a live IAudioClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioClientVtbl) };
        let mut out: *mut c_void = null_mut();
        // SAFETY: matches IAudioClient::GetService.
        let hr = unsafe { (vtbl.get_service)(self.0, iid, &mut out) };
        check_hr(hr, "IAudioClient::GetService")?;
        if out.is_null() {
            return Err(bad_message("IAudioClient::GetService returned null"));
        }
        Ok(Self(out))
    }

    fn capture_next_packet_size(&self) -> io::Result<u32> {
        // SAFETY: self.0 is a live IAudioCaptureClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioCaptureClientVtbl) };
        let mut frames: u32 = 0;
        // SAFETY: matches IAudioCaptureClient::GetNextPacketSize.
        let hr = unsafe { (vtbl.get_next_packet_size)(self.0, &mut frames) };
        check_hr(hr, "IAudioCaptureClient::GetNextPacketSize")?;
        Ok(frames)
    }

    fn capture_get_buffer(&self) -> io::Result<(*const u8, u32, u32)> {
        // SAFETY: self.0 is a live IAudioCaptureClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioCaptureClientVtbl) };
        let mut data: *mut u8 = null_mut();
        let mut frames: u32 = 0;
        let mut flags: u32 = 0;
        let mut device_pos: u64 = 0;
        let mut qpc_pos: u64 = 0;
        // SAFETY: matches IAudioCaptureClient::GetBuffer.
        let hr = unsafe {
            (vtbl.get_buffer)(
                self.0,
                &mut data,
                &mut frames,
                &mut flags,
                &mut device_pos,
                &mut qpc_pos,
            )
        };
        check_hr(hr, "IAudioCaptureClient::GetBuffer")?;
        Ok((data, frames, flags))
    }

    fn capture_release_buffer(&self, frames: u32) -> io::Result<()> {
        // SAFETY: self.0 is a live IAudioCaptureClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioCaptureClientVtbl) };
        // SAFETY: matches IAudioCaptureClient::ReleaseBuffer.
        let hr = unsafe { (vtbl.release_buffer)(self.0, frames) };
        check_hr(hr, "IAudioCaptureClient::ReleaseBuffer")
    }

    fn render_get_buffer(&self, frames: u32) -> io::Result<*mut u8> {
        // SAFETY: self.0 is a live IAudioRenderClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioRenderClientVtbl) };
        let mut data: *mut u8 = null_mut();
        // SAFETY: matches IAudioRenderClient::GetBuffer.
        let hr = unsafe { (vtbl.get_buffer)(self.0, frames, &mut data) };
        check_hr(hr, "IAudioRenderClient::GetBuffer")?;
        if data.is_null() {
            return Err(bad_message("IAudioRenderClient::GetBuffer returned null"));
        }
        Ok(data)
    }

    fn render_release_buffer(&self, frames: u32, flags: u32) -> io::Result<()> {
        // SAFETY: self.0 is a live IAudioRenderClient.
        let vtbl = unsafe { &**(self.0 as *const *const IAudioRenderClientVtbl) };
        // SAFETY: matches IAudioRenderClient::ReleaseBuffer.
        let hr = unsafe { (vtbl.release_buffer)(self.0, frames, flags) };
        check_hr(hr, "IAudioRenderClient::ReleaseBuffer")
    }
}

fn create_enumerator() -> io::Result<Com> {
    let mut out: *mut c_void = null_mut();
    // SAFETY: CLSID and IID are valid GUIDs, and `out` is writable.
    let hr = unsafe {
        CoCreateInstance(
            &CLSID_MMDEVICE_ENUMERATOR,
            null_mut(),
            CLSCTX_ALL,
            &IID_IMMDEVICE_ENUMERATOR,
            &mut out,
        )
    };
    check_hr(hr, "CoCreateInstance(MMDeviceEnumerator)")?;
    if out.is_null() {
        return Err(bad_message("CoCreateInstance returned null"));
    }
    Ok(Com(out))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFormat {
    Float32,
    Float64,
    Pcm16,
    Pcm24,
    Pcm32,
}

impl SampleFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Float32 => "float32",
            Self::Float64 => "float64",
            Self::Pcm16 => "pcm16",
            Self::Pcm24 => "pcm24",
            Self::Pcm32 => "pcm32",
        }
    }

    fn bytes(self) -> usize {
        match self {
            Self::Float32 => 4,
            Self::Float64 => 8,
            Self::Pcm16 => 2,
            Self::Pcm24 => 3,
            Self::Pcm32 => 4,
        }
    }
}

struct MixFormat {
    channels: usize,
    rate: u32,
    format: SampleFormat,
    block_align: usize,
}

impl MixFormat {
    fn describe(&self) -> String {
        format!(
            "{} Hz, {} ch, {}",
            self.rate,
            self.channels,
            self.format.name()
        )
    }
}

/// WAVEFORMATEX block returned by `GetMixFormat`; owns the CoTaskMem block
/// until it is dropped and keeps the pointer valid for `IAudioClient::Initialize`.
struct RawFormat(*mut WaveFormatEx);

impl RawFormat {
    fn ptr(&self) -> *const WaveFormatEx {
        self.0
    }

    fn parse(&self) -> io::Result<MixFormat> {
        parse_format(self.0)
    }
}

impl Drop for RawFormat {
    fn drop(&mut self) {
        // SAFETY: GetMixFormat allocated the block with CoTaskMemAlloc.
        unsafe { CoTaskMemFree(self.0 as *const c_void) };
    }
}

fn parse_format(raw: *const WaveFormatEx) -> io::Result<MixFormat> {
    if raw.is_null() {
        return Err(bad_message("GetMixFormat returned a null format"));
    }
    // SAFETY: WASAPI returned at least a WAVEFORMATEX at `raw`.
    let wf = unsafe { *raw };
    // Copy out of the packed struct; never take references to its fields.
    let format_tag = wf.format_tag;
    let channels = wf.channels as usize;
    let rate = wf.samples_per_sec;
    let block_align = wf.block_align;
    let bits_per_sample = wf.bits_per_sample;
    let cb_size = wf.cb_size;
    if channels == 0 || rate == 0 || block_align == 0 {
        return Err(bad_message("invalid mix format from WASAPI"));
    }
    let (tag, bytes_per_sample) = if format_tag == 0xFFFE && cb_size >= 22 {
        // SAFETY: cb_size promises a WAVEFORMATEXTENSIBLE after the base block;
        // the packed struct is read unaligned because WAVEFORMATEXTENSIBLE
        // starts at the raw GetMixFormat pointer.
        let ext = unsafe { raw.cast::<WaveFormatExtensible>().read_unaligned() };
        // SAFETY: `addr_of!` does not create a reference to the packed field.
        let sub = unsafe { std::ptr::read_unaligned(std::ptr::addr_of!(ext.sub_format)) };
        let tag = if guid_eq(&sub, &KSDATAFORMAT_SUBTYPE_IEEE_FLOAT) {
            3u16
        } else if guid_eq(&sub, &KSDATAFORMAT_SUBTYPE_PCM) {
            1u16
        } else {
            return Err(bad_message("unsupported WAVEFORMATEXTENSIBLE subtype"));
        };
        (tag, usize::from(block_align) / channels)
    } else {
        (format_tag, usize::from(block_align) / channels)
    };
    let format = match (tag, bytes_per_sample) {
        (3, 4) => SampleFormat::Float32,
        (3, 8) => SampleFormat::Float64,
        (1, 2) => SampleFormat::Pcm16,
        (1, 3) => SampleFormat::Pcm24,
        (1, 4) => SampleFormat::Pcm32,
        _ => {
            return Err(bad_message(format!(
                "unsupported mix format: tag {tag}, {bytes_per_sample} bytes/sample, {bits_per_sample} bits"
            )));
        }
    };
    if format.bytes() != bytes_per_sample {
        return Err(bad_message("inconsistent mix format block alignment"));
    }
    Ok(MixFormat {
        channels,
        rate,
        format,
        block_align: usize::from(block_align),
    })
}

fn lpwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: the string is NUL-terminated and stays alive during the read.
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

fn device_friendly_name(device: &Com) -> Option<String> {
    let store = device.open_property_store().ok()?;
    for key in [PKEY_DEVICE_FRIENDLY_NAME, PKEY_DEVICE_DEVICE_DESC] {
        let mut pv = PropVariant::default();
        if store.store_get_value(&key, &mut pv).is_ok() && pv.vt == VT_LPWSTR && pv.data[0] != 0 {
            let ptr = pv.data[0] as *const u16;
            let name = lpwstr_to_string(ptr);
            // SAFETY: a VT_LPWSTR value is allocated with CoTaskMemAlloc.
            unsafe { CoTaskMemFree(pv.data[0] as *const c_void) };
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

/// Finds an active endpoint of `flow` (render or capture) whose friendly
/// name equals `want` or contains it, ignoring case. With `want == None`,
/// picks the system default endpoint of that flow.
fn find_endpoint(enumerator: &Com, flow: u32, want: Option<&str>) -> io::Result<(String, Com)> {
    let collection = enumerator.enum_audio_endpoints(flow, DEVICE_STATE_ACTIVE)?;
    let count = collection.collection_count()?;
    let mut names = Vec::new();
    for i in 0..count {
        let device = collection.collection_item(i)?;
        names.push(device_friendly_name(&device).unwrap_or_else(|| format!("device {i}")));
    }
    let pick = |i: usize| -> io::Result<(String, Com)> {
        let device = collection.collection_item(i as u32)?;
        Ok((names[i].clone(), device))
    };
    match want {
        Some(w) => {
            if let Some(i) = names.iter().position(|n| n.eq_ignore_ascii_case(w)) {
                return pick(i);
            }
            let lower = w.to_ascii_lowercase();
            if let Some(i) = names
                .iter()
                .position(|n| n.to_ascii_lowercase().contains(&lower))
            {
                return pick(i);
            }
            let list = if names.is_empty() {
                "(none)".to_string()
            } else {
                names.join(", ")
            };
            Err(bad_message(format!(
                "no active audio endpoint matches {w:?}; available: {list}"
            )))
        }
        None => {
            let device = enumerator.default_audio_endpoint(flow, 0)?;
            let name = device_friendly_name(&device)
                .unwrap_or_else(|| "system default endpoint".to_string());
            Ok((name, device))
        }
    }
}

fn open_render_client(name: &str, device: &Com) -> io::Result<Com> {
    let client = device.device_activate(&IID_IAUDIOCLIENT)?;
    log::debug!("audio endpoint activated: {name}");
    Ok(client)
}

/// Lists active render and capture endpoints (for `ua101d --list-devices`).
pub struct DeviceEntry {
    pub flow: &'static str,
    pub name: String,
    pub format: String,
}

pub fn list_devices() -> io::Result<Vec<DeviceEntry>> {
    let _com = ComInit::new()?;
    let enumerator = create_enumerator()?;
    let mut entries = Vec::new();
    for (flow, flow_name) in [(E_RENDER, "render"), (E_CAPTURE, "capture")] {
        let collection = enumerator.enum_audio_endpoints(flow, DEVICE_STATE_ACTIVE)?;
        let count = collection.collection_count()?;
        for i in 0..count {
            let device = collection.collection_item(i)?;
            let name = device_friendly_name(&device).unwrap_or_else(|| format!("device {i}"));
            let format = match device.device_activate(&IID_IAUDIOCLIENT) {
                Ok(client) => match client.client_mix_format().and_then(|raw| raw.parse()) {
                    Ok(mix) => mix.describe(),
                    Err(e) => format!("format unavailable: {e}"),
                },
                Err(e) => format!("unavailable: {e}"),
            };
            entries.push(DeviceEntry {
                flow: flow_name,
                name,
                format,
            });
        }
    }
    Ok(entries)
}

/// Interleaved float sample decoded from a WASAPI mix buffer.
fn decode_sample(ptr: *const u8, format: SampleFormat) -> f32 {
    // SAFETY: caller guarantees `ptr` points to one sample of `format`.
    unsafe {
        match format {
            SampleFormat::Float32 => {
                let mut b = [0u8; 4];
                std::ptr::copy_nonoverlapping(ptr, b.as_mut_ptr(), 4);
                f32::from_le_bytes(b)
            }
            SampleFormat::Float64 => {
                let mut b = [0u8; 8];
                std::ptr::copy_nonoverlapping(ptr, b.as_mut_ptr(), 8);
                f64::from_le_bytes(b) as f32
            }
            SampleFormat::Pcm16 => {
                let mut b = [0u8; 2];
                std::ptr::copy_nonoverlapping(ptr, b.as_mut_ptr(), 2);
                f32::from(i16::from_le_bytes(b)) / 32_768.0
            }
            SampleFormat::Pcm24 => {
                let b = [*ptr, *ptr.add(1), *ptr.add(2)];
                let v = ((i32::from(b[0]) | (i32::from(b[1]) << 8) | (i32::from(b[2]) << 16)) << 8)
                    >> 8;
                v as f32 / 8_388_608.0
            }
            SampleFormat::Pcm32 => {
                let mut b = [0u8; 4];
                std::ptr::copy_nonoverlapping(ptr, b.as_mut_ptr(), 4);
                i32::from_le_bytes(b) as f32 / 2_147_483_648.0
            }
        }
    }
}

/// Encodes a float sample into a WASAPI render buffer.
fn encode_sample(value: f32, format: SampleFormat, ptr: *mut u8) {
    let v = value.clamp(-1.0, 1.0);
    // SAFETY: caller guarantees `ptr` has room for one sample of `format`.
    unsafe {
        match format {
            SampleFormat::Float32 => {
                std::ptr::copy_nonoverlapping(v.to_le_bytes().as_ptr(), ptr, 4);
            }
            SampleFormat::Float64 => {
                let d = f64::from(v);
                std::ptr::copy_nonoverlapping(d.to_le_bytes().as_ptr(), ptr, 8);
            }
            SampleFormat::Pcm16 => {
                let s = (v * 32_767.0).round() as i16;
                std::ptr::copy_nonoverlapping(s.to_le_bytes().as_ptr(), ptr, 2);
            }
            SampleFormat::Pcm24 => {
                let s = (v * 8_388_607.0).round() as i32;
                *ptr = s as u8;
                *ptr.add(1) = (s >> 8) as u8;
                *ptr.add(2) = (s >> 16) as u8;
            }
            SampleFormat::Pcm32 => {
                let s = (v * 2_147_483_647.0).round() as i32;
                std::ptr::copy_nonoverlapping(s.to_le_bytes().as_ptr(), ptr, 4);
            }
        }
    }
}

fn to_s32(v: f32) -> i32 {
    if v >= 1.0 {
        i32::MAX
    } else if v <= -1.0 {
        i32::MIN
    } else {
        (v * 2_147_483_648.0) as i32
    }
}

/// WASAPI loopback capture of a render endpoint, exposed as a polled audio
/// source (applications → UA-101).
pub struct Loopback {
    client: Com,
    capture: Com,
    mix: MixFormat,
    /// Decoded input frames, interleaved with the mix channel count.
    pending: Vec<f32>,
    /// Resampling position of the next output frame, in input frames from
    /// the start of `pending`.
    pos: f64,
    config: Config,
    /// Must drop last: interfaces above are released before COM is
    /// uninitialized on this thread.
    _com: ComInit,
}

impl Loopback {
    /// Opens `device` (friendly name or substring; `None` selects the system
    /// default output) in shared-mode loopback and presents it as
    /// `config.channels` interleaved S32_LE channels at `config.rate`.
    pub fn open(device: Option<&str>, config: Config) -> io::Result<Self> {
        if config.channels == 0 || config.rate == 0 {
            return Err(bad_message("invalid bridge PCM configuration"));
        }
        let com = ComInit::new()?;
        let enumerator = create_enumerator()?;
        let (name, endpoint) = find_endpoint(&enumerator, E_RENDER, device)?;
        let client = open_render_client(&name, &endpoint)?;
        let raw = client.client_mix_format()?;
        let mix = raw.parse()?;
        client.client_initialize(raw.ptr(), AUDCLNT_STREAMFLAGS_LOOPBACK, 100)?;
        let capture = client.client_service(&IID_IAUDIOCAPTURECLIENT)?;
        client.client_start()?;
        log::info!(
            "WASAPI loopback: {name}: {} -> {} Hz, {} ch",
            mix.describe(),
            config.rate,
            config.channels
        );
        Ok(Self {
            client,
            capture,
            mix,
            pending: Vec::new(),
            pos: 0.0,
            config,
            _com: com,
        })
    }

    /// Appends every packet WASAPI has ready to `pending`.
    fn pull(&mut self) -> io::Result<()> {
        loop {
            let frames = self.capture.capture_next_packet_size()?;
            if frames == 0 {
                break;
            }
            let (data, frames, flags) = self.capture.capture_get_buffer()?;
            if frames == 0 {
                self.capture.capture_release_buffer(0)?;
                break;
            }
            let n = frames as usize;
            let inc = self.mix.channels;
            let old_len = self.pending.len();
            self.pending.resize(old_len + n * inc, 0.0);
            if flags & AUDCLNT_BUFFERFLAGS_SILENT == 0 && !data.is_null() {
                let bytes = self.mix.block_align;
                let bps = self.mix.format.bytes();
                for f in 0..n {
                    // SAFETY: WASAPI guarantees `frames * block_align` bytes at `data`.
                    let frame_ptr = unsafe { data.add(f * bytes) };
                    for c in 0..inc {
                        // SAFETY: channel `c` lies inside this frame.
                        let sample_ptr = unsafe { frame_ptr.add(c * bps) };
                        self.pending[old_len + f * inc + c] =
                            decode_sample(sample_ptr, self.mix.format);
                    }
                }
            }
            self.capture.capture_release_buffer(frames)?;
        }
        Ok(())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.client.client_stop();
    }
}

impl Source for Loopback {
    fn channels(&self) -> usize {
        self.config.channels as usize
    }

    /// Converts the packets already captured into interleaved S32_LE at the
    /// UA-101 rate. Never waits: with no application rendering the endpoint
    /// delivers no packets and this returns 0 frames.
    fn poll(&mut self, out: &mut [i32]) -> io::Result<usize> {
        let out_ch = self.config.channels as usize;
        let max_frames = out.len() / out_ch;
        if max_frames == 0 {
            return Ok(0);
        }
        self.pull()?;
        let inc = self.mix.channels;
        let ratio = f64::from(self.mix.rate) / f64::from(self.config.rate);
        let mut frames = 0usize;
        while frames < max_frames && self.pending.len() / inc >= self.pos.floor() as usize + 2 {
            let i0 = self.pos.floor() as usize;
            let frac = (self.pos - i0 as f64) as f32;
            for c in 0..out_ch {
                let v = if c < inc {
                    let a = self.pending[i0 * inc + c];
                    let b = self.pending[(i0 + 1) * inc + c];
                    a + (b - a) * frac
                } else {
                    0.0
                };
                out[frames * out_ch + c] = to_s32(v);
            }
            frames += 1;
            self.pos += ratio;
        }
        let drop_n = (self.pos.floor() as usize).min(self.pending.len() / inc);
        if drop_n > 0 {
            self.pending.drain(..drop_n * inc);
            self.pos -= drop_n as f64;
        }
        // If the endpoint clock outruns the UA-101 beyond what drift control
        // absorbs, bound the backlog to about 250 ms by discarding the oldest.
        let max_pending = (f64::from(self.config.rate) * 0.25) as usize * inc;
        if self.pending.len() > max_pending {
            let excess = (self.pending.len() - max_pending) / inc;
            self.pending.drain(..excess * inc);
        }
        Ok(frames)
    }
}

/// WASAPI render endpoint fed with the UA-101 captured inputs (UA-101 →
/// applications). It takes S32_LE frames at the UA-101 rate and channel count,
/// resamples them to the endpoint mix format and keeps the endpoint buffer
/// topped up to about two periods, blocking in `write` when it is full: that
/// paces the capture pump on the endpoint clock and leaves room for the drift
/// control to stretch periods by one frame.
pub struct Renderer {
    client: Com,
    render: Com,
    mix: MixFormat,
    config: Config,
    buffer_frames: usize,
    target_padding: usize,
    state: RefCell<Resampler>,
    /// Must drop last: COM interfaces are released before CoUninitialize.
    _com: ComInit,
}

impl Renderer {
    /// Opens the render endpoint `device` (friendly name or substring;
    /// `None` selects the system default output) and presents it as a sink
    /// for `config.channels` interleaved S32_LE channels at `config.rate`.
    /// Endpoint channel `c` carries UA-101 input channel `c + channel_offset`.
    pub fn open(device: Option<&str>, config: Config, channel_offset: usize) -> io::Result<Self> {
        if config.channels == 0 || config.rate == 0 {
            return Err(bad_message("invalid bridge PCM configuration"));
        }
        let com = ComInit::new()?;
        let enumerator = create_enumerator()?;
        let (name, endpoint) = find_endpoint(&enumerator, E_RENDER, device)?;
        let client = open_render_client(&name, &endpoint)?;
        let raw = client.client_mix_format()?;
        let mix = raw.parse()?;
        client.client_initialize(raw.ptr(), 0, 100)?;
        let buffer_frames = client.client_get_buffer_size()? as usize;
        let render = client.client_service(&IID_IAUDIORENDERCLIENT)?;
        client.client_start()?;
        let period_out = (u64::from(config.period) * u64::from(mix.rate))
            .div_ceil(u64::from(config.rate)) as usize;
        let target_padding = (2 * period_out).max(1).min(buffer_frames.max(1));
        let input_channels = config.channels as usize;
        let mix_channels = mix.channels;
        let mix_rate = mix.rate;
        let used = mix_channels.min(input_channels.saturating_sub(channel_offset));
        if used == 0 {
            log::warn!(
                "WASAPI renderer: channel offset {channel_offset} leaves no UA-101 input \
                 to send to {name}"
            );
        }
        log::info!(
            "WASAPI renderer: {name}: {} <- {} Hz, {} ch (inputs {})",
            mix.describe(),
            config.rate,
            input_channels,
            if used == 0 {
                "none".to_string()
            } else {
                format!("{}..{}", channel_offset + 1, channel_offset + used)
            }
        );
        Ok(Self {
            client,
            render,
            mix,
            config,
            buffer_frames,
            target_padding,
            state: RefCell::new(Resampler::new(
                input_channels,
                mix_channels,
                channel_offset,
                config.rate,
                mix_rate,
            )),
            _com: com,
        })
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.client.client_stop();
    }
}

impl PcmIo for Renderer {
    fn config(&self) -> Config {
        self.config
    }

    fn xruns(&self) -> u64 {
        0
    }

    fn write(&self, samples: &[i32]) -> io::Result<usize> {
        let in_ch = self.config.channels as usize;
        if !samples.len().is_multiple_of(in_ch) {
            return Err(bad_message("renderer input is not frame-aligned"));
        }
        let frames_in = samples.len() / in_ch;
        let mix_ch = self.mix.channels;
        let mut produced = Vec::new();
        self.state.borrow_mut().process(samples, &mut produced);

        let frames = produced.len() / mix_ch;
        let mut written = 0usize;
        let poll = Duration::from_millis(1);
        while written < frames {
            let padding = self.client.client_current_padding()? as usize;
            if padding >= self.target_padding {
                thread::sleep(poll);
                continue;
            }
            let room = self.buffer_frames.saturating_sub(padding);
            let want = (frames - written)
                .min(self.target_padding - padding)
                .min(room);
            if want == 0 {
                thread::sleep(poll);
                continue;
            }
            let data = self.render.render_get_buffer(want as u32)?;
            for f in 0..want {
                let src = &produced[(written + f) * mix_ch..(written + f + 1) * mix_ch];
                // SAFETY: GetBuffer returned room for `want` frames in the mix format.
                let frame_ptr = unsafe { data.add(f * self.mix.block_align) };
                for (c, &v) in src.iter().enumerate() {
                    // SAFETY: channel `c` lies inside this frame.
                    let sample_ptr = unsafe { frame_ptr.add(c * self.mix.format.bytes()) };
                    encode_sample(v, self.mix.format, sample_ptr);
                }
            }
            self.render.render_release_buffer(want as u32, 0)?;
            written += want;
        }
        Ok(frames_in)
    }

    fn read(&self, _samples: &mut [i32]) -> io::Result<usize> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "WASAPI renderer cannot read",
        ))
    }

    fn prepare(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Discarding endpoint for the UA-101 → applications direction: `from_device`
/// paces itself on the USB capture ring, so writes return at once.
pub struct Discard {
    config: Config,
}

impl Discard {
    pub fn new(config: Config) -> io::Result<Self> {
        if config.channels == 0 || config.rate == 0 {
            return Err(bad_message("invalid bridge PCM configuration"));
        }
        Ok(Self { config })
    }
}

impl PcmIo for Discard {
    fn config(&self) -> Config {
        self.config
    }

    fn xruns(&self) -> u64 {
        0
    }

    fn write(&self, samples: &[i32]) -> io::Result<usize> {
        Ok(samples.len() / self.config.channels as usize)
    }

    fn read(&self, samples: &mut [i32]) -> io::Result<usize> {
        samples.fill(0);
        Ok(samples.len() / self.config.channels as usize)
    }

    fn prepare(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Captures `device` (or the default capture endpoint) for `seconds` and
/// prints the peak level per channel every 250 ms, to check which virtual
/// capture endpoint receives audio rendered to a given endpoint.
pub fn probe_capture(device: Option<&str>, seconds: u32, loopback: bool) -> io::Result<()> {
    let _com = ComInit::new()?;
    let enumerator = create_enumerator()?;
    let (flow, flow_name) = if loopback {
        (E_RENDER, "render loopback")
    } else {
        (E_CAPTURE, "capture")
    };
    let (name, endpoint) = find_endpoint(&enumerator, flow, device)?;
    let client = open_render_client(&name, &endpoint)?;
    let raw = client.client_mix_format()?;
    let mix = raw.parse()?;
    let flags = if loopback {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        0
    };
    client.client_initialize(raw.ptr(), flags, 100)?;
    let capture = client.client_service(&IID_IAUDIOCAPTURECLIENT)?;
    log::info!("{flow_name} of {name} for {seconds} s ({})", mix.describe());
    client.client_start()?;
    let result = (|| -> io::Result<()> {
        let end = Instant::now() + Duration::from_secs(u64::from(seconds));
        let mut peaks = vec![0f32; mix.channels];
        let mut next_report = Instant::now() + Duration::from_millis(250);
        while Instant::now() < end {
            loop {
                let frames = capture.capture_next_packet_size()?;
                if frames == 0 {
                    break;
                }
                let (data, frames, flags) = capture.capture_get_buffer()?;
                if frames == 0 {
                    capture.capture_release_buffer(0)?;
                    break;
                }
                if flags & AUDCLNT_BUFFERFLAGS_SILENT == 0 && !data.is_null() {
                    let n = frames as usize;
                    let bps = mix.format.bytes();
                    for f in 0..n {
                        // SAFETY: WASAPI guarantees `frames * block_align` bytes at `data`.
                        let frame_ptr = unsafe { data.add(f * mix.block_align) };
                        for (c, peak) in peaks.iter_mut().enumerate() {
                            // SAFETY: channel `c` lies inside this frame.
                            let sample_ptr = unsafe { frame_ptr.add(c * bps) };
                            let v = decode_sample(sample_ptr, mix.format).abs();
                            if v > *peak {
                                *peak = v;
                            }
                        }
                    }
                }
                capture.capture_release_buffer(frames)?;
            }
            if Instant::now() >= next_report {
                next_report += Duration::from_millis(250);
                let line = peaks
                    .iter()
                    .map(|p| format!("{p:.4}"))
                    .collect::<Vec<_>>()
                    .join(",");
                println!("{line}");
                peaks.fill(0.0);
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    })();
    client.client_stop();
    result
}

/// Plays a steady 440 Hz sine into `device` (or the default selection) for
/// `seconds`, to check the loopback path without another application.
pub fn play_tone(device: Option<&str>, seconds: u32) -> io::Result<()> {
    let _com = ComInit::new()?;
    let enumerator = create_enumerator()?;
    let (name, endpoint) = find_endpoint(&enumerator, E_RENDER, device)?;
    let client = open_render_client(&name, &endpoint)?;
    let raw = client.client_mix_format()?;
    let mix = raw.parse()?;
    client.client_initialize(raw.ptr(), 0, 100)?;
    let buffer_frames = client.client_get_buffer_size()? as usize;
    let render = client.client_service(&IID_IAUDIORENDERCLIENT)?;
    let rate = f64::from(mix.rate);
    let channels = mix.channels;
    let total = seconds as usize * mix.rate as usize;
    let poll = Duration::from_millis(5);
    log::info!(
        "playing a 440 Hz tone on {name} for {seconds} s ({})",
        mix.describe()
    );
    client.client_start()?;
    let result = (|| -> io::Result<()> {
        // Keep about half of the endpoint buffer queued, like an application.
        let target = (buffer_frames / 2).max(1);
        let mut written = 0usize;
        while written < total {
            let padding = client.client_current_padding()? as usize;
            let want = target.saturating_sub(padding).min(total - written);
            if want == 0 {
                thread::sleep(poll);
                continue;
            }
            let data = render.render_get_buffer(want as u32)?;
            for f in 0..want {
                let phase = std::f64::consts::TAU * 440.0 * (written + f) as f64 / rate;
                let v = (0.25 * phase.sin()) as f32;
                // SAFETY: GetBuffer returned room for `want` frames in the mix format.
                let frame_ptr = unsafe { data.add(f * mix.block_align) };
                for c in 0..channels {
                    // SAFETY: channel `c` lies inside this frame.
                    let sample_ptr = unsafe { frame_ptr.add(c * mix.format.bytes()) };
                    encode_sample(v, mix.format, sample_ptr);
                }
            }
            render.render_release_buffer(want as u32, 0)?;
            written += want;
        }
        // Let the endpoint consume what is queued before stopping it.
        let drain = Instant::now() + Duration::from_millis(500);
        while Instant::now() < drain && client.client_current_padding()? > 0 {
            thread::sleep(poll);
        }
        Ok(())
    })();
    client.client_stop();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_full_scale_floats() {
        assert_eq!(to_s32(0.0), 0);
        assert_eq!(to_s32(1.0), i32::MAX);
        assert_eq!(to_s32(-1.0), i32::MIN);
        assert!(to_s32(0.5) > 1_000_000_000);
    }

    #[test]
    fn encodes_and_decodes_pcm16() {
        let mut bytes = [0u8; 2];
        encode_sample(0.5, SampleFormat::Pcm16, bytes.as_mut_ptr());
        assert!((decode_sample(bytes.as_ptr(), SampleFormat::Pcm16) - 0.5).abs() < 0.001);
    }

    #[test]
    fn converts_pcm24_sign_extension() {
        let bytes = [0x00, 0x00, 0x80];
        assert_eq!(decode_sample(bytes.as_ptr(), SampleFormat::Pcm24), -1.0);
        let bytes = [0xff, 0xff, 0x7f];
        assert!((decode_sample(bytes.as_ptr(), SampleFormat::Pcm24) - 1.0).abs() < 1e-6);
    }
}
