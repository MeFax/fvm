# fvm for TypeScript and JavaScript

Drive [fvm](https://github.com/MeFax/fvm) from Node.js 20 or newer. The
package runs the `fvm` command and reads its `--json` output, so it needs
fvm installed and nothing else.

```ts
import { Fvm } from "fvm";

const fvm = new Fvm(); // the fvm on PATH, or FVM_BIN

// One command in a VM that is gone afterwards.
const result = await fvm.run("alpine", ["uname", "-a"], { net: "none" });
console.log(result.code, result.stdout);

// A VM for a while, removed when the callback ends.
await fvm.sandbox("kali", { labels: { owner: "me" } }, async (vm) => {
  await vm.cpTo("./sample.bin", "/tmp/");
  const run = await vm.exec("chmod +x /tmp/sample.bin && /tmp/sample.bin");
  for (const change of await vm.diff()) console.log(change.kind, change.path);
});
```

`FvmError` means fvm itself failed; a command's own exit code is in
`ExecResult.code`. Tests run against a real fvm with `FVM_SDK_TEST=1 npm test`.
