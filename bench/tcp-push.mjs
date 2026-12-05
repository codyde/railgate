// Push a fixed number of bytes through a TCP tunnel as fast as possible.
// Usage: node tcp-push.mjs <host> <port> <bytes>
// Exits 0 and prints JSON {bytes, duration_ms, throughput_mb_s, errors}.
// The sink is expected to read (and discard) data. If it echoes, we read and
// discard the echo so the write path never stalls on an unread receive buffer.
import net from "node:net";

const [host, portArg, bytesArg] = process.argv.slice(2);
const port = Number(portArg);
const total = Number(bytesArg);

if (!host || !Number.isFinite(port) || !Number.isFinite(total) || total <= 0) {
  console.error("usage: tcp-push.mjs <host> <port> <bytes>");
  process.exit(2);
}

const chunk = Buffer.alloc(1 << 20, 0x61); // 1 MiB
let sent = 0;
let errors = 0;
const started = process.hrtime.bigint();
let finished = false;

function finish(code) {
  if (finished) return;
  finished = true;
  const short = sent < total;
  if (short) {
    errors++;
    console.error(`[tcp-push] short write: ${sent}/${total} bytes`);
  }
  const durationMs = Number(process.hrtime.bigint() - started) / 1e6;
  console.log(
    JSON.stringify({
      bytes: sent,
      requested_bytes: total,
      duration_ms: Number(durationMs.toFixed(3)),
      throughput_mb_s: Number(((sent / 1e6) / (durationMs / 1000)).toFixed(3)),
      errors,
    })
  );
  process.exit(code || (short ? 1 : 0));
}

const socket = net.createConnection({ host, port });
socket.setNoDelay(true);
socket.on("connect", () => {
  const writeMore = () => {
    while (sent < total) {
      const n = Math.min(chunk.length, total - sent);
      sent += n;
      if (!socket.write(chunk.subarray(0, n))) {
        socket.once("drain", writeMore);
        return;
      }
    }
    // All bytes accepted by the kernel; half-close and wait for the peer to
    // finish so in-flight tunnel buffers are flushed before we stop timing.
    socket.end(() => {});
    setTimeout(() => finish(0), 250).unref();
  };
  writeMore();
});
socket.on("data", () => {
  /* discard echo */
});
socket.on("error", (err) => {
  errors++;
  console.error(`[tcp-push] error: ${err.message}`);
  finish(1);
});
socket.on("close", () => finish(errors ? 1 : 0));
setTimeout(() => {
  console.error("[tcp-push] timeout after 300s");
  finish(1);
}, 300_000).unref();
