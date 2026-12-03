//! Community image sources: short prefixes for registry paths, added with
//! `fvm source add pentest ghcr.io/someone/fvm` so that `fvm run
//! pentest/kali-full` pulls `ghcr.io/someone/fvm/kali-full`.
//!
//! A source shadows a Docker Hub account of the same name; that is the point
//! of adding it.

use std::collections::BTreeMap;

use fvm_core::paths::Paths;

use crate::config::Config;
use crate::error::CliError;

/// `name` with a configured source prefix replaced by the registry path it
/// stands for; anything else unchanged.
pub(crate) fn resolve(name: &str) -> Result<String, CliError> {
    let Ok(paths) = Paths::discover() else {
        return Ok(name.to_owned());
    };
    Ok(expand(&Config::load(&paths)?.sources, name))
}

fn expand(sources: &BTreeMap<String, String>, name: &str) -> String {
    let name = name.strip_prefix("docker://").unwrap_or(name);
    if let Some((first, rest)) = name.split_once('/')
        && let Some(prefix) = sources.get(first)
    {
        return format!("{prefix}/{rest}");
    }
    name.to_owned()
}

/// The source `reference` comes from, if any: its name and prefix.
pub(crate) fn origin(reference: &str) -> Option<(String, String)> {
    let paths = Paths::discover().ok()?;
    let sources = Config::load(&paths).ok()?.sources;
    let reference = reference.strip_prefix("docker.io/").unwrap_or(reference);
    sources.into_iter().find(|(_, prefix)| {
        reference
            .strip_prefix(prefix.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// A source name: a plain lowercase word, so it can never be mistaken for a
/// registry host (those have a `.` or `:`) or shadow `localhost`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "localhost"
        && name.len() <= 32
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// A registry path a source can stand for: `ghcr.io/someone/fvm`.
pub(crate) fn valid_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && !prefix.contains("://")
        && !prefix.ends_with('/')
        && !prefix.contains(['@', ' '])
        && fvm_image::is_valid_reference(&format!("{prefix}/probe:latest"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_expand_their_prefix_only() {
        let sources = BTreeMap::from([("pentest".to_owned(), "ghcr.io/ali/fvm".to_owned())]);
        assert_eq!(
            expand(&sources, "pentest/kali-full:2"),
            "ghcr.io/ali/fvm/kali-full:2"
        );
        assert_eq!(expand(&sources, "pentester/x"), "pentester/x");
        assert_eq!(expand(&sources, "pentest"), "pentest");
        assert_eq!(expand(&sources, "docker://pentest/x"), "ghcr.io/ali/fvm/x");
        assert_eq!(expand(&sources, "ubuntu"), "ubuntu");
    }

    #[test]
    fn names_and_prefixes_are_checked() {
        assert!(valid_name("pentest"));
        assert!(!valid_name("ghcr.io"));
        assert!(!valid_name("localhost"));
        assert!(!valid_name("Pentest"));
        assert!(valid_prefix("ghcr.io/ali/fvm"));
        assert!(valid_prefix("127.0.0.1:5000/lab"));
        assert!(!valid_prefix("https://ghcr.io/ali"));
        assert!(!valid_prefix("ghcr.io/ali/"));
    }
}
