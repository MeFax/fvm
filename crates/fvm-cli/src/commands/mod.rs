//! One module per subcommand.

mod images;
mod run;

use std::process::ExitCode;

use crate::cli::Command;
use crate::error::CliError;

pub(crate) async fn dispatch(command: Command) -> Result<ExitCode, CliError> {
    match command {
        Command::Run(args) => run::run(args).await,
        Command::Images => images::list(),
        Command::Version => {
            println!(
                "{} {} (agent protocol v{}, {})",
                fvm_core::brand::NAME,
                env!("CARGO_PKG_VERSION"),
                fvm_core::agent::PROTOCOL_VERSION,
                std::env::consts::ARCH,
            );
            Ok(ExitCode::SUCCESS)
        }
    }
}
