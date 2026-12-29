use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::{Response, StatusCode};
use serde::{Deserialize, Serialize};

use super::super::route_handlers::json_response;
use super::super::{DesktopBody, DesktopState};

#[cfg(target_os = "windows")]
use std::io::{BufRead, BufReader};
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
#[cfg(target_os = "windows")]
use std::process::{Command, Stdio};
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(target_os = "windows")]
const SYSMETRICS_HELPER_EXE_NAME: &str = "axon-soma-sysmetrics-v1.exe";
#[cfg(target_os = "windows")]
const GPU_POLL_MIN_INTERVAL_MS: u64 = 4_000;
#[cfg(target_os = "windows")]
const DEMAND_ACTIVE_WINDOW_MS: u64 = 12_000;
#[cfg(target_os = "windows")]
static COMPILE_LOCK: Mutex<()> = Mutex::new(());

/// NVIDIA GPU metrics returned inside [`SystemMetricsSnapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct GpuMetrics {
    pub(crate) name: String,
    pub(crate) util_percent: f32,
    pub(crate) mem_used_mb: u64,
    pub(crate) mem_total_mb: u64,
    pub(crate) mem_percent: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) temp_c: Option<f32>,
}

/// Host machine performance telemetry snapshot served by `GET /desktop/system-metrics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct SystemMetricsSnapshot {
    pub(crate) ok: bool,
    pub(crate) sampled_at_ms: u64,
    pub(crate) platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_used_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_total_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) memory_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disk_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disk_free_gb: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disk_total_gb: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) disk_used_percent: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gpu: Option<GpuMetrics>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone, PartialEq)]
struct HostSample {
    sampled_at_ms: u64,
    cpu_percent: f32,
    memory_used_mb: u64,
    memory_total_mb: u64,
    disk_free_gb: f32,
    disk_total_gb: f32,
    disk_label: String,
}

#[derive(Debug, Default)]
struct CachedTelemetry {
    host: Option<HostSample>,
    gpu: Option<GpuMetrics>,
    #[cfg(target_os = "windows")]
    gpu_checked_ms: u64,
    #[cfg(target_os = "linux")]
    prev_linux_cpu: Option<(u64, u64)>,
}

fn telemetry_cache() -> &'static Mutex<CachedTelemetry> {
    static CACHE: OnceLock<Mutex<CachedTelemetry>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CachedTelemetry::default()))
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn cpu_cores() -> Option<u32> {
    std::thread::available_parallelism()
        .ok()
        .and_then(|n| u32::try_from(n.get()).ok())
}

fn round1(v: f32) -> f32 {
    (v * 10.0).round() / 10.0
}

fn calc_percent(used: f64, total: f64) -> f32 {
    if total <= 0.0 || !used.is_finite() || !total.is_finite() {
        return 0.0;
    }
    round1(((used / total) * 100.0).clamp(0.0, 100.0) as f32)
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn parse_win_sampler_line(line: &str, sampled_at_ms: u64) -> Option<HostSample> {
    let parts: Vec<&str> = line.trim().split('\t').collect();
    if parts.len() < 6 {
        return None;
    }
    let cpu_percent = parts[0].parse::<f32>().ok()?.clamp(0.0, 100.0);
    let memory_used_mb = parts[1].parse::<u64>().ok()?;
    let memory_total_mb = parts[2].parse::<u64>().ok()?;
    let disk_free_gb = parts[3].parse::<f32>().ok()?.max(0.0);
    let disk_total_gb = parts[4].parse::<f32>().ok()?.max(0.0);
    let disk_label = parts[5].trim().to_string();
    if memory_total_mb == 0 || disk_label.is_empty() {
        return None;
    }
    Some(HostSample {
        sampled_at_ms,
        cpu_percent: round1(cpu_percent),
        memory_used_mb,
        memory_total_mb,
        disk_free_gb: round1(disk_free_gb),
        disk_total_gb: round1(disk_total_gb),
        disk_label,
    })
}

#[cfg_attr(
    not(any(target_os = "windows", target_os = "linux", test)),
    allow(dead_code)
)]
fn parse_nvidia_smi_csv(raw: &str) -> Option<GpuMetrics> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?;
    let cols: Vec<&str> = line.split(',').map(str::trim).collect();
    if cols.len() < 4 {
        return None;
    }
    let name = cols[0].to_string();
    if name.is_empty() {
        return None;
    }
    let util_percent = cols[1].parse::<f32>().ok()?.clamp(0.0, 100.0);
    let mem_used_mb = cols[2].parse::<f64>().ok()?.max(0.0).round() as u64;
    let mem_total_mb = cols[3].parse::<f64>().ok()?.max(0.0).round() as u64;
    if mem_total_mb == 0 {
        return None;
    }
    let temp_c = cols
        .get(4)
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|t| t.is_finite() && *t > -20.0 && *t < 150.0)
        .map(round1);
    Some(GpuMetrics {
        name,
        util_percent: round1(util_percent),
        mem_used_mb,
        mem_total_mb,
        mem_percent: calc_percent(mem_used_mb as f64, mem_total_mb as f64),
        temp_c,
    })
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn compute_cpu_delta_percent(prev: (u64, u64), curr: (u64, u64)) -> Option<f32> {
    let total_delta = curr.1.saturating_sub(prev.1);
    if total_delta == 0 {
        return None;
    }
    let idle_delta = curr.0.saturating_sub(prev.0);
    let busy_delta = total_delta.saturating_sub(idle_delta);
    Some(calc_percent(busy_delta as f64, total_delta as f64))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_proc_meminfo(raw: &str) -> Option<(u64, u64, f32)> {
    let mut total_kb: Option<u64> = None;
    let mut avail_kb: Option<u64> = None;
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total_kb = rest.split_whitespace().next()?.parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail_kb = rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    let total = total_kb?;
    let avail = avail_kb?.min(total);
    let used_mb = total.saturating_sub(avail) / 1024;
    let total_mb = total / 1024;
    if total_mb == 0 {
        return None;
    }
    Some((
        used_mb,
        total_mb,
        calc_percent(used_mb as f64, total_mb as f64),
    ))
}

#[cfg(target_os = "windows")]
const WINDOWS_SYSMETRICS_CS: &str = r#"using System;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;
using System.Threading;

internal static class SomaSysMetrics {
    [StructLayout(LayoutKind.Sequential)]
    private struct FileTime {
        public uint Low;
        public uint High;
        public ulong ToUInt64() { return ((ulong)High << 32) | Low; }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MemoryStatusEx {
        public uint Length;
        public uint MemoryLoad;
        public ulong TotalPhys;
        public ulong AvailPhys;
        public ulong TotalPageFile;
        public ulong AvailPageFile;
        public ulong TotalVirtual;
        public ulong AvailVirtual;
        public ulong AvailExtendedVirtual;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GetSystemTimes(out FileTime idle, out FileTime kernel, out FileTime user);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool GlobalMemoryStatusEx(ref MemoryStatusEx status);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool GetDiskFreeSpaceExW(
        string directoryName,
        out ulong freeBytesAvailable,
        out ulong totalNumberOfBytes,
        out ulong totalNumberOfFreeBytes
    );

    private static bool ParentAlive(int parentPid) {
        if (parentPid <= 0) return true;
        try {
            using (Process p = Process.GetProcessById(parentPid)) {
                return !p.HasExited;
            }
        } catch {
            return false;
        }
    }

    private static string NormalizeRoot(string raw) {
        if (string.IsNullOrWhiteSpace(raw)) return "C:\\";
        string cleaned = raw.Trim();
        if (cleaned.StartsWith("\\\\?\\", StringComparison.Ordinal)) {
            cleaned = cleaned.Substring(4);
        }
        try {
            string root = Path.GetPathRoot(cleaned);
            if (!string.IsNullOrWhiteSpace(root)) return root;
        } catch {}
        return "C:\\";
    }

    private static string DiskLabelFromRoot(string root) {
        string trimmed = root.TrimEnd('\\', '/');
        if (trimmed.Length == 2 && trimmed[1] == ':') return trimmed.ToUpperInvariant();
        return trimmed;
    }

    private static int Main(string[] args) {
        int parentPid = 0;
        if (args.Length >= 1) int.TryParse(args[0], out parentPid);
        string diskRoot = NormalizeRoot(args.Length >= 2 ? args[1] : Environment.SystemDirectory);
        string diskLabel = DiskLabelFromRoot(diskRoot);

        FileTime prevIdle, prevKernel, prevUser;
        if (!GetSystemTimes(out prevIdle, out prevKernel, out prevUser)) return 1;
        Thread.Sleep(200);

        while (ParentAlive(parentPid)) {
            FileTime curIdle, curKernel, curUser;
            double cpuPct = 0.0;
            if (GetSystemTimes(out curIdle, out curKernel, out curUser)) {
                ulong idleDelta = curIdle.ToUInt64() - prevIdle.ToUInt64();
                ulong kernelDelta = curKernel.ToUInt64() - prevKernel.ToUInt64();
                ulong userDelta = curUser.ToUInt64() - prevUser.ToUInt64();
                ulong totalDelta = kernelDelta + userDelta;
                if (totalDelta > 0) {
                    ulong busyDelta = totalDelta > idleDelta ? totalDelta - idleDelta : 0;
                    cpuPct = Math.Max(0.0, Math.Min(100.0, (busyDelta * 100.0) / totalDelta));
                }
                prevIdle = curIdle;
                prevKernel = curKernel;
                prevUser = curUser;
            }

            MemoryStatusEx mem = new MemoryStatusEx();
            mem.Length = (uint)Marshal.SizeOf(typeof(MemoryStatusEx));
            ulong totalMb = 0, usedMb = 0;
            if (GlobalMemoryStatusEx(ref mem) && mem.TotalPhys > 0) {
                totalMb = mem.TotalPhys / (1024UL * 1024UL);
                ulong availMb = mem.AvailPhys / (1024UL * 1024UL);
                usedMb = totalMb > availMb ? totalMb - availMb : 0;
            }

            ulong freeBytes = 0, totalBytes = 0, totalFreeBytes = 0;
            double freeGb = 0.0, totalGb = 0.0;
            if (GetDiskFreeSpaceExW(diskRoot, out freeBytes, out totalBytes, out totalFreeBytes) && totalBytes > 0) {
                const double gib = 1024.0 * 1024.0 * 1024.0;
                freeGb = freeBytes / gib;
                totalGb = totalBytes / gib;
            }

            try {
                Console.Out.WriteLine(string.Format(
                    CultureInfo.InvariantCulture,
                    "{0:F1}\t{1}\t{2}\t{3:F1}\t{4:F1}\t{5}",
                    cpuPct, usedMb, totalMb, freeGb, totalGb, diskLabel
                ));
                Console.Out.Flush();
            } catch {
                return 0;
            }

            Thread.Sleep(2000);
        }
        return 0;
    }
}
"#;

#[cfg(target_os = "windows")]
fn ensure_windows_sysmetrics_exe(data_dir: &Path) -> Option<PathBuf> {
    let _guard = COMPILE_LOCK.lock().ok()?;
    let final_path = data_dir.join(SYSMETRICS_HELPER_EXE_NAME);
    if final_path.is_file() {
        return Some(final_path);
    }
    let csc_candidates = [
        r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
        r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
    ];
    let csc = csc_candidates.iter().map(Path::new).find(|p| p.is_file())?;
    let _ = std::fs::create_dir_all(data_dir);

    let nonce = std::process::id();
    let cs_path = data_dir.join(format!("axon-soma-sysmetrics-{nonce}.cs"));
    let tmp_exe = data_dir.join(format!("axon-soma-sysmetrics-{nonce}.tmp.exe"));
    std::fs::write(&cs_path, WINDOWS_SYSMETRICS_CS).ok()?;

    let status = Command::new(csc)
        .args(["/nologo", "/optimize+", "/target:exe"])
        .arg(format!("/out:{}", tmp_exe.display()))
        .arg(&cs_path)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_file(&cs_path);

    if matches!(status, Ok(s) if s.success()) && tmp_exe.is_file() {
        if std::fs::rename(&tmp_exe, &final_path).is_ok() {
            return Some(final_path);
        }
        let _ = std::fs::remove_file(&tmp_exe);
        if final_path.is_file() {
            return Some(final_path);
        }
    } else {
        let _ = std::fs::remove_file(&tmp_exe);
    }
    None
}

#[cfg(target_os = "windows")]
fn find_nvidia_smi() -> Option<PathBuf> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        let sys_candidate = PathBuf::from(r"C:\Windows\System32\nvidia-smi.exe");
        if sys_candidate.is_file() {
            return Some(sys_candidate);
        }
        std::env::var_os("PATH").and_then(|pv| {
            std::env::split_paths(&pv)
                .map(|dir| dir.join("nvidia-smi.exe"))
                .find(|p| p.is_file())
        })
    })
    .clone()
}

#[cfg(target_os = "windows")]
fn probe_nvidia_gpu() -> Option<GpuMetrics> {
    let exe = find_nvidia_smi()?;
    let output = Command::new(exe)
        .args([
            "--query-gpu=name,utilization.gpu,memory.used,memory.total,temperature.gpu",
            "--format=csv,noheader,nounits",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_nvidia_smi_csv(&text)
}

#[cfg(target_os = "windows")]
fn last_demand_ms() -> &'static AtomicU64 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    &LAST
}

#[cfg(target_os = "windows")]
fn drive_root_for(data_dir: &Path) -> String {
    let raw = data_dir.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(raw.as_ref());
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        format!("{}:\\", trimmed[..1].to_ascii_uppercase())
    } else {
        r"C:\".to_string()
    }
}

#[cfg(target_os = "windows")]
fn ensure_windows_sampler_started(data_dir: PathBuf) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static GPU_STARTED: AtomicBool = AtomicBool::new(false);

    if !GPU_STARTED.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            loop {
                let now = now_epoch_ms();
                let demand = last_demand_ms().load(Ordering::Relaxed);
                let active = demand > 0 && now.saturating_sub(demand) <= DEMAND_ACTIVE_WINDOW_MS;
                let should_poll = active && {
                    telemetry_cache()
                        .lock()
                        .map(|c| now.saturating_sub(c.gpu_checked_ms) >= GPU_POLL_MIN_INTERVAL_MS)
                        .unwrap_or(false)
                };
                if should_poll {
                    let gpu = probe_nvidia_gpu();
                    if let Ok(mut cache) = telemetry_cache().lock() {
                        cache.gpu = gpu;
                        cache.gpu_checked_ms = now_epoch_ms();
                    }
                }
                std::thread::sleep(Duration::from_millis(1_500));
            }
        });
    }

    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let disk_root = drive_root_for(&data_dir);
    std::thread::spawn(move || {
        let Some(exe) = ensure_windows_sysmetrics_exe(&data_dir) else {
            return;
        };
        let parent_pid = std::process::id().to_string();
        let Ok(mut child) = Command::new(exe)
            .args([parent_pid.as_str(), disk_root.as_str()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return;
        };
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Some(sample) = parse_win_sampler_line(&line, now_epoch_ms())
                    && let Ok(mut cache) = telemetry_cache().lock()
                {
                    cache.host = Some(sample);
                }
            }
        }
        let _ = child.wait();
    });
}

#[cfg(target_os = "linux")]
fn sample_linux_snapshot() -> SystemMetricsSnapshot {
    let cpu_stat = std::fs::read_to_string("/proc/stat").ok();
    let mem_raw = std::fs::read_to_string("/proc/meminfo").ok();

    let cpu_pair = cpu_stat.as_deref().and_then(|txt| {
        let line = txt.lines().next()?;
        let cols: Vec<u64> = line
            .strip_prefix("cpu")?
            .split_whitespace()
            .filter_map(|v| v.parse::<u64>().ok())
            .collect();
        if cols.len() < 4 {
            return None;
        }
        let idle = cols[3].saturating_add(cols.get(4).copied().unwrap_or(0));
        let total: u64 = cols.iter().copied().sum();
        Some((idle, total))
    });

    let mut cpu_percent = None;
    if let (Some(curr), Ok(mut cache)) = (cpu_pair, telemetry_cache().lock()) {
        if let Some(prev) = cache.prev_linux_cpu {
            cpu_percent = compute_cpu_delta_percent(prev, curr);
        }
        cache.prev_linux_cpu = Some(curr);
    }

    let (memory_used_mb, memory_total_mb, memory_percent) = mem_raw
        .as_deref()
        .and_then(parse_proc_meminfo)
        .map_or((None, None, None), |(u, t, p)| (Some(u), Some(t), Some(p)));

    SystemMetricsSnapshot {
        ok: true,
        sampled_at_ms: now_epoch_ms(),
        platform: std::env::consts::OS.to_string(),
        cpu_percent,
        cpu_cores: cpu_cores(),
        memory_used_mb,
        memory_total_mb,
        memory_percent,
        disk_label: None,
        disk_free_gb: None,
        disk_total_gb: None,
        disk_used_percent: None,
        gpu: None,
    }
}

fn snapshot_from_cache() -> SystemMetricsSnapshot {
    let (host, gpu) = telemetry_cache()
        .lock()
        .map(|c| (c.host.clone(), c.gpu.clone()))
        .unwrap_or((None, None));
    let Some(host) = host else {
        return SystemMetricsSnapshot {
            ok: true,
            sampled_at_ms: now_epoch_ms(),
            platform: std::env::consts::OS.to_string(),
            cpu_percent: None,
            cpu_cores: cpu_cores(),
            memory_used_mb: None,
            memory_total_mb: None,
            memory_percent: None,
            disk_label: None,
            disk_free_gb: None,
            disk_total_gb: None,
            disk_used_percent: None,
            gpu,
        };
    };
    let memory_percent = Some(calc_percent(
        host.memory_used_mb as f64,
        host.memory_total_mb as f64,
    ));
    let disk_used_percent = (host.disk_total_gb > 0.0).then(|| {
        let used = (host.disk_total_gb - host.disk_free_gb).max(0.0);
        calc_percent(f64::from(used), f64::from(host.disk_total_gb))
    });
    SystemMetricsSnapshot {
        ok: true,
        sampled_at_ms: host.sampled_at_ms,
        platform: std::env::consts::OS.to_string(),
        cpu_percent: Some(host.cpu_percent),
        cpu_cores: cpu_cores(),
        memory_used_mb: Some(host.memory_used_mb),
        memory_total_mb: Some(host.memory_total_mb),
        memory_percent,
        disk_label: Some(host.disk_label),
        disk_free_gb: Some(host.disk_free_gb),
        disk_total_gb: Some(host.disk_total_gb),
        disk_used_percent,
        gpu,
    }
}

/// Returns the latest cached host performance telemetry snapshot (`GET /desktop/system-metrics`).
pub(crate) async fn handle_system_metrics(
    state: std::sync::Arc<DesktopState>,
) -> Response<DesktopBody> {
    #[cfg(target_os = "windows")]
    {
        last_demand_ms().store(now_epoch_ms(), Ordering::Relaxed);
        ensure_windows_sampler_started(state.data_dir.clone());
        let has_sample = telemetry_cache()
            .lock()
            .map(|c| c.host.is_some())
            .unwrap_or(true);
        if !has_sample {
            for _ in 0..9 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let ready = telemetry_cache()
                    .lock()
                    .map(|c| c.host.is_some())
                    .unwrap_or(true);
                if ready {
                    break;
                }
            }
        }
        let snapshot = snapshot_from_cache();
        json_response(StatusCode::OK, &snapshot)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = state;
        let snapshot = tokio::task::spawn_blocking(sample_linux_snapshot)
            .await
            .unwrap_or_else(|_| snapshot_from_cache());
        json_response(StatusCode::OK, &snapshot)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = state;
        let snapshot = snapshot_from_cache();
        json_response(StatusCode::OK, &snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_win_sampler_line_valid_and_invalid() {
        let sample = parse_win_sampler_line("18.4\t14336\t32768\t182.5\t931.3\tD:\n", 1234)
            .expect("valid sample");
        assert_eq!(sample.sampled_at_ms, 1234);
        assert!((sample.cpu_percent - 18.4).abs() < 0.05);
        assert_eq!(sample.memory_used_mb, 14336);
        assert_eq!(sample.memory_total_mb, 32768);
        assert!((sample.disk_free_gb - 182.5).abs() < 0.05);
        assert!((sample.disk_total_gb - 931.3).abs() < 0.05);
        assert_eq!(sample.disk_label, "D:");

        assert!(parse_win_sampler_line("bad\tline", 1).is_none());
        assert!(parse_win_sampler_line("10.0\t0\t0\t10.0\t20.0\tC:", 1).is_none());
    }

    #[test]
    fn parse_nvidia_smi_csv_parses_rtx_and_rejects_bad() {
        let gpu = parse_nvidia_smi_csv("NVIDIA GeForce RTX 4070 Ti, 22, 2418, 12282, 36.48\n")
            .expect("valid gpu");
        assert_eq!(gpu.name, "NVIDIA GeForce RTX 4070 Ti");
        assert!((gpu.util_percent - 22.0).abs() < 0.05);
        assert_eq!(gpu.mem_used_mb, 2418);
        assert_eq!(gpu.mem_total_mb, 12282);
        assert!((gpu.mem_percent - 19.7).abs() < 0.1);
        assert_eq!(gpu.temp_c, Some(36.5));

        assert!(parse_nvidia_smi_csv("").is_none());
        assert!(parse_nvidia_smi_csv("GPU, 10, 0, 0, 40").is_none());
    }

    #[test]
    fn parse_proc_meminfo_and_cpu_delta() {
        let raw = "MemTotal:       32768000 kB\nMemFree:         8000000 kB\nMemAvailable:   16384000 kB\n";
        let (used, total, pct) = parse_proc_meminfo(raw).expect("meminfo");
        assert_eq!(used, 16000);
        assert_eq!(total, 32000);
        assert!((pct - 50.0).abs() < 0.1);

        let cpu = compute_cpu_delta_percent((100, 200), (160, 300)).expect("cpu");
        assert!((cpu - 40.0).abs() < 0.1);
        assert!(compute_cpu_delta_percent((100, 200), (100, 200)).is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_sysmetrics_helper_compiles_with_csc() {
        let csc_exists = [
            r"C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe",
            r"C:\Windows\Microsoft.NET\Framework\v4.0.30319\csc.exe",
        ]
        .iter()
        .any(|p| Path::new(p).is_file());
        if csc_exists {
            let tmp = tempfile::TempDir::new().expect("tempdir");
            let exe = ensure_windows_sysmetrics_exe(tmp.path())
                .expect("WINDOWS_SYSMETRICS_CS must compile with csc.exe");
            assert!(exe.is_file());
        }
    }
}
