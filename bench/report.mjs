// Merge the scenario fragments collected by run.sh into the final benchmark
// document and print a compact human-readable table.
//
// Usage: node report.mjs <tmpdir>
// The tmpdir contains meta.json and scenarios/<name>.json written by run.sh.
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const dir = process.argv[2];
if (!dir) {
  console.error("usage: node report.mjs <tmpdir>");
  process.exit(2);
}

const meta = JSON.parse(fs.readFileSync(path.join(dir, "meta.json"), "utf8"));
const scenarioDir = path.join(dir, "scenarios");

const ORDER = [
  "idle_rss",
  "small_get_c50",
  "small_get_c200",
  "post_256k_c20",
  "big_10mb_c10",
  "html_pathmode_c10",
  "slow_consumers",
  "direct_upstream_small_get_c50",
  "websocket_echo",
  "tcp_throughput",
];

const scenarios = {};
for (const file of fs.readdirSync(scenarioDir)) {
  if (!file.endsWith(".json")) continue;
  const name = file.slice(0, -".json".length);
  scenarios[name] = JSON.parse(
    fs.readFileSync(path.join(scenarioDir, file), "utf8")
  );
}

const orderedNames = [
  ...ORDER.filter((n) => n in scenarios),
  ...Object.keys(scenarios)
    .filter((n) => !ORDER.includes(n))
    .sort(),
];

const cpus = os.cpus();
const host = {
  cpus: cpus.length,
  kernel: os.release(),
  model: (cpus[0]?.model || "unknown").trim(),
  arch: process.arch,
  total_mem_mb: Math.round(os.totalmem() / 1024 / 1024),
  node: process.version,
};

const doc = {
  label: meta.label,
  timestamp: meta.timestamp,
  host,
  startup_ms: meta.startup_ms,
  config: {
    duration_s: meta.duration_s,
    warmup_s: meta.warmup_s,
    ports: meta.ports,
    tcp_bytes: meta.tcp_bytes,
    slow: meta.slow,
    pinning: meta.pinning,
    oha: meta.oha,
    commands: meta.commands,
  },
  scenarios,
};
// Keep insertion order deterministic even for stringify consumers.
doc.scenarios = Object.fromEntries(
  orderedNames.map((name) => [name, scenarios[name]])
);

fs.writeFileSync(meta.out, JSON.stringify(doc, null, 2) + "\n");

// ── Human table ─────────────────────────────────────────────────────────────
const n = (v) => (typeof v === "number" && Number.isFinite(v) ? v : null);
const fixed = (v, d) => (n(v) == null ? "-" : v.toFixed(d));
const int = (v) => (n(v) == null ? "-" : String(Math.round(v)));
const pad = (s, w) => String(s).padEnd(w);

function cpuCell(s) {
  if (n(s.relay_cpu_ms_per_mb) != null && n(s.throughput_mb_s) != null)
    return `${fixed(s.relay_cpu_ms_per_mb, 2)} ms/MB`;
  if (n(s.relay_cpu_ms_per_req) != null)
    return `${fixed(s.relay_cpu_ms_per_req, 3)} ms/r`;
  if (n(s.relay_cpu_ms) != null) return `${fixed(s.relay_cpu_ms, 0)} ms tot`;
  return "-";
}

function clientCpuCell(s) {
  if (n(s.client_cpu_ms_per_mb) != null && n(s.throughput_mb_s) != null)
    return `${fixed(s.client_cpu_ms_per_mb, 2)} ms/MB`;
  if (n(s.client_cpu_ms_per_req) != null)
    return `${fixed(s.client_cpu_ms_per_req, 3)} ms/r`;
  if (n(s.client_cpu_ms) != null) return `${fixed(s.client_cpu_ms, 0)} ms tot`;
  return "-";
}

function rssCell(s, side) {
  const peak = n(s[`${side}_peak_rss_kb`]);
  const growth = n(s[`${side}_rss_growth_kb`]);
  const idle = n(s[`${side}_rss_kb`]);
  if (s.type === "slow_consumers")
    return growth == null ? "-" : `+${int(growth)} KB`;
  if (peak != null) return `${int(peak)} KB`;
  if (idle != null) return `${int(idle)} KB`;
  return "-";
}

function rpsCell(s) {
  if (s.type === "slow_consumers")
    return `${s.completed ?? "?"}/${s.concurrency ?? "?"}`;
  return fixed(s.requests_per_sec, 1);
}

function mbpsCell(s) {
  if (n(s.throughput_mb_s) != null) return fixed(s.throughput_mb_s, 1);
  if (s.type === "slow_consumers" && n(s.bytes_downloaded) != null)
    return `${(s.bytes_downloaded / 1e6).toFixed(1)} MB tot`;
  return "-";
}

console.log("");
console.log(
  `label: ${doc.label}   host: ${host.cpus} vCPU ${host.model}   kernel: ${host.kernel}`
);
const pin = meta.pinning?.enabled
  ? `relay=cpu${meta.pinning.relay} client=cpu${meta.pinning.client} upstream=cpu${meta.pinning.upstream} loadgen=cpu${meta.pinning.loadgen}`
  : "disabled";
console.log(
  `duration: ${meta.duration_s}s  warmup: ${meta.warmup_s}s  startup: ${meta.startup_ms}ms  pinning: ${pin}`
);
console.log("");

const header = [
  pad("scenario", 30),
  pad("req/s", 11),
  pad("p50ms", 8),
  pad("p99ms", 8),
  pad("err", 5),
  pad("relay CPU", 14),
  pad("client CPU", 14),
  pad("relay RSS", 12),
  pad("client RSS", 12),
  pad("MB/s", 9),
];
console.log(header.join(" "));
console.log("-".repeat(header.join(" ").length));

for (const name of orderedNames) {
  const s = scenarios[name];
  if (s.skipped) {
    console.log(`${pad(name, 30)} skipped: ${s.reason}`);
    continue;
  }
  const row = [
    pad(name, 30),
    pad(rpsCell(s), 11),
    pad(fixed(s.p50_ms, 2), 8),
    pad(fixed(s.p99_ms, 2), 8),
    pad(int(s.errors), 5),
    pad(cpuCell(s), 14),
    pad(clientCpuCell(s), 14),
    pad(rssCell(s, "relay"), 12),
    pad(rssCell(s, "client"), 12),
    pad(mbpsCell(s), 9),
  ];
  console.log(row.join(" "));
}

const aborted = Object.entries(scenarios)
  .filter(([, s]) => n(s.aborted_requests) > 0)
  .map(([name, s]) => `${name}=${s.aborted_requests}`);
if (aborted.length) {
  console.log("");
  console.log(
    `note: oha aborted in-flight requests at the duration deadline: ${aborted.join(", ")}`
  );
}
console.log("");
console.log(
  `wrote ${meta.out}  (${Object.keys(scenarios).length} scenarios, ${process.arch})`
);
