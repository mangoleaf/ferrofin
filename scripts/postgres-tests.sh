#!/usr/bin/env bash
# ferrofin-db's tests that need a PostgreSQL server, on the one FERROFIN_TEST_DATABASE_URL names. A test
# that needs one lives in a test binary named `postgres*` or in a module named `postgres`: no other is run
# here. Set the variable for these alone, since it moves every test that opens `test_db()` or `file_db()` to
# PostgreSQL.
#
#   FERROFIN_TEST_DATABASE_URL=postgres://... postgres-tests.sh [cargo nextest run options]
#
# It fails where it would pass on nothing: without the variable the tests return early, and a renamed
# test binary drops out of the filter.
set -euo pipefail

FILTER='binary(/^postgres/) | test(/(^|::)postgres::/)' # coverage-gate.sh has it too
AT_LEAST=30                                            # 2026-12 has 41

cd "$(dirname "${BASH_SOURCE[0]}")/.."
: "${FERROFIN_TEST_DATABASE_URL:?has to name a PostgreSQL server}"

tests=(--locked -p ferrofin-db -E "$FILTER")
count=$(cargo nextest list "${tests[@]}" -T oneline | wc -l)
if [ "$count" -lt "$AT_LEAST" ]; then
  echo "postgres-tests: only $count tests match, fewer than $AT_LEAST: was a test binary renamed?" >&2
  exit 1
fi
cargo nextest run "${tests[@]}" "$@"
