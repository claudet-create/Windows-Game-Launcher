//! Live performance readings for the Performance page: CPU, memory, GPU, disk and network.
//! The Windows readers live in `win`; the arithmetic on their raw values is here, where it is tested.

#[cfg(windows)]
mod win;

use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CpuInfo {
    pub name: String,
    pub threads: u32,
    /// 0–100.
    pub usage: Option<f64>,
    pub mhz: Option<f64>,
    /// From Windows' thermal zones: approximate, and missing on some PCs.
    pub temp_c: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct MemoryInfo {
    pub used: u64,
    pub total: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct GpuInfo {
    pub name: String,
    pub usage: Option<f64>,
    /// The usage of the busiest card, which may be another one.
    #[serde(skip)]
    pub busiest: Option<f64>,
    pub temp_c: Option<f64>,
    pub vram_used: Option<u64>,
    pub vram_total: u64,
    pub fan_rpm: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DiskInfo {
    /// 0–100: how busy the disks are.
    pub active: Option<f64>,
    pub read_bps: Option<f64>,
    pub write_bps: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct NetInfo {
    pub down_bps: Option<f64>,
    pub up_bps: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Snapshot {
    pub cpu: CpuInfo,
    pub memory: MemoryInfo,
    pub gpu: Option<GpuInfo>,
    pub disk: DiskInfo,
    pub net: NetInfo,
    /// Frame rates from WGL Upscaling while it runs (filled in by the command, not the sampler).
    pub framegen: Option<crate::framegen::protocol::FgFps>,
}

/// How PDH names a GPU in its instance names: `luid_0x00000000_0x0000D1F5`.
pub fn luid_tag(high: i32, low: u32) -> String {
    format!("luid_0x{:08X}_0x{:08X}", high as u32, low)
}

/// GPU usage the way Task Manager shows it: per engine type (3D, Copy, VideoDecode, …) add up every
/// process on this GPU, then take the busiest engine type. `items` are `\GPU Engine(*)\Utilization
/// Percentage` instances (`pid_…_luid_…_phys_0_eng_0_engtype_3D`, value).
pub fn gpu_usage(items: &[(String, f64)], luid: &str) -> f64 {
    let mut per_engine: std::collections::HashMap<&str, f64> = std::collections::HashMap::new();
    for (name, value) in items.iter().filter(|(n, _)| n.contains(luid)) {
        let engine = name.rsplit_once("engtype_").map(|(_, e)| e).unwrap_or("");
        *per_engine.entry(engine).or_default() += value;
    }
    per_engine.values().cloned().fold(0.0, f64::max).clamp(0.0, 100.0)
}

/// The usage of whichever GPU is busiest: a laptop's game and WGL's frames can be on different ones.
pub fn busiest_gpu(items: &[(String, f64)]) -> f64 {
    let tag = |n: &str| n.find("luid_").and_then(|i| n[i..].find("_phys").map(|end| n[i..i + end].to_string()));
    let tags: std::collections::HashSet<String> = items.iter().filter_map(|(n, _)| tag(n)).collect();
    tags.iter().map(|t| gpu_usage(items, t)).fold(0.0, f64::max)
}

/// Sum of the instances that belong to this GPU (`\GPU Adapter Memory(*)\Dedicated Usage`).
pub fn sum_for_gpu(items: &[(String, f64)], luid: &str) -> f64 {
    items.iter().filter(|(n, _)| n.contains(luid)).map(|(_, v)| v).sum()
}

/// The hottest thermal zone in °C, from Kelvin readings; zones reporting 0 are ignored.
pub fn hottest_zone_c(kelvin: &[f64]) -> Option<f64> {
    kelvin.iter().filter(|k| **k > 0.0).cloned().reduce(f64::max).map(|k| k - 273.15)
}

/// The driver reports GPU temperature in tenths of a degree; 0 means it doesn't report one.
pub fn deci_celsius(t: u32) -> Option<f64> {
    (t > 0).then(|| t as f64 / 10.0)
}

/// Current CPU clock from `% Processor Performance` and the base `Processor Frequency` (MHz).
pub fn cpu_mhz(performance_pct: f64, base_mhz: f64) -> Option<f64> {
    (base_mhz > 0.0 && performance_pct > 0.0).then(|| base_mhz * performance_pct / 100.0)
}

/// Reads everything; keeps the counters between calls because rates need two samples.
pub struct PerfMonitor {
    #[cfg(windows)]
    inner: std::sync::Mutex<Option<win::Sampler>>,
}

impl Default for PerfMonitor {
    fn default() -> Self {
        Self::new()
    }
}

impl PerfMonitor {
    pub fn new() -> Self {
        PerfMonitor {
            #[cfg(windows)]
            inner: std::sync::Mutex::new(None),
        }
    }

    /// One reading. The first one has no rates yet (usage and speeds fill in from the second).
    pub fn snapshot(&self) -> Snapshot {
        #[cfg(windows)]
        {
            let mut guard = self.inner.lock().unwrap();
            let sampler = guard.get_or_insert_with(win::Sampler::new);
            sampler.read()
        }
        #[cfg(not(windows))]
        Snapshot::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(list: &[(&str, f64)]) -> Vec<(String, f64)> {
        list.iter().map(|(n, v)| (n.to_string(), *v)).collect()
    }

    const L: &str = "luid_0x00000000_0x0000D1F5";

    #[test]
    fn the_busiest_of_two_cards_counts() {
        let items: Vec<(String, f64)> = [
            ("pid_1_luid_0x00000000_0x0000D1F5_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_1_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D", 60.0),
            ("pid_2_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D", 25.0),
        ].map(|(n, v)| (n.to_string(), v)).to_vec();
        assert_eq!(busiest_gpu(&items), 85.0);
        assert_eq!(busiest_gpu(&[]), 0.0);
    }

    #[test]
    fn luid_tags_match_pdh_instance_names() {
        assert_eq!(luid_tag(0, 0xD1F5), L);
        assert_eq!(luid_tag(1, 0xABC), "luid_0x00000001_0x00000ABC");
    }

    #[test]
    fn gpu_usage_adds_processes_per_engine_type_and_takes_the_busiest() {
        let list = items(&[
            ("pid_100_luid_0x00000000_0x0000D1F5_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_200_luid_0x00000000_0x0000D1F5_phys_0_eng_0_engtype_3D", 25.0),
            ("pid_100_luid_0x00000000_0x0000D1F5_phys_0_eng_2_engtype_VideoDecode", 40.0),
            ("pid_300_luid_0x00000000_0x0000AAAA_phys_0_eng_0_engtype_3D", 99.0), // another GPU
        ]);
        assert_eq!(gpu_usage(&list, L), 55.0);
    }

    #[test]
    fn gpu_usage_never_exceeds_100() {
        let list = items(&[
            ("pid_1_luid_0x00000000_0x0000D1F5_phys_0_eng_0_engtype_3D", 80.0),
            ("pid_2_luid_0x00000000_0x0000D1F5_phys_0_eng_0_engtype_3D", 70.0),
        ]);
        assert_eq!(gpu_usage(&list, L), 100.0);
        assert_eq!(gpu_usage(&[], L), 0.0);
    }

    #[test]
    fn memory_is_summed_for_the_chosen_gpu_only() {
        let list = items(&[
            ("luid_0x00000000_0x0000D1F5_phys_0", 3_000_000_000.0),
            ("luid_0x00000000_0x0000D1F5_phys_1", 1_000_000_000.0),
            ("luid_0x00000000_0x0000AAAA_phys_0", 5.0),
        ]);
        assert_eq!(sum_for_gpu(&list, L), 4_000_000_000.0);
    }

    #[test]
    fn hottest_zone_in_celsius_ignoring_zeros() {
        assert_eq!(hottest_zone_c(&[0.0, 313.15, 338.15]).map(|c| (c * 10.0).round() / 10.0), Some(65.0));
        assert_eq!(hottest_zone_c(&[0.0]), None);
        assert_eq!(hottest_zone_c(&[]), None);
    }

    #[test]
    fn driver_temperature_is_in_tenths() {
        assert_eq!(deci_celsius(655), Some(65.5));
        assert_eq!(deci_celsius(0), None);
    }

    #[test]
    fn cpu_clock_from_performance_and_base() {
        assert_eq!(cpu_mhz(120.0, 3000.0), Some(3600.0));
        assert_eq!(cpu_mhz(50.0, 0.0), None);
    }
}
