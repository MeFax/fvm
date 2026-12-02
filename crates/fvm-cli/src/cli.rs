//! Command line syntax.

use clap::{ArgAction, Args, Parser, Subcommand};
use fvm_core::resources::ByteSize;
use fvm_core::vm::VmName;

/// Fast, isolated Linux VMs.
#[derive(Debug, Parser)]
#[command(name = fvm_core::brand::NAME, version, propagate_version = true)]
pub(crate) struct Cli {
    /// More log output; repeat for more detail. `FVM_LOG` overrides it.
    #[arg(short, long, action = ArgAction::Count, global = true)]
    pub(crate) verbose: u8,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Boot a VM from an image and run a command in it; the VM is removed
    /// when the command exits.
    Run(RunArgs),
    /// List local images.
    Images,
    /// Show version information.
    Version,
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    /// Image to boot, e.g. `ubuntu`.
    pub(crate) image: String,

    /// Command and arguments; defaults to a login shell.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    pub(crate) command: Vec<String>,

    /// VM name, also used as the guest hostname.
    #[arg(long)]
    pub(crate) name: Option<VmName>,

    /// Number of virtual CPUs.
    #[arg(long, default_value_t = 2)]
    pub(crate) cpus: u32,

    /// Guest memory, e.g. 512M or 2G.
    #[arg(long, default_value = "1G")]
    pub(crate) mem: ByteSize,

    /// Allocate a terminal. On by default when stdin and stdout are terminals.
    #[arg(short = 't', long, conflicts_with = "no_tty")]
    pub(crate) tty: bool,

    /// Never allocate a terminal.
    #[arg(short = 'T', long)]
    pub(crate) no_tty: bool,

    /// Set an environment variable: KEY=VALUE, or KEY to copy it from here.
    #[arg(short, long = "env", value_name = "KEY[=VALUE]")]
    pub(crate) env: Vec<String>,

    /// Working directory inside the VM.
    #[arg(short, long)]
    pub(crate) workdir: Option<String>,

    /// Print boot and run timings to stderr when done.
    #[arg(long)]
    pub(crate) timings: bool,
}
