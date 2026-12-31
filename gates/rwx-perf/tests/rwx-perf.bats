#!/usr/bin/env bats
# Offline tests for gates/rwx-perf/run.sh refusals and its --measurements report path.

setup() {
  GATE="$BATS_TEST_DIRNAME/.."
  TMP="$BATS_TEST_TMPDIR"
  mkdir -p "$TMP/bin"
  for tool in fio findmnt; do
    printf '#!/bin/sh\nexit 0\n' > "$TMP/bin/$tool"
    chmod +x "$TMP/bin/$tool"
  done
  PATH="$TMP/bin:$PATH"
  unset FERROFIN_RWX_DIR FERROFIN_GATES_DIR
}

@test "help names the RWX requirement and proposed budget decision" {
  run bash "$GATE/run.sh" --help
  [ "$status" -eq 0 ]
  [[ "$output" == *"FERROFIN_RWX_DIR"* ]]
  [[ "$output" == *"O-7"* ]]
}

@test "refuses without an RWX directory before running fio" {
  run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"FERROFIN_RWX_DIR"* ]]
}

@test "refuses a missing RWX path and a reused output directory" {
  run bash "$GATE/run.sh" --rwx "$TMP/nope" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"does not exist"* ]]
  mkdir -p "$TMP/rwx" "$TMP/exists"
  run bash "$GATE/run.sh" --rwx "$TMP/rwx" --out "$TMP/exists"
  [ "$status" -eq 2 ]
  [[ "$output" == *"exists: a run directory is never reused"* ]]
}

@test "refuses an unknown argument" {
  run bash "$GATE/run.sh" --bogus
  [ "$status" -eq 2 ]
  [[ "$output" == *"unknown argument --bogus"* ]]
}

@test "--measurements evaluates offline and writes report.md/report.json" {
  cat > "$TMP/measurements.json" <<'JSON'
{"cells": {"publish_to_readable_p95_ms": 100, "ttff_1080p_p95_ms": 4000,
"ttff_4k_hevc_p95_ms": 9000, "seek_p95_ms": 2000,
"failover_gap_segment_durations": 1, "metadata_op_p95_ms": 10,
"metadata_op_p99_ms": 50, "aggregate_write_mb_s": 70,
"sustained_write_min_bitrate_multiple": 4}}
JSON
  run bash "$GATE/run.sh" --measurements "$TMP/measurements.json" --out "$TMP/report"
  [ "$status" -eq 0 ]
  [ -s "$TMP/report/report.json" ]
  grep -q "RWX performance gate" "$TMP/report/report.md"
}
