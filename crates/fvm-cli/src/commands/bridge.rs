//! `fvm net bridge`: TAP devices on a bridge, for `--net bridge` (Linux).
//!
//! Run as root, once per boot: it makes persistent TAP devices owned by a
//! user and puts them on the bridge. That user's VMs then claim them without
//! any privilege. The bridge itself is the host's to set up (NetworkManager,
//! systemd-networkd, libvirt's `virbr0`, ...).

use std::process::ExitCode;

use crate::cli::BridgeArgs;
use crate::error::CliError;

#[cfg(target_os = "linux")]
#[derive(serde::Serialize)]
struct BridgeView {
    bridge: String,
    user: String,
    taps: Vec<String>,
}

#[cfg(target_os = "linux")]
pub(crate) fn bridge(args: BridgeArgs, json: bool) -> Result<ExitCode, CliError> {
    use fvm_net::bridge;

    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        return Err(CliError::InvalidArgs(format!(
            "making TAP devices takes root: sudo fvm net bridge {}",
            args.bridge
        )));
    }
    if !fvm_core::network::valid_interface_name(&args.bridge) {
        return Err(CliError::InvalidArgs(format!(
            "`{}` is not an interface name",
            args.bridge
        )));
    }
    let (uid, user) = target_user(args.user.as_deref())?;
    let taps = if args.remove {
        bridge::remove(&args.bridge, uid)?
    } else {
        bridge::setup(&args.bridge, uid, args.taps)?
            .into_iter()
            .map(|tap| tap.name)
            .collect()
    };
    let view = BridgeView {
        bridge: args.bridge.clone(),
        user,
        taps,
    };
    if json {
        crate::output::json(&view)?;
    } else if args.remove {
        println!(
            "removed {} of {}'s TAP devices on {}",
            view.taps.len(),
            view.user,
            view.bridge
        );
    } else {
        println!(
            "{} can run {} VMs on {} at once ({}); they last until this machine restarts",
            view.user,
            view.taps.len(),
            view.bridge,
            view.taps.join(", ")
        );
        println!("try: fvm run --bridge {} alpine -- ip -4 addr", view.bridge);
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn bridge(_args: BridgeArgs, _json: bool) -> Result<ExitCode, CliError> {
    Err(CliError::InvalidArgs(
        "bridge mode needs a Linux host for now".to_owned(),
    ))
}

/// The user the TAP devices are for: `--user`, else whoever ran sudo.
#[cfg(target_os = "linux")]
fn target_user(name: Option<&str>) -> Result<(u32, String), CliError> {
    let lookup = |name: &str| -> Option<(u32, String)> {
        let c_name = std::ffi::CString::new(name).ok()?;
        // SAFETY: getpwnam returns a pointer into static storage or null;
        // it is read at once, before any other passwd call.
        let entry = unsafe { libc::getpwnam(c_name.as_ptr()) };
        // SAFETY: checked for null; `pw_uid` is plain data.
        (!entry.is_null()).then(|| (unsafe { (*entry).pw_uid }, name.to_owned()))
    };
    if let Some(name) = name {
        return lookup(name)
            .ok_or_else(|| CliError::InvalidArgs(format!("no user named `{name}`")));
    }
    let uid = std::env::var("SUDO_UID")
        .ok()
        .and_then(|uid| uid.parse::<u32>().ok())
        .ok_or_else(|| {
            CliError::InvalidArgs("whose VMs? run it with sudo, or pass --user NAME".to_owned())
        })?;
    let name = std::env::var("SUDO_USER").unwrap_or_else(|_| uid.to_string());
    Ok((uid, name))
}
