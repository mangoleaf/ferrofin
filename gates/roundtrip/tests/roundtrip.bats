#!/usr/bin/env bats
# Tests for the round-trip harness (gates/roundtrip/lib.sh, run.sh and its stages). Nothing here needs
# docker, a Jellyfin image or a real fixture: tests/fake_docker plays each container with
# tests/fake_server.py, so whole routes run, and records every docker call.

bats_require_minimum_version 1.5.0   # run --separate-stderr

setup() {
  ROUNDTRIP="$BATS_TEST_DIRNAME/.."
  # shellcheck source=gates/roundtrip/lib.sh
  . "$ROUNDTRIP/lib.sh"
  TMP=$BATS_TEST_TMPDIR
  cd "$TMP" || exit 1   # the files a test writes stay in its own directory
  mkdir -p bin state fixtures/media
  ln -s "$BATS_TEST_DIRNAME/fake_docker" bin/docker
  export FAKE_STATE=$TMP/state PATH=$TMP/bin:$PATH ROUNDTRIP_POLL_SECONDS=0.1   # 2 s on a real server
  for spec in jellyfin-10.11.8:10.11.8 jellyfin-12.4-from-123:12.2.0; do
    python3 "$BATS_TEST_DIRNAME/fake_server.py" copy "fixtures/${spec%%:*}"
    echo "${spec#*:}" > "fixtures/${spec%%:*}/fake-generation"
  done
  # The code migrations the export leaves to run on a 10.11.8 source (not the one it records as applied), and the
  # build logs of Jellyfin's own first start on each route's source: on 10.11.8 it applied a schema migration and
  # ran both code migrations, on 12.3 nothing.
  printf '%s\n' "${CODE_MIGRATIONS[@]:1}" > fixtures/jellyfin-10.11.8/fake-left-to-run
  { head -n 1 "$BATS_TEST_DIRNAME/jellyfin-ok.log"
    echo '[07:53:39] [INF] [10] InternalDatabaseMigration: Perform migration 20260113102337_AddLinkedChildrenTable'
    for ran in "${CODE_MIGRATIONS[@]}"; do echo "[07:53:39] [INF] [10] InternalCodeMigration: Perform migration $ran"; done
  } > fixtures/jellyfin-12.4-from-10.server.log
  head -n 1 "$BATS_TEST_DIRNAME/jellyfin-ok.log" > fixtures/jellyfin-12.4-from-123.server.log
  unset FERROFIN_ADOPTION_FIXTURES FERROFIN_GATES_DIR ADOPTION_USER ROUNDTRIP_READY_TIMEOUT FAKE_RUN_DELAY FAKE_EXIT_CODE \
    FAKE_JELLYFIN FAKE_EXPORT FAKE_COPY FAKE_POSTGRES
}

# The code migrations Jellyfin's own first start runs on a 10.11.8 source: the first one the export records as
# applied (crates/ferrofin-db/src/export/classify.rs, gl-1902), so it must not run on the export.
CODE_MIGRATIONS=(20260113120000_MigrateLinkedChildren 20260915104305_FixNullEncoderPreset)
# The routes a whole run here runs, the two setup fakes fixtures for: test_routes.py checks the others
# against the fixtures gates/adoption builds.
ROUTES=10.11.8,12.4-from-123

fake_fixture() { # fake_fixture <fixture> <generation> [first-start log]: one more fake fixture, and its first start
  python3 "$BATS_TEST_DIRNAME/fake_server.py" copy "fixtures/$1"
  echo "$2" > "fixtures/$1/fake-generation"
  [ -z "${3:-}" ] || { mkdir -p "$(dirname "fixtures/$3")"; head -n 1 "$BATS_TEST_DIRNAME/jellyfin-ok.log" > "fixtures/$3.server.log"; }
}

scratch_repo() { # scratch_repo <gates>: the gates, and what the run reads from the repository, in repo/:
  # Jellyfin's schema (RT_SCHEMA) and the export's classification (checks_boot.py)
  local data=repo/crates/ferrofin-db/tests/data export=repo/crates/ferrofin-db/src/export
  cp -r "$1/lib.sh" "$1/result.py" "$1/adoption" "$1/roundtrip" repo/gates/
  mkdir -p "$data" "$export" && cp "$1/../crates/ferrofin-db/tests/data/jellyfin-12.2-schema.sql" "$data/"
  cp "$1/../crates/ferrofin-db/src/export/classify.rs" "$export/"
}

teardown() { # no fake server outlives its test, and a test that failed names every check its runs failed, and why
  local pid results
  for pid in "$TMP"/state/*.pid; do [ ! -f "$pid" ] || kill "$(cat "$pid")" 2>/dev/null || true; done
  [ -z "${BATS_TEST_COMPLETED:-}" ] || return 0
  # bats prints this with the failure; the run's results.jsonl goes with the test's directory
  for results in "$TMP"/*/results.jsonl "$TMP"/gates/runs/*/results.jsonl; do
    [ ! -f "$results" ] || jq -r --arg work "${results#"$TMP"/}" \
      'select(.event == "check" and .verdict == "FAIL") | "\($work): \(.fixture) \(.stage)|\(.check) FAILED: \(.detail)"' \
      "$results" || true
  done
}

run_gate() { # run_gate <work> [args…]: run.sh on the fake fixtures and the fake docker
  local work=$1; shift
  "$ROUNDTRIP/run.sh" --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test --fixtures "$TMP/fixtures" \
    --work "$work" "$@"
}

passed() { # passed <work> <route> <check> [times]: the check ran on the route (that many times), and passed each time
  jq -se --arg r "$2" --arg c "$3" --argjson n "${4:-0}" 'map(select(.event == "check" and .fixture == $r and .check == $c) | .verdict)
    | unique == ["PASS"] and ($n == 0 or length == $n)' "$1/results.jsonl" >/dev/null
}
started() { grep '^run ' "$TMP/state/calls" | grep -o -- "--name ${1:-}[^ ]*" | sed 's/--name //' | sort; }
removed() { [ ! -f "$TMP/state/removed" ] || grep "^${1:-}" "$TMP/state/removed" | sort -u; }   # by name: the fake's log

# --- names, ids and images -------------------------------------------------------------------------

@test "names: containers and the image tag carry the run id" {
  [ "$(rt_name 20261110-120000-42 10.11.8 jellyfin)" = rt-20261110-120000-42-10.11.8-jellyfin ]
  [ "$(rt_image_tag 20261110-120000-42)" = ferrofin-roundtrip:20261110-120000-42 ]
}

@test "run id: a new one names this shell's PID; a bad one is refused" {
  [[ "$(rt_new_run_id)" =~ ^[0-9]{8}-[0-9]{6}-$$$ ]]
  rt_valid_run_id 20261110-120000-42
  rt_valid_run_id agent.a-1
  run ! rt_valid_run_id Upper
  run ! rt_valid_run_id 'a b'
  run ! rt_valid_run_id ../escape
  run ! rt_valid_run_id ''
}

@test "jellyfin image: the minor release of UPSTREAM_TAG" {
  echo 'pub const UPSTREAM_TAG: &str = "v12.4";' > handlers.rs
  [ "$(rt_jellyfin_image handlers.rs)" = jellyfin/jellyfin:12.4 ]
  echo 'pub const UPSTREAM_TAG: &str = "v12.5.1";' > handlers.rs
  [ "$(rt_jellyfin_image handlers.rs)" = jellyfin/jellyfin:12.5 ]
  echo 'nothing' > handlers.rs
  run --separate-stderr rt_jellyfin_image handlers.rs
  [ "$status" -eq 2 ]
  # shellcheck disable=SC2154  # $stderr is set by bats' run --separate-stderr
  [[ "$stderr" == *"cannot read UPSTREAM_TAG"* ]]
}

@test "jellyfin image: the repository's own pin is readable" {
  [[ "$(rt_jellyfin_image "$ROUNDTRIP/../../crates/ferrofin-api/src/handlers.rs")" =~ ^jellyfin/jellyfin:[0-9]+\.[0-9]+$ ]]
}

@test "http port: an exported network.xml's InternalHttpPort, else 8096, is the one a start publishes" {
  printf '<?xml version="1.0"?>\n<NetworkConfiguration>\n  <InternalHttpPort>8097</InternalHttpPort>\n</NetworkConfiguration>\n' > network.xml
  [ "$(rt_http_port network.xml)" = 8097 ]
  [ "$(rt_http_port missing.xml)" = 8096 ]
  echo '<NetworkConfiguration />' > empty.xml
  [ "$(rt_http_port empty.xml)" = 8096 ]
  port=$(RT_HTTP_PORT=8097 rt_start rt-x-route-jellyfin "$TMP/x.cid" jellyfin/jellyfin:test)
  [[ "$port" =~ ^[0-9]+$ ]]
  grep -q -- '-p 127.0.0.1::8097 ' state/calls
  rt_remove "$TMP/x.cid"
}

@test "start: the port is one docker picked, never a fixed one, and the container is the cidfile's" {
  port=$(rt_start rt-x-route-ferrofin "$TMP/x.cid" ferrofin:test -v "$TMP/fixtures/jellyfin-10.11.8:/config")
  [[ "$port" =~ ^[0-9]+$ ]]
  grep -q -- '-p 127.0.0.1::8096 ' state/calls
  grep -q -- 'HTTPS_PROXY=http://127.0.0.1:9' state/calls
  id=$(cat x.cid)
  [[ "$id" == cid-* ]]   # docker's id, not the name
  rt_remove "$TMP/x.cid"
  [ ! -e x.cid ]
  grep -qx "rm -fv $id" state/calls
  [ "$(removed)" = rt-x-route-ferrofin ]
}

@test "start: a container name another run holds is not started, and nothing of that run is removed" {
  echo rt-x-route-ferrofin > state/rt-x-route-ferrofin.name   # another run's container
  run ! rt_start rt-x-route-ferrofin "$TMP/x.cid" ferrofin:test
  [ ! -s x.cid ]
  rt_remove "$TMP/x.cid"
  run ! grep -q '^rm ' state/calls
}

@test "reasons_within: nothing for success, the output or a name for a failure, a reason at the deadline" {
  [ -z "$(reasons_within 5 x true)" ]
  [ "$(reasons_within 5 x sh -c 'echo boom; exit 3')" = boom ]
  [ "$(reasons_within 5 x false)" = "x failed" ]
  [ "$(reasons_within 1 x sh -c 'echo partial; exec sleep 30')" = "partial; x had no result within 1 s" ]
}

@test "not up: a running server is a deadline, an exited one is named with its status" {
  echo rt-x > state/rt-x.name   # a container that has exited, with status 4
  echo 4 > state/rt-x.exit
  [ "$(rt_not_up rt-x 7)" = "exited with status 4 before it answered" ]
  sleep 30 & echo $! > state/rt-x.pid
  [ "$(rt_not_up rt-x 7)" = "never became ready within 7 s" ]
  kill "$(cat state/rt-x.pid)"
}

# --- the start-failed line ---------------------------------------------------------------------------

@test "start failed: Jellyfin's critical start line matches, an ordinary error does not" {
  grep -qE -- "$RT_JELLYFIN_START_FAILED" <<<'[16:44:10] [FTL] [7] Main: Error while starting server'
  grep -qE -- "$RT_JELLYFIN_START_FAILED" <<<'[16:44:10.252] [FTL] [7] Main: Error while starting server'
  run ! grep -qE -- "$RT_JELLYFIN_START_FAILED" <<<'[16:44:10] [ERR] [7] Main: Error while starting server'
  run ! grep -qE -- "$RT_JELLYFIN_START_FAILED" <<<'[16:44:10] [FTL] [7] InternalDatabaseMigration: Error: SQLite Error 1'
}

# --- comparing the answers ---------------------------------------------------------------------------

answers() { # answers <file> <played> [plugins]
  cat > "$1" <<EOS
200  12.4.0 Jellyfin Server                        /System/Info/Public
200  ${3:-AudioDB,TMDb}                            /Plugins
200  $2                                            /Items?UserId=dddddddddddddddddddddddddddddddd&Filters=IsPlayed&Limit=0
userdata synthetic-admin 0646d8a3c487e7c559c99be73da1bdde played=1 fav=0 resume=0
login roundtrip-user 200 token=yes
collection Playlist 2 Round trip playlist
EOS
}

@test "compare: equal answers say nothing, nor do the probes that differ by design" {
  answers oracle.txt 3 "AudioDB,Intro Skipper,LDAP-Auth"; answers jellyfin.txt 3
  run rt_compare_answers oracle.txt jellyfin.txt
  [ "$status" -eq 0 ]
  [ -z "$output" ]
}

@test "compare: a lost watch state is a reason naming how many lines and the first" {
  answers oracle.txt 3; answers jellyfin.txt 2
  sed -i 's/played=1/played=0/' jellyfin.txt
  run rt_compare_answers oracle.txt jellyfin.txt
  [[ "$output" == "4 line(s) differ, first: < 200  3 "* ]]
  [[ "$output" == *"(diff oracle.txt jellyfin.txt)" ]]
}

@test "compare: user data on another item is a reason, though the normalised lines are equal" {
  answers oracle.txt 3; answers jellyfin.txt 3
  sed -i 's/0646d8a3c487e7c559c99be73da1bdde/1559654e1fb057800c6600ca97f14dbb/' jellyfin.txt
  diff -q <(adoption_normalise oracle.txt) <(adoption_normalise jellyfin.txt)   # equal once ids are redacted
  run rt_compare_answers oracle.txt jellyfin.txt
  [[ "$output" == "2 line(s) differ, first: < userdata synthetic-admin 0646d8a3c487e7c559c99be73da1bdde played=1"* ]]
}

@test "compare: a play count or a like on another item is a reason, though the normalised lines are equal" {
  answers oracle.txt 3; answers jellyfin.txt 3
  echo "userplays synthetic-admin 0646d8a3c487e7c559c99be73da1bdde count=2 likes=true" >> oracle.txt
  echo "userplays synthetic-admin 1559654e1fb057800c6600ca97f14dbb count=2 likes=true" >> jellyfin.txt
  diff -q <(adoption_normalise oracle.txt) <(adoption_normalise jellyfin.txt)   # equal once ids are redacted
  run rt_compare_answers oracle.txt jellyfin.txt
  [[ "$output" == "2 line(s) differ, first: < userplays synthetic-admin 0646d8a3c487e7c559c99be73da1bdde count=2"* ]]
}

@test "compare: no answers from Jellyfin is a reason" {
  answers oracle.txt 3; : > jellyfin.txt
  run rt_compare_answers oracle.txt jellyfin.txt
  [ "$output" = "no answers from Jellyfin" ]
}

# --- run.sh refusals: nothing starts --------------------------------------------------------------

@test "run.sh: an unknown route, a bad run id, a reused work directory, a held id and a missing image are refused" {
  run --separate-stderr run_gate "$TMP/w1" --only 9.9
  [ "$status" -eq 2 ]
  # shellcheck disable=SC2154  # $stderr is set by bats' run --separate-stderr
  [[ "$stderr" == *"no route 9.9 in routes.sh"* ]]
  run --separate-stderr run_gate "$TMP/w1" --only 10.11.8,9.9
  [ "$status" -eq 2 ]; [[ "$stderr" == *"no route 9.9 in routes.sh"* ]]
  run --separate-stderr run_gate "$TMP/w2" --run-id 'Bad Id'
  [ "$status" -eq 2 ]; [[ "$stderr" == *"--run-id must be"* ]]
  mkdir "$TMP/w3"
  run --separate-stderr run_gate "$TMP/w3"
  [ "$status" -eq 2 ]; [[ "$stderr" == *"is never reused"* ]]
  echo other > state/tag-held   # another run's tag: ferrofin-roundtrip:held
  run --separate-stderr run_gate "$TMP/w4" --run-id held
  [ "$status" -eq 2 ]; [[ "$stderr" == *"another run has the id held"* ]]
  [ -f state/tag-held ]
  run --separate-stderr "$ROUNDTRIP/run.sh" --image missing:x --jellyfin-image jellyfin/jellyfin:test \
    --fixtures "$TMP/fixtures" --work "$TMP/w5"
  [ "$status" -eq 2 ]; [[ "$stderr" == *"image missing:x missing"* ]]
  run ! grep -q '^run ' state/calls
  [ ! -e "$TMP/w4" ]
  [ ! -e "$TMP/w5" ]
}

@test "run.sh: no route to run is refused, and nothing starts" {
  mkdir -p repo/gates
  gates=$(cd "$ROUNDTRIP/.." && pwd)
  scratch_repo "$gates"
  echo 'ROUNDTRIP_ROUTES=()' > repo/gates/roundtrip/routes.sh
  run --separate-stderr repo/gates/roundtrip/run.sh --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test \
    --fixtures "$TMP/fixtures" --work "$TMP/w"
  [ "$status" -eq 2 ]
  [[ "$stderr" == *"no route to run: routes.sh lists none"* ]]
  [ ! -e "$TMP/w" ]
  run ! grep -q '^run ' state/calls
}

@test "run.sh: a route record names a data directory, a configuration directory, a kind and a return layout it knows" {
  mkdir -p repo/gates
  gates=$(cd "$ROUNDTRIP/.." && pwd)
  scratch_repo "$gates"
  for record in 'x|f|g|s|data|-|path|docker' 'x|f|g|s|/data|etc|path|docker' 'x|f|g|s|/data|-|odd|docker' \
      'x|f|g|s|/data|-|path|windows' 'x|f|g|s|/data|-|path' 'x|f|g|s|/data|-|path|docker|mysql'; do
    echo "ROUNDTRIP_ROUTES=('$record')" > repo/gates/roundtrip/routes.sh
    run --separate-stderr repo/gates/roundtrip/run.sh --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test \
      --fixtures "$TMP/fixtures" --work "$TMP/w"
    [ "$status" -eq 2 ]
    [[ "$stderr" == *"route x in routes.sh "* ]]
  done
  [ ! -e "$TMP/w" ]
}

# --- whole runs ------------------------------------------------------------------------------------

@test "run.sh: the Debian-layout route runs Ferrofin and its export with the configuration apart, and returns to /config" {
  fake_fixture jellyfin-12.4-debian 12.2.0 jellyfin-12.4-debian
  mkdir fixtures/jellyfin-12.4-debian/config && echo '<ServerConfiguration/>' > fixtures/jellyfin-12.4-debian/config/system.xml
  run run_gate "$TMP/w" --run-id deb --only 12.4-debian
  [ "$status" -eq 0 ]
  [[ "$output" == *"PASS  12.4-debian    "* ]]
  dirs="-e FERROFIN_DATA_DIR=/var/lib/ferrofin -v $TMP/w/12.4-debian/ferrofin:/var/lib/ferrofin -e FERROFIN_CONFIG_DIR=/etc/ferrofin -v $TMP/w/12.4-debian/ferrofin-config:/etc/ferrofin"
  grep -qF -- "--name rt-deb-12.4-debian-ferrofin --user $(id -u):$(id -g) -p 127.0.0.1::8096 -e HTTP_PROXY=http://127.0.0.1:9 -e HTTPS_PROXY=http://127.0.0.1:9 -e ALL_PROXY=http://127.0.0.1:9 -e NO_PROXY=127.0.0.1,localhost $dirs -e FERROFIN_CACHE_DIR=/cache " state/calls
  grep -qF -- "--name rt-deb-12.4-debian-export --user $(id -u):$(id -g) --network none $dirs -v $TMP/w/12.4-debian:/route " state/calls
  grep -E -- "^run .*--name rt-deb-12.4-debian-jellyfin .*-v $TMP/w/12.4-debian/jellyfin:/config " state/calls
  grep -q '^Exported /var/lib/ferrofin into /route/jellyfin$' "$TMP/w/12.4-debian/export.log"
  [ -f fixtures/jellyfin-12.4-debian/config/system.xml ]   # moved in the copy, never in the fixture
  [ ! -e "$TMP/w/12.4-debian/ferrofin-config" ]   # a passed route keeps no copy
}

@test "run.sh: a route returning to the Debian layout exports for it, moves the configuration out and starts Jellyfin in the package's directories" {
  mkdir -p repo/gates
  gates=$(cd "$ROUNDTRIP/.." && pwd)
  scratch_repo "$gates"
  echo "ROUNDTRIP_ROUTES=('12.4-debian-to-debian|jellyfin-12.4-debian|12.2.0|jellyfin-12.4-debian|/var/lib/ferrofin|/etc/ferrofin|path|debian')" \
    > repo/gates/roundtrip/routes.sh
  fake_fixture jellyfin-12.4-debian 12.2.0 jellyfin-12.4-debian
  mkdir fixtures/jellyfin-12.4-debian/config
  printf '<NetworkConfiguration>\n  <InternalHttpPort>8097</InternalHttpPort>\n</NetworkConfiguration>\n' \
    > fixtures/jellyfin-12.4-debian/config/network.xml
  run repo/gates/roundtrip/run.sh --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test --fixtures "$TMP/fixtures" \
    --work "$TMP/w" --run-id dd
  [ "$status" -eq 0 ]
  [[ "$output" == *"PASS  12.4-debian-to-debian"* ]]
  [ "$(jq -r 'select(.event == "check" and .verdict != "PASS") | .check' "$TMP/w/results.jsonl")" = "" ]
  jq -e 'select(.event == "check" and .stage == "Export" and (.check | startswith("every stored path")))' \
    "$TMP/w/results.jsonl" >/dev/null
  debian_dir=$TMP/w/12.4-debian-to-debian
  grep -qE -- "--name rt-dd-12.4-debian-to-debian-export .* export-jellyfin --layout debian --out /route/jellyfin$" state/calls
  # both of Jellyfin's starts: the package's four directories, each named in its variable, the configuration the one
  # moved out of the export, never mounted inside the program data, and the port its network.xml names
  dirs="-v $debian_dir/jellyfin:/var/lib/jellyfin -v $debian_dir/jellyfin-config:/etc/jellyfin"
  dirs+=" -v $debian_dir/jellyfin-cache:/var/cache/jellyfin -v $debian_dir/jellyfin-log:/var/log/jellyfin"
  dirs+=" -e JELLYFIN_DATA_DIR=/var/lib/jellyfin -e JELLYFIN_CONFIG_DIR=/etc/jellyfin"
  dirs+=" -e JELLYFIN_CACHE_DIR=/var/cache/jellyfin -e JELLYFIN_LOG_DIR=/var/log/jellyfin -e XDG_CACHE_HOME=/var/cache/jellyfin"
  for role in jellyfin jellyfin-again; do
    grep -qF -- "--name rt-dd-12.4-debian-to-debian-$role --user $(id -u):$(id -g) -p 127.0.0.1::8097 " state/calls
    grep -E -- "^run .*--name rt-dd-12.4-debian-to-debian-$role " state/calls | grep -qF -- " $dirs -v $debian_dir/livetv:/livetv:ro "
  done
  run ! grep -E -- "^run .*--name rt-dd-12.4-debian-to-debian-jellyfin.* -v [^ ]*:/(config|cache) " state/calls
  [ ! -e "$debian_dir/jellyfin-config" ]   # a passed route keeps no copy
  [ ! -e "$debian_dir/jellyfin-log" ]
  # a failed route keeps its copies: the configuration was moved out of the export, not copied
  FAKE_JELLYFIN=loses run repo/gates/roundtrip/run.sh --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test \
    --fixtures "$TMP/fixtures" --work "$TMP/w2"
  [ "$status" -eq 1 ]
  [ ! -e "$TMP/w2/12.4-debian-to-debian/jellyfin/config" ]
  [ -f "$TMP/w2/12.4-debian-to-debian/jellyfin-config/network.xml" ]
  [ -d "$TMP/w2/12.4-debian-to-debian/jellyfin-log" ]
}

@test "run.sh: a messy route mounts its own media tree, and fails without it" {
  fake_fixture jellyfin-12.4-messy 12.2.0
  mkdir fixtures/media-messy
  run run_gate "$TMP/w1" --run-id messy --only 12.4-messy
  [ "$status" -eq 0 ]
  [[ "$output" == *"PASS  12.4-messy     "* ]]
  grep -E -- "^run .*--name rt-messy-12.4-messy-ferrofin .*-v $TMP/fixtures/media-messy:/media:ro " state/calls
  grep -E -- "^run .*--name rt-messy-12.4-messy-jellyfin .*-v $TMP/fixtures/media-messy:/media:ro " state/calls
  run ! grep -q -- "-v $TMP/fixtures/media:/media:ro" state/calls
  [ "$(jq -r 'select(.event == "row") | .kind' "$TMP/w1/results.jsonl")" = messy ]
  rmdir fixtures/media-messy
  run run_gate "$TMP/w2" --only 12.4-messy
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-messy     fixture media-messy missing"* ]]
}

@test "run.sh: the native route starts Ferrofin on an empty directory with no fixture, and records its row as native" {
  head -n 1 "$BATS_TEST_DIRNAME/jellyfin-ok.log" > fixtures/jellyfin-12.4-fresh.server.log
  # the fake server plays none of the API the seeding drives, so the route stops at its seeding
  run run_gate "$TMP/w" --run-id nat --only native
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  native         "*"seed: "* ]]
  [[ "$output" != *"fixture"*"missing"* ]]
  grep -qF -- "--name rt-nat-native-ferrofin --user $(id -u):$(id -g) -p 127.0.0.1::8096 " state/calls
  grep -qF -- "-e FERROFIN_DATA_DIR=/data -v $TMP/w/native/ferrofin:/data " state/calls
  run ! grep -q -- '--name rt-nat-native-export' state/calls   # nothing to export from a source not built
  [ "$(jq -r 'select(.event == "row") | "\(.kind) \(.expected) \(.verdict)"' "$TMP/w/results.jsonl")" = "native - FAIL" ]
  [ "$(jq -r '"\(.verdict) \(.counts.fail) \(.counts.incomplete) \(.detail.rows[0].kind)"' "$TMP/w/result.json")" = \
    "failed 1 0 native" ]
}

@test "run.sh: a route through PostgreSQL uses and exports the database there, and one in steps the copy of it back in SQLite" {
  fake_fixture jellyfin-10.11.11 10.11.11 oracle/first-start-12.4/jellyfin-10.11.11
  run run_gate "$TMP/w" --run-id pg --only 10.11.11,10.11.11-postgres,10.11.11-postgres-steps
  [ "$status" -eq 0 ]
  [[ "$output" == *"PASS  10.11.11-postgres "* ]]
  [[ "$output" == *"PASS  10.11.11-postgres-steps "* ]]
  for through in 10.11.11-postgres 10.11.11-postgres-steps; do
    name=rt-pg-$through
    grep -qF -- "run -d --pull never --cidfile $TMP/w/$through/postgres.cid --name $name-postgres -e POSTGRES_USER=ferrofin -e POSTGRES_PASSWORD=ferrofin $RT_POSTGRES_IMAGE " state/calls
    on=$(printf -- '-e FERROFIN_DATABASE_%s ' BACKEND=postgres "HOST=database-of-$name-postgres" USER=ferrofin NAME=ferrofin PASSWORD=ferrofin)
    dirs="-e FERROFIN_DATA_DIR=/data -v $TMP/w/$through/ferrofin:/data"
    # adopted and scanned on SQLite, copied, then served from PostgreSQL, where the usage stage ran
    grep -E -- "^run .*--name $name-ferrofin " state/calls | grep -vq FERROFIN_DATABASE_
    grep -E -- "^run .*--name $name-ferrofin-postgres " state/calls | grep -qF -- " $dirs $on"
    grep -qF -- "--name $name-to-postgres --user $(id -u):$(id -g) --network bridge $dirs -e FERROFIN_DATABASE_TO_HOST=database-of-$name-postgres " state/calls
    jq -e --arg r "$through" 'select(.event == "check" and .fixture == $r and .check == "its database copied to PostgreSQL" and .verdict == "PASS")' \
      "$TMP/w/results.jsonl" >/dev/null
  done
  # the one command reads PostgreSQL, and the checks a SQLite copy of it; the steps copy it back and start on it once
  through=10.11.11-postgres name=rt-pg-$through
  on=$(printf -- '-e FERROFIN_DATABASE_%s ' BACKEND=postgres "HOST=database-of-$name-postgres" USER=ferrofin NAME=ferrofin PASSWORD=ferrofin)
  grep -qF -- "--name $name-export --user $(id -u):$(id -g) --network bridge -e FERROFIN_DATA_DIR=/data -v $TMP/w/$through/ferrofin:/data $on-v $TMP/w/$through:/route " state/calls
  grep -qF -- "--name $name-to-stopped --user $(id -u):$(id -g) --network bridge $on-e FERROFIN_DATA_DIR=/copy -v $TMP/w/$through/stopped:/copy " state/calls
  through=10.11.11-postgres-steps name=rt-pg-$through
  grep -qF -- "--name $name-export --user $(id -u):$(id -g) --network none -e FERROFIN_DATA_DIR=/data -v $TMP/w/$through/ferrofin:/data -v $TMP/w/$through:/route " state/calls
  grep -E -- "^run .*--name $name-ferrofin-again " state/calls | grep -vq FERROFIN_DATABASE_
  # a passed route keeps no copy, and each proved from the databases that the server used PostgreSQL
  for through in 10.11.11-postgres 10.11.11-postgres-steps; do
    for left in ferrofin stopped before; do [ ! -e "$TMP/w/$through/$left" ]; done
    for check in "PostgreSQL lists the server's connections" "no SQLite file written while it ran on PostgreSQL"; do
      passed "$TMP/w" "$through" "$check"
    done
    passed "$TMP/w" "$through" "the library scan completes" 2   # on SQLite, then on PostgreSQL
    passed "$TMP/w" "$through" "its answers equal the same route's on SQLite" 1
  done
  passed "$TMP/w" 10.11.11-postgres "boot log (generation, migrations, no ERROR)" 2
  passed "$TMP/w" 10.11.11-postgres-steps "boot log (generation, migrations, no ERROR)" 3
  jq -e 'select(.event == "check" and .fixture == "10.11.11-postgres" and .verdict == "FAIL")' "$TMP/w/results.jsonl" && return 1
  [ "$(started rt-pg-)" = "$(removed rt-pg-)" ]
}

@test "run.sh: a route through PostgreSQL fails when its server ran on the SQLite file instead" {
  fake_fixture jellyfin-10.11.11 10.11.11 oracle/first-start-12.4/jellyfin-10.11.11
  mkdir -p repo/gates && scratch_repo "$ROUNDTRIP/.."
  # the server is started without the database's settings
  # shellcheck disable=SC2016  # the stage expands them
  sed -i 's/^on_postgres() {.*/on_postgres() { DATABASE_ENV=() RT_NETWORK=bridge sqlite_before=$(sqlite_files); }/' \
    repo/gates/roundtrip/stage_postgres.sh
  ROUNDTRIP=$TMP/repo/gates/roundtrip run run_gate "$TMP/w" --run-id lite --only 10.11.11-postgres
  [ "$status" -eq 1 ]
  [[ "$output" == *"PostgreSQL lists no connection of the server's (0)"* ]]
  run ! passed "$TMP/w" 10.11.11-postgres "PostgreSQL lists the server's connections"
}

@test "stage_postgres: a SQLite file that changed, appeared or has a log is named; an untouched one with an empty log is not" {
  # shellcheck source=gates/roundtrip/stage_postgres.sh
  . "$ROUNDTRIP/stage_postgres.sh"
  mark() { :; }
  # shellcheck disable=SC2030  # this test's own
  local dst=$TMP/route POSTGRES=(); mkdir -p "$dst/ferrofin/data"
  echo old > "$dst/ferrofin/data/jellyfin.db"
  on_postgres
  : > "$dst/ferrofin/data/jellyfin.db-wal"; echo other > "$dst/ferrofin/library.db.old"
  why=(); no_sqlite_written; [ "${#why[@]}" = 0 ]
  echo new > "$dst/ferrofin/ferrofin.db"
  why=(); no_sqlite_written; [ "${why[*]}" = "the server on PostgreSQL wrote a SQLite file: $dst/ferrofin/ferrofin.db" ]
  rm "$dst/ferrofin/ferrofin.db"; echo changed > "$dst/ferrofin/data/jellyfin.db"
  why=(); no_sqlite_written; [[ "${why[*]}" == *": $dst/ferrofin/data/jellyfin.db" ]]
  echo old > "$dst/ferrofin/data/jellyfin.db"; echo frame > "$dst/ferrofin/data/jellyfin.db-wal"
  why=(); no_sqlite_written; [[ "${why[*]}" == *": $dst/ferrofin/data/jellyfin.db-wal" ]]
  why=(); without_sqlite; [ "${#why[@]}" = 0 ]; [ ! -e "$dst/ferrofin/data/jellyfin.db" ]
  echo new > "$dst/ferrofin/ferrofin.db"
  why=(); without_sqlite; [[ "${why[*]}" == "the data directory holds a SQLite database: "*"$dst/ferrofin/ferrofin.db" ]]
}

@test "stage_postgres: every start is checked, the steps' last one before data/jellyfin.db is linked, and the source is what PostgreSQL held" {
  # shellcheck source=gates/roundtrip/stage_postgres.sh
  . "$ROUNDTRIP/stage_postgres.sh"
  # shellcheck disable=SC2030,SC2034  # this test's own, which the stage reads
  local dst=$TMP/route calls=() why=() database=direct source_db=stale POSTGRES=() SERVER_DIRS=()
  mkdir -p "$dst/ferrofin/data"; echo old > "$dst/ferrofin/data/jellyfin.db"
  # shellcheck disable=SC2317,SC2329  # the stage calls them
  {
    connected_to_postgres() { calls+=(connected); }
    no_sqlite_written() { calls+=(unwritten); }
    copy_database() { calls+=("$1"); [ "$1" != to-seeded ] || echo seeded > "$dst/seeded/ferrofin.db"; }
    ferrofin_start() { calls+=("start$([ ! -L "$dst/ferrofin/data/jellyfin.db" ] || echo ' beside the link')"); }
    ferrofin_settle() { calls+=(settle); }
    ferrofin_boot_log() { calls+=(boot-log); }
    ferrofin_stop() { calls+=(stop); }
  }
  native_on_postgres
  [ "${calls[*]}" = "connected boot-log stop unwritten to-seeded start" ]
  [ "$(cat "$dst/ferrofin/data/jellyfin.db")" = seeded ]
  calls=(); after_postgres
  [ "${calls[*]}" = "unwritten to-stopped" ]
  [ "$source_db" = "$dst/stopped/ferrofin.db" ]
  calls=() database=steps; after_postgres
  [ "${calls[*]}" = "unwritten to-sqlite start settle boot-log stop" ]
  [ "$(readlink "$dst/ferrofin/data/jellyfin.db")" = ../ferrofin.db ]
  [ "$(cat "$dst/before/jellyfin.db")" = seeded ]
  [ "${#why[@]}" = 0 ]
}

@test "stage_postgres: answers that differ from the same route's on SQLite are named; ids may, and a run without that route compares nothing" {
  # shellcheck source=gates/roundtrip/stage_postgres.sh
  . "$ROUNDTRIP/stage_postgres.sh"
  mark() { recorded+="$2;"; }
  # shellcheck disable=SC2030,SC2034  # this test's own, which the stage reads
  local WORK=$TMP/w route=native-postgres dst=$TMP/w/native-postgres recorded=''
  mkdir -p "$dst" "$WORK/native"
  printf 'item 0123456789abcdef0123456789abcdef Twin Horizon\nvideo Twin Horizon sources=2\n' > "$dst/oracle.txt"
  why=(); as_on_sqlite; [ "${#why[@]}$recorded" = 0 ]
  sed 's/0123/4567/' "$dst/oracle.txt" > "$WORK/native/oracle.txt"
  why=(); as_on_sqlite; [ "${#why[@]}$recorded" = "0its answers equal the same route's on SQLite;" ]
  sed -i 's/sources=2/sources=1/' "$dst/oracle.txt"
  why=(); as_on_sqlite
  [ "${why[*]}" = "Ferrofin answers otherwise than on SQLite (diff $WORK/native/oracle.txt $dst/oracle.txt)" ]
  route=10.11.11-postgres-steps dst=$WORK/10.11.11-postgres-steps
  mkdir "$dst" "$WORK/10.11.11"; echo one > "$WORK/10.11.11/oracle.txt"; echo other > "$dst/oracle.txt"
  why=(); as_on_sqlite; [ "${#why[@]}" = 1 ]
}

@test "postgres image: pinned by digest, of the oldest version Ferrofin runs on" {
  [[ "$RT_POSTGRES_IMAGE" =~ ^postgres:17@sha256:[0-9a-f]{64}$ ]]
}

@test "run.sh: a route through PostgreSQL fails when the export takes the SQLite file beside it, a copy fails or no server answers" {
  fake_fixture jellyfin-10.11.11 10.11.11 oracle/first-start-12.4/jellyfin-10.11.11
  FAKE_EXPORT=stale-database run run_gate "$TMP/w1" --run-id one --only 10.11.11-postgres
  [ "$status" -eq 1 ]
  jq -e 'select(.event == "check" and .check == "answers equal Ferrofin'"'"'s before the stop" and .verdict == "FAIL")' \
    "$TMP/w1/results.jsonl" >/dev/null
  for copy in to-postgres to-stopped to-sqlite; do
    through=10.11.11-postgres; [ "$copy" != to-sqlite ] || through+=-steps
    FAKE_COPY=$copy run run_gate "$TMP/w-$copy" --run-id "two-$copy" --only "$through"
    [ "$status" -eq 1 ]
    [[ "$output" == *"the copy failed with status 1: Error: could not copy the database"* ]]
    run ! grep -q -- "--name rt-two-$copy-$through-export" state/calls
  done
  FAKE_POSTGRES=silent ROUNDTRIP_READY_TIMEOUT=1 run run_gate "$TMP/w3" --run-id three --only 10.11.11-postgres
  [ "$status" -eq 1 ]
  [[ "$output" == *"PostgreSQL did not start: it did not answer within 1 s"* ]]
  run ! grep -q -- '--name rt-three-10.11.11-postgres-ferrofin' state/calls
  [ -f "$TMP/w3/10.11.11-postgres/postgres.log" ]
  FAKE_POSTGRES=exits run run_gate "$TMP/w4" --run-id four --only 10.11.11-postgres
  [ "$status" -eq 1 ]
  [[ "$output" == *"PostgreSQL did not start: it exited"* ]]
  for id in one two-to-postgres two-to-stopped two-to-sqlite three four; do [ "$(started "rt-$id-")" = "$(removed "rt-$id-")" ]; done
}

@test "run.sh: the native route on PostgreSQL starts Ferrofin there at once" {
  head -n 1 "$BATS_TEST_DIRNAME/jellyfin-ok.log" > fixtures/jellyfin-12.4-fresh.server.log
  mkdir -p state/database-of-rt-nat-native-postgres-postgres
  # as on the native route, the fake server plays none of the API the seeding drives
  run run_gate "$TMP/w" --run-id nat --only native-postgres
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  native-postgres "*"seed: "* ]]
  grep -E -- "^run .*--name rt-nat-native-postgres-ferrofin " state/calls | grep -qF -- "-e FERROFIN_DATABASE_BACKEND=postgres "
  [ "$(started rt-nat-)" = "$(removed rt-nat-)" ]
}

@test "run.sh: the native route on PostgreSQL exports a data directory without a SQLite file" {
  head -n 1 "$BATS_TEST_DIRNAME/jellyfin-ok.log" > fixtures/jellyfin-12.4-fresh.server.log
  mkdir -p repo/gates && scratch_repo "$ROUNDTRIP/.."
  # the seeding, which the fake server does not play, writes a fixture: its rows into the fake PostgreSQL, its files
  # into the data directory
  mv repo/gates/roundtrip/native.py repo/gates/roundtrip/native_real.py
  cat > repo/gates/roundtrip/native.py <<PY
import os, runpy, subprocess, sys
if sys.argv[1] == "seed":
    for into in "$TMP/state/database-of-rt-nat-native-postgres-postgres", "$TMP/w/native-postgres/ferrofin":
        subprocess.run([sys.executable, "$BATS_TEST_DIRNAME/fake_server.py", "copy", into], check=True)
    os.remove("$TMP/w/native-postgres/ferrofin/data/jellyfin.db")
else:
    sys.argv[0] = "$TMP/repo/gates/roundtrip/native_real.py"
    runpy.run_path(sys.argv[0], run_name="__main__")
PY
  mkdir -p state/database-of-rt-nat-native-postgres-postgres
  ROUNDTRIP=$TMP/repo/gates/roundtrip run run_gate "$TMP/w" --run-id nat --only native-postgres
  for check in "no SQLite database in its data directory" "the export completes"; do passed "$TMP/w" native-postgres "$check"; done
  # its first server, seeded, and the one started again on what it left
  for check in "no SQLite file written while it ran on PostgreSQL" "PostgreSQL lists the server's connections"; do
    passed "$TMP/w" native-postgres "$check" 2
  done
  grep -E -- "^run .*--name rt-nat-native-postgres-ferrofin-again " state/calls | grep -qF -- "-e FERROFIN_DATABASE_BACKEND=postgres "
  [ ! -e "$TMP/w/native-postgres/ferrofin/data/jellyfin.db" ]
  [ "$(started rt-nat-)" = "$(removed rt-nat-)" ]
}

@test "drift guard: a fresh install's history equal to the export's passes; an id it records that the export lacks fails, named" {
  # shellcheck source=gates/roundtrip/stage_drift.sh
  . "$ROUNDTRIP/stage_drift.sh"
  check() { mapfile -t -O "${#why[@]}" why < <("$@"); }   # run.sh's
  reasons() { local out; out=$("$@" 2>&1) || printf '%s\n' "${out:-$1 failed}"; }
  mark() { marked+=("$1: $2: $([ "${#why[@]}" = "$mark_from" ] && echo PASS || echo FAIL)"); mark_from=${#why[@]}; }
  history() { # history <db> <ids…>: a database holding only a history of those ids
    local db=$1 id; shift
    mkdir -p "$(dirname "$db")"
    sqlite3 "$db" 'CREATE TABLE "__EFMigrationsHistory" ("MigrationId" TEXT PRIMARY KEY, "ProductVersion" TEXT)'
    for id in "$@"; do sqlite3 "$db" "INSERT INTO \"__EFMigrationsHistory\" VALUES ('$id', '10.0.14')"; done
  }
  HERE=$ROUNDTRIP RUN_ID=drift route=native READY_TIMEOUT=10 STOP_TIMEOUT=5 JELLYFIN_ID=jellyfin/jellyfin:test MADE=()
  for case in same extra; do
    dst=$TMP/$case why=() mark_from=0 marked=()
    history "$dst/jellyfin/data/jellyfin.db" 1_A 2_B
    if [ "$case" = same ]; then history "$dst/fresh/data/jellyfin.db" 1_A 2_B
    else history "$dst/fresh/data/jellyfin.db" 1_A 2_B 3_New; fi
    drift_stage
    [ "${#marked[@]}" = 1 ]
    if [ "$case" = same ]; then
      [ "${marked[0]}" = "Export: a fresh Jellyfin records the history the export wrote, no id more or less (the drift guard): PASS" ]
      [ ! -e "$dst/fresh" ]   # a passed guard keeps only its log
      [ ! -e "$dst/fresh-cache" ]
    else
      [[ "${marked[0]}" == *": FAIL" ]]
      [[ "${why[*]}" == *"1 id(s) a fresh install records are not in the export's history"*"3_New"* ]]
      [ -f "$dst/fresh/data/jellyfin.db" ]   # a failed one keeps the fresh install to look into
    fi
    [ -f "$dst/fresh.log" ]
    grep -qF -- "--name rt-drift-native-fresh " state/calls
    grep -qF -- "-v $dst/fresh:/config -v $dst/fresh-cache:/cache " state/calls
    [ ! -e "$dst/fresh.cid" ]   # the container is removed
  done
}

@test "run.sh: the scale route records on its line the time each stage took and the export's size" {
  fake_fixture jellyfin-10.11.11-scale 10.11.11 oracle/first-start-12.4/jellyfin-10.11.11
  mkdir fixtures/media-scale
  run run_gate "$TMP/w" --only 10.11.11-scale
  [ "$status" -eq 0 ]
  [[ "$output" =~ "PASS  10.11.11-scale took: Ferrofin "[0-9]+" s, export "[0-9]+" s, Jellyfin "[0-9]+" s; the export "[0-9.]+[KMG]? ]]
  [ "$(jq -r 'select(.event == "row") | "\(.kind) \(.verdict)"' "$TMP/w/results.jsonl")" = "scale PASS" ]
  [[ "$(jq -r '.detail.rows[0].detail' "$TMP/w/result.json")" == "took: Ferrofin "* ]]
  # no scan, no usage stage and nothing compared: the clones would measure the fixture
  [ ! -e "$TMP/w/10.11.11-scale/oracle.txt" ]
  [ ! -e "$TMP/w/10.11.11-scale/answers.txt" ]
  run ! jq -e 'select(.event == "check" and (.check | test("scan|usage|answers|refresh|backup")))' "$TMP/w/results.jsonl"
  [ ! -e "$TMP/w/10.11.11-scale/rows-refresh.txt" ]   # nor a full refresh
  # a failed export: what did not run says so
  FAKE_EXPORT=fails run run_gate "$TMP/w2" --only 10.11.11-scale
  [ "$status" -eq 1 ]
  [[ "$output" =~ "FAIL  10.11.11-scale the export failed with status 1: the database is damaged; took: Ferrofin "[0-9]+" s, export "[0-9]+" s, Jellyfin not run; the export not written" ]]
}

@test "run.sh: both routes pass on the export, Jellyfin running on the 10.11.8 route the code migrations it left to run" {
  run run_gate "$TMP/w" --run-id both --only "$ROUTES"
  [ "$status" -eq 0 ]
  [[ "$output" == *"PASS  10.11.8        "* ]]
  [[ "$output" == *"PASS  12.4-from-123  "* ]]
  # every check of each route ran and passed, the export's and Jellyfin's ones on its answers too
  for route in 10.11.8 12.4-from-123; do
    checks=$(jq -r --arg r "$route" 'select(.event == "check" and .fixture == $r) | "\(.stage)|\(.check)|\(.verdict)"' \
      "$TMP/w/results.jsonl")
    [ "$(grep -c '|PASS$' <<<"$checks")" -eq 42 ]
    [ "$(grep -c . <<<"$checks")" -eq 42 ]
    grep -qx "Export|the export completes|PASS" <<<"$checks"
    grep -qx "Ferrofin|Live TV: a tuner, a guide, a timer, a series timer and a favourite channel|PASS" <<<"$checks"
    grep -qx "Jellyfin|Live TV: timers, a favourite channel and the guide equal Ferrofin's before and after its first guide refresh|PASS" <<<"$checks"
    grep -qx "Export|every stored path is in the export, none under the directory Ferrofin ran at|PASS" <<<"$checks"
    grep -qx "Export|its database has Jellyfin's schema, and its loss report every table of Ferrofin's that held rows|PASS" \
      <<<"$checks"
    grep -qx "Jellyfin|every playlist's full metadata refresh completes|PASS" <<<"$checks"
    grep -qx "Jellyfin|answers equal Ferrofin's before the stop|PASS" <<<"$checks"
    grep -qx "Jellyfin|every library keeps its folder row and DateCreated through its scan|PASS" <<<"$checks"
    for window in "its start changed" "the gate's requests changed" "its scan changed" "changed from then until its stop"; do
      grep -qx "Jellyfin|every row $window is explained|PASS" <<<"$checks"
    done
    grep -qx "Jellyfin|its scan kept every item, and the item counts by type|PASS" <<<"$checks"
    grep -qx "Jellyfin|answers after its scan equal Ferrofin's before the stop|PASS" <<<"$checks"
    grep -qx "Jellyfin|it stops cleanly|PASS" <<<"$checks"
    grep -qx "Jellyfin again|it ran no migration|PASS" <<<"$checks"
    grep -qx "Jellyfin again|every row its start changed is explained|PASS" <<<"$checks"
    grep -qx "Jellyfin again|answers equal Ferrofin's before the stop|PASS" <<<"$checks"
    grep -qx "Jellyfin again|every library's full metadata refresh completes|PASS" <<<"$checks"
    grep -qx "Jellyfin again|every row its full refresh changed is explained|PASS" <<<"$checks"
    # each window's rows: the playlist refresh moved one stamp, and the full refresh each library's (the copy's and the
    # one the usage stage added) and the items', which an entry explains; nothing else changed
    grep -qx '  BaseItems changed DateLastRefreshed: timestamp:refreshed 1' "$TMP/w/$route/rows-capture.txt"
    grep -qx '  BaseItems changed DateLastRefreshed: timestamp:refreshed 4' "$TMP/w/$route/rows-refresh.txt"
    for window in start scan stop restart refresh; do grep -qx 'unexplained (0):' "$TMP/w/$route/rows-$window.txt"; done
    [ -f "$TMP/w/$route/rows-scan.txt.jsonl.gz" ]
    [ ! -e "$TMP/w/$route/db" ]   # a passing route keeps no snapshot
  done
  # the 10.11.8 route's Ferrofin runs at /data, its own image's directory, and the export reads it there
  grep -q '^Exported /data into /route/jellyfin$' "$TMP/w/10.11.8/export.log"
  grep -q '^Exported /config into /route/jellyfin$' "$TMP/w/12.4-from-123/export.log"
  grep -E -- "^run .*--name rt-both-10.11.8-ferrofin .*-e FERROFIN_DATA_DIR=/data .*-v $TMP/w/10.11.8/ferrofin:/data " state/calls
  grep -q '^login roundtrip-user 200 token=yes$' "$TMP/w/12.4-from-123/answers.txt"
  cmp "$TMP/w/12.4-from-123/oracle.txt" "$TMP/w/12.4-from-123/answers.txt" >/dev/null ||
    diff <(adoption_normalise "$TMP/w/12.4-from-123/oracle.txt") <(adoption_normalise "$TMP/w/12.4-from-123/answers.txt")
  # the export ran from the image under test, as the calling user, on the server's data directory at its path
  grep -E -- "^run --pull never --cidfile $TMP/w/10.11.8/export.cid --name rt-both-10.11.8-export --user $(id -u):$(id -g) --network none -e FERROFIN_DATA_DIR=/data -v $TMP/w/10.11.8/ferrofin:/data -v $TMP/w/10.11.8:/route ferrofin-roundtrip:both export-jellyfin --out /route/jellyfin$" \
    state/calls
  grep -c 'InternalCodeMigration: Perform migration' "$TMP/w/10.11.8/jellyfin.log" | grep -qx 1
  # a passing route keeps its logs and answers, not its copies
  [ ! -e "$TMP/w/10.11.8/jellyfin" ]
  [ ! -e "$TMP/w/12.4-from-123/ferrofin" ]
  [ -f "$TMP/w/report.html" ]
  [[ "$output" == *"roundtrip: 2 of 2 route(s) passed"* ]]
  # the result a gates/run session reads: the round trip's, in the gates' envelope
  [ "$(jq -r '"\(.gate) \(.verdict) \(.counts.pass) \(.counts.fail) \(.detail.rows | map(.kind) | join(","))"' "$TMP/w/result.json")" = \
    "roundtrip passed 2 0 path,path" ]
  [ "$(started rt-both-)" = "$(removed rt-both-)" ]
  [ "$(started rt-both- | wc -l)" -eq 8 ]   # per route Ferrofin, the export and Jellyfin twice
  grep -qx 'rmi ferrofin-roundtrip:both' state/calls
}

@test "run.sh: an export that leaves the history as it was fails the 10.11.8 route, naming the migration Jellyfin could not apply" {
  FAKE_EXPORT=history-kept run run_gate "$TMP/w" --run-id kept --only 10.11.8
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  10.11.8        its start failed; migration 20260113102337_AddLinkedChildrenTable failed: SQLite Error 1: 'table \"LinkedChildren\" already exists'; "* ]]
  jq -e 'select(.event == "check" and .fixture == "10.11.8" and .stage == "Jellyfin" and .check == "ready")
         | .verdict == "FAIL"' "$TMP/w/results.jsonl" >/dev/null
  # the failing route keeps its copies to look into
  [ -d "$TMP/w/10.11.8/jellyfin" ]
  [[ "$output" == *"roundtrip: 0 of 1 route(s) passed"* ]]
  [ "$(jq -r '"\(.gate) \(.verdict) \(.counts.fail)"' "$TMP/w/result.json")" = "roundtrip failed 1" ]
  grep -q 'AddLinkedChildrenTable' "$TMP/w/report.html"
  [ "$(started rt-kept-)" = "$(removed rt-kept-)" ]
}

@test "run.sh: an export that records every id fails the 10.11.8 route: the code migrations Jellyfin runs on the source did not run" {
  FAKE_EXPORT=all-recorded run run_gate "$TMP/w" --only 10.11.8
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  10.11.8        1 code migration(s) it runs on the source did not run: ${CODE_MIGRATIONS[1]}"* ]]
  check="it ran the code migrations it runs on the source, and no schema migration"
  [ "$(jq -r --arg c "$check" 'select(.event == "check" and .check == $c) | .verdict' "$TMP/w/results.jsonl")" = FAIL ]
  # the one check that failed: Jellyfin started and answered as Ferrofin did
  [ "$(failed "$TMP/w")" = "Jellyfin|$check" ]
}

@test "run.sh: an export that leaves to run a code migration it should record as applied fails the 10.11.8 route, naming it" {
  printf '%s\n' "${CODE_MIGRATIONS[@]}" > fixtures/jellyfin-10.11.8/fake-left-to-run   # the history as before gl-1902
  run run_gate "$TMP/w" --only 10.11.8
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  10.11.8        1 code migration(s) ran that it does not run on the source: ${CODE_MIGRATIONS[0]}"* ]]
}

@test "run.sh: an export that fails fails its route, Jellyfin is never booted, and the export's container is removed" {
  FAKE_EXPORT=fails run run_gate "$TMP/w" --run-id broken --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  the export failed with status 1: the database is damaged"* ]]
  [ "$(jq -r 'select(.event == "check" and .stage == "Export") | .verdict' "$TMP/w/results.jsonl")" = FAIL ]
  run ! grep -q -- '--name rt-broken-[^ ]*-jellyfin ' state/calls
  [ "$(started rt-broken-)" = "$(removed rt-broken-)" ]
  grep -q 'Caused by' "$TMP/w/12.4-from-123/export.log"
}

@test "run.sh: an export that leaves a stored path where Ferrofin ran fails its route, and Jellyfin is never booted" {
  FAKE_EXPORT=stale-paths run run_gate "$TMP/w" --run-id stale --only 10.11.8
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  10.11.8        BaseItems.Path: 1 path(s) under the source's directory, first: /data/root/default/Movies"* ]]
  check="every stored path is in the export, none under the directory Ferrofin ran at"
  [ "$(jq -r --arg c "$check" 'select(.event == "check" and .check == $c) | .verdict' "$TMP/w/results.jsonl")" = FAIL ]
  run ! grep -q -- '--name rt-stale-[^ ]*-jellyfin ' state/calls
  [ "$(started rt-stale-)" = "$(removed rt-stale-)" ]
}

@test "run.sh: an export that never ends is given up at ROUNDTRIP_SCAN_TIMEOUT, and its container is removed" {
  # the bound of the scans and the usage stage too: room for those on a slow host
  FAKE_EXPORT=hangs ROUNDTRIP_SCAN_TIMEOUT=8 run run_gate "$TMP/w" --run-id hung --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  the export had no result within 8 s"* ]]
  run ! grep -q -- '--name rt-hung-[^ ]*-jellyfin ' state/calls
  [ "$(started rt-hung-)" = "$(removed rt-hung-)" ]
}

@test "run.sh: a run stopped during the export stops at once and removes the export's container" {
  FAKE_EXPORT=hangs ROUNDTRIP_SCAN_TIMEOUT=120 "$ROUNDTRIP/run.sh" --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test \
    --fixtures "$TMP/fixtures" --work "$TMP/w" --run-id cut --only 12.4-from-123 > out.txt 2>&1 &
  pid=$!
  for _ in $(seq 150); do [ -s state/rt-cut-12.4-from-123-export.pid ] && break; sleep 0.2; done
  [ -s state/rt-cut-12.4-from-123-export.pid ]   # the export is under way, and ignores TERM
  kill -TERM "$pid"
  start=$SECONDS; status=0; wait "$pid" || status=$?
  [ "$status" -eq 143 ]
  [ $((SECONDS - start)) -lt 10 ]   # not the 120 s the export may take
  [ "$(started rt-cut-)" = "$(removed rt-cut-)" ]
  [ "$(started rt-cut- | wc -l)" -eq 2 ]
}

@test "run.sh: a run stopped while docker creates the export's container removes it once created" {
  # FAKE_RUN_DELAY: the stop lands before the export's id is in its cidfile; the client goes on and writes it
  FAKE_EXPORT=hangs FAKE_RUN_DELAY=1 ROUNDTRIP_SCAN_TIMEOUT=120 "$ROUNDTRIP/run.sh" --image ferrofin:test \
    --jellyfin-image jellyfin/jellyfin:test --fixtures "$TMP/fixtures" --work "$TMP/w" --run-id early \
    --only 12.4-from-123 > out.txt 2>&1 &
  pid=$!
  for _ in $(seq 150); do grep -qs -- '--name rt-early-12.4-from-123-export ' state/calls && break; sleep 0.2; done
  grep -q -- '--name rt-early-12.4-from-123-export ' state/calls
  kill -TERM "$pid"
  start=$SECONDS; status=0; wait "$pid" || status=$?
  [ "$status" -eq 143 ]
  [ $((SECONDS - start)) -lt 10 ]   # the create, not the 120 s the export may take
  [ "$(started rt-early-)" = "$(removed rt-early-)" ]
  [ "$(started rt-early- | wc -l)" -eq 2 ]
}

@test "run.sh: a route whose first-start log is missing fails before anything starts" {
  rm fixtures/jellyfin-12.4-from-10.server.log
  run run_gate "$TMP/w" --only 10.11.8
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  10.11.8        fixture jellyfin-12.4-from-10.server.log missing"* ]]
  run ! grep -q '^run ' state/calls
}

@test "run.sh: a Jellyfin whose setup server answers first is ready only once the real server answers" {
  # first only /System/Info/Public answers, then only /System/Ping: a request in either phase would get a 503
  FAKE_JELLYFIN=setup run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 0 ]
  [[ "$output" == *"PASS  12.4-from-123  "* ]]
}

@test "run.sh: a Ferrofin that exits at once fails its route, Jellyfin is never booted, and the run removes what it made" {
  run "$ROUNDTRIP/run.sh" --image ferrofin:dead --jellyfin-image jellyfin/jellyfin:test --fixtures "$TMP/fixtures" \
    --work "$TMP/w" --run-id solo --only 10.11.8
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  10.11.8        did not start: docker published no port for rt-solo-10.11.8-ferrofin"* ]]
  # a server that never ran is not judged on its stop
  [ "$(jq -r 'select(.event == "check") | .check' "$TMP/w/results.jsonl")" = ready ]
  grep -qx 'tag sha256:fake-ferrofin-dead ferrofin-roundtrip:solo' state/calls
  [ "$(started)" = rt-solo-10.11.8-ferrofin ]
  [ "$(removed)" = rt-solo-10.11.8-ferrofin ]
  grep -qx 'rmi ferrofin-roundtrip:solo' state/calls
  [ -f "$TMP/w/report.html" ]
}

@test "run.sh: two runs at once overlap, share no container, tag or run directory, and each removes only its own" {
  # Their run directories are the defaults under the output root, which must lie outside the repository:
  # the gates go to a repository of their own here, as gates/adoption/tests/adoption.bats has them.
  mkdir -p repo/gates
  gates=$(cd "$ROUNDTRIP/.." && pwd)   # resolved: a source ending in .. would copy into repo/ itself
  scratch_repo "$gates"
  git -C repo init -q
  pids=()
  for side in a b; do
    FERROFIN_GATES_DIR=$TMP/gates FAKE_RUN_DELAY=1 repo/gates/roundtrip/run.sh --image ferrofin:test \
      --jellyfin-image jellyfin/jellyfin:test --fixtures "$TMP/fixtures" --only "$ROUTES" > "$side.out" 2>&1 &
    pids+=("$!")
  done
  for pid in "${pids[@]}"; do wait "$pid" || true; done
  ida=$(sed -n 's/^roundtrip: run \([^,]*\),.*/\1/p' a.out)
  idb=$(sed -n 's/^roundtrip: run \([^,]*\),.*/\1/p' b.out)
  [ -n "$ida" ]
  [ -n "$idb" ]
  [ "$ida" != "$idb" ]
  # they ran at the same time: both had started a container before either removed one
  first_rm=$(grep -n '^rm -fv ' state/calls | head -n 1 | cut -d: -f1)
  for id in "$ida" "$idb"; do
    first_run=$(grep -n "^run .*--name rt-$id-" state/calls | head -n 1 | cut -d: -f1)
    [ "$first_run" -lt "$first_rm" ]
    # both routes, Ferrofin, the export and both starts of Jellyfin, under this run's names; exactly those removed
    [ "$(started "rt-$id-" | wc -l)" -eq 8 ]
    [ "$(started "rt-$id-")" = "$(removed "rt-$id-")" ]
    grep -qx "rmi ferrofin-roundtrip:$id" state/calls
  done
  [ "$(removed)" = "$(started)" ]   # nothing removed that no run started
  run ! grep -q -- '-p 127.0.0.1:[0-9]' state/calls
  grep -q '^PASS  12.4-from-123' a.out
  grep -q '^PASS  12.4-from-123' b.out
  grep -q '^PASS  10.11.8' a.out
  grep -q '^PASS  10.11.8' b.out
  [ -f "$TMP/gates/runs/roundtrip-$ida/report.html" ]
  [ -f "$TMP/gates/runs/roundtrip-$idb/report.html" ]
}

@test "run.sh: a Jellyfin that lost a write fails the comparison, naming the first difference" {
  FAKE_JELLYFIN=loses run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  2 line(s) differ, first: < userdata synthetic-admin "*" fav=1 "* ]]
  jq -e 'select(.event == "check" and .check == "answers equal Ferrofin'"'"'s before the stop") | .verdict == "FAIL"' \
    "$TMP/w/results.jsonl" >/dev/null
}

verdict() { # verdict <work> <stage> <check>: the verdict the run recorded for one check
  jq -r --arg s "$2" --arg c "$3" 'select(.event == "check" and .stage == $s and .check == $c) | .verdict' "$1/results.jsonl"
}

failed() { # failed <work>: "<stage>|<check>" of every check that failed, sorted
  jq -r 'select(.event == "check" and .verdict == "FAIL") | "\(.stage)|\(.check)"' "$1/results.jsonl" | sort
}

@test "run.sh: a scan that removes an item fails its row diff and its counts, and the copies stay" {
  FAKE_JELLYFIN=churns run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  2 row(s) the scan changed that no allowlist entry explains: BaseItemImageInfos 1 removed, BaseItems 1 removed (rows-scan.txt); item counts by type changed: Playlist 1 -> 0; 1 item(s) removed, first: Synthetic mixed order (Playlist)"* ]]
  [ "$(failed "$TMP/w")" = "Jellyfin|every row its scan changed is explained
Jellyfin|its scan kept every item, and the item counts by type" ]
  grep -q '"DateCreated": "2026-01-01 00:00:00"' "$TMP/w/12.4-from-123/rows-scan.txt"   # the removed row, named
  # what the diff compared is kept, to run it again with another allowlist
  [ -f "$TMP/w/12.4-from-123/db/captured.db" ]
  [ -f "$TMP/w/12.4-from-123/db/scanned.db" ]
}

@test "run.sh: a full refresh that scores an item's parental rating again fails its row diff, naming the score" {
  FAKE_JELLYFIN=rerates run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  2 row(s) the refresh changed that no allowlist entry explains: BaseItems 2 changed (rows-refresh.txt)"* ]]
  [ "$(failed "$TMP/w")" = "Jellyfin again|every row its full refresh changed is explained" ]
  [ "$(grep -c '^      InheritedParentalRatingValue: null -> 18$' "$TMP/w/12.4-from-123/rows-refresh.txt")" -eq 2 ]
  run ! grep -q '^      DateLastRefreshed:' "$TMP/w/12.4-from-123/rows-refresh.txt"   # its stamp explained, the score alone named
  [ -f "$TMP/w/12.4-from-123/db/answered.db" ]
  [ -f "$TMP/w/12.4-from-123/db/refreshed.db" ]
}

@test "run.sh: a Jellyfin killed at its stop, logging an error after its startup or migrating again fails, named" {
  FAKE_JELLYFIN=killed run run_gate "$TMP/w1" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [ "$(failed "$TMP/w1")" = "Jellyfin again|it stops cleanly
Jellyfin|it stops cleanly" ]
  [[ "$output" == *"exited with status 137 after TERM"* ]]
  FAKE_JELLYFIN=errs run run_gate "$TMP/w2" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [ "$(failed "$TMP/w2")" = "Jellyfin again|no ERR or FTL outside the allowlist
Jellyfin|no ERR or FTL after its startup outside the allowlist" ]
  [[ "$output" == *"1 unexpected error(s): [ERR] Emby.Server.Implementations.Library.LibraryManager: Error validating the library"* ]]
  [ "$(verdict "$TMP/w2" Jellyfin "no ERR or FTL outside the allowlist")" = PASS ]   # its startup's own log is clean
  FAKE_JELLYFIN=migrates-again run run_gate "$TMP/w3" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [ "$(failed "$TMP/w3")" = "Jellyfin again|it ran no migration" ]
  [[ "$output" == *"it began 1 migration(s) on a database it had started on: 20260729120000_RestorePlaylistChildrenFromMetadata"* ]]
}

@test "run.sh: an export that leaves a table of Ferrofin's, or one its loss report misses, fails before Jellyfin boots" {
  check="its database has Jellyfin's schema, and its loss report every table of Ferrofin's that held rows"
  FAKE_EXPORT=extra-table run run_gate "$TMP/w1" --run-id extra --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  schema: 1 object(s) Jellyfin's schema does not have, first: table FerrofinAdoption on FerrofinAdoption"* ]]
  [ "$(verdict "$TMP/w1" Export "$check")" = FAIL ]
  FAKE_EXPORT=unreported run run_gate "$TMP/w2" --run-id unreported --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  loss report: 1 table(s) of Ferrofin's held rows and are not in it with their count, first: FerrofinAdoption (1)"* ]]
  run ! grep -q -- '--name rt-\(extra\|unreported\)-[^ ]*-jellyfin' state/calls
}

@test "run.sh: an export that copies the backups Ferrofin made fails before Jellyfin boots" {
  FAKE_EXPORT=keeps-backups run run_gate "$TMP/w" --run-id backups --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  backups: the export's data/backups holds ['ferrofin-backup-1.zip', "* ]]
  [ "$(failed "$TMP/w")" = "Export|the backup shaped as Jellyfin's is in it, Ferrofin's own only in its source" ]
  run ! grep -q -- '--name rt-backups-[^ ]*-jellyfin' state/calls
}

@test "run.sh: an export that loses the settings changed in Ferrofin fails every comparison" {
  FAKE_EXPORT=drops-config run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  12 line(s) differ, first: < config system "* ]]   # each of the six documents
  grep -q '^config system .* LibraryMonitorDelay=75 ' "$TMP/w/12.4-from-123/oracle.txt"
  grep -q '^config system .* LibraryMonitorDelay=None ' "$TMP/w/12.4-from-123/answers.txt"
  [ "$(failed "$TMP/w")" = "Jellyfin again|answers equal Ferrofin's before the stop
Jellyfin|answers after its scan equal Ferrofin's before the stop
Jellyfin|answers equal Ferrofin's before the stop" ]
}

@test "run.sh: a share removed in Ferrofin that Jellyfin's playlist refresh brings back fails the comparison" {
  FAKE_JELLYFIN=reshares run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  2 line(s) differ, first: < shares synthetic-adult Synthetic mixed order = -"* ]]
  grep -qx 'shares synthetic-adult Synthetic mixed order = synthetic-child:0' "$TMP/w/12.4-from-123/answers.txt"
  jq -e 'select(.event == "check" and .check == "every playlist'"'"'s full metadata refresh completes") | .verdict == "PASS"' \
    "$TMP/w/results.jsonl" >/dev/null
}

@test "run.sh: a Ferrofin that does not exit 0 on TERM fails its stop, and Jellyfin is not booted on its copy" {
  FAKE_EXIT_CODE=137 run run_gate "$TMP/w" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  exited with status 137 after TERM"* ]]
  [ "$(started)" = "$(started rt-)" ]
  run ! grep -q -- '--name rt-[^ ]*-\(export\|jellyfin\) ' state/calls
}

@test "run.sh: a run stopped mid-stage removes the containers it started and its tag" {
  # run.sh itself in the background, not run_gate: $! must be the gate's shell, not a bats subshell.
  # FAKE_RUN_DELAY: the stop lands while docker creates the Jellyfin container, before its id is in the cidfile
  FAKE_JELLYFIN=hang FAKE_RUN_DELAY=1 ROUNDTRIP_READY_TIMEOUT=120 "$ROUNDTRIP/run.sh" --image ferrofin:test --jellyfin-image jellyfin/jellyfin:test \
    --fixtures "$TMP/fixtures" --work "$TMP/w" --run-id stopped --only 12.4-from-123 > out.txt 2>&1 &
  pid=$!
  for _ in $(seq 150); do grep -qs -- '--name rt-stopped-12.4-from-123-jellyfin ' state/calls && break; sleep 0.2; done
  grep -q -- '--name rt-stopped-12.4-from-123-jellyfin ' state/calls   # docker is creating it (or it never answers)
  kill -TERM "$pid"
  status=0; wait "$pid" || status=$?
  [ "$status" -eq 143 ]
  [ "$(started rt-stopped-)" = "$(removed rt-stopped-)" ]
  [ "$(started rt-stopped- | wc -l)" -eq 3 ]
  grep -qx 'rmi ferrofin-roundtrip:stopped' state/calls
  [ -z "$(compgen -G "$TMP/state/*.pid" || true)" ]   # no fake server left running
  [ -f "$TMP/w/report.html" ]
}

@test "run.sh: a Jellyfin that never answers is given up at ROUNDTRIP_READY_TIMEOUT, one that exits is named with its status" {
  FAKE_JELLYFIN=hang ROUNDTRIP_READY_TIMEOUT=2 run run_gate "$TMP/w1" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  never became ready within 2 s"* ]]
  FAKE_JELLYFIN=exits run run_gate "$TMP/w2" --only 12.4-from-123
  [ "$status" -eq 1 ]
  [[ "$output" == *"FAIL  12.4-from-123  exited with status 3 before it answered"* ]]
}
