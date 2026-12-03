//! `fvm source`: add, list and remove community image sources.

use std::process::ExitCode;

use fvm_core::paths::Paths;
use serde::Serialize;

use crate::cli::SourceCommand;
use crate::config::Config;
use crate::error::CliError;
use crate::output;
use crate::sources;

#[derive(Serialize)]
struct SourceView<'a> {
    name: &'a str,
    prefix: &'a str,
}

pub(crate) fn source(command: SourceCommand, json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let mut config = Config::load(&paths)?;
    match command {
        SourceCommand::Add { name, prefix } => {
            if !sources::valid_name(&name) {
                return Err(CliError::InvalidArgs(format!(
                    "`{name}` is not a source name: lower-case letters, digits and -, \
                     without the `.` or `:` of a registry host"
                )));
            }
            let prefix = prefix.trim_end_matches('/').to_owned();
            if !sources::valid_prefix(&prefix) {
                return Err(CliError::InvalidArgs(format!(
                    "`{prefix}` is not a registry path such as ghcr.io/someone/fvm"
                )));
            }
            config.sources.insert(name.clone(), prefix.clone());
            config.save(&paths)?;
            if json {
                output::json(&SourceView {
                    name: &name,
                    prefix: &prefix,
                })?;
            } else {
                println!("{name}/IMAGE now pulls {prefix}/IMAGE");
                eprintln!("fvm does not vet community images; run what you trust");
            }
        }
        SourceCommand::Ls => {
            let views: Vec<SourceView<'_>> = config
                .sources
                .iter()
                .map(|(name, prefix)| SourceView { name, prefix })
                .collect();
            if json {
                output::json(&views)?;
            } else if views.is_empty() {
                println!("no sources; `fvm source add NAME REGISTRY/PATH` adds one");
            } else {
                let rows: Vec<Vec<String>> = views
                    .iter()
                    .map(|view| vec![view.name.to_owned(), view.prefix.to_owned()])
                    .collect();
                output::table(&["NAME", "PREFIX"], &rows);
            }
        }
        SourceCommand::Rm { name } => {
            if config.sources.remove(&name).is_none() {
                return Err(CliError::InvalidArgs(format!("no source `{name}`")));
            }
            config.save(&paths)?;
            if json {
                output::json(&[name])?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
