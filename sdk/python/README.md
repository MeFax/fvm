# fvm for Python

Drive [fvm](https://github.com/MeFax/fvm) from Python. The package runs the
`fvm` command and reads its `--json` output, so it needs fvm installed and
nothing else.

```python
from fvm import Fvm

fvm = Fvm()  # the fvm on PATH, or FVM_BIN

# One command in a VM that is gone afterwards.
result = fvm.run("alpine", ["uname", "-a"], net="none")
print(result.code, result.stdout)

# A VM for a while, removed when the block ends.
with fvm.sandbox("kali", labels={"owner": "me"}) as vm:
    vm.cp_to("./sample.bin", "/tmp/")
    vm.exec("chmod +x /tmp/sample.bin && /tmp/sample.bin").check()
    for change in vm.diff():
        print(change["kind"], change["path"])
```

`FvmError` means fvm itself failed; a command's own exit code is in
`ExecResult.code`. Tests run against a real fvm with `FVM_SDK_TEST=1 python
-m unittest discover sdk/python/tests`.
