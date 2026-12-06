"""Drive fvm, fast isolated Linux VMs, from Python.

The SDK runs the ``fvm`` command and reads its ``--json`` output, the way
fvm's plugins do: no daemon protocol to track, and it keeps working across
fvm versions.

    from fvm import Fvm

    fvm = Fvm()
    with fvm.sandbox("alpine", net="none") as vm:
        result = vm.exec(["uname", "-a"])
        print(result.stdout)
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any, Dict, Iterator, List, Mapping, Optional, Sequence, Union

__all__ = ["Fvm", "Vm", "ExecResult", "FvmError"]
__version__ = "0.2.0"

# fvm's own failures exit with this, as `docker run` does; anything else is
# the guest command's exit code.
_FVM_FAILED = 125


class FvmError(Exception):
    """fvm itself failed: the message is what it printed."""

    def __init__(self, message: str, code: int) -> None:
        super().__init__(message)
        self.code = code


@dataclass
class ExecResult:
    """How a command in a VM ended."""

    code: int
    stdout: str
    stderr: str

    @property
    def ok(self) -> bool:
        return self.code == 0

    def check(self) -> "ExecResult":
        """Raises unless the command exited with 0."""
        if self.code != 0:
            raise FvmError(
                f"the command exited with {self.code}: {self.stderr.strip()}", self.code
            )
        return self


@dataclass
class Vm:
    """A VM, as ``fvm inspect`` describes it, with methods to use it."""

    fvm: "Fvm" = field(repr=False)
    info: Dict[str, Any]

    @property
    def name(self) -> str:
        return self.info["name"]

    @property
    def id(self) -> str:
        return self.info["id"]

    @property
    def state(self) -> str:
        return self.info["state"]

    @property
    def address(self) -> Optional[str]:
        return self.info.get("address")

    def refresh(self) -> "Vm":
        """Reads the VM's current state."""
        self.info = self.fvm._json(["inspect", self.id])
        return self

    def exec(
        self,
        command: Union[str, Sequence[str]],
        *,
        env: Optional[Mapping[str, str]] = None,
        workdir: Optional[str] = None,
        user: Optional[str] = None,
        input: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> ExecResult:
        """Runs a command (a list, or a string for ``/bin/sh -c``) and
        returns its exit code and output."""
        args = ["exec", "-T", *_exec_options(env, workdir, user), self.id, "--"]
        args += ["/bin/sh", "-c", command] if isinstance(command, str) else list(command)
        return self.fvm._exec(args, input=input, timeout=timeout)

    def cp_to(self, source: Union[str, os.PathLike], dest: str) -> None:
        """Copies a file or folder of this machine into the VM."""
        self.fvm._run(["cp", os.fspath(source), f"{self.id}:{dest}"])

    def cp_from(self, source: str, dest: Union[str, os.PathLike]) -> None:
        """Copies a file or folder out of the VM."""
        self.fvm._run(["cp", f"{self.id}:{source}", os.fspath(dest)])

    def diff(self) -> List[Dict[str, Any]]:
        """What the VM added, changed and deleted compared with its image."""
        return self.fvm._json(["diff", self.id])

    def port(self, host: int, guest: int) -> None:
        """Forwards ``127.0.0.1:host`` to the VM's ``guest`` port."""
        self.fvm._run(["port", self.id, f"{host}:{guest}"])

    def snapshot(self, name: str) -> Dict[str, Any]:
        return self.fvm._json(["snapshot", self.id, name])

    def snapshots(self) -> List[Dict[str, Any]]:
        return self.fvm._json(["snapshot", self.id])

    def restore(self, name: str) -> "Vm":
        self.info = self.fvm._json(["restore", self.id, name])
        return self

    def fork(self, name: Optional[str] = None, *, snapshot: Optional[str] = None, start: bool = False) -> "Vm":
        args = ["fork", self.id] + ([name] if name else [])
        if snapshot:
            args += ["--from", snapshot]
        if start:
            args.append("--start")
        return Vm(self.fvm, self.fvm._json(args))

    def set(self, **settings: Any) -> "Vm":
        """``fvm set``: cpus=, mem=, disk=, ttl=, idle_stop=, restart=."""
        args = ["set", self.id]
        for key, value in settings.items():
            args += [f"--{key.replace('_', '-')}", str(value)]
        self.info = self.fvm._json(args)
        return self

    def start(self) -> "Vm":
        self.info = self.fvm._json(["start", self.id])[0]
        return self

    def stop(self, *, force: bool = False) -> "Vm":
        self.info = self.fvm._json(["stop", self.id] + (["--force"] if force else []))[0]
        return self

    def rm(self) -> None:
        """Stops the VM if it runs and removes it with its disk."""
        self.fvm._run(["rm", "--force", self.id])

    def logs(self) -> str:
        return self.fvm._run(["logs", self.id]).stdout


class Fvm:
    """The fvm command line, run as a subprocess."""

    def __init__(self, binary: Optional[str] = None) -> None:
        self.binary = binary or os.environ.get("FVM_BIN") or shutil.which("fvm") or "fvm"

    def version(self) -> Dict[str, Any]:
        return self._json(["version"])

    def run(
        self,
        image: str,
        command: Optional[Union[str, Sequence[str]]] = None,
        *,
        detach: bool = False,
        name: Optional[str] = None,
        cpus: Optional[int] = None,
        mem: Optional[str] = None,
        disk: Optional[str] = None,
        net: Optional[str] = None,
        bridge: Optional[str] = None,
        ports: Sequence[str] = (),
        volumes: Sequence[str] = (),
        labels: Optional[Mapping[str, str]] = None,
        ttl: Optional[str] = None,
        idle_stop: Optional[str] = None,
        restart: Optional[str] = None,
        systemd: bool = False,
        env: Optional[Mapping[str, str]] = None,
        workdir: Optional[str] = None,
        user: Optional[str] = None,
        timeout: Optional[float] = None,
    ) -> Union[Vm, ExecResult]:
        """``fvm run``. With ``detach=True`` returns the running VM;
        otherwise runs ``command`` in a VM that is removed afterwards and
        returns how it ended."""
        args = ["run"]
        for flag, value in (
            ("--name", name),
            ("--cpus", cpus),
            ("--mem", mem),
            ("--disk", disk),
            ("--net", net),
            ("--bridge", bridge),
            ("--ttl", ttl),
            ("--idle-stop", idle_stop),
            ("--restart", restart),
        ):
            if value is not None:
                args += [flag, str(value)]
        for port in ports:
            args += ["-p", port]
        for volume in volumes:
            args += ["-v", volume]
        for key, value in (labels or {}).items():
            args += ["-l", f"{key}={value}"]
        if systemd:
            args.append("--systemd")
        if detach:
            return Vm(self, self._json(args + ["--detach", image]))
        if command is None:
            raise ValueError("a command is needed unless detach=True")
        args += ["-T", *_exec_options(env, workdir, user), image, "--"]
        args += ["/bin/sh", "-c", command] if isinstance(command, str) else list(command)
        return self._exec(args, timeout=timeout)

    def get(self, vm: str) -> Vm:
        """A VM by name or id."""
        return Vm(self, self._json(["inspect", vm]))

    def ls(self, labels: Optional[Mapping[str, str]] = None) -> List[Vm]:
        args = ["ls"]
        for key, value in (labels or {}).items():
            args += ["-l", f"{key}={value}"]
        return [Vm(self, info) for info in self._json(args)]

    def rm(self, *, labels: Mapping[str, str]) -> None:
        """Removes every VM carrying these labels."""
        args = ["rm", "--force"]
        for key, value in labels.items():
            args += ["-l", f"{key}={value}"]
        self._run(args)

    def images(self) -> List[Dict[str, Any]]:
        return self._json(["images"])

    def pull(self, image: str) -> Dict[str, Any]:
        return self._json(["pull", image])

    @contextmanager
    def sandbox(self, image: str, **options: Any) -> Iterator[Vm]:
        """A detached VM that is removed when the block ends, whatever
        happens in it."""
        vm = self.run(image, detach=True, **options)
        assert isinstance(vm, Vm)
        try:
            yield vm
        finally:
            vm.rm()

    # Plumbing.

    def _run(self, args: List[str], input: Optional[str] = None, timeout: Optional[float] = None) -> subprocess.CompletedProcess:
        done = subprocess.run(
            [self.binary, *args],
            input=input,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
        if done.returncode != 0:
            raise FvmError(done.stderr.strip() or f"fvm {args[0]} failed", done.returncode)
        return done

    def _json(self, args: List[str]) -> Any:
        return json.loads(self._run(["--json", *args]).stdout)

    def _exec(self, args: List[str], input: Optional[str] = None, timeout: Optional[float] = None) -> ExecResult:
        done = subprocess.run(
            [self.binary, *args],
            input=input,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
        if done.returncode == _FVM_FAILED and not done.stdout and done.stderr:
            raise FvmError(done.stderr.strip(), done.returncode)
        return ExecResult(done.returncode, done.stdout, done.stderr)


def _exec_options(env: Optional[Mapping[str, str]], workdir: Optional[str], user: Optional[str]) -> List[str]:
    args: List[str] = []
    for key, value in (env or {}).items():
        args += ["-e", f"{key}={value}"]
    if workdir:
        args += ["-w", workdir]
    if user:
        args += ["-u", user]
    return args
