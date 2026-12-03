# 0004: Snapshot and restore with copy-on-write memory

- Status: accepted; templates implemented 2026-12-03 (see "Templates")
- Date: 2026-12-02

## Context

The plan uses snapshots for three things: instant start from a pre-booted
template, `fvm snapshot`/`restore` for analysis work, and `fvm fork`. A cold
boot already reaches the agent in about 80 ms, so a restore only pays off if
it is faster than that.

## Measurements

Same host as [0002](0002-phase0-results.md); Alpine image, 2 vCPUs, agent
idle at snapshot time. "Ready" means the hybrid vsock handshake to the agent
succeeds.

| Step | 512 MB guest | 2 GB guest |
|---|---|---|
| Cold boot to ready | 78 ms | 80 ms |
| `vm.pause` | 8 ms | 7 ms |
| `vm.snapshot` (writes all guest memory) | 101 ms, 513 MB | 418 ms, 2.1 GB |

Restore of the 2 GB snapshot, three runs per mode:

| `memory_restore_mode` | Restore to ready | VMM resident memory | Rootless |
|---|---|---|---|
| `copy` (default) | 360-711 ms | 2054 MB | yes |
| `copyonwrite` | 34-44 ms | 20-22 MB | yes |
| `ondemand` | fails: `userfaultfd` returns EPERM | - | no |

The agent's vsock listener survives restore; the host connects immediately.

## Decision

- Restore with `memory_restore_mode=copyonwrite,resume=true`. The memory file
  is mapped privately, pages load on first touch, and VMs restored from the
  same snapshot share unchanged pages through the page cache. This is what
  makes templates and `fvm fork` cheap.
- Do not use `ondemand`: it needs `userfaultfd`, which unprivileged users
  cannot open on default distribution settings.
- Snapshots are as large as guest memory. Keep templates small (guest memory
  can grow with hotplug or balloon after restore) and store them on the same
  file system as the VM state so they stay in the page cache.

## Follow-ups

- Identity after restore (`Reidentify` in the agent API): new hostname,
  machine-id, RNG reseed, clock correction. Clones must not share them.
- Snapshot with a vhost-user network device attached is untested; the
  restore path may need to start passt first and reconnect.
- Snapshots are tied to the Cloud Hypervisor version that wrote them;
  templates must be rebuilt when the pinned VMM changes.

## Templates (2026-12-03)

Implemented as templates that VMs start from, in `crates/fvm-daemon/src/templates.rs`:

- The first cold boot of a kind of VM (image disk, CPUs, memory, network
  device or none, blank disk size; plus the kernel, initramfs and VMM
  binaries) makes its template in the background: a hidden VM boots, its
  agent answers, 200 ms pass, then `vm.pause` and `vm.snapshot`. Runs of zero
  pages in `memory-ranges` are punched out (memory that is not shared is
  written whole), so a template takes about 80 MB on disk.
- Later VMs of that kind restore it with `copyonwrite`: the driver writes a
  per-VM `config.json` with the VM's disks, passt socket, vsock socket and
  console log, and links `state.json` and `memory-ranges`. A detached VM's
  blank disk is replaced by the template's copy, which matches the
  snapshot's page cache and journal.
- The vhost-user question from the follow-ups: restoring `copyonwrite` with
  passt attached works. A fresh passt takes the restored VMM, the guest
  answers TCP through it, and the template's memory file stays unchanged
  (same SHA-256 after a restored guest ran and used the network).
- Identity: the agent's new `Restored` call sets the clock from the host,
  credits 64 random bytes from the host and forces a CRNG reseed
  (`RNDADDENTROPY`, `RNDRESEEDCRNG`), renames the host in the kernel,
  `/etc/hostname` and `/etc/hosts`, makes a new machine id and announces the
  guest to the new passt. Six VMs restored at once from one template drew
  six different random sequences.
- Not from templates: shared folders (virtiofsd is not in the snapshot),
  bridged VMs (their TAP device is claimed per VM), forks, and any boot of a
  disk that has booted before. A template that fails to restore is deleted,
  the VM boots, and a new template is made.
- Measured (WSL2, nested KVM, medians of 31): agent ready 36 ms instead of
  115 ms with `--net none`, 49 ms instead of 194 ms with `nat`.
- Windows: Hyper-V has saved states, but making and restoring them goes
  through the elevated broker; not done yet.
