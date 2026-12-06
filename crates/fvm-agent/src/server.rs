//! The gRPC server the host talks to.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use fvm_core::agent::{PROTOCOL_VERSION, VSOCK_PORT, capability};
use fvm_core::brand;
use fvm_proto::agent::v1::agent_server::{Agent, AgentServer};
use fvm_proto::agent::v1::{
    ActivityRequest, ActivityResponse, CaptureRequest, Chunk, CopyInRequest, CopyInResponse,
    CopyOutRequest, DiffEntry, DiffRequest, EnsureAccountRequest, EnsureAccountResponse,
    ExecRequest, ExportChangesRequest, FreezeRequest, FreezeResponse, HelloRequest, HelloResponse,
    MountRequest, MountResponse, RestoredRequest, RestoredResponse, ShutdownRequest,
    ShutdownResponse, TunnelRequest, copy_in_request,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use tracing_subscriber::EnvFilter;

/// Delay between answering `Shutdown` and powering off, so the reply leaves.
const SHUTDOWN_DELAY: Duration = Duration::from_millis(20);
/// Messages queued per streaming call.
const STREAM_QUEUE: usize = 16;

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
    crate::activity::init();
    crate::tap::spawn_bridge();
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
        let mut capabilities = vec![
            capability::EXEC_TTY,
            capability::EXEC_SIGNAL,
            capability::EXEC_USER,
            capability::FILES_COPY,
            capability::ACCOUNT_ENSURE,
            capability::ACTIVITY,
            capability::TUNNEL,
            capability::MOUNT,
            capability::FREEZE,
            capability::CAPTURE,
            capability::EXPORT,
            capability::RESTORED,
        ];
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
            ipv4: crate::net::current_address()
                .map(|address| address.to_string())
                .unwrap_or_default(),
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
            if crate::init::under_systemd() {
                crate::init::ask_systemd_to_power_off();
            } else {
                crate::init::power_off();
            }
        });
        Ok(Response::new(ShutdownResponse {}))
    }

    type DiffStream = ReceiverStream<Result<DiffEntry, Status>>;

    async fn diff(
        &self,
        _request: Request<DiffRequest>,
    ) -> Result<Response<Self::DiffStream>, Status> {
        let entries = tokio::task::spawn_blocking(crate::files::diff)
            .await
            .map_err(|err| Status::internal(err.to_string()))??;
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        tokio::spawn(async move {
            for entry in entries {
                if tx.send(Ok(entry)).await.is_err() {
                    return;
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    type CopyOutStream = ReceiverStream<Result<Chunk, Status>>;

    async fn copy_out(
        &self,
        request: Request<CopyOutRequest>,
    ) -> Result<Response<Self::CopyOutStream>, Status> {
        let path = request.into_inner().path;
        tracing::info!(%path, "copy out");
        crate::files::copy_out(&path).map(|rx| Response::new(ReceiverStream::new(rx)))
    }

    async fn copy_in(
        &self,
        request: Request<Streaming<CopyInRequest>>,
    ) -> Result<Response<CopyInResponse>, Status> {
        let mut stream = request.into_inner();
        let first = stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("empty copy-in stream"))?;
        let Some(copy_in_request::Msg::Destination(destination)) = first.msg else {
            return Err(Status::invalid_argument(
                "the first copy-in request must be `destination`",
            ));
        };
        tracing::info!(%destination, "copy in");
        let (tx, rx) = mpsc::channel(STREAM_QUEUE);
        let pump = async move {
            while let Some(request) = stream.message().await? {
                if let Some(copy_in_request::Msg::Data(data)) = request.msg
                    && tx.send(data).await.is_err()
                {
                    break; // Unpacking stopped; its error is reported below.
                }
            }
            Ok::<(), Status>(())
        };
        let (pumped, unpacked) = tokio::join!(pump, crate::files::copy_in(&destination, rx));
        let entries = unpacked?;
        pumped?;
        Ok(Response::new(CopyInResponse { entries }))
    }

    async fn mount(
        &self,
        request: Request<MountRequest>,
    ) -> Result<Response<MountResponse>, Status> {
        let request = request.into_inner();
        let target = request.target.clone();
        tokio::task::spawn_blocking(move || crate::shares::mount_share(&request))
            .await
            .map_err(|err| Status::internal(err.to_string()))?
            .map_err(|err| {
                Status::internal(format!("cannot mount the share on {target}: {err}"))
            })?;
        tracing::info!(%target, "share mounted");
        Ok(Response::new(MountResponse {}))
    }

    type ExportChangesStream = ReceiverStream<Result<Chunk, Status>>;

    async fn export_changes(
        &self,
        _request: Request<ExportChangesRequest>,
    ) -> Result<Response<Self::ExportChangesStream>, Status> {
        tracing::info!("exporting changes");
        crate::files::export_changes().map(|rx| Response::new(ReceiverStream::new(rx)))
    }

    async fn restored(
        &self,
        request: Request<RestoredRequest>,
    ) -> Result<Response<RestoredResponse>, Status> {
        let request = request.into_inner();
        tracing::info!(hostname = %request.hostname, "restored from a template");
        tokio::task::spawn_blocking(move || {
            crate::snapshot::restored(&request.hostname, request.unix_nanos, &request.entropy);
        })
        .await
        .map_err(|err| Status::internal(err.to_string()))?;
        Ok(Response::new(RestoredResponse {}))
    }

    type CaptureStream = crate::capture::FrameStream;

    async fn capture(
        &self,
        request: Request<CaptureRequest>,
    ) -> Result<Response<Self::CaptureStream>, Status> {
        crate::capture::start(&request.into_inner().interface).map(Response::new)
    }

    async fn freeze(
        &self,
        request: Request<FreezeRequest>,
    ) -> Result<Response<FreezeResponse>, Status> {
        let freeze = request.into_inner().freeze;
        tokio::task::spawn_blocking(move || {
            if freeze {
                crate::snapshot::freeze()
            } else {
                crate::snapshot::thaw()
            }
        })
        .await
        .map_err(|err| Status::internal(err.to_string()))?
        .map_err(|err| Status::failed_precondition(err.to_string()))?;
        Ok(Response::new(FreezeResponse {}))
    }

    type TunnelStream = crate::tunnel::DataStream;

    async fn tunnel(
        &self,
        request: Request<Streaming<TunnelRequest>>,
    ) -> Result<Response<Self::TunnelStream>, Status> {
        crate::tunnel::open(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn activity(
        &self,
        _request: Request<ActivityRequest>,
    ) -> Result<Response<ActivityResponse>, Status> {
        let (sessions, idle_ms, load1) = crate::activity::snapshot();
        Ok(Response::new(ActivityResponse {
            sessions,
            idle_ms,
            load1,
        }))
    }

    async fn ensure_account(
        &self,
        request: Request<EnsureAccountRequest>,
    ) -> Result<Response<EnsureAccountResponse>, Status> {
        let name = request.into_inner().name;
        if !crate::people::valid_name(&name) {
            return Err(Status::invalid_argument(format!(
                "`{name}` is not a valid account name"
            )));
        }
        let ensured =
            tokio::task::spawn_blocking(move || crate::people::ensure(Path::new("/"), &name))
                .await
                .map_err(|err| Status::internal(err.to_string()))?
                .map_err(|err| Status::internal(format!("cannot create the account: {err}")))?;
        if ensured.created {
            tracing::info!(elevation = ensured.elevation, "created a personal account");
        }
        Ok(Response::new(EnsureAccountResponse {
            created: ensured.created,
            elevation: ensured.elevation.to_owned(),
        }))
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
