// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// NVIDIA nvapi interface on Linux (undocumented).
// Based on reverse engineering work from the LACT project:
// https://github.com/ilya-zlobintsev/LACT (MIT License, Copyright 2023 Ilya Zlobintsev)

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, CStr};
use std::mem;
use std::ptr;

use log::{debug, info, warn};

const LIBRARY_NAME: &str = "libnvidia-api.so.1";
const QUERY_INTERFACE_FN: &[u8] = b"nvapi_QueryInterface\0";

#[allow(clippy::unreadable_literal)] // nvapi hash IDs are opaque identifiers.
mod query_ids {
    pub const INITIALIZE: u32 = 0x0150e828;
    pub const UNLOAD: u32 = 0xd22bdd7e;
    pub const ENUM_PHYSICAL_GPUS: u32 = 0xe5ac921f;
    pub const GET_BUS_ID: u32 = 0x1be0b8e5;
    pub const GET_THERMALS: u32 = 0x65fe3aad;
    // Channel info layout and hotspot selection follow LACT at 0e88b69d,
    // lact-daemon/src/server/gpu_controller/nvidia/nvapi.rs, which also has no fallback.
    pub const GET_THERM_CHANNEL_INFO: u32 = 0x0bc8163d;
    pub const GET_ERROR_MESSAGE: u32 = 0x6c2d048c;
    pub const REGISTER_OP: u32 = 0x2eb3c140;
}

const MAX_PHYSICAL_GPUS: usize = 64;
const SHORT_STRING_MAX: usize = 64;
const THERM_CHANNEL_COUNT: usize = 32;
const THERMALS_RESERVED_BYTES: usize = 32;
/// One channel descriptor in the channel info. Only the mask and primary indices are read.
const THERM_CHANNEL_DESCRIPTOR_BYTES: usize = 84;
const THERM_CHANNEL_TYPE_COUNT: usize = 5;
const THERM_CHANNEL_TYPE_HOTSPOT: usize = 1;
/// nvapi reports temperatures in Q8.8 fixed point, so Celsius is the raw value / 256.
const TEMP_SCALE_FACTOR: i32 = 256;
/// Valid temperature range for filtering (exclusive bounds).
const VALID_TEMP_RANGE: std::ops::Range<i32> = 1..255;

/// Aggregated hotspot register. Blackwell stopped publishing hotspot through the
/// thermals array, so on those cards it has to be read out of this register instead.
const REGISTER_OFFSET_HOTSPOT: u32 = 0x00ad_0aa0;
/// Batch length fixed by the nvapi ABI: the request encodes its own size in the version
/// field, so the array cannot be trimmed down to the single op we actually issue.
const REGISTER_OP_COUNT_MAX: usize = 256;
const REGISTER_OP_FLAG_READ: u16 = 1;
const REGISTER_OP_FLAG_32BIT: u16 = 4;
const REGISTER_OP_FLAG_TYPE_GLOBAL: u16 = 16;
const REGISTER_OP_FLAGS_HOTSPOT_READ: u16 =
    REGISTER_OP_FLAG_READ | REGISTER_OP_FLAG_32BIT | REGISTER_OP_FLAG_TYPE_GLOBAL;
/// The temperature sits in the low 16 bits of the register; the rest is unrelated state.
const REGISTER_TEMP_MASK: u64 = 0xFFFF;

// Compile-time invariant checks.
const _: () = assert!(THERM_CHANNEL_TYPE_HOTSPOT < THERM_CHANNEL_TYPE_COUNT);
const _: () = assert!(THERM_CHANNEL_COUNT <= i32::BITS as usize);
const _: () = assert!(MAX_PHYSICAL_GPUS <= u32::MAX as usize);
// A masked register read always fits an i32.
const _: () = assert!(REGISTER_TEMP_MASK <= i32::MAX as u64);
// Both request structs encode their own size in the low 16 bits of the version field.
const _: () = assert!(size_of::<NvApiThermals>() < u16::MAX as usize);
const _: () = assert!(size_of::<NvApiThermChannelInfo>() < u16::MAX as usize);
const _: () = assert!(size_of::<NvGpuRegisterOpData>() < u16::MAX as usize);

type NvHandle = *mut core::ffi::c_void;
type NvStatus = i32;
type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *const ();
type EnumGpusFn = unsafe extern "C" fn(*mut [NvHandle; MAX_PHYSICAL_GPUS], *mut u32) -> NvStatus;
type BusIdFn = unsafe extern "C" fn(NvHandle, *mut u32) -> NvStatus;
type ThermalsFn = unsafe extern "C" fn(NvHandle, *mut NvApiThermals) -> NvStatus;
type ThermChannelInfoFn = unsafe extern "C" fn(NvHandle, *mut NvApiThermChannelInfo) -> NvStatus;
type RegisterOpFn = unsafe extern "C" fn(NvHandle, *mut NvGpuRegisterOpData) -> NvStatus;

#[repr(C)]
struct NvApiThermals {
    version: u32,
    mask: i32,
    reserved: [u8; THERMALS_RESERVED_BYTES],
    temperatures: [i32; THERM_CHANNEL_COUNT],
}

impl NvApiThermals {
    fn new(mask: i32) -> Self {
        Self {
            version: make_version(size_of::<Self>(), 2),
            mask,
            reserved: [0; THERMALS_RESERVED_BYTES],
            temperatures: [0; THERM_CHANNEL_COUNT],
        }
    }

    fn temp_celsius(&self, channel: usize) -> Option<f64> {
        scaled_temp_celsius(*self.temperatures.get(channel)?)
    }
}

/// The driver's map of a GPU's thermal channels: which it reports, and which one is primary
/// for each sensor type.
#[repr(C)]
struct NvApiThermChannelInfo {
    version: u32,
    mask: i32,
    reserved: [u8; THERMALS_RESERVED_BYTES],
    channels: [[u8; THERM_CHANNEL_DESCRIPTOR_BYTES]; THERM_CHANNEL_COUNT],
    primary_channel_index: [u8; THERM_CHANNEL_TYPE_COUNT],
}

impl NvApiThermChannelInfo {
    fn new() -> Self {
        Self {
            version: make_version(size_of::<Self>(), 2),
            mask: 0,
            reserved: [0; THERMALS_RESERVED_BYTES],
            channels: [[0; THERM_CHANNEL_DESCRIPTOR_BYTES]; THERM_CHANNEL_COUNT],
            primary_channel_index: [u8::MAX; THERM_CHANNEL_TYPE_COUNT],
        }
    }

    fn hotspot_channel(&self) -> Option<usize> {
        let channel = usize::from(self.primary_channel_index[THERM_CHANNEL_TYPE_HOTSPOT]);
        if channel >= THERM_CHANNEL_COUNT {
            return None;
        }
        if (self.mask >> channel) & 1 == 0 {
            return None;
        }
        Some(channel)
    }
}

/// One entry of an nvapi register-op batch, laid out as the driver expects it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NvGpuRegisterOp {
    flags: u16,
    /// Per-op result. Not consulted: the temperature range check rejects a bad read.
    status: u16,
    offset: u32,
    /// Only meaningful for writes, which this daemon never issues.
    write_mask: u64,
    value: u64,
}

#[repr(C)]
struct NvGpuRegisterOpData {
    version: u32,
    op_count: u32,
    ops: [NvGpuRegisterOp; REGISTER_OP_COUNT_MAX],
}

impl NvGpuRegisterOpData {
    /// A batch holding a single 32-bit global read of `offset`; the rest stays zeroed.
    fn new_read(offset: u32) -> Self {
        let mut data = Self {
            version: make_version(size_of::<Self>(), 1),
            op_count: 1,
            ops: [NvGpuRegisterOp::default(); REGISTER_OP_COUNT_MAX],
        };
        data.ops[0] = NvGpuRegisterOp {
            flags: REGISTER_OP_FLAGS_HOTSPOT_READ,
            offset,
            ..Default::default()
        };
        data
    }
}

/// How one GPU's hotspot temperature has to be read. Resolved once at init so the
/// per-tick read is a straight dispatch with no capability probing.
enum HotspotSource {
    /// Pre-Blackwell: the hotspot channel of the nvapi thermals array, as the driver maps it.
    Thermals {
        read: ThermalsFn,
        mask: i32,
        channel: usize,
    },
    /// Blackwell and newer: read via the aggregated hotspot register. The request
    /// buffer is built once and reused, so a poll tick issues no new allocation.
    /// Boxed so the batch-sized buffer doesn't blow up every `HotspotSource`.
    Register {
        read: RegisterOpFn,
        request: Box<RefCell<NvGpuRegisterOpData>>,
    },
}

/// The nvapi entry points a hotspot read can go through; either may be unresolved.
struct HotspotFunctions {
    thermals: Option<ThermalsFn>,
    therm_channel_info: Option<ThermChannelInfoFn>,
    register_op: Option<RegisterOpFn>,
}

struct GpuEntry {
    handle: NvHandle,
    hotspot_source: HotspotSource,
}

pub struct NvApi {
    _lib: libloading::Library,
    query_interface: QueryInterfaceFn,
    gpu_entries: HashMap<u32, GpuEntry>,
}

impl NvApi {
    /// Attempts to load and initialize the nvapi library.
    /// `register_hotspot_buses` holds the PCI bus IDs of GPUs whose architecture keeps
    /// hotspot out of the thermals array (Blackwell and newer); those are probed for the
    /// register read path first.
    /// Returns None if the library is not available or initialization fails.
    pub fn try_init(register_hotspot_buses: &HashSet<u32>) -> Option<Self> {
        let lib = load_library()?;
        let query_interface = load_query_interface(&lib)?;
        initialize_api(query_interface)?;
        let gpu_entries = enumerate_gpu_entries(query_interface, register_hotspot_buses)?;
        info!(
            "nvapi (undocumented GPU hotspot interface) initialized with {} GPU(s)",
            gpu_entries.len()
        );
        Some(Self {
            _lib: lib,
            query_interface,
            gpu_entries,
        })
    }

    /// Returns the hotspot/junction temperature for the GPU at the given PCI bus ID.
    pub fn get_hotspot_temp(&self, pci_bus: u32) -> Option<f64> {
        let entry = self.gpu_entries.get(&pci_bus)?;
        match &entry.hotspot_source {
            HotspotSource::Thermals {
                read,
                mask,
                channel,
            } => read_thermals_hotspot(self.query_interface, *read, entry.handle, *mask, *channel),
            HotspotSource::Register { read, request } => {
                read_register_hotspot(self.query_interface, *read, entry.handle, request)
            }
        }
    }
}

impl Drop for NvApi {
    fn drop(&mut self) {
        if let Some(unload_fn) = query_fn::<unsafe extern "C" fn() -> NvStatus>(
            self.query_interface,
            query_ids::UNLOAD,
            "Unload",
        ) {
            // SAFETY: Unload is called once during drop to release nvapi resources.
            unsafe {
                unload_fn();
            }
        }
    }
}

/// Reads the hotspot out of the nvapi thermals array (pre-Blackwell path).
fn read_thermals_hotspot(
    query_interface: QueryInterfaceFn,
    thermals_fn: ThermalsFn,
    handle: NvHandle,
    mask: i32,
    channel: usize,
) -> Option<f64> {
    debug_assert!(channel < THERM_CHANNEL_COUNT);
    let mut thermals = NvApiThermals::new(mask);
    // SAFETY: thermals_fn was resolved once at init and is a validated nvapi
    // function pointer. The NvApiThermals struct is #[repr(C)] with correct
    // version encoding, matching the nvapi ABI.
    let status = unsafe { thermals_fn(handle, &raw mut thermals) };
    if status != 0 {
        debug!(
            "nvapi GetThermals failed: {}",
            error_message(query_interface, status)
        );
        return None;
    }
    thermals.temp_celsius(channel)
}

/// Reads the aggregated hotspot register (Blackwell and newer path).
fn read_register_hotspot(
    query_interface: QueryInterfaceFn,
    register_op_fn: RegisterOpFn,
    handle: NvHandle,
    request: &RefCell<NvGpuRegisterOpData>,
) -> Option<f64> {
    let raw_value = read_register(query_interface, register_op_fn, handle, request)?;
    register_temp_celsius(raw_value)
}

/// Issues the request's single 32-bit global register read and returns the raw value.
/// `request` is reused across calls: only its `value`/`status` op fields change per read.
fn read_register(
    query_interface: QueryInterfaceFn,
    register_op_fn: RegisterOpFn,
    handle: NvHandle,
    request: &RefCell<NvGpuRegisterOpData>,
) -> Option<u64> {
    let mut data = request.borrow_mut();
    // SAFETY: register_op_fn was resolved once at init and is a validated nvapi
    // function pointer. NvGpuRegisterOpData is #[repr(C)] with the version field
    // encoding its own size, which is how the driver validates the layout.
    let status = unsafe { register_op_fn(handle, &raw mut *data) };
    if status != 0 {
        debug!(
            "nvapi register read of {:#x} failed: {}",
            data.ops[0].offset,
            error_message(query_interface, status)
        );
        return None;
    }
    debug_assert_eq!(data.op_count, 1, "nvapi altered the size of a read batch");
    Some(data.ops[0].value)
}

/// Decodes the temperature out of a raw register read. The reading occupies the low 16
/// bits in the same fixed-point encoding the thermals array uses; the upper bits carry
/// unrelated state and are masked off.
fn register_temp_celsius(raw_value: u64) -> Option<f64> {
    // Cannot fail: REGISTER_TEMP_MASK is asserted to fit an i32 above.
    let masked_value = i32::try_from(raw_value & REGISTER_TEMP_MASK).ok()?;
    scaled_temp_celsius(masked_value)
}

/// Converts a fixed-point nvapi reading to Celsius, rejecting values outside the
/// plausible range. Both read paths share this: hardware lies, and an unpopulated
/// sensor reads back as zero or saturated.
fn scaled_temp_celsius(raw_value: i32) -> Option<f64> {
    let temp_celsius = raw_value / TEMP_SCALE_FACTOR;
    if VALID_TEMP_RANGE.contains(&temp_celsius) {
        return Some(f64::from(temp_celsius));
    }
    None
}

/// nvapi request structs carry a version that packs the struct size together with the
/// ABI revision, which is how the driver validates the layout it was handed.
#[allow(clippy::cast_possible_truncation)] // Both struct sizes are asserted to fit above.
const fn make_version(size_bytes: usize, revision: u32) -> u32 {
    (size_bytes as u32) | (revision << 16)
}

/// Loads the nvapi shared library.
fn load_library() -> Option<libloading::Library> {
    // SAFETY: Loading a shared library is inherently unsafe. The library name is a
    // known NVIDIA driver component; the OS linker resolves and loads it.
    unsafe { libloading::Library::new(LIBRARY_NAME) }
        .inspect_err(|err| {
            info!(
                "GPU hotspot temperatures are not shown: nvapi, the undocumented interface for \
                 them, is not available: {err}"
            );
        })
        .ok()
}

/// Resolves the `nvapi_QueryInterface` entry point from the loaded library.
fn load_query_interface(lib: &libloading::Library) -> Option<QueryInterfaceFn> {
    // SAFETY: QUERY_INTERFACE_FN is a null-terminated symbol name. The returned
    // function pointer is valid for the lifetime of the library.
    unsafe {
        let sym = lib
            .get::<QueryInterfaceFn>(QUERY_INTERFACE_FN)
            .inspect_err(|err| warn!("nvapi (undocumented GPU hotspot interface) QueryInterface symbol not found: {err}"))
            .ok()?;
        Some(*sym)
    }
}

/// Calls nvapi Initialize. Returns None on failure.
fn initialize_api(query_interface: QueryInterfaceFn) -> Option<()> {
    let init_fn = query_fn::<unsafe extern "C" fn() -> NvStatus>(
        query_interface,
        query_ids::INITIALIZE,
        "Initialize",
    )?;
    // SAFETY: init_fn is a validated nvapi function pointer for the Initialize call.
    let status = unsafe { init_fn() };
    if status != 0 {
        warn!(
            "nvapi (undocumented GPU hotspot interface) Initialize failed: {}",
            error_message(query_interface, status)
        );
        return None;
    }
    Some(())
}

/// Builds the bus ID to GPU entry map.
/// Returns None if no GPU can report a hotspot temperature.
fn enumerate_gpu_entries(
    query_interface: QueryInterfaceFn,
    register_hotspot_buses: &HashSet<u32>,
) -> Option<HashMap<u32, GpuEntry>> {
    let enum_fn = query_fn::<EnumGpusFn>(
        query_interface,
        query_ids::ENUM_PHYSICAL_GPUS,
        "EnumPhysicalGPUs",
    )?;
    let bus_id_fn = query_fn::<BusIdFn>(query_interface, query_ids::GET_BUS_ID, "GetBusId")?;
    let functions = resolve_hotspot_functions(query_interface, register_hotspot_buses);

    let mut handles = [ptr::null_mut(); MAX_PHYSICAL_GPUS];
    let mut count: u32 = 0;
    // SAFETY: enum_fn writes into the fixed-size handles array and count.
    // Both are stack-allocated with known sizes matching the nvapi ABI.
    let status = unsafe { enum_fn(&raw mut handles, &raw mut count) };
    if status != 0 {
        warn!(
            "nvapi (undocumented GPU hotspot interface) EnumPhysicalGPUs failed: {}",
            error_message(query_interface, status)
        );
        return None;
    }

    // Clamp count to array bounds (defensive against driver bugs).
    let gpu_count = (count as usize).min(MAX_PHYSICAL_GPUS);
    debug_assert!(gpu_count <= handles.len());
    let gpu_entries = collect_gpu_entries(
        query_interface,
        bus_id_fn,
        &functions,
        &handles[..gpu_count],
        register_hotspot_buses,
    );
    if gpu_entries.is_empty() {
        info!("nvapi (undocumented GPU hotspot interface): no GPU reports a hotspot temperature");
        return None;
    }
    Some(gpu_entries)
}

/// Resolves both read paths up front. The register op is only looked up when some GPU
/// actually needs it, so drivers without it stay quiet on the common path.
fn resolve_hotspot_functions(
    query_interface: QueryInterfaceFn,
    register_hotspot_buses: &HashSet<u32>,
) -> HotspotFunctions {
    let thermals = query_fn::<ThermalsFn>(query_interface, query_ids::GET_THERMALS, "GetThermals");
    let therm_channel_info = query_fn::<ThermChannelInfoFn>(
        query_interface,
        query_ids::GET_THERM_CHANNEL_INFO,
        "GetThermChannelInfo",
    );
    if register_hotspot_buses.is_empty() {
        return HotspotFunctions {
            thermals,
            therm_channel_info,
            register_op: None,
        };
    }
    HotspotFunctions {
        thermals,
        therm_channel_info,
        register_op: query_fn::<RegisterOpFn>(
            query_interface,
            query_ids::REGISTER_OP,
            "RegisterOp",
        ),
    }
}

/// Maps each enumerated GPU handle onto its PCI bus and the hotspot read path it needs.
/// A GPU with no working path is left out, so a later lookup simply finds nothing.
fn collect_gpu_entries(
    query_interface: QueryInterfaceFn,
    bus_id_fn: BusIdFn,
    functions: &HotspotFunctions,
    handles: &[NvHandle],
    register_hotspot_buses: &HashSet<u32>,
) -> HashMap<u32, GpuEntry> {
    debug_assert!(handles.len() <= MAX_PHYSICAL_GPUS);
    let mut gpu_entries = HashMap::with_capacity(handles.len());
    for handle in handles {
        let mut bus_id: u32 = 0;
        // SAFETY: bus_id_fn writes a u32 bus ID through the provided pointer.
        let status = unsafe { bus_id_fn(*handle, &raw mut bus_id) };
        if status != 0 {
            debug!(
                "nvapi GetBusId failed for a GPU: {}",
                error_message(query_interface, status)
            );
            continue;
        }
        let prefers_register = register_hotspot_buses.contains(&bus_id);
        match resolve_hotspot_source(query_interface, functions, *handle, prefers_register) {
            Some(hotspot_source) => {
                gpu_entries.insert(
                    bus_id,
                    GpuEntry {
                        handle: *handle,
                        hotspot_source,
                    },
                );
            }
            None => debug!("nvapi GPU at bus {bus_id} reports no readable hotspot sensor"),
        }
    }
    gpu_entries
}

/// Picks the read path for one GPU: register first when `prefers_register`, else the
/// thermals array. A failed probe falls back to thermals, so a wrong guess is cheap.
fn resolve_hotspot_source(
    query_interface: QueryInterfaceFn,
    functions: &HotspotFunctions,
    handle: NvHandle,
    prefers_register: bool,
) -> Option<HotspotSource> {
    if prefers_register {
        if let Some(read) = functions.register_op {
            let request = Box::new(RefCell::new(NvGpuRegisterOpData::new_read(
                REGISTER_OFFSET_HOTSPOT,
            )));
            if read_register_hotspot(query_interface, read, handle, &request).is_some() {
                return Some(HotspotSource::Register { read, request });
            }
            debug!("nvapi hotspot register unreadable, falling back to the thermals array");
        }
    }
    let read = functions.thermals?;
    let info = read_therm_channel_info(query_interface, functions.therm_channel_info?, handle)?;
    let Some(channel) = info.hotspot_channel() else {
        debug!("nvapi reports no hotspot channel, mask {:#x}", info.mask);
        return None;
    };
    assert!(channel < THERM_CHANNEL_COUNT);
    assert_eq!((info.mask >> channel) & 1, 1);
    let mut thermals = NvApiThermals::new(info.mask);
    // SAFETY: read was resolved for GetThermals and writes into the #[repr(C)]
    // NvApiThermals struct, which has correct version encoding and is stack-allocated.
    let status = unsafe { read(handle, &raw mut thermals) };
    if status != 0 {
        debug!(
            "nvapi thermals not supported for GPU: {}",
            error_message(query_interface, status)
        );
        return None;
    }
    debug!(
        "nvapi thermals mask {:#x}, hotspot channel {channel}",
        info.mask
    );
    Some(HotspotSource::Thermals {
        read,
        mask: info.mask,
        channel,
    })
}

/// Asks the driver which thermal channels a GPU reports, the mask a thermals read must carry.
fn read_therm_channel_info(
    query_interface: QueryInterfaceFn,
    therm_channel_info_fn: ThermChannelInfoFn,
    handle: NvHandle,
) -> Option<NvApiThermChannelInfo> {
    let mut info = NvApiThermChannelInfo::new();
    // SAFETY: therm_channel_info_fn writes into the #[repr(C)] NvApiThermChannelInfo struct,
    // whose version encodes its size, which is how the driver validates the layout.
    let status = unsafe { therm_channel_info_fn(handle, &raw mut info) };
    if status != 0 {
        debug!(
            "nvapi thermal channel info failed for GPU: {}",
            error_message(query_interface, status)
        );
        return None;
    }
    Some(info)
}

/// Resolves a function pointer from `nvapi_QueryInterface` by hash ID.
fn query_fn<F>(query_interface: QueryInterfaceFn, id: u32, name: &str) -> Option<F> {
    // SAFETY: query_interface is a validated symbol from the nvapi library.
    // The returned pointer is transmuted to the caller-specified function type,
    // which must match the nvapi ABI for the given query ID.
    let ptr = unsafe { query_interface(id) };
    if ptr.is_null() {
        warn!(
            "nvapi (undocumented GPU hotspot interface) {name} function not found (query {id:#x})"
        );
        return None;
    }
    Some(unsafe { mem::transmute_copy(&ptr) })
}

/// Gets a human-readable error message from the nvapi driver.
fn error_message(query_interface: QueryInterfaceFn, status: NvStatus) -> String {
    let Some(error_fn) =
        query_fn::<unsafe extern "C" fn(NvStatus, *mut [c_char; SHORT_STRING_MAX]) -> NvStatus>(
            query_interface,
            query_ids::GET_ERROR_MESSAGE,
            "GetErrorMessage",
        )
    else {
        return format!("status {status:#x}");
    };

    let mut error_text = [0 as c_char; SHORT_STRING_MAX];
    // SAFETY: error_fn writes a null-terminated C string into the fixed-size buffer.
    let result = unsafe { error_fn(status, &raw mut error_text) };
    if result != 0 {
        return format!("status {status:#x}");
    }

    // SAFETY: The buffer was zero-initialized and written by nvapi with a
    // null-terminated string. from_ptr reads until the first null byte.
    let msg = unsafe { CStr::from_ptr(error_text.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    format!("{msg} ({status:#x})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// The driver validates the request layout byte for byte, so a silent change to
    /// either struct would be rejected, or worse misread, at runtime. Pin the sizes and
    /// field offsets the nvapi ABI dictates.
    #[test]
    fn register_op_structs_match_the_nvapi_abi() {
        assert_eq!(size_of::<NvGpuRegisterOp>(), 24);
        assert_eq!(offset_of!(NvGpuRegisterOp, flags), 0);
        assert_eq!(offset_of!(NvGpuRegisterOp, status), 2);
        assert_eq!(offset_of!(NvGpuRegisterOp, offset), 4);
        assert_eq!(offset_of!(NvGpuRegisterOp, write_mask), 8);
        assert_eq!(offset_of!(NvGpuRegisterOp, value), 16);

        let ops_size = 24 * REGISTER_OP_COUNT_MAX;
        assert_eq!(size_of::<NvGpuRegisterOpData>(), 8 + ops_size);
        assert_eq!(offset_of!(NvGpuRegisterOpData, version), 0);
        assert_eq!(offset_of!(NvGpuRegisterOpData, op_count), 4);
        assert_eq!(offset_of!(NvGpuRegisterOpData, ops), 8);
    }

    /// A request the driver accepts has to declare exactly one op, flagged as a 32-bit
    /// global read, with every unused slot left zeroed. Build one and inspect it.
    #[test]
    fn register_read_request_holds_one_global_32bit_read() {
        let data = NvGpuRegisterOpData::new_read(REGISTER_OFFSET_HOTSPOT);
        let expected_version = make_version(size_of::<NvGpuRegisterOpData>(), 1);
        assert_eq!(data.version, expected_version);
        assert_eq!(data.op_count, 1);
        assert_eq!(data.ops[0].offset, REGISTER_OFFSET_HOTSPOT);
        assert_eq!(data.ops[0].flags, 21); // read | 32-bit | global
        assert_eq!(data.ops[0].value, 0);
        assert_eq!(data.ops[0].write_mask, 0);
        assert!(data.ops[1..].iter().all(|op| op.flags == 0));
        assert!(data.ops[1..].iter().all(|op| op.offset == 0));
    }

    /// The version field packs the struct size with the ABI revision. Both request
    /// structs depend on it, so check the packing against the size it encodes.
    #[test]
    fn version_packs_size_with_revision() {
        assert_eq!(make_version(0x1808, 1), 0x0001_1808);
        assert_eq!(make_version(0xB0, 2), 0x0002_00B0);
        let thermals = NvApiThermals::new(1);
        let thermals_size = u32::try_from(size_of::<NvApiThermals>()).unwrap();
        assert_eq!(thermals.version & 0xFFFF, thermals_size);
        assert_eq!(thermals.version >> 16, 2);
    }

    /// Positive space: readings inside the plausible range decode to Celsius, truncating
    /// the fractional part of the fixed-point value.
    #[test]
    fn valid_fixed_point_readings_decode_to_celsius() {
        assert_eq!(scaled_temp_celsius(45 * TEMP_SCALE_FACTOR), Some(45.));
        assert_eq!(scaled_temp_celsius(TEMP_SCALE_FACTOR), Some(1.));
        assert_eq!(scaled_temp_celsius(254 * TEMP_SCALE_FACTOR), Some(254.));
        // 45.5C truncates down rather than rounding up.
        assert_eq!(scaled_temp_celsius(45 * TEMP_SCALE_FACTOR + 128), Some(45.));
    }

    /// Negative space: an absent or saturated sensor must not surface as a temperature.
    /// Zero, the 255 ceiling, anything above it, and negatives are all rejected.
    #[test]
    fn implausible_readings_are_rejected() {
        assert_eq!(scaled_temp_celsius(0), None);
        assert_eq!(scaled_temp_celsius(TEMP_SCALE_FACTOR - 1), None); // 0.99C
        assert_eq!(scaled_temp_celsius(255 * TEMP_SCALE_FACTOR), None);
        assert_eq!(scaled_temp_celsius(i32::MAX), None);
        assert_eq!(scaled_temp_celsius(-TEMP_SCALE_FACTOR), None);
        assert_eq!(scaled_temp_celsius(i32::MIN), None);
    }

    /// The register carries unrelated state above the temperature, so decoding has to
    /// mask it off. Feed values with the upper bits set and confirm only the low word
    /// is read.
    #[test]
    fn register_decoding_masks_off_the_upper_bits() {
        assert_eq!(register_temp_celsius(0x2D00), Some(45.));
        assert_eq!(register_temp_celsius(0xDEAD_BEEF_0000_2D00), Some(45.));
        // Upper bits alone leave no temperature behind.
        assert_eq!(register_temp_celsius(0xDEAD_BEEF_0000_0000), None);
        assert_eq!(register_temp_celsius(u64::MAX), None); // Low word 0xFFFF is 255C.
    }

    /// The driver validates both thermals structs by the size packed into their version, and
    /// the channel tables sit at fixed offsets. Pin the layout LACT reads on hardware.
    #[test]
    fn thermals_structs_match_the_nvapi_abi() {
        assert_eq!(size_of::<NvApiThermals>(), 168);
        assert_eq!(offset_of!(NvApiThermals, mask), 4);
        assert_eq!(offset_of!(NvApiThermals, temperatures), 40);

        assert_eq!(size_of::<NvApiThermChannelInfo>(), 2736);
        assert_eq!(offset_of!(NvApiThermChannelInfo, mask), 4);
        assert_eq!(offset_of!(NvApiThermChannelInfo, channels), 40);
        assert_eq!(
            offset_of!(NvApiThermChannelInfo, primary_channel_index),
            2728
        );
        let info = NvApiThermChannelInfo::new();
        assert_eq!(info.version, 0x0002_0AB0);
    }

    /// Positive space: the hotspot is the channel the driver names primary for that type,
    /// as long as the driver reports that channel. The top bit of the mask counts too.
    #[test]
    fn hotspot_channel_is_the_primary_one_the_driver_reports() {
        let mut info = NvApiThermChannelInfo::new();
        info.mask = 0b1011;
        info.primary_channel_index[THERM_CHANNEL_TYPE_HOTSPOT] = 3;
        assert_eq!(info.hotspot_channel(), Some(3));
        info.primary_channel_index[THERM_CHANNEL_TYPE_HOTSPOT] = 0;
        assert_eq!(info.hotspot_channel(), Some(0));
        info.mask = i32::MIN;
        info.primary_channel_index[THERM_CHANNEL_TYPE_HOTSPOT] = 31;
        assert_eq!(info.hotspot_channel(), Some(31));
    }

    /// Negative space: no hotspot when the driver leaves the slot unset, names a channel its
    /// mask leaves out, or names one past the table.
    #[test]
    fn hotspot_channel_is_none_unless_the_driver_reports_it() {
        let mut info = NvApiThermChannelInfo::new();
        info.mask = -1;
        assert_eq!(info.hotspot_channel(), None);
        info.mask = 0b1011;
        info.primary_channel_index[THERM_CHANNEL_TYPE_HOTSPOT] = 2;
        assert_eq!(info.hotspot_channel(), None);
        info.mask = -1;
        info.primary_channel_index[THERM_CHANNEL_TYPE_HOTSPOT] = 32;
        assert_eq!(info.hotspot_channel(), None);
    }

    /// Fill a channel's neighbours with different values to prove the accessor reads that
    /// channel and no other, and that a channel past the table reads nothing.
    #[test]
    fn thermals_reads_the_given_channel() {
        let mut thermals = NvApiThermals::new(0xF);
        thermals.temperatures[3] = 61 * TEMP_SCALE_FACTOR;
        thermals.temperatures[2] = 39 * TEMP_SCALE_FACTOR;
        thermals.temperatures[4] = 72 * TEMP_SCALE_FACTOR;
        assert_eq!(thermals.temp_celsius(3), Some(61.));
        assert_eq!(thermals.temp_celsius(THERM_CHANNEL_COUNT), None);
    }

    /// A fresh thermals request carries the caller's mask and no stale readings, so an
    /// unsupported slot cannot be mistaken for a real temperature.
    #[test]
    fn thermals_request_starts_zeroed() {
        let thermals = NvApiThermals::new(0x1F);
        assert_eq!(thermals.mask, 0x1F);
        assert!(thermals.temperatures.iter().all(|value| *value == 0));
        assert!((0..THERM_CHANNEL_COUNT).all(|channel| thermals.temp_celsius(channel).is_none()));
    }
}
