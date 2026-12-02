//! Builds a disk from a tar archive, or an empty one, to check the writer
//! against e2fsprogs:
//!
//! ```text
//! cargo run -p fvm-disk --example mkdisk -- tar root.tar out.img [--vhd]
//! cargo run -p fvm-disk --example mkdisk -- blank 8G out.img [--vhd]
//! e2fsck -fn out.img
//! ```

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use fvm_disk::ext4::{self, ArchiveSize, Options};
use fvm_disk::vhd::DynamicVhd;
use fvm_disk::{RawFile, Sink};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [mode, input, output, rest @ ..] = args.as_slice() else {
        return Err("usage: mkdisk tar|blank INPUT OUTPUT [--vhd]".into());
    };
    let options = Options::new(if mode == "tar" { "fvm-root" } else { "fvm-rw" });
    let report = if rest.iter().any(|arg| arg == "--vhd") {
        let max = match mode.as_str() {
            "tar" => std::fs::metadata(input)?.len() * 2 + (1 << 30),
            _ => parse_size(input)?,
        };
        let mut sink = DynamicVhd::create(Path::new(output), max)?;
        let report = build(mode, input, &mut sink, &options)?;
        sink.finish(report.bytes)?;
        report
    } else {
        let mut sink = RawFile::create(Path::new(output))?;
        let report = build(mode, input, &mut sink, &options)?;
        sink.finish(report.bytes)?;
        report
    };
    println!("{report:?}");
    Ok(())
}

fn build(
    mode: &str,
    input: &str,
    sink: &mut impl Sink,
    options: &Options,
) -> Result<ext4::Report, Box<dyn std::error::Error>> {
    Ok(match mode {
        "tar" => {
            let bytes = std::fs::metadata(input)?.len();
            let entries = tar::Archive::new(BufReader::new(File::open(input)?))
                .entries()?
                .count() as u64;
            let size = ArchiveSize { bytes, entries };
            ext4::from_tar(BufReader::new(File::open(input)?), size, sink, options)?
        }
        _ => ext4::blank(parse_size(input)?, sink, options)?,
    })
}

fn parse_size(text: &str) -> Result<u64, String> {
    let digits = text.trim_end_matches(char::is_alphabetic);
    let number: u64 = digits.parse().map_err(|_| format!("bad size {text}"))?;
    let shift = match &text[digits.len()..] {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        unit => return Err(format!("bad unit {unit}")),
    };
    Ok(number << shift)
}
