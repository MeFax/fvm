//! `fvm build`: an image from a Dockerfile, built in a VM; `fvm push`: an
//! image to a registry.
//!
//! The build boots the `FROM` image as a throwaway VM, runs each step in it
//! through the agent, then has the agent export the root file system's
//! changes as one layer. The result is the base image plus that layer, a
//! regular OCI image: `fvm run` boots it, `fvm push` publishes it, and any
//! container tool can pull it.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use fvm_core::agent::capability;
use fvm_core::paths::Paths;
use fvm_image::{ConfigChanges, ImageStore, RegistryAuth};
use fvm_proto::agent::v1::ExportChangesRequest;
use fvm_proto::daemon::v1::{self as api, CreateVmRequest, StopVmRequest, VmRef};

use crate::cli::{BuildArgs, PushArgs};
use crate::client::{self, Agent};
use crate::commands::{connect, images};
use crate::dockerfile::{self, Instruction};
use crate::error::CliError;
use crate::output;
use crate::session::{self, ExecOptions, GuestExit};

/// Writable disk of the build VM: room for package installs.
const BUILD_DISK: u64 = 32 << 30;

pub(crate) async fn build(args: BuildArgs, json: bool) -> Result<ExitCode, CliError> {
    let context = std::fs::canonicalize(&args.context)?;
    let file = args
        .file
        .clone()
        .unwrap_or_else(|| context.join("Dockerfile"));
    let text = std::fs::read_to_string(&file)
        .map_err(|err| CliError::InvalidArgs(format!("cannot read {}: {err}", file.display())))?;
    let steps = dockerfile::parse(&text)
        .map_err(|err| CliError::InvalidArgs(format!("{}: {err}", file.display())))?;

    // ARGs before FROM may parameterize it.
    let mut args_vars: HashMap<String, String> = HashMap::new();
    let build_args = parse_build_args(&args.build_args)?;
    let mut base_name = String::new();
    for (_, step) in &steps {
        match step {
            Instruction::Arg(name, default) => {
                if let Some(value) = build_args.get(name).cloned().or_else(|| default.clone()) {
                    args_vars.insert(name.clone(), value);
                }
            }
            Instruction::From(image) => {
                base_name = crate::sources::resolve(&dockerfile::substitute(image, &args_vars))?;
                break;
            }
            _ => {}
        }
    }

    let store = ImageStore::new(&Paths::discover()?);
    let progress = images::progress_printer(!json);
    let base = store.base(&base_name, &progress).await?;

    let mut daemon = connect().await?;
    let spec = api::VmSpec {
        image: base.reference.clone(),
        cpus: args.cpus,
        memory_bytes: args.mem.bytes(),
        network: match fvm_core::network::NetworkMode::from(args.net) {
            fvm_core::network::NetworkMode::None => api::NetworkMode::None,
            fvm_core::network::NetworkMode::Open => api::NetworkMode::Open,
            fvm_core::network::NetworkMode::Nat => api::NetworkMode::Nat,
            fvm_core::network::NetworkMode::Bridge => api::NetworkMode::Bridge,
        }
        .into(),
        ephemeral: true,
        disk_bytes: BUILD_DISK,
        ..Default::default()
    };
    let vm = daemon
        .create_vm(CreateVmRequest { spec: Some(spec) })
        .await
        .map_err(CliError::daemon("create the build VM"))?
        .into_inner();
    // The daemon removes the VM if this process dies mid-build.
    let hold = daemon
        .hold(VmRef { vm: vm.id.clone() })
        .await
        .map_err(CliError::daemon("hold the build VM"))?;
    let vm = daemon
        .start_vm(VmRef { vm: vm.id.clone() })
        .await
        .map_err(CliError::daemon("start the build VM"))?
        .into_inner();
    let outcome = async {
        let mut agent = client::agent(&vm).await?;
        session::require_capability(&mut agent, capability::EXPORT).await?;
        let changes = run_steps(
            &mut agent,
            &steps,
            &context,
            &base,
            args_vars,
            &build_args,
            json,
        )
        .await?;
        let layer = std::env::temp_dir().join(format!("fvm-build-{}.tar", std::process::id()));
        export(&mut agent, &layer).await?;
        let built = store
            .commit(&args.tag, &base, &layer, &changes, &progress)
            .await;
        let _ = std::fs::remove_file(&layer);
        Ok::<_, CliError>(built?)
    }
    .await;
    let _ = daemon
        .stop_vm(StopVmRequest {
            vm: vm.id.clone(),
            force: false,
        })
        .await;
    drop(hold);
    let image = outcome?;
    if json {
        output::json(&serde_json::json!({
            "name": image.name,
            "reference": image.reference,
            "digest": image.digest,
            "size_bytes": image.size_bytes,
        }))?;
    } else {
        eprintln!(
            "Built {} ({})",
            image.reference.as_deref().unwrap_or(&image.name),
            image.digest.as_deref().unwrap_or("")
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// Runs the steps after `FROM`; returns what they set in the config.
async fn run_steps(
    agent: &mut Agent,
    steps: &[(usize, Instruction)],
    context: &Path,
    base: &fvm_image::BaseImage,
    mut args_vars: HashMap<String, String>,
    build_args: &HashMap<String, String>,
    quiet: bool,
) -> Result<ConfigChanges, CliError> {
    let mut env: Vec<(String, String)> = base
        .env()
        .into_iter()
        .filter_map(|pair| {
            pair.split_once('=')
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
        })
        .collect();
    let mut workdir = base.workdir().unwrap_or_else(|| "/".to_owned());
    let mut user = base.user();
    let mut changes = ConfigChanges {
        labels: BTreeMap::new(),
        ..ConfigChanges::default()
    };
    let mut history = Vec::new();
    let after_from = steps
        .iter()
        .position(|(_, step)| matches!(step, Instruction::From(_)))
        .map_or(0, |at| at + 1);
    let total = steps.len() - after_from;
    for (number, (line, step)) in steps[after_from..].iter().enumerate() {
        let vars: HashMap<String, String> = args_vars
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .chain(env.iter().cloned())
            .collect();
        let sub = |text: &str| dockerfile::substitute(text, &vars);
        if !quiet {
            eprintln!(
                "Step {}/{total} (line {line}): {}",
                number + 1,
                describe(step)
            );
        }
        match step {
            Instruction::Run(command) => {
                let mut run_env: HashMap<String, String> = args_vars.clone();
                run_env.extend(env.iter().cloned());
                let options = ExecOptions {
                    argv: command.argv(),
                    env: run_env,
                    cwd: Some(workdir.clone()),
                    user: user.clone(),
                    tty: false,
                };
                match session::exec(agent, options).await? {
                    GuestExit::Code(0) => {}
                    other => {
                        return Err(CliError::InvalidArgs(format!(
                            "step {} (line {line}) failed: {other:?}",
                            number + 1
                        )));
                    }
                }
                history.push(describe(step));
            }
            Instruction::Copy {
                sources,
                dest,
                chown,
            } => {
                let dest = absolute(&workdir, &sub(dest));
                copy(agent, context, sources, &dest).await?;
                if let Some(owner) = chown {
                    check(
                        agent,
                        vec!["chown".into(), "-R".into(), sub(owner), dest.clone()],
                    )
                    .await?;
                }
            }
            Instruction::Env(pairs) => {
                for (key, value) in pairs {
                    let value = sub(value);
                    env.retain(|(existing, _)| existing != key);
                    env.push((key.clone(), value));
                }
            }
            Instruction::Arg(name, default) => {
                if let Some(value) = build_args.get(name).cloned().or_else(|| default.clone()) {
                    args_vars.insert(name.clone(), value);
                }
            }
            Instruction::Workdir(dir) => {
                workdir = absolute(&workdir, &sub(dir));
                check(agent, vec!["mkdir".into(), "-p".into(), workdir.clone()]).await?;
            }
            Instruction::User(name) => user = Some(sub(name)),
            Instruction::Label(pairs) => {
                for (key, value) in pairs {
                    changes.labels.insert(sub(key), sub(value));
                }
            }
            Instruction::Expose(ports) => {
                changes.exposed_ports.extend(ports.iter().map(|p| sub(p)))
            }
            Instruction::Cmd(command) => changes.cmd = Some(command.argv()),
            Instruction::Entrypoint(command) => changes.entrypoint = Some(command.argv()),
            Instruction::Skipped(keyword) => {
                if !quiet {
                    eprintln!("  {keyword} means nothing to a VM; skipped");
                }
            }
            Instruction::From(_) => {}
        }
    }
    changes.env = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    changes.workdir = Some(workdir);
    changes.user = user;
    changes.created_by = if history.is_empty() {
        "fvm build".to_owned()
    } else {
        format!("fvm build: {}", history.join(" && "))
    };
    Ok(changes)
}

/// `COPY` with Docker's meaning: a directory's contents, not the directory
/// itself, land in the destination.
async fn copy(
    agent: &mut Agent,
    context: &Path,
    sources: &[String],
    dest: &str,
) -> Result<(), CliError> {
    let into_dir = sources.len() > 1 || dest.ends_with('/');
    for source in sources {
        let path = inside_context(context, source)?;
        if path.is_dir() {
            let target = format!("{}/", dest.trim_end_matches('/'));
            check(agent, vec!["mkdir".into(), "-p".into(), target.clone()]).await?;
            for entry in std::fs::read_dir(&path)? {
                crate::commands::cp::upload(agent, entry?.path(), target.clone()).await?;
            }
        } else {
            let target = if into_dir {
                format!("{}/", dest.trim_end_matches('/'))
            } else {
                dest.to_owned()
            };
            if into_dir {
                check(agent, vec!["mkdir".into(), "-p".into(), target.clone()]).await?;
            }
            crate::commands::cp::upload(agent, path, target).await?;
        }
    }
    Ok(())
}

/// `source` under `context`; refuses anything outside it.
fn inside_context(context: &Path, source: &str) -> Result<PathBuf, CliError> {
    let path = std::fs::canonicalize(context.join(source))
        .map_err(|err| CliError::InvalidArgs(format!("COPY {source}: {err}")))?;
    if !path.starts_with(context) {
        return Err(CliError::InvalidArgs(format!(
            "COPY {source}: outside the build context"
        )));
    }
    Ok(path)
}

/// Runs a helper command in the build VM as root; fails the build if it
/// fails.
async fn check(agent: &mut Agent, argv: Vec<String>) -> Result<(), CliError> {
    let what = argv.join(" ");
    match session::exec(
        agent,
        ExecOptions {
            argv,
            ..ExecOptions::default()
        },
    )
    .await?
    {
        GuestExit::Code(0) => Ok(()),
        other => Err(CliError::InvalidArgs(format!("`{what}` failed: {other:?}"))),
    }
}

/// Saves the VM's changes as a layer archive at `to`.
async fn export(agent: &mut Agent, to: &Path) -> Result<(), CliError> {
    let mut stream = agent
        .export_changes(ExportChangesRequest {})
        .await
        .map_err(CliError::agent("export the changes"))?
        .into_inner();
    let mut file = std::io::BufWriter::new(std::fs::File::create(to)?);
    while let Some(chunk) = stream
        .message()
        .await
        .map_err(CliError::agent("export the changes"))?
    {
        file.write_all(&chunk.data)?;
    }
    file.flush()?;
    Ok(())
}

fn absolute(workdir: &str, path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{path}", workdir.trim_end_matches('/'))
    }
}

/// A step as the Dockerfile would spell it.
fn describe(step: &Instruction) -> String {
    let command = |command: &dockerfile::Command| match command {
        dockerfile::Command::Shell(line) => line.clone(),
        dockerfile::Command::Exec(argv) => format!("{argv:?}"),
    };
    let pairs = |pairs: &[(String, String)]| {
        pairs
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    match step {
        Instruction::From(image) => format!("FROM {image}"),
        Instruction::Run(run) => format!("RUN {}", command(run)),
        Instruction::Copy { sources, dest, .. } => format!("COPY {} {dest}", sources.join(" ")),
        Instruction::Env(env) => format!("ENV {}", pairs(env)),
        Instruction::Arg(name, _) => format!("ARG {name}"),
        Instruction::Workdir(dir) => format!("WORKDIR {dir}"),
        Instruction::User(user) => format!("USER {user}"),
        Instruction::Label(labels) => format!("LABEL {}", pairs(labels)),
        Instruction::Expose(ports) => format!("EXPOSE {}", ports.join(" ")),
        Instruction::Cmd(cmd) => format!("CMD {}", command(cmd)),
        Instruction::Entrypoint(entry) => format!("ENTRYPOINT {}", command(entry)),
        Instruction::Skipped(keyword) => keyword.clone(),
    }
}

fn parse_build_args(args: &[String]) -> Result<HashMap<String, String>, CliError> {
    args.iter()
        .map(|arg| match arg.split_once('=') {
            Some((key, value)) => Ok((key.to_owned(), value.to_owned())),
            None => std::env::var(arg)
                .map(|value| (arg.clone(), value))
                .map_err(|_| CliError::InvalidArgs(format!("--build-arg {arg}: use KEY=VALUE"))),
        })
        .collect()
}

pub(crate) async fn push(args: PushArgs, json: bool) -> Result<ExitCode, CliError> {
    let store = ImageStore::new(&Paths::discover()?);
    let target = match &args.target {
        Some(target) => ImageStore::normalize(target),
        None => ImageStore::normalize(&args.image),
    }
    .ok_or_else(|| CliError::InvalidArgs("invalid target reference".to_owned()))?;
    let auth = registry_auth(&target);
    if !json {
        eprintln!("Pushing {} to {target}", args.image);
    }
    let digest = store.push(&args.image, &target, &auth).await?;
    if json {
        output::json(&serde_json::json!({ "reference": target, "digest": digest }))?;
    } else {
        println!("{target}@{digest}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Credentials for the registry of `reference`: `FVM_REGISTRY_USER` and
/// `FVM_REGISTRY_PASSWORD`, else what `docker login` stored in
/// `~/.docker/config.json`, else none.
fn registry_auth(reference: &str) -> RegistryAuth {
    let user = std::env::var(fvm_core::brand::env_var("REGISTRY_USER")).ok();
    let password = std::env::var(fvm_core::brand::env_var("REGISTRY_PASSWORD")).ok();
    if let (Some(user), Some(password)) = (user, password) {
        return RegistryAuth::Basic(user, password);
    }
    let registry = reference.split('/').next().unwrap_or("docker.io");
    let keys: Vec<String> = if registry == "docker.io" {
        vec![
            "https://index.docker.io/v1/".into(),
            "docker.io".into(),
            "index.docker.io".into(),
        ]
    } else {
        vec![registry.to_owned(), format!("https://{registry}")]
    };
    let stored = std::env::home_dir()
        .map(|home| home.join(".docker").join("config.json"))
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let encoded = stored.as_ref().and_then(|config| {
        keys.iter()
            .find_map(|key| config["auths"][key]["auth"].as_str().map(str::to_owned))
    });
    encoded
        .and_then(|encoded| decode_base64(&encoded))
        .and_then(|pair| {
            pair.split_once(':')
                .map(|(user, password)| RegistryAuth::Basic(user.to_owned(), password.to_owned()))
        })
        .unwrap_or(RegistryAuth::Anonymous)
}

/// Standard base64, as `docker login` writes credentials.
fn decode_base64(text: &str) -> Option<String> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits: u32 = 0;
    let mut count = 0;
    let mut out = Vec::new();
    for byte in text.bytes().filter(|byte| *byte != b'=') {
        let value = ALPHABET.iter().position(|c| *c == byte)? as u32;
        bits = (bits << 6) | value;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_docker_credentials() {
        assert_eq!(decode_base64("dXNlcjpwYXNz").as_deref(), Some("user:pass"));
        assert_eq!(decode_base64("YTpi").as_deref(), Some("a:b"));
        assert_eq!(decode_base64("!!").as_deref(), None);
    }

    #[test]
    fn copies_stay_inside_the_context() {
        let dir = std::env::temp_dir().join(format!("fvm-build-ctx-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ctx")).expect("dir");
        std::fs::write(dir.join("ctx/file"), b"x").expect("file");
        std::fs::write(dir.join("secret"), b"x").expect("secret");
        let context = std::fs::canonicalize(dir.join("ctx")).expect("canon");
        assert!(inside_context(&context, "file").is_ok());
        assert!(inside_context(&context, "../secret").is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn relative_paths_follow_the_workdir() {
        assert_eq!(absolute("/opt", "tools"), "/opt/tools");
        assert_eq!(absolute("/", "tools"), "/tools");
        assert_eq!(absolute("/opt", "/etc"), "/etc");
    }
}
