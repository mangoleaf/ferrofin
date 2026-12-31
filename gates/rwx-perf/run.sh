#!/usr/bin/env bash
# gates/rwx-perf/run.sh [--out DIR] [--rwx DIR] [--measurements FILE] [--fio-only] [--reps N]
#
# Manual/release RWX performance gate (DT-12/DT-14, design section 10.4). Needs a
# real mounted RWX directory (FERROFIN_RWX_DIR or --rwx), fio, and for the HLS
# cells three running Ferrofin servers on one PostgreSQL with the transcode cache
# on that share (design section 10.2). It is not a CI gate.
#
# It runs the fio profiles of design section 10.2 in a private subdirectory of the
# RWX mount (removed on exit), optionally runs hls_probe.py against the three
# servers (FERROFIN_SERVER_URLS + FERROFIN_HLS_IDS), merges optional extra cells
# (FERROFIN_EXTRA_MEASUREMENTS), then evaluates every cell against budget.toml
# (proposed budget, owner decision O-7) with evaluate.py. Writes into DIR:
#   report.md, report.json                 every cell: observed, budget, pass/fail
#   measurements.json                      the measured cells and raw summaries
#   fio-*.json, hls.json, mount.txt        the raw evidence
# Exit: 0 all gated cells pass, 1 a cell failed, 2 refused/bad input or a
# measurement could not run, 3 a required cell was not measured (incomplete).
#
# --measurements FILE skips measuring: DIR is just the report directory for an
# existing measurements.json; nothing on the RWX share is touched.
# Settings: RWX_REPS (HLS repetitions, default 20), FIO_TIMEOUT_S (default 1200).
set -euo pipefail
CALLER=$PWD
SELF=$(cd "$(dirname "$0")" && pwd)/${0##*/}
cd "$(dirname "$0")/../.." || exit 2
# shellcheck source=gates/lib.sh
. gates/lib.sh
gates_supervise "$CALLER" "$0" "$@"

usage() { awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$SELF"; }
die() { echo "rwx-perf: $*" >&2; exit 2; }
HERE=gates/rwx-perf
BUDGET=$HERE/budget.toml
OUT=
RWX=${FERROFIN_RWX_DIR:-}
MEASUREMENTS=
REPS=${RWX_REPS:-20}
FIO_ONLY=0
FIO_TIMEOUT_S=${FIO_TIMEOUT_S:-1200}
abs() { case $1 in /*) printf '%s\n' "$1";; *) printf '%s/%s\n' "$CALLER" "$1";; esac; }
while [ $# -gt 0 ]; do
  case $1 in
    --out|--rwx|--measurements|--budget|--reps) [ $# -ge 2 ] || die "$1 needs a value";;
  esac
  case $1 in
    --out) OUT=$(abs "$2"); shift 2;;
    --rwx) RWX=$(abs "$2"); shift 2;;
    --measurements) MEASUREMENTS=$(abs "$2"); shift 2;;
    --budget) BUDGET=$(abs "$2"); shift 2;;
    --reps) REPS=$2; shift 2;;
    --fio-only) FIO_ONLY=1; shift;;
    -h|--help) usage; exit 0;;
    *) die "unknown argument $1";;
  esac
done
for setting in REPS FIO_TIMEOUT_S; do
  [[ "${!setting}" =~ ^[1-9][0-9]*$ ]] || die "$setting must be a positive integer"
done
command -v python3 >/dev/null || die "python3 not installed"
[ -f "$BUDGET" ] || die "budget file $BUDGET not found"
if [ -n "$MEASUREMENTS" ]; then
  [ -f "$MEASUREMENTS" ] || die "measurements file $MEASUREMENTS not found"
  [ -n "$OUT" ] || die "--out DIR is required with --measurements"
  mkdir -p "$OUT" || die "cannot create $OUT"
  rc=0
  python3 "$HERE/evaluate.py" --budget "$BUDGET" --measurements "$MEASUREMENTS" --out "$OUT" || rc=$?
  exit "$rc"
fi
command -v fio >/dev/null || die "fio not installed"
[ -n "$RWX" ] || die "set FERROFIN_RWX_DIR (or --rwx DIR) to a mounted RWX path"
[ -d "$RWX" ] || die "RWX directory $RWX does not exist"
[ -w "$RWX" ] || die "RWX directory $RWX is not writable"
if [ -z "$OUT" ]; then
  RUNS=$(gates_dir rwx-perf runs) || exit 2
  base=rwx-perf-$(date +%Y%m%d-%H%M)
  OUT=$RUNS/$base
  n=1
  while [ -e "$OUT" ]; do n=$((n + 1)); OUT=$RUNS/$base-run$n; done
fi
[ ! -e "$OUT" ] || die "$OUT exists: a run directory is never reused"
mkdir -p "$OUT/fio" || die "cannot create $OUT"
STARTED=$(date -Iseconds)

WORK=$(mktemp -d "$RWX/.rwx-perf.XXXXXX") || die "cannot create a scratch directory on $RWX"
# shellcheck disable=SC2317,SC2329  # invoked by the EXIT trap
cleanup() {
  local rc=$?
  trap '' INT TERM HUP
  gates_ack
  rm -rf -- "$WORK"
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

findmnt -no TARGET,SOURCE,FSTYPE,OPTIONS -T "$RWX" > "$OUT/mount.txt" 2>/dev/null || echo "mount options unknown" > "$OUT/mount.txt"

# The fio profiles of design section 10.2, on the real mount, in a private folder.
run_fio() { # run_fio NAME FIO_ARGS...
  local name=$1
  shift
  echo "rwx-perf: fio $name"
  timeout --kill-after=5 "$FIO_TIMEOUT_S" fio --name="$name" --output-format=json \
    --output="$OUT/fio/$name.json" "$@" >/dev/null ||
    die "fio profile $name failed or timed out"
  [ -s "$OUT/fio/$name.json" ] || die "fio profile $name wrote no JSON"
}
mkdir -p "$WORK/segwrite" "$WORK/meta" "$WORK/readback"
run_fio segwrite --rw=write --bs=2M --size=2G --fsync=1 --numjobs=4 --directory="$WORK/segwrite"
run_fio meta --rw=write --bs=4k --size=256M --nrfiles=2000 --file_service_type=random --directory="$WORK/meta"
run_fio readback --rw=read --bs=2M --size=2G --numjobs=4 --directory="$WORK/readback"

HLS_ARGS=()
if [ "$FIO_ONLY" = 0 ] && [ -n "${FERROFIN_SERVER_URLS:-}" ] && [ -n "${FERROFIN_HLS_IDS:-}" ]; then
  [ -f "$FERROFIN_HLS_IDS" ] || die "FERROFIN_HLS_IDS file $FERROFIN_HLS_IDS not found"
  echo "rwx-perf: HLS probe on $FERROFIN_SERVER_URLS (N=$REPS)"
  python3 "$HERE/hls_probe.py" "$FERROFIN_SERVER_URLS" "$FERROFIN_HLS_IDS" "$OUT/hls.json" "$REPS" || true
  [ -s "$OUT/hls.json" ] && HLS_ARGS=(--hls "$OUT/hls.json")
fi
EXTRA_ARGS=()
if [ -n "${FERROFIN_EXTRA_MEASUREMENTS:-}" ] && [ -f "$FERROFIN_EXTRA_MEASUREMENTS" ]; then
  EXTRA_ARGS=(--extra "$FERROFIN_EXTRA_MEASUREMENTS")
fi
ENDED=$(date -Iseconds)
python3 "$HERE/evaluate.py" --compose "$OUT/measurements.json" --fio-dir "$OUT/fio" "${HLS_ARGS[@]}" "${EXTRA_ARGS[@]}"
python3 - "$OUT/measurements.json" "$STARTED" "$ENDED" "$RWX" <<'PY'
import json, sys
path, started, ended, rwx = sys.argv[1:]
with open(path, encoding="utf-8") as f:
    doc = json.load(f)
doc["source"] = {"rwx": rwx, "started": started, "ended": ended}
with open(path + ".tmp", "w", encoding="utf-8") as f:
    json.dump(doc, f, indent=2)
    f.write("\n")
import os
os.replace(path + ".tmp", path)
PY
rc=0
python3 "$HERE/evaluate.py" --budget "$BUDGET" --measurements "$OUT/measurements.json" --out "$OUT" || rc=$?
exit "$rc"
