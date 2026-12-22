//! Windows readers for `perf`: performance counters (PDH) for CPU, GPU engines, disk and network,
//! DXGI for the GPU's name and VRAM, the display driver (D3DKMT) for GPU temperature and fan, and
//! the registry for the CPU's name. Any reading Windows can't give comes back as `None`.

use windows::core::{PCWSTR, PWSTR};
use windows::Wdk::Graphics::Direct3D::{
    D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, D3DKMT_ADAPTER_PERFDATA, D3DKMT_CLOSEADAPTER,
    D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, KMTQAITYPE_ADAPTERPERFDATA,
};
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhGetFormattedCounterValue,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT, PDH_FMT_COUNTERVALUE, PDH_FMT_COUNTERVALUE_ITEM_W,
    PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

use super::{busiest_gpu, cpu_mhz, deci_celsius, gpu_usage, hottest_zone_c, luid_tag, sum_for_gpu, CpuInfo, DiskInfo, GpuInfo, MemoryInfo, NetInfo, Snapshot};

/// Doubles, with values above 100 allowed (`% Processor Utility` can pass 100 under boost).
const DOUBLE_NOCAP: PDH_FMT = PDH_FMT(PDH_FMT_DOUBLE.0 | 0x8000);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Gpu {
    name: String,
    luid: LUID,
    tag: String,
    vram_total: u64,
}

/// The GPU with the most dedicated memory, leaving out Windows' software renderer.
fn main_gpu() -> Option<Gpu> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut best: Option<Gpu> = None;
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else { break };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else { continue };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let len = desc.Description.iter().position(|c| *c == 0).unwrap_or(desc.Description.len());
        let gpu = Gpu {
            name: String::from_utf16_lossy(&desc.Description[..len]).trim().to_string(),
            luid: desc.AdapterLuid,
            tag: luid_tag(desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart),
            vram_total: desc.DedicatedVideoMemory as u64,
        };
        if best.as_ref().is_none_or(|b| gpu.vram_total > b.vram_total) {
            best = Some(gpu);
        }
    }
    best
}

/// Temperature (tenths of °C) and fan speed from the display driver, as Task Manager reads them.
fn gpu_perf_data(luid: LUID) -> Option<D3DKMT_ADAPTER_PERFDATA> {
    let mut open = D3DKMT_OPENADAPTERFROMLUID { AdapterLuid: luid, hAdapter: 0 };
    if unsafe { D3DKMTOpenAdapterFromLuid(&mut open) }.is_err() {
        return None;
    }
    let mut data = D3DKMT_ADAPTER_PERFDATA::default();
    let mut query = D3DKMT_QUERYADAPTERINFO {
        hAdapter: open.hAdapter,
        Type: KMTQAITYPE_ADAPTERPERFDATA,
        pPrivateDriverData: &mut data as *mut _ as *mut core::ffi::c_void,
        PrivateDriverDataSize: std::mem::size_of::<D3DKMT_ADAPTER_PERFDATA>() as u32,
    };
    let ok = unsafe { D3DKMTQueryAdapterInfo(&mut query) }.is_ok();
    unsafe {
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: open.hAdapter });
    }
    ok.then_some(data)
}

fn cpu_name() -> String {
    let key = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
    let value = wide("ProcessorNameString");
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    if r.is_err() {
        return "Processor".into();
    }
    let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn memory() -> MemoryInfo {
    let mut m = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    if unsafe { GlobalMemoryStatusEx(&mut m) }.is_err() {
        return MemoryInfo::default();
    }
    MemoryInfo { used: m.ullTotalPhys.saturating_sub(m.ullAvailPhys), total: m.ullTotalPhys }
}

/// One performance counter (or a wildcard set of them) in the shared query.
struct Counter(Option<PDH_HCOUNTER>);

impl Counter {
    fn add(query: PDH_HQUERY, path: &str) -> Counter {
        let p = wide(path);
        let mut h = PDH_HCOUNTER::default();
        let ok = unsafe { PdhAddEnglishCounterW(query, PCWSTR(p.as_ptr()), 0, &mut h) } == 0;
        Counter(ok.then_some(h))
    }

    fn value(&self, format: PDH_FMT) -> Option<f64> {
        let h = self.0?;
        let mut v = PDH_FMT_COUNTERVALUE::default();
        let r = unsafe { PdhGetFormattedCounterValue(h, format, None, &mut v) };
        (r == 0 && matches!(v.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA)).then(|| unsafe { v.Anonymous.doubleValue })
    }

    fn get(&self) -> Option<f64> {
        self.value(PDH_FMT_DOUBLE)
    }

    /// Every instance of a wildcard counter: (instance name, value).
    fn items(&self) -> Option<Vec<(String, f64)>> {
        let h = self.0?;
        let (mut size, mut count) = (0u32, 0u32);
        let r = unsafe { PdhGetFormattedCounterArrayW(h, DOUBLE_NOCAP, &mut size, &mut count, None) };
        if r != PDH_MORE_DATA || size == 0 {
            return None;
        }
        // u64-aligned buffer for the item array and the names stored after it.
        let mut buf = vec![0u64; (size as usize).div_ceil(8)];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        let r = unsafe { PdhGetFormattedCounterArrayW(h, DOUBLE_NOCAP, &mut size, &mut count, Some(items)) };
        if r != 0 {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(items, count as usize) };
        Some(
            slice
                .iter()
                .filter(|i| matches!(i.FmtValue.CStatus, PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA))
                .map(|i| (unsafe { pwstr(i.szName) }, unsafe { i.FmtValue.Anonymous.doubleValue }))
                .collect(),
        )
    }

    fn total(&self) -> Option<f64> {
        self.items().map(|v| v.iter().map(|(_, x)| x).sum())
    }
}

unsafe fn pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    unsafe { p.to_string() }.unwrap_or_default()
}

pub struct Sampler {
    query: Option<PDH_HQUERY>,
    cpu_name: String,
    threads: u32,
    gpu: Option<Gpu>,
    cpu_utility: Counter,
    cpu_performance: Counter,
    cpu_frequency: Counter,
    thermal: Counter,
    gpu_engines: Counter,
    gpu_memory: Counter,
    disk_idle: Counter,
    disk_read: Counter,
    disk_write: Counter,
    net_down: Counter,
    net_up: Counter,
}

// The PDH handles are only used behind `PerfMonitor`'s mutex, one thread at a time.
unsafe impl Send for Sampler {}

impl Sampler {
    pub fn new() -> Self {
        let mut q = PDH_HQUERY::default();
        let query = (unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut q) } == 0).then_some(q);
        let add = |path: &str| query.map(|q| Counter::add(q, path)).unwrap_or(Counter(None));
        let s = Sampler {
            cpu_name: cpu_name(),
            threads: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
            gpu: main_gpu(),
            cpu_utility: add(r"\Processor Information(_Total)\% Processor Utility"),
            cpu_performance: add(r"\Processor Information(_Total)\% Processor Performance"),
            cpu_frequency: add(r"\Processor Information(_Total)\Processor Frequency"),
            thermal: add(r"\Thermal Zone Information(*)\Temperature"),
            gpu_engines: add(r"\GPU Engine(*)\Utilization Percentage"),
            gpu_memory: add(r"\GPU Adapter Memory(*)\Dedicated Usage"),
            disk_idle: add(r"\PhysicalDisk(_Total)\% Idle Time"),
            disk_read: add(r"\PhysicalDisk(_Total)\Disk Read Bytes/sec"),
            disk_write: add(r"\PhysicalDisk(_Total)\Disk Write Bytes/sec"),
            net_down: add(r"\Network Interface(*)\Bytes Received/sec"),
            net_up: add(r"\Network Interface(*)\Bytes Sent/sec"),
            query,
        };
        if let Some(q) = s.query {
            unsafe { PdhCollectQueryData(q) }; // first sample, so the next read has rates
        }
        s
    }

    pub fn read(&mut self) -> Snapshot {
        if let Some(q) = self.query {
            unsafe { PdhCollectQueryData(q) };
        }
        let gpu = self.gpu.as_ref().map(|g| {
            let perf = gpu_perf_data(g.luid);
            let engines = self.gpu_engines.items();
            GpuInfo {
                name: g.name.clone(),
                usage: engines.as_ref().map(|items| gpu_usage(items, &g.tag)),
                busiest: engines.as_ref().map(|items| busiest_gpu(items)),
                temp_c: perf.and_then(|p| deci_celsius(p.Temperature)),
                vram_used: self.gpu_memory.items().map(|items| sum_for_gpu(&items, &g.tag) as u64),
                vram_total: g.vram_total,
                fan_rpm: perf.map(|p| p.FanRPM).filter(|r| *r > 0),
            }
        });
        Snapshot {
            cpu: CpuInfo {
                name: self.cpu_name.clone(),
                threads: self.threads,
                usage: self.cpu_utility.value(DOUBLE_NOCAP).map(|u| u.clamp(0.0, 100.0)),
                mhz: match (self.cpu_performance.value(DOUBLE_NOCAP), self.cpu_frequency.get()) {
                    (Some(p), Some(f)) => cpu_mhz(p, f),
                    _ => None,
                },
                temp_c: self.thermal.items().and_then(|items| hottest_zone_c(&items.iter().map(|(_, k)| *k).collect::<Vec<_>>())),
            },
            memory: memory(),
            gpu,
            disk: DiskInfo {
                active: self.disk_idle.get().map(|idle| (100.0 - idle).clamp(0.0, 100.0)),
                read_bps: self.disk_read.get(),
                write_bps: self.disk_write.get(),
            },
            net: NetInfo { down_bps: self.net_down.total(), up_bps: self.net_up.total() },
            framegen: None,
        }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        if let Some(q) = self.query {
            unsafe {
                PdhCloseQuery(q);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the real machine: every field must be sane (or missing), never nonsense.
    #[test]
    fn reads_this_pc_sensibly() {
        let mut s = Sampler::new();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let snap = s.read();
        assert!(!snap.cpu.name.is_empty());
        assert!(snap.cpu.threads >= 1);
        assert!(snap.cpu.usage.is_none_or(|u| (0.0..=100.0).contains(&u)), "{:?}", snap.cpu.usage);
        assert!(snap.memory.total > 0 && snap.memory.used <= snap.memory.total);
        if let Some(g) = &snap.gpu {
            assert!(!g.name.is_empty());
            assert!(g.usage.is_none_or(|u| (0.0..=100.0).contains(&u)));
            assert!(g.temp_c.is_none_or(|t| (0.0..130.0).contains(&t)), "{:?}", g.temp_c);
        }
        assert!(snap.disk.active.is_none_or(|a| (0.0..=100.0).contains(&a)));
        println!("{snap:#?}");
    }
}
