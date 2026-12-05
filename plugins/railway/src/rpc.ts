import type { Readable, Writable } from "node:stream";

export type JsonRpcId = string | number;

export interface JsonRpcRequest {
  jsonrpc: "2.0";
  id: JsonRpcId;
  method: string;
  params?: unknown;
}

export interface JsonRpcNotification {
  jsonrpc: "2.0";
  method: string;
  params?: unknown;
}

export type JsonRpcHandler = (params: any) => unknown | Promise<unknown>;
export type JsonRpcNotificationHandler = (
  params: any
) => void | Promise<void>;

export interface JsonRpcErrorShape {
  code: number;
  message: string;
  data?: unknown;
}

/** A JSON-RPC error that a handler can throw to control the wire response. */
export class RpcError extends Error {
  readonly code: number;
  readonly data?: unknown;

  constructor(code: number, message: string, data?: unknown) {
    super(message);
    this.name = "RpcError";
    this.code = code;
    this.data = data;
  }
}

interface PendingRequest {
  resolve: (value: unknown) => void;
  reject: (err: Error) => void;
  timer?: ReturnType<typeof setTimeout>;
}

export interface JsonRpcPeerOptions {
  /** Called when a notification handler throws. Defaults to stderr logging. */
  onNotificationError?: (err: unknown, method: string) => void;
}

function keyOf(id: JsonRpcId): string {
  return `${typeof id}:${String(id)}`;
}

/**
 * A line-delimited JSON-RPC 2.0 peer.
 *
 * Handles requests in both directions, id correlation for concurrent requests,
 * notifications, and automatic method-not-found responses. Requests are
 * dispatched concurrently; responses may therefore be written out of order,
 * which is exactly what JSON-RPC ids are for.
 */
export class JsonRpcPeer {
  private readonly pending = new Map<string, PendingRequest>();
  private readonly handlers = new Map<string, JsonRpcHandler>();
  private notificationHandler?: JsonRpcNotificationHandler;
  private buffer = "";
  private nextId = 1;
  private closed = false;
  private writeChain: Promise<void> = Promise.resolve();
  private readonly onNotificationError: (err: unknown, method: string) => void;

  constructor(
    private readonly input: Readable,
    private readonly output: Writable,
    opts: JsonRpcPeerOptions = {}
  ) {
    this.onNotificationError =
      opts.onNotificationError ??
      ((err, method) => {
        // Diagnostics belong on stderr; stdout is protocol-only.
        console.error(`railgate plugin: notification ${method} failed:`, err);
      });

    if (typeof this.input.setEncoding === "function") {
      this.input.setEncoding("utf8");
    }
    this.input.on("data", (chunk: string | Buffer) => {
      this.receive(chunk.toString());
    });
    this.input.on("end", () => {
      this.failPending(new RpcError(-32000, "plugin connection closed"));
    });
    this.input.on("error", (err) => {
      this.failPending(err instanceof Error ? err : new Error(String(err)));
    });
    this.output.on("error", (err) => {
      this.failPending(err instanceof Error ? err : new Error(String(err)));
    });
  }

  handle(method: string, handler: JsonRpcHandler): this {
    this.handlers.set(method, handler);
    return this;
  }

  onNotification(handler: JsonRpcNotificationHandler): this {
    this.notificationHandler = handler;
    return this;
  }

  request<T = unknown>(
    method: string,
    params?: unknown,
    opts: { timeoutMs?: number } = {}
  ): Promise<T> {
    if (this.closed) {
      return Promise.reject(
        new RpcError(-32000, "plugin connection is closed")
      );
    }
    const id = this.nextId++;
    const key = keyOf(id);
    return new Promise<T>((resolve, reject) => {
      const pending: PendingRequest = {
        resolve: (value) => resolve(value as T),
        reject,
      };
      if (opts.timeoutMs && opts.timeoutMs > 0) {
        pending.timer = setTimeout(() => {
          this.pending.delete(key);
          reject(
            new RpcError(
              -32000,
              `Request ${method} timed out after ${opts.timeoutMs}ms`
            )
          );
        }, opts.timeoutMs);
      }
      this.pending.set(key, pending);
      this.write({
        jsonrpc: "2.0",
        id,
        method,
        ...(params === undefined ? {} : { params }),
      });
    });
  }

  notify(method: string, params?: unknown): void {
    this.write({
      jsonrpc: "2.0",
      method,
      ...(params === undefined ? {} : { params }),
    });
  }

  respond(id: JsonRpcId, result: unknown): void {
    this.write({ jsonrpc: "2.0", id, result: result ?? null });
  }

  respondError(
    id: JsonRpcId,
    code: number,
    message: string,
    data?: unknown
  ): void {
    const error: JsonRpcErrorShape = { code, message };
    if (data !== undefined) error.data = data;
    this.write({ jsonrpc: "2.0", id, error });
  }

  /** Resolves once every queued write has flushed through the output stream. */
  onIdle(): Promise<void> {
    return this.writeChain;
  }

  /** Stop accepting requests and reject anything still waiting for a reply. */
  dispose(err: Error = new RpcError(-32000, "plugin connection closed")): void {
    this.closed = true;
    this.failPending(err);
  }

  private receive(chunk: string): void {
    this.buffer += chunk;
    let newline = this.buffer.indexOf("\n");
    while (newline !== -1) {
      const line = this.buffer.slice(0, newline).replace(/\r$/, "");
      this.buffer = this.buffer.slice(newline + 1);
      if (line.trim()) this.dispatchLine(line);
      newline = this.buffer.indexOf("\n");
    }
  }

  private dispatchLine(line: string): void {
    let message: any;
    try {
      message = JSON.parse(line);
    } catch {
      this.writeError(null, -32700, "Parse error");
      return;
    }
    if (!message || typeof message !== "object" || Array.isArray(message)) {
      this.writeError(null, -32600, "Invalid Request");
      return;
    }

    const hasMethod = typeof message.method === "string";
    const hasId = message.id !== undefined && message.id !== null;

    if (hasMethod) {
      if (hasId) {
        void this.dispatchRequest(
          message.id as JsonRpcId,
          message.method,
          message.params
        );
      } else {
        void this.dispatchNotification(message.method, message.params);
      }
      return;
    }

    if (hasId && ("result" in message || "error" in message)) {
      this.settle(message);
      return;
    }

    this.writeError(
      hasId ? (message.id as JsonRpcId) : null,
      -32600,
      "Invalid Request"
    );
  }

  private async dispatchRequest(
    id: JsonRpcId,
    method: string,
    params: unknown
  ): Promise<void> {
    const handler = this.handlers.get(method);
    if (!handler) {
      this.respondError(id, -32601, `Method not found: ${method}`);
      return;
    }
    try {
      const result = await handler(params ?? {});
      this.respond(id, result);
    } catch (err) {
      if (err instanceof RpcError) {
        this.respondError(id, err.code, err.message, err.data);
      } else {
        this.respondError(
          id,
          -32603,
          err instanceof Error ? err.message : String(err)
        );
      }
    }
  }

  private async dispatchNotification(
    method: string,
    params: unknown
  ): Promise<void> {
    if (!this.notificationHandler) return;
    try {
      await this.notificationHandler({
        method,
        params: params ?? {},
      });
    } catch (err) {
      this.onNotificationError(err, method);
    }
  }

  private settle(message: any): void {
    if (message.id === undefined || message.id === null) return;
    const key = keyOf(message.id);
    const pending = this.pending.get(key);
    if (!pending) return;
    this.pending.delete(key);
    if (pending.timer) clearTimeout(pending.timer);

    if (message.error) {
      const e = message.error;
      pending.reject(
        new RpcError(
          typeof e.code === "number" ? e.code : -32603,
          typeof e.message === "string" ? e.message : "JSON-RPC error",
          e.data
        )
      );
    } else {
      pending.resolve(message.result);
    }
  }

  private failPending(err: Error): void {
    this.closed = true;
    for (const [key, pending] of this.pending) {
      if (pending.timer) clearTimeout(pending.timer);
      this.pending.delete(key);
      pending.reject(err);
    }
  }

  private writeError(
    id: JsonRpcId | null,
    code: number,
    message: string
  ): void {
    this.write({ jsonrpc: "2.0", id, error: { code, message } });
  }

  private write(message: unknown): void {
    if (this.closed) return;
    let line: string;
    try {
      line = JSON.stringify(message) + "\n";
    } catch (err) {
      this.onNotificationError(err, "serialize");
      return;
    }

    const write = this.output.write.bind(this.output);
    this.writeChain = this.writeChain
      .then(
        () =>
          new Promise<void>((resolve) => {
            try {
              write(line, () => resolve());
            } catch {
              resolve();
            }
          })
      )
      .catch(() => {
        // A broken pipe is not recoverable here; pending requests get failed
        // by the output error listener.
      });
  }
}
