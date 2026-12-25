#!/usr/bin/env bats
# Tests for scripts/postgres-tests.sh, with a fake `cargo` that lists $LISTED tests and records its arguments.

setup() {
  mkdir -p "$BATS_TEST_TMPDIR/bin"
  # shellcheck disable=SC2016  # expands when the stub runs, not here
  printf '#!/bin/sh\necho "$*" >>"%s/calls"\n[ "$2" != list ] || seq "$LISTED"\n' \
    "$BATS_TEST_TMPDIR" >"$BATS_TEST_TMPDIR/bin/cargo"
  chmod +x "$BATS_TEST_TMPDIR/bin/cargo"
  PATH="$BATS_TEST_TMPDIR/bin:$PATH"
  SCRIPT="$BATS_TEST_DIRNAME/../postgres-tests.sh"
  export LISTED=120 FERROFIN_TEST_DATABASE_URL=postgres://localhost
}

@test "the tests run, with the caller's options" {
  run "$SCRIPT" --no-fail-fast
  [ "$status" -eq 0 ]
  grep -q '^nextest run --locked -p ferrofin-db -p ferrofin-server --lib --test postgres\* -E binary(/^postgres/) .* --no-fail-fast$' "$BATS_TEST_TMPDIR/calls"
}

@test "without a server to test on it fails" {
  unset FERROFIN_TEST_DATABASE_URL
  run "$SCRIPT"
  [ "$status" -ne 0 ]
  [ ! -e "$BATS_TEST_TMPDIR/calls" ]
}

@test "a filter that matches next to nothing fails" {
  LISTED=3 run "$SCRIPT"
  [ "$status" -eq 1 ]
  [[ "$output" == *"only 3 tests match"* ]]
}
