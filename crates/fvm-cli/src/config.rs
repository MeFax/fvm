//! Settings that apply to every command, kept in `config.json` in the data
//! directory and changed with `fvm config`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use fvm_core::paths::Paths;
use serde::{Deserialize, Serialize};

use crate::error::CliError;

const FILE: &str = "config.json";

/// Every setting. Missing keys take their defaults, so older files keep
/// working.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Config {
    /// Who `fvm shell`, and `fvm run` without a command, log in as.
    pub(crate) login: Login,
    /// Community image sources (`fvm source`): `pentest/kali-full` means
    /// `ghcr.io/someone/fvm/kali-full` when source `pentest` is
    /// `ghcr.io/someone/fvm`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) sources: BTreeMap<String, String>,
    /// Start VMs from memory snapshots of identical ones (Linux); unset is
    /// on. The daemon reads it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) templates: Option<bool>,
}

/// The account interactive shells use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Login {
    /// root, as in a container. Most images have no sudo, so this is the
    /// account that can do everything.
    #[default]
    Root,
    /// An account named after you on this machine, created on first use,
    /// with password-free sudo or doas when the image has them.
    User,
}

/// What `fvm config` can show and change.
pub(crate) const KEYS: [(&str, &str); 2] = [
    (
        "login",
        "root or user: who `fvm shell` logs in as; user is an account named after you, \
         with password-free sudo where the image has sudo or doas",
    ),
    (
        "templates",
        "on or off: start VMs from a memory snapshot of an identical VM, made after the \
         first boot (Linux); off also deletes those snapshots",
    ),
];

impl Config {
    fn path(paths: &Paths) -> PathBuf {
        paths.data_dir().join(FILE)
    }

    /// The settings, or the defaults when nothing was set.
    pub(crate) fn load(paths: &Paths) -> Result<Self, CliError> {
        match fs::read(Self::path(paths)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| {
                CliError::InvalidArgs(format!(
                    "{} is not valid: {err}; fix or delete it",
                    Self::path(paths).display()
                ))
            }),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    /// Writes the settings atomically.
    pub(crate) fn save(&self, paths: &Paths) -> Result<(), CliError> {
        let path = Self::path(paths);
        fs::create_dir_all(paths.data_dir())?;
        let staged = path.with_extension("json.partial");
        fs::write(&staged, serde_json::to_vec_pretty(self)?)?;
        fs::rename(staged, path)?;
        Ok(())
    }

    /// The value of `key` as text.
    pub(crate) fn get(&self, key: &str) -> Result<String, CliError> {
        match key {
            "login" => Ok(match self.login {
                Login::Root => "root",
                Login::User => "user",
            }
            .to_owned()),
            "templates" => Ok(if self.templates.unwrap_or(true) {
                "on"
            } else {
                "off"
            }
            .to_owned()),
            _ => Err(unknown(key)),
        }
    }

    /// Sets `key` from text.
    pub(crate) fn set(&mut self, key: &str, value: &str) -> Result<(), CliError> {
        match key {
            "login" => {
                self.login = match value {
                    "root" => Login::Root,
                    "user" => Login::User,
                    _ => {
                        return Err(CliError::InvalidArgs(format!(
                            "login is `root` or `user`, not `{value}`"
                        )));
                    }
                };
                Ok(())
            }
            "templates" => {
                self.templates = Some(match value {
                    "on" | "true" => true,
                    "off" | "false" => false,
                    _ => {
                        return Err(CliError::InvalidArgs(format!(
                            "templates is `on` or `off`, not `{value}`"
                        )));
                    }
                });
                Ok(())
            }
            _ => Err(unknown(key)),
        }
    }

    /// Puts `key` back to its default.
    pub(crate) fn unset(&mut self, key: &str) -> Result<(), CliError> {
        let defaults = Self::default();
        match key {
            "login" => self.login = defaults.login,
            "templates" => self.templates = defaults.templates,
            _ => return Err(unknown(key)),
        }
        Ok(())
    }
}

fn unknown(key: &str) -> CliError {
    let known: Vec<&str> = KEYS.iter().map(|(key, _)| *key).collect();
    CliError::InvalidArgs(format!(
        "no setting `{key}`; settings: {}",
        known.join(", ")
    ))
}

/// The account name for the person running fvm: their login name, made
/// portable (lower case, ASCII, at most 32 characters).
pub(crate) fn personal_account() -> String {
    let login = ["USER", "USERNAME", "LOGNAME"]
        .iter()
        .find_map(|var| std::env::var(var).ok().filter(|name| !name.is_empty()))
        .unwrap_or_default();
    account_name(&login)
}

fn account_name(login: &str) -> String {
    let mut name = String::new();
    for c in login.chars().flat_map(char::to_lowercase) {
        let c = match c {
            'ı' | 'i' | 'î' | 'ï' | 'í' | 'ì' => 'i',
            'ş' | 'ś' => 's',
            'ğ' => 'g',
            'ü' | 'û' | 'ú' | 'ù' => 'u',
            'ö' | 'ô' | 'ó' | 'ò' | 'ø' => 'o',
            'ç' | 'ć' => 'c',
            'â' | 'á' | 'à' | 'ä' | 'å' | 'ã' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'ñ' => 'n',
            c => c,
        };
        match c {
            'a'..='z' | '0'..='9' | '_' | '-' => name.push(c),
            // `İ` lower-cases to `i` and a combining dot: drop the dot.
            _ => {}
        }
    }
    let name = name.trim_start_matches(['-']).to_owned();
    let mut name = match name.chars().next() {
        None => return "user".to_owned(),
        Some(first) if first.is_ascii_digit() => format!("_{name}"),
        Some(_) => name,
    };
    name.truncate(32);
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_names_become_portable_account_names() {
        assert_eq!(account_name("İbrahim"), "ibrahim");
        assert_eq!(account_name("Şükrü Öztürk"), "sukruozturk");
        assert_eq!(account_name("jdoe"), "jdoe");
        assert_eq!(account_name("John.Doe"), "johndoe");
        assert_eq!(account_name("1st"), "_1st");
        assert_eq!(account_name("--x"), "x");
        assert_eq!(account_name("Ωμέγα"), "user");
        assert_eq!(account_name(""), "user");
        assert_eq!(account_name(&"a".repeat(40)).len(), 32);
    }

    #[test]
    fn settings_round_trip_and_default() {
        let mut config = Config::default();
        assert_eq!(config.get("login").expect("known"), "root");
        config.set("login", "user").expect("valid");
        assert_eq!(config.login, Login::User);
        assert!(config.set("login", "admin").is_err());
        assert!(config.set("nope", "x").is_err());
        let json = serde_json::to_string(&config).expect("serialize");
        assert_eq!(json, r#"{"login":"user"}"#);
        let back: Config = serde_json::from_str("{}").expect("defaults");
        assert_eq!(back.login, Login::Root);
        config.unset("login").expect("known");
        assert_eq!(config.login, Login::Root);
    }

    #[test]
    fn templates_are_on_until_turned_off() {
        let mut config = Config::default();
        assert_eq!(config.get("templates").expect("known"), "on");
        config.set("templates", "off").expect("valid");
        // The daemon reads this key as a JSON boolean.
        let json = serde_json::to_string(&config).expect("serialize");
        assert_eq!(json, r#"{"login":"root","templates":false}"#);
        assert!(config.set("templates", "maybe").is_err());
        config.unset("templates").expect("known");
        assert_eq!(config.get("templates").expect("known"), "on");
    }
}
