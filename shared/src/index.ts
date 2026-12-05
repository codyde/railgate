import { randomBytes } from "crypto";
import type { Readable } from "node:stream";

export * from "./rewrite.js";

// ── Protocol overview ──
//
// railgate v2 streams. Control metadata travels as JSON *text* frames; request
// and response bodies (and proxied WebSocket payloads) travel as *binary*
// frames so we avoid base64 overhead and never buffer a whole body in memory.
//
// A single HTTP exchange looks like:
//   relay → client:  request-head, [REQUEST_BODY frames...], request-end
//   client → relay:  response-head, [RESPONSE_BODY frames...], response-end
// Either side may emit request-abort / response-error to tear the exchange down.

type HeaderMap = Record<string, string | string[]>;

// ── Control messages (JSON text frames) ──

/** Client → relay: register a tunnel. */
export interface RegisterMessage {
  type: "register";
  subdomain?: string;
  protocolVersion: number;
  /** Take over the subdomain even if a live tunnel currently holds it. */
  force?: boolean;
}

/** Relay → client: tunnel registered. */
export interface RegisteredMessage {
  type: "registered";
  url: string;
  pathUrl?: string;
  subdomain: string;
}

/** Relay → client: start of an inbound HTTP request. */
export interface RequestHeadMessage {
  type: "request-head";
  id: string;
  method: string;
  path: string;
  headers: HeaderMap;
}

/** Relay → client: the inbound request body is complete. */
export interface RequestEndMessage {
  type: "request-end";
  id: string;
}

/** Relay → client: abandon an in-flight request (timeout, client gone, too large). */
export interface RequestAbortMessage {
  type: "request-abort";
  id: string;
  message?: string;
}

/** Client → relay: start of the response (status + headers). */
export interface ResponseHeadMessage {
  type: "response-head";
  id: string;
  status: number;
  headers: HeaderMap;
}

/** Client → relay: the response body is complete. */
export interface ResponseEndMessage {
  type: "response-end";
  id: string;
}

/** Client → relay: the local service failed before/while responding. */
export interface ResponseErrorMessage {
  type: "response-error";
  id: string;
  status?: number;
  message: string;
}

/**
 * Either direction: the receiver of a body stream has a full downstream write
 * buffer, so the sender must stop emitting frames for this stream id until it
 * receives a matching `flow-resume`.
 *
 * Optional protocol-v2 addition: older peers ignore unknown message types, so
 * a new sender paired with an old receiver (or vice versa) still works — it
 * just loses backpressure on that direction.
 */
export interface FlowPauseMessage {
  type: "flow-pause";
  id: string;
}

/** Either direction: the downstream buffer drained; resume sending frames. */
export interface FlowResumeMessage {
  type: "flow-resume";
  id: string;
}

export interface PingMessage {
  type: "ping";
}

export interface PongMessage {
  type: "pong";
}

export interface ErrorMessage {
  type: "error";
  message: string;
}

/** Relay → client: a non-fatal advisory (e.g. requests escaping the path
 * prefix). The tunnel stays up; the client surfaces it to the user. */
export interface NoticeMessage {
  type: "notice";
  message: string;
  code?: string;
}

// ── WebSocket proxy control messages ──

export interface WsOpenMessage {
  type: "ws-open";
  id: string;
  path: string;
  headers: HeaderMap;
}

export interface WsOpenedMessage {
  type: "ws-opened";
  id: string;
}

export interface WsFailedMessage {
  type: "ws-failed";
  id: string;
  message: string;
}

export interface WsCloseMessage {
  type: "ws-close";
  id: string;
  code?: number;
  reason?: string;
}

/**
 * Coerce a WebSocket close code into one that is valid to *send*.
 *
 * Peers can close with reserved codes like 1005 (no status received) or 1006
 * (abnormal closure). These are valid to receive but throw if you try to send
 * them back through `ws`. We forward the peer's code across the tunnel, so the
 * other end must sanitize before calling `.close(code)` or the process crashes.
 * Mirrors `ws`'s own `isValidStatusCode`; anything invalid falls back to 1000.
 */
export function sanitizeCloseCode(code: number | undefined): number {
  if (
    typeof code === "number" &&
    ((code >= 1000 && code <= 1014 && code !== 1004 && code !== 1005 && code !== 1006) ||
      (code >= 3000 && code <= 4999))
  ) {
    return code;
  }
  return 1000;
}

export type ClientMessage =
  | RegisterMessage
  | ResponseHeadMessage
  | ResponseEndMessage
  | ResponseErrorMessage
  | PongMessage
  | WsOpenedMessage
  | WsFailedMessage
  | WsCloseMessage
  | FlowPauseMessage
  | FlowResumeMessage;

export type ServerMessage =
  | RegisteredMessage
  | RequestHeadMessage
  | RequestEndMessage
  | RequestAbortMessage
  | PingMessage
  | ErrorMessage
  | NoticeMessage
  | WsOpenMessage
  | WsCloseMessage
  | FlowPauseMessage
  | FlowResumeMessage;

export type ControlMessage = ClientMessage | ServerMessage;

// ── Binary body frames ──
//
// Layout: [opcode:1][idLen:1][id:idLen][payload...]
// ids are short ascii strings (request/connection IDs), so a single length
// byte is plenty.

export const FRAME_REQUEST_BODY = 0x01;
export const FRAME_RESPONSE_BODY = 0x02;
export const FRAME_WS_TEXT = 0x03;
export const FRAME_WS_BINARY = 0x04;

export interface DecodedFrame {
  opcode: number;
  id: string;
  payload: Buffer;
}

export function encodeBinaryFrame(
  opcode: number,
  id: string,
  payload: Buffer
): Buffer {
  const idBuf = Buffer.from(id, "ascii");
  if (idBuf.length > 255) throw new Error("frame id too long");
  const header = Buffer.allocUnsafe(2 + idBuf.length);
  header[0] = opcode;
  header[1] = idBuf.length;
  idBuf.copy(header, 2);
  return Buffer.concat([header, payload]);
}

export function decodeBinaryFrame(buf: Buffer): DecodedFrame {
  const opcode = buf[0];
  const idLen = buf[1];
  const id = buf.toString("ascii", 2, 2 + idLen);
  const payload = buf.subarray(2 + idLen);
  return { opcode, id, payload };
}

// ── Streaming helpers ──

/** Cap on a single binary frame's payload so large bodies interleave with
 * other traffic on the shared control socket instead of head-of-line blocking. */
export const BODY_CHUNK_SIZE = 64 * 1024;

/** Pause sources once the socket's outbound buffer passes this mark. */
export const DEFAULT_HIGH_WATER_MARK = 8 * 1024 * 1024;

/** ws.readyState value for OPEN (mirrors the `ws` library constant without
 * importing it into shared). */
export const WS_READY_OPEN = 1;

/** Minimal view of the TCP socket behind a `ws` WebSocket. */
export type UnderlyingSocket = NodeJS.ReadWriteStream & {
  /** Present on net.Socket; typed optional so lightweight doubles can omit it. */
  destroyed?: boolean;
};

/**
 * The TCP socket underneath a `ws` WebSocket. The library exposes it as
 * `_socket` at runtime, but `@types/ws` does not declare it; this typed accessor
 * keeps the cast in one place.
 */
export function underlyingSocket(ws: unknown): UnderlyingSocket | null {
  return (ws as { _socket?: UnderlyingSocket | null })._socket ?? null;
}

export function* chunkBuffer(
  buf: Buffer,
  size = BODY_CHUNK_SIZE
): Generator<Buffer> {
  if (buf.length <= size) {
    yield buf;
    return;
  }
  for (let i = 0; i < buf.length; i += size) {
    yield buf.subarray(i, i + size);
  }
}

/** Fallback poll interval used only when the sink exposes no TCP socket. */
export const DRAIN_POLL_INTERVAL_MS = 25;

/**
 * Pause a readable without letting Node's HTTP parser keep draining its socket
 * into the process. `IncomingMessage.pause()` alone only stops `data` events;
 * on a fast local link the parser can still read ahead by megabytes. Pausing the
 * underlying socket applies real TCP backpressure.
 */
export function pauseReadable(source: Readable): void {
  source.pause();
  const socket = (source as unknown as { socket?: UnderlyingSocket }).socket;
  if (socket && typeof socket.pause === "function" && !socket.destroyed) {
    socket.pause();
  }
}

/** Counterpart to pauseReadable. */
export function resumeReadable(source: Readable): void {
  const socket = (source as unknown as { socket?: UnderlyingSocket }).socket;
  if (socket && typeof socket.resume === "function" && !socket.destroyed) {
    socket.resume();
  }
  source.resume();
}

/** Minimal view of a `ws` WebSocket used for sending binary frames. */
export interface FrameSink {
  send(data: Buffer | Uint8Array): void;
  bufferedAmount: number;
  readyState: number;
  /**
   * The TCP socket underneath a `ws` WebSocket (the library exposes it as
   * `_socket`). Optional so tests and other sinks can omit it; when absent we
   * fall back to polling `bufferedAmount`.
   */
  _socket?: UnderlyingSocket | null;
}

export interface StreamFramesOptions {
  highWaterMark?: number;
  /** Abort once the cumulative body size exceeds this many bytes. */
  maxBytes?: number;
  /** Called once if maxBytes is exceeded; the source is destroyed afterward. */
  onLimitExceeded?: () => void;
}

/**
 * Wait until `sink` has room again, then call `done`.
 *
 * Prefers the socket's `'drain'` event so we wake up exactly when the kernel /
 * ws sender buffer empties instead of polling every 25 ms. `ws` may keep bytes
 * in its own sender queue after the socket drains (it flushes them *on*
 * drain), so a single drain is not always enough — if `bufferedAmount` is
 * still above the mark we arm the listener again. Sinks without an exposed
 * socket (test doubles) keep the small polling fallback.
 */
function waitForDrain(sink: FrameSink, hwm: number, done: () => void): void {
  const socket = sink._socket;
  if (!socket || typeof socket.once !== "function") {
    const timer = setInterval(() => {
      if (sink.readyState !== WS_READY_OPEN || sink.bufferedAmount <= hwm) {
        clearInterval(timer);
        done();
      }
    }, DRAIN_POLL_INTERVAL_MS);
    return;
  }

  let settled = false;
  const cleanup = () => {
    socket.removeListener("drain", onDrain);
    socket.removeListener("close", onGone);
    socket.removeListener("error", onGone);
  };
  const finish = () => {
    if (settled) return;
    settled = true;
    cleanup();
    done();
  };
  const onGone = () => finish();
  const onDrain = () => {
    if (settled) return;
    if (sink.readyState === WS_READY_OPEN && sink.bufferedAmount > hwm) {
      socket.once("drain", onDrain);
      return;
    }
    finish();
  };

  socket.once("drain", onDrain);
  socket.once("close", onGone);
  socket.once("error", onGone);
}

/**
 * Pipe a Readable body into chunked binary frames on `sink`, applying simple
 * backpressure (pause the source until the socket drains) and an optional size
 * limit. Calls `onEnd` when the source ends normally.
 */
export function streamBodyFrames(
  source: Readable,
  sink: FrameSink,
  opcode: number,
  id: string,
  onEnd: () => void,
  options: StreamFramesOptions = {}
): void {
  const hwm = options.highWaterMark ?? DEFAULT_HIGH_WATER_MARK;
  let total = 0;
  let aborted = false;
  let waitingForDrain = false;

  const maybePause = () => {
    if (aborted || waitingForDrain) return;
    if (sink.readyState !== WS_READY_OPEN) return;
    if (sink.bufferedAmount <= hwm) return;

    waitingForDrain = true;
    pauseReadable(source);
    waitForDrain(sink, hwm, () => {
      waitingForDrain = false;
      if (aborted) return;
      if (sink.readyState !== WS_READY_OPEN) return;
      resumeReadable(source);
    });
  };

  source.on("data", (chunk: Buffer) => {
    if (aborted) return;

    if (options.maxBytes !== undefined) {
      total += chunk.length;
      if (total > options.maxBytes) {
        aborted = true;
        options.onLimitExceeded?.();
        source.destroy();
        return;
      }
    }

    for (const piece of chunkBuffer(chunk)) {
      if (sink.readyState !== WS_READY_OPEN) return;
      sink.send(encodeBinaryFrame(opcode, id, piece));
    }

    maybePause();
  });

  source.once("end", () => {
    if (!aborted) onEnd();
  });
}

// ── Header hygiene ──

/** Connection-specific headers that must not be forwarded by a proxy
 * (RFC 7230 §6.1). */
export const HOP_BY_HOP_HEADERS = [
  "connection",
  "keep-alive",
  "proxy-authenticate",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
] as const;

/**
 * Strip hop-by-hop headers from a header map in place, including any headers
 * explicitly listed in the `Connection` header. Mutates and returns the map.
 */
export function stripHopByHopHeaders(
  headers: Record<string, string | string[]>
): Record<string, string | string[]> {
  const connection = headers["connection"];
  if (connection) {
    const listed = (Array.isArray(connection) ? connection.join(",") : connection)
      .split(",")
      .map((t) => t.trim().toLowerCase())
      .filter(Boolean);
    for (const name of listed) delete headers[name];
  }
  for (const name of HOP_BY_HOP_HEADERS) delete headers[name];
  return headers;
}

// ── Helpers ──

export function generateSubdomain(): string {
  return randomBytes(4).toString("hex");
}

export function parseMessage(data: string): ControlMessage {
  return JSON.parse(data);
}

export function serializeMessage(msg: ControlMessage): string {
  return JSON.stringify(msg);
}

export const CONTROL_PATH = "/_tunnel/connect";

export const HEARTBEAT_INTERVAL_MS = 10_000;

export const PROTOCOL_VERSION = 2;

export const WHOAMI_PATH = "/_railgate/whoami";
