//! This PC's and this process's figures that std cannot read on Windows — a narrow, safe API.
//!
//! Every function returns `None` when the figure cannot be read (and always on an OS other
//! than Windows: the gateway reads `/proc` itself on Linux). Nothing here writes, allocates
//! beyond a small buffer, or holds a handle past the call: `GetCurrentProcess` is a pseudo
//! handle that needs no closing.

/// The process's working set (resident memory) now and at its peak, bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessMemory {
    pub working_set: u64,
    pub peak_working_set: u64,
}

/// The PC's physical memory, bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemory {
    pub total: u64,
    pub available: u64,
}

/// Windows' product name and release, and its build (`22631.4602`), from the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsVersion {
    /// `Windows 10 Pro 22H2` (on Windows 11 the product name still says 10: the build tells).
    pub version: Option<String>,
    pub build: Option<String>,
}

#[cfg(windows)]
mod imp {
    use super::{OsVersion, ProcessMemory, SystemMemory};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    pub fn process_memory() -> Option<ProcessMemory> {
        // SAFETY: a zeroed PROCESS_MEMORY_COUNTERS is a valid value; the call writes at most
        // `cb` bytes into it; the pseudo handle of the current process needs no closing.
        unsafe {
            let mut c: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            c.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) == 0 {
                return None;
            }
            Some(ProcessMemory {
                working_set: c.WorkingSetSize as u64,
                peak_working_set: c.PeakWorkingSetSize as u64,
            })
        }
    }

    pub fn handle_count() -> Option<u64> {
        let mut n: u32 = 0;
        // SAFETY: `n` is a valid out pointer for the call's duration.
        let ok = unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
        (ok != 0).then_some(u64::from(n))
    }

    pub fn system_memory() -> Option<SystemMemory> {
        // SAFETY: a zeroed MEMORYSTATUSEX with its length set is what the call expects.
        unsafe {
            let mut m: MEMORYSTATUSEX = std::mem::zeroed();
            m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut m) == 0 {
                return None;
            }
            Some(SystemMemory {
                total: m.ullTotalPhys,
                available: m.ullAvailPhys,
            })
        }
    }

    pub fn uptime_secs() -> Option<u64> {
        // SAFETY: no arguments, no state.
        Some(unsafe { GetTickCount64() } / 1000)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// A REG_SZ value under HKLM, at most 255 characters.
    fn reg_string(key: &str, value: &str) -> Option<String> {
        let (key, value) = (wide(key), wide(value));
        let mut buf = [0u16; 256];
        let mut size = (buf.len() * 2) as u32;
        // SAFETY: the key and value names are NUL-terminated; `buf` holds `size` bytes and the
        // call writes at most that many; the type out pointer may be null.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        let chars = (size as usize / 2).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..chars]);
        let text = text.trim_end_matches('\0').trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    fn reg_dword(key: &str, value: &str) -> Option<u32> {
        let (key, value) = (wide(key), wide(value));
        let mut out: u32 = 0;
        let mut size = 4u32;
        // SAFETY: as in `reg_string`; `out` holds the 4 bytes a DWORD needs.
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&mut out as *mut u32).cast(),
                &mut size,
            )
        };
        (rc == ERROR_SUCCESS).then_some(out)
    }

    const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

    pub fn os_version() -> Option<OsVersion> {
        let product = reg_string(CURRENT_VERSION, "ProductName");
        let release = reg_string(CURRENT_VERSION, "DisplayVersion")
            .or_else(|| reg_string(CURRENT_VERSION, "ReleaseId"));
        let version = match (product, release) {
            (Some(p), Some(r)) => Some(format!("{p} {r}")),
            (p, r) => p.or(r),
        };
        let build = reg_string(CURRENT_VERSION, "CurrentBuildNumber").map(|b| {
            match reg_dword(CURRENT_VERSION, "UBR") {
                Some(ubr) => format!("{b}.{ubr}"),
                None => b,
            }
        });
        (version.is_some() || build.is_some()).then_some(OsVersion { version, build })
    }

    pub fn cpu_model() -> Option<String> {
        reg_string(
            r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
            "ProcessorNameString",
        )
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{OsVersion, ProcessMemory, SystemMemory};
    pub fn process_memory() -> Option<ProcessMemory> {
        None
    }
    pub fn handle_count() -> Option<u64> {
        None
    }
    pub fn system_memory() -> Option<SystemMemory> {
        None
    }
    pub fn uptime_secs() -> Option<u64> {
        None
    }
    pub fn os_version() -> Option<OsVersion> {
        None
    }
    pub fn cpu_model() -> Option<String> {
        None
    }
}

/// The process's working set now and at its peak (Windows).
pub fn process_memory() -> Option<ProcessMemory> {
    imp::process_memory()
}

/// Handles the process holds open (Windows).
pub fn handle_count() -> Option<u64> {
    imp::handle_count()
}

/// Physical memory of the PC (Windows).
pub fn system_memory() -> Option<SystemMemory> {
    imp::system_memory()
}

/// Seconds since the PC started (Windows).
pub fn uptime_secs() -> Option<u64> {
    imp::uptime_secs()
}

/// Windows' product name / release and build (Windows).
pub fn os_version() -> Option<OsVersion> {
    imp::os_version()
}

/// The CPU's model name (Windows).
pub fn cpu_model() -> Option<String> {
    imp::cpu_model()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_figures_are_read_on_windows() {
        let m = process_memory().expect("working set");
        assert!(m.working_set > 0 && m.peak_working_set >= m.working_set);
        assert!(handle_count().expect("handles") > 0);
        let s = system_memory().expect("RAM");
        assert!(s.total > 0 && s.available <= s.total);
        assert!(uptime_secs().is_some());
        let v = os_version().expect("OS version");
        assert!(v
            .build
            .is_some_and(|b| b.chars().next().is_some_and(|c| c.is_ascii_digit())));
        assert!(cpu_model().is_some_and(|c| !c.is_empty()));
    }

    #[cfg(not(windows))]
    #[test]
    fn elsewhere_every_figure_is_none() {
        assert!(process_memory().is_none() && handle_count().is_none());
        assert!(system_memory().is_none() && uptime_secs().is_none());
        assert!(os_version().is_none() && cpu_model().is_none());
    }
}
