#!/usr/bin/env bash
# The comparison run (PLAN_BENCHMARK_V3 §5). For each server, alone on its cores:
#   provision (fresh copy of the test data) → drain → counts → shape → cold start
#   → unloaded / loaded / stress windows (+ memory sampler) → steady window → TTFS.
# Every phase writes its file the moment it ends and fails on its own: a broken phase
# is reported and the next one runs; report.py renders whatever exists.
#
#   run.sh [--testdata DIR] [--servers jellyfin,ferrofin[,ferrofin-postgres]]
#          [--only counts,shape,coldstart,unloaded,loaded,stress,ttfs,ramp,soak,endpoints] [--rate N] [--out DIR]
#
# `ferrofin-postgres` is opt-in (never part of a default run): the same Ferrofin image on a PostgreSQL that
# shares the server's cores and is counted in its memory, filled from the scanned SQLite database.
#
# `ramp` is opt-in (never part of a default run) and Ferrofin only: it steps the loaded mix
# upward until a step fails and reports the last passing rate as the throughput ceiling
# (gates/bench/ramp.py). `gate.py ramp PREVIOUS CANDIDATE` runs it A/B.
#
# `soak` is opt-in (never part of a default run) and Ferrofin only: it holds the loaded mix
# for an hour and reports the slope of anon memory (gates/bench/soak.py). `gate.py soak PREVIOUS
# CANDIDATE` runs it A/B.
#
# `endpoints` is opt-in (never part of a default run), on either server: every GET of the parity
# request catalogue alone, one endpoint at a time, p50/p95/p99 each (gates/bench/endpoints.py). `gate.py
# endpoints PREVIOUS CANDIDATE` runs it A/B.
#
# --testdata defaults to $FERROFIN_GATES_DIR/fixtures/bench-testdata and --out to
# $FERROFIN_GATES_DIR/runs/bench-<name> (the output root's layout is in gates/lib.sh).
#
# Requires: docker, k6, python3, jq; the pinned Jellyfin image and the Ferrofin image under test,
# FERROFIN_BENCH_IMAGE (default ferrofin:bench: docker build -t ferrofin:bench .).
set -euo pipefail
CALLER=$PWD
cd "$(dirname "$0")/../.."
# shellcheck source=gates/lib.sh
source gates/lib.sh
# shellcheck source=gates/isolation.sh
source gates/isolation.sh   # the readiness wait and the isolation steps, shared with gates/parity/run.sh (gl-754)
# shellcheck source=gates/postgres.sh
source gates/postgres.sh    # the PostgreSQL container of ferrofin-postgres and the copy into it
gates_supervise "$CALLER" "$0" "$@"   # the run itself goes to a worker (gates/lib.sh, gl-968)

# ── tunables (§2) ──────────────────────────────────────────────────────────
WARMUP_S=${WARMUP_S:-30}        # discarded seconds at the same rate before each window
WINDOW_S=${WINDOW_S:-120}       # measured seconds per load level
SETTLE_S=${SETTLE_S:-30}        # idle after scheduled tasks report idle, before any window
STEADY_S=${STEADY_S:-60}        # idle after load; steady memory = median over this window
# Shared bounded picks; the discarded warm-up uses a separate seed.
SLOTS=${SLOTS:-600}
SEED=${SEED:-0}
SHAPE_VUS=${SHAPE_VUS:-1}  # serial validation avoids overlapping cold-cache poster encodes
WARMUP_SEED=$((SEED + 900000))
MEM_SAMPLE_MS=${MEM_SAMPLE_MS:-100}
POLL_MS=${POLL_MS:-10}          # cold-start readiness poll
RESTARTS=${RESTARTS:-5}
TTFS_REPS=${TTFS_REPS:-5}
export READY_TIMEOUT_S=${READY_TIMEOUT_S:-300}
export DRAIN_TIMEOUT_S=${DRAIN_TIMEOUT_S:-300}
export HTTP_TIMEOUT_S=${HTTP_TIMEOUT_S:-10}
export STREAM_HTTP_TIMEOUT_S=${STREAM_HTTP_TIMEOUT_S:-120}
export PHASE_TIMEOUT_S=${PHASE_TIMEOUT_S:-600}
export CLEANUP_TIMEOUT_S=${CLEANUP_TIMEOUT_S:-30}
export COLDSTART_ATTEMPT_TIMEOUT_MS=${COLDSTART_ATTEMPT_TIMEOUT_MS:-100}  # one cold-start readiness attempt
SAMPLE_BRACKET_INTERVALS=${SAMPLE_BRACKET_INTERVALS:-2}
SAMPLE_GAP_INTERVALS=${SAMPLE_GAP_INTERVALS:-5}
CORE_IDLE_MIN=${CORE_IDLE_MIN:-$GATES_CORE_IDLE_MIN}  # the server/client cores must be this idle before a run starts
RATE_UNLOADED=${RATE_UNLOADED:-1}   # screens per second
RATE_LOADED=${RATE_LOADED:-5}
#: The third level exists to push the servers past a comfortable browse: 25 screens/s
#: is ~120 API requests/s plus ~245 poster fetches/s. It is a fixed rate like the others
#: rather than a ramp — finding one server's knee is a different question from comparing
#: two servers doing the same work.
#:
#: Why 25 and not more: measured mean container CPU over the loaded window, as a share of
#: the 8-core cpuset, was 1.03 cores for Jellyfin 12.0-rc7 and 0.19 for
#: Ferrofin. Scaled to 25 screens/s that is roughly 65 % and 12 % of the box — so
#: this is close to the highest fixed rate at which the SLOWEST server is still under
#: saturation, which is what keeps the comparison fair. Raising it further stresses only
#: Ferrofin (it would need ~150-200 screens/s to bend) while the oracle is already past
#: its knee, and past that point the two columns are no longer measuring the same thing.
#: Note k6's dropped-iteration flag guards the CLIENT, not the server, and at this rate
#: it will not fire — it is not the safety net for choosing this number.
RATE_STRESS=${RATE_STRESS:-25}
#: The ramp (`--only ramp`) starts at the stress rate, which Ferrofin is known to pass,
#: and adds RAMP_STEP_RATE screens/s per step, which is also the ceiling's resolution (under
#: the 15 % the A/B gate calls a regression once the ceiling is past ~65 screens/s);
#: RAMP_STEP_S is the measured seconds per step, after one WARMUP_S warm-up at the start
#: rate. The ramp stops at the first step whose worst-screen p95 exceeds RAMP_BOUND_MS (or
#: that errors, or that k6 could not hold) and never runs a step above RAMP_CAP.
RAMP_START=${RAMP_START:-$RATE_STRESS}
RAMP_STEP_RATE=${RAMP_STEP_RATE:-10}
RAMP_STEP_S=${RAMP_STEP_S:-30}
RAMP_CAP=${RAMP_CAP:-400}
RAMP_BOUND_MS=${RAMP_BOUND_MS:-100}
#: The soak (`--only soak`, D7 of the "Benchmark coverage" milestone) holds RATE_SOAK screens
#: per second (the loaded rate) for SOAK_S seconds (an hour: a leak of a few MiB an hour is
#: invisible in a two-minute window) and fits a slope to the anon samples after the first
#: SOAK_SKIP_S seconds, which are warm-up growth rather than a leak.
SOAK_S=${SOAK_S:-3600}
RATE_SOAK=${RATE_SOAK:-5}
SOAK_SKIP_S=${SOAK_SKIP_S:-600}
#: The per-endpoint pass (`--only endpoints`, B13 and DE of the "Benchmark coverage" milestone):
#: after one shared warm-up, each endpoint gets ENDPOINT_COUNT sequential requests or
#: ENDPOINT_MAX_S seconds, whichever comes first, and no top-up. ENDPOINT_SETS (comma-separated,
#: relative to the repository) are the parity request sets it reads.
ENDPOINT_COUNT=${ENDPOINT_COUNT:-200}
ENDPOINT_MAX_S=${ENDPOINT_MAX_S:-10}
ENDPOINT_SETS=${ENDPOINT_SETS:-gates/parity/requests/sweep,gates/parity/requests/edge}
export SERVER_CPUS=${SERVER_CPUS:-$GATES_SERVER_CPUS}   # cpuset for the server under test (gates/lib.sh)
export CLIENT_CPUS=${CLIENT_CPUS:-$GATES_CLIENT_CPUS}   # cpuset for k6 / the python clients / the sampler
MEMORY=${MEMORY:-8g}                # cgroup limit, swap disabled (part of the memory number's definition)
FERROFIN_BENCH_IMAGE=${FERROFIN_BENCH_IMAGE:-ferrofin:bench}   # the Ferrofin image measured (gates/run names it)

TESTDATA=""; SERVERS=jellyfin,ferrofin; ONLY=""; OUT=""
while [ $# -gt 0 ]; do case "$1" in
  --testdata) TESTDATA=$2; shift 2;; --servers) SERVERS=$2; shift 2;;
  --only) ONLY=${2:-}; [ -n "$ONLY" ] || { echo "--only requires a phase or comma list" >&2; exit 2; }; shift 2;;
  # --rate sets the LOADED level only; RATE_UNLOADED and RATE_STRESS are env vars.
  --rate) RATE_LOADED=$2; shift 2;;
  --out) OUT=$2; shift 2;;
  *) echo "unknown $1" >&2; exit 2;;
esac; done
if ! [[ "$SLOTS" =~ ^[1-9][0-9]*$ ]] || (( SLOTS % 10 != 0 )); then echo "SLOTS must be a positive multiple of ten" >&2; exit 2; fi
for tunable in SHAPE_VUS READY_TIMEOUT_S DRAIN_TIMEOUT_S HTTP_TIMEOUT_S STREAM_HTTP_TIMEOUT_S PHASE_TIMEOUT_S CLEANUP_TIMEOUT_S COLDSTART_ATTEMPT_TIMEOUT_MS MEM_SAMPLE_MS SAMPLE_BRACKET_INTERVALS SAMPLE_GAP_INTERVALS RESTARTS TTFS_REPS RAMP_START RAMP_STEP_RATE RAMP_STEP_S RAMP_CAP RAMP_BOUND_MS SOAK_S RATE_SOAK SOAK_SKIP_S ENDPOINT_COUNT ENDPOINT_MAX_S; do
  [[ "${!tunable}" =~ ^[1-9][0-9]*$ ]] || { echo "$tunable must be a positive integer" >&2; exit 2; }
done
# Reject bad selections before any fixture access or Docker command.
for selection in "$ONLY" "$SERVERS"; do
  [[ "$selection" != *[[:space:]]* ]] || { echo "selections must be comma-separated without whitespace" >&2; exit 2; }
  case "$selection" in ,*|*,|*,,*) echo "invalid empty selection in $selection" >&2; exit 2;; esac
done
[ -n "$SERVERS" ] || { echo "--servers cannot be empty" >&2; exit 2; }
for phase in ${ONLY//,/ }; do
  case "$phase" in counts|shape|coldstart|unloaded|loaded|stress|ttfs|ramp|soak|endpoints) ;; *) echo "unknown phase $phase" >&2; exit 2;; esac
done
for server in ${SERVERS//,/ }; do
  case "$server" in jellyfin|ferrofin|ferrofin-postgres) ;; *) echo "unknown server $server" >&2; exit 2;; esac
done
abs() { case "$1" in /*) echo "$1";; *) echo "$CALLER/$1";; esac; }   # user paths are relative to the caller's shell
[ -n "$TESTDATA" ] || TESTDATA=$(gates_dir bench fixtures/bench-testdata) || exit 2
TESTDATA=$(realpath -m "$(abs "$TESTDATA")")
SHA=$(git rev-parse --short HEAD 2>/dev/null || echo nogit)

# A run is named bench-<the code it measured>, so a run dir can be traced back to a build:
#   on a tag            v0.42.1                 (and v0.42.1-run2, -run3 … for repeats)
#   ahead of a tag      v0.42.1-3-7e80268       (3 commits past the tag, at that sha)
#   dirty working tree  …-dirty                 the tree had uncommitted changes when the
#                                               run started, so the sha does not identify
#                                               it; image.txt and run.json.sha record what
#                                               actually ran
#   no tags / no git    20260903-1412-7e80268   the date form, as before
run_name() {
  local base n
  if base=$(git describe --tags --exact-match 2>/dev/null); then
    :
  elif base=$(git describe --tags --long 2>/dev/null); then
    # git prints tag-N-gSHA; the g is git's marker, not part of the sha.
    base=$(sed -E 's/-([0-9]+)-g([0-9a-f]+)$/-\1-\2/' <<<"$base")
  else
    base="$(date +%Y%m%d-%H%M)-$SHA"
  fi
  [ -z "$(git status --porcelain 2>/dev/null)" ] || base="$base-dirty"
  base="bench-$base"   # runs/<gate>-<name> under the output root
  # Repeats are counted as -run2, -run3 …, so a rerun never lands in a populated dir
  # and the count cannot be misread as part of the version: a bare -2 reads as "two
  # commits on" exactly as much as "the second run", and a word cannot. No spaces or
  # glob characters, so the path needs no quoting on a command line. On a dirty tree
  # the counter only means "another run", not "the same code again" — two dirty trees
  # are not the same tree.
  n=1
  local candidate="$base"
  while [ -e "$RUNS_DIR/$candidate" ]; do
    n=$((n + 1)); candidate="$base-run$n"
  done
  echo "$candidate"
}
[ -n "$OUT" ] || { RUNS_DIR=$(gates_dir bench runs) || exit 2; OUT=$RUNS_DIR/$(run_name); }
OUT=$(realpath -m "$(abs "$OUT")")
for p in "$TESTDATA" "$OUT"; do case "$p" in /mnt/mangonas*|/mnt/nvme0/k3s*) echo "refusing to touch $p" >&2; exit 1;; esac; done

docker_cmd() { timeout --kill-after=2 "$HTTP_TIMEOUT_S" docker "$@"; }
die() { echo "run: $*" >&2; exit 1; }
image_of() { case "$1" in jellyfin) cat gates/bench/testdata/jellyfin-image.txt;; ferrofin*) echo "$FERROFIN_BENCH_IMAGE";; *) die "unknown server $1";; esac; }
port_of() { case "$1" in jellyfin) echo 18101;; ferrofin) echo 18103;; ferrofin-postgres) echo 18104;; esac; }
want() { [ -z "$ONLY" ] || [[ ",$ONLY," == *",$1,"* ]]; }
explicit() { [[ ",$ONLY," == *",$1,"* ]]; }   # opt-in phases never run by default

# ── preflight ──────────────────────────────────────────────────────────────
! explicit ramp || [ "$SERVERS" = ferrofin ] || die "the ramp is Ferrofin only: pass --servers ferrofin"
! explicit ramp || (( RAMP_START <= RAMP_CAP )) || die "RAMP_START must not exceed RAMP_CAP"
! explicit soak || [ "$SERVERS" = ferrofin ] || die "the soak is Ferrofin only: pass --servers ferrofin"
! explicit soak || (( SOAK_SKIP_S < SOAK_S )) || die "SOAK_SKIP_S must be shorter than SOAK_S"
[ ! -e "$OUT" ] || die "$OUT exists — a run directory is never reused"
[ -f "$TESTDATA/ids.json" ] || die "no $TESTDATA/ids.json — build the test data first (gates/bench/testdata/build.sh)"
for t in docker k6 python3 jq taskset curl sha256sum timeout setsid; do command -v $t >/dev/null || die "$t not installed"; done
[ -n "$ONLY" ] && ! want ttfs || command -v ffprobe >/dev/null || die "ffprobe not installed"
jq -e '.viewer_name and .viewer_password and .viewer and (.viewer != .user)' "$TESTDATA/ids.json" >/dev/null || die "playback role missing; run gates/bench/testdata/build.sh --export-pools, then prepare Jellyfin again"
jq -e '.pools | (.movies|length)>0 and (.series|length)>0 and (.terms|length)>0 and (.movieCount>0) and (.nextUpCutoff|type=="string")' "$TESTDATA/ids.json" >/dev/null || die "fixture pools missing; run gates/bench/testdata/build.sh --export-pools"
for s in ${SERVERS//,/ }; do docker_cmd image inspect "$(image_of "$s")" >/dev/null 2>&1 || die "image $(image_of "$s") missing"; done
if [[ ",$SERVERS," == *,ferrofin-postgres,* ]]; then
  POSTGRES_IMAGE=$(cat gates/bench/testdata/postgres-image.txt)
  docker_cmd image inspect "$POSTGRES_IMAGE" >/dev/null 2>&1 || die "image $POSTGRES_IMAGE missing (docker pull it)"
fi
if [[ ",$SERVERS," == *,jellyfin,* ]]; then
  prep=$TESTDATA/jellyfin/preparation.json
  [ -f "$prep" ] || die "prepare Jellyfin first: gates/bench/testdata/build.sh --prepare-jellyfin '$TESTDATA'"
  expected_image=$(docker_cmd image inspect -f '{{.Id}}' "$(image_of jellyfin)")
  expected_source=$(sha256sum "$TESTDATA/config/data/jellyfin.db" | cut -d' ' -f1)
  expected_ids=$(sha256sum "$TESTDATA/ids.json" | cut -d' ' -f1)
  jq -e --arg image "$expected_image" --arg source "$expected_source" --arg ids "$expected_ids" \
    '.image_id == $image and .source_db_sha256 == $source and .ids_sha256 == $ids' \
    "$prep" >/dev/null || die "Jellyfin preparation does not match this image/source fixture"
fi
echo "servers: $SERVERS; selected phases: ${ONLY:-all}; warm-up ${WARMUP_S}s; windows ${WINDOW_S}s"
[ -z "$(docker_cmd ps -aq --filter name=^bench-)" ] || die "a bench-* container exists (docker rm -f it first)"
gates_idle_check "$SERVER_CPUS" "$CLIENT_CPUS" "$CORE_IDLE_MIN" || exit 1
topology=$GATES_TOPOLOGY idle=$GATES_IDLE
mkdir -p "$OUT"
IDS=$TESTDATA/ids.json; U=$(jq -r .user "$IDS"); TOK=$(jq -r .token "$IDS")
# The run's name in run.json (and the published tables): its directory without the bench- prefix, or
# for a gates/run session's bench/ folder, the session's name.
RUN_NAME=${OUT##*/}; RUN_NAME=${RUN_NAME#bench-}
[ "$RUN_NAME" != bench ] || RUN_NAME=$(basename "$(dirname "$OUT")")
AUTH="Authorization: MediaBrowser Client=\"bench\", Device=\"bench\", DeviceId=\"bench-run\", Version=\"3\", Token=\"$TOK\""
# The Jellyfin oracle pin, recorded in run.json with its note when a newer Jellyfin release is out
# (gates/bench/oracle.py); a newer release never refuses a run.
ORACLE=$(python3 gates/bench/oracle.py check) || die "cannot read the Jellyfin oracle pin"
# The image ID measured, so a run can never be credited to the wrong build (gate.py retags).
FERROFIN_IMAGE=$([[ ",$SERVERS," != *,ferrofin* ]] || docker_cmd image inspect -f '{{.Id}}' "$FERROFIN_BENCH_IMAGE")
DIRTY=$([ -z "$(git status --porcelain 2>/dev/null)" ] && echo false || echo true)
jq -n --arg sha "$SHA" --arg ferrofin_image "$FERROFIN_IMAGE" --arg name "$RUN_NAME" --argjson dirty "$DIRTY" --arg host "$(uname -srm)" --arg cpu "$(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs)" \
  --arg browse_user "$U" --arg playback_user "$(jq -r .viewer "$IDS")" --arg mem "$MEMORY" --arg cpus "$SERVER_CPUS" --arg k6 "$(k6 version | head -1)" --arg testdata "$(jq -c .counts "$IDS")" \
  --argjson rate_unloaded "$RATE_UNLOADED" --argjson rate_loaded "$RATE_LOADED" --argjson rate_stress "$RATE_STRESS" \
  --argjson idle "$idle" --argjson idle_min "$CORE_IDLE_MIN" --argjson topology "$topology" --argjson bracket "$SAMPLE_BRACKET_INTERVALS" --argjson gap "$SAMPLE_GAP_INTERVALS" \
  --argjson ready "$READY_TIMEOUT_S" --argjson drain "$DRAIN_TIMEOUT_S" --argjson http "$HTTP_TIMEOUT_S" --argjson stream_http "$STREAM_HTTP_TIMEOUT_S" \
  --argjson phase "$PHASE_TIMEOUT_S" --argjson cleanup "$CLEANUP_TIMEOUT_S" --argjson coldstart_attempt "$COLDSTART_ATTEMPT_TIMEOUT_MS" --argjson restarts "$RESTARTS" --argjson ttfs_reps "$TTFS_REPS" \
  --argjson window "$WINDOW_S" --argjson sample_ms "$MEM_SAMPLE_MS" --argjson oracle "$ORACLE" \
  --arg ids_sha "$(sha256sum "$IDS" | cut -d' ' -f1)" --arg script_sha "$(sha256sum gates/bench/screens.js | cut -d' ' -f1)" \
  --argjson pools "$(jq -c .pools "$IDS")" --argjson warmup_s "$WARMUP_S" --argjson settle_s "$SETTLE_S" --argjson steady_s "$STEADY_S" --arg client_cpus "$CLIENT_CPUS" --argjson slots "$SLOTS" --argjson seed "$SEED" --argjson warmup_seed "$WARMUP_SEED" --argjson shape_vus "$SHAPE_VUS" \
  '{user_isolation:1, actors:{browse:$browse_user,playback:$playback_user}, background_policy:1, scan_policy:1, preflight_idle:$idle, core_idle_min:$idle_min, phase_schema:1, resource_schema:1, streaming_validation:1, topology:$topology, sample_bracket_intervals:$bracket, sample_gap_intervals:$gap, ready_timeout_s:$ready, drain_timeout_s:$drain, http_timeout_s:$http, stream_http_timeout_s:$stream_http, phase_timeout_s:$phase, cleanup_timeout_s:$cleanup, coldstart_attempt_timeout_ms:$coldstart_attempt, restarts:$restarts, ttfs_reps:$ttfs_reps, workload:4, warmup_s:$warmup_s, settle_s:$settle_s, steady_s:$steady_s, client_cpus:$client_cpus, ids_sha256:$ids_sha, screens_sha256:$script_sha, pools:$pools, slots:$slots, seed:$seed, warmup_seed:$warmup_seed, shape_vus:$shape_vus, sha:$sha, ferrofin_image:$ferrofin_image, name:$name, dirty:$dirty, host:$host, cpu:$cpu, memory_limit:$mem, server_cpus:$cpus, k6:$k6, testdata_counts:($testdata|fromjson),
    rate_unloaded:$rate_unloaded, rate_loaded:$rate_loaded, rate_stress:$rate_stress,
    window_s:$window, mem_sample_ms:$sample_ms, oracle:$oracle, date: (now|todate)}' > "$OUT/run.json"

api() { curl -sf --connect-timeout "$HTTP_TIMEOUT_S" --max-time "$HTTP_TIMEOUT_S" -H "$AUTH" "$URL$1"; }
api_post() { curl -sf --connect-timeout "$HTTP_TIMEOUT_S" --max-time "$HTTP_TIMEOUT_S" -X POST -H "$AUTH" -H 'Content-Type: application/json' --data "${2:-}" "$URL$1" >/dev/null; }
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
drain() {   # still isolated, every task idle, then the settle
  isolation_verify "$ALL_PLUGINS" || return 1
  isolation_tasks_idle || return 1
  sleep "$SETTLE_S"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
count() { api "$1" | jq -r 'if type=="array" then length else (.TotalRecordCount // (.Items|length)) end'; }
disable_plugins() {  # installed Jellyfin plugins / all Ferrofin plugins off; no WASM
  isolation_no_wasm "$1" || die "$NAME: $FAIL_REASON — the benchmark measures core Ferrofin only"
  isolation_disable_plugins "$ALL_PLUGINS" || die "$NAME: $FAIL_REASON"
  api "/Plugins" > "$D/plugins.json"
  local on; on=$(jq -r --argjson all "$ALL_PLUGINS" '[.[] | select(.Status != "Disabled" and ($all == 1 or .CanUninstall != false)) | .Name] | join(", ")' "$D/plugins.json")
  [ -z "$on" ] || die "$NAME: plugins still enabled after disabling: $on"
  echo "  plugins: $(jq -r 'map(.Name) | join(", ")' "$D/plugins.json") — plugin policy applied for $NAME"
}
# A client gets its own process group, so interruption/timeout also stops descendants.
client() {
  local rc=0 deadline
  setsid timeout --signal=TERM --kill-after="${CLEANUP_TIMEOUT_S}s" "${PHASE_TIMEOUT_S}s" "$@" &
  CLIENT_PID=$!
  wait "$CLIENT_PID" || rc=$?
  if (( rc == 124 )); then FAIL_REASON="client timed out after ${PHASE_TIMEOUT_S}s"; fi
  if kill -0 -- "-$CLIENT_PID" 2>/dev/null; then
    kill -TERM -- "-$CLIENT_PID" 2>/dev/null || true
    deadline=$((SECONDS + CLEANUP_TIMEOUT_S))
    while kill -0 -- "-$CLIENT_PID" 2>/dev/null && (( SECONDS < deadline )); do sleep 0.1; done
    kill -KILL -- "-$CLIENT_PID" 2>/dev/null || true
    FAIL_REASON="client left descendants after exit"; rc=1
  fi
  CLIENT_PID=""
  return "$rc"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
k6run() {
  local arg output="" validation
  for arg in "$@"; do case "$arg" in OUT=*) output=${arg#OUT=};; esac; done
  client taskset -c "$CLIENT_CPUS" k6 run --quiet --log-format json -e SLOTS="$SLOTS" -e SHAPE_VUS="$SHAPE_VUS" -e URL="$URL" -e IDS="$IDS" "$@" gates/bench/screens.js || return $?
  validation=$(python3 gates/bench/report.py --window-check "$output" 2>&1) || { FAIL_REASON="$validation"; echo "$validation" >&2; return 1; }
}
state() {
  local name=$1 status=$2 reason=${3:-}
  jq --arg n "$name" --arg s "$status" --arg r "$reason" --argjson t "$(date +%s.%N)" \
    '.[$n] = ((.[$n] // {}) + {status:$s,reason:$r} + (if $s=="running" then {start:$t} elif $s=="pending" then {} else {end:$t} end))' \
    "$D/phases.json" > "$D/phases.json.tmp" && mv "$D/phases.json.tmp" "$D/phases.json"
}
phase() {
  local name=$1 rc=0; shift
  [ $# -gt 0 ] || set -- "phase_$name"
  CURRENT_PHASE=$name; FAIL_REASON=""; state "$name" running
  echo "  -- $name"
  "$@" || rc=$?
  if (( rc )); then
    state "$name" failed "${FAIL_REASON:-command exited $rc}"
    FAILED=1
  else state "$name" completed; fi
  CURRENT_PHASE=""
  return "$rc"
}
stop_sampler() {
  local rc=0 deadline=$((SECONDS + CLEANUP_TIMEOUT_S))
  [ -n "$SAMPLER_PID" ] || return 1
  if kill -0 "$SAMPLER_PID" 2>/dev/null; then kill -TERM "$SAMPLER_PID"; else rc=1; fi
  while kill -0 "$SAMPLER_PID" 2>/dev/null && (( SECONDS < deadline )); do sleep 0.1; done
  if kill -0 "$SAMPLER_PID" 2>/dev/null; then kill -KILL "$SAMPLER_PID"; rc=1; fi
  wait "$SAMPLER_PID" || rc=1
  SAMPLER_PID=""
  return "$rc"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
cleanup() {
  local rc=$? cid deadline cleanup_rc=0
  set +e
  gates_ack   # before TERM gets its default action back: no TERM is sent again after it
  trap - EXIT INT TERM
  [ -z "$CURRENT_PHASE" ] || state "$CURRENT_PHASE" failed "interrupted or aborted (exit $rc)"
  state cleanup running
  if [ -n "$CLIENT_PID" ]; then
    kill -TERM -- "-$CLIENT_PID" 2>/dev/null || true
    deadline=$((SECONDS + CLEANUP_TIMEOUT_S))
    while kill -0 -- "-$CLIENT_PID" 2>/dev/null && (( SECONDS < deadline )); do sleep 0.1; done
    if kill -0 -- "-$CLIENT_PID" 2>/dev/null; then kill -KILL -- "-$CLIENT_PID" 2>/dev/null; cleanup_rc=1; fi
    wait "$CLIENT_PID" 2>/dev/null || true
  fi
  if [ -n "$SAMPLER_PID" ]; then
    stop_sampler || rc=1
    state sampler failed "run interrupted before sampler validation"
  fi
  if [ -s "$D/container.cid" ]; then
    cid=$(cat "$D/container.cid")
    timeout --kill-after=2 "$CLEANUP_TIMEOUT_S" docker logs "$cid" > "$D/server.log" 2>&1 || true
    timeout --kill-after=2 "$CLEANUP_TIMEOUT_S" docker rm -f "$cid" >/dev/null 2>&1 || cleanup_rc=1
  fi
  if [ -s "$D/copy.cid" ]; then   # its output is copy.log already
    timeout --kill-after=2 "$CLEANUP_TIMEOUT_S" docker rm -f "$(cat "$D/copy.cid")" >/dev/null 2>&1 || cleanup_rc=1
  fi
  if [ -s "$D/database.cid" ]; then   # after its client
    cid=$(cat "$D/database.cid")
    timeout --kill-after=2 "$CLEANUP_TIMEOUT_S" docker logs "$cid" > "$D/database.log" 2>&1 || true
    timeout --kill-after=2 "$CLEANUP_TIMEOUT_S" docker rm -fv "$cid" >/dev/null 2>&1 || cleanup_rc=1
  fi
  if (( cleanup_rc )); then state cleanup failed "owned resource cleanup failed or required SIGKILL"; else state cleanup completed; fi
  exit "$((rc != 0 || FAILED != 0 || cleanup_rc != 0))"
}

# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
phase_counts() {
  local movies series episodes albums tracks artists persons genres studios resume nextup latest
  movies=$(count "/Items?userId=$U&recursive=true&includeItemTypes=Movie&limit=0") &&
  series=$(count "/Items?userId=$U&recursive=true&includeItemTypes=Series&limit=0") &&
  episodes=$(count "/Items?userId=$U&recursive=true&includeItemTypes=Episode&limit=0") &&
  albums=$(count "/Items?userId=$U&recursive=true&includeItemTypes=MusicAlbum&limit=0") &&
  tracks=$(count "/Items?userId=$U&recursive=true&includeItemTypes=Audio&limit=0") &&
  artists=$(count "/Artists?userId=$U&limit=0") && persons=$(count "/Persons?limit=0") &&
  genres=$(count "/Genres?userId=$U&limit=0") && studios=$(count "/Studios?userId=$U&limit=0") &&
  resume=$(count "/UserItems/Resume?userId=$U&limit=100") && nextup=$(count "/Shows/NextUp?userId=$U&limit=100") &&
  latest=$(count "/Items/Latest?userId=$U&limit=16") || return 1
  jq -n --arg movies "$movies" --arg series "$series" --arg episodes "$episodes" --arg albums "$albums" --arg tracks "$tracks" \
    --arg artists "$artists" --arg persons "$persons" --arg genres "$genres" --arg studios "$studios" \
    --arg resume "$resume" --arg nextup "$nextup" --arg latest "$latest" \
    '$ARGS.named | map_values(tonumber? // .)' > "$D/counts.json"
  echo "  counts: $(jq -c . "$D/counts.json")"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
setup_users() {
  client python3 gates/bench/testdata/seed.py --isolation-auth "$URL" "$TESTDATA/ids.json" "$D/ids-private.json" || return 1
  IDS=$D/ids-private.json
  client python3 gates/bench/testdata/seed.py --state-snapshot "$URL" "$IDS" "$D/state-baseline.json"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
state_check() {
  local name=$1
  if ! { client python3 gates/bench/testdata/seed.py --state-snapshot "$URL" "$IDS" "$D/state-$name.json" &&
         client python3 gates/bench/testdata/seed.py --state-compare "$D/state-baseline.json" "$D/state-$name.json" "$D/isolation-$name.json"; }; then
    FAIL_REASON="browse state/session isolation failed; see state-$name.json and isolation-$name.json"; return 1
  fi
}
isolated_phase() {
  local name=$1 rc=0; shift
  if ! phase "isolation-$name-before" state_check "$name-before"; then
    state "$name" skipped "state isolation prerequisite failed"; return 1
  fi
  phase "$name" "$@" || rc=1
  phase "isolation-$name-after" state_check "$name-after" || rc=1
  return "$rc"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
phase_shape() {
  local validation
  client taskset -c "$CLIENT_CPUS" k6 run --quiet --log-format json --console-output "$D/shape.log" \
    -e URL="$URL" -e IDS="$IDS" -e SHAPE=1 -e SHAPE_VUS="$SHAPE_VUS" -e SEED="$SEED" -e SLOTS="$SLOTS" -e OUT="$D/shape-summary.json" gates/bench/screens.js >/dev/null || return 1
  echo "  shape: $(jq -r '.iterations|tostring' "$D/shape-summary.json") slots; $(jq -r '.elapsed_ms/1000' "$D/shape-summary.json") seconds"
  validation=$(python3 gates/bench/report.py --shape-coverage "$D" 2>&1) || { FAIL_REASON="$validation"; echo "$validation" >&2; return 1; }
  echo "$validation"
}
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
phase_coldstart() {
  client taskset -c "$CLIENT_CPUS" python3 gates/bench/coldstart.py "$CONTAINER" "$URL" "$IDS" "$D/coldstart.json" "$RESTARTS" "$POLL_MS" || return 1
  wait_ready && drain || return 1
  # Restarts clear live sessions. Reauthenticate the two roles outside restart timing.
  client python3 gates/bench/testdata/seed.py --isolation-auth "$URL" "$TESTDATA/ids.json" "$IDS"
}
phase_load() {
  local level rate t0 t1 sampler_ok=1 deadline window_s client_timeout
  state sampler running
  taskset -c "$CLIENT_CPUS" python3 gates/bench/mem_sample.py "$CONTAINER" "$D/mem.csv" "$MEM_SAMPLE_MS" "$SERVER_CPUS" ${DATABASE:+"$DATABASE"} &
  SAMPLER_PID=$!
  deadline=$((SECONDS + HTTP_TIMEOUT_S))
  while [ ! -s "$D/mem.csv" ] && kill -0 "$SAMPLER_PID" 2>/dev/null && (( SECONDS < deadline )); do sleep 0.1; done
  [ -s "$D/mem.csv" ] || sampler_ok=0
  echo '{}' > "$D/windows.json"
  for level in unloaded loaded stress soak; do
    if [ "$level" = soak ]; then explicit soak || continue; else want "$level" || continue; fi
    window_s=$WINDOW_S
    case "$level" in unloaded) rate=$RATE_UNLOADED;; loaded) rate=$RATE_LOADED;; stress) rate=$RATE_STRESS;; soak) rate=$RATE_SOAK; window_s=$SOAK_S;; esac
    if ! phase "drain-$level" drain; then
      state "warmup-$level" skipped "drain failed"; state "$level" skipped "drain failed"; continue
    fi
    if ! isolated_phase "warmup-$level" k6run --console-output "$D/selections-$level-warmup.log" -e RATE="$rate" -e DURATION="${WARMUP_S}s" -e SEED="$WARMUP_SEED" -e OUT="$D/k6-$level-warmup.json"; then
      state "$level" skipped "warm-up failed"; continue
    fi
    if ! phase "isolation-$level-before" state_check "$level-before"; then
      state "$level" skipped "state isolation prerequisite failed"; continue
    fi
    sleep "$(python3 -c 'import sys; print(2*float(sys.argv[1])/1000)' "$MEM_SAMPLE_MS")"
    client_timeout=$PHASE_TIMEOUT_S
    if [ "$level" = soak ]; then   # the client must outlive the hour it is asked to run
      PHASE_TIMEOUT_S=$((SOAK_S + client_timeout))
      jq -n --argjson rate "$RATE_SOAK" --argjson soak_s "$SOAK_S" --argjson skip_s "$SOAK_SKIP_S" --argjson warmup_s "$WARMUP_S" '$ARGS.named' > "$D/soak-params.json"
    fi
    t0=$(date +%s.%N)
    phase "$level" k6run --console-output "$D/selections-$level.log" -e RATE="$rate" -e DURATION="${window_s}s" -e SEED="$SEED" -e OUT="$D/k6-$level.json" || true
    t1=$(date +%s.%N)
    PHASE_TIMEOUT_S=$client_timeout
    jq --arg l "$level" --argjson start "$t0" --argjson end "$t1" '. + {($l): {start:$start,end:$end}}' "$D/windows.json" > "$D/windows.tmp" && mv "$D/windows.tmp" "$D/windows.json"
    # Ensure a bracketing sample is captured before observer requests start.
    sleep "$(python3 -c 'import sys; print(2*float(sys.argv[1])/1000)' "$MEM_SAMPLE_MS")"
    phase "isolation-$level-after" state_check "$level-after" || true
  done
  if phase drain-steady drain; then
    t0=$(date +%s.%N); phase steady sleep "$STEADY_S" || true; t1=$(date +%s.%N)
    jq --argjson start "$t0" --argjson end "$t1" '. + {steady:{start:$start,end:$end}}' "$D/windows.json" > "$D/windows.tmp" && mv "$D/windows.tmp" "$D/windows.json"
  else state steady skipped "drain failed"; fi
  sleep "$(python3 -c 'import sys; print(2*float(sys.argv[1])/1000)' "$MEM_SAMPLE_MS")"
  stop_sampler || sampler_ok=0
  python3 gates/bench/report.py --resource-check "$D" || sampler_ok=0
  ! explicit soak || phase soak-slope python3 gates/bench/soak.py finish "$D" || true
  if (( sampler_ok )); then state sampler completed; else state sampler failed "sampler exit or coverage failed"; FAILED=1; fi
}

# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
phase_ramp() {
  local rate=$RAMP_START reason rc
  jq -n --argjson start "$RAMP_START" --argjson step "$RAMP_STEP_RATE" --argjson step_s "$RAMP_STEP_S" --argjson cap "$RAMP_CAP" --argjson bound_ms "$RAMP_BOUND_MS" \
    --argjson warmup_s "$WARMUP_S" '$ARGS.named' > "$D/ramp-params.json"
  drain || return 1
  k6run --console-output "$D/selections-ramp-warmup.log" -e RATE="$RAMP_START" -e DURATION="${WARMUP_S}s" -e SEED="$WARMUP_SEED" -e OUT="$D/k6-ramp-warmup.json" || return 1
  while (( rate <= RAMP_CAP )); do
    # Not k6run: a step past the knee has slow or failed screens, which is the answer, not a broken window.
    # The per-iteration selection log feeds the picks comparison, which the ramp does not make.
    client taskset -c "$CLIENT_CPUS" k6 run --quiet --log-format json --console-output /dev/null \
      -e SLOTS="$SLOTS" -e SHAPE_VUS="$SHAPE_VUS" -e URL="$URL" -e IDS="$IDS" -e RATE="$rate" -e DURATION="${RAMP_STEP_S}s" -e SEED="$SEED" \
      -e OUT="$D/k6-ramp-$rate.json" gates/bench/screens.js || return 1
    [ -s "$D/k6-ramp-$rate.json" ] || { FAIL_REASON="no k6 summary for $rate screens/s"; return 1; }
    rc=0; reason=$(python3 gates/bench/ramp.py check "$D/k6-ramp-$rate.json" "$RAMP_BOUND_MS") || rc=$?
    case "$rc" in
      0) echo "  ramp: $rate screens/s passed";;
      1) echo "  ramp: stopped at $rate screens/s: $reason"; break;;
      *) FAIL_REASON="ramp.py could not read the $rate screens/s step"; return 1;;
    esac
    rate=$((rate + RAMP_STEP_RATE))
  done
  rc=0; python3 gates/bench/ramp.py finish "$D" || rc=$?
  case "$rc" in
    0) ;;
    1) FAIL_REASON="the ramp has no passing step"; return 1;;
    *) FAIL_REASON="ramp.py could not summarise the ramp"; return 1;;
  esac
}

# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
phase_endpoints() {
  local sets=() entry bound
  for entry in ${ENDPOINT_SETS//,/ }; do sets+=(--set "$entry"); done
  bound=$(python3 gates/bench/endpoints.py plan --bound --count "$ENDPOINT_COUNT" --max-s "$ENDPOINT_MAX_S" --timeout "$HTTP_TIMEOUT_S" "${sets[@]}") ||
    { FAIL_REASON="endpoints.py cannot read the request sets"; return 1; }
  drain || return 1
  # The client must outlive the slowest possible pass (every request at its timeout), not PHASE_TIMEOUT_S.
  PHASE_TIMEOUT_S=$((bound + PHASE_TIMEOUT_S)) client taskset -c "$CLIENT_CPUS" python3 gates/bench/endpoints.py run "$URL" "$IDS" "$D" \
    --count "$ENDPOINT_COUNT" --max-s "$ENDPOINT_MAX_S" --timeout "$HTTP_TIMEOUT_S" "${sets[@]}"
}

# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
phase_ttfs() {
  drain || return 1
  client taskset -c "$CLIENT_CPUS" python3 gates/bench/ttfs.py "$URL" "$IDS" "$D/ttfs.json" "$TTFS_REPS" || return 1
}

seconds_since() { python3 -c 'import sys, time; print(f"{time.time() - float(sys.argv[1]):.3f}")' "$1"; }   # seconds_since UNIX_TIME

# move_to_postgres CONFIG: the stopped Ferrofin's SQLite database into a PostgreSQL of its own, which its next start
# uses. The two share the server's cores; each has the server's memory limit.
move_to_postgres() {
  local config=$1 t0 copy_s vacuum_s version   # called where `set -e` is off: a step that can fail checks itself
  mkdir "$D/postgres" || { FAIL_REASON="cannot create $D/postgres"; return 1; }
  DATABASE=bench-database
  # huge_pages=off: on a host that reserves huge pages, shared_buffers would lie in them and be in no cgroup counter
  postgres_start "$DATABASE" "$D/database-host" --cidfile "$D/database.cid" --user "$(id -u):$(id -g)" --cpuset-cpus "$SERVER_CPUS" \
    --memory "$MEMORY" --memory-swap "$MEMORY" -v "$D/postgres:/var/lib/postgresql/data" "$POSTGRES_IMAGE" -c huge_pages=off || return 1
  t0=$(date +%s.%N)
  postgres_copy "$(cat "$D/database-host")" "$config" "$D/copy.log" --name bench-copy --cidfile "$D/copy.cid" --cpuset-cpus "$SERVER_CPUS" \
    "$FERROFIN_BENCH_IMAGE" || return 1
  copy_s=$(seconds_since "$t0"); t0=$(date +%s.%N)
  # A server in use has had its autovacuum by now; without this one it would run inside a measured window.
  postgres_docker "$READY_TIMEOUT_S" exec "$DATABASE" psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -qc 'VACUUM (ANALYZE)' ||
    { FAIL_REASON="cannot vacuum the copied database"; return 1; }
  vacuum_s=$(seconds_since "$t0")
  version=$(docker_cmd exec "$DATABASE" psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atc "SELECT split_part(current_setting('server_version'), ' ', 1)") ||
    { FAIL_REASON="cannot read the PostgreSQL version"; return 1; }
  ! grep -qs '^\[database\]' "$config/config.toml" || { FAIL_REASON="$config/config.toml names a database already"; return 1; }
  if ! { jq -n --arg image "$POSTGRES_IMAGE" --arg version "$version" --argjson copy_s "$copy_s" --argjson vacuum_s "$vacuum_s" '$ARGS.named' > "$D/database.json" &&
         rm -f -- "$config"/data/jellyfin.db* &&
         printf '\n[database]\nbackend = "postgres"\nhost = "%s"\nuser = "%s"\nname = "%s"\npassword = "%s"\n' \
           "$(cat "$D/database-host")" "$POSTGRES_USER" "$POSTGRES_DB" "$POSTGRES_PASSWORD" >> "$config/config.toml"; }; then
    FAIL_REASON="cannot point the server at its PostgreSQL"; return 1
  fi
  echo "  database: $POSTGRES_IMAGE, copied in ${copy_s}s, vacuumed in ${vacuum_s}s"
}

run_server() {
  set -e
  NAME=$1; URL=http://127.0.0.1:$(port_of "$1"); D=$OUT/$1; CONTAINER=bench-$1; DATABASE=""
  ALL_PLUGINS=0; [ "$1" = jellyfin ] || ALL_PLUGINS=1   # every Ferrofin plugin off; Jellyfin's in-tree ones cannot be
  local cfg=$D/config cache=$D/cache
  echo "== $1 ($(image_of "$1")) → $D"
  [ -e "$cfg" ] && die "$cfg exists — a run dir is never reused"
  mkdir -p "$D"
  FAILED=0; CLIENT_PID=""; SAMPLER_PID=""; CURRENT_PHASE=""
  echo '{}' > "$D/phases.json"
  state startup pending; state startup-drain pending; state cleanup pending; state isolation-setup pending
  for selected in counts shape coldstart ttfs; do ! want "$selected" || state "$selected" pending; done
  ! explicit ramp || state ramp pending
  ! explicit endpoints || state endpoints pending
  for selected in unloaded loaded stress soak; do
    if { [ "$selected" != soak ] && want "$selected"; } || { [ "$selected" = soak ] && explicit soak; }; then
      state "$selected" pending; state "warmup-$selected" pending; state "drain-$selected" pending
      state sampler pending; state steady pending; state drain-steady pending
    fi
  done
  trap cleanup EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  CURRENT_PHASE=startup; state startup running
  # provision: fresh copy of the test data; media read-only, no flag removes it
  local source=$TESTDATA/config
  if [ "$1" = jellyfin ]; then
    source=$TESTDATA/jellyfin/config
    cp "$TESTDATA/jellyfin/preparation.json" "$D/preparation.json"
  fi
  cp -r --reflink=auto "$source" "$cfg"; mkdir -p "$cache"
  isolation_realtime_monitor_off "$cfg" || die "$NAME: $FAIL_REASON"
  local env=(); [ "$1" != jellyfin ] && env=(-e FERROFIN_DATA_DIR=/config -e FERROFIN_CACHE_DIR=/cache)
  # the server log is the one diagnostic a failed phase needs: always captured, on any exit
  timeout --kill-after=2 "$READY_TIMEOUT_S" docker run -d --cidfile "$D/container.cid" --name "$CONTAINER" --user "$(id -u):$(id -g)" --cpuset-cpus "$SERVER_CPUS" \
    --memory "$MEMORY" --memory-swap "$MEMORY" \
    -p "127.0.0.1:$(port_of "$1"):8096" "${env[@]}" -v "$cfg:/config" -v "$cache:/cache" -v "$TESTDATA/media:/media:ro" \
    "$(image_of "$1")" >/dev/null
  wait_ready || die "$NAME did not start — see $D/server.log"
  api "/System/Info/Public" > "$D/system-info.json"
  if [ "$1" = jellyfin ]; then
    local expected_version; expected_version=$(jq -r '.validation.system_info.Version' "$TESTDATA/jellyfin/preparation.json")
    [ "$(jq -r .Version "$D/system-info.json")" = "$expected_version" ] || die "expected Jellyfin $expected_version"
    python3 gates/bench/oracle.py matches "$expected_version" || die "the Jellyfin image is not the oracle release"
  fi
  disable_plugins "$cfg"
  # Empty schedules persist across the provisioning restart, startup triggers included; this also suppresses
  # automatic metadata/image/plugin maintenance during measurements.
  isolation_disable_triggers || die "$NAME: could not disable automatic tasks: $FAIL_REASON"
  # Jellyfin unloads disabled plugin assemblies only on restart. Do this outside timing.
  docker_cmd stop --time "$CLEANUP_TIMEOUT_S" "$CONTAINER" >/dev/null
  docker_cmd start "$CONTAINER" >/dev/null
  wait_ready || die "$NAME: isolation restart failed"
  isolation_verify "$ALL_PLUGINS" || die "$NAME: $FAIL_REASON"
  # Jellyfin boots the config its preparation scanned under 12.x; give Ferrofin the
  # equivalent one full scan of its adopted copy, then a fresh process, as Jellyfin's scan
  # ran in its preparation: no scan heap is left in the memory numbers.
  if [ "$1" != jellyfin ]; then
    PHASE_TIMEOUT_S=${PREPARE_TIMEOUT_S:-1800} client python3 gates/bench/testdata/seed.py --scan "$URL" "$TESTDATA/ids.json" "$D/scan.json" \
      || die "$NAME: library scan failed: ${FAIL_REASON:-see the traceback above, or $D/server.log}"
    docker_cmd stop --time "$CLEANUP_TIMEOUT_S" "$CONTAINER" >/dev/null
    [ "$1" != ferrofin-postgres ] || move_to_postgres "$cfg" || die "$NAME: $FAIL_REASON"
    docker_cmd start "$CONTAINER" >/dev/null
    wait_ready || die "$NAME: post-scan restart failed"
    [ -z "$DATABASE" ] || [ ! -e "$cfg/ferrofin.db" ] || die "$NAME: the server is on SQLite, not on PostgreSQL"
    isolation_verify "$ALL_PLUGINS" || die "$NAME: $FAIL_REASON"
  fi
  state startup completed; CURRENT_PHASE=""
  phase startup-drain drain || exit 1
  docker_cmd inspect -f '{{.Config.Image}} {{.Image}}' "$CONTAINER" > "$D/image.txt"
  phase isolation-setup setup_users || exit 1
  ! want counts || phase counts || true
  ! want shape || isolated_phase shape phase_shape || true
  ! want coldstart || isolated_phase coldstart phase_coldstart || true
  { ! want unloaded && ! want loaded && ! want stress && ! explicit soak; } || phase_load
  ! want ttfs || isolated_phase ttfs phase_ttfs || true
  ! explicit ramp || isolated_phase ramp phase_ramp || true
  ! explicit endpoints || isolated_phase endpoints phase_endpoints || true
  exit "$FAILED"
}

rc=0; SERVER_PID=""
# shellcheck disable=SC2317,SC2329  # only reachable through phase/isolated_phase/trap dispatch; SC2317 before 0.11
interrupt_run() {
  gates_ack
  trap - INT TERM
  # the server's shell had the TERM too (gates_supervise sends it to the whole worker group). Under bash 5.2
  # one that lands mid-parse exits it at once with status 2 (set -e), through its cleanup, which then records
  # "exit 2". gates_stop waits for that cleanup, and would send the TERM again to a shell that dropped it.
  [ -z "$SERVER_PID" ] || gates_stop "$SERVER_PID"
  exit 130
}
trap interrupt_run INT TERM
for s in ${SERVERS//,/ }; do
  set +e
  run_server "$s" &
  SERVER_PID=$!
  wait "$SERVER_PID"
  status=$?
  SERVER_PID=""
  set -e
  (( status == 0 )) || rc=1
done
python3 gates/bench/report.py "$OUT" > "$OUT/report.md" || rc=1
python3 gates/bench/report.py --html "$OUT" > /dev/null || rc=1
echo "report: $OUT/report.md, $OUT/report.html  —  compare in the browser: python3 gates/bench/report.py --serve 8097 $(dirname "$OUT")"
exit "$rc"
