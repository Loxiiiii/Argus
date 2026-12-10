//! GPU telemetry from NVML (`nvml.dll`, which the
//! driver installs in System32). WDDM's adapter perf data leaves power empty
//! on NVIDIA cards and only ever gives it as a share of the budget. Loaded from
//! System32 only, never from the application or working directory; without an
//! NVIDIA driver it is simply absent. NVML needs no administrator rights.

use crate::diagnostics::{startup_native, startup_phase};
use std::collections::HashSet;
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_IMAGE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    VirtualUnlock,
};
use windows::Win32::System::ProcessStatus::{EnumProcessModules, GetModuleInformation, MODULEINFO};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::{PCSTR, s, w};

type Device = *mut c_void;
type Pci = (u32, u32, u32);
type Return = i32;
const SUCCESS: Return = 0;
/// `NVML_ERROR_GPU_IS_LOST` (TDR, eGPU removal, or driver reset).
const GPU_IS_LOST: Return = 15;
const TEMPERATURE_GPU: u32 = 0;
const CLOCK_GRAPHICS: u32 = 0;
const CLOCK_MEM: u32 = 2;
const NAME_BUFFER_SIZE: usize = 96;

/// `nvmlPciInfo_t` as filled by `nvmlDeviceGetPciInfo_v3`.
#[repr(C)]
#[derive(Default)]
struct PciInfo {
    bus_id_legacy: [u8; 16],
    domain: u32,
    bus: u32,
    device: u32,
    pci_device_id: u32,
    pci_sub_system_id: u32,
    bus_id: [u8; 32],
}

type Query = unsafe extern "C" fn(Device, *mut u32) -> Return;
type SensorQuery = unsafe extern "C" fn(Device, u32, *mut u32) -> Return;
type NameQuery = unsafe extern "C" fn(Device, *mut c_char, u32) -> Return;
type MemoryQuery = unsafe extern "C" fn(Device, *mut Memory) -> Return;

/// The original nvmlMemory_t, in bytes, as filled by nvmlDeviceGetMemoryInfo.
#[repr(C)]
#[derive(Default)]
pub(super) struct Memory {
    pub total: u64,
    free: u64,
    pub used: u64,
}

pub(super) struct Inventory {
    pub pci: Pci,
    pub name: Option<String>,
    pub total_memory: Option<u64>,
    pub clock_max_mhz: Option<f32>,
}

#[derive(Default)]
struct DeviceQueries {
    name: Option<NameQuery>,
    memory: Option<MemoryQuery>,
    temperature: Option<SensorQuery>,
    clock: Option<SensorQuery>,
    max_clock: Option<SensorQuery>,
    fan: Option<Query>,
}

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: u32,
    memory: u32,
}
type UtilizationQuery = unsafe extern "C" fn(Device, *mut Utilization) -> Return;

type DeviceCount = unsafe extern "C" fn(*mut u32) -> Return;
type DeviceByIndex = unsafe extern "C" fn(u32, *mut Device) -> Return;
type DevicePciInfo = unsafe extern "C" fn(Device, *mut PciInfo) -> Return;

pub(crate) struct Nvml {
    count: DeviceCount,
    by_index: DeviceByIndex,
    pci_info: DevicePciInfo,
    power_usage: Query,
    power_limit: Query,
    utilization: Option<UtilizationQuery>,
    queries: DeviceQueries,
    /// PCI bus and device number of each GPU NVML manages.
    devices: Vec<(u32, u32, u32, Device)>,
    gpu_lost: AtomicBool,
}

// NVML is thread-safe and its device handles stay valid for the process.
unsafe impl Send for Nvml {}

/// Looks up an export and casts it to the function type it is documented with.
unsafe fn export<F: Copy>(module: windows::Win32::Foundation::HMODULE, name: PCSTR) -> Option<F> {
    let f = unsafe { GetProcAddress(module, name) }?;
    debug_assert_eq!(size_of::<F>(), size_of_val(&f));
    Some(unsafe { std::mem::transmute_copy(&f) })
}

impl Nvml {
    pub fn load() -> Option<Self> {
        let library = startup_phase("nvml.load-library", || unsafe {
            LoadLibraryExW(w!("nvml.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
        });
        log::info!(target: "argus_startup", "phase=nvml.library-result; status=0x{:08X}", library.as_ref().err().map_or(0, |error| error.code().0 as u32));
        let module = library.ok()?;
        unsafe {
            let init: unsafe extern "C" fn() -> Return = export(module, s!("nvmlInit_v2"))?;
            let count: unsafe extern "C" fn(*mut u32) -> Return =
                export(module, s!("nvmlDeviceGetCount_v2"))?;
            let by_index: unsafe extern "C" fn(u32, *mut Device) -> Return =
                export(module, s!("nvmlDeviceGetHandleByIndex_v2"))?;
            let pci_info: unsafe extern "C" fn(Device, *mut PciInfo) -> Return =
                export(module, s!("nvmlDeviceGetPciInfo_v3"))?;
            let power_usage: Query = export(module, s!("nvmlDeviceGetPowerUsage"))?;
            let power_limit: Query = export(module, s!("nvmlDeviceGetEnforcedPowerLimit"))?;
            let utilization = export(module, s!("nvmlDeviceGetUtilizationRates"));
            let queries = DeviceQueries {
                name: export(module, s!("nvmlDeviceGetName")),
                memory: export(module, s!("nvmlDeviceGetMemoryInfo")),
                temperature: export(module, s!("nvmlDeviceGetTemperature")),
                clock: export(module, s!("nvmlDeviceGetClockInfo")),
                max_clock: export(module, s!("nvmlDeviceGetMaxClockInfo")),
                fan: export(module, s!("nvmlDeviceGetFanSpeed")),
            };
            // Initialized for the rest of the process; NVML is never shut down.
            if startup_native("nvml.init", 0, 0, || init()) != SUCCESS {
                return None;
            }
            let devices = enumerate_devices(count, by_index, pci_info)?;
            let released = startup_phase("nvml.release-startup-pages", release_startup_pages);
            log::info!(target: "argus_startup", "phase=nvml.released-pages; kib={}", released / 1024);
            Some(Self {
                count,
                by_index,
                pci_info,
                power_usage,
                power_limit,
                utilization,
                queries,
                devices,
                gpu_lost: AtomicBool::new(false),
            })
        }
    }

    /// Re-enumerates NVML device handles after driver reset / TDR or eGPU change.
    pub fn refresh(&mut self) {
        self.gpu_lost.store(false, Ordering::Relaxed);
        match unsafe { enumerate_devices(self.count, self.by_index, self.pci_info) } {
            Some(devices) => self.devices = devices,
            None => self.devices.clear(),
        }
    }

    pub fn take_gpu_lost(&self) -> bool {
        self.gpu_lost.swap(false, Ordering::Relaxed)
    }

    pub(super) fn probe_once() -> Option<usize> {
        let nvml = Self::load()?;
        for &(bus, device, function, _) in &nvml.devices {
            nvml.power(bus, device, function);
            nvml.utilization(bus, device, function);
            nvml.fan_percent((bus, device, function));
        }
        Some(nvml.devices.len())
    }

    /// Reads static metadata only for PCI addresses the caller does not manage.
    pub(super) fn inventory(
        &self,
        mut known: HashSet<Pci>,
    ) -> impl Iterator<Item = Inventory> + '_ {
        let addresses = self
            .devices
            .iter()
            .map(|&(bus, dev, func, _)| (bus, dev, func));
        addresses.filter_map(move |pci| {
            known.insert(pci).then(|| Inventory {
                pci,
                name: self.name(pci),
                total_memory: self.memory(pci).map(|memory| memory.total),
                clock_max_mhz: self.sensor(
                    pci,
                    "nvml.max-clock",
                    self.queries.max_clock,
                    CLOCK_GRAPHICS,
                ),
            })
        })
    }

    fn handle(&self, (bus, dev, func): Pci) -> Option<Device> {
        self.devices
            .iter()
            .find_map(|&(b, d, f, handle)| ((b, d, f) == (bus, dev, func)).then_some(handle))
    }

    fn read<T>(
        &self,
        (bus, dev, func): Pci,
        phase: &'static str,
        selector: u32,
        mut value: T,
        query: impl FnOnce(&mut T) -> Return,
    ) -> Option<T> {
        let status = startup_native(phase, pci_key(bus, dev, func), selector, || {
            query(&mut value)
        });
        if status == GPU_IS_LOST {
            self.gpu_lost.store(true, Ordering::Relaxed);
        }
        (status == SUCCESS).then_some(value)
    }

    fn name(&self, pci: Pci) -> Option<String> {
        let query = self.queries.name?;
        let handle = self.handle(pci)?;
        let bytes = self.read(pci, "nvml.name", 0, [0; NAME_BUFFER_SIZE], |out| unsafe {
            query(handle, out.as_mut_ptr().cast(), NAME_BUFFER_SIZE as u32)
        })?;
        let name = CStr::from_bytes_until_nul(&bytes).ok()?.to_string_lossy();
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_owned())
    }

    pub(super) fn memory(&self, pci: Pci) -> Option<Memory> {
        let query = self.queries.memory?;
        let handle = self.handle(pci)?;
        self.read(pci, "nvml.memory", 0, Memory::default(), |out| unsafe {
            query(handle, out)
        })
        .filter(|memory| memory.total > 0 && memory.used <= memory.total)
    }

    fn sensor(
        &self,
        pci: Pci,
        phase: &'static str,
        query: Option<SensorQuery>,
        selector: u32,
    ) -> Option<f32> {
        let query = query?;
        let handle = self.handle(pci)?;
        self.read(pci, phase, selector, 0, |out| unsafe {
            query(handle, selector, out)
        })
        .map(|value| value as f32)
    }

    pub(super) fn temperature(&self, pci: Pci) -> Option<f32> {
        self.sensor(
            pci,
            "nvml.temperature",
            self.queries.temperature,
            TEMPERATURE_GPU,
        )
    }

    pub(super) fn clocks(&self, pci: Pci) -> (Option<f32>, Option<f32>) {
        (
            self.sensor(pci, "nvml.clock", self.queries.clock, CLOCK_GRAPHICS),
            self.sensor(pci, "nvml.clock", self.queries.clock, CLOCK_MEM),
        )
    }

    /// NVML returns percent of a product-specific fan speed, not RPM.
    fn fan_percent(&self, pci: Pci) -> Option<u32> {
        let query = self.queries.fan?;
        let handle = self.handle(pci)?;
        self.read(pci, "nvml.fan-percent", 0, 0, |out| unsafe {
            query(handle, out)
        })
    }

    /// Driver GPU-core activity, including CUDA workloads missing from WDDM nodes.
    /// Zero is valid; unsupported or invalid readings remain absent.
    pub fn utilization(&self, bus: u32, device: u32, function: u32) -> Option<f32> {
        let pci = (bus, device, function);
        let query = self.utilization?;
        let handle = self.handle(pci)?;
        let value = self.read(
            pci,
            "nvml.utilization",
            0,
            Utilization::default(),
            |out| unsafe { query(handle, out) },
        )?;
        (value.gpu <= 100).then_some(value.gpu as f32)
    }

    /// Board power draw and the limit the driver enforces, in watts.
    pub fn power(&self, bus: u32, device: u32, function: u32) -> (Option<f32>, Option<f32>) {
        let pci = (bus, device, function);
        let Some(handle) = self.handle(pci) else {
            return (None, None);
        };
        let read = |phase: &'static str, query: Query, allow_zero: bool| {
            let milliwatts = self.read(pci, phase, 0, 0, |out| unsafe { query(handle, out) })?;
            ((allow_zero || milliwatts > 0) && milliwatts <= 2_000_000)
                .then(|| milliwatts as f32 / 1000.0)
        };
        (
            read("nvml.power", self.power_usage, true),
            read("nvml.power-limit", self.power_limit, false),
        )
    }
}

unsafe fn enumerate_devices(
    count: DeviceCount,
    by_index: DeviceByIndex,
    pci_info: DevicePciInfo,
) -> Option<Vec<(u32, u32, u32, Device)>> {
    let mut n = 0;
    if startup_native("nvml.device-count", 0, 0, || unsafe { count(&mut n) }) != SUCCESS || n > 64 {
        return None;
    }
    Some(
        (0..n)
            .filter_map(|i| {
                let mut device = std::ptr::null_mut();
                let mut pci = PciInfo::default();
                if startup_native("nvml.device-handle", u64::from(i), 0, || unsafe {
                    by_index(i, &mut device)
                }) != SUCCESS
                    || startup_native("nvml.pci-info", u64::from(i), 0, || unsafe {
                        pci_info(device, &mut pci)
                    }) != SUCCESS
                    || pci.domain != 0
                {
                    return None;
                }
                let end = pci
                    .bus_id
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(pci.bus_id.len());
                let id = std::str::from_utf8(&pci.bus_id[..end]).ok()?;
                let function = u32::from_str_radix(id.rsplit_once('.')?.1, 16)
                    .ok()
                    .filter(|v| *v < 8)?;
                Some((pci.bus, pci.device, function, device))
            })
            .collect(),
    )
}

/// Removes the writable pages of NVML's images from the working set, once
/// NVML has started. Returns the size of the regions released.
///
/// The NVML that `System32\nvml.dll` loads from the driver store has a data
/// section of 20 MiB that `nvmlInit_v2` writes through: 20 MiB of private
/// working set, all but about 0.3 MiB of it zeros. The power and utilization
/// queries made afterwards come back to 48 KiB of it in ten minutes of
/// queries once a second (driver 32.0.16.2140, RTX 4060 Laptop), so the rest
/// would stay resident, unused, for the life of the process. `VirtualUnlock`
/// on pages that are not locked takes them out of the working set; Windows
/// compresses or pages them out, and a page touched again comes back.
fn release_startup_pages() -> usize {
    let process = unsafe { GetCurrentProcess() };
    let mut modules = [HMODULE::default(); 1024];
    let mut needed = 0;
    if unsafe {
        EnumProcessModules(
            process,
            modules.as_mut_ptr(),
            size_of_val(&modules) as u32,
            &mut needed,
        )
    }
    .is_err()
    {
        return 0;
    }
    let count = (needed as usize / size_of::<HMODULE>()).min(modules.len());
    let mut released = 0;
    for &module in &modules[..count] {
        let mut name = [0u16; 1024];
        let length = unsafe { GetModuleFileNameW(Some(module), &mut name) } as usize;
        let name = String::from_utf16_lossy(&name[..length.min(name.len())]);
        if !name.to_ascii_lowercase().ends_with("\\nvml.dll") {
            continue;
        }
        let mut info = MODULEINFO::default();
        if unsafe {
            GetModuleInformation(process, module, &mut info, size_of::<MODULEINFO>() as u32)
        }
        .is_err()
        {
            continue;
        }
        let start = info.lpBaseOfDll as usize;
        let end = start + info.SizeOfImage as usize;
        let mut at = start;
        while at < end {
            let mut region = MEMORY_BASIC_INFORMATION::default();
            if unsafe { VirtualQuery(Some(at as *const c_void), &mut region, size_of_val(&region)) }
                == 0
            {
                break;
            }
            if region.State == MEM_COMMIT
                && region.Type == MEM_IMAGE
                && (region.Protect == PAGE_READWRITE || region.Protect == PAGE_WRITECOPY)
            {
                // Reports ERROR_NOT_LOCKED once the pages have left the
                // working set: that is the expected outcome here.
                let _ = unsafe { VirtualUnlock(region.BaseAddress, region.RegionSize) };
                released += region.RegionSize;
            }
            let next = region.BaseAddress as usize + region.RegionSize;
            if next <= at {
                break;
            }
            at = next;
        }
    }
    released
}

fn pci_key(bus: u32, device: u32, function: u32) -> u64 {
    (u64::from(bus) << 32) | (u64::from(device) << 8) | u64::from(function)
}

#[cfg(test)]
mod tests {
    use super::*;
    unsafe extern "C" fn unavailable(_: Device, _: *mut u32) -> Return {
        3
    }
    unsafe extern "C" fn sample(device: Device, out: *mut Utilization) -> Return {
        let value = device as usize;
        if value == 999 {
            return 3;
        }
        unsafe {
            (*out).gpu = value as u32;
        }
        SUCCESS
    }
    fn fake_nvml(devices: Vec<(u32, u32, u32, Device)>) -> Nvml {
        unsafe extern "C" fn zero_count(_: *mut u32) -> Return {
            3
        }
        unsafe extern "C" fn no_device(_: u32, _: *mut Device) -> Return {
            3
        }
        unsafe extern "C" fn no_pci(_: Device, _: *mut PciInfo) -> Return {
            3
        }
        Nvml {
            count: zero_count,
            by_index: no_device,
            pci_info: no_pci,
            power_usage: unavailable,
            power_limit: unavailable,
            utilization: Some(sample),
            queries: DeviceQueries::default(),
            devices,
            gpu_lost: AtomicBool::new(false),
        }
    }

    #[test]
    fn driver_utilization_is_optional_bounded_and_matched_by_pci_address() {
        let mut nvml = fake_nvml(vec![(1, 0, 0, 100usize as Device)]);
        assert_eq!(nvml.utilization(1, 0, 0), Some(100.0));
        assert_eq!(nvml.utilization(2, 0, 0), None);
        nvml.devices[0].3 = std::ptr::null_mut();
        assert_eq!(nvml.utilization(1, 0, 0), Some(0.0));
        for value in [101usize, 999] {
            nvml.devices[0].3 = value as Device;
            assert_eq!(nvml.utilization(1, 0, 0), None);
        }
        nvml.utilization = None;
        assert_eq!(nvml.utilization(1, 0, 0), None);
    }

    #[test]
    fn inventory_excludes_graphics_pci_addresses_and_keeps_optional_metadata() {
        let mut nvml = fake_nvml(vec![
            (1, 0, 0, std::ptr::null_mut()),
            (9, 0, 0, std::ptr::null_mut()),
            (9, 0, 0, std::ptr::null_mut()),
            (9, 0, 1, std::ptr::null_mut()),
        ]);
        unsafe extern "C" fn memory(_: Device, out: *mut Memory) -> Return {
            unsafe {
                *out = Memory {
                    total: 16 << 30,
                    free: 14 << 30,
                    used: 2 << 30,
                };
            }
            SUCCESS
        }
        nvml.queries.memory = Some(memory);
        nvml.queries.fan = Some(unavailable);
        let devices: Vec<_> = nvml.inventory(HashSet::from([(1, 0, 0)])).collect();
        let addresses: Vec<_> = devices.iter().map(|gpu| gpu.pci).collect();
        assert_eq!(addresses, [(9, 0, 0), (9, 0, 1)]);
        assert_eq!(devices[0].name, None);
        assert_eq!(devices[0].total_memory, Some(16 << 30));
        assert_eq!(devices[0].clock_max_mhz, None);
        assert_eq!(
            nvml.memory((9, 0, 0)).map(|memory| memory.used),
            Some(2 << 30)
        );
        assert_eq!(nvml.temperature((9, 0, 0)), None);
        assert_eq!(nvml.fan_percent((9, 0, 0)), None);
        assert!(!nvml.take_gpu_lost());
    }

    #[test]
    fn unavailable_compute_sensor_requests_refresh_only_when_the_gpu_is_lost() {
        unsafe extern "C" fn lost(_: Device, _: u32, _: *mut u32) -> Return {
            GPU_IS_LOST
        }
        let mut nvml = fake_nvml(vec![(9, 0, 0, std::ptr::null_mut())]);
        assert_eq!(nvml.temperature((9, 0, 0)), None);
        assert!(!nvml.take_gpu_lost());
        nvml.queries.temperature = Some(lost);
        assert_eq!(nvml.temperature((9, 0, 0)), None);
        assert!(nvml.take_gpu_lost());
        assert!(!nvml.take_gpu_lost());
    }
}
