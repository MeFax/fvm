/**
 * Drive fvm, fast isolated Linux VMs, from TypeScript and JavaScript.
 *
 * The SDK runs the `fvm` command and reads its `--json` output, the way
 * fvm's plugins do: no daemon protocol to track, and it keeps working
 * across fvm versions.
 *
 * ```ts
 * import { Fvm } from "fvm";
 *
 * const fvm = new Fvm();
 * await fvm.sandbox("alpine", { net: "none" }, async (vm) => {
 *   const result = await vm.exec(["uname", "-a"]);
 *   console.log(result.stdout);
 * });
 * ```
 */

import { spawn } from "node:child_process";

/** fvm's own failures exit with this, as `docker run` does. */
const FVM_FAILED = 125;

/** fvm itself failed: the message is what it printed. */
export class FvmError extends Error {
  constructor(
    message: string,
    readonly code: number,
  ) {
    super(message);
    this.name = "FvmError";
  }
}

/** How a command in a VM ended. */
export interface ExecResult {
  code: number;
  stdout: string;
  stderr: string;
}

/** A VM as `fvm inspect` describes it. */
export interface VmInfo {
  id: string;
  name: string;
  state: string;
  image: string;
  address?: string | null;
  [key: string]: unknown;
}

export interface ExecOptions {
  env?: Record<string, string>;
  workdir?: string;
  user?: string;
  input?: string;
}

export interface RunOptions extends ExecOptions {
  name?: string;
  cpus?: number;
  mem?: string;
  disk?: string;
  net?: "nat" | "open" | "none" | "bridge";
  /** With `net: "bridge"` (Linux): the bridge to join; implies it. */
  bridge?: string;
  ports?: string[];
  volumes?: string[];
  labels?: Record<string, string>;
  ttl?: string;
  idleStop?: string;
  restart?: "no" | "on-failure" | "always";
  /** Boot the image's systemd, like a server (`--systemd`). */
  systemd?: boolean;
}

type Command = string | string[];

/** A VM, with methods to use it. */
export class Vm {
  constructor(
    private readonly fvm: Fvm,
    public info: VmInfo,
  ) {}

  get name(): string {
    return this.info.name;
  }

  get id(): string {
    return this.info.id;
  }

  get state(): string {
    return this.info.state;
  }

  /** Reads the VM's current state. */
  async refresh(): Promise<Vm> {
    this.info = await this.fvm.json<VmInfo>(["inspect", this.id]);
    return this;
  }

  /** Runs a command (an array, or a string for `/bin/sh -c`). */
  exec(command: Command, options: ExecOptions = {}): Promise<ExecResult> {
    return this.fvm.execRaw(
      ["exec", "-T", ...execFlags(options), this.id, "--", ...argv(command)],
      options.input,
    );
  }

  /** Copies a file or folder of this machine into the VM. */
  async cpTo(source: string, dest: string): Promise<void> {
    await this.fvm.run_(["cp", source, `${this.id}:${dest}`]);
  }

  /** Copies a file or folder out of the VM. */
  async cpFrom(source: string, dest: string): Promise<void> {
    await this.fvm.run_(["cp", `${this.id}:${source}`, dest]);
  }

  /** What the VM added, changed and deleted compared with its image. */
  diff(): Promise<Array<{ kind: string; path: string; is_dir: boolean; size: number }>> {
    return this.fvm.json(["diff", this.id]);
  }

  /** Forwards `127.0.0.1:host` to the VM's `guest` port. */
  async port(host: number, guest: number): Promise<void> {
    await this.fvm.run_(["port", this.id, `${host}:${guest}`]);
  }

  snapshot(name: string): Promise<Record<string, unknown>> {
    return this.fvm.json(["snapshot", this.id, name]);
  }

  snapshots(): Promise<Array<Record<string, unknown>>> {
    return this.fvm.json(["snapshot", this.id]);
  }

  async restore(name: string): Promise<Vm> {
    this.info = await this.fvm.json<VmInfo>(["restore", this.id, name]);
    return this;
  }

  async fork(name?: string, options: { snapshot?: string; start?: boolean } = {}): Promise<Vm> {
    const args = ["fork", this.id, ...(name ? [name] : [])];
    if (options.snapshot) args.push("--from", options.snapshot);
    if (options.start) args.push("--start");
    return new Vm(this.fvm, await this.fvm.json<VmInfo>(args));
  }

  async start(): Promise<Vm> {
    this.info = (await this.fvm.json<VmInfo[]>(["start", this.id]))[0];
    return this;
  }

  async stop(force = false): Promise<Vm> {
    this.info = (await this.fvm.json<VmInfo[]>(["stop", this.id, ...(force ? ["--force"] : [])]))[0];
    return this;
  }

  /** Stops the VM if it runs and removes it with its disk. */
  async rm(): Promise<void> {
    await this.fvm.run_(["rm", "--force", this.id]);
  }
}

/** The fvm command line, run as a child process. */
export class Fvm {
  readonly binary: string;

  constructor(binary?: string) {
    this.binary = binary ?? process.env.FVM_BIN ?? "fvm";
  }

  version(): Promise<Record<string, unknown>> {
    return this.json(["version"]);
  }

  /** `fvm run -d`: a VM that keeps running. */
  async create(image: string, options: RunOptions = {}): Promise<Vm> {
    return new Vm(this, await this.json<VmInfo>(["run", ...runFlags(options), "--detach", image]));
  }

  /** `fvm run`: one command in a VM that is removed afterwards. */
  run(image: string, command: Command, options: RunOptions = {}): Promise<ExecResult> {
    return this.execRaw(
      ["run", ...runFlags(options), "-T", ...execFlags(options), image, "--", ...argv(command)],
      options.input,
    );
  }

  async get(vm: string): Promise<Vm> {
    return new Vm(this, await this.json<VmInfo>(["inspect", vm]));
  }

  async ls(labels: Record<string, string> = {}): Promise<Vm[]> {
    const infos = await this.json<VmInfo[]>(["ls", ...labelFlags(labels)]);
    return infos.map((info) => new Vm(this, info));
  }

  /** Removes every VM carrying these labels. */
  async rmLabelled(labels: Record<string, string>): Promise<void> {
    await this.run_(["rm", "--force", ...labelFlags(labels)]);
  }

  /** A VM for the length of `body`, removed afterwards whatever happens. */
  async sandbox<T>(image: string, options: RunOptions, body: (vm: Vm) => Promise<T>): Promise<T> {
    const vm = await this.create(image, options);
    try {
      return await body(vm);
    } finally {
      await vm.rm();
    }
  }

  /** @internal Runs fvm with `--json` and parses its output. */
  async json<T>(args: string[]): Promise<T> {
    const done = await this.run_(["--json", ...args]);
    return JSON.parse(done.stdout) as T;
  }

  /** @internal Runs fvm; fails with its message unless it succeeds. */
  async run_(args: string[]): Promise<ExecResult> {
    const done = await spawnCollect(this.binary, args);
    if (done.code !== 0) {
      throw new FvmError(done.stderr.trim() || `fvm ${args[0]} failed`, done.code);
    }
    return done;
  }

  /** @internal Runs fvm for a guest command, whose exit code is its own. */
  async execRaw(args: string[], input?: string): Promise<ExecResult> {
    const done = await spawnCollect(this.binary, args, input);
    if (done.code === FVM_FAILED && done.stdout === "" && done.stderr !== "") {
      throw new FvmError(done.stderr.trim(), done.code);
    }
    return done;
  }
}

function argv(command: Command): string[] {
  return typeof command === "string" ? ["/bin/sh", "-c", command] : command;
}

function execFlags(options: ExecOptions): string[] {
  const flags: string[] = [];
  for (const [key, value] of Object.entries(options.env ?? {})) flags.push("-e", `${key}=${value}`);
  if (options.workdir) flags.push("-w", options.workdir);
  if (options.user) flags.push("-u", options.user);
  return flags;
}

function labelFlags(labels: Record<string, string>): string[] {
  return Object.entries(labels).flatMap(([key, value]) => ["-l", `${key}=${value}`]);
}

function runFlags(options: RunOptions): string[] {
  const flags: string[] = [];
  const pairs: Array<[string, unknown]> = [
    ["--name", options.name],
    ["--cpus", options.cpus],
    ["--mem", options.mem],
    ["--disk", options.disk],
    ["--net", options.net],
    ["--bridge", options.bridge],
    ["--ttl", options.ttl],
    ["--idle-stop", options.idleStop],
    ["--restart", options.restart],
  ];
  for (const [flag, value] of pairs) {
    if (value !== undefined) flags.push(flag, String(value));
  }
  for (const port of options.ports ?? []) flags.push("-p", port);
  for (const volume of options.volumes ?? []) flags.push("-v", volume);
  flags.push(...labelFlags(options.labels ?? {}));
  if (options.systemd) flags.push("--systemd");
  return flags;
}

function spawnCollect(binary: string, args: string[], input?: string): Promise<ExecResult> {
  return new Promise((resolve, reject) => {
    const child = spawn(binary, args, { stdio: ["pipe", "pipe", "pipe"], windowsHide: true });
    let stdout = "";
    let stderr = "";
    child.stdout.setEncoding("utf8").on("data", (chunk: string) => (stdout += chunk));
    child.stderr.setEncoding("utf8").on("data", (chunk: string) => (stderr += chunk));
    child.on("error", reject);
    child.on("close", (code) => resolve({ code: code ?? 1, stdout, stderr }));
    child.stdin.end(input ?? "");
  });
}
