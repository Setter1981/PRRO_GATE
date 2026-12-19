//! What differs per platform, as data (design §4.4, §4.3, §10): where the state and the
//! configuration live, which unit types the platform's service manager has, whether paths
//! compare without regard to case. Everything is a plain value of [`Os`], so every platform's
//! answer is tested on any platform.

use std::ffi::OsString;
use std::path::PathBuf;

/// The platforms whose layout this build knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

/// The program's name in the neutral folders (§4.4).
pub const NAME: &str = "prro-updater";

/// The vendor folder under `%ProgramData%` (§4.4: `%ProgramData%\<vendor>\updater\`).
pub const WINDOWS_VENDOR: &str = "Prro";

/// The configuration file's name inside the configuration folder.
pub const CONFIG_FILE: &str = "config.json";

impl Os {
    /// The platform this build runs on (anything that is neither Windows nor macOS is laid out
    /// as Linux).
    pub fn this() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }

    /// The state folder (§4.4): records, journal, accepted manifests, staging, status. `env`
    /// reads an environment variable (on Windows, `ProgramData`; when it is not set, the
    /// system's usual `C:\ProgramData`).
    pub fn state_dir(self, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
        match self {
            Os::Windows => env("ProgramData")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
                .join(WINDOWS_VENDOR)
                .join("updater"),
            Os::Linux => PathBuf::from("/var/lib").join(NAME),
            Os::MacOs => PathBuf::from("/Library/Application Support").join(NAME),
        }
    }

    /// The configuration file (§4.4): beside the state on Windows and macOS, under `/etc` on
    /// Linux.
    pub fn config_file(self, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
        match self {
            Os::Linux => PathBuf::from("/etc").join(NAME).join(CONFIG_FILE),
            Os::Windows | Os::MacOs => self.state_dir(env).join(CONFIG_FILE),
        }
    }

    /// The `unit.type` values this platform's service manager answers to (§4.3); a record of
    /// another type is `refused: not supported here`.
    pub fn unit_types(self) -> &'static [&'static str] {
        match self {
            Os::Windows => &["windows-service"],
            Os::Linux => &["systemd"],
            Os::MacOs => &["launchd"],
        }
    }

    /// The platform's name in the probe's output: `windows`, `linux`, `macos`.
    pub fn name(self) -> &'static str {
        match self {
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::MacOs => "macos",
        }
    }

    /// Do two paths that differ only in case name the same folder? (Windows: yes; macOS: on
    /// its default volume format, yes; Linux: no.)
    pub fn case_insensitive_paths(self) -> bool {
        match self {
            Os::Windows | Os::MacOs => true,
            Os::Linux => false,
        }
    }
}

/// The target triple this build is for (the build script's `TARGET`).
pub const OWN_TARGET: &str = env!("PRRO_UPDATER_TARGET");

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn the_state_and_configuration_folders_per_platform() {
        let program_data = |name: &str| (name == "ProgramData").then(|| OsString::from("D:\\PD"));
        assert_eq!(
            Os::Windows.state_dir(&program_data),
            PathBuf::from("D:\\PD").join("Prro").join("updater")
        );
        assert_eq!(
            Os::Windows.state_dir(&no_env),
            PathBuf::from(r"C:\ProgramData")
                .join("Prro")
                .join("updater")
        );
        assert_eq!(
            Os::Windows.config_file(&program_data),
            PathBuf::from("D:\\PD")
                .join("Prro")
                .join("updater")
                .join("config.json")
        );
        assert_eq!(
            Os::Linux.state_dir(&no_env),
            PathBuf::from("/var/lib/prro-updater")
        );
        assert_eq!(
            Os::Linux.config_file(&no_env),
            PathBuf::from("/etc/prro-updater/config.json")
        );
        assert_eq!(
            Os::MacOs.state_dir(&no_env),
            PathBuf::from("/Library/Application Support/prro-updater")
        );
        assert_eq!(
            Os::MacOs.config_file(&no_env),
            PathBuf::from("/Library/Application Support/prro-updater/config.json")
        );
    }

    #[test]
    fn each_platform_has_its_own_unit_type_and_case_rule() {
        assert_eq!(Os::Windows.unit_types(), &["windows-service"]);
        assert_eq!(Os::Linux.unit_types(), &["systemd"]);
        assert_eq!(Os::MacOs.unit_types(), &["launchd"]);
        assert!(Os::Windows.case_insensitive_paths());
        assert!(Os::MacOs.case_insensitive_paths());
        assert!(!Os::Linux.case_insensitive_paths());
        assert_eq!(
            [Os::Windows.name(), Os::Linux.name(), Os::MacOs.name()],
            ["windows", "linux", "macos"]
        );
    }

    /// The build this test runs in is laid out as its own platform, and knows its target.
    #[test]
    fn this_build_knows_its_platform_and_target() {
        let os = Os::this();
        if cfg!(windows) {
            assert_eq!(os, Os::Windows);
        } else if cfg!(target_os = "macos") {
            assert_eq!(os, Os::MacOs);
        } else {
            assert_eq!(os, Os::Linux);
        }
        assert!(!OWN_TARGET.is_empty());
        assert!(crate::names::is_variant(OWN_TARGET), "{OWN_TARGET}");
    }
}
