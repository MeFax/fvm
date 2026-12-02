# 0004: Snapshot and restore with copy-on-write memory

- Status: accepted (measurement); implementation in a later phase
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
