#!/usr/bin/env node
// Manual memory measurement for end-to-end backpressure. Not part of the test
// suite.
//
//   node scripts/slow-consumer.mjs [repoRoot]
//
// Starts a relay and a CLI from <repoRoot>/{relay,cli}/dist, serves a 10 MiB
// file from an in-process upstream, then runs 20 throttled (~50 KiB/s)
// downloaders for 8 seconds. Prints relay and CLI RSS before and after.
//
// Run it against this worktree and against an unmodified build to compare:
//   node scripts/slow-consumer.mjs
//   node scripts/slow-consumer.mjs /home/codyde/railgate-worktrees/bench

import { spawn } from "node:child_process";
import { createServer, get } from "node:http";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { once } from "node:events";

const here = dirname(fileURLToPath(import.meta.url));
const root = process.argv[2] || process.env.RAILGATE_ROOT || join(here, "..");
// Allow mixing builds (e.g. old relay + new CLI) for compatibility checks.
const relayRoot = process.env.RELAY_ROOT || root;
const cliRoot = process.env.CLI_ROOT || root;
const TOKEN = "bench-token";
const SUBDOMAIN = "slow";
const BODY_BYTES = 10 * 1024 * 1024;
const CHUNK_BYTES = 64 * 1024;
const DOWNLOADERS = Number(process.env.DOWNLOADERS || 20);
const RATE_BYTES_PER_SEC = Number(process.env.RATE || 50 * 1024);
const DURATION_MS = Number(process.env.DURATION_MS || 8_000);

const children = [];
let upstream;
const downloads = [];

function log(msg) {
  console.log(msg);
}

function rssMb(pid) {
  try {
    const status = readFileSync(`/proc/${pid}/status`, "utf8");
    const match = status.match(/^VmRSS:\s+(\d+)\s+kB$/m);
    return match ? Number(match[1]) / 1024 : NaN;
  } catch {
    return NaN;
  }
}

function listen(server) {
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => resolve(server.address().port));
  });
}

function getJson(port, path, timeoutMs = 1_000) {
  return new Promise((resolve, reject) => {
    const req = get({ hostname: "127.0.0.1", port, path, timeout: timeoutMs }, (res) => {
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => {
        try {
          resolve(JSON.parse(Buffer.concat(chunks).toString()));
        } catch (err) {
          reject(err);
        }
      });
    });
    req.on("timeout", () => req.destroy(new Error("timeout")));
    req.on("error", reject);
  });
}

async function waitForTunnel(port, deadline) {
  while (Date.now() < deadline) {
    try {
      const data = await getJson(port, "/_railgate/api/tunnels");
      if ((data.active || []).some((t) => t.subdomain === SUBDOMAIN)) return true;
    } catch {
      // relay not listening yet
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  return false;
}

/** One throttled downloader: after each chunk, pause for chunk/rate seconds. */
function startDownload(port) {
  return new Promise((resolve) => {
    const stats = { bytes: 0, status: 0, done: false };
    const req = get(
      { hostname: "127.0.0.1", port, path: `/_t/${SUBDOMAIN}/file` },
      (res) => {
        stats.status = res.statusCode || 0;
        res.on("data", (chunk) => {
          stats.bytes += chunk.length;
          // Pause at the TCP level too: IncomingMessage.pause() alone leaves
          // Node's HTTP parser free to drain the socket into its own buffer,
          // which would hide the backpressure we are trying to measure.
          res.socket?.pause();
          res.pause();
          const delay = Math.max(1, (chunk.length / RATE_BYTES_PER_SEC) * 1000);
          setTimeout(() => {
            res.socket?.resume();
            res.resume();
          }, delay);
        });
        res.on("end", () => {
          stats.done = true;
          resolve(stats);
        });
        res.on("error", () => resolve(stats));
        res.on("close", () => resolve(stats));
      }
    );
    req.on("error", () => resolve(stats));
    downloads.push({ req, stats });
  });
}

async function main() {
  const relayEntry = join(relayRoot, "relay", "dist", "index.js");
  const cliEntry = join(cliRoot, "cli", "dist", "index.js");

  // In-process upstream local app. Respects backpressure from the CLI.
  const chunk = Buffer.alloc(CHUNK_BYTES, 0x61);
  upstream = createServer(async (req, res) => {
    if (req.url !== "/file") {
      res.writeHead(404).end("not found");
      return;
    }
    req.resume();
    res.writeHead(200, {
      "Content-Type": "application/octet-stream",
      "Content-Length": String(BODY_BYTES),
    });
    let sent = 0;
    while (sent < BODY_BYTES && !res.destroyed) {
      const n = Math.min(CHUNK_BYTES, BODY_BYTES - sent);
      const buf = n === CHUNK_BYTES ? chunk : chunk.subarray(0, n);
      if (!res.write(buf)) await once(res, "drain").catch(() => {});
      sent += n;
    }
    res.end();
  });
  const upstreamPort = await listen(upstream);

  const relayPort = await new Promise((resolve) => {
    const probe = createServer();
    probe.listen(0, "127.0.0.1", () => {
      const port = probe.address().port;
      probe.close(() => resolve(port));
    });
  });

  log(`root:     ${root}`);
  log(`upstream: 127.0.0.1:${upstreamPort} (${BODY_BYTES / 1024 / 1024} MiB)`);
  log(`relay:    127.0.0.1:${relayPort}`);

  const relay = spawn(process.execPath, [relayEntry], {
    cwd: relayRoot,
    env: {
      ...process.env,
      PORT: String(relayPort),
      BASE_DOMAIN: "127.0.0.1",
      PROTOCOL: "http",
      RAILGATE_TOKEN: TOKEN,
    },
    stdio: ["ignore", "ignore", "inherit"],
  });
  children.push(relay);

  const cli = spawn(
    process.execPath,
    [
      cliEntry,
      "http",
      String(upstreamPort),
      "--relay",
      `http://127.0.0.1:${relayPort}`,
      "--token",
      TOKEN,
      "--subdomain",
      SUBDOMAIN,
    ],
    { cwd: cliRoot, env: process.env, stdio: ["ignore", "ignore", "inherit"] }
  );
  children.push(cli);

  const registered = await waitForTunnel(relayPort, Date.now() + 15_000);
  if (!registered) {
    throw new Error("tunnel did not register within 15s");
  }

  // Let startup allocations settle.
  await new Promise((r) => setTimeout(r, 500));

  const relayBefore = rssMb(relay.pid);
  const cliBefore = rssMb(cli.pid);
  log("");
  log(`before   relay ${relayBefore.toFixed(1)} MB   cli ${cliBefore.toFixed(1)} MB`);

  const startedAt = Date.now();
  for (let i = 0; i < DOWNLOADERS; i++) startDownload(relayPort);
  await new Promise((r) => setTimeout(r, DURATION_MS));

  const relayAfter = rssMb(relay.pid);
  const cliAfter = rssMb(cli.pid);
  const bytes = downloads.reduce((n, d) => n + d.stats.bytes, 0);

  log(
    `after ${(DURATION_MS / 1000).toFixed(0)}s   relay ${relayAfter.toFixed(1)} MB   cli ${cliAfter.toFixed(1)} MB`
  );
  log(
    `delta    relay ${(relayAfter - relayBefore).toFixed(1)} MB   cli ${(cliAfter - cliBefore).toFixed(1)} MB`
  );
  log(
    `read by visitors: ${(bytes / 1024 / 1024).toFixed(1)} MiB of ` +
      `~${((DOWNLOADERS * BODY_BYTES) / 1024 / 1024).toFixed(0)} MiB offered`
  );
  log(`started requests: ${downloads.length}, elapsed ${Date.now() - startedAt} ms`);
}

function cleanup() {
  for (const d of downloads) d.req.destroy();
  for (const child of children) {
    try {
      child.kill("SIGKILL");
    } catch {
      // already gone
    }
  }
  upstream?.close();
}

main()
  .catch((err) => {
    console.error(err);
    process.exitCode = 1;
  })
  .finally(() => {
    cleanup();
    setTimeout(() => process.exit(process.exitCode || 0), 100).unref();
  });
