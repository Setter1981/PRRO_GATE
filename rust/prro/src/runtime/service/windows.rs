//! Talking to the Windows service manager (compiled on Windows only).
//!
//! Exercised on a real service manager by the Windows smoke in CI
//! (`scripts/windows/gateway-smoke.ps1`): install → start → the gateway answers over HTTP →
//! stop (graceful) → uninstall.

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

use super::{check_name, launch_arguments, stop_channel, Layout, ServiceError, StopSignal};

// Windows error codes the operator can do something about.
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const ERROR_SERVICE_EXISTS: i32 = 1073;

fn translate(name: &str, error: windows_service::Error) -> ServiceError {
    let code = match &error {
        windows_service::Error::Winapi(io) => io.raw_os_error(),
        _ => None,
    };
    match code {
        Some(ERROR_ACCESS_DENIED) => ServiceError::NeedsAdministrator,
        Some(ERROR_SERVICE_DOES_NOT_EXIST) => ServiceError::NotInstalled(name.to_string()),
        Some(ERROR_SERVICE_EXISTS) => ServiceError::AlreadyInstalled(name.to_string()),
        Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => ServiceError::NotStartedByServiceManager,
        _ => ServiceError::Other(match &error {
            windows_service::Error::Winapi(io) => io.to_string(),
            other => other.to_string(),
        }),
    }
}

/// Register the service: it starts with Windows, runs `exe service run --config …` from
/// the config's folder, and is started again by the service manager after a crash (one
/// minute after the first two, five minutes after any further one within a day). A service
/// that STOPPED by itself with an error — a config it refuses, a database it cannot open —
/// stays stopped: starting it again would not help, and somebody has to look. (An end that
/// must come back — a start of an update that found the database busy, a rollback stopped on
/// a file operation that may pass by itself, a hand-over whose helper could not be started —
/// ends the process without reporting "stopped", so these restart actions apply:
/// `update::restart::service_end`.)
///
/// The service is registered, not started.
pub fn install(name: &str, exe: &Path, layout: &Layout) -> Result<(), ServiceError> {
    check_name(name)?;
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| translate(name, e))?;
    let info = ServiceInfo {
        name: OsString::from(name),
        display_name: OsString::from(format!("PRRO Gateway ({name})")),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: launch_arguments(&layout.config, name),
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
        .set_description(format!(
            "Fiscal gateway (PRRO). Config: {}. Log: {}",
            layout.config.display(),
            layout.log_dir.display()
        ))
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
    Ok(())
}

/// Stop the service gracefully (waiting up to `wait`) and take it off the list of services.
/// A service that does not stop in time is left installed and running — it is never killed.
pub fn uninstall(name: &str, wait: Duration) -> Result<(), ServiceError> {
    check_name(name)?;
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
                return Err(ServiceError::DidNotStop {
                    name: name.to_string(),
                    seconds: wait.as_secs(),
                });
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    service.delete().map_err(|e| translate(name, e))
}

/// Self-update's helper (`prro service start-again`): wait until the service `name` has
/// stopped (up to `wait`), then start it. The service manager does not start again a service
/// that stopped by itself, so the service starts this helper before it stops for an update.
pub fn start_again(name: &str, wait: Duration) -> Result<(), ServiceError> {
    check_name(name)?;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| translate(name, e))?;
    let service = manager
        .open_service(name, ServiceAccess::QUERY_STATUS | ServiceAccess::START)
        .map_err(|e| translate(name, e))?;
    let deadline = Instant::now() + wait;
    loop {
        let state = service
            .query_status()
            .map(|status| status.current_state)
            .map_err(|e| translate(name, e))?;
        if state == ServiceState::Stopped {
            break;
        }
        if Instant::now() >= deadline {
            return Err(ServiceError::DidNotStop {
                name: name.to_string(),
                seconds: wait.as_secs(),
            });
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    service.start::<&str>(&[]).map_err(|e| translate(name, e))
}

/// What the service does while it runs: serve until `StopSignal` resolves, then return the
/// exit code the service manager records (`0` — stopped as asked).
pub type Body = Box<dyn FnOnce(StopSignal) -> u32 + Send>;

struct Pending {
    name: String,
    stop_wait: Duration,
    body: Body,
}

static PENDING: Mutex<Option<Pending>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

/// Hand this process to the service manager and run `body` as the service `name`.
///
/// Returns when the service has stopped. `stop_wait` is how long the service manager is
/// told a stop may take (the gateway's own grace window plus a margin).
pub fn run(
    name: &str,
    stop_wait: Duration,
    body: impl FnOnce(StopSignal) -> u32 + Send + 'static,
) -> Result<(), ServiceError> {
    check_name(name)?;
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = Some(Pending {
        name: name.to_string(),
        stop_wait,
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
    let (stop, stopped) = stop_channel();
    let handle_cell: Arc<OnceLock<ServiceStatusHandle>> = Arc::new(OnceLock::new());
    let handler_cell = Arc::clone(&handle_cell);
    let stop_wait = pending.stop_wait;
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
            if let Some(handle) = handler_cell.get() {
                let _ = handle.set_service_status(status(ServiceState::StopPending, 0, stop_wait));
            }
            stop.stop();
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = match service_control_handler::register(&pending.name, handler) {
        Ok(handle) => handle,
        Err(error) => {
            tracing::error!(%error, "the service manager refused the control handler");
            return;
        }
    };
    let _ = handle_cell.set(handle);
    if let Err(error) = handle.set_service_status(status(ServiceState::Running, 0, Duration::ZERO))
    {
        tracing::error!(%error, "could not report the service as running");
    }
    let exit_code = (pending.body)(stopped);
    if let Err(error) =
        handle.set_service_status(status(ServiceState::Stopped, exit_code, Duration::ZERO))
    {
        tracing::error!(%error, "could not report the service as stopped");
    }
}
