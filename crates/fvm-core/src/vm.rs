//! VM identity.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// Length of a VM id in hex characters.
const ID_LEN: usize = 12;

/// Random, stable identifier of a VM, e.g. `3f9c2a71d0b4`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VmId(String);

impl VmId {
    /// Generates a new random id.
    pub fn generate() -> Self {
        let mut hex = uuid::Uuid::new_v4().simple().to_string();
        hex.truncate(ID_LEN);
        Self(hex)
    }

    /// The id as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A shorter prefix for display, like a short git hash.
    pub fn short(&self) -> &str {
        &self.0[..6]
    }
}

impl fmt::Display for VmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A string that is not a VM id.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid VM id `{0}`: expected {ID_LEN} lowercase hex characters")]
pub struct InvalidId(String);

impl FromStr for VmId {
    type Err = InvalidId;

    fn from_str(id: &str) -> Result<Self, Self::Err> {
        let valid = id.len() == ID_LEN
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if valid {
            Ok(Self(id.to_owned()))
        } else {
            Err(InvalidId(id.to_owned()))
        }
    }
}

/// A name that is not a valid VM name.
#[derive(Debug, Error, PartialEq, Eq)]
#[error(
    "invalid VM name `{0}`: use 1-63 lowercase letters, digits and hyphens, \
     not starting or ending with a hyphen"
)]
pub struct InvalidName(String);

/// Human-chosen VM name. It doubles as the guest hostname, so it follows
/// the rules of a DNS label.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VmName(String);

impl VmName {
    /// The default name for a VM that was not given one.
    pub fn for_id(id: &VmId) -> Self {
        Self(format!("{}-{}", crate::brand::NAME, id.short()))
    }

    /// The name as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for VmName {
    type Err = InvalidName;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        let valid_chars = name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        let valid = (1..=63).contains(&name.len())
            && valid_chars
            && !name.starts_with('-')
            && !name.ends_with('-');
        if valid {
            Ok(Self(name.to_owned()))
        } else {
            Err(InvalidName(name.to_owned()))
        }
    }
}

impl fmt::Display for VmName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_hex_and_distinct() {
        let a = VmId::generate();
        let b = VmId::generate();
        assert_eq!(a.as_str().len(), ID_LEN);
        assert!(a.as_str().bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn names_follow_dns_label_rules() {
        for ok in ["lab", "pentest-01", "a"] {
            assert!(ok.parse::<VmName>().is_ok(), "{ok}");
        }
        for bad in ["", "-lab", "lab-", "Lab", "my_lab", &"a".repeat(64)] {
            assert!(bad.parse::<VmName>().is_err(), "{bad}");
        }
    }
}
