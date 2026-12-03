//! Parts of the host-agent contract that live outside the protobuf schema.

/// Agent protocol version.
///
/// Bump it whenever the meaning of an existing message or field changes.
/// Additive changes (new optional fields, new RPCs) do not need a bump.
pub const PROTOCOL_VERSION: u32 = 1;

/// vsock port the agent listens on inside the guest.
pub const VSOCK_PORT: u32 = 1024;

/// Feature names the agent reports in `HelloResponse.capabilities`.
pub mod capability {
    /// `Exec` can allocate a pseudo-terminal.
    pub const EXEC_TTY: &str = "exec.tty";
    /// `Exec` accepts signals for the running process.
    pub const EXEC_SIGNAL: &str = "exec.signal";
    /// The root file system is an overlay whose upper layer can be diffed.
    pub const ROOT_OVERLAY: &str = "root.overlay";
    /// `CopyIn` and `CopyOut` are available.
    pub const FILES_COPY: &str = "files.copy";
    /// `Exec` runs as the account named in `ExecStart.user`.
    pub const EXEC_USER: &str = "exec.user";
    /// `EnsureAccount` creates personal accounts.
    pub const ACCOUNT_ENSURE: &str = "account.ensure";
    /// `Activity` reports sessions and load.
    pub const ACTIVITY: &str = "activity";
    /// `Tunnel` relays TCP connections to guest ports.
    pub const TUNNEL: &str = "tunnel";
    /// `Mount` mounts shared folders.
    pub const MOUNT: &str = "mount";
    /// `Freeze` freezes and thaws the writable file system.
    pub const FREEZE: &str = "freeze";
    /// `Capture` streams the guest's network frames.
    pub const CAPTURE: &str = "capture";
    /// `ExportChanges` streams the root file system's changes as a layer.
    pub const EXPORT: &str = "export";
    /// `Restored` gives a VM restored from a template its own identity.
    pub const RESTORED: &str = "restored";
}

/// vsock port where the agent takes the host's network frames when the VM
/// has no network device of its own (Hyper-V): it bridges them to a TAP
/// device. Frames are a 16-bit little-endian length followed by the frame.
pub const NET_VSOCK_PORT: u32 = 1025;
