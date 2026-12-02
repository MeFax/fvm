//! [`Driver`] and [`Machine`] on top of [`crate::system`].

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use fvm_core::agent::VSOCK_PORT;
use fvm_core::brand;
use fvm_core::driver::{
    AgentEndpoint, DiskFormat, Driver, DriverError, LaunchSpec, Machine, MachineExit,
};

use crate::hvsock;
use crate::schema::{self, DiskConfig, VmConfig};
use crate::system::{self, System};

/// Same guest parameters as under Cloud Hypervisor: COM1 is ttyS0, and a
/// panic reboots, which `StopOnReset` turns into a stop.
const KERNEL_PARAMS: &[&str] = &["console=ttyS0", "quiet", "panic=-1"];
const CONSOLE_LOG: &str = "console.log";
/// How often `wait` asks HCS whether the VM still runs.
const POLL: Duration = Duration::from_millis(250);
/// How long the console pipe may take to appear after start.
const CONSOLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Boots VMs through the Host Compute Service.
#[derive(Debug, Default)]
pub struct HcsDriver;

#[async_trait]
impl Driver for HcsDriver {
    fn name(&self) -> &'static str {
        "hcs"
    }

    async fn launch(&self, spec: LaunchSpec) -> Result<Box<dyn Machine>, DriverError> {
        let machine = tokio::task::spawn_blocking(move || boot(&spec))
            .await
            .map_err(|err| DriverError::Io(io::Error::other(err)))??;
        Ok(Box::new(machine))
    }
}

fn boot(spec: &LaunchSpec) -> Result<HcsMachine, DriverError> {
    if spec.network.is_some() {
        return Err(DriverError::InvalidSpec(
            "networking is not available on Windows yet; use --net none".into(),
        ));
    }
    let disks = spec
        .disks
        .iter()
        .map(|disk| {
            let is_vhd = disk.path.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("vhd") || ext.eq_ignore_ascii_case("vhdx")
            });
            match disk.format {
                // A fixed VHD is the raw image plus a footer (see `vhd`).
                DiskFormat::Raw if is_vhd => Ok(DiskConfig {
                    path: text(&disk.path)?,
                    read_only: disk.read_only,
                }),
                _ => Err(DriverError::InvalidSpec(format!(
                    "HCS attaches VHD files only: {}",
                    disk.path.display()
                ))),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    fs::create_dir_all(&spec.state_dir)?;
    fs::create_dir_all(&spec.log_dir)?;

    let id = spec.id.to_string();
    let console_pipe = format!(r"\\.\pipe\{}-{id}-console", brand::NAME);
    let mut cmdline = KERNEL_PARAMS.join(" ");
    for param in spec.cmdline.params() {
        cmdline.push(' ');
        cmdline.push_str(param);
    }
    let config = VmConfig {
        owner: brand::NAME.to_owned(),
        cpus: spec.cpus,
        memory_mib: spec.memory.bytes().div_ceil(1 << 20),
        kernel: text(&spec.kernel)?,
        initrd: text(&spec.initramfs)?,
        cmdline,
        disks,
        console_pipe: console_pipe.clone(),
        hvsock_sddl: schema::hvsock_sddl(&system::current_user_sid()?),
    };
    // The VM's worker process runs as a virtual account that must be
    // granted every file it opens.
    for path in [&config.kernel, &config.initrd]
        .into_iter()
        .chain(config.disks.iter().map(|disk| &disk.path))
    {
        system::grant_vm_access(&id, path)?;
    }

    let system = Arc::new(System::create(&id, &schema::document(&config))?);
    system.start()?;
    let console_log = spec.log_dir.join(CONSOLE_LOG);
    record_console(console_pipe, console_log.clone());
    let vm_id = property(&system.properties("{}")?, "RuntimeId").ok_or_else(|| {
        DriverError::Io(io::Error::other("HCS reported no runtime id for the VM"))
    })?;
    Ok(HcsMachine {
        system,
        endpoint: AgentEndpoint::HvSocket {
            vm_id,
            service_id: hvsock::service_id(VSOCK_PORT),
        },
        console_log,
    })
}

/// Copies COM1 into `log` on a thread, until the VM closes the pipe.
fn record_console(pipe: String, log: PathBuf) {
    std::thread::spawn(move || {
        let deadline = Instant::now() + CONSOLE_TIMEOUT;
        let mut source = loop {
            match File::open(&pipe) {
                Ok(file) => break file,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Err(err) => {
                    tracing::warn!(%pipe, %err, "cannot open the VM console");
                    return;
                }
            }
        };
        match File::create(&log) {
            Ok(mut sink) => {
                let _ = io::copy(&mut source, &mut sink);
            }
            Err(err) => tracing::warn!(log = %log.display(), %err, "cannot write the console log"),
        }
    });
}

/// A string field of a properties document.
fn property(document: &str, name: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(document).ok()?;
    value[name].as_str().map(str::to_owned)
}

fn text(path: &Path) -> Result<String, DriverError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| DriverError::InvalidSpec(format!("path is not Unicode: {}", path.display())))
}

/// A VM running under HCS.
#[derive(Debug)]
struct HcsMachine {
    system: Arc<System>,
    endpoint: AgentEndpoint,
    console_log: PathBuf,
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
        loop {
            let system = Arc::clone(&self.system);
            let document = tokio::task::spawn_blocking(move || system.properties("{}"))
                .await
                .map_err(|err| DriverError::Io(io::Error::other(err)))?;
            match document {
                Ok(document) if property(&document, "State").as_deref() != Some("Stopped") => {}
                // Stopped, or gone: either way it no longer runs.
                Ok(_) => return Ok(MachineExit { code: Some(0) }),
                Err(_) => return Ok(MachineExit { code: None }),
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn kill(&mut self) -> Result<MachineExit, DriverError> {
        let system = Arc::clone(&self.system);
        // Fails when the VM has already stopped, which is the goal anyway.
        let _ = tokio::task::spawn_blocking(move || system.terminate()).await;
        self.wait().await
    }
}
