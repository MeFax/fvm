//! `fvm daemon`: run or control the background daemon.

use std::process::ExitCode;

use fvm_core::paths::Paths;
use fvm_proto::daemon::v1::HelloRequest;
use serde::Serialize;

use crate::cli::DaemonCommand;
use crate::client;
use crate::error::CliError;
use crate::output;

#[derive(Serialize)]
struct StatusView {
    running: bool,
    pid: Option<u32>,
    version: Option<String>,
    running_vms: Option<u32>,
    socket: String,
    log: String,
}

pub(crate) async fn daemon(command: DaemonCommand, json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    match command {
        DaemonCommand::Run => {
            if crate::embedded::install_initramfs(&paths)? {
                tracing::info!("installed the embedded agent initramfs");
            }
            fvm_daemon::run(paths).await?;
        }
        DaemonCommand::Start => {
            client::daemon(&paths).await?;
            if !json {
                println!("running");
            }
        }
        DaemonCommand::Stop => match client::running_daemon(&paths).await {
            Some(daemon) => {
                client::stop_daemon(daemon, &paths).await?;
                if !json {
                    println!("stopped");
                }
            }
            None if !json => println!("not running"),
            None => {}
        },
        DaemonCommand::Status => status(&paths, json).await?,
    }
    Ok(ExitCode::SUCCESS)
}

async fn status(paths: &Paths, json: bool) -> Result<(), CliError> {
    let mut view = StatusView {
        running: false,
        pid: None,
        version: None,
        running_vms: None,
        socket: paths.daemon_socket().display().to_string(),
        log: paths.daemon_log().display().to_string(),
    };
    if let Some(mut daemon) = client::running_daemon(paths).await {
        let hello = daemon
            .hello(HelloRequest {
                api_version: fvm_daemon::API_VERSION,
                client_version: env!("CARGO_PKG_VERSION").to_owned(),
            })
            .await
            .map_err(CliError::daemon("answer the greeting"))?
            .into_inner();
        view.running = true;
        view.pid = Some(hello.pid);
        view.version = Some(hello.daemon_version);
        view.running_vms = Some(hello.running_vms);
    }
    if json {
        output::json(&view)?;
    } else if view.running {
        println!(
            "running (pid {}, version {}, {} VMs running)",
            view.pid.unwrap_or_default(),
            view.version.unwrap_or_default(),
            view.running_vms.unwrap_or_default()
        );
    } else {
        println!("not running");
    }
    Ok(())
}
