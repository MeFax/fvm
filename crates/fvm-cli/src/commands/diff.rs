//! `fvm diff`: what a VM changed compared with its image.

use std::process::ExitCode;

use fvm_proto::agent::v1::DiffRequest;
use fvm_proto::agent::v1::diff_entry::Kind;
use serde::Serialize;

use crate::cli::VmArg;
use crate::client;
use crate::commands::vm::get;
use crate::error::CliError;
use crate::output;

#[derive(Serialize)]
struct Change {
    kind: &'static str,
    path: String,
    is_dir: bool,
    size: u64,
}

pub(crate) async fn diff(args: VmArg, json: bool) -> Result<ExitCode, CliError> {
    let vm = get(&args.vm).await?;
    let mut agent = client::agent(&vm).await?;
    let mut stream = agent
        .diff(DiffRequest {})
        .await
        .map_err(CliError::agent("list changes"))?
        .into_inner();
    let mut changes = Vec::new();
    while let Some(entry) = stream
        .message()
        .await
        .map_err(CliError::agent("list changes"))?
    {
        let kind = match Kind::try_from(entry.kind) {
            Ok(Kind::Added) => "added",
            Ok(Kind::Deleted) => "deleted",
            _ => "modified",
        };
        if !json {
            let mark = match kind {
                "added" => 'A',
                "deleted" => 'D',
                _ => 'C',
            };
            let slash = if entry.is_dir { "/" } else { "" };
            println!("{mark} {}{slash}", entry.path);
        }
        changes.push(Change {
            kind,
            path: entry.path,
            is_dir: entry.is_dir,
            size: entry.size,
        });
    }
    if json {
        output::json(&changes)?;
    }
    Ok(ExitCode::SUCCESS)
}
