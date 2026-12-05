# Normalize oha JSON output across versions into a single TSV line:
#   total  requests_per_sec  p50_seconds  p99_seconds  errors  aborted  bytes
#
# oha has changed its JSON schema over time (oha 1.17 uses
# summary.requestsPerSec/requestsPerSecond, top-level latencyPercentiles.p50,
# top-level statusCodeDistribution; older builds use other spellings), so every
# lookup falls back to the variants we have seen.
def status_dist:
  (.summary.statusCodeDistribution // .statusCodeDistribution // {});
def error_dist:
  (.summary.errorDistribution // .errorDistribution // {});
def aborted:
  ([error_dist | to_entries[] | select(.key == "aborted due to deadline") | .value]
    | add // 0);
def errors:
  ([status_dist | to_entries[] | select((.key | tonumber? // 0) >= 400) | .value]
    | add // 0)
  + ([error_dist | to_entries[] | select(.key != "aborted due to deadline") | .value]
    | add // 0);
def responses:
  ([status_dist | to_entries[] | .value] | add // 0);
def lat($k):
  (.latencyPercentiles["p" + $k]
   // .summary.latencyPercentiles["p" + $k]
   // .latencyPercentiles[$k]
   // .latencyPercentiles[($k | tonumber)]
   // .summary.latencyPercentiles[$k]
   // .summary.latencyPercentiles[($k | tonumber)]
   // 0);
(.summary // .) as $s
| [
    responses,
    ($s.requestsPerSec // $s.requestsPerSecond // .metrics.requests_per_sec // $s.rps // 0),
    lat("50"),
    lat("99"),
    errors,
    aborted,
    ($s.totalData // $s.sizeTotal // $s.size_total // 0)
  ]
| @tsv
