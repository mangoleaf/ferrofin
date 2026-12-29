#!/usr/bin/env bash
# gates/roundtrip/run.sh [--image IMAGE] [--jellyfin-image IMAGE] [--fixtures DIR] [--only ROUTE[,ROUTE…]] [--run-id ID] [--work DIR]
#
# The way back to Jellyfin, proved on real Jellyfin: for each route in routes.sh, on a FRESH copy of a
# pristine synthetic fixture (gates/adoption/build-fixtures.sh), each stage records each of its checks:
#   Ferrofin   IMAGE (default ferrofin:bench) adopts the copy and scans it, the usage stage runs (usage.py:
#              watch state, accounts, a device, an API key, display preferences, playlists, collections,
#              libraries, a metadata edit, an image, settings, deletes and a removed share; README.md) and captures
#              Ferrofin's answers (answers.py) once its closing library scan has completed, it makes a backup
#              beside one shaped as Jellyfin's (backups.py), and Ferrofin is stopped. Checks: ready; boot log
#              (generation, migrations, no ERROR); the scan completes; the usage stage; the backup; a clean
#              stop. A route that goes through PostgreSQL (routes.sh) copies an adopted
#              database there after the first scan, with `ferrofin-server database copy`, or creates its own
#              there, and does the rest there (stage_postgres.sh).
#   Export     `ferrofin-server export-jellyfin` from IMAGE, in a container of its own, writes what
#              Ferrofin left into the copy Jellyfin boots on (stage_export.sh), for the layout the route returns
#              to (routes.sh), and its configuration moves out of it where that layout keeps it apart. Checks: it
#              completes; every path the exported database stores resolves in it, in that layout, and
#              none lies under the directory Ferrofin ran at (checks_paths.py stored); its database has
#              Jellyfin's schema and nothing of Ferrofin's, and its loss report names every table of
#              Ferrofin's that held rows, with its count (checks_db.py export); it holds the backup shaped as
#              Jellyfin's and not Ferrofin's own (backups.py exported).
#   Jellyfin   the Jellyfin release UPSTREAM_TAG names (jellyfin/jellyfin:<minor>, or --jellyfin-image)
#              boots on the export, in the layout the route returns to (stage_jellyfin.sh). Checks: ready within
#              ROUNDTRIP_READY_TIMEOUT; every migration it began finished (a failure names the migration and its
#              SQLite error); it ran the code migrations its own first start on the route's source ran (routes.sh),
#              but those the export records as applied, and no schema migration; no ERR or FTL entry outside
#              checks_boot.py's allowlist up to its startup tasks; a full metadata refresh of every playlist completes
#              (api.py refresh-playlists), then its answers equal Ferrofin's (adoption_normalise: ids, image
#              sizes and the probes that differ by design left out), so everything answers.py captures came
#              back: users and their logins, watch state, devices, API keys, settings, libraries, playlists
#              and collections, a direct play, and more; it serves every image, chapter and profile image,
#              trickplay tile, external subtitle and attachment its database lists (probes.py, which writes
#              probes.txt); it lists the backup shaped as its own (backups.py listed); its library scan completes;
#              it kept every item and the counts by type (checks_db.py counts), and its answers after the scan equal Ferrofin's too; it stops cleanly,
#              with no unexpected error in the rest of its log; integrity_check and foreign_key_check clean;
#              every library folder row Ferrofin stopped with is still there after that scan, with its
#              DateCreated (checks_paths.py libraries). Then it starts again on the same file: ready, no
#              migration, no unexpected error, the same answers, then a full metadata refresh of every library
#              completes (api.py refresh-libraries), and a clean stop. Its database is copied at the end of each
#              window (its start, the gate's requests, its scan, the rest until its stop, its second start, the
#              full refresh), and every row a window added, removed or changed must be explained by an entry
#              of allowlist.py (checks_db.py rows, rows-<window>.txt), which run.sh checks first.
# Each route is a record in routes.sh: its fixture, the directories Ferrofin runs in, the media tree it mounts, its
# kind (a scale route's time and size are recorded on its line, not gated) and the layout Jellyfin returns to. One
# PASS/FAIL line per route listed (a missing fixture is a FAIL line too, never a skip), then how many passed; the exit
# status is 1 if any failed, 2 if the run was refused (an unknown route in --only, or no route to run). Every check's
# verdict goes to WORK/results.jsonl as it runs, and WORK/report.html and WORK/result.json (the gates' envelope,
# gates/result.py, which a gates/run session reads) are built from it however the run ends (report.py). A failed route keeps its
# copies and its database snapshots under WORK; a passed one keeps only its logs, answers and row diffs. The
# stages are stage_ferrofin.sh (with stage_postgres.sh), stage_export.sh and stage_jellyfin.sh.
#
# Several runs can share one host: a run has an id (--run-id, default <time>-<pid>), and its containers
# (rt-<id>-<route>-<server>), the tag it runs IMAGE as (ferrofin-roundtrip:<id>) and its work directory
# are named for it, and an id another run holds is refused. Ports are the ones docker picks; there is no
# lock, and a run removes only what it made (its containers by the ids in its own cidfiles).
# It never builds or pulls an image; a route through PostgreSQL needs lib.sh's RT_POSTGRES_IMAGE. Fixtures are
# synthetic: never point it at a real library or a network share (refused). DIR defaults to the one
# build-fixtures.sh builds under $FERROFIN_GATES_DIR; the work directory to
# $FERROFIN_GATES_DIR/runs/roundtrip-<id>, never reused.
# Settings (environment): ROUNDTRIP_READY_TIMEOUT, the seconds a server may take to answer after its
# start (default 300); ROUNDTRIP_SCAN_TIMEOUT, the seconds a library scan, a settle, the export, the
# playlists' or the libraries' refresh may take (default 600, as the adoption gate's); ROUNDTRIP_STOP_TIMEOUT,
# the seconds a TERM is given before docker kills the server (default 60); ROUNDTRIP_DOCKER_TIMEOUT, the
# seconds any other docker call may take (default 120).
set -uo pipefail
CALLER=$PWD
SELF=$(cd "$(dirname "$0")" && pwd)/${0##*/}
cd "$(dirname "$0")/../.." || exit 2
# shellcheck source=gates/roundtrip/lib.sh
. gates/roundtrip/lib.sh
# shellcheck source=gates/roundtrip/routes.sh
. gates/roundtrip/routes.sh
gates_supervise "$CALLER" "$0" "$@"   # the run itself goes to a worker (gates/lib.sh, gl-968)

usage() { awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$SELF"; }
die() { echo "roundtrip: $*" >&2; exit 2; }
HERE=gates/roundtrip
IMAGE=ferrofin:bench JELLYFIN_IMAGE='' FIXTURES=${FERROFIN_ADOPTION_FIXTURES:-} ONLY='' RUN_ID='' WORK=''
abs() { case $1 in /*) printf '%s\n' "$1";; *) printf '%s/%s\n' "$CALLER" "$1";; esac; }
while [ $# -gt 0 ]; do
  case $1 in
    --image|--jellyfin-image|--fixtures|--only|--run-id|--work) [ $# -ge 2 ] || die "$1 needs a value";;
  esac
  case $1 in
    --image) IMAGE=$2; shift 2;;
    --jellyfin-image) JELLYFIN_IMAGE=$2; shift 2;;
    --fixtures) FIXTURES=$(abs "$2"); shift 2;;
    --only) ONLY=$2; shift 2;;
    --run-id) RUN_ID=$2; shift 2;;
    --work) WORK=$(abs "$2"); shift 2;;
    -h|--help) usage; exit 0;;
    *) die "unknown argument $1";;
  esac
done
READY_TIMEOUT=${ROUNDTRIP_READY_TIMEOUT:-300}
SCAN_TIMEOUT=${ROUNDTRIP_SCAN_TIMEOUT:-600}
STOP_TIMEOUT=${ROUNDTRIP_STOP_TIMEOUT:-60}
for setting in READY_TIMEOUT SCAN_TIMEOUT STOP_TIMEOUT; do
  [[ "${!setting}" =~ ^[1-9][0-9]*$ ]] || die "ROUNDTRIP_$setting must be a positive integer"
done
[[ "$ROUNDTRIP_DOCKER_TIMEOUT" =~ ^[1-9][0-9]*$ ]] || die "ROUNDTRIP_DOCKER_TIMEOUT must be a positive integer"
for t in docker sqlite3 jq curl python3 timeout pgrep; do command -v "$t" >/dev/null || die "$t not installed"; done
# every allowlist entry must name what Jellyfin's schema has, and say why: one that cannot apply explains nothing
held=$(python3 "$HERE/allowlist.py" check --schema "$RT_SCHEMA" 2>&1) || die "the allowlist does not hold: $held"
RUN_ID=${RUN_ID:-$(rt_new_run_id)}
rt_valid_run_id "$RUN_ID" || die "--run-id must be lower-case letters, digits, dots and dashes (at most 48), not '$RUN_ID'"
IFS=, read -ra WANTED <<<"$ONLY"
for want in "${WANTED[@]}"; do
  # no pipe into grep -q: it stops reading at the match, and pipefail would report a writer it cut off as no match
  grep -qxF -- "$want" <<<"$(printf '%s\n' "${ROUNDTRIP_ROUTES[@]%%|*}")" || die "no route $want in routes.sh"
done
SELECTED=() POSTGRES_IMAGE=''   # the PostgreSQL image, once a selected route needs it
for spec in "${ROUNDTRIP_ROUTES[@]}"; do   # the fields routes.sh describes
  IFS='|' read -r route _ _ _ ran_at config_at kind returns database <<<"$spec"
  [[ $ran_at == /?* ]] || die "route $route in routes.sh names no absolute data directory for Ferrofin"
  [[ $config_at == - || $config_at == /?* ]] || die "route $route in routes.sh names a configuration directory that is neither - nor absolute"
  [[ $kind =~ ^(path|messy|scale|native)$ ]] || die "route $route in routes.sh is of kind '$kind', not path, messy, scale or native"
  [[ $returns =~ ^(docker|debian)$ ]] || die "route $route in routes.sh returns Jellyfin to '$returns', not docker or debian"
  [[ $database =~ ^(|direct|steps)$ ]] || die "route $route in routes.sh goes through PostgreSQL as '$database', not direct or steps"
  if [ -z "$ONLY" ] || [[ ",$ONLY," == *",$route,"* ]]; then
    SELECTED+=("$spec")
    [ -z "$database" ] || POSTGRES_IMAGE=$RT_POSTGRES_IMAGE
  fi
done
(( ${#SELECTED[@]} )) || die "no route to run: routes.sh lists none"
[ -n "$FIXTURES" ] || FIXTURES=$(adoption_fixtures_dir roundtrip) || exit 2
[ -d "$FIXTURES/media" ] || die "$FIXTURES has no media/: run gates/adoption/build-fixtures.sh first"
if [ -z "$WORK" ]; then WORK=$(gates_dir roundtrip "runs/roundtrip-$RUN_ID") || exit 2; fi
gates_require_local "$FIXTURES" && gates_require_local "$WORK" || exit 2
[ ! -e "$WORK" ] || die "$WORK exists: a run's work directory is never reused"
[ -n "$JELLYFIN_IMAGE" ] || JELLYFIN_IMAGE=$(rt_jellyfin_image crates/ferrofin-api/src/handlers.rs) || exit 2
rt_docker image inspect "$IMAGE" >/dev/null 2>&1 || die "image $IMAGE missing (docker build -t $IMAGE .)"
rt_docker image inspect "$JELLYFIN_IMAGE" >/dev/null 2>&1 || die "image $JELLYFIN_IMAGE missing (docker pull $JELLYFIN_IMAGE)"
[ -z "$POSTGRES_IMAGE" ] || rt_docker image inspect "$POSTGRES_IMAGE" >/dev/null 2>&1 || die "image $POSTGRES_IMAGE missing (docker pull $POSTGRES_IMAGE)"
IMAGE_ID=$(rt_docker image inspect -f '{{.Id}}' "$IMAGE")
COMMIT=$(rt_docker image inspect -f '{{index .Config.Labels "org.opencontainers.image.revision"}}' "$IMAGE")
JELLYFIN_ID=$(rt_docker image inspect -f '{{.Id}}' "$JELLYFIN_IMAGE")   # run by id: a pull mid-run changes nothing
TAG=$(rt_image_tag "$RUN_ID")
! rt_docker image inspect "$TAG" >/dev/null 2>&1 || die "the tag $TAG exists: another run has the id $RUN_ID"
# smoke.sh probes as the account the fixture's oracle ran as, as the adoption gate does
[ -n "${ADOPTION_USER:-}" ] || [ ! -f "$FIXTURES/oracle/user.txt" ] || ADOPTION_USER=$(cat "$FIXTURES/oracle/user.txt")
export ADOPTION_USER
# claimed with a plain mkdir: of two runs given one directory, only one gets it
{ mkdir -p "$(dirname "$WORK")" && mkdir "$WORK"; } 2>/dev/null || die "cannot create $WORK (a run's work directory is never reused)"
MADE=()   # the cidfile of every container this run started, removed however it ends
TAGGED=""
REPORT_PY=gates/adoption/adoption_report.py
record() { python3 "$REPORT_PY" "$@" >/dev/null 2>&1 || true; }
record_detail() { local detail=${!#}; set -- "${@:1:$#-1}"; printf '%s' "$detail" | python3 "$REPORT_PY" "$@" --detail-stdin >/dev/null 2>&1 || true; }
# shellcheck disable=SC2317,SC2329  # invoked by the EXIT trap
cleanup() {
  local rc=$? cid
  trap '' INT TERM HUP
  gates_ack
  # A stop TERMs the run's whole process group (gates_supervise): that ends the shell waiting on a docker run, but
  # not the client, which timeout keeps in a group of its own and which may still be creating its container. Each
  # cidfile is waited for while its client lives (bounded by the client's own timeout: ROUNDTRIP_DOCKER_TIMEOUT, or
  # SCAN_TIMEOUT for the export's), so no container appears after the removals.
  for cid in "${MADE[@]}"; do
    while [ ! -s "$cid" ] && pgrep -f -- "--cidfile $cid " >/dev/null; do sleep 0.1; done   # a short poll
    rt_remove "$cid"
  done
  [ -z "$TAGGED" ] || rt_docker rmi "$TAG" >/dev/null 2>&1   # the tag only: the image keeps its other names
  if report=$(python3 "$HERE/report.py" build "$WORK" 2>&1); then echo "report: $report"; else echo "report: $report" >&2; fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
rt_docker tag "$IMAGE_ID" "$TAG" || die "cannot tag $IMAGE as $TAG"
TAGGED=1
echo "roundtrip: run $RUN_ID, $IMAGE ($IMAGE_ID) to $JELLYFIN_IMAGE ($JELLYFIN_ID), work $WORK"
record start "$WORK" --title "gates/roundtrip/run.sh" --image "$IMAGE" --oracle "$JELLYFIN_IMAGE ($JELLYFIN_ID)" \
  --image-id "$IMAGE_ID" --commit "$COMMIT"

# mark <stage> <check>: record the verdict of the check that just ran, from the reasons it added to why[].
# shellcheck disable=SC2317,SC2329  # called by the stages, which the loop runs through timed (SC2317 before shellcheck 0.11)
mark() {
  local detail='' verdict=PASS i
  for ((i = mark_from; i < ${#why[@]}; i++)); do detail+="${detail:+; }${why[i]}"; verdict=FAIL; done
  mark_from=${#why[@]}
  record_detail check "$WORK" "$route" "$1" "$2" "$verdict" "$detail"
}
# check <reason-producing command…>: add each line it prints to why[].
# shellcheck disable=SC2317,SC2329  # called by the stages (SC2317 before shellcheck 0.11)
check() { mapfile -t -O "${#why[@]}" why < <("$@"); }
# reasons <command…>: the command's output as reasons when it fails, nothing when it succeeds.
# shellcheck disable=SC2317,SC2329  # called through check (SC2317 is the code before shellcheck 0.11)
reasons() { local out; out=$("$@" 2>&1) || printf '%s\n' "${out:-$1 failed}"; }
# one_shot <role> <what> <docker run arguments…> -- <command arguments…>: a command of the image under test in a
# container of its own (rt_run_once), its output in <role>.log; a reason naming <what> when it failed or had no result
# within SCAN_TIMEOUT. Waited for in the background: bash runs a trap only once a foreground command ends, and a run
# stopped meanwhile must stop at once (its cleanup removes the container).
# shellcheck disable=SC2317,SC2329  # called by the stages (SC2317 before shellcheck 0.11)
one_shot() {
  local role=$1 what=$2 cid=$dst/$1.cid rc=0 start=$SECONDS last; shift 2
  MADE+=("$cid")
  rt_run_once "$SCAN_TIMEOUT" "$(rt_name "$RUN_ID" "$route" "$role")" "$cid" "$TAG" "$@" > "$dst/$role.log" 2>&1 &
  wait "$!" || rc=$?
  last=$(grep -v '^[[:space:]]*$' "$dst/$role.log" | tail -n 1 | sed 's/^[[:space:]]*//')
  # Past the deadline: timeout's 124, or its 137 once it killed a docker client still waiting on a container
  # that ignored the TERM (the command is process 1, with no handler for it).
  if [ "$rc" = 124 ] || { [ "$rc" = 137 ] && [ $((SECONDS - start)) -ge "$SCAN_TIMEOUT" ]; }; then
    why+=("$what had no result within $SCAN_TIMEOUT s")
  elif [ "$rc" != 0 ]; then
    why+=("$what failed with status $rc${last:+: $last}")
  fi
  rt_remove "$cid"
}
# shellcheck source=gates/roundtrip/stage_postgres.sh
. "$HERE/stage_postgres.sh"   # postgres_start and the database's copies, for ferrofin_stage
# shellcheck source=gates/roundtrip/stage_ferrofin.sh
. "$HERE/stage_ferrofin.sh"   # ferrofin_stage
# shellcheck source=gates/roundtrip/stage_export.sh
. "$HERE/stage_export.sh"     # export_stage
# shellcheck source=gates/roundtrip/stage_jellyfin.sh
. "$HERE/stage_jellyfin.sh"   # jellyfin_stage
# shellcheck source=gates/roundtrip/stage_drift.sh
. "$HERE/stage_drift.sh"      # drift_stage


# timed <stage function>: run it, adding its wall time to took[].
timed() { local from=$SECONDS rc=0; "$@" || rc=$?; took+=("$((SECONDS - from)) s"); return "$rc"; }
failed=0 passed=0
for spec in "${SELECTED[@]}"; do
  IFS='|' read -r route fixture generation first_start ran_at config_at kind returns database <<<"$spec"
  dst=$WORK/$route
  # the database file the checks read as the source's, once Ferrofin has stopped; and, while the route's server runs on
  # PostgreSQL, the settings that name it and the network it is on (stage_postgres.sh)
  source_db=$dst/ferrofin/data/jellyfin.db DATABASE_ENV=() RT_NETWORK=none
  case $kind in path|native) media=media;; *) media=media-$kind;; esac
  MEDIA=(-v "$FIXTURES/$media:/media:ro")
  # where Ferrofin runs, for its server and its export: the data directory, and the configuration apart from it
  SERVER_DIRS=(-e FERROFIN_DATA_DIR="$ran_at" -v "$dst/ferrofin:$ran_at")
  [ "$config_at" = - ] || SERVER_DIRS+=(-e FERROFIN_CONFIG_DIR="$config_at" -v "$dst/ferrofin-config:$config_at")
  # where Jellyfin finds the export, for its starts and the export's path checks: its image's /config, or the
  # package's four directories with the configuration apart, moved out of the export by the export stage (never
  # mounted inside the program data, where a path the export left under its config/ would still resolve)
  jellyfin_config=$dst/jellyfin/config
  JELLYFIN_AT=()
  JELLYFIN_DIRS=(-v "$dst/jellyfin:/config" -v "$dst/jellyfin-cache:/cache")
  if [ "$returns" = debian ]; then
    jellyfin_config=$dst/jellyfin-config
    JELLYFIN_AT=(--at "$RT_DEBIAN_DATA" --config-at "$RT_DEBIAN_CONFIG" "$jellyfin_config")
    JELLYFIN_DIRS=(-v "$dst/jellyfin:$RT_DEBIAN_DATA" -v "$jellyfin_config:$RT_DEBIAN_CONFIG"
      -v "$dst/jellyfin-cache:$RT_DEBIAN_CACHE" -v "$dst/jellyfin-log:$RT_DEBIAN_LOG"
      -e JELLYFIN_DATA_DIR="$RT_DEBIAN_DATA" -e JELLYFIN_CONFIG_DIR="$RT_DEBIAN_CONFIG"
      -e JELLYFIN_CACHE_DIR="$RT_DEBIAN_CACHE" -e JELLYFIN_LOG_DIR="$RT_DEBIAN_LOG"
      -e XDG_CACHE_HOME="$RT_DEBIAN_CACHE")   # the image points it at /cache, as the adoption gate's Debian fixture
  fi
  for needed in "$fixture" "$first_start.server.log" "$media"; do
    if [ "$needed" = - ] || [ -e "$FIXTURES/$needed" ]; then continue; fi   # "-": the native route's source is built here
    printf '%-5s %-14s %s\n' FAIL "$route" "fixture $needed missing: build the fixtures again into a new directory (gates/adoption/build-fixtures.sh)"
    record_detail row "$WORK" "$route" "$kind" "$generation" FAIL "fixture $needed missing"; failed=1; continue 2
  done
  mkdir -p "$dst"
  record begin "$WORK" "$route" "$kind" "$generation"
  why=(); mark_from=0; took=(); size=''
  if timed ferrofin_stage && timed export_stage; then
    [ "$kind" != scale ] || size=$(du -sh "$dst/jellyfin" 2>/dev/null | cut -f1)   # as written, before Jellyfin's start
    [ "$kind" != native ] || drift_stage   # the history as the export wrote it, before Jellyfin opens it
    # Jellyfin serves on the port the export carried over from Ferrofin's settings
    RT_HTTP_PORT=$(rt_http_port "$jellyfin_config/network.xml") timed jellyfin_stage
  fi
  rt_remove "$dst/postgres.cid"
  verdict=PASS; [ "${#why[@]}" = 0 ] || { verdict=FAIL; failed=1; }
  detail=$(printf '%s; ' "${why[@]}"); detail=${detail%; }
  if [ "$kind" = scale ]; then   # recorded, not gated
    detail+="${detail:+; }took: Ferrofin ${took[0]:-not run}, export ${took[1]:-not run}, Jellyfin ${took[2]:-not run}; the export ${size:-not written}"
  fi
  printf '%-5s %-14s %s\n' "$verdict" "$route" "$detail"
  record_detail row "$WORK" "$route" "$kind" "$generation" "$verdict" "$detail"
  [ "$verdict" = FAIL ] || passed=$((passed + 1))
  # a passed route keeps its logs, answers and row diffs; its copies and snapshots go (a failed one keeps them to
  # look into, and to run checks_db.py rows on again with another allowlist)
  [ "$verdict" = FAIL ] || rm -rf -- "${dst:?}/ferrofin" "${dst:?}/ferrofin-config" "${dst:?}/ferrofin-cache" "${dst:?}/jellyfin" \
    "${dst:?}/jellyfin-config" "${dst:?}/jellyfin-cache" "${dst:?}/jellyfin-log" "${dst:?}/db" \
    "${dst:?}/seeded" "${dst:?}/stopped" "${dst:?}/before"
done
echo "roundtrip: $passed of ${#SELECTED[@]} route(s) passed"
exit "$failed"
