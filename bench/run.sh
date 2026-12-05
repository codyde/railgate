#!/usr/bin/env bash
# railgate before/after benchmark harness.
#
# Starts an upstream app, a relay and a tunnel client (plus an optional TCP
# client), then runs a fixed set of load scenarios while sampling CPU time and
# peak RSS of the relay and client processes. Writes one JSON document and
# prints a compact table.
#
# See bench/README.md for usage. Designed for a clean 4-vCPU Ubuntu 24.04 VM
# with node, bash, jq, curl, oha, and (optionally) taskset.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

# ── Defaults / configuration ────────────────────────────────────────────────
LABEL=""
RELAY_CMD=""
CLIENT_CMD=""
TCP_CLIENT_CMD=""
DURATION=15
OUT=""
WARMUP="${BENCH_WARMUP:-3}"
RELAY_PORT="${BENCH_RELAY_PORT:-3900}"
UPSTREAM_PORT="${BENCH_UPSTREAM_PORT:-4000}"
TCP_PORT="${BENCH_TCP_PORT:-5000}"
TCP_REMOTE_PORT="${BENCH_TCP_REMOTE_PORT:-20001}"
TCP_BYTES="${BENCH_TCP_BYTES:-1073741824}" # 1 GiB
SUBDOMAIN="${BENCH_SUBDOMAIN:-bench}"
SLOW_SECONDS="${BENCH_SLOW_SECONDS:-8}"
SLOW_CONCURRENCY="${BENCH_SLOW_CONCURRENCY:-20}"
SLOW_RATE="${BENCH_SLOW_RATE:-50K}"
TUNNEL_READY_TIMEOUT="${BENCH_TUNNEL_TIMEOUT:-30}"

HOST_HEADER="${SUBDOMAIN}.localhost:${RELAY_PORT}"
BASE_URL="http://127.0.0.1:${RELAY_PORT}"
UPSTREAM_URL="http://127.0.0.1:${UPSTREAM_PORT}"

# ── CLI ─────────────────────────────────────────────────────────────────────
usage() {
  cat >&2 <<EOF
usage: bench/run.sh --label <name> --relay-cmd "<cmd>" --client-cmd "<cmd>" \\
                    [--tcp-client-cmd "<cmd>"] [--duration 15] --out <file.json>

environment:
  BENCH_RELAY_PORT       relay port            (default 3900)
  BENCH_UPSTREAM_PORT    upstream HTTP port    (default 4000)
  BENCH_TCP_PORT         upstream TCP port     (default 5000)
  BENCH_TCP_REMOTE_PORT  relay TCP port        (default 20001)
  BENCH_TCP_BYTES        bytes pushed in tcp_throughput (default 1 GiB)
  BENCH_WARMUP           warmup seconds per scenario (default 3)
  BENCH_SLOW_SECONDS     slow-consumer window  (default 8)
  BENCH_SLOW_CONCURRENCY slow consumers        (default 20)
  BENCH_SLOW_RATE        curl --limit-rate     (default 50K)
  BENCH_ONLY             comma-separated scenario names to run (default: all)
EOF
}

die() {
  echo "ERROR: $*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --label) LABEL="${2:-}"; shift 2 ;;
    --relay-cmd) RELAY_CMD="${2:-}"; shift 2 ;;
    --client-cmd) CLIENT_CMD="${2:-}"; shift 2 ;;
    --tcp-client-cmd) TCP_CLIENT_CMD="${2:-}"; shift 2 ;;
    --duration) DURATION="${2:-}"; shift 2 ;;
    --out) OUT="${2:-}"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) die "unknown argument: $1 (try --help)" ;;
  esac
done

[[ -n "$LABEL" ]] || die "--label is required"
[[ -n "$RELAY_CMD" ]] || die "--relay-cmd is required"
[[ -n "$CLIENT_CMD" ]] || die "--client-cmd is required"
[[ -n "$OUT" ]] || die "--out is required"
[[ "$DURATION" =~ ^[0-9]+$ ]] && (( DURATION >= 1 )) || die "--duration must be a positive integer"
[[ "$WARMUP" =~ ^[0-9]+$ ]] || die "BENCH_WARMUP must be an integer"
[[ "$SLOW_SECONDS" =~ ^[0-9]+$ ]] || die "BENCH_SLOW_SECONDS must be an integer"
[[ "$TCP_BYTES" =~ ^[0-9]+$ ]] && (( TCP_BYTES >= 1 )) || die "BENCH_TCP_BYTES must be a positive integer"

case "$OUT" in
  /*) OUT_ABS="$OUT" ;;
  *) OUT_ABS="$(pwd)/$OUT" ;;
esac
OUT_DIR="$(dirname "$OUT_ABS")"
[[ -d "$OUT_DIR" ]] || die "output directory does not exist: $OUT_DIR"
[[ -w "$OUT_DIR" ]] || die "output directory is not writable: $OUT_DIR"

WANT=",${BENCH_ONLY:-},"
want() { [[ "$WANT" == ",," || "$WANT" == *",$1,"* ]]; }

# Localhost only; never let a proxy intercept benchmark traffic.
unset http_proxy https_proxy HTTP_PROXY HTTPS_PROXY ALL_PROXY all_proxy

command -v node >/dev/null || die "node not found"
command -v jq >/dev/null || die "jq not found"
command -v curl >/dev/null || die "curl not found"
if ! command -v oha >/dev/null && [[ -x "$HOME/.cargo/bin/oha" ]]; then
  PATH="$HOME/.cargo/bin:$PATH"
fi
command -v oha >/dev/null || die "oha not found (install with: cargo install oha; add ~/.cargo/bin to PATH)"

OHA_HELP="$(oha --help 2>&1 || true)"
OHA_JSON_FLAGS=()
if grep -q -- '--output-format' <<<"$OHA_HELP"; then
  OHA_JSON_FLAGS=(--output-format json)
elif grep -q -- '--json' <<<"$OHA_HELP"; then
  OHA_JSON_FLAGS=(--json)
elif grep -qE '(^|[[:space:]])-j([,[:space:]]|$)' <<<"$OHA_HELP"; then
  OHA_JSON_FLAGS=(-j)
else
  die "this oha build exposes no JSON output flag (need --output-format, --json, or -j)"
fi

OHA_BODY_FLAG=""
if grep -q -- '--body-path' <<<"$OHA_HELP"; then
  OHA_BODY_FLAG="--body-path"
elif grep -q -- '--body-file' <<<"$OHA_HELP"; then
  OHA_BODY_FLAG="--body-file"
elif grep -qE '(^|[[:space:]])-B[,[:space:]]' <<<"$OHA_HELP"; then
  OHA_BODY_FLAG="-B"
elif grep -qE '(^|[[:space:]])-D[,[:space:]]' <<<"$OHA_HELP"; then
  OHA_BODY_FLAG="-D"
else
  die "this oha build has no file-body flag (need --body-path/-B)"
fi

# With taskset the whole generator shares one CPU. oha 1.17 aborts (SIGABRT)
# when its default multi-thread runtime is confined to a single CPU, so ask for
# one worker thread when pinning is active and the flag exists.
OHA_THREAD_ARGS=()
if grep -q -- '--worker-threads' <<<"$OHA_HELP"; then
  OHA_THREAD_ARGS=(--worker-threads 1)
fi

# ── Pinning ─────────────────────────────────────────────────────────────────
PIN=0
HAVE_SETSID=0
command -v setsid >/dev/null && HAVE_SETSID=1
if command -v taskset >/dev/null && (( $(nproc) >= 4 )); then
  PIN=1
fi

# ── Temp dir, process bookkeeping, cleanup ──────────────────────────────────
TMP="$(mktemp -d "${TMPDIR:-/tmp}/railgate-bench.XXXXXX")" || die "mktemp failed"
mkdir -p "$TMP/scenarios" "$TMP/oha"
SCEN_DIR="$TMP/scenarios"
OHA_DIR="$TMP/oha"
TIMESTAMP="$(date -u +%Y-%m-%dT%H:%M:%SZ)"

declare -A COMPONENT_PID=()
declare -a SAMPLER_PIDS=()
declare -a SAMPLER_STOPS=()
declare -a SLOW_PIDS=()
LOADGEN_PID=""

log() { echo "[bench] $*" >&2; }

kill_tree() { # pid [signal]
  local pid="${1:-}" sig="${2:-TERM}"
  [[ -n "$pid" ]] || return 0
  # setsid makes pid the process-group id; fall back to the pid itself.
  kill -"$sig" -- "-$pid" 2>/dev/null || kill -"$sig" "$pid" 2>/dev/null || true
}

stop_samplers() {
  local i
  for i in "${!SAMPLER_PIDS[@]}"; do
    touch "${SAMPLER_STOPS[$i]}" 2>/dev/null || true
  done
  for i in "${!SAMPLER_PIDS[@]}"; do
    wait "${SAMPLER_PIDS[$i]}" 2>/dev/null || true
  done
  SAMPLER_PIDS=()
  SAMPLER_STOPS=()
}

cleanup() {
  local rc=$?
  trap - EXIT INT TERM
  stop_samplers
  [[ -n "$LOADGEN_PID" ]] && kill_tree "$LOADGEN_PID" TERM
  local p
  for p in "${SLOW_PIDS[@]:-}"; do [[ -n "$p" ]] && kill_tree "$p" TERM; done
  for p in "${COMPONENT_PID[tcpclient]:-}" "${COMPONENT_PID[client]:-}" \
           "${COMPONENT_PID[relay]:-}" "${COMPONENT_PID[upstream]:-}"; do
    [[ -n "$p" ]] && kill_tree "$p" TERM
  done
  # Give processes a moment to exit, then force.
  local deadline=$((SECONDS + 5))
  while (( SECONDS < deadline )); do
    local any=0
    for p in "${COMPONENT_PID[@]}"; do
      kill -0 "$p" 2>/dev/null && any=1
    done
    [[ "$any" -eq 0 ]] && break
    sleep 0.1
  done
  for p in "${COMPONENT_PID[@]}"; do kill_tree "$p" KILL; done
  [[ -n "$LOADGEN_PID" ]] && kill_tree "$LOADGEN_PID" KILL
  for p in "${SLOW_PIDS[@]:-}"; do [[ -n "$p" ]] && kill_tree "$p" KILL; done

  if (( rc != 0 )); then
    echo "" >&2
    echo "---- logs kept at $TMP ----" >&2
    for f in "$TMP"/*.log; do
      [[ -f "$f" ]] || continue
      echo "---- $f (tail) ----" >&2
      tail -n 15 "$f" >&2 || true
    done
  else
    rm -rf "$TMP"
  fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# ── Process launching ───────────────────────────────────────────────────────
launch_component() { # name cpu cmd logfile
  local name="$1" cpu="$2" cmd="$3" logf="$4"
  local -a prefix=()
  if (( HAVE_SETSID == 1 )); then prefix+=(setsid); fi
  if (( PIN == 1 )); then prefix+=(taskset -c "$cpu"); fi
  "${prefix[@]}" bash -c "exec env $cmd" >"$logf" 2>&1 &
  local pid=$!
  COMPONENT_PID["$name"]="$pid"
  log "$name pid=$pid (cpu=${cpu:-any})"
}

ensure_alive() {
  local name pid
  for name in "$@"; do
    pid="${COMPONENT_PID[$name]:-}"
    if [[ -z "$pid" ]] || ! kill -0 "$pid" 2>/dev/null; then
      die "$name process is not running (log: $TMP/$name.log)"
    fi
  done
}

# ── /proc helpers ───────────────────────────────────────────────────────────
CLK_TCK="$(getconf CLK_TCK 2>/dev/null || echo 100)"

read_cpu_ms() { # pid -> cumulative utime+stime in ms
  local pid="$1"
  [[ -r "/proc/$pid/stat" ]] || { echo "0"; return; }
  awk -v tck="$CLK_TCK" '{ sub(/^.*\) /, ""); printf "%.3f", ($12 + $13) * 1000 / tck }' "/proc/$pid/stat"
}

read_rss_kb() { # pid -> VmRSS KB
  local pid="$1"
  awk '/^VmRSS:/ { print $2; found=1 } END { if (!found) print 0 }' "/proc/$pid/status" 2>/dev/null || echo 0
}

start_sampler() { # pid outfile
  local pid="$1" out="$2" stop="$TMP/.sampler.$RANDOM.$RANDOM"
  local seed
  seed="$(read_rss_kb "$pid")"
  echo "${seed:-0}" >"$out"
  rm -f "$stop"
  (
    local max="${seed:-0}" v
    while [[ ! -e "$stop" ]]; do
      if [[ -r "/proc/$pid/status" ]]; then
        v="$(awk '/^VmRSS:/ { print $2 }' "/proc/$pid/status" 2>/dev/null)"
        if [[ -n "${v:-}" ]] && (( v > max )); then
          max="$v"
          echo "$max" >"$out"
        fi
      fi
      sleep 0.2
    done
  ) &
  SAMPLER_PIDS+=("$!")
  SAMPLER_STOPS+=("$stop")
}

# ── Wait helpers ────────────────────────────────────────────────────────────
port_busy() { # port
  if command -v ss >/dev/null 2>&1; then
    ss -ltn "sport = :$1" 2>/dev/null | tail -n +2 | grep -q .
    return $?
  fi
  (exec 3<>"/dev/tcp/127.0.0.1/$1") >/dev/null 2>&1
}

wait_http() { # url expected timeout [curl args...]
  local url="$1" want="$2" timeout="$3"
  shift 3
  local deadline=$((SECONDS + timeout)) code
  while (( SECONDS < deadline )); do
    code="$(curl -sS --noproxy '*' -o /dev/null -w '%{http_code}' --max-time 2 "$@" "$url" 2>/dev/null || true)"
    [[ "$code" == "$want" ]] && return 0
    sleep 0.2
  done
  return 1
}

wait_tunnel() {
  local deadline=$((SECONDS + TUNNEL_READY_TIMEOUT)) code
  while (( SECONDS < deadline )); do
    code="$(curl -sS --noproxy '*' -o /dev/null -w '%{http_code}' --max-time 2 \
      -H "Host: $HOST_HEADER" "$BASE_URL/" 2>/dev/null || true)"
    [[ "$code" == "200" ]] && return 0
    ensure_alive client
    sleep 0.2
  done
  return 1
}

# Wait until the public TCP port is not just listening but actually forwarded
# to the upstream sink: the sink greets each connection with one byte, so a
# successful read proves the tunnel client registered and traffic flows.
wait_tcp_route() { # port timeout
  local port="$1" timeout="$2"
  local deadline=$((SECONDS + timeout))
  while (( SECONDS < deadline )); do
    if exec 3<>"/dev/tcp/127.0.0.1/$port" 2>/dev/null; then
      if IFS= read -r -t 1 -n 1 <&3; then
        exec 3<&- 3>&- 2>/dev/null || true
        return 0
      fi
      exec 3<&- 3>&- 2>/dev/null || true
    fi
    sleep 0.2
  done
  return 1
}

# ── Load generators ─────────────────────────────────────────────────────────
run_oha_capture() { # outfile errfile conc seconds url [extra...]
  local out="$1" err="$2" conc="$3" secs="$4" url="$5"
  shift 5
  local -a cmd=(oha "${OHA_JSON_FLAGS[@]}" -c "$conc" -z "${secs}s")
  if (( PIN == 1 )); then cmd+=("${OHA_THREAD_ARGS[@]}"); fi
  cmd+=("$@" "$url")
  if (( PIN == 1 )); then cmd=(taskset -c 0 "${cmd[@]}"); fi
  "${cmd[@]}" >"$out" 2>"$err" &
  LOADGEN_PID=$!
  wait "$LOADGEN_PID"
  local rc=$?
  LOADGEN_PID=""
  return "$rc"
}

# ── Scenario: idle RSS ──────────────────────────────────────────────────────
scenario_idle() {
  sleep 1
  local rrss crss rcpu ccpu
  rrss="$(read_rss_kb "${COMPONENT_PID[relay]}")"
  crss="$(read_rss_kb "${COMPONENT_PID[client]}")"
  rcpu="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  jq -n --argjson rrss "$rrss" --argjson crss "$crss" \
        --argjson rcpu "$rcpu" --argjson ccpu "$ccpu" \
    '{type:"idle", relay_rss_kb:$rrss, client_rss_kb:$crss,
      relay_cpu_ms_since_start:$rcpu, client_cpu_ms_since_start:$ccpu}' \
    >"$SCEN_DIR/idle_rss.json"
  log "idle_rss relay=${rrss}KB client=${crss}KB"
}

# ── Scenario: HTTP ──────────────────────────────────────────────────────────
# measure_http <name> <concurrency> <url> <body_bytes> [oha extra args...]
scenario_http() {
  local name="$1" conc="$2" url="$3" body_bytes="$4"
  shift 4
  local -a extra=("$@")

  log "warmup ${WARMUP}s: $name"
  if ! run_oha_capture "$TMP/$name.warmup.out" "$TMP/$name.warmup.err" \
       "$conc" "$WARMUP" "$url" "${extra[@]}"; then
    die "warmup loadgen failed for $name (see $TMP/$name.warmup.err)"
  fi
  sleep 0.3
  ensure_alive relay client

  local rcpu0 ccpu0 rrss0 crss0
  rcpu0="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu0="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  rrss0="$(read_rss_kb "${COMPONENT_PID[relay]}")"
  crss0="$(read_rss_kb "${COMPONENT_PID[client]}")"
  local rpeak="$TMP/$name.relay.peak" cpeak="$TMP/$name.client.peak"
  start_sampler "${COMPONENT_PID[relay]}" "$rpeak"
  start_sampler "${COMPONENT_PID[client]}" "$cpeak"

  local t0 t1 rc
  t0="$(date +%s%N)"
  run_oha_capture "$OHA_DIR/$name.json" "$TMP/$name.oha.err" \
    "$conc" "$DURATION" "$url" "${extra[@]}"
  rc=$?
  t1="$(date +%s%N)"
  stop_samplers
  (( rc == 0 )) || die "loadgen failed for $name (exit $rc; see $TMP/$name.oha.err)"
  ensure_alive relay client

  local elapsed_ms=$(( (t1 - t0) / 1000000 ))
  local rcpu1 ccpu1
  rcpu1="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu1="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  local relay_cpu client_cpu relay_peak client_peak
  relay_cpu="$(awk -v a="$rcpu0" -v b="$rcpu1" 'BEGIN { printf "%.3f", b - a }')"
  client_cpu="$(awk -v a="$ccpu0" -v b="$ccpu1" 'BEGIN { printf "%.3f", b - a }')"
  relay_peak="$(cat "$rpeak" 2>/dev/null || echo "$rrss0")"
  client_peak="$(cat "$cpeak" 2>/dev/null || echo "$crss0")"

  local parsed total rps p50s p99s errors aborted size_total
  parsed="$(jq -r -f "$SCRIPT_DIR/oha-parse.jq" "$OHA_DIR/$name.json" 2>/dev/null)" \
    || die "could not parse oha JSON for $name (see $OHA_DIR/$name.json)"
  IFS=$'\t' read -r total rps p50s p99s errors aborted size_total <<<"$parsed"
  [[ -n "${total:-}" ]] || die "empty oha summary for $name"
  (( total > 0 )) || die "oha reported zero requests for $name"

  local p50_ms p99_ms
  p50_ms="$(awk -v s="$p50s" 'BEGIN { printf "%.3f", s * 1000 }')"
  p99_ms="$(awk -v s="$p99s" 'BEGIN { printf "%.3f", s * 1000 }')"

  local relay_per_req client_per_req
  relay_per_req="$(awk -v c="$relay_cpu" -v n="$total" 'BEGIN { printf "%.6f", c / n }')"
  client_per_req="$(awk -v c="$client_cpu" -v n="$total" 'BEGIN { printf "%.6f", c / n }')"

  # Throughput / per-MB CPU for large responses. Prefer oha's byte count when
  # available (it accounts for aborted transfers); fall back to payload size.
  local payload_bytes
  payload_bytes="$(awk -v b="$size_total" 'BEGIN { printf "%d", b }')"
  if (( payload_bytes <= 0 && body_bytes > 0 )); then
    payload_bytes=$(( total * body_bytes ))
  fi
  local throughput="null" relay_per_mb="null" client_per_mb="null"
  if (( payload_bytes > 0 )) && (( body_bytes >= 1048576 || payload_bytes >= 1048576 )); then
    throughput="$(awk -v b="$payload_bytes" -v ms="$elapsed_ms" 'BEGIN { if (ms > 0) printf "%.3f", (b / 1000000) / (ms / 1000); else print "0" }')"
    relay_per_mb="$(awk -v c="$relay_cpu" -v b="$payload_bytes" 'BEGIN { printf "%.6f", c / (b / 1000000) }')"
    client_per_mb="$(awk -v c="$client_cpu" -v b="$payload_bytes" 'BEGIN { printf "%.6f", c / (b / 1000000) }')"
  fi

  jq -n \
    --arg type "http" --arg url "$url" --arg host "$HOST_HEADER" \
    --argjson conc "$conc" --argjson duration "$DURATION" --argjson warmup "$WARMUP" \
    --argjson requests "$total" --argjson rps "$rps" \
    --argjson p50 "$p50_ms" --argjson p99 "$p99_ms" --argjson errors "$errors" \
    --argjson aborted "$aborted" \
    --argjson relay_cpu "$relay_cpu" --argjson client_cpu "$client_cpu" \
    --argjson relay_per_req "$relay_per_req" --argjson client_per_req "$client_per_req" \
    --argjson throughput "$throughput" \
    --argjson relay_per_mb "$relay_per_mb" --argjson client_per_mb "$client_per_mb" \
    --argjson relay_before "$rrss0" --argjson client_before "$crss0" \
    --argjson relay_peak "$relay_peak" --argjson client_peak "$client_peak" \
    --argjson elapsed_ms "$elapsed_ms" --argjson payload_bytes "$payload_bytes" \
    '{type:$type, url:$url, host_header:$host, concurrency:$conc,
      duration_s:$duration, warmup_s:$warmup, elapsed_ms:$elapsed_ms,
      requests:$requests, requests_per_sec:$rps,
      p50_ms:$p50, p99_ms:$p99, errors:$errors, aborted_requests:$aborted,
      throughput_mb_s:$throughput, payload_bytes:$payload_bytes,
      relay_cpu_ms:$relay_cpu, client_cpu_ms:$client_cpu,
      relay_cpu_ms_per_req:$relay_per_req, client_cpu_ms_per_req:$client_per_req,
      relay_cpu_ms_per_mb:$relay_per_mb, client_cpu_ms_per_mb:$client_per_mb,
      relay_rss_kb_before:$relay_before, client_rss_kb_before:$client_before,
      relay_peak_rss_kb:$relay_peak, client_peak_rss_kb:$client_peak}' \
    >"$SCEN_DIR/$name.json"

  log "$name: ${rps} req/s p50=${p50_ms}ms p99=${p99_ms}ms err=${errors}"
}

# Direct-to-upstream reference: no tunnel, so tunnel CPU/RSS are not measured.
scenario_direct() {
  local name="direct_upstream_small_get_c50" conc=50
  log "warmup ${WARMUP}s: $name"
  run_oha_capture "$TMP/$name.warmup.out" "$TMP/$name.warmup.err" \
    "$conc" "$WARMUP" "$UPSTREAM_URL/" || die "warmup loadgen failed for $name"
  sleep 0.2
  local t0 t1 rc
  t0="$(date +%s%N)"
  run_oha_capture "$OHA_DIR/$name.json" "$TMP/$name.oha.err" \
    "$conc" "$DURATION" "$UPSTREAM_URL/"
  rc=$?
  t1="$(date +%s%N)"
  (( rc == 0 )) || die "loadgen failed for $name"
  local elapsed_ms=$(( (t1 - t0) / 1000000 ))
  local parsed total rps p50s p99s errors aborted size_total
  parsed="$(jq -r -f "$SCRIPT_DIR/oha-parse.jq" "$OHA_DIR/$name.json")" \
    || die "could not parse oha JSON for $name"
  IFS=$'\t' read -r total rps p50s p99s errors aborted size_total <<<"$parsed"
  local p50_ms p99_ms
  p50_ms="$(awk -v s="$p50s" 'BEGIN { printf "%.3f", s * 1000 }')"
  p99_ms="$(awk -v s="$p99s" 'BEGIN { printf "%.3f", s * 1000 }')"
  jq -n --arg url "$UPSTREAM_URL/" \
    --argjson conc "$conc" --argjson duration "$DURATION" --argjson warmup "$WARMUP" \
    --argjson requests "$total" --argjson rps "$rps" \
    --argjson p50 "$p50_ms" --argjson p99 "$p99_ms" --argjson errors "$errors" \
    --argjson aborted "$aborted" --argjson elapsed_ms "$elapsed_ms" \
    '{type:"http", direct:true, url:$url, concurrency:$conc,
      duration_s:$duration, warmup_s:$warmup, elapsed_ms:$elapsed_ms,
      requests:$requests, requests_per_sec:$rps,
      p50_ms:$p50, p99_ms:$p99, errors:$errors, aborted_requests:$aborted,
      throughput_mb_s:null,
      relay_cpu_ms:null, client_cpu_ms:null,
      relay_cpu_ms_per_req:null, client_cpu_ms_per_req:null,
      relay_cpu_ms_per_mb:null, client_cpu_ms_per_mb:null,
      relay_peak_rss_kb:null, client_peak_rss_kb:null}' \
    >"$SCEN_DIR/$name.json"
  log "$name: ${rps} req/s p50=${p50_ms}ms p99=${p99_ms}ms err=${errors}"
}

# ── Scenario: slow consumers (unbounded buffering probe) ────────────────────
launch_slow_curl() { # url out-append-file
  local url="$1"
  local -a cmd=(curl -sS --noproxy '*' --max-time "$SLOW_SECONDS" \
    --limit-rate "$SLOW_RATE" -o /dev/null \
    -w '%{http_code} %{size_download}\n' \
    -H "Host: $HOST_HEADER" "$url")
  if (( PIN == 1 )); then cmd=(taskset -c 0 "${cmd[@]}"); fi
  if (( HAVE_SETSID == 1 )); then cmd=(setsid "${cmd[@]}"); fi
  "${cmd[@]}" >>"$TMP/slow.status" 2>>"$TMP/slow.err" &
  echo $!
}

wait_pids_deadline() { # timeout_seconds pids...
  local timeout="$1"
  shift
  local deadline=$((SECONDS + timeout)) p
  while (( SECONDS < deadline )); do
    local alive=0
    for p in "$@"; do kill -0 "$p" 2>/dev/null && alive=1; done
    (( alive == 0 )) && return 0
    sleep 0.1
  done
  return 1
}

scenario_slow_consumers() {
  local name="slow_consumers"
  ensure_alive relay client
  : >"$TMP/slow.status"
  : >"$TMP/slow.err"

  # Warm the streaming path with two slow downloads, then let buffers settle so
  # the measured baseline is not polluted by warmup state.
  log "warmup ${WARMUP}s: $name (2 consumers)"
  local wpids=()
  local i
  for i in 1 2; do
    wpids+=("$(launch_slow_curl "$BASE_URL/big")")
  done
  wait_pids_deadline $((WARMUP + 5)) "${wpids[@]}" || true
  for i in "${wpids[@]}"; do kill_tree "$i" 2>/dev/null || true; done
  sleep 1
  : >"$TMP/slow.status"
  : >"$TMP/slow.err"

  local rcpu0 ccpu0 rrss0 crss0
  rcpu0="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu0="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  rrss0="$(read_rss_kb "${COMPONENT_PID[relay]}")"
  crss0="$(read_rss_kb "${COMPONENT_PID[client]}")"
  local rpeak="$TMP/$name.relay.peak" cpeak="$TMP/$name.client.peak"
  start_sampler "${COMPONENT_PID[relay]}" "$rpeak"
  start_sampler "${COMPONENT_PID[client]}" "$cpeak"

  log "$name: ${SLOW_CONCURRENCY} x ${SLOW_SECONDS}s curl --limit-rate ${SLOW_RATE} /big"
  local pids=()
  for ((i = 0; i < SLOW_CONCURRENCY; i++)); do
    pids+=("$(launch_slow_curl "$BASE_URL/big")")
  done
  SLOW_PIDS=("${pids[@]}")
  wait_pids_deadline $((SLOW_SECONDS + 15)) "${pids[@]}" || log "warning: slow consumers did not all exit in time"
  for i in "${pids[@]}"; do kill_tree "$i" 2>/dev/null || true; done
  SLOW_PIDS=()
  stop_samplers
  ensure_alive relay client

  local rcpu1 ccpu1 relay_cpu client_cpu relay_peak client_peak
  rcpu1="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu1="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  relay_cpu="$(awk -v a="$rcpu0" -v b="$rcpu1" 'BEGIN { printf "%.3f", b - a }')"
  client_cpu="$(awk -v a="$ccpu0" -v b="$ccpu1" 'BEGIN { printf "%.3f", b - a }')"
  relay_peak="$(cat "$rpeak" 2>/dev/null || echo "$rrss0")"
  client_peak="$(cat "$cpeak" 2>/dev/null || echo "$crss0")"
  local relay_growth client_growth
  relay_growth=$(( relay_peak - rrss0 ))
  client_growth=$(( client_peak - crss0 ))

  local ok bytes code size
  ok=0
  bytes=0
  while read -r code size; do
    [[ -z "$code" ]] && continue
    if [[ "$code" == "200" ]]; then
      ok=$((ok + 1))
      bytes=$((bytes + ${size:-0}))
    fi
  done <"$TMP/slow.status"

  jq -n --argjson conc "$SLOW_CONCURRENCY" --argjson duration "$SLOW_SECONDS" \
    --arg rate "$SLOW_RATE" \
    --argjson relay_before "$rrss0" --argjson client_before "$crss0" \
    --argjson relay_peak "$relay_peak" --argjson client_peak "$client_peak" \
    --argjson relay_growth "$relay_growth" --argjson client_growth "$client_growth" \
    --argjson relay_cpu "$relay_cpu" --argjson client_cpu "$client_cpu" \
    --argjson completed "$ok" --argjson bytes "$bytes" \
    '{type:"slow_consumers", concurrency:$conc, duration_s:$duration,
      limit_rate:$rate, completed:$completed, bytes_downloaded:$bytes,
      relay_rss_kb_before:$relay_before, relay_peak_rss_kb:$relay_peak,
      relay_rss_growth_kb:$relay_growth,
      client_rss_kb_before:$client_before, client_peak_rss_kb:$client_peak,
      client_rss_growth_kb:$client_growth,
      relay_cpu_ms:$relay_cpu, client_cpu_ms:$client_cpu}' \
    >"$SCEN_DIR/$name.json"
  log "$name: relay +${relay_growth}KB client +${client_growth}KB (${ok}/${SLOW_CONCURRENCY} ok)"
}

# ── Scenario: TCP throughput ────────────────────────────────────────────────
scenario_tcp() {
  local name="tcp_throughput"
  ensure_alive relay client tcpclient
  log "waiting for relay TCP route on 127.0.0.1:${TCP_REMOTE_PORT}"
  wait_tcp_route "$TCP_REMOTE_PORT" "$TUNNEL_READY_TIMEOUT" \
    || die "TCP tunnel did not open on port $TCP_REMOTE_PORT (see $TMP/tcpclient.log)"

  local rcpu0 ccpu0 rrss0 crss0
  rcpu0="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu0="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  rrss0="$(read_rss_kb "${COMPONENT_PID[relay]}")"
  crss0="$(read_rss_kb "${COMPONENT_PID[client]}")"
  local rpeak="$TMP/$name.relay.peak" cpeak="$TMP/$name.client.peak"
  start_sampler "${COMPONENT_PID[relay]}" "$rpeak"
  start_sampler "${COMPONENT_PID[client]}" "$cpeak"

  log "$name: pushing ${TCP_BYTES} bytes to 127.0.0.1:${TCP_REMOTE_PORT}"
  local -a cmd=(node "$SCRIPT_DIR/tcp-push.mjs" 127.0.0.1 "$TCP_REMOTE_PORT" "$TCP_BYTES")
  if (( PIN == 1 )); then cmd=(taskset -c 0 "${cmd[@]}"); fi
  "${cmd[@]}" >"$TMP/tcp-push.out" 2>"$TMP/tcp-push.err" &
  LOADGEN_PID=$!
  wait "$LOADGEN_PID"
  local rc=$?
  LOADGEN_PID=""
  stop_samplers
  (( rc == 0 )) || die "tcp push failed (exit $rc; see $TMP/tcp-push.err)"
  ensure_alive relay client tcpclient

  local rcpu1 ccpu1 relay_cpu client_cpu relay_peak client_peak
  rcpu1="$(read_cpu_ms "${COMPONENT_PID[relay]}")"
  ccpu1="$(read_cpu_ms "${COMPONENT_PID[client]}")"
  relay_cpu="$(awk -v a="$rcpu0" -v b="$rcpu1" 'BEGIN { printf "%.3f", b - a }')"
  client_cpu="$(awk -v a="$ccpu0" -v b="$ccpu1" 'BEGIN { printf "%.3f", b - a }')"
  relay_peak="$(cat "$rpeak" 2>/dev/null || echo "$rrss0")"
  client_peak="$(cat "$cpeak" 2>/dev/null || echo "$crss0")"

  local pushed duration_ms throughput errors
  pushed="$(jq -r '.bytes' "$TMP/tcp-push.out")"
  duration_ms="$(jq -r '.duration_ms' "$TMP/tcp-push.out")"
  throughput="$(jq -r '.throughput_mb_s' "$TMP/tcp-push.out")"
  errors="$(jq -r '.errors' "$TMP/tcp-push.out")"
  local relay_per_mb client_per_mb
  relay_per_mb="$(awk -v c="$relay_cpu" -v b="$pushed" 'BEGIN { printf "%.6f", c / (b / 1000000) }')"
  client_per_mb="$(awk -v c="$client_cpu" -v b="$pushed" 'BEGIN { printf "%.6f", c / (b / 1000000) }')"

  jq -n --argjson bytes "$pushed" --argjson duration_ms "$duration_ms" \
    --argjson throughput "$throughput" --argjson errors "$errors" \
    --argjson relay_cpu "$relay_cpu" --argjson client_cpu "$client_cpu" \
    --argjson relay_per_mb "$relay_per_mb" --argjson client_per_mb "$client_per_mb" \
    --argjson relay_before "$rrss0" --argjson client_before "$crss0" \
    --argjson relay_peak "$relay_peak" --argjson client_peak "$client_peak" \
    '{type:"tcp", bytes:$bytes, duration_ms:$duration_ms,
      throughput_mb_s:$throughput, errors:$errors,
      relay_cpu_ms:$relay_cpu, client_cpu_ms:$client_cpu,
      relay_cpu_ms_per_mb:$relay_per_mb, client_cpu_ms_per_mb:$client_per_mb,
      relay_rss_kb_before:$relay_before, client_rss_kb_before:$client_before,
      relay_peak_rss_kb:$relay_peak, client_peak_rss_kb:$client_peak}' \
    >"$SCEN_DIR/$name.json"
  log "$name: ${throughput} MB/s (${pushed} bytes in ${duration_ms}ms)"
}

# ── Start components ────────────────────────────────────────────────────────
log "label=$LABEL duration=${DURATION}s warmup=${WARMUP}s"
log "ports relay=$RELAY_PORT upstream=$UPSTREAM_PORT tcp=$TCP_PORT tcp-remote=$TCP_REMOTE_PORT"

for p in "$RELAY_PORT" "$UPSTREAM_PORT" "$TCP_PORT" "$TCP_REMOTE_PORT"; do
  if port_busy "$p"; then
    die "port $p is already in use (see BENCH_*_PORT variables)"
  fi
done

if (( PIN == 1 )); then
  log "pinning: relay=cpu1 client=cpu2 upstream=cpu3 loadgen=cpu0"
else
  log "pinning: disabled (taskset missing or <4 CPUs)"
fi

# Upstream first so the tunnel has something to talk to immediately.
launch_component upstream 3 \
  "BENCH_UPSTREAM_PORT=$UPSTREAM_PORT BENCH_TCP_PORT=$TCP_PORT node $(printf '%q' "$SCRIPT_DIR/upstream.mjs")" \
  "$TMP/upstream.log"
wait_http "$UPSTREAM_URL/" 200 15 \
  || die "upstream did not become ready (see $TMP/upstream.log)"
log "upstream ready"

launch_component relay 1 "$RELAY_CMD" "$TMP/relay.log"
wait_http "$BASE_URL/" 200 15 \
  || die "relay did not become ready (see $TMP/relay.log)"
log "relay ready"

START_MS="$(date +%s%N)"
launch_component client 2 "$CLIENT_CMD" "$TMP/client.log"
wait_tunnel || die "tunnel did not become ready within ${TUNNEL_READY_TIMEOUT}s (see $TMP/client.log)"
STARTUP_MS=$(( ($(date +%s%N) - START_MS) / 1000000 ))
log "tunnel ready after ${STARTUP_MS}ms"

# ── Run scenarios ───────────────────────────────────────────────────────────
if want idle_rss; then scenario_idle; fi
if want small_get_c50; then
  scenario_http small_get_c50 50 "$BASE_URL/" 12 -H "Host: $HOST_HEADER"
fi
if want small_get_c200; then
  scenario_http small_get_c200 200 "$BASE_URL/" 12 -H "Host: $HOST_HEADER"
fi
if want post_256k_c20; then
  POST_BODY="$TMP/body-256k.bin"
  head -c 262144 /dev/zero >"$POST_BODY"
  scenario_http post_256k_c20 20 "$BASE_URL/" 262144 \
    -m POST "$OHA_BODY_FLAG" "$POST_BODY" -H "Host: $HOST_HEADER"
fi
if want big_10mb_c10; then
  scenario_http big_10mb_c10 10 "$BASE_URL/big" 10485760 -H "Host: $HOST_HEADER"
fi
if want html_pathmode_c10; then
  scenario_http html_pathmode_c10 10 "$BASE_URL/_t/$SUBDOMAIN/html" 0
fi
if want slow_consumers; then scenario_slow_consumers; fi
if want direct_upstream_small_get_c50; then scenario_direct; fi

# WebSocket echo is intentionally not part of v1: it needs a WS echo server in
# the upstream plus a load generator that speaks raw WS. Record the skip.
jq -n '{skipped:true, reason:"not implemented in v1 harness; HTTP + TCP paths only"}' \
  >"$SCEN_DIR/websocket_echo.json"

if [[ -n "$TCP_CLIENT_CMD" ]]; then
  if want tcp_throughput; then
    launch_component tcpclient 2 "$TCP_CLIENT_CMD" "$TMP/tcpclient.log"
    # The relay's TCP listener only appears once the tunnel is registered.
    sleep 0.5
    ensure_alive tcpclient
    scenario_tcp
  fi
else
  jq -n '{skipped:true, reason:"no --tcp-client-cmd supplied"}' \
    >"$SCEN_DIR/tcp_throughput.json"
fi

# ── Metadata + report ───────────────────────────────────────────────────────
if (( PIN == 1 )); then
  PINNING_JSON='{"enabled":true,"relay":1,"client":2,"upstream":3,"loadgen":0}'
else
  PINNING_JSON='{"enabled":false}'
fi
OHA_VERSION="$(oha --version 2>/dev/null | head -n1 || echo unknown)"

jq -n \
  --arg label "$LABEL" --arg timestamp "$TIMESTAMP" --arg out "$OUT_ABS" \
  --argjson duration "$DURATION" --argjson warmup "$WARMUP" \
  --argjson startup_ms "$STARTUP_MS" \
  --argjson relay_port "$RELAY_PORT" --argjson upstream_port "$UPSTREAM_PORT" \
  --argjson tcp_port "$TCP_PORT" --argjson tcp_remote_port "$TCP_REMOTE_PORT" \
  --argjson tcp_bytes "$TCP_BYTES" --argjson slow_seconds "$SLOW_SECONDS" \
  --argjson slow_concurrency "$SLOW_CONCURRENCY" --arg slow_rate "$SLOW_RATE" \
  --argjson pinning "$PINNING_JSON" \
  --arg relay_cmd "$RELAY_CMD" --arg client_cmd "$CLIENT_CMD" \
  --arg tcp_client_cmd "$TCP_CLIENT_CMD" --arg oha "$OHA_VERSION" \
  '{label:$label, timestamp:$timestamp, out:$out,
    duration_s:$duration, warmup_s:$warmup, startup_ms:$startup_ms,
    ports:{relay:$relay_port, upstream:$upstream_port, tcp:$tcp_port,
           tcp_remote:$tcp_remote_port},
    tcp_bytes:$tcp_bytes, slow:{seconds:$slow_seconds, concurrency:$slow_concurrency, rate:$slow_rate},
    pinning:$pinning,
    commands:{relay:$relay_cmd, client:$client_cmd, tcp_client:$tcp_client_cmd},
    oha:$oha}' \
  >"$TMP/meta.json"

node "$SCRIPT_DIR/report.mjs" "$TMP" || die "report generation failed"
log "wrote $OUT_ABS"
exit 0
