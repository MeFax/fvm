# 0005: The daemon and persistent VMs

- Status: accepted
- Date: 2026-12-02

## Context

One-shot runs worked from the CLI alone. Persistent VMs (`run -d`, `stop`,
`start`) need something that outlives a command: the hypervisor and passt
processes, the VM state, cleanup of ephemeral VMs.

## Decisions

1. **One binary.** The daemon is `fvm daemon run`; there is no separate
   `fvmd` executable to install or keep in sync. Commands start it in the
   background on first use (own process group, log in the data directory).
2. **One daemon per user**, on a unix socket in `$XDG_RUNTIME_DIR` (mode
   0600), guarded by an `flock` so a second one refuses to start.
3. **Lifecycle only.** The daemon creates, boots, stops and removes VMs and
   hands out each running VM's agent endpoint. `exec`, `shell`, `cp` and
   `diff` talk to the agent directly; terminal bytes never pass through the
   daemon.
4. **State on disk:** `vms/<id>/vm.json`, written atomically. On start the
   daemon marks VMs that were running as stopped and deletes ephemeral ones;
   nothing survives a daemon restart silently.
5. **Processes die with the daemon.** Cloud Hypervisor and passt get
   `PR_SET_PDEATHSIG(SIGKILL)`, so a crashed daemon cannot leave unmanaged
   VMs. A graceful stop powers every VM off first.
6. **`Hold` instead of trusting the CLI.** `fvm run` keeps a server stream
   open while it uses an ephemeral VM; when the stream closes for any reason
   (including `kill -9` of the CLI), the daemon removes the VM.
7. **Writable layer:** persistent VMs get a sparse ext4 disk (`rw.ext4`,
   default 8 GB) as the overlay's upper layer, so changes survive reboots.
   One-shot runs keep it in memory: faster, and nothing to clean up.
8. **Stale daemons are replaced.** The daemon reports its executable's path
   and modification time; a client from another build replaces an idle
   daemon and warns about a busy one.

## Measured (WSL2, Alpine)

`fvm run alpine -- echo`, including starting the daemon on first use: 288 ms
end to end. Subsequent runs add a few milliseconds over the in-process
version.

## Consequences

- The CLI is unix-only for now; Windows will reach the daemon over a named
  pipe in the HCS phase.
- Locking: an index under a sync mutex (never held across awaits) and one
  async mutex per VM. Waiting for a VM to stop never holds its lock, because
  the supervisor needs it to record the exit.
