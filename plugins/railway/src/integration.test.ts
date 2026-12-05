import {
  execFileSync,
  spawn,
  type ChildProcessWithoutNullStreams,
} from "child_process";
import { once } from "events";
import fs from "fs";
import os from "os";
import path from "path";
import { fileURLToPath } from "url";
import { afterAll, beforeAll, describe, expect, it } from "vitest";

const pluginDir = fileURLToPath(new URL("..", import.meta.url));
const binary = path.join(pluginDir, "dist", "railgate-railway");

class TestClient {
  private readonly proc: ChildProcessWithoutNullStreams;
  private readonly pending = new Map<
    number,
    { resolve: (value: unknown) => void; reject: (err: Error) => void }
  >();
  private nextId = 1;
  private buffer = "";
  readonly nonJsonLines: string[] = [];
  readonly stderr: string[] = [];
  readonly notifications: Array<{ method: string; params: any }> = [];
  exited = false;

  constructor(configDir: string) {
    this.proc = spawn(process.execPath, [binary], {
      env: { ...process.env, XDG_CONFIG_HOME: configDir },
      stdio: ["pipe", "pipe", "pipe"],
    });

    this.proc.stdout.setEncoding("utf8");
    this.proc.stdout.on("data", (chunk: string) => this.onData(chunk));
    this.proc.stderr.setEncoding("utf8");
    this.proc.stderr.on("data", (chunk: string) => {
      this.stderr.push(chunk);
    });
    this.proc.on("exit", () => {
      this.exited = true;
    });
  }

  private onData(chunk: string): void {
    this.buffer += chunk;
    let newline = this.buffer.indexOf("\n");
    while (newline !== -1) {
      const line = this.buffer.slice(0, newline).replace(/\r$/, "");
      this.buffer = this.buffer.slice(newline + 1);
      if (line.trim()) this.onLine(line);
      newline = this.buffer.indexOf("\n");
    }
  }

  private onLine(line: string): void {
    let message: any;
    try {
      message = JSON.parse(line);
    } catch {
      this.nonJsonLines.push(line);
      return;
    }

    if (message.method && message.id === undefined) {
      this.notifications.push(message);
      return;
    }
    const pending = this.pending.get(message.id);
    if (!pending) return;
    this.pending.delete(message.id);
    if (message.error) {
      const err = new Error(message.error.message) as Error & { code: number };
      err.code = message.error.code;
      pending.reject(err);
    } else {
      pending.resolve(message.result);
    }
  }

  request<T = unknown>(method: string, params?: unknown): Promise<T> {
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, {
        resolve: (value) => resolve(value as T),
        reject,
      });
      this.proc.stdin.write(
        JSON.stringify({
          jsonrpc: "2.0",
          id,
          method,
          ...(params === undefined ? {} : { params }),
        }) + "\n"
      );
    });
  }

  async waitForExit(ms = 3000): Promise<void> {
    if (this.exited) return;
    await Promise.race([
      once(this.proc, "exit"),
      new Promise((_, reject) =>
        setTimeout(() => reject(new Error("plugin did not exit")), ms)
      ),
    ]);
  }

  terminate(): void {
    if (!this.exited) this.proc.kill("SIGKILL");
  }
}

describe("railgate-railway bundle over stdio", () => {
  let configDir: string;
  let client: TestClient;

  beforeAll(() => {
    execFileSync(process.execPath, ["build.mjs"], {
      cwd: pluginDir,
      stdio: "pipe",
    });
    configDir = fs.mkdtempSync(path.join(os.tmpdir(), "railgate-plugin-it-"));
    client = new TestClient(configDir);
  });

  afterAll(() => {
    client?.terminate();
    fs.rmSync(configDir, { recursive: true, force: true });
  });

  it("speaks line-delimited JSON-RPC on stdout", async () => {
    const init = await client.request("initialize", {
      protocol: 1,
      host_version: "0.0.0-test",
    });
    expect(init).toMatchObject({
      name: "railway",
      display_name: "Railway",
      capabilities: [
        "auth",
        "deploy",
        "domains",
        "tcp_endpoints",
        "targets",
      ],
      uri_schemes: ["railway"],
    });
    expect(typeof (init as any).version).toBe("string");

    const unknown = await client
      .request("does/not-exist")
      .catch((err) => err);
    expect(unknown).toMatchObject({
      code: -32601,
      message: "Method not found: does/not-exist",
    });

    const ref = {
      projectId: "proj",
      environmentId: "env",
      serviceId: "svc",
      serviceDomain: "relay.up.railway.app",
    };
    const unauth = await client
      .request("targets/resolve", { provider_ref: ref, uri: "railway://api:5432" })
      .catch((err) => err);
    expect(unauth).toMatchObject({ code: -32001 });

    const whoami = await client.request("auth/whoami").catch((err) => err);
    expect(whoami).toMatchObject({ code: -32001 });

    const shutdown = await client.request("shutdown");
    expect(shutdown).toEqual({});
    await client.waitForExit();

    expect(client.nonJsonLines).toEqual([]);
  });
});
