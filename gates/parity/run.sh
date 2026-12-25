#!/usr/bin/env bash
# The live parity replay: send jellyfin-web-shaped requests to a Jellyfin and a Ferrofin that serve
# the same library, compare the answers, match the differences against the ledger, and write a
# report. See gates/parity/README.md.
#
#   run.sh --oracle IMAGE --ferrofin IMAGE [--testdata DIR] [--requests FILE] [--out DIR] [--gate]
#   run.sh --databases postgres:17|sqlite --ferrofin IMAGE [--testdata DIR] [--requests FILE] [--out DIR]
#
#   --oracle     the Jellyfin image (the pinned release image in gates/bench/testdata/jellyfin-image.txt)
#   --ferrofin   the Ferrofin image under test
#   --databases  compare Ferrofin's two databases instead of two servers: the image on SQLite, which takes the
#                oracle's place, against the same image on this PostgreSQL image, its data put there by
#                `database copy`. `sqlite` compares SQLite with itself, which must report nothing.
#   --testdata   the benchmark corpus (config/, media/, ids.json, jellyfin/): default
#                $FERROFIN_GATES_DIR/fixtures/bench-testdata
#   --requests   a request file, or a directory of them (every *.jsonl in it); repeat it to send several
#                sets as one (the sweep and the edge cases: --requests gates/parity/requests/sweep
#                --requests gates/parity/requests/edge): default
#                gates/parity/requests/tracer.jsonl, and every set with --databases; the full sweep is
#                gates/parity/requests/sweep. Its writes each run
#                on a fresh database copy: gates/parity/reset.sh restores both servers to the snapshot taken at boot
#   --out        the run directory: default $FERROFIN_GATES_DIR/runs/parity-<name>; never reused
#                (the output root's layout is in gates/lib.sh)
#   --gate       a release-gate run: an --oracle other than the pin is refused (an ad-hoc run only
#                warns), and the cores must be pinned. A Jellyfin release newer than the pin is noted
#                and recorded in run.json, never refused, on any run
#
# Exit: 0 no new difference; 1 a new difference or a run failure (a server did not boot, the cap
# passed, a reset failed); 2 the arguments or inputs were refused before anything started.
#
# Settings (environment): PARITY_CAP_S (the whole run's limit, default 7200 = 2 hours),
# PARITY_REQUEST_TIMEOUT (seconds per request, 10 to 120, default 30), PARITY_CONCURRENCY (reads in
# flight per server, 1 to 8, default 4; writes always run one at a time), PARITY_ORACLE_PORT /
# PARITY_FERROFIN_PORT, PARITY_PIN (0: no cpusets and no idle-core check, for hosts without the
# benchmark's core layout and for the harness's own tests), SERVER_CPUS, CLIENT_CPUS, MEMORY,
# CORE_IDLE_MIN, READY_TIMEOUT_S, DRAIN_TIMEOUT_S, HTTP_TIMEOUT_S, CLEANUP_TIMEOUT_S.
#
# Only copies of the corpus are booted, its media is mounted read-only, and nothing touches a real
# library. Waits use readiness signals (/System/Ping, idle /ScheduledTasks), never fixed sleeps.
# Requires: docker, python3, jq, curl, timeout; taskset when pinning.
set -euo pipefail
CALLER=$PWD
cd "$(dirname "$0")/../.."
START_EPOCH=$(date +%s)
# shellcheck source=gates/lib.sh
source gates/lib.sh          # the output root and the local-disk check
# shellcheck source=gates/parity/lib.sh
source gates/parity/lib.sh   # READY_TIMEOUT_S, HTTP_TIMEOUT_S, CLEANUP_TIMEOUT_S, KILL_GRACE_S; POLL_S, the readiness check and the isolation steps (gates/isolation.sh)
gates_supervise "$CALLER" "$0" "$@"   # the run itself goes to a worker (gates/lib.sh, gl-968)

PARITY_CAP_S=${PARITY_CAP_S:-7200}
PARITY_REQUEST_TIMEOUT=${PARITY_REQUEST_TIMEOUT:-30}
PARITY_CONCURRENCY=${PARITY_CONCURRENCY:-4}   # reads in flight per server; writes are serial (decision D4)
DRAIN_TIMEOUT_S=${DRAIN_TIMEOUT_S:-300}   # this and the settings below are gates/bench/run.sh's
CORE_IDLE_MIN=${CORE_IDLE_MIN:-$GATES_CORE_IDLE_MIN}   # the server and client cores must be this idle before a run starts
SERVER_CPUS=${SERVER_CPUS:-$GATES_SERVER_CPUS}         # the benchmark's server cpuset: each server gets half of it
CLIENT_CPUS=${CLIENT_CPUS:-$GATES_CLIENT_CPUS}
MEMORY=${MEMORY:-8g}                   # per server, swap disabled
PIN=${PARITY_PIN:-1}
ORACLE_PORT=${PARITY_ORACLE_PORT:-18111}    # beside the benchmark's 18101 and 18103
FERROFIN_PORT=${PARITY_FERROFIN_PORT:-18113}

ORACLE_IMAGE=""; FERROFIN_IMAGE=""; DATABASES=""; GATE=false
TESTDATA=""; REQUESTS=(); OUT=""
die() { echo "parity: $*" >&2; exit 2; }
while [ $# -gt 0 ]; do
  case "$1" in --oracle|--ferrofin|--databases|--testdata|--requests|--out) [ $# -ge 2 ] || die "$1 needs a value";; esac
  case "$1" in
    --oracle) ORACLE_IMAGE=$2; shift 2;;
    --ferrofin) FERROFIN_IMAGE=$2; shift 2;;
    --databases) DATABASES=$2; shift 2;;
    --testdata) TESTDATA=$2; shift 2;;
    --requests) REQUESTS+=("$2"); shift 2;;
    --out) OUT=$2; shift 2;;
    --gate) GATE=true; shift;;
    *) die "unknown $1";;
  esac
done
abs() { case "$1" in /*) echo "$1";; *) echo "$CALLER/$1";; esac; }   # user paths are relative to the caller's shell
if [ -n "$DATABASES" ]; then
  if [ -n "$ORACLE_IMAGE" ] || $GATE; then die "--databases compares one Ferrofin image with itself: it takes no --oracle and no --gate"; fi
  ORACLE_IMAGE=$FERROFIN_IMAGE
fi
if [ -z "$ORACLE_IMAGE" ] || [ -z "$FERROFIN_IMAGE" ]; then die "--oracle IMAGE and --ferrofin IMAGE are required"; fi
for setting in PARITY_CAP_S PARITY_REQUEST_TIMEOUT PARITY_CONCURRENCY READY_TIMEOUT_S DRAIN_TIMEOUT_S HTTP_TIMEOUT_S CLEANUP_TIMEOUT_S ORACLE_PORT FERROFIN_PORT; do
  [[ "${!setting}" =~ ^[1-9][0-9]*$ ]] || die "$setting must be a positive integer"
done
(( PARITY_REQUEST_TIMEOUT >= 10 && PARITY_REQUEST_TIMEOUT <= 120 )) || die "PARITY_REQUEST_TIMEOUT is 10 to 120 seconds"   # diff.py holds the same range
(( PARITY_CONCURRENCY <= 8 )) || die "PARITY_CONCURRENCY is 1 to 8"   # diff.py holds the same range
(( PARITY_CAP_S <= 7200 )) || die "PARITY_CAP_S is at most 7200: a run is capped at two hours"
(( ORACLE_PORT <= 65535 && FERROFIN_PORT <= 65535 && ORACLE_PORT != FERROFIN_PORT )) || die "the two ports are different and at most 65535"
[[ "$PIN" =~ ^[01]$ ]] || die "PARITY_PIN is 0 or 1"
! $GATE || [ "$PIN" = 1 ] || die "a release-gate run is pinned: PARITY_PIN=0 is for ad-hoc runs and the harness's own tests"
[ -n "$TESTDATA" ] || TESTDATA=$(gates_dir parity fixtures/bench-testdata) || exit 2
TESTDATA=$(realpath -m "$(abs "$TESTDATA")")
REQUEST_SETS=$PWD/gates/parity/requests
if (( ! ${#REQUESTS[@]} )); then
  REQUESTS=("$REQUEST_SETS/tracer.jsonl")
  [ -z "$DATABASES" ] || REQUESTS=("$REQUEST_SETS"/{sweep,edge,databases,writes.jsonl})
fi
request_args=()   # --requests once per set, in the order given: they are sent as one set
for i in "${!REQUESTS[@]}"; do REQUESTS[i]=$(realpath -m "$(abs "${REQUESTS[i]}")"); request_args+=(--requests "${REQUESTS[i]}"); done
# What two databases may differ in is a list of its own; the ledger and the filed issues are about Jellyfin.
[ -z "$DATABASES" ] || request_args+=(--ledger "$PWD/gates/parity/databases.toml" --filed /dev/null)
export READY_TIMEOUT_S HTTP_TIMEOUT_S CLEANUP_TIMEOUT_S   # gates/parity/reset.sh waits as the boot does
DEADLINE=$((START_EPOCH + PARITY_CAP_S))

SHA=$(git rev-parse --short HEAD 2>/dev/null || echo nogit)
run_name() {
  local base n=1 candidate
  base="parity-${DATABASES:+databases-}$(date +%Y%m%d-%H%M)-$SHA"
  [ -z "$(git status --porcelain 2>/dev/null)" ] || base="$base-dirty"
  candidate=$base
  while [ -e "$RUNS_DIR/$candidate" ]; do n=$((n + 1)); candidate="$base-run$n"; done
  echo "$candidate"
}
[ -n "$OUT" ] || { RUNS_DIR=$(gates_dir parity runs) || exit 2; OUT=$RUNS_DIR/$(run_name); }
OUT=$(realpath -m "$(abs "$OUT")")
# Every run copies and boots the corpus: that load belongs on a local disk, never a network share.
command -v findmnt >/dev/null || die "findmnt not installed"
gates_require_local "$TESTDATA" && gates_require_local "$OUT" || exit 2

# ── preflight: nothing is booted, so a refusal leaves no run directory ─────────────────────────
for t in docker python3 jq curl timeout; do command -v "$t" >/dev/null || die "$t not installed"; done
[ "$PIN" = 0 ] || command -v taskset >/dev/null || die "taskset not installed (PARITY_PIN=0 runs without it)"
[ ! -e "$OUT" ] || die "$OUT exists: a run directory is never reused"
IDS=$TESTDATA/ids.json
[ -f "$IDS" ] || die "no $IDS: build the test data first (gates/bench/testdata/build.sh)"
jq -e '.user and .user_name and .password' "$IDS" >/dev/null || die "$IDS lacks the browse user (user, user_name, password)"
python3 gates/parity/diff.py check "${request_args[@]}" ${DATABASES:+--requests "$REQUEST_SETS/edits.jsonl"} --ids "$IDS" >/dev/null || exit 2   # its message is on stderr
for d in config media jellyfin/config; do [ -d "$TESTDATA/$d" ] || die "no $TESTDATA/$d: build and prepare the test data (gates/bench/testdata/build.sh --prepare-jellyfin)"; done
images=("$ORACLE_IMAGE" "$FERROFIN_IMAGE")
[[ "$DATABASES" =~ ^(sqlite)?$ ]] || images+=("$DATABASES")
for image in "${images[@]}"; do docker_cmd image inspect "$image" >/dev/null 2>&1 || die "image $image missing"; done
expected_image=$(docker_cmd image inspect -f '{{.Id}}' "$ORACLE_IMAGE")
expected_ids=$(sha256sum "$IDS" | cut -d' ' -f1)
PREP=$TESTDATA/jellyfin/preparation.json
ORACLE_PIN='{}'
if [ -z "$DATABASES" ]; then   # the oracle is a Jellyfin
  [ -f "$PREP" ] || die "prepare Jellyfin first: gates/bench/testdata/build.sh --prepare-jellyfin '$TESTDATA'"
  expected_source=$(sha256sum "$TESTDATA/config/data/jellyfin.db" | cut -d' ' -f1)
  jq -e --arg image "$expected_image" --arg source "$expected_source" --arg ids "$expected_ids" \
    '.image_id == $image and .source_db_sha256 == $source and .ids_sha256 == $ids' "$PREP" >/dev/null \
    || die "the Jellyfin preparation does not match this oracle image and source fixture"
  # The oracle is the Jellyfin release this branch pins, UPSTREAM_TAG by digest (gates/bench/oracle.py): a
  # newer release is noted and recorded with it in run.json, never refused (owner decision 2026-10-25).
  ORACLE_PIN=$(python3 gates/bench/oracle.py check) || die "cannot read the oracle pin (see above)"
  if [ "$ORACLE_IMAGE" != "$(jq -r .image <<<"$ORACLE_PIN")" ]; then
    $GATE && die "--oracle $ORACLE_IMAGE is not the pinned oracle $(jq -r .image <<<"$ORACLE_PIN")"
    echo "parity: warning: --oracle $ORACLE_IMAGE is not the pinned oracle $(jq -r .image <<<"$ORACLE_PIN")" >&2
  fi
fi
[ -z "$(docker_cmd ps -aq --filter name='^parity-')" ] || die "a parity-* container exists (docker rm -f it first)"
if [ "$PIN" = 1 ]; then
  [[ "$SERVER_CPUS" =~ ^([0-9]+)-([0-9]+)$ ]] || die "SERVER_CPUS is one range such as 8-15"
  lo=${BASH_REMATCH[1]}; hi=${BASH_REMATCH[2]}
  (( (hi - lo + 1) % 2 == 0 && hi > lo )) || die "SERVER_CPUS needs an even number of cpus to give each server half"
  half=$(( (hi - lo + 1) / 2 ))
  ORACLE_CPUS=$lo-$((lo + half - 1)); FERROFIN_CPUS=$((lo + half))-$hi
  gates_idle_check "$SERVER_CPUS" "$CLIENT_CPUS" "$CORE_IDLE_MIN" || exit 2
fi

# ── the run ───────────────────────────────────────────────────────────────────────────────────
FAIL_REASON=""; CAP_EXCEEDED=false
# shellcheck disable=SC2317,SC2329  # invoked by the EXIT trap (SC2317 is the code before shellcheck 0.11)
cleanup() {   # the EXIT trap: stops what runs, removes the containers, and makes sure a report exists
  local rc=$? name cleanup_rc=0 give_up
  set +e
  trap - EXIT
  trap '' INT TERM HUP   # a second signal must not abort the teardown
  gates_ack
  # Stop whatever is still running first: a boot in progress, the comparison. Each by its PID: a bare
  # `wait` in an EXIT trap after a kill can loop forever on bash 5.3 before patch 10 (bash53-010), the
  # bash Ubuntu 26.04 ships (gl-1825).
  for job in ${ORACLE_PID:-} ${FERROFIN_PID:-} ${COMPARE_PID:-}; do kill "$job" 2>/dev/null; wait "$job" 2>/dev/null; done
  # A boot's `timeout docker run` leads its own process group and outlives its killed subshell (a signal
  # to the script's group kills the subshell first, so the create is orphaned). Find it by its command
  # line and stop it before the removals below: a container must not appear after them. Look only in this
  # run's own session (-s 0, gates_supervise makes it): another run of the harness's tests has the same names.
  give_up=$((SECONDS + CLEANUP_TIMEOUT_S))
  # A reset in flight leads a session of its own (diff.py stops it on a signal; this is the backstop for a
  # diff.py killed outright): stop its whole session, the docker calls it is waiting on included.
  for pid in $(pgrep -f -- "gates/parity/reset.sh $OUT\$"); do pkill -KILL -s "$pid" 2>/dev/null; done
  for name in oracle ferrofin copy database; do
    pkill -TERM -s 0 -f -- "--name parity-$name " 2>/dev/null
    while pgrep -s 0 -f -- "--name parity-$name " >/dev/null 2>&1 && (( SECONDS < give_up )); do sleep 0.1; done   # a short poll, bounded by give_up
  done
  for name in oracle ferrofin copy database; do
    if [ -s "$OUT/$name/container.cid" ] || [ -d "$OUT/$name" ]; then
      timeout --kill-after="$KILL_GRACE_S" "$CLEANUP_TIMEOUT_S" docker logs "parity-$name" > "$OUT/$name/server.log" 2>&1
      timeout --kill-after="$KILL_GRACE_S" "$CLEANUP_TIMEOUT_S" docker rm -fv "parity-$name" >/dev/null 2>&1 || {
        # docker rm of a container that never started is not a failure of the run
        timeout --kill-after="$KILL_GRACE_S" "$CLEANUP_TIMEOUT_S" docker inspect "parity-$name" >/dev/null 2>&1 && cleanup_rc=1
      }
    fi
  done
  # A run that ends any way at all leaves a report.
  if [ ! -f "$OUT/report.html" ]; then
    flag=(); ! $CAP_EXCEEDED || flag=(--cap-exceeded)
    python3 gates/parity/diff.py failure --out "$OUT" --reason "${FAIL_REASON:-interrupted or aborted (exit $rc)}" "${flag[@]}" >/dev/null 2>&1
    (( rc )) || rc=1
  fi
  # The documented exits are 0, 1 and (signals) 129, 130 and 143; a set -e abort must not leak a command's own status.
  case "$rc" in 0|1|129|130|143) ;; *) rc=1;; esac
  (( cleanup_rc )) && { echo "parity: a container could not be removed" >&2; (( rc )) || rc=1; }
  exit "$rc"
}
mkdir -p "$OUT"
trap cleanup EXIT   # from here on, however the run ends it leaves a report
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP   # a closed terminal or a dropped ssh session
DIRTY=$([ -z "$(git status --porcelain 2>/dev/null)" ] && echo false || echo true)
requests_digest() {   # one digest over every request set in the order given (a directory: its *.jsonl in name order)
  local set
  for set in "${REQUESTS[@]}"; do
    if [ -d "$set" ]; then find "$set" -maxdepth 1 -name '*.jsonl' -print0 | LC_ALL=C sort -z | xargs -0 cat; else cat "$set"; fi
  done | sha256sum | cut -d' ' -f1
}
jq -n --arg name "$(basename "$OUT")" --arg sha "$SHA" --argjson dirty "$DIRTY" --argjson cap "$PARITY_CAP_S" --argjson timeout "$PARITY_REQUEST_TIMEOUT" \
  --argjson started "$START_EPOCH" --argjson concurrency "$PARITY_CONCURRENCY" --argjson oracle "$ORACLE_PIN" --arg oracle_image "$ORACLE_IMAGE" --arg oracle_id "$expected_image" \
  --arg ferrofin_image "$FERROFIN_IMAGE" --arg ferrofin_id "$(docker_cmd image inspect -f '{{.Id}}' "$FERROFIN_IMAGE")" \
  --arg host "$(uname -srm)" --arg cpu "$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2 | xargs || true)" \
  --arg ids_sha "$expected_ids" --arg requests_sha "$(requests_digest)" --argjson gate "$GATE" --arg pin "$PIN" \
  --arg server_cpus "${ORACLE_CPUS:-} ${FERROFIN_CPUS:-}" --arg databases "$DATABASES" \
  '{name:$name, sha:$sha, dirty:$dirty, started:$started, cap_s:$cap, request_timeout_s:$timeout, concurrency:$concurrency, gate:$gate, pinned:($pin == "1"),
    oracle:($oracle + {image:$oracle_image, image_id:$oracle_id}), ferrofin:{image:$ferrofin_image, image_id:$ferrofin_id},
    host:$host, cpu:$cpu, ids_sha256:$ids_sha, requests_sha256:$requests_sha, server_cpus:$server_cpus}
    + if $databases == "" then {} else {databases:$databases, sides:["SQLite", (if $databases == "sqlite" then "SQLite again" else "PostgreSQL" end)]} end' > "$OUT/run.json"
echo "parity: oracle ${DATABASES:+SQLite, compared with $DATABASES: }$ORACLE_IMAGE, ferrofin $FERROFIN_IMAGE; cap ${PARITY_CAP_S}s; output $OUT"

auth() { echo "MediaBrowser Client=\"parity\", Device=\"parity\", DeviceId=\"parity-run\", Version=\"1\", Token=\"$1\""; }
reason() { echo "$*" > "$D/failed"; echo "parity: $NAME: $*" >&2; }   # inside a server's boot subshell
api() { curl -sf --connect-timeout "$HTTP_TIMEOUT_S" --max-time "$HTTP_TIMEOUT_S" -H "Authorization: $(auth "$TOKEN")" "$URL$1"; }
api_post() { curl -sf --connect-timeout "$HTTP_TIMEOUT_S" --max-time "$HTTP_TIMEOUT_S" -X POST -H "Authorization: $(auth "$TOKEN")" -H 'Content-Type: application/json' --data "${2:-}" "$URL$1" >/dev/null; }
# gates/isolation.sh (through gates/parity/lib.sh) holds the isolation steps gates/bench/run.sh takes too. A plugin
# that cannot be uninstalled (an in-tree one: TMDb, OMDb, …) stays as it is on both servers: Jellyfin cannot
# disable it, and its state and settings pages are answers to compare, so parity passes ALL=0 for both servers
# (gates/bench/run.sh disables every Ferrofin plugin, for load).
snapshot() {   # what gates/parity/reset.sh restores before each write
  mkdir -p "$D/pristine"
  if ! cp -r --reflink=auto "$D/config" "$D/pristine/config" || ! cp -r --reflink=auto "$D/cache" "$D/pristine/cache"; then
    reason "cannot snapshot the isolated configuration"; return 1
  fi
}
isolate_server() {   # switches the server's plugins and tasks off, and restarts it from its snapshot
  TOKEN=$(python3 gates/parity/diff.py login --url "$URL" --ids "$IDS" --timeout "$HTTP_TIMEOUT_S") || { reason "cannot sign in as the browse user"; return 1; }
  { isolation_disable_plugins 0 && isolation_disable_triggers; } || { reason "could not disable plugins and automatic tasks: $FAIL_REASON"; return 1; }
  if [ -n "$DATABASES" ]; then   # names and dates on which two databases may part, over HTTP
    python3 gates/parity/diff.py send --url "$URL" --ids "$IDS" --requests gates/parity/requests/edits.jsonl 2> "$D/edits.err" || { reason "$(cat "$D/edits.err")"; return 1; }
  fi
  # Jellyfin unloads disabled plugin assemblies only on restart. While the server is stopped, its isolated
  # configuration is the snapshot every write starts from.
  stop_container "parity-$NAME" || { reason "isolation restart failed (stop)"; return 1; }
  snapshot || return 1
  docker_cmd start "parity-$NAME" >/dev/null || { reason "isolation restart failed (start)"; return 1; }
  wait_ready || { reason "did not come back after the isolation restart"; return 1; }
}
boot_server() {   # boot_server NAME IMAGE CONFIG_SOURCE PORT CPUS: runs in a background subshell, never exits the run
  NAME=$1; local image=$2 source=$3 port=$4 cpus=$5 started=$SECONDS
  D=$OUT/$NAME; URL=http://127.0.0.1:$port; TOKEN=""
  local cfg=$D/config cache=$D/cache env=() cpuset=() isolated=false
  mkdir -p "$D" "$cache"
  echo "$URL" > "$D/url"   # for gates/parity/reset.sh
  cp -r --reflink=auto "$source" "$cfg" || { reason "cannot copy the configuration"; return 1; }
  isolation_no_wasm "$cfg" || { reason "$FAIL_REASON"; return 1; }
  isolation_realtime_monitor_off "$cfg" || { reason "$FAIL_REASON"; return 1; }
  # Ferrofin's compiled-in extensions (Intro Skipper, Merge Versions, …) are plugins Jellyfin does not have: off.
  [ "$image" != "$FERROFIN_IMAGE" ] || env=(-e FERROFIN_DATA_DIR=/config -e FERROFIN_CACHE_DIR=/cache -e FERROFIN_DISABLE_EXTENSIONS=1)
  # Two databases are compared on what they hold: no request may ask the internet, whose answers change (as gates/adoption/run.sh).
  [ -z "$DATABASES" ] || env+=(-e HTTP_PROXY=http://127.0.0.1:9 -e HTTPS_PROXY=http://127.0.0.1:9 -e ALL_PROXY=http://127.0.0.1:9 -e "NO_PROXY=127.0.0.1,localhost")
  if [ "$NAME" = ferrofin ] && [ -n "$DATABASES" ]; then   # CONFIG_SOURCE is the first server's snapshot, so this one's too
    isolated=true
    if [ -d "$OUT/database" ]; then
      env+=(-e FERROFIN_DATABASE_BACKEND=postgres -e "FERROFIN_DATABASE_HOST=$(cat "$OUT/database/host")" -e FERROFIN_DATABASE_USER=postgres
            -e FERROFIN_DATABASE_NAME=ferrofin -e FERROFIN_DATABASE_PASSWORD=parity)
      rm -f -- "$cfg"/data/jellyfin.db*   # a server that fell back to SQLite must not find the data there
    fi
    cp -r --reflink=auto "$source/../cache/." "$cache" || { reason "cannot copy the cache"; return 1; }
    snapshot || return 1
  fi
  [ "$PIN" = 0 ] || cpuset=(--cpuset-cpus "$cpus")
  timeout --kill-after="$KILL_GRACE_S" "$READY_TIMEOUT_S" docker run -d --cidfile "$D/container.cid" --name "parity-$NAME" --hostname parity-server --user "$(id -u):$(id -g)" "${cpuset[@]}" \
    --memory "$MEMORY" --memory-swap "$MEMORY" -p "127.0.0.1:$port:8096" "${env[@]}" \
    -v "$cfg:/config" -v "$cache:/cache" -v "$TESTDATA/media:/media:ro" "$image" >/dev/null || { reason "docker could not start $image"; return 1; }
  wait_ready || { reason "did not answer /System/Ping within ${READY_TIMEOUT_S}s"; return 1; }
  api_version=$(curl -sf --max-time "$HTTP_TIMEOUT_S" "$URL/System/Info/Public" | jq -r .Version) || { reason "cannot read its version"; return 1; }
  if [ "$NAME" = oracle ] && [ -z "$DATABASES" ]; then
    [ "$api_version" = "$(jq -r '.validation.system_info.Version' "$PREP")" ] || { reason "expected Jellyfin $(jq -r '.validation.system_info.Version' "$PREP"), got $api_version"; return 1; }
    python3 gates/bench/oracle.py matches "$api_version" 2> "$D/oracle-matches.err" || { reason "$(cat "$D/oracle-matches.err")"; return 1; }
  fi
  $isolated || isolate_server || return 1
  TOKEN=$(python3 gates/parity/diff.py login --url "$URL" --ids "$IDS" --timeout "$HTTP_TIMEOUT_S") || { reason "cannot sign in after the restart"; return 1; }
  isolation_verify 0 || { reason "$FAIL_REASON"; return 1; }
  isolation_tasks_idle || { reason "$FAIL_REASON"; return 1; }
  jq -n --argjson boot_s "$((SECONDS - started))" --arg version "$api_version" '{boot_s:$boot_s, version:$version}' > "$D/boot.json"
}

start_database() {   # the PostgreSQL of --databases, filled by `database copy` from the first server's snapshot
  local give_up=$((SECONDS + READY_TIMEOUT_S)) cpuset=()
  NAME=database; D=$OUT/database
  mkdir -p "$D" "$OUT/copy"
  [ "$PIN" = 0 ] || cpuset=(--cpuset-cpus "$FERROFIN_CPUS")
  timeout --kill-after="$KILL_GRACE_S" "$READY_TIMEOUT_S" docker run -d --name parity-database "${cpuset[@]}" --memory "$MEMORY" --memory-swap "$MEMORY" \
    -e POSTGRES_PASSWORD=parity "$DATABASES" >/dev/null || { reason "docker could not start $DATABASES"; return 1; }
  # over TCP: the image's first start answers on the socket alone while it sets the database up
  until docker_cmd exec parity-database pg_isready -q -h 127.0.0.1 -U postgres; do
    (( SECONDS < give_up )) || { reason "did not accept connections within ${READY_TIMEOUT_S}s"; return 1; }
    sleep "$POLL_S"
  done
  database_exec createdb -U postgres ferrofin >&2 || { reason "cannot create the database"; return 1; }
  docker_cmd inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' parity-database > "$D/host" || { reason "has no address"; return 1; }
  timeout --kill-after="$KILL_GRACE_S" "$READY_TIMEOUT_S" docker run --name parity-copy --user "$(id -u):$(id -g)" -v "$OUT/oracle/pristine/config:/config" \
    -e FERROFIN_DATA_DIR=/config -e FERROFIN_DATABASE_TO_PASSWORD=parity "$FERROFIN_IMAGE" \
    database copy --to postgres --to-host "$(cat "$D/host")" --to-user postgres --to-name ferrofin > "$OUT/copy/copy.log" 2>&1 \
    || { reason "database copy failed: $(tail -n1 "$OUT/copy/copy.log")"; return 1; }
  # `database copy` leaves the tables without statistics, and a list then takes minutes until autovacuum
  # reaches them. This line goes once the copy gathers them itself (gl-652).
  database_exec psql -U postgres -d ferrofin -qc ANALYZE >&2 || { reason "cannot analyze the database"; return 1; }
  database_exec createdb -U postgres -T ferrofin pristine >&2 || { reason "cannot snapshot the database"; return 1; }
}

# Both servers boot at once, each on half of the server cpuset, each on its own copy of the SAME
# configuration: the one the pinned Jellyfin upgraded and scanned. (The benchmark boots Ferrofin on the
# 10.11.8 source instead; a replay on that would compare two different scans, not two servers.)
boot_failed=0
( boot_server oracle "$ORACLE_IMAGE" "$TESTDATA/jellyfin/config" "$ORACLE_PORT" "${ORACLE_CPUS:-}" ) & ORACLE_PID=$!
if [ -z "$DATABASES" ]; then
  ( boot_server ferrofin "$FERROFIN_IMAGE" "$TESTDATA/jellyfin/config" "$FERROFIN_PORT" "${FERROFIN_CPUS:-}" ) & FERROFIN_PID=$!
  wait "$ORACLE_PID" || boot_failed=1
  wait "$FERROFIN_PID" || boot_failed=1
else   # the second server starts from the first one's snapshot, so that only the database can make them differ
  wait "$ORACLE_PID" || boot_failed=1
  if (( ! boot_failed )) && [ "$DATABASES" != sqlite ]; then
    ( start_database ) & FERROFIN_PID=$!
    wait "$FERROFIN_PID" || boot_failed=1
  fi
  if (( ! boot_failed )); then
    ( boot_server ferrofin "$FERROFIN_IMAGE" "$OUT/oracle/pristine/config" "$FERROFIN_PORT" "${FERROFIN_CPUS:-}" ) & FERROFIN_PID=$!
    wait "$FERROFIN_PID" || boot_failed=1
  fi
fi
if (( boot_failed )); then
  FAIL_REASON=$(for name in oracle database ferrofin; do [ ! -s "$OUT/$name/failed" ] || echo "$name: $(cat "$OUT/$name/failed")"; done | paste -sd';' -)
  FAIL_REASON=${FAIL_REASON:-a server did not boot}
  exit 1
fi
jq --slurpfile o "$OUT/oracle/boot.json" --slurpfile f "$OUT/ferrofin/boot.json" \
  '.oracle.boot_s = $o[0].boot_s | .oracle.version = $o[0].version | .ferrofin.boot_s = $f[0].boot_s | .ferrofin.version = $f[0].version' \
  "$OUT/run.json" > "$OUT/run.json.tmp" && mv "$OUT/run.json.tmp" "$OUT/run.json"

remaining=$((DEADLINE - $(date +%s)))
if (( remaining <= 0 )); then CAP_EXCEEDED=true; FAIL_REASON="cap exceeded: the servers took the whole ${PARITY_CAP_S}s to boot"; exit 1; fi
ties=(); [ -z "$DATABASES" ] || ties=(--ties "$OUT/oracle/pristine/config/data/jellyfin.db")
pin_prefix=(); [ "$PIN" = 0 ] || pin_prefix=(taskset -c "$CLIENT_CPUS")
# python stops itself at the deadline; the timeout is the backstop for anything that hangs it. It runs
# as a job we wait on, so a signal to this script is handled at once (timeout leads its own process
# group, which a signal to ours does not reach) and cleanup stops it.
rc=0
timeout --kill-after="${CLEANUP_TIMEOUT_S}s" "$((remaining + CLEANUP_TIMEOUT_S))s" "${pin_prefix[@]}" python3 gates/parity/diff.py run \
  --oracle-url "http://127.0.0.1:$ORACLE_PORT" --ferrofin-url "http://127.0.0.1:$FERROFIN_PORT" --ids "$IDS" "${request_args[@]}" \
  --out "$OUT" --request-timeout "$PARITY_REQUEST_TIMEOUT" --deadline "$DEADLINE" --concurrency "$PARITY_CONCURRENCY" "${ties[@]}" \
  --reset-command "$(printf '%q ' bash gates/parity/reset.sh "$OUT")" 2> "$OUT/diff.err" & COMPARE_PID=$!
wait "$COMPARE_PID" || rc=$?
cat "$OUT/diff.err" >&2
# diff.py exits 0 (nothing new), 1 (new differences) or 2 (an input it could not use); anything else
# is the backstop timeout (124, 137) or a crash. Whatever it was, the run's exit is 0 or 1.
case "$rc" in
  0|1) ;;
  124|137) CAP_EXCEEDED=true; FAIL_REASON="cap exceeded: the comparison did not stop at the ${PARITY_CAP_S}s limit and was killed (exit $rc)"; rc=1;;
  *) FAIL_REASON="the comparison could not run (exit $rc): $(tail -n1 "$OUT/diff.err")"; rc=1;;
esac
if [ ! -f "$OUT/report.html" ]; then
  FAIL_REASON=${FAIL_REASON:-the comparison wrote no report: $(tail -n1 "$OUT/diff.err")}
  rc=1
fi
echo "parity: report $OUT/report.html  (compare runs: python3 gates/bench/report.py --serve 8097 $(dirname "$OUT") --parity-dir $(dirname "$OUT"))"
exit "$rc"
