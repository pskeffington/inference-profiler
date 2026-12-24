use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{CollectorKind, TelemetryConfig};
use crate::contracts::{milliseconds, text_enum, Observed};
use crate::error::ProfilerError;

const PROCFS_UNAVAILABLE: &str = "procfs_unavailable";
const NO_INTERVAL: &str = "no_cpu_interval_elapsed";
const PROCESS_UNAVAILABLE: &str = "process_unavailable";
const NVIDIA_SMI_UNAVAILABLE: &str = "nvidia_smi_unavailable";
const AMDGPU_UNAVAILABLE: &str = "amdgpu_sysfs_unavailable";
const NOT_SUPPORTED: &str = "not_supported_by_device";
const BYTES_PER_MEBIBYTE: f64 = 1_048_576.0;

text_enum!(TelemetryMetric {
    HostCpuPercent => "host_cpu_percent",
    HostMemoryUsedBytes => "host_memory_used_bytes",
    ServerCpuPercent => "server_cpu_percent",
    ServerResidentBytes => "server_resident_bytes",
    GpuUtilizationPercent => "gpu_utilization_percent",
    GpuMemoryUsedBytes => "gpu_memory_used_bytes",
    GpuPowerWatts => "gpu_power_watts",
    GpuTemperatureCelsius => "gpu_temperature_celsius",
});

const NVIDIA_METRICS: [TelemetryMetric; 4] = [
    TelemetryMetric::GpuUtilizationPercent,
    TelemetryMetric::GpuMemoryUsedBytes,
    TelemetryMetric::GpuPowerWatts,
    TelemetryMetric::GpuTemperatureCelsius,
];

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub metric: TelemetryMetric,
    pub device: String,
    pub value: Observed<f64>,
}

impl Reading {
    pub fn new(metric: TelemetryMetric, device: &str, value: Observed<f64>) -> Self {
        Reading {
            metric,
            device: device.to_string(),
            value,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TelemetrySample {
    pub offset_ms: f64,
    pub collector: &'static str,
    pub reading: Reading,
}

pub trait TelemetryCollector: Send {
    fn name(&self) -> &'static str;
    fn sample(&mut self) -> Vec<Reading>;
}

pub type CollectorSet = Vec<Box<dyn TelemetryCollector>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTicks {
    pub idle: u64,
    pub total: u64,
}

pub struct HostCpuCollector {
    stat_path: PathBuf,
    previous: Option<CpuTicks>,
}

impl HostCpuCollector {
    pub fn new(proc_root: &Path) -> Self {
        let stat_path = proc_root.join("stat");
        HostCpuCollector {
            previous: read_parsed(&stat_path, parse_cpu_ticks),
            stat_path,
        }
    }
}

impl TelemetryCollector for HostCpuCollector {
    fn name(&self) -> &'static str {
        CollectorKind::HostCpu.as_str()
    }

    fn sample(&mut self) -> Vec<Reading> {
        let current = read_parsed(&self.stat_path, parse_cpu_ticks);
        let value = match (self.previous, current) {
            (_, None) => Observed::unknown(PROCFS_UNAVAILABLE),
            (Some(earlier), Some(later)) if later.total > earlier.total => {
                let idle = later.idle.saturating_sub(earlier.idle) as f64;
                let elapsed = (later.total - earlier.total) as f64;
                Observed::Known(100.0 * (1.0 - (idle / elapsed).min(1.0)))
            }
            _ => Observed::unknown(NO_INTERVAL),
        };
        self.previous = current;
        vec![Reading::new(
            TelemetryMetric::HostCpuPercent,
            "host",
            value,
        )]
    }
}

pub struct HostMemoryCollector {
    meminfo_path: PathBuf,
}

impl HostMemoryCollector {
    pub fn new(proc_root: &Path) -> Self {
        HostMemoryCollector {
            meminfo_path: proc_root.join("meminfo"),
        }
    }
}

impl TelemetryCollector for HostMemoryCollector {
    fn name(&self) -> &'static str {
        CollectorKind::HostMemory.as_str()
    }

    fn sample(&mut self) -> Vec<Reading> {
        let used = read_parsed(&self.meminfo_path, parse_memory_used);
        vec![Reading::new(
            TelemetryMetric::HostMemoryUsedBytes,
            "host",
            Observed::from_option(used, PROCFS_UNAVAILABLE),
        )]
    }
}

pub struct ServerProcessCollector {
    device: String,
    status_path: PathBuf,
    process_stat_path: PathBuf,
    host_stat_path: PathBuf,
    previous: Option<(u64, u64)>,
}

impl ServerProcessCollector {
    pub fn new(proc_root: &Path, pid: u32) -> Self {
        let process_root = proc_root.join(pid.to_string());
        let mut collector = ServerProcessCollector {
            device: format!("pid:{pid}"),
            status_path: process_root.join("status"),
            process_stat_path: process_root.join("stat"),
            host_stat_path: proc_root.join("stat"),
            previous: None,
        };
        collector.previous = collector.ticks();
        collector
    }

    fn ticks(&self) -> Option<(u64, u64)> {
        let process = read_parsed(&self.process_stat_path, parse_process_ticks)?;
        let host = read_parsed(&self.host_stat_path, parse_cpu_ticks)?;
        Some((process, host.total))
    }
}

impl TelemetryCollector for ServerProcessCollector {
    fn name(&self) -> &'static str {
        CollectorKind::ServerProcess.as_str()
    }

    fn sample(&mut self) -> Vec<Reading> {
        let resident = read_parsed(&self.status_path, parse_resident_bytes);
        let current = self.ticks();
        let processor = match (self.previous, current) {
            (_, None) => Observed::unknown(PROCESS_UNAVAILABLE),
            (Some(earlier), Some(later)) if later.1 > earlier.1 => {
                let process = later.0.saturating_sub(earlier.0) as f64;
                Observed::Known(100.0 * process / (later.1 - earlier.1) as f64)
            }
            _ => Observed::unknown(NO_INTERVAL),
        };
        self.previous = current;
        vec![
            Reading::new(
                TelemetryMetric::ServerCpuPercent,
                &self.device,
                processor,
            ),
            Reading::new(
                TelemetryMetric::ServerResidentBytes,
                &self.device,
                Observed::from_option(resident, PROCESS_UNAVAILABLE),
            ),
        ]
    }
}

pub struct NvidiaSmiCollector {
    program: PathBuf,
    installed: bool,
}

impl NvidiaSmiCollector {
    pub fn new(program: &Path) -> Self {
        NvidiaSmiCollector {
            program: program.to_path_buf(),
            installed: true,
        }
    }

    fn query(&mut self) -> Option<Vec<Reading>> {
        if !self.installed {
            return None;
        }
        let outcome = Command::new(&self.program)
            .arg("--query-gpu=index,utilization.gpu,memory.used,power.draw,temperature.gpu")
            .arg("--format=csv,noheader,nounits")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        match outcome {
            Ok(output) if output.status.success() => {
                parse_nvidia_smi(&String::from_utf8_lossy(&output.stdout))
            }
            Ok(_) => None,
            Err(error) => {
                self.installed = error.kind() != io::ErrorKind::NotFound;
                None
            }
        }
    }
}

impl TelemetryCollector for NvidiaSmiCollector {
    fn name(&self) -> &'static str {
        CollectorKind::NvidiaSmi.as_str()
    }

    fn sample(&mut self) -> Vec<Reading> {
        self.query().unwrap_or_else(|| {
            NVIDIA_METRICS
                .iter()
                .map(|metric| {
                    Reading::new(*metric, "gpu", Observed::unknown(NVIDIA_SMI_UNAVAILABLE))
                })
                .collect()
        })
    }
}

pub struct AmdgpuSysfsCollector {
    device_roots: Vec<(String, PathBuf)>,
}

impl AmdgpuSysfsCollector {
    pub fn new(drm_root: &Path) -> Self {
        let mut device_roots = Vec::new();
        if let Ok(entries) = fs::read_dir(drm_root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                let device_root = entry.path().join("device");
                if device_root.join("gpu_busy_percent").exists() {
                    device_roots.push((format!("gpu:{name}"), device_root));
                }
            }
        }
        device_roots.sort();
        AmdgpuSysfsCollector { device_roots }
    }
}

impl TelemetryCollector for AmdgpuSysfsCollector {
    fn name(&self) -> &'static str {
        CollectorKind::AmdgpuSysfs.as_str()
    }

    fn sample(&mut self) -> Vec<Reading> {
        let sources = [
            (TelemetryMetric::GpuUtilizationPercent, "gpu_busy_percent"),
            (TelemetryMetric::GpuMemoryUsedBytes, "mem_info_vram_used"),
        ];
        let mut readings = Vec::new();
        for (metric, file) in sources {
            if self.device_roots.is_empty() {
                readings.push(Reading::new(
                    metric,
                    "gpu",
                    Observed::unknown(AMDGPU_UNAVAILABLE),
                ));
            }
            for (device, root) in &self.device_roots {
                let value = read_parsed(&root.join(file), parse_number);
                let observed = Observed::from_option(value, NOT_SUPPORTED);
                readings.push(Reading::new(metric, device, observed));
            }
        }
        readings
    }
}

pub fn build_collectors(config: &TelemetryConfig) -> CollectorSet {
    let proc_root = Path::new("/proc");
    let mut collectors: CollectorSet = Vec::new();
    for kind in &config.collectors {
        match kind {
            CollectorKind::HostCpu => collectors.push(Box::new(HostCpuCollector::new(proc_root))),
            CollectorKind::HostMemory => {
                collectors.push(Box::new(HostMemoryCollector::new(proc_root)));
            }
            CollectorKind::ServerProcess => {
                if let Some(pid) = config.server_pid {
                    collectors.push(Box::new(ServerProcessCollector::new(proc_root, pid)));
                }
            }
            CollectorKind::NvidiaSmi => {
                collectors.push(Box::new(NvidiaSmiCollector::new(Path::new("nvidia-smi"))));
            }
            CollectorKind::AmdgpuSysfs => {
                let drm_root = Path::new("/sys/class/drm");
                collectors.push(Box::new(AmdgpuSysfsCollector::new(drm_root)));
            }
        }
    }
    collectors
}

pub struct TelemetrySampler {
    stop: Arc<AtomicBool>,
    worker: JoinHandle<(CollectorSet, Vec<TelemetrySample>)>,
}

impl TelemetrySampler {
    pub fn start(collectors: CollectorSet, interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_requested = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let mut collectors = collectors;
            let mut samples = Vec::new();
            let origin = Instant::now();
            loop {
                let concluding = stop_requested.load(Ordering::Acquire);
                for collector in collectors.iter_mut() {
                    let offset_ms = milliseconds(origin.elapsed());
                    for reading in collector.sample() {
                        samples.push(TelemetrySample {
                            offset_ms,
                            collector: collector.name(),
                            reading,
                        });
                    }
                }
                if concluding {
                    return (collectors, samples);
                }
                thread::park_timeout(interval);
            }
        });
        TelemetrySampler { stop, worker }
    }

    pub fn finish(self) -> Result<(CollectorSet, Vec<TelemetrySample>), ProfilerError> {
        self.stop.store(true, Ordering::Release);
        self.worker.thread().unpark();
        self.worker
            .join()
            .map_err(|_| ProfilerError::Execution("telemetry sampler panicked".to_string()))
    }
}

pub fn parse_cpu_ticks(text: &str) -> Option<CpuTicks> {
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let ticks: Vec<u64> = fields.take(8).filter_map(|field| field.parse().ok()).collect();
    if ticks.len() < 4 {
        return None;
    }
    let waiting = ticks.get(4).copied().unwrap_or(0);
    Some(CpuTicks {
        idle: ticks[3] + waiting,
        total: ticks.iter().sum(),
    })
}

pub fn parse_memory_used(text: &str) -> Option<f64> {
    let total = kibibyte_field(text, "MemTotal:")?;
    let available = kibibyte_field(text, "MemAvailable:")?;
    Some(total.saturating_sub(available) as f64 * 1024.0)
}

pub fn parse_resident_bytes(text: &str) -> Option<f64> {
    Some(kibibyte_field(text, "VmRSS:")? as f64 * 1024.0)
}

pub fn parse_process_ticks(text: &str) -> Option<u64> {
    let (_, remainder) = text.rsplit_once(')')?;
    let mut fields = remainder.split_whitespace().skip(11);
    let user = fields.next()?.parse::<u64>().ok()?;
    let system = fields.next()?.parse::<u64>().ok()?;
    Some(user + system)
}

pub fn parse_nvidia_smi(text: &str) -> Option<Vec<Reading>> {
    let mut readings = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split(',').map(|field| field.trim()).collect();
        if fields.len() != NVIDIA_METRICS.len() + 1 {
            return None;
        }
        let device = format!("gpu:{}", fields[0]);
        for (metric, field) in NVIDIA_METRICS.iter().zip(fields.iter().skip(1)) {
            let scale = if *metric == TelemetryMetric::GpuMemoryUsedBytes {
                BYTES_PER_MEBIBYTE
            } else {
                1.0
            };
            let value = parse_number(field).map(|number| number * scale);
            let observed = Observed::from_option(value, NOT_SUPPORTED);
            readings.push(Reading::new(*metric, &device, observed));
        }
    }
    (!readings.is_empty()).then_some(readings)
}

fn parse_number(text: &str) -> Option<f64> {
    text.trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn kibibyte_field(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

fn read_parsed<T>(path: &Path, parse: fn(&str) -> Option<T>) -> Option<T> {
    parse(&fs::read_to_string(path).ok()?)
}
