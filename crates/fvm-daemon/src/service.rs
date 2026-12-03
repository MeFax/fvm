//! The gRPC face of the manager.

use std::sync::Arc;

use fvm_proto::agent::v1::CaptureRequest;
use fvm_proto::agent::v1::agent_client::AgentClient;
use fvm_proto::daemon::v1::daemon_server::Daemon;
use fvm_proto::daemon::v1::{
    CreateVmRequest, Event, EventsRequest, ForkVmRequest, HelloRequest, HelloResponse, HoldEvent,
    ListSnapshotsResponse, ListVmsRequest, ListVmsResponse, PortRequest, RemoveSnapshotResponse,
    RemoveVmRequest, RemoveVmResponse, ShutdownRequest, ShutdownResponse, Snapshot,
    SnapshotRequest, StopVmRequest, TrafficFrame, UpdateVmRequest, Vm, VmRef,
};
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

use crate::API_VERSION;
use crate::manager::{CaptureSource, Manager};

#[derive(Debug)]
pub(crate) struct DaemonService {
    pub(crate) manager: Arc<Manager>,
    pub(crate) build: String,
    /// Flips to `true` when the daemon should stop.
    pub(crate) shutdown: watch::Sender<bool>,
}

#[tonic::async_trait]
impl Daemon for DaemonService {
    async fn hello(
        &self,
        _request: Request<HelloRequest>,
    ) -> Result<Response<HelloResponse>, Status> {
        Ok(Response::new(HelloResponse {
            api_version: API_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_owned(),
            pid: std::process::id(),
            build: self.build.clone(),
            running_vms: u32::try_from(self.manager.running_count().await).unwrap_or(u32::MAX),
        }))
    }

    async fn create_vm(&self, request: Request<CreateVmRequest>) -> Result<Response<Vm>, Status> {
        let spec = request
            .into_inner()
            .spec
            .ok_or_else(|| Status::invalid_argument("a spec is required"))?;
        Ok(Response::new(self.manager.create(spec).await?))
    }

    async fn start_vm(&self, request: Request<VmRef>) -> Result<Response<Vm>, Status> {
        Ok(Response::new(
            self.manager.start(&request.into_inner().vm).await?,
        ))
    }

    async fn stop_vm(&self, request: Request<StopVmRequest>) -> Result<Response<Vm>, Status> {
        let request = request.into_inner();
        Ok(Response::new(
            self.manager.stop(&request.vm, request.force, true).await?,
        ))
    }

    async fn remove_vm(
        &self,
        request: Request<RemoveVmRequest>,
    ) -> Result<Response<RemoveVmResponse>, Status> {
        let request = request.into_inner();
        self.manager.remove(&request.vm, request.force).await?;
        Ok(Response::new(RemoveVmResponse {}))
    }

    async fn get_vm(&self, request: Request<VmRef>) -> Result<Response<Vm>, Status> {
        Ok(Response::new(
            self.manager.get(&request.into_inner().vm).await?,
        ))
    }

    async fn list_vms(
        &self,
        request: Request<ListVmsRequest>,
    ) -> Result<Response<ListVmsResponse>, Status> {
        let vms = self.manager.list(&request.into_inner().labels).await;
        Ok(Response::new(ListVmsResponse { vms }))
    }

    type HoldStream = ReceiverStream<Result<HoldEvent, Status>>;

    async fn hold(&self, request: Request<VmRef>) -> Result<Response<Self::HoldStream>, Status> {
        let vm = self.manager.get(&request.into_inner().vm).await?;
        let id = vm.id.clone();
        let (tx, rx) = mpsc::channel(1);
        let _ = tx.send(Ok(HoldEvent { vm: Some(vm) })).await;
        let manager = Arc::clone(&self.manager);
        let mut shutdown = self.shutdown.subscribe();
        tokio::spawn(async move {
            let holder_left = tokio::select! {
                () = tx.closed() => true,
                // On daemon shutdown the stream ends; VMs are stopped there.
                () = crate::wait_until_true(&mut shutdown) => false,
            };
            if holder_left {
                manager.release(&id).await;
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    type EventsStream = ReceiverStream<Result<Event, Status>>;

    async fn events(
        &self,
        request: Request<EventsRequest>,
    ) -> Result<Response<Self::EventsStream>, Status> {
        let filter = request.into_inner().vm;
        let mut events = self.manager.subscribe();
        let mut shutdown = self.shutdown.subscribe();
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    event = events.recv() => event,
                    () = crate::wait_until_true(&mut shutdown) => return,
                };
                match event {
                    Ok(event) => {
                        let wanted = filter.is_empty()
                            || event.vm_name == filter
                            || event.vm_id.starts_with(&filter);
                        if wanted && tx.send(Ok(event)).await.is_err() {
                            return;
                        }
                    }
                    // A slow reader missed some; carry on.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    type CaptureTrafficStream = ReceiverStream<Result<TrafficFrame, Status>>;

    async fn capture_traffic(
        &self,
        request: Request<VmRef>,
    ) -> Result<Response<Self::CaptureTrafficStream>, Status> {
        let source = self
            .manager
            .capture_source(&request.into_inner().vm)
            .await?;
        let (tx, rx) = mpsc::channel(1024);
        match source {
            CaptureSource::Host(frames) => {
                // The relay's copies arrive on a blocking channel.
                std::thread::spawn(move || {
                    while let Ok(frame) = frames.recv() {
                        let frame = TrafficFrame {
                            data: frame.data,
                            unix_nanos: frame.unix_nanos,
                            host_side: true,
                        };
                        if tx.blocking_send(Ok(frame)).is_err() {
                            return;
                        }
                    }
                });
            }
            CaptureSource::Guest(agent) => {
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
                let channel = fvm_transport::host::connect(&agent, deadline)
                    .await
                    .map_err(|err| Status::unavailable(err.to_string()))?;
                let mut frames = AgentClient::new(channel)
                    .capture(CaptureRequest::default())
                    .await?
                    .into_inner();
                tokio::spawn(async move {
                    while let Ok(Some(frame)) = frames.message().await {
                        let frame = TrafficFrame {
                            data: frame.data,
                            unix_nanos: frame.unix_nanos,
                            host_side: false,
                        };
                        if tx.send(Ok(frame)).await.is_err() {
                            return;
                        }
                    }
                });
            }
        }
        Ok(Response::new(ReceiverStream::new(rx)))
    }

    async fn create_snapshot(
        &self,
        request: Request<SnapshotRequest>,
    ) -> Result<Response<Snapshot>, Status> {
        let request = request.into_inner();
        Ok(Response::new(
            self.manager.snapshot(&request.vm, &request.name).await?,
        ))
    }

    async fn list_snapshots(
        &self,
        request: Request<VmRef>,
    ) -> Result<Response<ListSnapshotsResponse>, Status> {
        Ok(Response::new(ListSnapshotsResponse {
            snapshots: self.manager.snapshots(&request.into_inner().vm).await?,
        }))
    }

    async fn restore_snapshot(
        &self,
        request: Request<SnapshotRequest>,
    ) -> Result<Response<Vm>, Status> {
        let request = request.into_inner();
        Ok(Response::new(
            self.manager.restore(&request.vm, &request.name).await?,
        ))
    }

    async fn remove_snapshot(
        &self,
        request: Request<SnapshotRequest>,
    ) -> Result<Response<RemoveSnapshotResponse>, Status> {
        let request = request.into_inner();
        self.manager
            .remove_snapshot(&request.vm, &request.name)
            .await?;
        Ok(Response::new(RemoveSnapshotResponse {}))
    }

    async fn fork_vm(&self, request: Request<ForkVmRequest>) -> Result<Response<Vm>, Status> {
        let request = request.into_inner();
        Ok(Response::new(
            self.manager
                .fork(&request.vm, &request.name, &request.snapshot)
                .await?,
        ))
    }

    async fn update_vm(&self, request: Request<UpdateVmRequest>) -> Result<Response<Vm>, Status> {
        Ok(Response::new(
            self.manager.update(request.into_inner()).await?,
        ))
    }

    async fn add_port(&self, request: Request<PortRequest>) -> Result<Response<Vm>, Status> {
        let request = request.into_inner();
        let (host, guest) = ports(&request)?;
        Ok(Response::new(
            self.manager.add_port(&request.vm, host, guest).await?,
        ))
    }

    async fn remove_port(&self, request: Request<PortRequest>) -> Result<Response<Vm>, Status> {
        let request = request.into_inner();
        let (host, _) = ports(&PortRequest {
            guest_port: 1,
            ..request.clone()
        })?;
        Ok(Response::new(
            self.manager.remove_port(&request.vm, host).await?,
        ))
    }

    async fn shutdown(
        &self,
        _request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        tracing::info!("shutdown requested over the API");
        let _ = self.shutdown.send(true);
        Ok(Response::new(ShutdownResponse {}))
    }
}

/// The request's ports, both in range.
fn ports(request: &PortRequest) -> Result<(u16, u16), Status> {
    let port = |value: u32| {
        u16::try_from(value)
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| Status::invalid_argument("ports run from 1 to 65535"))
    };
    Ok((port(request.host_port)?, port(request.guest_port)?))
}
