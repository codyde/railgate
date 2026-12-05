import { PassThrough } from "stream";
import { describe, expect, it } from "vitest";
import { JsonRpcPeer, RpcError } from "./rpc.js";

function pair() {
  const aToB = new PassThrough();
  const bToA = new PassThrough();
  const a = new JsonRpcPeer(bToA, aToB);
  const b = new JsonRpcPeer(aToB, bToA);
  return { a, b, aToB, bToA };
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

describe("JsonRpcPeer", () => {
  it("handles requests in both directions", async () => {
    const { a, b } = pair();
    b.handle("add", (params: { x: number; y: number }) => params.x + params.y);
    a.handle("greet", () => "world");

    const [sum, greeting] = await Promise.all([
      a.request<number>("add", { x: 2, y: 3 }),
      b.request<string>("greet"),
    ]);

    expect(sum).toBe(5);
    expect(greeting).toBe("world");
  });

  it("correlates concurrent requests even when responses arrive out of order", async () => {
    const { a, b } = pair();
    b.handle("wait", async (params: { ms: number; value: string }) => {
      await delay(params.ms);
      return params.value;
    });

    const slow = a.request<string>("wait", { ms: 40, value: "slow" });
    const fast = a.request<string>("wait", { ms: 5, value: "fast" });

    await expect(fast).resolves.toBe("fast");
    await expect(slow).resolves.toBe("slow");
  });

  it("returns -32601 for an unknown method", async () => {
    const { a } = pair();
    await expect(a.request("nope")).rejects.toMatchObject({
      code: -32601,
      message: "Method not found: nope",
    });
  });

  it("preserves handler error codes and messages", async () => {
    const { a, b } = pair();
    b.handle("boom", () => {
      throw new RpcError(-32000, "railway is down");
    });
    await expect(a.request("boom")).rejects.toMatchObject({
      code: -32000,
      message: "railway is down",
    });
  });

  it("maps unexpected handler exceptions to -32603", async () => {
    const { a, b } = pair();
    b.handle("explode", () => {
      throw new Error("kaboom");
    });
    await expect(a.request("explode")).rejects.toMatchObject({
      code: -32603,
      message: "kaboom",
    });
  });

  it("delivers notifications without a reply", async () => {
    const { a, b } = pair();
    const received = new Promise<{ method: string; params: any }>((resolve) => {
      b.onNotification((notification) => resolve(notification));
    });

    a.notify("ui/progress", { message: "working" });

    await expect(received).resolves.toEqual({
      method: "ui/progress",
      params: { message: "working" },
    });
  });

  it("rejects outstanding requests when disposed", async () => {
    const { a, b } = pair();
    b.handle("hang", () => new Promise(() => undefined));

    const pending = a.request("hang");
    a.dispose(new Error("closed"));

    await expect(pending).rejects.toThrow("closed");
  });

  it("accepts several frames delivered in one chunk", async () => {
    const { b, aToB, bToA } = pair();
    b.handle("echo", (params: unknown) => params);

    // Drive the peer with raw protocol bytes to prove line framing.
    const responses: any[] = [];
    bToA.setEncoding("utf8");
    bToA.on("data", (chunk: string) => {
      for (const line of chunk.split("\n")) {
        if (line.trim()) responses.push(JSON.parse(line));
      }
    });

    aToB.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 10,
        method: "echo",
        params: { n: 1 },
      }) +
        "\n" +
        JSON.stringify({
          jsonrpc: "2.0",
          id: 11,
          method: "echo",
          params: { n: 2 },
        }) +
        "\n"
    );

    await delay(20);
    expect(responses).toEqual([
      { jsonrpc: "2.0", id: 10, result: { n: 1 } },
      { jsonrpc: "2.0", id: 11, result: { n: 2 } },
    ]);
  });
});
