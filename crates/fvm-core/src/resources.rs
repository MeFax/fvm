//! Resource quantities given on the command line.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

const KIB: u64 = 1024;
const MIB: u64 = KIB * 1024;
const GIB: u64 = MIB * 1024;
const TIB: u64 = GIB * 1024;

/// An amount of memory or disk, stored in bytes.
///
/// Parsed from strings such as `512M`, `2G`, `1.5G` or `2GiB`. A bare number
/// means mebibytes, as it does for QEMU's `-m`. All units are binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize(u64);

/// A string that is not a valid size.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid size `{0}`: expected a number with an optional unit, e.g. 512M or 2G")]
pub struct InvalidSize(String);

impl ByteSize {
    /// Creates a size from bytes.
    pub const fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    /// Creates a size from mebibytes.
    pub const fn from_mib(mib: u64) -> Self {
        Self(mib * MIB)
    }

    /// The size in bytes.
    pub const fn bytes(self) -> u64 {
        self.0
    }

    /// The size in whole mebibytes, rounded down.
    pub const fn mib(self) -> u64 {
        self.0 / MIB
    }

    /// An approximate, human-friendly form such as `47.1M`. `Display` is
    /// exact (it round-trips through parsing); this is for reading.
    pub fn human(self) -> String {
        #[allow(clippy::cast_precision_loss)]
        let bytes = self.0 as f64;
        for (unit, size) in [("T", TIB), ("G", GIB), ("M", MIB), ("K", KIB)] {
            #[allow(clippy::cast_precision_loss)]
            let size = size as f64;
            if bytes >= size {
                let value = bytes / size;
                return if value >= 100.0 {
                    format!("{value:.0}{unit}")
                } else {
                    format!("{value:.1}{unit}")
                };
            }
        }
        format!("{}B", self.0)
    }
}

impl FromStr for ByteSize {
    type Err = InvalidSize;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidSize(input.to_owned());
        let trimmed = input.trim();
        let split = trimmed
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(trimmed.len());
        let (number, unit) = trimmed.split_at(split);
        let multiplier = match unit.trim().to_ascii_uppercase().as_str() {
            "" | "M" | "MB" | "MIB" => MIB,
            "B" => 1,
            "K" | "KB" | "KIB" => KIB,
            "G" | "GB" | "GIB" => GIB,
            "T" | "TB" | "TIB" => TIB,
            _ => return Err(invalid()),
        };
        let value: f64 = number.parse().map_err(|_| invalid())?;
        if !value.is_finite() || value <= 0.0 {
            return Err(invalid());
        }
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let bytes = (value * multiplier as f64).round() as u64;
        Ok(Self(bytes))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (value, unit) = match self.0 {
            b if b >= TIB && b % TIB == 0 => (b / TIB, "T"),
            b if b >= GIB && b % GIB == 0 => (b / GIB, "G"),
            b if b >= MIB && b % MIB == 0 => (b / MIB, "M"),
            b if b >= KIB && b % KIB == 0 => (b / KIB, "K"),
            b => (b, "B"),
        };
        write!(f, "{value}{unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_forms() {
        let cases = [
            ("512M", 512 * MIB),
            ("512", 512 * MIB),
            ("2G", 2 * GIB),
            ("2gib", 2 * GIB),
            ("1.5G", GIB + GIB / 2),
            ("64K", 64 * KIB),
            ("4096B", 4096),
        ];
        for (input, bytes) in cases {
            assert_eq!(
                input.parse::<ByteSize>().map(ByteSize::bytes),
                Ok(bytes),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_garbage() {
        for input in ["", "G", "-1G", "0", "12X", "1..2G"] {
            assert!(input.parse::<ByteSize>().is_err(), "{input}");
        }
    }

    #[test]
    fn human_form_is_short() {
        assert_eq!(ByteSize::from_bytes(49_409_288).human(), "47.1M");
        assert_eq!(ByteSize::from_bytes(230 * GIB).human(), "230G");
        assert_eq!(ByteSize::from_bytes(512).human(), "512B");
    }

    #[test]
    fn displays_in_the_largest_exact_unit() {
        assert_eq!(ByteSize::from_mib(2048).to_string(), "2G");
        assert_eq!(ByteSize::from_mib(1536).to_string(), "1536M");
    }
}
