//! Talking to the Windows service manager (compiled on Windows only) — the same mechanism, crate
//! and version as the gateway's own service.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::anyhow;
use tokio::sync::Notify;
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

use super::{launch_arguments, Installation};

// Windows error codes the person can do something about.
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_SERVICE_DOES_NOT_EXIST: i32 = 1060;
const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: i32 = 1063;
const ERROR_SERVICE_EXISTS: i32 = 1073;

/// What the service manager is told a start may take: reading the settings and listening.
const START_WAIT: Duration = Duration::from_secs(30);

fn translate(name: &str, error: windows_service::Error) -> anyhow::Error {
    let windows_service::Error::Winapi(io) = &error else {
        return anyhow!("Windows service manager: {error}");
    };
    match io.raw_os_error() {
        Some(ERROR_ACCESS_DENIED) => {
            anyhow!("this needs an administrator's command prompt (access denied)")
        }
        Some(ERROR_SERVICE_DOES_NOT_EXIST) => anyhow!("service {name:?} is not installed"),
        Some(ERROR_SERVICE_EXISTS) => anyhow!("service {name:?} is already installed"),
        Some(ERROR_FAILED_SERVICE_CONTROLLER_CONNECT) => anyhow!(
            "`service run` is started by the Windows service manager, not by hand - use \
             `print-service --config` in a console, or `service install` and start the service"
        ),
        _ => anyhow!("Windows service manager: {io}"),
    }
}

/// Register the service: it starts with Windows as LocalSystem, and is started again by the
/// service manager after a crash (one minute after the first two, five minutes after any further
/// one within a day). A service that STOPPED by itself with an error — settings it refuses, an
/// address that is taken — stays stopped: somebody has to look at its log.
///
/// No dependency on the Windows print spooler: network and folder printers do not need it, and
/// stopping the spooler (the usual way to clear a stuck queue) would stop this service too.
///
/// The service is registered, not started.
pub fn install(name: &str, exe: &Path, installation: &Installation) -> anyhow::Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(|e| translate(name, e))?;
    let info = ServiceInfo {
        name: OsString::from(name),
        display_name: OsString::from(format!("Print service ({name})")),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.to_path_buf(),
        launch_arguments: launch_arguments(&installation.config, name),
        dependencies: vec![],
        account_name: None,
        account_password: None,
    };
    // START: Windows asks for it when the failure actions include a restart.
    let service = manager
        .create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
        .map_err(|e| translate(name, e))?;
    service
        .set_description(format!(
            "Prints what this computer's programs send it, on the printers of its settings. \
             Settings: {}. Log: {}",
            installation.config.display(),
            installation.log.display()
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
        .map_err(|e| translate(name, e))
}

/// Stop the service gracefully (waiting up to `wait`) and take it off the list of services.
/// A service that does not stop in time is left installed and running — it is never killed.
pub fn uninstall(name: &str, wait: Duration) -> anyhow::Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(|e| translate(name, e))?;
    let service = manager
        .open_service(
            name,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .map_err(|e| translate(name, e))?;
    let stopped = || {
        service
            .query_status()
            .map(|status| status.current_state == ServiceState::Stopped)
            .map_err(|e| translate(name, e))
    };
    if !stopped()? {
        // A service already on its way down refuses a second stop; what matters is whether it
        // reaches "stopped".
        let _ = service.stop();
        let deadline = Instant::now() + wait;
        while !stopped()? {
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "service {name:?} did not stop within {} s - it was NOT uninstalled",
                    wait.as_secs()
                ));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    service.delete().map_err(|e| translate(name, e))
}

/// The service's name and settings file, for [`service_main`]: the service manager calls it with
/// neither.
static PENDING: Mutex<Option<(String, PathBuf)>> = Mutex::new(None);

define_windows_service!(ffi_service_main, service_main);

/// Hand this process to the service manager and run as the service `name`. Returns when the
/// service has stopped. From a console it fails at once: no service manager is waiting.
pub fn run(name: String, config: PathBuf) -> anyhow::Result<()> {
    *PENDING.lock().unwrap_or_else(|p| p.into_inner()) = Some((name.clone(), config));
    service_dispatcher::start(&name, ffi_service_main).map_err(|e| translate(&name, e))
}

fn status(state: ServiceState, exit_code: u32, wait_hint: Duration) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        // A stop asked for by an administrator and the machine going down are the same graceful
        // stop. PRESHUTDOWN (not SHUTDOWN) is the notification that leaves a service time.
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
    let Some((name, config)) = PENDING.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return;
    };
    // A panic's message goes to the console; a service has none.
    std::panic::set_hook(Box::new(|panic| tracing::error!("{panic}")));

    let stop = Arc::new(Notify::new());
    // The handle to answer a stop with and how long the stop may take: known once it runs, and
    // before that the service manager sends no stop (the status does not accept it).
    let running: Arc<OnceLock<(ServiceStatusHandle, Duration)>> = Arc::default();
    let handler = {
        let (stop, running) = (stop.clone(), running.clone());
        move |control| match control {
            ServiceControl::Stop | ServiceControl::Preshutdown | ServiceControl::Shutdown => {
                if let Some((handle, stop_wait)) = running.get() {
                    let _ =
                        handle.set_service_status(status(ServiceState::StopPending, 0, *stop_wait));
                }
                // Kept until `serve` waits for it, if it does not yet.
                stop.notify_one();
                ServiceControlHandlerResult::NoError
            }
            ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
            _ => ServiceControlHandlerResult::NotImplemented,
        }
    };
    let Ok(handle) = service_control_handler::register(&name, handler) else {
        return;
    };
    let _ = handle.set_service_status(status(ServiceState::StartPending, 0, START_WAIT));

    // The settings' relative paths start from the settings' folder (the service manager starts
    // the program in the system folder). A folder that cannot be entered: the settings in it
    // cannot be read either, and that is reported below.
    if let Some(home) = config.parent() {
        let _ = std::env::set_current_dir(home);
    }
    let exit_code = super::serve(
        &name,
        &config,
        |stop_wait| {
            let _ = running.set((handle, stop_wait));
            let _ = handle.set_service_status(status(ServiceState::Running, 0, Duration::ZERO));
        },
        async move { stop.notified().await },
    );
    let _ = handle.set_service_status(status(ServiceState::Stopped, exit_code, Duration::ZERO));
}
