//! NVIDIA GPUs through NVML (ships with the driver). Handles more than one card.
//! Hotspot and memory junction temperatures come from NVAPI when available (see nvapi.rs).
//! AMD Radeon GPUs come from ADL (see adl.rs) and are numbered after the NVIDIA ones.

use crate::adl::Adl;
use crate::nvapi::NvApi;
use nvml_wrapper::bitmasks::device::ThrottleReasons;
use nvml_wrapper::enum_wrappers::device::{Clock, TemperatureSensor};
use nvml_wrapper::Nvml;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub struct Gpus {
    nvml: Option<Nvml>,
    nvapi: Option<NvApi>,
    adl: Option<Adl>,
    /// Why the AMD path found nothing, when the Radeon driver is present.
    pub amd_note: Option<String>,
    retry_at: Instant,
}

impl Gpus {
    pub fn new() -> Self {
        Gpus { nvml: None, nvapi: None, adl: None, amd_note: None, retry_at: Instant::now() }
    }

    /// Unload NVML, NVAPI, ADL (and the driver DLLs they pull in) while nobody is watching.
    pub fn release(&mut self) {
        self.nvml = None;
        self.nvapi = None;
        self.adl = None;
        self.retry_at = Instant::now();
    }

    pub fn read(&mut self) -> Vec<Value> {
        if (self.nvml.is_none() || self.adl.is_none()) && Instant::now() >= self.retry_at {
            if self.nvml.is_none() {
                self.nvml = Nvml::init().ok();
                self.nvapi = self.nvml.as_ref().and_then(|_| NvApi::load());
            }
            if self.adl.is_none() {
                match Adl::load(std::env::var_os("HWCAST_AMD_IGPU").is_some()) {
                    Ok(a) => (self.adl, self.amd_note) = (Some(a), None),
                    Err(note) => self.amd_note = note,
                }
            }
            self.retry_at = Instant::now() + Duration::from_secs(60);
        }
        let mut out = self.nvidia();
        if let Some(adl) = &self.adl {
            out.extend(adl.read(out.len()));
        }
        out
    }

    fn nvidia(&self) -> Vec<Value> {
        let Some(nvml) = &self.nvml else { return Vec::new() };
        let n = nvml.device_count().unwrap_or(0);
        (0..n)
            .filter_map(|i| nvml.device_by_index(i).ok().map(|d| (i, d)))
            .map(|(i, d)| {
                let util = d.utilization_rates().ok();
                let mem = d.memory_info().ok();
                // Some cards report more fan channels than have a fan on them (the unused
                // ones read 0), so show the fastest channel rather than always channel 0.
                let fans = d.num_fans().unwrap_or(1).max(1);
                let fan_pct = (0..fans).filter_map(|f| d.fan_speed(f).ok()).max();
                let fan_rpm = (0..fans).filter_map(|f| d.fan_speed_rpm(f).ok()).max();
                let pci = d.pci_info().ok();
                let extra = match (&self.nvapi, &pci) {
                    (Some(api), Some(pci)) => api.read(pci.bus),
                    _ => Default::default(),
                };
                // Why the card is holding its clocks back, if it is. Idle and
                // application-set clocks are normal states, not throttling.
                let throttle = d.current_throttle_reasons().ok().and_then(|r| {
                    [
                        (ThrottleReasons::HW_THERMAL_SLOWDOWN, "hardware thermal limit"),
                        (ThrottleReasons::SW_THERMAL_SLOWDOWN, "thermal limit"),
                        (ThrottleReasons::HW_POWER_BRAKE_SLOWDOWN, "power brake"),
                        (ThrottleReasons::HW_SLOWDOWN, "hardware slowdown"),
                        (ThrottleReasons::SW_POWER_CAP, "power cap"),
                    ]
                    .into_iter()
                    .find(|(flag, _)| r.contains(*flag))
                    .map(|(_, why)| why)
                });
                json!({
                    "index": i,
                    "vendor": "nvidia",
                    "bus": pci.as_ref().map(|p| p.bus),
                    "name": d.name().unwrap_or_default().replace("NVIDIA GeForce ", ""),
                    "temp": d.temperature(TemperatureSensor::Gpu).ok(),
                    "hotspot": extra.hotspot,
                    "mem_temp": extra.mem,
                    "util": util.as_ref().map(|u| u.gpu),
                    "mem_util": util.as_ref().map(|u| u.memory),
                    "vram_used_gb": mem.as_ref().map(|m| m.used as f64 / 1073741824.0),
                    "vram_total_gb": mem.as_ref().map(|m| m.total as f64 / 1073741824.0),
                    "power_w": d.power_usage().ok().map(|p| p as f64 / 1000.0),
                    "power_limit_w": d.enforced_power_limit().ok().map(|p| p as f64 / 1000.0),
                    "fan_pct": fan_pct,
                    "fan_rpm": fan_rpm,
                    "clock_mhz": d.clock_info(Clock::Graphics).ok(),
                    "enc": d.encoder_utilization().ok().map(|u| u.utilization),
                    "dec": d.decoder_utilization().ok().map(|u| u.utilization),
                    "pcie_gen": d.current_pcie_link_gen().ok(),
                    "pcie_width": d.current_pcie_link_width().ok(),
                    "throttle": throttle,
                })
            })
            .collect()
    }
}
