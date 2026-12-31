#!/usr/bin/env bats
# Offline preflight tests for gates/k8s-rolling-update/run.sh (no cluster needed).

setup() {
  GATE="$BATS_TEST_DIRNAME/.."
  TMP="$BATS_TEST_TMPDIR"
  mkdir -p "$TMP/bin"
  for tool in kubectl curl python3 findmnt; do
    printf '#!/bin/sh\nexit 0\n' > "$TMP/bin/$tool"
    chmod +x "$TMP/bin/$tool"
  done
  PATH="$TMP/bin:$PATH"
  unset FERROFIN_IMAGE FERROFIN_RWX_STORAGE_CLASS FERROFIN_MEDIA_FILE FERROFIN_ADMIN_PASSWORD
}

@test "help prints the manual/nightly gate usage and prerequisites" {
  run bash "$GATE/run.sh" --help
  [ "$status" -eq 0 ]
  [[ "$output" == *"FERROFIN_RWX_STORAGE_CLASS"* ]]
  [[ "$output" == *"rollout restart"* ]]
}

@test "refuses without an image before touching any cluster" {
  run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"set FERROFIN_IMAGE"* ]]
}

@test "refuses without an RWX StorageClass" {
  FERROFIN_IMAGE=ferrofin:test run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"FERROFIN_RWX_STORAGE_CLASS"* ]]
}

@test "refuses without a media file and without an admin password" {
  FERROFIN_IMAGE=ferrofin:test FERROFIN_RWX_STORAGE_CLASS=rwx run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"FERROFIN_MEDIA_FILE"* ]]
  : > "$TMP/movie.mp4"
  FERROFIN_IMAGE=ferrofin:test FERROFIN_RWX_STORAGE_CLASS=rwx FERROFIN_MEDIA_FILE="$TMP/movie.mp4" run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"FERROFIN_ADMIN_PASSWORD"* ]]
}

@test "unknown argument is refused" {
  run bash "$GATE/run.sh" --bogus
  [ "$status" -eq 2 ]
  [[ "$output" == *"unknown argument --bogus"* ]]
}
