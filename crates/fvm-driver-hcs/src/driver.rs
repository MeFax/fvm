//! [`Driver`] and [`Machine`] for the user's daemon: each VM is one `Run`
//! call to the [broker](crate::broker), which holds the VM for as long as the
//! call lasts.

use std::io::Write;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use fvm_core::agent::VSOCK_PORT;
use fvm_core::driver::{AgentEndpoint, Driver, DriverError, LaunchSpec, Machine, MachineExit};
use fvm_proto::broker::v1::broker_client::BrokerClient;
use fvm_proto::broker::v1::run_event::Event;
use fvm_proto::broker::v1::run_input::Input;
use fvm_proto::broker::v1::{Disk, HelloRequest, RunInput, Stop, VmConfig};
use hyper_util::rt::TokioIo;
use tokio::sync::{mpsc, watch};
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use crate::broker::{API_VERSION, FEATURE_NESTED, PIPE, dev_pipe};

const CONSOLE_LOG: &str = "console.log";

/// Boots VMs through the broker service.
#[derive(Debug, Default)]
pub struct HcsDriver;

/// What the broker service says about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    /// fvm version of the service.
    pub version: String,
    /// Whether it can expose virtualization extensions (`--nested`).
    pub nested: bool,
}

impl HcsDriver {
    /// Whether the broker answers, with which version and features; for
    /// `doctor`, and before a VM that needs a feature.
    pub async fn probe() -> Result<ServiceInfo, DriverError> {
        let mut client = connect().await?;
        let hello = client
            .hello(HelloRequest {
                api_version: API_VERSION,
            })
            .await
            .map_err(|status| DriverError::Io(std::io::Error::other(status.message().to_owned())))?
            .into_inner();
        if hello.api_version != API_VERSION {
            return Err(DriverError::InvalidSpec(format!(
                "the fvm service speaks API v{}, this fvm v{API_VERSION}; reinstall the service",
                hello.api_version
            )));
        }
        Ok(ServiceInfo {
            nested: hello
                .features
                .iter()
                .any(|feature| feature == FEATURE_NESTED),
            version: hello.version,
        })
    }
}

async fn connect() -> Result<BrokerClient<Channel>, DriverError> {
    let channel = Endpoint::from_static("http://broker")
        .connect_with_connector(service_fn(|_: Uri| async {
            // Only the service may answer: it runs in session 0, where no
            // user can start a process to impersonate it. A broker run by
            // hand for development (scripts/dev-broker.ps1) is in the user's
            // session; FVM_DEV_BROKER=1 accepts it, on its own pipe if it
            // has one.
            let dev = std::env::var_os(fvm_core::brand::env_var("DEV_BROKER")).is_some();
            let name = dev
                .then(dev_pipe)
                .flatten()
                .unwrap_or_else(|| PIPE.to_owned());
            let pipe = fvm_windows::pipe::connect(&name).await?;
            if !dev && fvm_windows::pipe::server_session(&pipe)? != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "the fvm broker pipe is not served by the fvm service",
                ));
            }
            Ok::<_, std::io::Error>(TokioIo::new(pipe))
        }))
        .await
        .map_err(|_| {
            DriverError::Io(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "the fvm service is not running; install it from an elevated terminal with `fvm service install`",
            ))
        })?;
    Ok(BrokerClient::new(channel))
}

#[async_trait]
impl Driver for HcsDriver {
    fn name(&self) -> &'static str {
        "hcs"
    }

    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn Machine>, DriverError> {
        std::fs::create_dir_all(&spec.log_dir)?;
        std::fs::create_dir_all(&spec.state_dir)?;
        if spec.nested {
            // An older service would quietly leave the extensions out.
            let service = Self::probe().await?;
            if !service.nested {
                return Err(DriverError::InvalidSpec(format!(
                    "--nested: the fvm service (fvm {}) predates nested virtualization; \
                     update it with `fvm service install`",
                    service.version
                )));
            }
        }
        // Hyper-V refuses nested virtualization in a few setups; say so
        // rather than leave a bare HCS error.
        let explain = |message: String| {
            if spec.nested {
                format!(
                    "{message} (--nested: Hyper-V could not give this VM VT-x or AMD-V; \
                     it needs Windows 11 on an Intel or AMD processor, and Windows itself \
                     not running in a VM that hides them)"
                )
            } else {
                message
            }
        };
        let config = VmConfig {
            id: spec.id.to_string(),
            cpus: spec.cpus,
            memory_mib: spec.memory.bytes().div_ceil(1 << 20),
            kernel: text(&spec.kernel)?,
            initrd: text(&spec.initramfs)?,
            cmdline: spec.cmdline.params().collect::<Vec<_>>().join(" "),
            disks: spec
                .disks
                .iter()
                .map(|disk| {
                    Ok(Disk {
                        path: text(&disk.path)?,
                        read_only: disk.read_only,
                    })
                })
                .collect::<Result<_, DriverError>>()?,
            nested: spec.nested,
        };

        let mut client = connect().await?;
        let (inputs, input_rx) = mpsc::channel(4);
        inputs
            .send(RunInput {
                input: Some(Input::Config(config)),
            })
            .await
            .map_err(|_| DriverError::Io(std::io::Error::other("broker input closed")))?;
        let mut events = client
            .run(tokio_stream::wrappers::ReceiverStream::new(input_rx))
            .await
            .map_err(|status| DriverError::InvalidSpec(explain(status.message().to_owned())))?
            .into_inner();

        let console_log = spec.log_dir.join(CONSOLE_LOG);
        let mut console = std::fs::File::create(&console_log)?;
        let runtime_id = loop {
            match events.message().await {
                Ok(Some(event)) => match event.event {
                    Some(Event::Started(started)) => break started.runtime_id,
                    Some(Event::Console(bytes)) => {
                        let _ = console.write_all(&bytes);
                    }
                    Some(Event::Exited(exited)) => {
                        return Err(DriverError::Io(std::io::Error::other(explain(
                            exited.reason,
                        ))));
                    }
                    None => {}
                },
                Ok(None) => {
                    return Err(DriverError::Io(std::io::Error::other(
                        "the fvm service ended the VM before it started",
                    )));
                }
                Err(status) => {
                    return Err(DriverError::Io(std::io::Error::other(explain(
                        status.message().to_owned(),
                    ))));
                }
            }
        };

        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let mut reason = String::from("the connection to the fvm service broke");
            while let Ok(Some(event)) = events.message().await {
                match event.event {
                    Some(Event::Console(bytes)) => {
                        let _ = console.write_all(&bytes);
                    }
                    Some(Event::Exited(exited)) => {
                        reason = exited.reason;
                        break;
                    }
                    _ => {}
                }
            }
            if !reason.is_empty() {
                tracing::warn!(%reason, "VM ended");
            }
            let _ = exit_tx.send(Some(reason.is_empty()));
        });

        Ok(Box::new(HcsMachine {
            endpoint: AgentEndpoint::HvSocket {
                vm_id: runtime_id,
                port: VSOCK_PORT,
            },
            console_log,
            inputs,
            exit: exit_rx,
        }))
    }
}

fn text(path: &Path) -> Result<String, DriverError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| DriverError::InvalidSpec(format!("path is not Unicode: {}", path.display())))
}

/// A VM held by the broker.
#[derive(Debug)]
struct HcsMachine {
    endpoint: AgentEndpoint,
    console_log: PathBuf,
    /// Keeps the `Run` call open; dropping it stops the VM.
    inputs: mpsc::Sender<RunInput>,
    /// `Some(clean)` once the VM is gone.
    exit: watch::Receiver<Option<bool>>,
}

#[async_trait]
impl Machine for HcsMachine {
    fn agent_endpoint(&self) -> &AgentEndpoint {
        &self.endpoint
    }

    fn console_log(&self) -> Option<&Path> {
        Some(&self.console_log)
    }

    fn vmm_log(&self) -> Option<&Path> {
        None
    }

    async fn wait(&mut self) -> Result<MachineExit, DriverError> {
        let clean = self
            .exit
            .wait_for(Option::is_some)
            .await
            .map(|exit| exit.unwrap_or(false))
            .unwrap_or(false);
        Ok(MachineExit {
            code: Some(if clean { 0 } else { 1 }),
        })
    }

    async fn kill(&mut self) -> Result<MachineExit, DriverError> {
        let _ = self
            .inputs
            .send(RunInput {
                input: Some(Input::Stop(Stop {})),
            })
            .await;
        self.wait().await
    }
}
