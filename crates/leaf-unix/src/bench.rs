//! Linux backend of rf_win::bench. Status: PARTIAL (`machine` is read from /proc and os-release; the comparison with Windows file managers does not apply: `detect` finds none)

use leaf_common::stub_err;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};


/// This PC for the result card: the CPU's model name (`/proc/cpuinfo`), logical cores, installed memory in GB (`/proc/meminfo`), the
/// distribution (`PRETTY_NAME` of `/etc/os-release`, with the kernel release) and SSD/HDD of the test folder's disk.
pub fn machine(test_dir: &Path) -> Machine {
    let cpu = std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|t| cpu_model(&t)).unwrap_or_default();
    let ram_gb = std::fs::read_to_string("/proc/meminfo").ok().and_then(|t| mem_total_kb(&t)).map_or(0, |kb| (kb as f64 / (1u64 << 20) as f64).round() as u32);
    let os = ["/etc/os-release", "/usr/lib/os-release"].iter().find_map(|p| std::fs::read_to_string(p).ok()).and_then(|t| pretty_name(&t)).unwrap_or_else(|| "Linux".to_string());
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).unwrap_or_default();
    let disk = match crate::drives::seek_penalty(test_dir) {
        Some(true) => "HDD",
        Some(false) => "SSD",
        None => "",
    };
    Machine {
        cpu,
        cores: std::thread::available_parallelism().map_or(0, |n| n.get() as u32),
        ram_gb,
        windows: if kernel.is_empty() { os } else { format!("{os} ({kernel})") },
        disk: disk.into(),
    }
}

/// `model name	: AMD Ryzen 7 ...` (the first one; ARM boards have `Model` or `Hardware` instead).
fn cpu_model(text: &str) -> Option<String> {
    ["model name", "Model", "Hardware"].iter().find_map(|key| {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            (k.trim() == *key && !v.trim().is_empty()).then(|| v.split_whitespace().collect::<Vec<_>>().join(" "))
        })
    })
}

/// `MemTotal:       16318244 kB`.
fn mem_total_kb(text: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse().ok())
}

fn pretty_name(text: &str) -> Option<String> {
    text.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")).map(|v| v.trim().trim_matches(['"', '\'']).to_string()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod machine_tests {
    use super::*;

    #[test]
    fn machine_text_is_read() {
        assert_eq!(cpu_model("processor\t: 0\nmodel name\t: AMD  Ryzen 7\t5800X\n").as_deref(), Some("AMD Ryzen 7 5800X"));
        assert_eq!(mem_total_kb("MemTotal:       16318244 kB\nMemFree: 1 kB\n"), Some(16318244));
        assert_eq!(pretty_name("NAME=\"Arch\"\nPRETTY_NAME=\"CachyOS Linux\"\n").as_deref(), Some("CachyOS Linux"));
    }
}

/// Runs `f` and reports [`InProcess`] for it: its time, the CPU time of this process meanwhile and the most private memory taken above
/// what it had at the start. Twin of rf-win's `bench::measure_in_process`.
pub fn measure_in_process<T>(f: impl FnOnce() -> T) -> (T, InProcess) {
    let start_mem = private_bytes();
    let start_cpu = cpu_ms();
    let done = Arc::new(AtomicBool::new(false));
    let peak = Arc::new(AtomicU64::new(start_mem));
    let sampler = {
        let (done, peak) = (done.clone(), peak.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                peak.fetch_max(private_bytes(), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let t = Instant::now();
    let out = f();
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    done.store(true, Ordering::Relaxed);
    let _ = sampler.join();
    let end_cpu = cpu_ms();
    peak.fetch_max(private_bytes(), Ordering::Relaxed);
    let extra = peak.load(Ordering::Relaxed).saturating_sub(start_mem);
    (out, InProcess { ms, cpu_ms: (end_cpu - start_cpu).max(0.0), extra_mb: extra as f64 / 1048576.0 })
}

fn private_bytes() -> u64 {
    process_memory(std::process::id()).map_or(0, |m| m.1)
}

/// User and system time of all threads of this process.
fn cpu_ms() -> f64 {
    // SAFETY: an all-zero rusage is a valid value, and getrusage only writes into the one it is given
    let u = unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        u
    };
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    ms(u.ru_utime) + ms(u.ru_stime)
}

// TYPE-COPY(rf-win src/bench.rs:45)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum AppKind {
    Leaf,
    Explorer,
    Files,
    FilePilot,
}

impl AppKind {
    pub fn name(self) -> &'static str {
        match self {
            AppKind::Leaf => "leaf",
            AppKind::Explorer => "File Explorer",
            AppKind::Files => "Files",
            AppKind::FilePilot => "File Pilot",
        }
    }
}

// TYPE-COPY(rf-win src/bench.rs:65)
#[derive(Debug, Clone)]
pub struct App {
    pub kind: AppKind,
    pub exe: PathBuf,
    pub env: Vec<(String, String)>,
}

pub fn detect() -> Vec<App> {
    Vec::new()
}

// TYPE-COPY(rf-win src/bench.rs:307)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct OpenResult {
    pub settled_ms: f64,
    pub window_ms: f64,
    pub cpu_ms: f64,
    pub ram: u64,
    pub peak_ram: u64,
    #[serde(default)]
    pub private: u64,
    #[serde(default)]
    pub private_ws: u64,
    pub shared: bool,
    pub timed_out: bool,
    pub changes: Vec<f64>,
    pub process: String,
}

pub fn measure_open(_app: &App, _folder: &Path, _timeout: Duration, _cancel: &AtomicBool) -> anyhow::Result<OpenResult> {
    stub_err!("bench::measure_open")
}

// TYPE-COPY(rf-win src/bench.rs:500)
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Machine {
    pub cpu: String,
    pub cores: u32,
    pub ram_gb: u32,
    pub windows: String,
    pub disk: String,
}

pub fn shell_copy_quiet(_sources: &[PathBuf], _dest_dir: &Path) -> anyhow::Result<()> {
    stub_err!("bench::shell_copy_quiet")
}

// TYPE-COPY(rf-win bench.rs:689)
#[derive(Debug, Clone, Copy)]
pub struct InProcess {
    pub ms: f64,
    pub cpu_ms: f64,
    pub extra_mb: f64,
}

/// (resident set, private bytes, open handles) of a running process, from `/proc/<pid>/status` (`VmRSS`, `RssAnon`) and the entries of
/// `/proc/<pid>/fd`. Twin of rf-win's `bench::process_memory`.
pub fn process_memory(pid: u32) -> Option<(u64, u64, u32)> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let kb = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)?.split_whitespace().next()?.parse::<u64>().ok()).map(|v| v * 1024);
    let rss = kb("VmRSS:")?;
    let private = kb("RssAnon:").unwrap_or(rss);
    let handles = std::fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |d| d.count() as u32);
    Some((rss, private, handles))
}

/// The graphics adapters: the NVIDIA driver's own model name when it is there, else the vendor of each `/sys/class/drm/card*` with
/// the driver in use ("AMD (amdgpu)"). Twin of rf-win's `bench::gpu_names`.
pub fn gpu_names() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc/driver/nvidia/gpus") {
        for g in dir.flatten() {
            if let Ok(info) = std::fs::read_to_string(g.path().join("information"))
                && let Some(model) = info.lines().find_map(|l| l.strip_prefix("Model:")).map(|m| m.trim().to_string())
                && !out.contains(&model)
            {
                out.push(model);
            }
        }
    }
    if let Ok(dir) = std::fs::read_dir("/sys/class/drm") {
        let mut cards: Vec<_> = dir.flatten().filter(|e| e.file_name().to_string_lossy().strip_prefix("card").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))).collect();
        cards.sort_by_key(|e| e.file_name());
        for c in cards {
            let dev = c.path().join("device");
            let vendor = std::fs::read_to_string(dev.join("vendor")).unwrap_or_default();
            let driver = std::fs::read_link(dev.join("driver")).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
            let name = match vendor.trim() {
                "0x10de" if !out.is_empty() => continue,
                "0x10de" => "NVIDIA",
                "0x1002" => "AMD",
                "0x8086" => "Intel",
                _ => "Graphics adapter",
            };
            let name = if driver.is_empty() { name.to_string() } else { format!("{name} ({driver})") };
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}
