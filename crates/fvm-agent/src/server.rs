//! The gRPC server the host talks to.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use fvm_core::agent::{PROTOCOL_VERSION, VSOCK_PORT, capability};
use fvm_core::brand;
use fvm_proto::agent::v1::agent_server::{Agent, AgentServer};
use fvm_proto::agent::v1::{
    ExecRequest, HelloRequest, HelloResponse, ShutdownRequest, ShutdownResponse,
};
use tonic::{Request, Response, Status, Streaming};
use tracing_subscriber::EnvFilter;

/// Delay between answering `Shutdown` and powering off, so the reply leaves.
const SHUTDOWN_DELAY: Duration = Duration::from_millis(20);

/// Runs the server until it fails. Starts its own async runtime, so it must
/// be called from a process without one (it runs right after fork).
pub(crate) fn run() -> ExitCode {
    init_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("fvm-agent: cannot start the async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(serve()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(%err, "server stopped");
            ExitCode::FAILURE
        }
    }
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let incoming = fvm_transport::guest::listen(VSOCK_PORT)?;
    tracing::info!(
        port = VSOCK_PORT,
        version = env!("CARGO_PKG_VERSION"),
        "agent listening"
    );
    tonic::transport::Server::builder()
        .add_service(AgentServer::new(AgentService))
        .serve_with_incoming(incoming)
        .await?;
    Ok(())
}

fn init_logging() {
    let filter = EnvFilter::try_from_env(brand::env_var("AGENT_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    // Logs go to the console, which the host records as the VM's console log.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .init();
}

#[derive(Debug)]
struct AgentService;

#[tonic::async_trait]
impl Agent for AgentService {
    async fn hello(
        &self,
        request: Request<HelloRequest>,
    ) -> Result<Response<HelloResponse>, Status> {
        let request = request.into_inner();
        if request.protocol_version != PROTOCOL_VERSION {
            tracing::warn!(
                host = request.protocol_version,
                agent = PROTOCOL_VERSION,
                "protocol version mismatch"
            );
        }
        let mut capabilities = vec![capability::EXEC_TTY, capability::EXEC_SIGNAL];
        if Path::new("/run/fvm/rw/upper").is_dir() {
            capabilities.push(capability::ROOT_OVERLAY);
        }
        Ok(Response::new(HelloResponse {
            protocol_version: PROTOCOL_VERSION,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            kernel_release: rustix::system::uname()
                .release()
                .to_string_lossy()
                .into_owned(),
            uptime_ms: uptime_ms(),
            capabilities: capabilities.into_iter().map(str::to_owned).collect(),
        }))
    }

    type ExecStream = crate::exec::EventStream;

    async fn exec(
        &self,
        request: Request<Streaming<ExecRequest>>,
    ) -> Result<Response<Self::ExecStream>, Status> {
        crate::exec::start(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn shutdown(
        &self,
        _request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        tracing::info!("shutdown requested");
        tokio::spawn(async {
            tokio::time::sleep(SHUTDOWN_DELAY).await;
            crate::init::power_off();
        });
        Ok(Response::new(ShutdownResponse {}))
    }
}

/// Guest uptime in milliseconds, from `/proc/uptime`.
fn uptime_ms() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|uptime| uptime.split_whitespace().next()?.parse::<f64>().ok())
        .map_or(0, |seconds| {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let ms = (seconds * 1000.0) as u64;
            ms
        })
}
