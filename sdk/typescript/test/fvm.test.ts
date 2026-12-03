// Integration tests against a real fvm; set FVM_SDK_TEST=1 to run them
// (and FVM_BIN to pick the binary).
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { Fvm, FvmError } from "../src/index.js";

const enabled = process.env.FVM_SDK_TEST === "1";
const fvm = new Fvm();

test("one-shot runs return exit code and output", { skip: !enabled }, async () => {
  const result = await fvm.run("alpine", "echo out; echo err >&2; exit 3", { net: "none" });
  assert.deepEqual([result.code, result.stdout.trim(), result.stderr.trim()], [3, "out", "err"]);
});

test("a sandbox lives for its block", { skip: !enabled }, async () => {
  const labels = { "sdk-test": String(process.pid) };
  await fvm.sandbox("alpine", { net: "none", labels }, async (vm) => {
    assert.equal(vm.state, "running");
    const hostname = await vm.exec(["cat", "/etc/hostname"]);
    assert.equal(hostname.stdout.trim(), vm.name);
    const env = await vm.exec("echo $GREETING", { env: { GREETING: "hi" } });
    assert.equal(env.stdout.trim(), "hi");
    const dir = mkdtempSync(join(tmpdir(), "fvm-sdk-"));
    writeFileSync(join(dir, "note.txt"), "from node");
    await vm.cpTo(join(dir, "note.txt"), "/root/");
    await vm.cpFrom("/root/note.txt", join(dir, "back.txt"));
    assert.equal(readFileSync(join(dir, "back.txt"), "utf8"), "from node");
    await vm.snapshot("clean");
    assert.deepEqual((await vm.snapshots()).map((s) => s.name), ["clean"]);
    assert.deepEqual((await fvm.ls(labels)).map((v) => v.name), [vm.name]);
  });
  assert.deepEqual(await fvm.ls(labels), []);
});

test("errors carry fvm's message", { skip: !enabled }, async () => {
  await assert.rejects(fvm.get("no-such-vm-anywhere"), (err: unknown) => {
    assert.ok(err instanceof FvmError);
    assert.match(err.message, /no-such-vm-anywhere/);
    return true;
  });
});
