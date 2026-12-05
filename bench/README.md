# railgate benchmark harness

Reproducible before/after benchmark for the Node → Rust rewrite. `run.sh`
starts an upstream app, a relay, a tunnel client (and an optional TCP client),
runs a fixed set of scenarios while sampling CPU time and peak RSS of the relay
and client, then writes one JSON document and prints a table. `compare.mjs`
turns two result documents into a markdown table and a dashboard-friendly JSON
summary.

Nothing here is specific to Node or Rust: a side is described entirely by the
commands you pass in.

## Requirements

- Linux with `bash`, `node` (tested with 20+), `jq`, `curl`
- [`oha`](https://github.com/hatoo/oha) in `PATH` or `~/.cargo/bin`
  (`cargo install oha`)
- optional but recommended: `taskset` and `setsid` (util-linux), `ss` (iproute2)
- a **clean, otherwise idle** machine. The harness pins processes to CPUs
  0–3 and expects at least 4 vCPUs (on a machine with fewer CPUs pinning is
  disabled and recorded as such).

The reference environment is a 4-vCPU Ubuntu 24.04 VM. Do not trust results
from a loaded desktop — this harness was smoke-tested on one, but only to prove
it works end to end.

## Quick start

The Node baseline is the **`v0.6.0` git tag**, not the current tree (the Node
packages were removed in 0.7). Check it out separately and build it there:

```bash
git worktree add /tmp/railgate-v0.6 v0.6.0
cd /tmp/railgate-v0.6
npm ci && npm run build
mkdir -p bench/results
```

Run the baseline (`--duration 15` is the benchmark setting):

```bash
./bench/run.sh \
  --label node-baseline \
  --relay-cmd "PORT=3900 RAILGATE_TOKEN=t BASE_DOMAIN=localhost:3900 PROTOCOL=http node /tmp/railgate-v0.6/relay/dist/index.js" \
  --client-cmd "node /tmp/railgate-v0.6/cli/dist/index.js http 4000 --relay ws://localhost:3900 --token t --subdomain bench" \
  --duration 15 \
  --out bench/results/before.json
```

Run the Rust build (same env/flags):

```bash
./bench/run.sh \
  --label rust \
  --relay-cmd "PORT=3900 RAILGATE_TOKEN=t BASE_DOMAIN=localhost:3900 PROTOCOL=http railgate serve" \
  --client-cmd "railgate http 4000 --relay ws://localhost:3900 --token t --subdomain bench" \
  --duration 15 \
  --out bench/results/after.json
```

Commands are executed from the directory you invoke `run.sh` from, with
`bash -c "exec env <cmd>"` (no shell operators/pipes; use absolute paths if
you run from elsewhere). Output directories must already exist.

### TCP tunnel

The relay must have TCP ports enabled, and pass a TCP client command:

```bash
./bench/run.sh \
  --label rust-tcp \
  --relay-cmd "PORT=3900 RAILGATE_TOKEN=t BASE_DOMAIN=localhost:3900 PROTOCOL=http RAILGATE_TCP_PORTS=20000-20010 railgate serve" \
  --client-cmd "railgate http 4000 --relay ws://localhost:3900 --token t --subdomain bench" \
  --tcp-client-cmd "railgate tcp 5000 --relay ws://localhost:3900 --token t --remote-port 20001" \
  --duration 15 \
  --out bench/results/after.json
```

The harness waits until a TCP connection to `127.0.0.1:20001` receives the
upstream sink's one-byte greeting (proving the tunnel is registered and
forwarding), pushes `BENCH_TCP_BYTES` (default 1 GiB) to it with
`bench/tcp-push.mjs`, and measures MB/s plus relay/client CPU. The TCP run is
independent of `--duration`.

## Options and environment

```
--label <name>         label in the result document (required)
--relay-cmd "<cmd>"    how to start the relay (required)
--client-cmd "<cmd>"   how to start the HTTP tunnel client (required)
--tcp-client-cmd "<cmd>"  optional TCP tunnel client
--duration <seconds>   measured seconds per HTTP scenario (default 15)
--out <file.json>      result document (required)
```

| Variable | Default | Meaning |
| --- | --- | --- |
| `BENCH_RELAY_PORT` | `3900` | relay port; also used in the `Host` header and URLs |
| `BENCH_UPSTREAM_PORT` | `4000` | upstream HTTP port (client must forward here) |
| `BENCH_TCP_PORT` | `5000` | upstream TCP sink port |
| `BENCH_TCP_REMOTE_PORT` | `20001` | public relay TCP port |
| `BENCH_TCP_BYTES` | `1073741824` | bytes pushed in `tcp_throughput` |
| `BENCH_WARMUP` | `3` | warmup seconds before each measured run |
| `BENCH_SLOW_SECONDS` | `8` | slow-consumer window |
| `BENCH_SLOW_CONCURRENCY` | `20` | slow consumers |
| `BENCH_SLOW_RATE` | `50K` | `curl --limit-rate` |
| `BENCH_SUBDOMAIN` | `bench` | tunnel subdomain |
| `BENCH_TUNNEL_TIMEOUT` | `30` | startup readiness timeout, seconds |
| `BENCH_ONLY` | unset | comma-separated scenario names to run (debugging) |

The relay and upstream ports must be free; the script refuses to start
otherwise. Ports are checked with `ss` when available.

## What runs

Startup order: upstream (HTTP 4000 + TCP 5000) → relay → client. The harness
waits for `curl -H 'Host: bench.localhost:<relay>' /` to return 200, then
records `startup_ms`. Processes are launched via `setsid`/`taskset` so the
recorded PID is the real process (env assignments are handled through `exec
env`); the pid is also the process-group id used for cleanup. A trap always
kills every component (and any load generator/curl still running).

With pinning enabled (≥4 CPUs and `taskset` present): relay on CPU 1, client on
CPU 2, upstream on CPU 3, load generator/curl on CPU 0. The setting is recorded
in `config.pinning`.

Each HTTP scenario does a `BENCH_WARMUP`-second untimed run, then the measured
run. CPU is the delta of `/proc/<pid>/stat` `utime+stime` (converted with
`CLK_TCK`); peak RSS is sampled from `/proc/<pid>/status` `VmRSS` every 200 ms.
CPU is process-only (railgate is a single process per role).

| Scenario | Request |
| --- | --- |
| `idle_rss` | no traffic, 1 s after startup; relay/client RSS in KB |
| `small_get_c50` | `GET /`, 50 connections, `Host: bench.localhost:<port>` |
| `small_get_c200` | same, 200 connections |
| `post_256k_c20` | `POST /` with a 256 KiB body, 20 connections |
| `big_10mb_c10` | `GET /big` (10 MiB), 10 connections; MB/s + ms/MB |
| `html_pathmode_c10` | `GET /_t/bench/html` (~1 MB HTML), no `Host` override, 10 connections; exercises relay HTML rewriting |
| `slow_consumers` | 20 × `curl --limit-rate 50K /big` for 8 s; reports RSS **growth** (peak − baseline) for relay and client — the unbounded-buffering probe |
| `direct_upstream_small_get_c50` | `GET /` straight to the upstream, no tunnel; reference only |
| `tcp_throughput` | 1 GiB to `127.0.0.1:20001`; MB/s + ms/MB (only with `--tcp-client-cmd`) |
| `websocket_echo` | **skipped**: a raw-WS echo load generator is not implemented in v1; recorded in the JSON with a reason |

The slow-consumer scenario warms the streaming path with two slow downloads,
lets buffers settle, then takes the baseline and runs the full 20 for 8 s.
`curl --max-time` ends each transfer; an HTTP 200 line is counted as completed.
Growth is peak minus baseline, so it captures buffering that is released before
the process exits.

Throughput uses the bytes oha reports (`totalData`) over measured wall time,
with MB = 10⁶ bytes. oha aborts in-flight requests when the duration deadline
is reached; those are counted in `aborted_requests`, **not** in `errors`
(status ≥400 plus real transport errors).

## Output

`--out` receives:

```json
{
  "label": "node-baseline",
  "timestamp": "2026-12-05T09:58:28Z",
  "host": { "cpus": 4, "kernel": "6.8.0-...", "model": "..." },
  "startup_ms": 451,
  "config": { "duration_s": 15, "warmup_s": 3, "ports": {}, "pinning": {}, "oha": "oha 1.17.0", "commands": {} },
  "scenarios": {
    "small_get_c50": {
      "type": "http",
      "requests_per_sec": 5992.0,
      "p50_ms": 6.97,
      "p99_ms": 28.04,
      "errors": 0,
      "aborted_requests": 50,
      "relay_cpu_ms_per_req": 0.108,
      "client_cpu_ms_per_req": 0.130,
      "relay_peak_rss_kb": 214596,
      "client_peak_rss_kb": 230680
    },
    "big_10mb_c10": { "throughput_mb_s": 240.2, "relay_cpu_ms_per_mb": 3.36, "...": "..." },
    "slow_consumers": { "relay_rss_growth_kb": 132596, "client_rss_growth_kb": 0, "...": "..." },
    "idle_rss": { "relay_rss_kb": 78236, "client_rss_kb": 81776 },
    "tcp_throughput": { "throughput_mb_s": 937.7, "relay_cpu_ms_per_mb": 0.0, "...": "..." }
  }
}
```

A compact table is printed to stdout; progress goes to stderr. On failure the
script exits non-zero, keeps its temp directory, and prints the last lines of
every component log.

## Comparing before/after

```bash
node bench/compare.mjs bench/results/before.json bench/results/after.json \
  --out bench/results/compare.json
```

Prints a markdown table and writes a JSON array to `--out` (default:
`<after>.compare.json`):

```json
[
  {
    "scenario": "small_get_c50",
    "key": "requests_per_sec",
    "metric": "small_get_c50.requests_per_sec",
    "unit": "req/s",
    "before": 5992.0,
    "after": 18000.0,
    "factor": 3.004,
    "better": "higher",
    "verdict": "better",
    "display": "3.00x better"
  }
]
```

`factor` is the improvement ratio in the direction that is better: for
`better: "higher"` it is `after / before`, for `better: "lower"` it is
`before / after`. Values above 1 mean the rewrite improved the metric; below 1
means it regressed (the markdown table prints the inverse as `Nx worse`). The
required dashboard fields (`metric`, `unit`, `before`, `after`, `factor`,
`better`) are present on every row, plus `scenario`, `key`, `verdict`, and
`display`.

Key metrics included per scenario: requests/sec, p50/p99, errors, per-request
or per-MB relay/client CPU, peak RSS; idle RSS; slow-consumer RSS growth and
peaks; TCP throughput, per-MB CPU, and RSS.

## Notes and limitations

- **WebSocket echo is skipped** in v1 (would need a WS echo upstream and a
  raw-WebSocket load generator).
- oha's output and body-file flags changed across releases; `run.sh` detects
  `--output-format json` / `--json` / `-j` and `--body-path` / `--body-file` /
  `-B` / `-D` from `oha --help`.
- On a pinned CPU, oha 1.17 aborts with its default multi-thread runtime; when
  `--worker-threads` exists the harness passes `--worker-threads 1`. This is
  recorded indirectly through the identical load generator on both sides.
- Peak RSS is sampled at 5 Hz: very short spikes can be missed. The
  slow-consumer number is the reliable buffering signal.
- `slow_consumers` intentionally measures memory, not requests/sec; `completed`
  and `bytes_downloaded` are recorded so a broken run is visible.
- The upstream binds all interfaces (Node's default dual-stack) so clients that
  resolve `localhost` to `::1` still connect; all traffic stays on loopback.
- Proxy environment variables are unset for the benchmark; `curl` also uses
  `--noproxy '*'`.
- The Node baseline has no TCP tunnel command; `tcp_throughput` is skipped
  unless `--tcp-client-cmd` is supplied.
- Run one benchmark at a time on an otherwise idle VM. The harness does not
  adjust CPU frequency, disable turbo, or isolate IRQs.
