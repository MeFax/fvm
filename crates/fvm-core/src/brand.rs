//! Every user-visible name in one place.
//!
//! The product name is not final. Nothing outside this module may spell out
//! "fvm" in a path, an environment variable, a service name or a kernel
//! parameter; use these constants instead, so a rename touches one file.

/// Product name and CLI binary name.
pub const NAME: &str = "fvm";

/// Daemon binary name.
pub const DAEMON_NAME: &str = "fvmd";

/// Guest agent binary name.
pub const AGENT_NAME: &str = "fvm-agent";

/// Prefix of external command programs: `fvm foo` runs `fvm-foo` from `PATH`.
pub const PLUGIN_PREFIX: &str = "fvm-";

/// Prefix of the environment variables fvm reads, e.g. `FVM_HOME`.
pub const ENV_PREFIX: &str = "FVM";

/// Prefix of the kernel command line parameters the agent reads, e.g. `fvm.root=`.
pub const CMDLINE_PREFIX: &str = "fvm.";

/// Image label that asks fvm to boot the image a certain way:
/// `LABEL fvm.init=systemd` makes every VM of it a `--systemd` one.
pub const INIT_LABEL: &str = "fvm.init";

/// GitHub repository whose releases `fvm update` installs.
pub const REPOSITORY: &str = "MeFax/fvm";

/// Returns the name of an fvm environment variable, e.g. `env_var("HOME")` is `FVM_HOME`.
pub fn env_var(suffix: &str) -> String {
    format!("{ENV_PREFIX}_{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_var_uses_the_prefix() {
        assert_eq!(env_var("HOME"), "FVM_HOME");
    }
}
