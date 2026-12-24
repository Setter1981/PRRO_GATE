//! Talking to the Windows service manager (compiled on Windows only) — the same mechanism as
//! the gateway's own service (`rust/prro/src/runtime/service/windows.rs`) and the Maria-304
//! tap's (`windows/maria304-tap/src/service_windows.rs`), the same crate and version.
//!
//! Unlike a console program, a service must NOT install a console control handler: Windows
//! sends it `CTRL_LOGOFF_EVENT` whenever any user signs out. The service stops only when the
//! service manager says so (stop, or the machine going down: PRESHUTDOWN).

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

use crate::service::{Registration, StopSignal};

// Windows error codes the operator can do something about.
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const ERROR_SERVICE_EXISTS: i32 = 1073;

/// What the service manager is told a stop of the mirror may take: the call in progress is
/// finished first — normally well under a second; for a gateway that does not answer, its
/// retries (about 10 s).
pub const STOP_WAIT_HINT: Duration = Duration::from_secs(30);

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
             `prro-webcheck-mirror run --follow` (or `answer`) in a console, or `service \
             install` and start the service"
                .to_owned()
        }
        _ => format!("Windows service manager: {error}"),
    }
}

/// Register the service: it starts with Windows as LocalSystem, runs `exe <arguments>`, and is
/// started again by the service manager after a crash (one minute after the first two, five
/// minutes after any further one within a day) — the gateway's settings. A service that
/// STOPPED by itself with an error (its arguments refused) stays stopped: starting it again
/// would not help, and somebody has to look at its log. With `again_after_an_error` it is
/// started again then too: `answer` is what a till sells through, and what stopped it may have
/// passed (its address taken by another program, a disk that was away).
///
/// The service is registered, not started.
pub fn install(
    name: &str,
    exe: &Path,
    arguments: Vec<OsString>,
    registration: &Registration,
) -> Result<(), String> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| translate(name, e))?;
    let info = ServiceInfo {
        name: OsString::from(name),
        display_name: OsString::from(&registration.display_name),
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
        .set_description(&registration.description)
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
            actions: Some(vec![again(60), again(60), again(300)]),
        })
        .map_err(|e| translate(name, e))?;
    if registration.again_after_an_error {
        service
            .set_failure_actions_on_non_crash_failures(true)
            .map_err(|e| translate(name, e))?;
    }
    if let Some(within) = registration.shutdown_within {
        service
            .set_preshutdown_timeout(within)
            .map_err(|e| translate(name, e))?;
    }
    Ok(())
}

/// Stop the service gracefully (waiting up to `wait`) and take it off the list of services.
/// A service that does not stop in time is left installed and running — it is never killed.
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
        // A service already on its way down refuses a second stop; what matters is whether
        // it reaches "stopped".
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

/// What the service does while it runs: follow until the stop is asked for, then return the
/// exit code the service manager records (0 — stopped as asked).
type Body = Box<dyn FnOnce(StopSignal) -> u32 + Send>;

struct Pending {
    name: String,
    stop_wait_hint: Duration,
    body: Body,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

/// Hand this process to the service manager and run `body` as the service `name`. Returns when
/// the service has stopped. From a console it fails at once: no service manager is waiting.
/// `stop_wait_hint`: how long the service manager is told a stop may take.
pub fn run(
    name: &str,
    stop_wait_hint: Duration,
    body: impl FnOnce(StopSignal) -> u32 + Send + 'static,
) -> Result<(), String> {
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = Some(Pending {
        name: name.to_owned(),
        stop_wait_hint,
        body: Box::new(body),
    });
    service_dispatcher::start(name, ffi_service_main).map_err(|e| translate(name, e))
}

fn status(state: ServiceState, exit_code: u32, wait_hint: Duration) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        // A stop asked for by an administrator and the machine going down are the same
        // graceful stop. PRESHUTDOWN (not SHUTDOWN) is the notification that leaves a
        // service time to finish.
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
    let stop = StopSignal::new();
    let handler_stop = stop.clone();
    let stop_wait_hint = pending.stop_wait_hint;
    let handle_cell: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
    let handler_cell = Arc::clone(&handle_cell);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
            if let Some(handle) = handler_cell.get() {
                let _ =
                    handle.set_service_status(status(ServiceState::StopPending, 0, stop_wait_hint));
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
