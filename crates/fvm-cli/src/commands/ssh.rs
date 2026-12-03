//! `fvm ssh-config`: ssh, scp and editors' remote modes for VMs, through
//! each VM's agent: `ssh NAME.fvm` needs an sshd in the VM, not a network.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fvm_core::paths::Paths;
use fvm_proto::daemon::v1::{self as api, ListVmsRequest};

use crate::cli::SshConfigArgs;
use crate::commands::connect;
use crate::config::{self, Config, Login};
use crate::error::CliError;
use crate::session::{self, ExecOptions};

/// Suffix of the host names fvm configures: `ssh lab.fvm`.
const HOST_SUFFIX: &str = ".fvm";
/// Public keys `--authorize` installs, in this order.
const PUBLIC_KEYS: [&str; 3] = ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"];

pub(crate) async fn ssh_config(args: SshConfigArgs, json: bool) -> Result<ExitCode, CliError> {
    let paths = Paths::discover()?;
    let mut daemon = connect().await?;
    let vms: Vec<api::Vm> = daemon
        .list_vms(ListVmsRequest::default())
        .await
        .map_err(CliError::daemon("list VMs"))?
        .into_inner()
        .vms
        .into_iter()
        .filter(|vm| !vm.spec.as_ref().is_some_and(|spec| spec.ephemeral))
        .filter(|vm| {
            args.vms.is_empty()
                || args
                    .vms
                    .iter()
                    .any(|name| name == &vm.name || vm.id.starts_with(name.as_str()))
        })
        .collect();
    if !args.vms.is_empty() && vms.len() < args.vms.len() {
        return Err(CliError::InvalidArgs(
            "some of those VMs do not exist or are removed when they stop".to_owned(),
        ));
    }

    let user = match Config::load(&paths)?.login {
        Login::Root => "root".to_owned(),
        Login::User => config::personal_account(),
    };
    let exe = std::env::current_exe()?;
    let known_hosts = paths.data_dir().join("ssh").join("known_hosts");
    // ssh records host keys there but does not create the directory.
    fs::create_dir_all(paths.data_dir().join("ssh"))?;
    let text: String = vms
        .iter()
        .map(|vm| entry(&vm.name, &user, &exe, &known_hosts))
        .collect();

    if args.authorize {
        let keys = public_keys()?;
        for vm in &vms {
            authorize(&vm.name, &keys).await?;
            if !json {
                eprintln!("authorized your keys for {user}@{}", vm.name);
            }
        }
    }

    if args.install {
        let file = install(&paths, &text)?;
        if json {
            crate::output::json(&serde_json::json!({ "config": file.display().to_string() }))?;
        } else {
            eprintln!(
                "wrote {} and included it from ~/.ssh/config; try `ssh {}{HOST_SUFFIX}`",
                file.display(),
                vms.first().map_or("NAME", |vm| vm.name.as_str())
            );
        }
    } else if json {
        crate::output::json(&serde_json::json!({ "config": text }))?;
    } else {
        print!("{text}");
    }
    Ok(ExitCode::SUCCESS)
}

/// One `Host` block.
fn entry(name: &str, user: &str, exe: &Path, known_hosts: &Path) -> String {
    format!(
        "Host {name}{HOST_SUFFIX}\n\
         \x20   User {user}\n\
         \x20   ProxyCommand \"{exe}\" connect {name} 22\n\
         \x20   UserKnownHostsFile \"{known}\"\n\
         \x20   StrictHostKeyChecking accept-new\n\n",
        exe = exe.display(),
        known = known_hosts.display(),
    )
}

/// The public keys in `~/.ssh`, one per line.
fn public_keys() -> Result<String, CliError> {
    let dir = home()?.join(".ssh");
    let keys: Vec<String> = PUBLIC_KEYS
        .iter()
        .filter_map(|name| fs::read_to_string(dir.join(name)).ok())
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
        .collect();
    if keys.is_empty() {
        return Err(CliError::InvalidArgs(format!(
            "no public key in {}; create one with `ssh-keygen -t ed25519`",
            dir.display()
        )));
    }
    Ok(keys.join("\n"))
}

/// Adds `keys` to the login account's `authorized_keys` in `vm`, once each.
async fn authorize(vm: &str, keys: &str) -> Result<(), CliError> {
    const SCRIPT: &str = r#"umask 077
mkdir -p "$HOME/.ssh"
f="$HOME/.ssh/authorized_keys"
touch "$f"
printf '%s\n' "$FVM_KEYS" | while IFS= read -r key; do
  [ -n "$key" ] && { grep -qxF "$key" "$f" || printf '%s\n' "$key" >> "$f"; }
done
command -v sshd >/dev/null 2>&1 || [ -x /usr/sbin/sshd ] ||
  echo "fvm: this VM has no sshd yet; install openssh-server (or openssh) in it" >&2
"#;
    let mut agent = crate::commands::exec::agent_of(vm).await?;
    let user = crate::commands::exec::login_account(&mut agent, vm, None, false).await?;
    let options = ExecOptions {
        argv: vec!["/bin/sh".into(), "-c".into(), SCRIPT.into()],
        env: [("FVM_KEYS".to_owned(), keys.to_owned())].into(),
        user,
        ..ExecOptions::default()
    };
    match session::exec(&mut agent, options).await? {
        session::GuestExit::Code(0) => Ok(()),
        other => Err(CliError::InvalidArgs(format!(
            "adding the keys in {vm} failed ({other:?})"
        ))),
    }
}

/// Writes the entries to fvm's own file and makes `~/.ssh/config` include
/// it, first, so its hosts apply wherever the rest of the file puts them.
fn install(paths: &Paths, text: &str) -> Result<PathBuf, CliError> {
    let file = paths.data_dir().join("ssh").join("config");
    fs::create_dir_all(paths.data_dir().join("ssh"))?;
    fs::write(
        &file,
        format!("# Written by `fvm ssh-config --install`.\n\n{text}"),
    )?;
    // OpenSSH on Windows refuses an included file others could change.
    #[cfg(windows)]
    fvm_windows::security::make_private(&file)?;

    let ssh_dir = home()?.join(".ssh");
    fs::create_dir_all(&ssh_dir)?;
    let user_config = ssh_dir.join("config");
    let current = fs::read_to_string(&user_config).unwrap_or_default();
    let include = format!("Include \"{}\"", file.display());
    if !current.lines().any(|line| line.trim() == include) {
        fs::write(&user_config, format!("{include}\n\n{current}"))?;
    }
    Ok(file)
}

fn home() -> Result<PathBuf, CliError> {
    std::env::home_dir()
        .ok_or_else(|| CliError::InvalidArgs("cannot tell where your home directory is".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_proxy_through_fvm_connect() {
        let text = entry(
            "lab",
            "root",
            Path::new("/home/me/.local/bin/fvm"),
            Path::new("/home/me/.local/share/fvm/ssh/known_hosts"),
        );
        assert!(text.starts_with("Host lab.fvm\n"), "{text}");
        assert!(text.contains("    User root\n"));
        assert!(text.contains("    ProxyCommand \"/home/me/.local/bin/fvm\" connect lab 22\n"));
        assert!(text.contains("    StrictHostKeyChecking accept-new\n"));
    }
}
