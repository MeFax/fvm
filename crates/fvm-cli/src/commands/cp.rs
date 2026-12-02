//! `fvm cp`: copy files between this machine and a VM, as tar streams.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fvm_proto::agent::v1::{CopyInRequest, CopyOutRequest, copy_in_request};
use fvm_transport::blocking::{ChannelReader, ChannelWriter};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::cli::CpArgs;
use crate::client::{self, Agent};
use crate::commands::vm::get;
use crate::error::CliError;
use crate::output;

/// Bytes per streamed chunk.
const CHUNK: usize = 64 * 1024;
/// Chunks queued between tar and the network.
const QUEUE: usize = 8;

/// One side of a copy.
#[derive(Debug, PartialEq, Eq)]
enum Location {
    Local(PathBuf),
    Vm { vm: String, path: String },
}

#[derive(Serialize)]
struct CopyView {
    entries: u64,
}

pub(crate) async fn cp(args: CpArgs, json: bool) -> Result<ExitCode, CliError> {
    let entries = match (parse(&args.source)?, parse(&args.destination)?) {
        (Location::Local(source), Location::Vm { vm, path }) => {
            let mut agent = client::agent(&get(&vm).await?).await?;
            upload(&mut agent, source, path).await?
        }
        (Location::Vm { vm, path }, Location::Local(destination)) => {
            let mut agent = client::agent(&get(&vm).await?).await?;
            download(&mut agent, path, destination).await?
        }
        _ => {
            return Err(CliError::InvalidArgs(
                "copy between this machine and a VM: one side must be VM:PATH".to_owned(),
            ));
        }
    };
    if json {
        output::json(&CopyView { entries })?;
    }
    Ok(ExitCode::SUCCESS)
}

/// `vm:/path` is a VM path; anything else is local. A one-letter prefix is
/// a Windows drive, not a VM.
fn parse(arg: &str) -> Result<Location, CliError> {
    let Some((vm, path)) = arg.split_once(':') else {
        return Ok(Location::Local(PathBuf::from(arg)));
    };
    if vm.is_empty() || vm.contains('/') || vm.contains('\\') || vm.len() == 1 {
        return Ok(Location::Local(PathBuf::from(arg)));
    }
    if !path.starts_with('/') {
        return Err(CliError::InvalidArgs(format!(
            "`{arg}`: paths in a VM must be absolute, e.g. {vm}:/root"
        )));
    }
    Ok(Location::Vm {
        vm: vm.to_owned(),
        path: path.to_owned(),
    })
}

async fn upload(agent: &mut Agent, source: PathBuf, destination: String) -> Result<u64, CliError> {
    let name = std::path::absolute(&source)?
        .file_name()
        .map(PathBuf::from)
        .ok_or_else(|| CliError::InvalidArgs(format!("cannot copy `{}`", source.display())))?;
    // Follow the named path if it is a symlink; links inside a directory are
    // copied as links.
    let source = std::fs::canonicalize(&source)?;
    let meta = std::fs::metadata(&source)?;

    let (tx, rx) = mpsc::channel(QUEUE);
    let _ = tx
        .send(CopyInRequest {
            msg: Some(copy_in_request::Msg::Destination(destination)),
        })
        .await;
    let producer = tokio::task::spawn_blocking(move || {
        let writer = ChannelWriter::new(tx, CHUNK, |data| CopyInRequest {
            msg: Some(copy_in_request::Msg::Data(data)),
        });
        let mut builder = tar::Builder::new(writer);
        builder.follow_symlinks(false);
        if meta.is_dir() {
            builder.append_dir_all(&name, &source)?;
        } else {
            builder.append_path_with_name(&source, &name)?;
        }
        builder.into_inner()?.flush()
    });
    let response = agent.copy_in(ReceiverStream::new(rx)).await;
    producer
        .await
        .map_err(|err| std::io::Error::other(err.to_string()))??;
    Ok(response
        .map_err(CliError::agent("receive the files"))?
        .into_inner()
        .entries)
}

async fn download(
    agent: &mut Agent,
    source: String,
    destination: PathBuf,
) -> Result<u64, CliError> {
    let mut stream = agent
        .copy_out(CopyOutRequest { path: source })
        .await
        .map_err(CliError::agent("send the files"))?
        .into_inner();
    std::fs::create_dir_all(&destination)?;

    let (tx, rx) = mpsc::channel(QUEUE);
    let unpacker =
        tokio::task::spawn_blocking(move || unpack(ChannelReader::new(rx), &destination));
    while let Some(chunk) = stream
        .message()
        .await
        .map_err(CliError::agent("send the files"))?
    {
        if tx.send(chunk.data).await.is_err() {
            break; // Unpacking failed; its error is returned below.
        }
    }
    drop(tx);
    Ok(unpacker
        .await
        .map_err(|err| std::io::Error::other(err.to_string()))??)
}

/// Unpacks a tar stream into `destination`, skipping entries that would
/// land outside it. Files from the VM are untrusted.
fn unpack(reader: ChannelReader, destination: &Path) -> std::io::Result<u64> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    let mut count = 0;
    for entry in archive.entries()? {
        if entry?.unpack_in(destination)? {
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_vm_paths_from_local_ones() {
        assert_eq!(
            parse("lab:/etc/hosts").ok(),
            Some(Location::Vm {
                vm: "lab".into(),
                path: "/etc/hosts".into()
            })
        );
        assert_eq!(parse("./file").ok(), Some(Location::Local("./file".into())));
        assert_eq!(
            parse("dir/a:b").ok(),
            Some(Location::Local("dir/a:b".into()))
        );
        assert_eq!(
            parse("C:\\data").ok(),
            Some(Location::Local("C:\\data".into()))
        );
        assert!(parse("lab:relative").is_err());
    }
}
