//! `fvm snapshot`, `fvm restore` and `fvm fork`: copies of a VM's disk.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use fvm_core::resources::ByteSize;
use fvm_proto::daemon::v1::{ForkVmRequest, SnapshotRequest, VmRef};
use serde::Serialize;

use crate::cli::{ForkArgs, RestoreArgs, SnapshotArgs};
use crate::commands::connect;
use crate::error::CliError;
use crate::output::{self, VmView};

#[derive(Serialize)]
struct SnapshotView {
    name: String,
    created_unix: i64,
    disk_bytes: u64,
    stored_bytes: u64,
}

pub(crate) async fn snapshot(args: SnapshotArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let Some(name) = args.name else {
        let snapshots = daemon
            .list_snapshots(VmRef { vm: args.vm })
            .await
            .map_err(CliError::daemon("list the snapshots"))?
            .into_inner()
            .snapshots;
        let views: Vec<SnapshotView> = snapshots
            .into_iter()
            .map(|s| SnapshotView {
                name: s.name,
                created_unix: s.created_unix,
                disk_bytes: s.disk_bytes,
                stored_bytes: s.stored_bytes,
            })
            .collect();
        if json {
            output::json(&views)?;
        } else {
            let rows: Vec<Vec<String>> = views
                .iter()
                .map(|view| {
                    vec![
                        view.name.clone(),
                        ago(view.created_unix),
                        ByteSize::from_bytes(view.disk_bytes).to_string(),
                        ByteSize::from_bytes(view.stored_bytes).to_string(),
                    ]
                })
                .collect();
            output::table(&["NAME", "TAKEN", "DISK", "STORED"], &rows);
        }
        return Ok(ExitCode::SUCCESS);
    };
    let request = SnapshotRequest { vm: args.vm, name };
    if args.rm {
        daemon
            .remove_snapshot(request)
            .await
            .map_err(CliError::daemon("remove the snapshot"))?;
        return Ok(ExitCode::SUCCESS);
    }
    let taken = daemon
        .create_snapshot(request)
        .await
        .map_err(CliError::daemon("take the snapshot"))?
        .into_inner();
    if json {
        output::json(&SnapshotView {
            name: taken.name,
            created_unix: taken.created_unix,
            disk_bytes: taken.disk_bytes,
            stored_bytes: taken.stored_bytes,
        })?;
    } else {
        println!("{}", taken.name);
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn restore(args: RestoreArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let vm = daemon
        .restore_snapshot(SnapshotRequest {
            vm: args.vm,
            name: args.name,
        })
        .await
        .map_err(CliError::daemon("restore the snapshot"))?
        .into_inner();
    if json {
        output::json(&VmView::from(&vm))?;
    } else {
        println!("{}", vm.name);
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn fork(args: ForkArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut vm = daemon
        .fork_vm(ForkVmRequest {
            vm: args.vm,
            name: args.name.unwrap_or_default(),
            snapshot: args.from.unwrap_or_default(),
        })
        .await
        .map_err(CliError::daemon("fork the VM"))?
        .into_inner();
    if args.start {
        vm = daemon
            .start_vm(VmRef { vm: vm.id.clone() })
            .await
            .map_err(CliError::daemon("start the fork"))?
            .into_inner();
    }
    if json {
        output::json(&VmView::from(&vm))?;
    } else {
        println!("{}", vm.name);
    }
    Ok(ExitCode::SUCCESS)
}

fn ago(unix: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });
    let seconds = u64::try_from(now.saturating_sub(unix)).unwrap_or(0);
    format!(
        "{} ago",
        fvm_core::duration::HumanDuration::from_secs(seconds.max(1))
    )
}
