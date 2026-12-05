// Benchmark upstream app. Mirrors the routes used by the ad-hoc benchmark:
//   GET /      small text response
//   GET /big   10 MiB binary body
//   GET /html  ~1 MB HTML with root-absolute links
//   POST *     drains the body and echoes the byte count
// plus a TCP sink on BENCH_TCP_PORT (default 5000) used by the TCP tunnel
// throughput test. The sink counts bytes and discards them; set
// BENCH_TCP_ECHO=1 to echo the data back instead (the throughput pusher reads
// and discards the echo, so either mode works, but sink is faster).
import http from "node:http";
import net from "node:net";

const HTTP_PORT = Number(process.env.BENCH_UPSTREAM_PORT || 4000);
const TCP_PORT = Number(process.env.BENCH_TCP_PORT || 5000);
const TCP_ECHO = process.env.BENCH_TCP_ECHO === "1";

const big = Buffer.alloc(10 * 1024 * 1024, 97); // "a" * 10 MiB
const html = Buffer.from(
  "<html><body>" +
    '<a href="/x">x</a><img src="/i.png">'.repeat(20000) +
    "</body></html>"
);

const httpServer = http.createServer((req, res) => {
  const url = (req.url || "/").split("?")[0];

  if (url === "/big") {
    res.writeHead(200, {
      "content-type": "application/octet-stream",
      "content-length": big.length,
    });
    res.end(big);
    return;
  }

  if (url === "/html") {
    res.writeHead(200, {
      "content-type": "text/html; charset=utf-8",
      "content-length": html.length,
    });
    res.end(html);
    return;
  }

  if (req.method === "POST" || req.method === "PUT") {
    let n = 0;
    req.on("data", (c) => {
      n += c.length;
    });
    req.on("end", () => {
      res.writeHead(200, { "content-type": "text/plain" });
      res.end(String(n));
    });
    return;
  }

  res.writeHead(200, { "content-type": "text/plain" });
  res.end("hello world\n");
});

httpServer.listen(HTTP_PORT, () => {
  console.log(
    `[upstream] http on port ${HTTP_PORT} (big=${big.length} html=${html.length})`
  );
});

const tcpServer = net.createServer((socket) => {
  socket.setNoDelay(true);
  // One-byte greeting: lets the harness prove a TCP connection is actually
  // being forwarded end-to-end (the public listener may be up before the
  // tunnel client registers). Throughput clients discard it.
  socket.write("R");
  if (TCP_ECHO) {
    socket.pipe(socket);
  }
  let bytes = 0;
  socket.on("data", (chunk) => {
    bytes += chunk.length;
  });
  socket.on("error", () => {
    /* client aborted; ignore */
  });
  socket.on("close", () => {
    if (bytes > 0) console.log(`[upstream] tcp conn closed after ${bytes} bytes`);
  });
});

tcpServer.listen(TCP_PORT, () => {
  console.log(
    `[upstream] tcp ${TCP_ECHO ? "echo" : "sink"} on port ${TCP_PORT}`
  );
});

function shutdown() {
  httpServer.close();
  tcpServer.close();
  setTimeout(() => process.exit(0), 200).unref();
}
process.on("SIGTERM", shutdown);
process.on("SIGINT", shutdown);
