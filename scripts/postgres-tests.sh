#!/usr/bin/env bash
# The tests of ferrofin-db and ferrofin-server that need a PostgreSQL server, on the one
# FERROFIN_TEST_DATABASE_URL names. A test that needs one lives in a test binary named `postgres*` or in a
# unit-test module named `postgres`: no other is built or run here. Set the variable for these alone, since it
# moves every test that opens `test_db()` or `file_db()` to PostgreSQL.
#
#   FERROFIN_TEST_DATABASE_URL=postgres://... postgres-tests.sh [cargo nextest run options]
#
# It fails where it would pass on nothing: without the variable the tests return early, and a renamed
# test binary drops out of the filter.
set -euo pipefail

FILTER='binary(/^postgres/) | test(/(^|::)postgres::/)' # coverage-gate.sh has it too
AT_LEAST=100                                           # 2026-12 has 122

cd "$(dirname "${BASH_SOURCE[0]}")/.."
: "${FERROFIN_TEST_DATABASE_URL:?has to name a PostgreSQL server}"

tests=(--locked -p ferrofin-db -p ferrofin-server --lib --test 'postgres*' -E "$FILTER")
count=$(cargo nextest list "${tests[@]}" -T oneline | wc -l)
if [ "$count" -lt "$AT_LEAST" ]; then
  echo "postgres-tests: only $count tests match, fewer than $AT_LEAST: was a test binary renamed?" >&2
  exit 1
fi
cargo nextest run "${tests[@]}" "$@"
