"""Integration tests against a real fvm; set FVM_SDK_TEST=1 to run them
(and FVM_BIN to pick the binary)."""

import os
import tempfile
import unittest
from pathlib import Path

from fvm import ExecResult, Fvm, FvmError

ENABLED = os.environ.get("FVM_SDK_TEST") == "1"


@unittest.skipUnless(ENABLED, "set FVM_SDK_TEST=1 to run against a real fvm")
class FvmTest(unittest.TestCase):
    def setUp(self) -> None:
        self.fvm = Fvm()

    def test_one_shot_run_returns_exit_code_and_output(self) -> None:
        result = self.fvm.run("alpine", "echo out; echo err >&2; exit 3", net="none")
        self.assertIsInstance(result, ExecResult)
        self.assertEqual((result.code, result.stdout.strip(), result.stderr.strip()), (3, "out", "err"))
        with self.assertRaises(FvmError):
            result.check()

    def test_sandbox_lifecycle(self) -> None:
        labels = {"sdk-test": str(os.getpid())}
        with self.fvm.sandbox("alpine", net="none", labels=labels) as vm:
            self.assertEqual(vm.state, "running")
            self.assertEqual(vm.exec(["cat", "/etc/hostname"]).check().stdout.strip(), vm.name)
            self.assertEqual(vm.exec("echo $GREETING", env={"GREETING": "hi"}).stdout.strip(), "hi")
            with tempfile.TemporaryDirectory() as tmp:
                local = Path(tmp) / "note.txt"
                local.write_text("from python")
                vm.cp_to(local, "/root/")
                self.assertEqual(vm.exec(["cat", "/root/note.txt"]).stdout, "from python")
                vm.cp_from("/root/note.txt", Path(tmp) / "back.txt")
                self.assertEqual((Path(tmp) / "back.txt").read_text(), "from python")
            self.assertTrue(any(change["path"] == "/root/note.txt" for change in vm.diff()))
            vm.snapshot("clean")
            self.assertEqual([s["name"] for s in vm.snapshots()], ["clean"])
            self.assertEqual([v.name for v in self.fvm.ls(labels)], [vm.name])
        self.assertEqual(self.fvm.ls(labels), [])

    def test_errors_carry_fvms_message(self) -> None:
        with self.assertRaises(FvmError) as caught:
            self.fvm.get("no-such-vm-anywhere")
        self.assertIn("no-such-vm-anywhere", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
