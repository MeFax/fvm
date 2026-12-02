//! Development tasks for fvm. Run with `cargo xtask <task>`.
//!
//! Everything lands in fvm's data directory (or `FVM_HOME`), exactly where
//! the `fvm` binary looks for it.

mod assets;
mod cpio;
mod dist;
mod image;
mod initramfs;

use anyhow::Result;
use clap::{Parser, Subcommand};
use fvm_core::paths::Paths;

#[derive(Debug, Parser)]
#[command(about = "Development tasks for fvm")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Debug, Subcommand)]
enum Task {
    /// Download the pinned Cloud Hypervisor binary and guest kernel.
    Deps,
    /// Build the guest agent and pack it into the initramfs.
    Initramfs,
    /// Build a development image (alpine or ubuntu).
    Image {
        /// Recipe name.
        #[arg(value_enum)]
        recipe: image::Recipe,
    },
    /// Everything needed for `fvm run alpine`: deps, initramfs, alpine image.
    Setup,
    /// Build the guest kernel from ../fvm-images and install it for development.
    Kernel,
    /// Build the release binary for this host (agent embedded) into
    /// target/dist.
    Dist,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::discover()?;
    match cli.task {
        Task::Deps => assets::fetch_all(&paths),
        Task::Initramfs => initramfs::build(&paths),
        Task::Image { recipe } => image::build(&paths, recipe),
        Task::Setup => {
            assets::fetch_all(&paths)?;
            initramfs::build(&paths)?;
            image::build(&paths, image::Recipe::Alpine)
        }
        Task::Kernel => dist::kernel(&paths),
        Task::Dist => dist::dist(),
    }
}

/// Runs a command and fails with its name if it does not succeed.
fn run(command: &mut std::process::Command) -> Result<()> {
    let status = command
        .status()
        .map_err(|err| anyhow::anyhow!("cannot run {:?}: {err}", command.get_program()))?;
    anyhow::ensure!(
        status.success(),
        "{:?} failed with {status}",
        command.get_program()
    );
    Ok(())
}
