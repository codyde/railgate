import { describe, it, expect, beforeAll, afterAll } from "vitest";
import http from "http";
import type { AddressInfo } from "net";
import { WebSocket } from "ws";
import {
  CONTROL_PATH,
  PROTOCOL_VERSION,
  FRAME_REQUEST_BODY,
  FRAME_RESPONSE_BODY,
  parseMessage,
  serializeMessage,
  encodeBinaryFrame,
  decodeBinaryFrame,
  chunkBuffer,
  type ServerMessage,
} from "@railgate/shared";
import { createRelay, type Relay } from "./server.js";

const TOKEN = "test-token";

/**
 * A minimal v2 tunnel client used as the test fixture. It echoes request
 * bodies back for paths containing "/echo", otherwise streams a canned body
 * in two frames — exercising both directions of the streaming protocol.
 */
interface MockClient {
  ws: WebSocket;
  notices: ServerMessage[];
  /** IDs the relay asked us to pause (visitor reading slowly). */
  flowPauses: string[];
  /** IDs the relay told us to resume after the visitor drained. */
  flowResumes: string[];
}

/** Size of the body streamed for /big. Large enough to overflow the relay's
 * response buffer several times over, small enough to finish in a test. */
const BIG_BODY_BYTES = 16 * 1024 * 1024;
/** Bytes to send per event-loop turn so an incoming flow-pause is observed
 * promptly instead of the whole body landing in flight at once. */
const BIG_BATCH_BYTES = 256 * 1024;

function startMockClient(port: number, subdomain: string): Promise<MockClient> {
  const ws = new WebSocket(`ws://127.0.0.1:${port}${CONTROL_PATH}`, {
    headers: { Authorization: `Bearer ${TOKEN}` },
  });

  const inflight = new Map<
    string,
    { path: string; headers: Record<string, string | string[]>; chunks: Buffer[] }
  >();
  const notices: ServerMessage[] = [];
  const flowPauses: string[] = [];
  const flowResumes: string[] = [];
  const pausedBig = new Set<string>();
  const bigStreams = new Map<string, { sent: number; size: number }>();
  /** Guard so resume events cannot stack multiple pump chains for one stream. */
  const pumpScheduled = new Set<string>();

  const schedulePump = (id: string): void => {
    if (pumpScheduled.has(id)) return;
    pumpScheduled.add(id);
    setImmediate(() => {
      pumpScheduled.delete(id);
      pumpBig(id);
    });
  };

  const pumpBig = (id: string): void => {
    const state = bigStreams.get(id);
    if (!state || pausedBig.has(id) || ws.readyState !== WebSocket.OPEN) return;

    let budget = BIG_BATCH_BYTES;
    while (budget > 0 && state.sent < state.size) {
      const n = Math.min(64 * 1024, state.size - state.sent, budget);
      ws.send(encodeBinaryFrame(FRAME_RESPONSE_BODY, id, Buffer.alloc(n, 0x61)));
      state.sent += n;
      budget -= n;
    }

    if (state.sent >= state.size) {
      bigStreams.delete(id);
      ws.send(serializeMessage({ type: "response-end", id }));
      return;
    }
    if (pausedBig.has(id)) return;
    schedulePump(id);
  };

  ws.on("message", (data, isBinary) => {
    if (isBinary) {
      const { opcode, id, payload } = decodeBinaryFrame(data as Buffer);
      if (opcode === FRAME_REQUEST_BODY) {
        inflight.get(id)?.chunks.push(payload);
      }
      return;
    }
    const msg = parseMessage(data.toString()) as ServerMessage;
    if (msg.type === "notice") {
      notices.push(msg);
    } else if (msg.type === "flow-pause") {
      flowPauses.push(msg.id);
      pausedBig.add(msg.id);
    } else if (msg.type === "flow-resume") {
      flowResumes.push(msg.id);
      pausedBig.delete(msg.id);
      schedulePump(msg.id);
    } else if (msg.type === "request-head") {
      inflight.set(msg.id, { path: msg.path, headers: msg.headers, chunks: [] });
    } else if (msg.type === "request-end") {
      const entry = inflight.get(msg.id);
      if (!entry) return;
      inflight.delete(msg.id);

      let status = 200;
      let headers: Record<string, string | string[]> = {
        "content-type": "application/octet-stream",
      };
      let body: Buffer;

      if (entry.path.includes("/big")) {
        ws.send(
          serializeMessage({
            type: "response-head",
            id: msg.id,
            status: 200,
            headers: {
              "content-type": "application/octet-stream",
              "content-length": String(BIG_BODY_BYTES),
            },
          })
        );
        bigStreams.set(msg.id, { sent: 0, size: BIG_BODY_BYTES });
        pumpBig(msg.id);
        return;
      } else if (entry.path.includes("/html")) {
        headers = { "content-type": "text/html; charset=utf-8" };
        body = Buffer.from(`<head></head><link href="/style.css">`);
      } else if (entry.path.includes("/redirect")) {
        status = 302;
        headers = { location: "/login" };
        body = Buffer.alloc(0);
      } else if (entry.path.includes("/headers")) {
        body = Buffer.from(JSON.stringify(entry.headers));
      } else if (entry.path.includes("/echo")) {
        body = Buffer.concat(entry.chunks);
      } else {
        body = Buffer.from("hello world");
      }

      ws.send(serializeMessage({ type: "response-head", id: msg.id, status, headers }));
      for (const piece of chunkBuffer(body)) {
        ws.send(encodeBinaryFrame(FRAME_RESPONSE_BODY, msg.id, piece));
      }
      ws.send(serializeMessage({ type: "response-end", id: msg.id }));
    } else if (msg.type === "ping") {
      ws.send(serializeMessage({ type: "pong" }));
    }
  });

  return new Promise((resolve, reject) => {
    ws.on("error", reject);
    ws.on("open", () => {
      ws.send(serializeMessage({ type: "register", subdomain, protocolVersion: PROTOCOL_VERSION }));
    });
    ws.on("message", (data, isBinary) => {
      if (isBinary) return;
      const msg = parseMessage(data.toString()) as ServerMessage;
      if (msg.type === "registered") {
        resolve({ ws, notices, flowPauses, flowResumes });
      }
    });
  });
}

async function waitFor(
  predicate: () => boolean,
  label: string,
  timeoutMs = 5_000
): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (predicate()) return;
    await new Promise((r) => setTimeout(r, 10));
  }
  throw new Error(`Timed out waiting for ${label}`);
}

/** Start a request and resolve once its response head arrives, leaving the
 * body unread so the relay's downstream buffers fill up. */
function startSlowDownload(port: number, path: string): Promise<http.IncomingMessage> {
  return new Promise((resolve, reject) => {
    const req = http.get(
      { hostname: "127.0.0.1", port, path },
      (res) => {
        // Pause at the TCP level too: IncomingMessage.pause() alone can leave
        // Node's HTTP parser draining the socket into its own buffer.
        res.socket?.pause();
        res.pause();
        resolve(res);
      }
    );
    req.on("error", reject);
  });
}

function resumeDownload(res: http.IncomingMessage): void {
  res.socket?.resume();
  res.resume();
}

function finishResponse(res: http.IncomingMessage): Promise<void> {
  return new Promise((resolve) => {
    res.once("end", () => resolve());
    res.once("close", () => resolve());
    resumeDownload(res);
  });
}

function httpRequest(
  port: number,
  path: string,
  options: { method?: string; body?: Buffer; headers?: Record<string, string> } = {}
): Promise<{ status: number; body: Buffer; headers: http.IncomingHttpHeaders }> {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port,
        path,
        method: options.method ?? "GET",
        headers: options.headers,
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (c: Buffer) => chunks.push(c));
        res.on("end", () =>
          resolve({
            status: res.statusCode ?? 0,
            body: Buffer.concat(chunks),
            headers: res.headers,
          })
        );
      }
    );
    req.on("error", reject);
    if (options.body) req.write(options.body);
    req.end();
  });
}

describe("relay streaming proxy (protocol v2)", () => {
  let relay: Relay;
  let port: number;
  let client: MockClient;

  beforeAll(async () => {
    relay = createRelay({ token: TOKEN, baseDomain: "127.0.0.1", protocol: "http" });
    await new Promise<void>((resolve) => {
      relay.httpServer.listen(0, "127.0.0.1", () => resolve());
    });
    port = (relay.httpServer.address() as AddressInfo).port;
    client = await startMockClient(port, "test");
  });

  afterAll(async () => {
    client.ws.close();
    await relay.close();
  });

  it("registers the tunnel", () => {
    expect(relay.tunnelCount()).toBe(1);
  });

  it("proxies a GET and streams a multi-frame response body", async () => {
    const res = await httpRequest(port, "/_t/test/");
    expect(res.status).toBe(200);
    expect(res.body.toString()).toBe("hello world");
  });

  it("rejects an unknown subdomain with 502", async () => {
    const res = await httpRequest(port, "/_t/nope/");
    expect(res.status).toBe(502);
  });

  it("injects X-Forwarded-* headers toward the local service", async () => {
    const res = await httpRequest(port, "/_t/test/headers");
    expect(res.status).toBe(200);
    const headers = JSON.parse(res.body.toString());
    expect(headers["x-forwarded-proto"]).toBe("http");
    expect(headers["x-forwarded-for"]).toBeTruthy();
    expect(headers["x-forwarded-host"]).toBeTruthy();
    expect(headers["forwarded"]).toMatch(/proto=http/);
  });

  it("rewrites root-absolute URLs in HTML under the path prefix", async () => {
    const res = await httpRequest(port, "/_t/test/html");
    expect(res.status).toBe(200);
    expect(res.body.toString()).toContain('href="/_t/test/style.css"');
    // Body changed, so the declared length must be dropped.
    expect(res.headers["content-length"]).toBeUndefined();
  });

  it("rewrites root-absolute redirect Location headers", async () => {
    const res = await httpRequest(port, "/_t/test/redirect");
    expect(res.status).toBe(302);
    expect(res.headers["location"]).toBe("/_t/test/login");
  });

  it("warns the client once when a request escapes the path prefix", async () => {
    client.notices.length = 0;
    const referer = { referer: `http://127.0.0.1:${port}/_t/test/page` };
    await httpRequest(port, "/api/data", { headers: referer });
    await httpRequest(port, "/api/more", { headers: referer });
    await new Promise((r) => setTimeout(r, 50));
    expect(client.notices).toHaveLength(1);
    expect(client.notices[0]).toMatchObject({ type: "notice", code: "path-escape" });
  });

  it("does not warn for unmatched requests without a tunnel referer", async () => {
    client.notices.length = 0;
    await httpRequest(port, "/favicon.ico");
    await new Promise((r) => setTimeout(r, 50));
    expect(client.notices).toHaveLength(0);
  });

  it("streams a request body through and back (echo)", async () => {
    const payload = Buffer.from("a".repeat(5000));
    const res = await httpRequest(port, "/_t/test/echo", {
      method: "POST",
      body: payload,
    });
    expect(res.status).toBe(200);
    expect(res.body.equals(payload)).toBe(true);
  });

  it("round-trips a body larger than the chunk size without corruption", async () => {
    const payload = Buffer.alloc(300 * 1024);
    for (let i = 0; i < payload.length; i++) payload[i] = i % 256;
    const res = await httpRequest(port, "/_t/test/echo", {
      method: "POST",
      body: payload,
    });
    expect(res.status).toBe(200);
    expect(res.body.length).toBe(payload.length);
    expect(res.body.equals(payload)).toBe(true);
  });

  it("flow-pauses a slow visitor without buffering the whole body", async () => {
    client.flowPauses.length = 0;
    client.flowResumes.length = 0;

    const res = await startSlowDownload(port, "/_t/test/big");

    let peak = 0;
    const sampler = setInterval(() => {
      peak = Math.max(peak, relay.pendingBufferedBytes());
    }, 5);

    try {
      await waitFor(() => client.flowPauses.length > 0, "flow-pause");
      // If backpressure were missing, the mock client would keep blasting
      // frames into the relay's in-memory response buffer during this window.
      await new Promise((r) => setTimeout(r, 200));
    } finally {
      clearInterval(sampler);
    }

    expect(client.flowPauses.length).toBeGreaterThan(0);
    // The mock client only sends a 256 KiB batch per event-loop turn, so once
    // flow-pause lands the relay's own queue stays tiny — nowhere near the
    // full 16 MiB body.
    expect(peak).toBeLessThan(2 * 1024 * 1024);

    // Drain the visitor; the client must finish the body.
    const pausedId = client.flowPauses[0];
    await finishResponse(res);
    await waitFor(
      () => client.flowResumes.includes(pausedId),
      "flow-resume after drain"
    );
  });

  it("sends flow-resume after the visitor starts draining", async () => {
    client.flowPauses.length = 0;
    client.flowResumes.length = 0;

    const res = await startSlowDownload(port, "/_t/test/big");
    await waitFor(() => client.flowPauses.length > 0, "flow-pause");

    // Let the OS/ws buffers settle while the visitor is not reading: once the
    // kernel socket buffer is full, no more drains can occur and the resume
    // count must stop moving.
    let resumesBefore = -1;
    const settleDeadline = Date.now() + 3_000;
    while (resumesBefore !== client.flowResumes.length && Date.now() < settleDeadline) {
      resumesBefore = client.flowResumes.length;
      await new Promise((r) => setTimeout(r, 100));
    }
    await new Promise((r) => setTimeout(r, 150));
    expect(client.flowResumes.length).toBe(resumesBefore);

    // Reading the response frees the socket, triggering the drain and resume.
    resumeDownload(res);
    await waitFor(
      () => client.flowResumes.length > resumesBefore,
      "flow-resume after drain"
    );

    await finishResponse(res);
  });

  it("serves the dashboard at the relay root", async () => {
    const res = await httpRequest(port, "/");
    expect(res.status).toBe(200);
    expect(res.headers["content-type"]).toMatch(/text\/html/);
    expect(res.body.toString()).toContain("<title>railgate</title>");
  });

  it("serves the dashboard on the reserved 'dashboard' subdomain", async () => {
    const res = await httpRequest(port, "/", {
      headers: { host: `dashboard.127.0.0.1:${port}` },
    });
    expect(res.status).toBe(200);
    expect(res.headers["content-type"]).toMatch(/text\/html/);
    expect(res.body.toString()).toContain("<title>railgate</title>");
  });

  it("serves the API on the reserved 'dashboard' subdomain", async () => {
    const res = await httpRequest(port, "/_railgate/api/tunnels", {
      headers: { host: `dashboard.127.0.0.1:${port}` },
    });
    expect(res.status).toBe(200);
    expect(res.headers["content-type"]).toMatch(/application\/json/);
    const data = JSON.parse(res.body.toString());
    expect(Array.isArray(data.active)).toBe(true);
  });

  it("refuses to register the reserved 'dashboard' subdomain", async () => {
    const ws = new WebSocket(`ws://127.0.0.1:${port}${CONTROL_PATH}`, {
      headers: { Authorization: `Bearer ${TOKEN}` },
    });
    const result = await new Promise<ServerMessage>((resolve, reject) => {
      ws.on("error", reject);
      ws.on("open", () => {
        ws.send(
          serializeMessage({ type: "register", subdomain: "dashboard", protocolVersion: PROTOCOL_VERSION })
        );
      });
      ws.on("message", (data, isBinary) => {
        if (isBinary) return;
        resolve(parseMessage(data.toString()) as ServerMessage);
      });
    });
    ws.close();
    expect(result.type).toBe("error");
    expect((result as { message: string }).message).toMatch(/reserved/i);
  });

  it("reports the active tunnel and its request count via the API", async () => {
    // The earlier proxy tests drove several requests through "test".
    const res = await httpRequest(port, "/_railgate/api/tunnels");
    expect(res.status).toBe(200);
    expect(res.headers["content-type"]).toMatch(/application\/json/);
    const data = JSON.parse(res.body.toString());
    expect(Array.isArray(data.active)).toBe(true);
    const active = data.active.find((t: { subdomain: string }) => t.subdomain === "test");
    expect(active).toBeTruthy();
    expect(active.url).toBe("http://test.127.0.0.1");
    expect(active.requestCount).toBeGreaterThan(0);
    expect(Array.isArray(data.history)).toBe(true);
  });

  it("moves a tunnel into history when its client disconnects", async () => {
    const ephemeral = await startMockClient(port, "gone");
    await new Promise((r) => setTimeout(r, 50));
    ephemeral.ws.close();
    await new Promise((r) => setTimeout(r, 100));

    const res = await httpRequest(port, "/_railgate/api/tunnels");
    const data = JSON.parse(res.body.toString());
    expect(data.active.some((t: { subdomain: string }) => t.subdomain === "gone")).toBe(false);
    const closed = data.history.find((t: { subdomain: string }) => t.subdomain === "gone");
    expect(closed).toBeTruthy();
    expect(closed.closedAt).toBeTypeOf("number");
  });
});
