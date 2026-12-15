//! VM management: `ls`, `start`, `stop`, `rm`, `logs`, `inspect`.

use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use fvm_core::resources::ByteSize;
use fvm_proto::daemon::v1::{
    self as api, ListVmsRequest, RemoveVmRequest, StopVmRequest, UpdateVmRequest, Vm, VmRef,
};

use crate::cli::{
    EventsArgs, LogsArgs, LsArgs, RestartArg, RmArgs, SetArgs, StopArgs, VmArg, VmsArgs,
};
use crate::commands::{connect, parse_labels};
use crate::error::CliError;
use crate::output::{self, VmView};

pub(crate) async fn list(args: LsArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let vms = daemon
        .list_vms(ListVmsRequest {
            labels: parse_labels(&args.labels)?,
        })
        .await
        .map_err(CliError::daemon("list VMs"))?
        .into_inner()
        .vms;
    let views: Vec<VmView> = vms.iter().map(VmView::from).collect();
    if json {
        output::json(&views)?;
        return Ok(ExitCode::SUCCESS);
    }
    let rows: Vec<Vec<String>> = views
        .iter()
        .map(|vm| {
            vec![
                vm.name.clone(),
                vm.id.chars().take(6).collect(),
                vm.state.to_owned(),
                vm.image.clone(),
                vm.cpus.to_string(),
                ByteSize::from_bytes(vm.memory_bytes).to_string(),
                vm.network.to_owned(),
                vm.address.clone().unwrap_or_else(|| "-".to_owned()),
                age(vm.created_unix),
            ]
        })
        .collect();
    output::table(
        &[
            "NAME", "ID", "STATE", "IMAGE", "CPUS", "MEM", "NET", "ADDRESS", "CREATED",
        ],
        &rows,
    );
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn start(args: VmsArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut started = Vec::new();
    for vm in args.vms {
        let vm = daemon
            .start_vm(VmRef { vm })
            .await
            .map_err(CliError::daemon("start the VM"))?
            .into_inner();
        if !json {
            println!("{}", vm.name);
        }
        started.push(vm);
    }
    print_json(json, &started)
}

pub(crate) async fn stop(args: StopArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut stopped = Vec::new();
    for vm in args.vms {
        let vm = daemon
            .stop_vm(StopVmRequest {
                vm,
                force: args.force,
            })
            .await
            .map_err(CliError::daemon("stop the VM"))?
            .into_inner();
        if !json {
            println!("{}", vm.name);
        }
        stopped.push(vm);
    }
    print_json(json, &stopped)
}

pub(crate) async fn remove(args: RmArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut targets = args.vms;
    if !args.labels.is_empty() {
        let labelled = daemon
            .list_vms(ListVmsRequest {
                labels: parse_labels(&args.labels)?,
            })
            .await
            .map_err(CliError::daemon("list VMs"))?
            .into_inner()
            .vms;
        targets.extend(labelled.into_iter().map(|vm| vm.id));
    }
    let mut removed = Vec::new();
    for vm in targets {
        daemon
            .remove_vm(RemoveVmRequest {
                vm: vm.clone(),
                force: args.force,
            })
            .await
            .map_err(CliError::daemon("remove the VM"))?;
        if !json {
            println!("{vm}");
        }
        removed.push(vm);
    }
    if json {
        output::json(&removed)?;
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn logs(args: LogsArgs) -> Result<ExitCode, CliError> {
    let vm = get(&args.vm).await?;
    if args.follow {
        return follow(&vm, 0).await;
    }
    match std::fs::read(&vm.console_log) {
        Ok(log) => {
            use std::io::Write;
            std::io::stdout().write_all(&log)?;
            Ok(ExitCode::SUCCESS)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("{} has no console log yet.", vm.name);
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Err(err.into()),
    }
}

/// Lines of console history `fvm attach` shows before following.
const ATTACH_HISTORY: usize = 20;

pub(crate) async fn attach(args: VmArg) -> Result<ExitCode, CliError> {
    let vm = get(&args.vm).await?;
    if vm.state != i32::from(api::VmState::Running) {
        return Err(CliError::NotRunning(vm.name));
    }
    let log = std::fs::read(&vm.console_log).unwrap_or_default();
    let start = log
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, byte)| **byte == b'\n')
        .nth(ATTACH_HISTORY)
        .map_or(0, |(at, _)| at + 1);
    eprintln!("attached to {}'s console; Ctrl-C detaches", vm.name);
    follow(&vm, start as u64).await
}

/// Prints the console log from `offset` on as it grows, until the VM is no
/// longer running or Ctrl-C. A restarted VM's new log is followed from its
/// start.
async fn follow(vm: &Vm, mut offset: u64) -> Result<ExitCode, CliError> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut daemon = connect().await?;
    let mut stdout = std::io::stdout();
    let mut ticks: u32 = 0;
    loop {
        if let Ok(mut file) = std::fs::File::open(&vm.console_log) {
            let len = file.metadata()?.len();
            if len < offset {
                offset = 0; // A new boot wrote a new log.
            }
            if len > offset {
                file.seek(SeekFrom::Start(offset))?;
                let mut chunk = Vec::new();
                file.take(len - offset).read_to_end(&mut chunk)?;
                stdout.write_all(&chunk)?;
                stdout.flush()?;
                offset = len;
            }
        }
        ticks = ticks.wrapping_add(1);
        // Ask about the VM about once a second.
        if ticks.is_multiple_of(5) {
            let state = daemon
                .get_vm(VmRef { vm: vm.id.clone() })
                .await
                .map(|reply| reply.into_inner().state)
                .unwrap_or_default();
            if state != i32::from(api::VmState::Running)
                && state != i32::from(api::VmState::Starting)
            {
                return Ok(ExitCode::SUCCESS);
            }
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_millis(200)) => {}
            _ = tokio::signal::ctrl_c() => return Ok(ExitCode::SUCCESS),
        }
    }
}

#[derive(serde::Serialize)]
struct EventView<'a> {
    kind: &'a str,
    vm: &'a str,
    vm_id: &'a str,
    unix_nanos: u64,
    detail: &'a str,
}

pub(crate) async fn events(args: EventsArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut events = daemon
        .events(api::EventsRequest {
            vm: args.vm.unwrap_or_default(),
        })
        .await
        .map_err(CliError::daemon("follow events"))?
        .into_inner();
    loop {
        let event = tokio::select! {
            event = events.message() => event.map_err(CliError::daemon("follow events"))?,
            _ = tokio::signal::ctrl_c() => return Ok(ExitCode::SUCCESS),
        };
        let Some(event) = event else {
            return Ok(ExitCode::SUCCESS); // The daemon stopped.
        };
        if json {
            // One object per line, for `jq` and scripts.
            println!(
                "{}",
                serde_json::to_string(&EventView {
                    kind: &event.kind,
                    vm: &event.vm_name,
                    vm_id: &event.vm_id,
                    unix_nanos: event.unix_nanos,
                    detail: &event.detail,
                })?
            );
        } else {
            let seconds = event.unix_nanos / 1_000_000_000;
            let (hours, minutes, secs) = ((seconds / 3600) % 24, (seconds / 60) % 60, seconds % 60);
            println!(
                "{hours:02}:{minutes:02}:{secs:02}  {:<10} {:<16} {}",
                event.kind, event.vm_name, event.detail
            );
        }
    }
}

pub(crate) async fn inspect(args: VmArg) -> Result<ExitCode, CliError> {
    let vm = get(&args.vm).await?;
    output::json(&VmView::from(&vm))?;
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn get(vm: &str) -> Result<Vm, CliError> {
    Ok(connect()
        .await?
        .get_vm(VmRef { vm: vm.to_owned() })
        .await
        .map_err(CliError::daemon("find the VM"))?
        .into_inner())
}

fn print_json(json: bool, vms: &[Vm]) -> Result<ExitCode, CliError> {
    if json {
        let views: Vec<VmView> = vms.iter().map(VmView::from).collect();
        output::json(&views)?;
    }
    Ok(ExitCode::SUCCESS)
}

/// "5s ago", "3m ago", "2h ago", "4d ago".
fn age(created_unix: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        });
    let seconds = (now - created_unix).max(0);
    match seconds {
        s if s < 60 => format!("{s}s ago"),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86_400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86_400),
    }
}

pub(crate) async fn set(args: SetArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let restarts = args.cpus.is_some() || args.mem.is_some();
    let vm = daemon
        .update_vm(UpdateVmRequest {
            vm: args.vm,
            cpus: args.cpus,
            memory_bytes: args.mem.map(ByteSize::bytes),
            disk_bytes: args.disk.map(ByteSize::bytes),
            ttl_seconds: args.ttl.map(|ttl| ttl.0),
            idle_stop_seconds: args.idle_stop.map(|idle| idle.0),
            restart: args.restart.map(|restart| {
                match restart {
                    RestartArg::No => api::RestartPolicy::Unspecified,
                    RestartArg::OnFailure => api::RestartPolicy::OnFailure,
                    RestartArg::Always => api::RestartPolicy::Always,
                }
                .into()
            }),
            set_labels: parse_labels(&args.labels)?,
            remove_labels: args.unlabels,
            nested: args.nested,
        })
        .await
        .map_err(CliError::daemon("change the VM"))?
        .into_inner();
    if json {
        output::json(&VmView::from(&vm))?;
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}", vm.name);
    if restarts && vm.state == i32::from(api::VmState::Running) {
        eprintln!(
            "the new CPUs and memory apply at its next start: `fvm stop {0}` then `fvm start {0}`",
            vm.name
        );
    }
    Ok(ExitCode::SUCCESS)
}
