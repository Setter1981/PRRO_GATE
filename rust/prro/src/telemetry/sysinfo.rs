//! Cheap readers of this PC and this process — std, `/proc` on Linux, `fs4` (already a
//! dependency) for disk space, and on Windows the workspace's `prro_hostinfo` (a few Win32
//! calls behind a safe API: working set, handles, OS version + build, CPU model, RAM, uptime).
//! Every reader returns `None` rather than fail, and a report never fails over one.

use std::path::Path;

use prro_telemetry_contract::Host;

/// The gateway's resident memory now and at its peak (bytes), and its thread count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcMemory {
    pub rss: Option<u64>,
    pub rss_peak: Option<u64>,
    pub threads: Option<u32>,
}

#[cfg(target_os = "linux")]
fn status_field(text: &str, name: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(name))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

pub fn process_memory() -> ProcMemory {
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
            return ProcMemory::default();
        };
        ProcMemory {
            rss: status_field(&text, "VmRSS:").map(|kb| kb * 1024),
            rss_peak: status_field(&text, "VmHWM:").map(|kb| kb * 1024),
            threads: status_field(&text, "Threads:").and_then(|n| u32::try_from(n).ok()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Windows: the working set (`prro_hostinfo`); `None` elsewhere.
        let m = prro_hostinfo::process_memory();
        ProcMemory {
            rss: m.map(|m| m.working_set),
            rss_peak: m.map(|m| m.peak_working_set),
            threads: None,
        }
    }
}

/// Open file descriptors (Linux) or handles (Windows).
pub fn open_handles() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc/self/fd")
            .ok()
            .map(|d| d.count() as u64)
    }
    #[cfg(not(target_os = "linux"))]
    {
        prro_hostinfo::handle_count()
    }
}

pub fn file_size(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// The WAL files of the two databases together.
pub fn wal_bytes(main: &Path, secure: &Path) -> Option<u64> {
    let wal = |p: &Path| {
        let mut name = p.as_os_str().to_os_string();
        name.push("-wal");
        file_size(Path::new(&name))
    };
    match (wal(main), wal(secure)) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    }
}

/// (total, free) bytes of the volume holding `path`.
pub fn volume(path: &Path) -> (Option<u64>, Option<u64>) {
    let dir = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .map(|p| p.to_path_buf())
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    };
    (fs4::total_space(&dir).ok(), fs4::available_space(&dir).ok())
}

#[cfg(target_os = "linux")]
fn meminfo(name: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/meminfo").ok()?;
    meminfo_bytes(&text, name)
}

/// The value of the `/proc/meminfo` line `name` (`MemTotal:`) in bytes — the file gives
/// kilobytes (the deciding part of `meminfo`, kept apart from the reading).
#[cfg(target_os = "linux")]
pub fn meminfo_bytes(text: &str, name: &str) -> Option<u64> {
    status_field(text, name).map(|kb| kb * 1024)
}

/// Whether this process runs as a Windows service (set by the service entry).
static RUN_AS_SERVICE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by the Windows service entry before it serves.
pub fn mark_running_as_service() {
    RUN_AS_SERVICE.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn exe_location() -> &'static str {
    let Ok(exe) = std::env::current_exe() else {
        return "unknown";
    };
    exe_class(&exe.to_string_lossy(), cfg!(windows))
}

/// `installed` for an executable under Program Files (Windows) or `/opt/`, `/usr/` (elsewhere),
/// otherwise `elsewhere` — never the path (the deciding part of `exe_location`, kept apart from
/// the reading).
pub fn exe_class(exe: &str, windows: bool) -> &'static str {
    let text = exe.to_lowercase();
    let installed = if windows {
        text.contains("\\program files")
    } else {
        text.starts_with("/opt/") || text.starts_with("/usr/")
    };
    if installed {
        "installed"
    } else {
        "elsewhere"
    }
}

/// This PC. `hostname` only when `with_hostname` (level 2).
pub fn host(data_path: &Path, with_hostname: bool) -> Host {
    let (total, free) = volume(data_path);
    let offset = chrono::Local::now().offset().local_minus_utc() / 60;
    let mut h = Host {
        os_family: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        logical_cores: std::thread::available_parallelism()
            .ok()
            .and_then(|n| u32::try_from(n.get()).ok()),
        data_volume_total_bytes: total,
        data_volume_free_bytes: free,
        utc_offset_minutes: Some(offset),
        time_zone: short_name(std::env::var("TZ").ok()),
        locale: short_name(
            ["LC_ALL", "LANG"]
                .iter()
                .find_map(|k| std::env::var(k).ok()),
        ),
        run_as: if RUN_AS_SERVICE.load(std::sync::atomic::Ordering::Relaxed) {
            "windows_service".to_string()
        } else if cfg!(windows) {
            "console".to_string()
        } else {
            "unknown".to_string()
        },
        exe_location: exe_location().to_string(),
        ..Host::default()
    };
    #[cfg(target_os = "linux")]
    {
        h.os_version = std::fs::read_to_string("/etc/os-release")
            .ok()
            .and_then(|t| {
                t.lines()
                    .find_map(|l| l.strip_prefix("PRETTY_NAME="))
                    .map(|v| v.trim_matches('"').chars().take(80).collect())
            });
        h.os_build = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .map(|s| s.trim().chars().take(80).collect());
        h.cpu_model = std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("model name"))
                .map(|v| {
                    v.trim_start_matches([' ', '\t', ':'])
                        .chars()
                        .take(80)
                        .collect()
                })
        });
        h.ram_total_bytes = meminfo("MemTotal:");
        h.ram_available_bytes = meminfo("MemAvailable:");
        h.machine_uptime_s = std::fs::read_to_string("/proc/uptime").ok().and_then(|t| {
            t.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .map(|s| s as u64)
        });
        if h.time_zone.is_none() {
            h.time_zone = short_name(
                std::fs::read_to_string("/etc/timezone")
                    .ok()
                    .map(|s| s.trim().to_string()),
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Windows: the registry and two kernel calls (`prro_hostinfo`); `None` elsewhere.
        if let Some(v) = prro_hostinfo::os_version() {
            h.os_version = v.version.map(|s| s.chars().take(80).collect());
            h.os_build = v.build.map(|s| s.chars().take(40).collect());
        }
        h.cpu_model = prro_hostinfo::cpu_model().map(|s| s.trim().chars().take(80).collect());
        if let Some(m) = prro_hostinfo::system_memory() {
            h.ram_total_bytes = Some(m.total);
            h.ram_available_bytes = Some(m.available);
        }
        h.machine_uptime_s = prro_hostinfo::uptime_secs();
    }
    if with_hostname {
        h.hostname = host_name();
    }
    h
}

/// This computer's name as the system gives it, at most 64 characters.
pub fn host_name() -> Option<String> {
    #[cfg(target_os = "linux")]
    let name = std::fs::read_to_string("/proc/sys/kernel/hostname").ok();
    #[cfg(not(target_os = "linux"))]
    let name = std::env::var("COMPUTERNAME").ok();
    name.map(|s| s.trim().chars().take(64).collect())
}

/// A zone or locale name as the environment or `/etc/timezone` gives it (the deciding part of
/// [`host`], kept apart from the reading): kept when it is not empty and shorter than 64
/// bytes — anything longer is not a name and is not sent.
pub fn short_name(raw: Option<String>) -> Option<String> {
    raw.filter(|s| !s.is_empty() && s.len() < 64)
}
