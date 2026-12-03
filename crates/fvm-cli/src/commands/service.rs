//! `fvm service` (Windows): install the service that boots VMs, and the
//! service's own entry point, `fvm __broker`.
//!
//! Host Compute Service calls need an administrator. Installing asks for
//! administrator rights once (the UAC prompt); after that, the service makes
//! those calls for every user and `fvm` itself runs unprivileged, as WSL
//! does. The service runs a copy of fvm under `Program Files`, where only
//! administrators can replace it.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use windows_service::service::{
    ServiceAccess, ServiceControl, ServiceControlAccept, ServiceErrorControl, ServiceExitCode,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::cli::{BrokerArgs, ServiceCommand};
use crate::error::CliError;

/// Name of the Windows service.
const SERVICE: &str = "fvm";
const DISPLAY_NAME: &str = "fvm";
const DESCRIPTION: &str = "Boots fvm's Linux VMs through the Host Compute Service for every user.";
/// How long the service may take to stop before the copy is replaced.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) fn service(command: ServiceCommand, json: bool) -> Result<ExitCode, CliError> {
    match command {
        ServiceCommand::Install => elevated("service install", install)?,
        ServiceCommand::Uninstall => elevated("service uninstall", uninstall)?,
        ServiceCommand::Status => {}
    }
    // The elevated half printed into its own window, which is gone: say
    // where things stand here.
    status(json)
}

/// Runs `action` here when elevated; otherwise asks for administrator
/// rights and runs `fvm <arguments>` elevated.
fn elevated(arguments: &str, action: fn() -> Result<(), CliError>) -> Result<(), CliError> {
    if fvm_windows::elevation::is_elevated() {
        return action();
    }
    eprintln!("Asking for administrator rights...");
    let exe = std::env::current_exe()?;
    match fvm_windows::elevation::run_elevated(&exe, arguments)? {
        0 => Ok(()),
        code => Err(CliError::Service(format!(
            "`fvm {arguments}` failed (exit code {code})"
        ))),
    }
}

/// The service's copy of fvm, when the service is installed.
pub(crate) fn installed_copy() -> Option<PathBuf> {
    ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(SERVICE, ServiceAccess::QUERY_STATUS))
        .ok()
        .map(|_| installed_exe())
}

/// Where the service's copy of fvm lives.
fn installed_exe() -> PathBuf {
    let base = std::env::var_os("ProgramFiles")
        .map_or_else(|| PathBuf::from(r"C:\Program Files"), PathBuf::from);
    base.join(fvm_core::brand::NAME).join("fvm.exe")
}

fn install() -> Result<(), CliError> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .map_err(service_error)?;
    // Replacing: stop and delete the old service first, so its file is free.
    if let Ok(old) = manager.open_service(
        SERVICE,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
    ) {
        stop_and_wait(&old)?;
        old.delete().map_err(service_error)?;
        drop(old);
        // Deletion completes once every handle is closed.
        std::thread::sleep(Duration::from_millis(500));
    }

    let exe = installed_exe();
    if let Some(dir) = exe.parent() {
        std::fs::create_dir_all(dir)?;
    }
    copy_when_free(&std::env::current_exe()?, &exe)?;

    let info = ServiceInfo {
        name: OsString::from(SERVICE),
        display_name: OsString::from(DISPLAY_NAME),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe.clone(),
        launch_arguments: vec![OsString::from("__broker"), OsString::from("--service")],
        dependencies: Vec::new(),
        // LocalSystem.
        account_name: None,
        account_password: None,
    };
    let service = manager
        .create_service(&info, ServiceAccess::CHANGE_CONFIG | ServiceAccess::START)
        .map_err(service_error)?;
    service
        .set_description(DESCRIPTION)
        .map_err(service_error)?;
    service.start(&[] as &[&str]).map_err(service_error)?;
    println!("installed and started the fvm service ({})", exe.display());
    Ok(())
}

/// Copies `from` over `to`, waiting for a process that just stopped to
/// release the old file.
fn copy_when_free(from: &std::path::Path, to: &std::path::Path) -> Result<(), CliError> {
    let deadline = std::time::Instant::now() + STOP_TIMEOUT;
    loop {
        match std::fs::copy(from, to) {
            Ok(_) => return Ok(()),
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(err) => return Err(err.into()),
        }
    }
}

fn uninstall() -> Result<(), CliError> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .map_err(service_error)?;
    match manager.open_service(
        SERVICE,
        ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
    ) {
        Ok(service) => {
            stop_and_wait(&service)?;
            service.delete().map_err(service_error)?;
        }
        Err(_) => println!("the fvm service is not installed"),
    }
    let exe = installed_exe();
    let _ = std::fs::remove_file(&exe);
    if let Some(dir) = exe.parent() {
        let _ = std::fs::remove_dir(dir);
    }
    println!("removed the fvm service");
    Ok(())
}

fn stop_and_wait(service: &windows_service::service::Service) -> Result<(), CliError> {
    let status = service.query_status().map_err(service_error)?;
    if status.current_state != ServiceState::Stopped {
        let _ = service.stop();
        let deadline = std::time::Instant::now() + STOP_TIMEOUT;
        while service.query_status().map_err(service_error)?.current_state != ServiceState::Stopped
        {
            if std::time::Instant::now() > deadline {
                return Err(CliError::Service("the fvm service did not stop".into()));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

fn status(json: bool) -> Result<ExitCode, CliError> {
    let state = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .and_then(|manager| manager.open_service(SERVICE, ServiceAccess::QUERY_STATUS))
        .and_then(|service| service.query_status())
        .map(|status| format!("{:?}", status.current_state).to_lowercase())
        .unwrap_or_else(|_| "not installed".to_owned());
    if json {
        crate::output::json(&serde_json::json!({ "service": state }))?;
    } else {
        println!("fvm service: {state}");
    }
    Ok(ExitCode::SUCCESS)
}

fn service_error(err: windows_service::Error) -> CliError {
    CliError::Service(err.to_string())
}

/// `fvm __broker`: serves the broker, under the service manager with
/// `--service`, else in the foreground until Ctrl-C (development).
pub(crate) fn broker(args: BrokerArgs) -> ExitCode {
    let log = args.log.or_else(|| {
        args.service.then(|| {
            let base = std::env::var_os("ProgramData")
                .map_or_else(|| PathBuf::from(r"C:\ProgramData"), PathBuf::from);
            base.join(fvm_core::brand::NAME).join("broker.log")
        })
    });
    init_log(log);
    if args.service {
        match service_dispatcher::start(SERVICE, ffi_service_main) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                tracing::error!(%err, "not started by the service manager");
                ExitCode::FAILURE
            }
        }
    } else {
        serve_until(async {
            let _ = tokio::signal::ctrl_c().await;
        })
    }
}

fn init_log(path: Option<PathBuf>) {
    let filter = tracing_subscriber::EnvFilter::try_from_env(fvm_core::brand::env_var("LOG"))
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_target(false);
    let file = path.and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
    });
    match file {
        Some(file) => builder.with_writer(std::sync::Mutex::new(file)).init(),
        None => builder.with_writer(std::io::stderr).init(),
    }
}

fn serve_until(stop: impl Future<Output = ()> + Send) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(%err, "cannot start the runtime");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(fvm_driver_hcs::broker::serve(stop)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "broker failed");
            ExitCode::FAILURE
        }
    }
}

define_windows_service!(ffi_service_main, service_main);

fn service_main(_arguments: Vec<OsString>) {
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let stop_tx = std::sync::Mutex::new(Some(stop_tx));
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            if let Some(stop) = stop_tx.lock().ok().and_then(|mut stop| stop.take()) {
                let _ = stop.send(());
            }
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = match service_control_handler::register(SERVICE, handler) {
        Ok(status) => status,
        Err(err) => {
            tracing::error!(%err, "cannot register with the service manager");
            return;
        }
    };
    let report = |state, accepted| {
        let _ = status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accepted,
            exit_code: ServiceExitCode::Win32(0),
            checkpoint: 0,
            wait_hint: Duration::ZERO,
            process_id: None,
        });
    };
    report(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
    );
    let _ = serve_until(async {
        let _ = stop_rx.await;
    });
    report(ServiceState::Stopped, ServiceControlAccept::empty());
}
