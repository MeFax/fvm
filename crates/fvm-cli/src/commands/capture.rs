//! `fvm net capture`: a running VM's traffic as a pcap file.

use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use fvm_proto::daemon::v1::VmRef;
use serde::Serialize;

use crate::cli::CaptureArgs;
use crate::commands::connect;
use crate::error::CliError;
use crate::output;

/// pcap with nanosecond timestamps, which Wireshark and tcpdump read.
const PCAP_MAGIC_NANOS: u32 = 0xA1B2_3C4D;
/// Ethernet frames.
const LINKTYPE_ETHERNET: u32 = 1;
const SNAPLEN: u32 = 65_535;

#[derive(Serialize)]
struct CaptureView {
    frames: u64,
    host_side: bool,
}

pub(crate) async fn capture(args: CaptureArgs, json: bool) -> Result<ExitCode, CliError> {
    let mut daemon = connect().await?;
    let mut frames = daemon
        .capture_traffic(VmRef { vm: args.vm })
        .await
        .map_err(CliError::daemon("capture the traffic"))?
        .into_inner();
    let to_stdout = args.output == Path::new("-");
    let mut out: Box<dyn Write> = if to_stdout {
        Box::new(io::BufWriter::new(io::stdout()))
    } else {
        Box::new(io::BufWriter::new(std::fs::File::create(&args.output)?))
    };
    out.write_all(&header())?;
    out.flush()?;

    let deadline = async {
        match args.duration {
            Some(duration) => tokio::time::sleep(duration.to_std()).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut view = CaptureView {
        frames: 0,
        host_side: true,
    };
    let mut told = false;
    loop {
        if args.count.is_some_and(|count| view.frames >= count) {
            break;
        }
        let frame = tokio::select! {
            frame = frames.message() => frame,
            _ = tokio::signal::ctrl_c() => break,
            () = &mut deadline => break,
        };
        let Some(frame) = frame.map_err(CliError::daemon("capture the traffic"))? else {
            break; // The VM stopped.
        };
        view.host_side = frame.host_side;
        if !told && !json && !to_stdout {
            told = true;
            eprintln!(
                "capturing {}; Ctrl-C stops",
                if frame.host_side {
                    "on the host, where the guest cannot interfere"
                } else {
                    "inside the guest (its root could interfere; `fvm run --capture` records on the host)"
                }
            );
        }
        out.write_all(&record(&frame.data, frame.unix_nanos))?;
        out.flush()?;
        view.frames += 1;
    }
    out.flush()?;
    if json {
        output::json(&view)?;
    } else if !to_stdout {
        eprintln!(
            "{} frames written to {}",
            view.frames,
            args.output.display()
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// The pcap global header.
fn header() -> [u8; 24] {
    let mut header = [0u8; 24];
    header[0..4].copy_from_slice(&PCAP_MAGIC_NANOS.to_le_bytes());
    header[4..6].copy_from_slice(&2u16.to_le_bytes());
    header[6..8].copy_from_slice(&4u16.to_le_bytes());
    header[16..20].copy_from_slice(&SNAPLEN.to_le_bytes());
    header[20..24].copy_from_slice(&LINKTYPE_ETHERNET.to_le_bytes());
    header
}

/// One packet record: timestamp, captured and original length, the frame.
fn record(frame: &[u8], unix_nanos: u64) -> Vec<u8> {
    let kept = &frame[..frame.len().min(SNAPLEN as usize)];
    let mut record = Vec::with_capacity(16 + kept.len());
    let seconds = u32::try_from(unix_nanos / 1_000_000_000).unwrap_or(u32::MAX);
    let nanos = (unix_nanos % 1_000_000_000) as u32;
    record.extend_from_slice(&seconds.to_le_bytes());
    record.extend_from_slice(&nanos.to_le_bytes());
    record.extend_from_slice(&(kept.len() as u32).to_le_bytes());
    record.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    record.extend_from_slice(kept);
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_pcap_with_nanosecond_timestamps() {
        let header = header();
        assert_eq!(&header[0..4], &[0x4D, 0x3C, 0xB2, 0xA1]);
        assert_eq!(u32::from_le_bytes(header[20..24].try_into().expect("4")), 1);
        let record = record(b"frame", 1_700_000_000_123_456_789);
        assert_eq!(
            u32::from_le_bytes(record[0..4].try_into().expect("4")),
            1_700_000_000
        );
        assert_eq!(
            u32::from_le_bytes(record[4..8].try_into().expect("4")),
            123_456_789
        );
        assert_eq!(u32::from_le_bytes(record[8..12].try_into().expect("4")), 5);
        assert_eq!(&record[16..], b"frame");
    }
}
