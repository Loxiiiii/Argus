//! Device-level samples for NVIDIA GPUs without a graphics adapter.

use std::sync::Arc;

use super::metadata::DriverProperties;
use super::{GpuInfo, GpuPowerSource, GpuStats, GpuUtilSource, Nvml, Pci};
use crate::hardware::nvml::Inventory;

pub(super) struct ComputeAdapter {
    pub(super) pci: Pci,
    info: Arc<GpuInfo>,
    clock_max_mhz: Option<f32>,
}

impl ComputeAdapter {
    pub(super) fn new(device: Inventory, driver: DriverProperties) -> Self {
        let (bus, dev, func) = device.pci;
        let id = format!("nvml-{bus}-{dev}-{func}");
        Self {
            pci: device.pci,
            info: Arc::new(GpuInfo {
                history_id: Some(id.clone()),
                id,
                name: device.name.unwrap_or_else(|| "NVIDIA GPU".into()),
                dedicated_total: device.total_memory.unwrap_or_default(),
                engines: vec!["Compute".into()],
                driver_version: driver.version,
                driver_date: driver.date,
                // There is no graphics adapter to validate through DXGI.
                direct_x: None,
                ..GpuInfo::default()
            }),
            clock_max_mhz: device.clock_max_mhz,
        }
    }

    pub(super) fn sample(&mut self, nvml: &Nvml) -> GpuStats {
        let (bus, dev, func) = self.pci;
        let memory = nvml.memory(self.pci);
        if let Some(memory) = &memory
            && memory.total != self.info.dedicated_total
        {
            Arc::make_mut(&mut self.info).dedicated_total = memory.total;
        }
        let temperature = nvml.temperature(self.pci);
        let (clock_mhz, memory_clock_mhz) = nvml.clocks(self.pci);
        let (board_power, board_power_limit) = nvml.power(bus, dev, func);
        let mut stats = GpuStats {
            info: self.info.clone(),
            engines: vec![0.0; self.info.engines.len()],
            util_source: GpuUtilSource::Nvml,
            dedicated_used: memory.map_or(0, |memory| memory.used),
            temperature,
            board_power,
            board_power_limit,
            power_source: board_power.map(|_| GpuPowerSource::Nvml),
            clock_mhz,
            clock_max_mhz: self.clock_max_mhz,
            memory_clock_mhz,
            // NVML's fan percentage cannot populate an RPM field.
            ..GpuStats::default()
        };
        if let Some(util) = nvml.utilization(bus, dev, func) {
            stats.include_usage(util, GpuUtilSource::Nvml);
            stats.engines[0] = util;
        }
        stats
    }
}
