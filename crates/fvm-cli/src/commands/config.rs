//! `fvm config`: show and change settings.

use std::process::ExitCode;

use fvm_core::paths::Paths;

use crate::cli::ConfigCommand;
use crate::config::{Config, KEYS};
use crate::error::CliError;
use crate::output;

pub(crate) fn config(command: ConfigCommand, json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let mut config = Config::load(&paths)?;
    match command {
        ConfigCommand::List => {
            if json {
                output::json(&config)?;
            } else {
                let rows: Vec<Vec<String>> = KEYS
                    .iter()
                    .map(|(key, about)| {
                        Ok(vec![
                            (*key).to_owned(),
                            config.get(key)?,
                            (*about).to_owned(),
                        ])
                    })
                    .collect::<Result<_, CliError>>()?;
                output::table(&["KEY", "VALUE", "MEANING"], &rows);
            }
        }
        ConfigCommand::Get { key } => {
            let value = config.get(&key)?;
            if json {
                let mut object = serde_json::Map::new();
                object.insert(key, value.into());
                output::json(&object)?;
            } else {
                println!("{value}");
            }
        }
        ConfigCommand::Set { key, value } => {
            config.set(&key, &value)?;
            config.save(&paths)?;
        }
        ConfigCommand::Unset { key } => {
            config.unset(&key)?;
            config.save(&paths)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
