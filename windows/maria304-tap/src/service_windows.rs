//! The tap as a Windows service (compiled on Windows only) — the same mechanism as the
//! gateway's own service (`rust/prro/src/runtime/service/windows.rs`, the same crate and
//! version): the program registers itself with the service manager (`service install`), which
//! then starts it as `maria304-tap service run …` at boot, without anybody logged on and
//! without a console window that somebody could close, and starts it again after a crash.
//!
//! Unlike a console program, a service must NOT install a console control handler: Windows
//! sends it `CTRL_LOGOFF_EVENT` whenever any user signs out, which would stop the tap in the
//! middle of a shift. The service stops only when the service manager says so (stop, or the
//! machine going down: PRESHUTDOWN), and that stop is the same graceful stop as Ctrl+C.

// `define_windows_service!` expands to an unsafe block in this module. Nothing else here is.
#![allow(unsafe_code)]

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::stop::Stop;

const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const ERROR_SERVICE_EXISTS: i32 = 1073;

/// What the service manager is told a stop may take: the tap's own bounded waits (session
/// 3 s, listener 2 s, spool 5 s, heartbeat 2 s) and a margin.
pub const STOP_WAIT_HINT: Duration = Duration::from_secs(20);

fn translate(name: &str, error: windows_service::Error) -> String {
    let code = match &error {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    };
    match code {
        Some(ERROR_ACCESS_DENIED) => {
            "this needs an administrator's command prompt (access denied)".to_owned()
        }
        Some(ERROR_SERVICE_DOES_NOT_EXIST) => format!("service {name:?} is not installed"),
        Some(ERROR_SERVICE_EXISTS) => format!("service {name:?} is already installed"),
        Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => {
            "`service run` is started by the Windows service manager, not by hand - use \
             `maria304-tap run` in a console, or `service install` and start the service"
                .to_owned()
        }
        _ => format!("Windows service manager: {error}"),
    }
}

/// Register the service: it starts with Windows, runs `exe <arguments>`, and is started again
/// by the service manager 5 s after a crash or an exit with an error (5 s again, then 30 s
/// for any further one within a day) — the tap is in the path of the register: the sooner it
/// is back, the sooner 1C can sell. Registered, not started.
pub fn install(
    name: &str,
    exe: &Path,
    arguments: Vec<OsString>,
    description: &str,
) -> Result<(), String> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| translate(name, e))?;
    let info = ServiceInfo {
        name: OsString::from(name),
        display_name: OsString::from(format!("PRRO Maria-304 tap ({name})")),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: arguments,
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    let service = manager
        .create_service(
            &info,
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_CONFIG,
        )
        .map_err(|e| translate(name, e))?;
    service
        .set_description(description)
        .map_err(|e| translate(name, e))?;
    let again = |delay_seconds| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(delay_seconds),
    };
    service
        .update_failure_actions(ServiceFailureActions {
            reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 60 * 60)),
            reboot_msg: None,
            command: None,
            actions: Some(vec![again(5), again(5), again(30)]),
        })
        .map_err(|e| translate(name, e))?;
    // The same restarts when the tap stops by itself with an error (it reports `stopped` with
    // a non-zero exit code: it could not start its threads), not only after a crash. Unlike
    // the gateway, whose refusals to boot need a person, the tap has nothing a restart could
    // make worse, and 1C cannot sell while it is down.
    service
        .set_failure_actions_on_non_crash_failures(true)
        .map_err(|e| translate(name, e))?;
    Ok(())
}

/// Whether a service of this name is registered — a query any user may make; `false` also when
/// the service manager cannot be asked.
pub fn is_installed(name: &str) -> bool {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(name, ServiceAccess::QUERY_STATUS))
        .is_ok()
}

/// Stop the service gracefully (waiting up to `wait`) and take it off the list of services.
/// A service that does not stop in time is left installed — never killed.
pub fn uninstall(name: &str, wait: Duration) -> Result<(), String> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| translate(name, e))?;
    let service = manager
        .open_service(
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .map_err(|e| translate(name, e))?;
    let state = |service: &windows_service::service::Service| {
        service
            .query_status()
            .map(|status| status.current_state)
            .map_err(|e| translate(name, e))
    };
    if state(&service)? != ServiceState::Stopped {
        let _ = service.stop();
        let deadline = Instant::now() + wait;
        while state(&service)? != ServiceState::Stopped {
            if Instant::now() >= deadline {
                return Err(format!(
                    "service {name:?} did not stop within {} s - it was NOT uninstalled",
                    wait.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    service.delete().map_err(|e| translate(name, e))
}

/// What the service does while it runs: serve until the `Stop` is requested, then return the
/// exit code the service manager records (0 — stopped as asked).
type Body = Box<dyn FnOnce(Stop) -> u32 + Send>;

struct Pending {
    name: String,
    body: Body,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

/// Hand this process to the service manager and run `body` as the service `name`. Returns when
/// the service has stopped.
pub fn run(name: &str, body: impl FnOnce(Stop) -> u32 + Send + 'static) -> Result<(), String> {
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = Some(Pending {
        name: name.to_owned(),
        body: Box::new(body),
    });
    service_dispatcher::start(name, ffi_service_main).map_err(|e| translate(name, e))
}

fn status(state: ServiceState, exit_code: u32, wait_hint: Duration) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: if state == ServiceState::Running {
            ServiceControlAccept::STOP | ServiceControlAccept::PRESHUTDOWN
        } else {
            ServiceControlAccept::empty()
        },
        exit_code: if exit_code == 0 {
            ServiceExitCode::Win32(0)
        } else {
            ServiceExitCode::ServiceSpecific(exit_code)
        },
        checkpoint: 0,
        wait_hint,
        process_id: None,
    }
}

fn service_main(_arguments: Vec<OsString>) {
    let Some(pending) = PENDING.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return;
    };
    let stop = Stop::new();
    let handler_stop = stop.clone();
    let handle_cell: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
    let handler_cell = Arc::clone(&handle_cell);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
            if let Some(handle) = handler_cell.get() {
                let _ =
                    handle.set_service_status(status(ServiceState::StopPending, 0, STOP_WAIT_HINT));
            }
            handler_stop.request();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let Ok(handle) = service_control_handler::register(&pending.name, handler) else {
        return;
    };
    let _ = handle_cell.set(handle);
    let _ = handle.set_service_status(status(ServiceState::Running, 0, Duration::ZERO));
    let exit_code = (pending.body)(stop);
    let _ = handle.set_service_status(status(ServiceState::Stopped, exit_code, Duration::ZERO));
}
