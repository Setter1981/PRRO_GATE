//! The bridge as a Windows service (compiled on Windows only), the same mechanism as the
//! gateway's own service (rust/prro/src/runtime/service/windows.rs) and maria304-tap's: the
//! program registers itself with the service manager (`service install`), which then starts it
//! as `tls-bridge service run …` at boot, without anybody logged on and without a console
//! window anybody could close, and starts it again after a failure. Those two use the
//! `windows-service` wrapper; here the same calls are made through `windows-sys` directly (see
//! Cargo.toml), with the same statuses: RUNNING accepts STOP and PRESHUTDOWN (the notification
//! that leaves a service time to finish when the machine goes down), STOP_PENDING with a wait
//! hint while it stops, STOPPED with the exit code.
//!
//! Unlike a console program, the service installs no console control handler: Windows sends a
//! service `CTRL_LOGOFF_EVENT` whenever any user signs out, which would stop it.

// FFI into advapi32.dll: the only unsafe code besides the DNS module.
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::path::Path;
use std::process::Command;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use windows_sys::core::PWSTR;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_FAILED_SERVICE_CONTROLLER_CONNECT,
    ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
    ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR,
};
use windows_sys::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceConfigW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW,
    QUERY_SERVICE_CONFIGW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SERVICE_ACCEPT_PRESHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_AUTO_START,
    SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS,
    SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONFIG_SERVICE_SID_INFO,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_PRESHUTDOWN, SERVICE_CONTROL_SHUTDOWN,
    SERVICE_CONTROL_STOP, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
    SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_SID_INFO, SERVICE_SID_TYPE_UNRESTRICTED, SERVICE_START, SERVICE_STATUS,
    SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};

use crate::certs;
use crate::cli;
use crate::keep::Keep;
use crate::log::Log;
use crate::service::{self, Layout, ACCOUNT, DISPLAY_NAME, SERVICE_NAME, STOP_WAIT_HINT_SECS};
use crate::state::State;
use crate::{hosts, trust};

/// The standard `DELETE` access right (winnt.h).
const DELETE: u32 = 0x0001_0000;

pub const NOT_ELEVATED: &str = "not elevated: open the command prompt with \"Run as \
                                administrator\" and run it again (nothing was changed)";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// A service-manager handle, closed when dropped.
struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle OpenSCManagerW / OpenServiceW / CreateServiceW returned, closed once.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn code(error: &io::Error) -> Option<u32> {
    error.raw_os_error().and_then(|c| u32::try_from(c).ok())
}

fn explain(what: &str, error: &io::Error) -> String {
    match code(error) {
        Some(ERROR_ACCESS_DENIED) => NOT_ELEVATED.to_owned(),
        Some(ERROR_SERVICE_EXISTS) => format!(
            "service {SERVICE_NAME} is already installed: uninstall it first (the keys stay)"
        ),
        Some(ERROR_SERVICE_MARKED_FOR_DELETE) => format!(
            "service {SERVICE_NAME} is still being removed (a services window open?): close \
             it, wait a moment and run this again"
        ),
        _ => format!("{what}: {error}"),
    }
}

fn open_manager(access: u32) -> io::Result<Handle> {
    // SAFETY: null machine and database names mean this computer's active database.
    let handle = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(handle))
    }
}

fn open_service(manager: &Handle, access: u32) -> io::Result<Handle> {
    let name = wide(SERVICE_NAME);
    // SAFETY: a live manager handle and a NUL-terminated name.
    let handle = unsafe { OpenServiceW(manager.0, name.as_ptr(), access) };
    if handle.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(Handle(handle))
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn set_config<T>(service: &Handle, level: u32, info: &T) -> io::Result<()> {
    // SAFETY: `info` is the structure `level` names, alive for the call.
    check(unsafe { ChangeServiceConfig2W(service.0, level, (info as *const T).cast::<c_void>()) })
}

fn state(service: &Handle) -> io::Result<u32> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: a live service handle with SERVICE_QUERY_STATUS and a valid out-pointer.
    check(unsafe { QueryServiceStatus(service.0, &mut status) })?;
    Ok(status.dwCurrentState)
}

fn icacls(arguments: &[String]) -> Result<(), String> {
    let output = Command::new(hosts::system32("icacls.exe"))
        .args(arguments)
        .output()
        .map_err(|e| format!("icacls cannot run: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "icacls {} failed ({}): {}",
            arguments.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stdout).trim()
        ))
    }
}

/// `service install`: everything is checked before anything is changed; a failure before the
/// service is started takes back what was done (the service, the file rights); the keys, once
/// made, stay. What was done, line by line.
pub fn install(exe: &Path, layout: &Layout) -> Result<Vec<String>, String> {
    let manager = open_manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
        .map_err(|e| explain("cannot open the service manager", &e))?;
    if open_service(&manager, SERVICE_QUERY_STATUS).is_ok() {
        return Err(format!(
            "service {SERVICE_NAME} is already installed: uninstall it first (the keys stay)"
        ));
    }
    let foreign = service::foreign_entries(&layout.dir, &layout.log_folder())?;
    if !foreign.is_empty() {
        return Err(format!(
            "{} holds {} - not the bridge's: install takes this folder's rights for the bridge \
             alone. Give an empty folder or the one `tls-bridge init` wrote",
            layout.dir.display(),
            foreign.join(", ")
        ));
    }
    let keys = certs::keys_present(&layout.dir);
    if keys != 0 && keys != 4 {
        return Err(format!(
            "{} has {keys} of the bridge's 4 files: put the missing ones back, or delete all of \
             them to have new keys made",
            layout.dir.display()
        ));
    }
    if let Some(file) = &layout.trust_file {
        let bytes =
            std::fs::read(file).map_err(|e| format!("--trust-file {}: {e}", file.display()))?;
        if trust::blocks(&bytes).is_empty() {
            return Err(format!(
                "--trust-file {}: no certificate block in it - not a PEM file of trusted roots",
                file.display()
            ));
        }
    }
    let hosts_file = hosts::system_file();
    if layout.manage_hosts && !hosts_file.is_file() {
        return Err(format!(
            "--manage-hosts: {} is not there",
            hosts_file.display()
        ));
    }
    let command_line = service::command_line(
        exe.to_str()
            .ok_or("the program's path is not valid Unicode")?,
        &layout.arguments()?,
    )?;

    let mut done = Vec::new();
    let state_dir = State::of_bridge(&layout.dir).dir;
    for folder in [layout.log_folder(), state_dir.clone()] {
        std::fs::create_dir_all(&folder)
            .map_err(|e| format!("{}: cannot create: {e}", folder.display()))?;
    }
    let service = create(&manager, &command_line, &layout.log)?;
    done.push(format!(
        "service {SERVICE_NAME} registered: account {ACCOUNT}, starts with Windows, restarted \
         after a failure (5 s, 5 s, then every 30 s)"
    ));
    done.push(format!("  command line: {command_line}"));
    let sid = service::service_sid(SERVICE_NAME);
    let mut granted: Vec<&Path> = Vec::new();
    let result = (|| -> Result<(), String> {
        let has_children = std::fs::read_dir(&layout.dir)
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false);
        for arguments in
            service::folder_rights(&layout.dir, &layout.log_folder(), &sid, has_children)
        {
            icacls(&arguments)?;
        }
        done.push(format!(
            "{}: owner Administrators; SYSTEM and Administrators full control, the service \
             read; nobody else (ordinary users can neither list it nor read the keys). {}: the \
             service may write; the journal is readable by any user of this PC (read only). {}: \
             the service may write (its intent records: a change of the two files cut short by a \
             crash is finished at the next start), closed like the keys",
            layout.dir.display(),
            layout.log_folder().display(),
            state_dir.display()
        ));
        if keys == 0 {
            certs::init(&layout.dir).map_err(|e| format!("tls-bridge init: {e}"))?;
            done.push(format!("keys made in {} (init)", layout.dir.display()));
        } else {
            certs::Identity::load(&layout.dir)?;
            done.push(format!("keys kept: {}", layout.dir.display()));
        }
        for file in layout
            .trust_file
            .iter()
            .chain(layout.manage_hosts.then_some(&hosts_file))
        {
            icacls(&service::file_grant(file, &sid))?;
            granted.push(file);
            done.push(format!(
                "{}: the service may read and write it",
                file.display()
            ));
        }
        if let Some(file) = &layout.trust_file {
            // The untouched copy is made now, as an administrator (the service has no right to
            // create files in that folder), and its SHA-256 recorded in the closed state folder.
            let copy = trust::keep_first_copy(file, &State::of_bridge(&layout.dir))?;
            done.push(format!(
                "{}: untouched copy {} - its SHA-256 recorded in {}; only that copy is ever \
                 named or compared with (the service puts the CA in at start, takes it out at \
                 stop)",
                file.display(),
                copy.display(),
                state_dir.display()
            ));
        }
        Ok(())
    })();
    if let Err(why) = result {
        let mut undone = Vec::new();
        for file in &granted {
            if icacls(&service::file_revoke(file, &sid)).is_ok() {
                undone.push(format!("the rights on {}", file.display()));
            }
        }
        // SAFETY: a live handle with DELETE access (CreateServiceW was asked for it).
        if check(unsafe { DeleteService(service.0) }).is_ok() {
            undone.push(format!("the service {SERVICE_NAME}"));
        }
        return Err(format!(
            "{why}\nTaken back: {}. The keys folder keeps its rights and keys.",
            if undone.is_empty() {
                "nothing".to_owned()
            } else {
                undone.join(", ")
            }
        ));
    }
    // SAFETY: a live handle with SERVICE_START; no arguments.
    check(unsafe { StartServiceW(service.0, 0, ptr::null()) }).map_err(|e| {
        format!(
            "{}\nThe service is installed but did not start: {e}",
            done.join("\n")
        )
    })?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match state(&service) {
            Ok(SERVICE_RUNNING) => break,
            Ok(SERVICE_STOPPED) => {
                return Err(format!(
                    "{}\nThe service started and stopped at once: see {}",
                    done.join("\n"),
                    layout.log.display()
                ))
            }
            _ if Instant::now() >= deadline => {
                done.push("the service is still starting after 15 s".to_owned());
                break;
            }
            _ => std::thread::sleep(Duration::from_millis(250)),
        }
    }
    done.push(format!(
        "service {SERVICE_NAME} running. Journal: {}",
        layout.log.display()
    ));
    // What the running service did with the two files (it does it right after it starts).
    std::thread::sleep(Duration::from_secs(3));
    if let Some(file) = &layout.trust_file {
        let ca = trust::Ca::load(&layout.dir)?;
        let present = std::fs::read(file)
            .map(|bytes| trust::contents(&bytes).contains(&Some(ca.der.clone())))
            .unwrap_or(false);
        done.push(format!(
            "{}: the bridge's CA {}",
            file.display(),
            if present {
                "is in it"
            } else {
                "is NOT in it yet - see the journal"
            }
        ));
    }
    if layout.manage_hosts {
        let present = std::fs::read(&hosts_file)
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .lines()
                    .any(|l| l == hosts::LINE)
            })
            .unwrap_or(false);
        done.push(format!(
            "{}: the line '{}' {}",
            hosts_file.display(),
            hosts::LINE,
            if present {
                "is in it"
            } else {
                "is NOT in it yet - see the journal"
            }
        ));
    }
    Ok(done)
}

fn create(manager: &Handle, command_line: &str, log: &Path) -> Result<Handle, String> {
    let name = wide(SERVICE_NAME);
    let display = wide(DISPLAY_NAME);
    let binary = wide(command_line);
    let account = wide(ACCOUNT);
    // SAFETY: a live manager handle; every string NUL-terminated and alive for the call; no
    // load-order group, tag, dependencies or password (a virtual account has none).
    let handle = unsafe {
        CreateServiceW(
            manager.0,
            name.as_ptr(),
            display.as_ptr(),
            SERVICE_CHANGE_CONFIG | SERVICE_START | SERVICE_QUERY_STATUS | DELETE,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            binary.as_ptr(),
            ptr::null(),
            ptr::null_mut(),
            ptr::null(),
            account.as_ptr(),
            ptr::null(),
        )
    };
    if handle.is_null() {
        return Err(explain(
            "cannot register the service",
            &io::Error::last_os_error(),
        ));
    }
    let service = Handle(handle);
    let configured = configure(&service, log);
    if let Err(e) = configured {
        // SAFETY: a live handle with DELETE access.
        unsafe { DeleteService(service.0) };
        return Err(format!(
            "cannot configure the service (it was removed again): {e}"
        ));
    }
    Ok(service)
}

/// The description; restarts after a failure (5 s, 5 s, then 30 s; the count starts again
/// after a day), also when it stops by itself with an error; its own SID in its token (the
/// folder and file rights are granted to it).
fn configure(service: &Handle, log: &Path) -> io::Result<()> {
    let mut text = wide(&service::description(log));
    let description = SERVICE_DESCRIPTIONW {
        lpDescription: text.as_mut_ptr(),
    };
    set_config(service, SERVICE_CONFIG_DESCRIPTION, &description)?;
    let again = |seconds: u32| SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: seconds * 1000,
    };
    let mut actions = [again(5), again(5), again(30)];
    let failure_actions = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 60 * 60,
        lpRebootMsg: ptr::null_mut(),
        lpCommand: ptr::null_mut(),
        cActions: 3,
        lpsaActions: actions.as_mut_ptr(),
    };
    set_config(service, SERVICE_CONFIG_FAILURE_ACTIONS, &failure_actions)?;
    let on_errors = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: 1,
    };
    set_config(service, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, &on_errors)?;
    let sid = SERVICE_SID_INFO {
        dwServiceSidType: SERVICE_SID_TYPE_UNRESTRICTED,
    };
    set_config(service, SERVICE_CONFIG_SERVICE_SID_INFO, &sid)
}

/// The command line the service is registered with.
fn registered_command_line(service: &Handle) -> io::Result<String> {
    let mut needed: u32 = 0;
    // SAFETY: asking for the size with a null buffer of size 0, as documented.
    let ok = unsafe { QueryServiceConfigW(service.0, ptr::null_mut(), 0, &mut needed) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if code(&error) != Some(ERROR_INSUFFICIENT_BUFFER) {
            return Err(error);
        }
    }
    // u64 words: aligned for QUERY_SERVICE_CONFIGW.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    // SAFETY: a buffer of at least `needed` bytes, aligned for the structure.
    check(unsafe { QueryServiceConfigW(service.0, config, needed, &mut needed) })?;
    // SAFETY: filled by the call above; the path is a NUL-terminated string inside `buffer`.
    let text = unsafe {
        let path = (*config).lpBinaryPathName;
        let mut length = 0;
        while *path.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(path, length))
    };
    Ok(text)
}

/// `service uninstall`: stop (the service takes the two files back out as it stops), take them
/// out once more as an administrator (for the paths it was registered with — after a crash the
/// service could not), take its rights on them away, remove it. The keys and the log stay.
pub fn uninstall(log: &Log) -> Result<Vec<String>, String> {
    let manager = open_manager(SC_MANAGER_CONNECT)
        .map_err(|e| explain("cannot open the service manager", &e))?;
    let service = match open_service(
        &manager,
        SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG | SERVICE_STOP | DELETE,
    ) {
        Ok(service) => service,
        Err(e) if code(&e) == Some(ERROR_SERVICE_DOES_NOT_EXIST) => {
            return Ok(vec![format!(
                "service {SERVICE_NAME} is not installed - nothing to remove"
            )])
        }
        Err(e) => return Err(explain("cannot open the service", &e)),
    };
    let line = registered_command_line(&service)
        .map_err(|e| explain("cannot read the service's command line", &e))?;
    let arguments = service::split_command_line(&line);
    // "<exe>" service run --dir … : the flags start at the fourth word.
    let options = cli::parse(arguments.get(3..).unwrap_or(&[]), cli::SERVICE_RUN).ok();
    let mut done = Vec::new();
    if state(&service).map_err(|e| explain("cannot ask the service", &e))? != SERVICE_STOPPED {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: a live handle with SERVICE_STOP and a valid out-pointer. A service already on
        // its way down refuses a second stop; what matters is whether it reaches STOPPED.
        unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
        let deadline = Instant::now() + Duration::from_secs(STOP_WAIT_HINT_SECS + 15);
        while state(&service).map_err(|e| explain("cannot ask the service", &e))? != SERVICE_STOPPED
        {
            if Instant::now() >= deadline {
                return Err(format!(
                    "service {SERVICE_NAME} did not stop within {} s - it was NOT removed",
                    STOP_WAIT_HINT_SECS + 15
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        done.push(format!("service {SERVICE_NAME} stopped"));
    }
    let sid = service::service_sid(SERVICE_NAME);
    if let Some(options) = options {
        let dir = options.dir.clone().unwrap_or_default();
        // The same as after a failed start: also when the bridge's CA cannot be read.
        let (keep, note) =
            Keep::after_failed_start(&dir, options.trust_file.as_deref(), options.manage_hosts);
        if let Some(note) = note {
            done.push(note);
        }
        let hosts_file = keep.hosts.clone();
        keep.undo(log);
        for file in options.trust_file.iter().chain(hosts_file.as_ref()) {
            match icacls(&service::file_revoke(file, &sid)) {
                Ok(()) => done.push(format!(
                    "{}: the service's rights taken away",
                    file.display()
                )),
                Err(e) => done.push(format!("{}: {e}", file.display())),
            }
        }
        done.push(format!(
            "kept: the keys in {} and the log {}",
            dir.display(),
            options.log.as_deref().unwrap_or(Path::new("?")).display()
        ));
    } else {
        done.push(format!(
            "the registered command line was not understood: {line}"
        ));
    }
    // SAFETY: a live handle with DELETE access.
    check(unsafe { DeleteService(service.0) })
        .map_err(|e| explain("cannot remove the service", &e))?;
    done.push(format!("service {SERVICE_NAME} removed"));
    Ok(done)
}

/// What the service does while it runs: serve until the receiver turns true, then return the
/// exit code the service manager records (0: stopped as asked).
pub type Body = Box<dyn FnOnce(watch::Receiver<bool>) -> u32 + Send>;

static BODY: Mutex<Option<Body>> = Mutex::new(None);
static STOP: OnceLock<watch::Sender<bool>> = OnceLock::new();
/// The status handle (an address; the handle itself is not `Send`).
static STATUS: OnceLock<usize> = OnceLock::new();

/// Hands this process to the service manager and runs `body` as the service. Returns when the
/// service has stopped.
pub fn run(body: Body) -> Result<(), String> {
    *BODY.lock().unwrap_or_else(|p| p.into_inner()) = Some(body);
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: the table (ended by the null entry) and the name outlive the call, which returns
    // only when the service has stopped.
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        if code(&error) == Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) {
            return Err(
                "`service run` is started by the Windows service manager, not by hand - \
                        use `tls-bridge run` in a console, or `service install`"
                    .to_owned(),
            );
        }
        return Err(format!("the service manager: {error}"));
    }
    Ok(())
}

unsafe extern "system" fn service_main(_count: u32, _arguments: *mut PWSTR) {
    serve_as_service();
}

unsafe extern "system" fn on_control(
    control: u32,
    _event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    handle_control(control)
}

fn serve_as_service() {
    let Some(body) = BODY.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return;
    };
    let (stop, stopped) = watch::channel(false);
    let _ = STOP.set(stop);
    let name = wide(SERVICE_NAME);
    // SAFETY: a NUL-terminated name and a handler that lives as long as the process.
    let handle =
        unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(on_control), ptr::null()) };
    if handle.is_null() {
        return;
    }
    let _ = STATUS.set(handle.expose_provenance());
    report(SERVICE_RUNNING, 0, Duration::ZERO);
    let exit_code = body(stopped);
    report(SERVICE_STOPPED, exit_code, Duration::ZERO);
}

fn handle_control(control: u32) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_PRESHUTDOWN | SERVICE_CONTROL_SHUTDOWN => {
            report(
                SERVICE_STOP_PENDING,
                0,
                Duration::from_secs(STOP_WAIT_HINT_SECS),
            );
            if let Some(stop) = STOP.get() {
                let _ = stop.send_replace(true);
            }
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

fn report(state: u32, exit_code: u32, wait_hint: Duration) {
    let Some(&address) = STATUS.get() else {
        return;
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_PRESHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: if exit_code == 0 {
            NO_ERROR
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR
        },
        dwServiceSpecificExitCode: exit_code,
        dwCheckPoint: 0,
        dwWaitHint: u32::try_from(wait_hint.as_millis()).unwrap_or(u32::MAX),
    };
    let handle: SERVICE_STATUS_HANDLE = ptr::with_exposed_provenance_mut(address);
    // SAFETY: the handle RegisterServiceCtrlHandlerExW returned (valid for the process's life)
    // and a status structure alive for the call.
    unsafe { SetServiceStatus(handle, &status) };
}
