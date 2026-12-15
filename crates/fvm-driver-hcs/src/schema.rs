//! The HCS compute system document (schema 2.2) for a Linux VM booted with
//! `LinuxKernelDirect`: no firmware and no bootloader, the same direct
//! kernel boot fvm uses with Cloud Hypervisor.
//!
//! Only the fields fvm sets are modelled. Field names follow the schema
//! exactly; see hcsshim's `internal/hcs/schema2` for the full set.

use std::collections::BTreeMap;

use serde::Serialize;

/// Everything one VM document needs, already in Windows terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    /// Shown by `hcsdiag list` as the owner of the compute system.
    pub owner: String,
    /// Virtual processors.
    pub cpus: u32,
    /// Guest memory in MiB; rounded up to an even number, as HCS requires.
    pub memory_mib: u64,
    /// Uncompressed kernel (`vmlinux`).
    pub kernel: String,
    /// Initramfs carrying the agent.
    pub initrd: String,
    /// Full kernel command line.
    pub cmdline: String,
    /// SCSI disks in attach order: `/dev/sda`, `/dev/sdb`, ...
    pub disks: Vec<DiskConfig>,
    /// Named pipe COM1 is connected to.
    pub console_pipe: String,
    /// Who may bind and connect Hyper-V sockets of this VM, as SDDL.
    pub hvsock_sddl: String,
    /// Expose VT-x or AMD-V to the guest (nested virtualization).
    pub nested: bool,
}

/// One VHD or VHDX attached over SCSI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskConfig {
    /// Path of the `.vhd` or `.vhdx` file.
    pub path: String,
    /// Attach read-only.
    pub read_only: bool,
}

/// SDDL granting the local system and `user_sid` full access, and nobody
/// else: used for the VM's Hyper-V sockets.
pub fn hvsock_sddl(user_sid: &str) -> String {
    format!("D:P(A;;FA;;;SY)(A;;FA;;;{user_sid})")
}

/// The JSON document for `HcsCreateComputeSystem`.
pub fn document(config: &VmConfig) -> String {
    let attachments = config
        .disks
        .iter()
        .enumerate()
        .map(|(index, disk)| {
            (
                index.to_string(),
                Attachment {
                    kind: "VirtualDisk",
                    path: &disk.path,
                    read_only: disk.read_only,
                },
            )
        })
        .collect();
    let system = ComputeSystem {
        owner: &config.owner,
        schema_version: Version { major: 2, minor: 2 },
        // The daemon holds the only handle: if it dies, its VMs die with it,
        // like PR_SET_PDEATHSIG on Linux.
        should_terminate_on_last_handle_closed: true,
        virtual_machine: VirtualMachine {
            stop_on_reset: true,
            chipset: Chipset {
                linux_kernel_direct: LinuxKernelDirect {
                    kernel_file_path: &config.kernel,
                    init_rd_path: &config.initrd,
                    kernel_cmd_line: &config.cmdline,
                },
            },
            compute_topology: Topology {
                memory: Memory {
                    size_in_mb: config.memory_mib.div_ceil(2) * 2,
                    allow_overcommit: true,
                },
                processor: Processor {
                    count: config.cpus,
                    expose_virtualization_extensions: config.nested,
                },
            },
            devices: Devices {
                scsi: BTreeMap::from([("0".to_owned(), Scsi { attachments })]),
                hv_socket: HvSocket {
                    hv_socket_config: HvSocketConfig {
                        default_bind_security_descriptor: &config.hvsock_sddl,
                        default_connect_security_descriptor: &config.hvsock_sddl,
                    },
                },
                com_ports: BTreeMap::from([(
                    "0".to_owned(),
                    ComPort {
                        named_pipe: &config.console_pipe,
                    },
                )]),
            },
        },
    };
    serde_json::to_string(&system).expect("the document serializes")
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ComputeSystem<'a> {
    owner: &'a str,
    schema_version: Version,
    should_terminate_on_last_handle_closed: bool,
    virtual_machine: VirtualMachine<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Version {
    major: u32,
    minor: u32,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct VirtualMachine<'a> {
    stop_on_reset: bool,
    chipset: Chipset<'a>,
    compute_topology: Topology,
    devices: Devices<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Chipset<'a> {
    linux_kernel_direct: LinuxKernelDirect<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct LinuxKernelDirect<'a> {
    kernel_file_path: &'a str,
    init_rd_path: &'a str,
    kernel_cmd_line: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Topology {
    memory: Memory,
    processor: Processor,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Memory {
    #[serde(rename = "SizeInMB")]
    size_in_mb: u64,
    allow_overcommit: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Processor {
    count: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    expose_virtualization_extensions: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Devices<'a> {
    scsi: BTreeMap<String, Scsi<'a>>,
    hv_socket: HvSocket<'a>,
    com_ports: BTreeMap<String, ComPort<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Scsi<'a> {
    attachments: BTreeMap<String, Attachment<'a>>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Attachment<'a> {
    #[serde(rename = "Type")]
    kind: &'static str,
    path: &'a str,
    read_only: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct HvSocket<'a> {
    hv_socket_config: HvSocketConfig<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct HvSocketConfig<'a> {
    default_bind_security_descriptor: &'a str,
    default_connect_security_descriptor: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct ComPort<'a> {
    named_pipe: &'a str,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> VmConfig {
        VmConfig {
            owner: "fvm".into(),
            cpus: 2,
            memory_mib: 1023,
            kernel: r"C:\fvm\vmlinux".into(),
            initrd: r"C:\fvm\initramfs.cpio.zst".into(),
            cmdline: "console=ttyS0 fvm.root=/dev/sda".into(),
            disks: vec![
                DiskConfig {
                    path: r"C:\fvm\images\alpine.vhd".into(),
                    read_only: true,
                },
                DiskConfig {
                    path: r"C:\fvm\vms\x\rw.vhd".into(),
                    read_only: false,
                },
            ],
            console_pipe: r"\\.\pipe\fvm-x-console".into(),
            hvsock_sddl: hvsock_sddl("S-1-5-21-1-2-3-1001"),
            nested: false,
        }
    }

    #[test]
    fn document_matches_the_schema() {
        let value: serde_json::Value = serde_json::from_str(&document(&config())).expect("json");
        assert_eq!(value["SchemaVersion"]["Major"], 2);
        assert_eq!(value["SchemaVersion"]["Minor"], 2);
        assert_eq!(value["ShouldTerminateOnLastHandleClosed"], true);
        let vm = &value["VirtualMachine"];
        let direct = &vm["Chipset"]["LinuxKernelDirect"];
        assert_eq!(direct["KernelFilePath"], r"C:\fvm\vmlinux");
        assert_eq!(direct["InitRdPath"], r"C:\fvm\initramfs.cpio.zst");
        assert_eq!(direct["KernelCmdLine"], "console=ttyS0 fvm.root=/dev/sda");
        assert_eq!(vm["ComputeTopology"]["Processor"]["Count"], 2);
        let disks = &vm["Devices"]["Scsi"]["0"]["Attachments"];
        assert_eq!(disks["0"]["Type"], "VirtualDisk");
        assert_eq!(disks["0"]["ReadOnly"], true);
        assert_eq!(disks["1"]["Path"], r"C:\fvm\vms\x\rw.vhd");
        assert_eq!(
            vm["Devices"]["ComPorts"]["0"]["NamedPipe"],
            r"\\.\pipe\fvm-x-console"
        );
        assert_eq!(
            vm["Devices"]["HvSocket"]["HvSocketConfig"]["DefaultConnectSecurityDescriptor"],
            "D:P(A;;FA;;;SY)(A;;FA;;;S-1-5-21-1-2-3-1001)"
        );
    }

    #[test]
    fn nested_virtualization_is_asked_for_only_when_wanted() {
        let plain: serde_json::Value = serde_json::from_str(&document(&config())).expect("json");
        let processor = &plain["VirtualMachine"]["ComputeTopology"]["Processor"];
        assert!(processor.get("ExposeVirtualizationExtensions").is_none());
        let nested = VmConfig {
            nested: true,
            ..config()
        };
        let value: serde_json::Value = serde_json::from_str(&document(&nested)).expect("json");
        assert_eq!(
            value["VirtualMachine"]["ComputeTopology"]["Processor"]["ExposeVirtualizationExtensions"],
            true
        );
    }

    #[test]
    fn memory_is_rounded_up_to_an_even_size() {
        let value: serde_json::Value = serde_json::from_str(&document(&config())).expect("json");
        assert_eq!(
            value["VirtualMachine"]["ComputeTopology"]["Memory"]["SizeInMB"],
            1024
        );
    }
}
