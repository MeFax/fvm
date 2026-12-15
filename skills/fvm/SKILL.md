---
name: fvm
description: Run untrusted code, tests, builds or analysis inside a throwaway, hardware-isolated Linux VM with the fvm CLI. Use when a task needs a clean machine, root, a different distro, network isolation, or must not touch the host.
---

# fvm

fvm boots a real KVM virtual machine per run. Use it instead of running risky
or system-changing commands on the host.

## Rules

- Always pass `--json` when you will read the output; field names are stable.
- Label every VM you create, and remove by label when done:
  `--label owner=<your-session-id>`, then `fvm rm -f --label owner=<id>`.
- Use `--net none` for anything you do not trust; it has no network device.
- Exit codes: the guest command's own code; `127` command not found;
  `126` not executable; `125` fvm itself failed (read stderr).
- Never prompt for input: fvm does not ask questions without a terminal.
- Commands run as root; add `-u NAME` (or `-u UID:GID`) to `run`, `exec`
  or `shell` to run as an account that exists in the VM.

## One-shot: run and discard

```sh
fvm run --net none alpine -- sh -c 'uname -a'
fvm run debian:13 -- sh -c 'apt-get update && apt-get install -y jq && jq --version'
```

The VM is removed when the command exits, even if you are killed.

## A VM to work in

```sh
fvm run -d --name work --label owner=$SESSION ubuntu:24.04
fvm cp ./project work:/root            # copy in (directories too)
fvm exec work -- sh -c 'cd /root/project && make test'
fvm cp work:/root/project/out ./out    # copy out
fvm diff --json work                   # what changed vs. the image
fvm rm -f work
```

## Analyzing a suspicious program

```sh
fvm run -d --name sample --net none --label owner=$SESSION alpine
fvm cp ./sample.bin sample:/tmp
fvm exec sample -- /tmp/sample.bin
fvm diff --json sample                 # files it added, changed or deleted
fvm rm -f sample
```

Use `--capture traffic.pcap` with a network mode to record its traffic, or
`fvm net capture -o traffic.pcap sample` on a running VM.

## Keeping state

```sh
fvm run -d --name work --ttl 2h -v "$PWD":/src:ro --label owner=$SESSION ubuntu:24.04
fvm snapshot work clean                # the disk, now
fvm restore work clean                 # back to it (stopped VM)
fvm fork work work2 --start            # an independent copy
```

## Images

Any OCI image works: `alpine`, `debian:13`, `ubuntu:24.04`,
`kalilinux/kali-rolling`, `ghcr.io/owner/image:tag`. Missing images are
pulled on first use; `fvm images --json` lists local ones and
`fvm search --json WORDS` finds more. `fvm build -t NAME DIR` turns a
Dockerfile into an image, in a VM.

For a long-lived server where services must start by themselves (nginx,
databases, Docker), use `ubuntu-server`: it boots systemd, so `systemctl`
works. `--systemd` does the same for any image that has systemd. Wait for
`fvm exec NAME -- systemctl is-system-running --wait` before relying on
services.

`--nested` gives the VM `/dev/kvm` (VT-x or AMD-V), for Android emulators,
QEMU or Waydroid inside it; the guest kernel also has binder
(`mount -t binder binder /dev/binderfs`). `fvm doctor --json` reports
whether the host allows it (the `nested` check).

## When something fails

Run `fvm doctor --json`; every failed check carries a `fix`.
