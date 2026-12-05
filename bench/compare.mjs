// Compare two bench/run.sh result documents.
//
// Usage: node bench/compare.mjs before.json after.json [--out summary.json]
//
// Prints a markdown table of key metrics. "factor" is the improvement ratio
// (after vs before in the direction that is better), so >1 means the rewrite
// improved the metric and <1 means it regressed. Writes the dashboard-friendly
// array to --out, defaulting to <after>.compare.json.
import fs from "node:fs";
import path from "node:path";

const argv = process.argv.slice(2);
let outPath = null;
const positional = [];
for (let i = 0; i < argv.length; i++) {
  if (argv[i] === "--out") {
    outPath = argv[++i];
  } else if (argv[i] === "-h" || argv[i] === "--help") {
    console.log(
      "usage: node bench/compare.mjs before.json after.json [--out summary.json]"
    );
    process.exit(0);
  } else {
    positional.push(argv[i]);
  }
}
if (positional.length !== 2) {
  console.error(
    "usage: node bench/compare.mjs before.json after.json [--out summary.json]"
  );
  process.exit(2);
}
const [beforePath, afterPath] = positional;
if (!outPath) {
  outPath =
    afterPath.replace(/\.json$/i, "") + ".compare.json";
}

const before = JSON.parse(fs.readFileSync(beforePath, "utf8"));
const after = JSON.parse(fs.readFileSync(afterPath, "utf8"));

const META = {
  requests_per_sec: { unit: "req/s", better: "higher", digits: 1 },
  p50_ms: { unit: "ms", better: "lower", digits: 2 },
  p99_ms: { unit: "ms", better: "lower", digits: 2 },
  errors: { unit: "errors", better: "lower", digits: 0 },
  throughput_mb_s: { unit: "MB/s", better: "higher", digits: 1 },
  relay_cpu_ms_per_req: { unit: "ms/req", better: "lower", digits: 3 },
  client_cpu_ms_per_req: { unit: "ms/req", better: "lower", digits: 3 },
  relay_cpu_ms_per_mb: { unit: "ms/MB", better: "lower", digits: 3 },
  client_cpu_ms_per_mb: { unit: "ms/MB", better: "lower", digits: 3 },
  relay_cpu_ms: { unit: "ms", better: "lower", digits: 1 },
  client_cpu_ms: { unit: "ms", better: "lower", digits: 1 },
  relay_peak_rss_kb: { unit: "KB", better: "lower", digits: 0 },
  client_peak_rss_kb: { unit: "KB", better: "lower", digits: 0 },
  relay_rss_kb: { unit: "KB", better: "lower", digits: 0 },
  client_rss_kb: { unit: "KB", better: "lower", digits: 0 },
  relay_rss_growth_kb: { unit: "KB", better: "lower", digits: 0 },
  client_rss_growth_kb: { unit: "KB", better: "lower", digits: 0 },
  completed: { unit: "responses", better: "higher", digits: 0 },
  bytes_downloaded: { unit: "bytes", better: "higher", digits: 0 },
  startup_ms: { unit: "ms", better: "lower", digits: 0 },
};

const ORDER = [
  "idle_rss",
  "small_get_c50",
  "small_get_c200",
  "post_256k_c20",
  "big_10mb_c10",
  "html_pathmode_c10",
  "slow_consumers",
  "direct_upstream_small_get_c50",
  "tcp_throughput",
];

function metricsFor(key, scenario) {
  const keys = [];
  if (key === "idle_rss") keys.push("relay_rss_kb", "client_rss_kb");
  else if (scenario.type === "slow_consumers")
    keys.push(
      "relay_rss_growth_kb",
      "client_rss_growth_kb",
      "relay_peak_rss_kb",
      "client_peak_rss_kb",
      "relay_cpu_ms",
      "client_cpu_ms",
      "completed",
      "bytes_downloaded"
    );
  else if (scenario.type === "tcp")
    keys.push(
      "throughput_mb_s",
      "relay_cpu_ms_per_mb",
      "client_cpu_ms_per_mb",
      "relay_peak_rss_kb",
      "client_peak_rss_kb",
      "errors"
    );
  else if (scenario.type === "http") {
    if (scenario.throughput_mb_s != null) keys.push("throughput_mb_s");
    keys.push(
      "requests_per_sec",
      "p50_ms",
      "p99_ms",
      "errors",
      "relay_cpu_ms_per_req",
      "client_cpu_ms_per_req",
      "relay_peak_rss_kb",
      "client_peak_rss_kb"
    );
    if (scenario.relay_cpu_ms_per_mb != null)
      keys.push("relay_cpu_ms_per_mb", "client_cpu_ms_per_mb");
  }
  return keys.filter((k) => META[k]);
}

const num = (v) => (typeof v === "number" && Number.isFinite(v) ? v : null);

function fmt(v, digits) {
  if (v == null) return "n/a";
  if (digits === 0) return String(Math.round(v));
  if (Math.abs(v) >= 1000) return v.toFixed(1);
  return v.toFixed(digits);
}

function fmtFactor(f) {
  if (f == null) return "n/a";
  if (f >= 10) return f.toFixed(1);
  return f.toFixed(2);
}

const rows = [];
const scenarioNames = [
  ...ORDER.filter(
    (k) => before.scenarios[k] && after.scenarios[k]
  ),
  ...Object.keys(after.scenarios)
    .filter((k) => !ORDER.includes(k) && before.scenarios[k])
    .sort(),
];

for (const name of scenarioNames) {
  const b = before.scenarios[name];
  const a = after.scenarios[name];
  if (b.skipped || a.skipped) continue;
  for (const key of metricsFor(name, a)) {
    const meta = META[key];
    const bv = num(b[key]);
    const av = num(a[key]);
    if (bv == null && av == null) continue;

    let factor = null;
    let verdict = "n/a";
    let display = "n/a";
    if (bv != null && av != null) {
      if (bv === 0 && av === 0) {
        factor = 1;
        verdict = "same";
        display = "0 = 0";
      } else if (bv === 0) {
        verdict = meta.better === "higher" ? "better" : "worse";
        display = `${fmt(av, meta.digits)} vs 0 (${verdict})`;
      } else if (av === 0) {
        verdict = meta.better === "lower" ? "better" : "worse";
        display = verdict === "better" ? "0 (better)" : "0 (worse)";
      } else {
        factor = meta.better === "higher" ? av / bv : bv / av;
        if (factor > 1.02) {
          verdict = "better";
          display = `${fmtFactor(factor)}x better`;
        } else if (factor < 0.98) {
          verdict = "worse";
          display = `${fmtFactor(1 / factor)}x worse`;
        } else {
          verdict = "same";
          display = `${fmtFactor(factor)}x`;
        }
      }
    }

    rows.push({
      scenario: name,
      key,
      metric: `${name}.${key}`,
      unit: meta.unit,
      before: bv,
      after: av,
      factor:
        factor == null || !Number.isFinite(factor)
          ? null
          : Number(factor.toFixed(4)),
      better: meta.better,
      verdict,
      display,
      label_before: before.label,
      label_after: after.label,
    });
  }
}

// ── Markdown table ──────────────────────────────────────────────────────────
console.log(
  `# ${after.label} vs ${before.label}\n`
);
console.log(
  `Host: ${after.host?.cpus ?? "?"} vCPU ${after.host?.model ?? ""}; ` +
    `before=${before.timestamp}, after=${after.timestamp}\n`
);
console.log("| Scenario | Metric | Unit | Before | After | Change |");
console.log("| --- | --- | --- | ---: | ---: | --- |");
for (const r of rows) {
  const meta = META[r.key];
  console.log(
    `| ${r.scenario} | ${r.key} | ${r.unit} | ${fmt(r.before, meta.digits)} | ` +
      `${fmt(r.after, meta.digits)} | ${r.display} |`
  );
}

const better = rows.filter((r) => r.verdict === "better").length;
const worse = rows.filter((r) => r.verdict === "worse").length;
const same = rows.filter((r) => r.verdict === "same").length;
console.log(
  `\n${rows.length} metrics: ${better} better, ${worse} worse, ${same} same.`
);
console.log(`\nJSON summary: ${outPath}`);

fs.writeFileSync(outPath, JSON.stringify(rows, null, 2) + "\n");
