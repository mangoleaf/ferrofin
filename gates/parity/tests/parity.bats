#!/usr/bin/env bats
# Tests of gates/parity/run.sh: its refusals, the cap, the teardown and the failure reports.
# A fake `docker` starts a fake server (fake_server.py) in place of each container, so no image,
# corpus or network is needed. The comparison itself is tested in test_diff.py.

setup() {
  PARITY=$(cd "$BATS_TEST_DIRNAME/.." && pwd)
  TMP=$BATS_TEST_TMPDIR
  cd "$TMP" || return 1
  export FAKE_STATE=$TMP/docker-state
  mkdir -p "$FAKE_STATE" bin
  unset PARITY_CAP_S PARITY_REQUEST_TIMEOUT PARITY_PIN FAKE_DIFF FAKE_JQ_FAIL FAKE_RUN_DELAY
  # The fakes follow the real pin, so moving UPSTREAM_TAG breaks no test: the latest release is the
  # pin, and the fake servers report that release's version.
  export FAKE_LATEST_TAG; FAKE_LATEST_TAG=$(python3 -c "import sys; sys.path.insert(0, '$PARITY/../bench'); import oracle; print(oracle.upstream_tag())")
  export FAKE_VERSION=${FAKE_LATEST_TAG#v}.0
  export PARITY_PIN=0 READY_TIMEOUT_S=8 DRAIN_TIMEOUT_S=8 HTTP_TIMEOUT_S=5 CLEANUP_TIMEOUT_S=5
  read -r ORACLE_PORT FERROFIN_PORT < <(python3 -c "
import socket
sockets = [socket.socket() for _ in range(2)]
for s in sockets: s.bind(('127.0.0.1', 0))
print(*[s.getsockname()[1] for s in sockets])")
  export PARITY_ORACLE_PORT=$ORACLE_PORT PARITY_FERROFIN_PORT=$FERROFIN_PORT
  PIN=$(cat "$PARITY/../bench/testdata/jellyfin-image.txt")
  fake_binaries
  testdata td
}

teardown() {
  # nothing a failed test started may outlive it
  [ ! -f "$TMP/leader" ] || kill -TERM -- "-$(cat "$TMP/leader")" 2>/dev/null || true
  [ -z "${outsider:-}" ] || kill "$outsider" 2>/dev/null || true
  pkill -f "fake_server.py $PARITY_ORACLE_PORT " 2>/dev/null || true
  pkill -f "fake_server.py $PARITY_FERROFIN_PORT " 2>/dev/null || true
}

# docker that runs a fake server per container (the image name picks its behaviour), and a git
# whose ls-remote lists $FAKE_LATEST_TAG as the latest Jellyfin release instead of asking the network.
fake_binaries() {
  cat > bin/docker <<EOS
#!/usr/bin/env bash
state=$FAKE_STATE
echo "\$*" >> "\$state/calls"
sanitise() { echo "\${1//[^A-Za-z0-9]/-}"; }
start_server() { # start_server NAME: (re)start the fake server recorded for it
  local name=\$1 port behaviour
  port=\$(cat "\$state/\$name.port"); behaviour=\$(cat "\$state/\$name.behaviour")
  setsid python3 "$PARITY/tests/fake_server.py" "\$port" "\$behaviour" "\$(cat "\$state/\$name.config")" >/dev/null 2>&1 &
  echo \$! > "\$state/\$name.pid"
}
stop_server() { [ ! -f "\$state/\$1.pid" ] || { kill "\$(cat "\$state/\$1.pid")" 2>/dev/null || true; rm -f "\$state/\$1.pid"; }; }
case "\$1" in
  image)
    case "\$*" in *missing*) exit 1;; esac
    if [ "\$2" = inspect ] && [ "\$3" = -f ]; then echo "sha256:\$(sanitise "\$5")"; fi
    exit 0;;
  ps) ls "\$state" 2>/dev/null | sed -n 's/\.name\$//p'; exit 0;;
  run)
    args=("\$@"); image=\${args[-1]}; name=""; port=""; cid=""; config=""
    for ((i = 0; i < \${#args[@]}; i++)); do
      case "\${args[i]}" in --name) name=\${args[i+1]};; --cidfile) cid=\${args[i+1]};; -p) port=\${args[i+1]#127.0.0.1:}; port=\${port%%:*};;
        -v) case "\${args[i+1]}" in *:/config) config=\${args[i+1]%:/config};; esac;; esac
    done
    case "\$image" in *wontstart*) echo "fake docker: cannot start" >&2; exit 125;; esac
    if [ -z "\$port" ]; then   # the database of --databases, or the copy into it: no fake server
      echo "\$name" > "\$state/\$name.name"
      case "\$*" in *"\${FAKE_COPY_FAIL:-no copy fails}"*) echo "the copy blew up"; exit 1;; esac
      exit 0
    fi
    sleep "\${FAKE_RUN_DELAY:-0}"   # a slow create: the container exists only once this returns
    behaviour=same
    case "\$image" in *nulled*) behaviour=nulled;; *slow*) behaviour=slow;; *quiet*) behaviour=quiet;; *leaky*) behaviour=leaky;; *emptied*) behaviour=emptied;; esac
    echo "\$name" > "\$state/\$name.name"; echo "\$port" > "\$state/\$name.port"; echo "\$behaviour" > "\$state/\$name.behaviour"
    echo "\$config" > "\$state/\$name.config"; echo "\$image" > "\$state/\$name.image"
    echo "\$name" > "\$cid"; start_server "\$name"; echo "\$name"; exit 0;;
  stop) stop_server "\${@: -1}"; exit 0;;
  start)   # a *brittle* image starts once more (the isolation restart), never again (a reset)
    if grep -q brittle "\$state/\$2.image" && [ -f "\$state/\$2.started" ]; then echo "fake docker: cannot start" >&2; exit 1; fi
    touch "\$state/\$2.started"; start_server "\$2"; exit 0;;
  exec) exit 0;;
  inspect) [[ "\$*" != *IPAddress* ]] || echo 172.17.0.9
    [ -f "\$state/\${@: -1}.name" ] && exit 0; exit 1;;
  logs) echo "fake server log"; exit 0;;
  rm) name=\${@: -1}; stop_server "\$name"; rm -f "\$state/\$name".*; exit 0;;
esac
echo "unexpected docker \$*" >&2; exit 99
EOS
  cat > bin/git <<EOS
#!/usr/bin/env bash
if [ "\$1" = ls-remote ]; then
  [ -n "\${FAKE_LATEST_TAG:-}" ] || exit 128
  printf 'abc\trefs/tags/%s\n' "\$FAKE_LATEST_TAG"; exit 0
fi
exec $(command -v git) "\$@"
EOS
  # a jq that fails when the run's own metadata is written (FAKE_JQ_FAIL=<status>): an unexpected abort
  cat > bin/jq <<EOS
#!/usr/bin/env bash
if [ -n "\${FAKE_JQ_FAIL:-}" ] && [[ "\$*" == *"--argjson started"* ]]; then exit "\$FAKE_JQ_FAIL"; fi
exec $(type -ap jq | grep -v /shims/ | head -n1) "\$@"   # skip a version-manager shim, which would find this one again
EOS
  # a python3 whose comparison step can be made to hang or crash (FAKE_DIFF=hang|crash)
  cat > bin/python3 <<EOS
#!/usr/bin/env bash
case "\$*" in
  *"diff.py run"*)
    case "\${FAKE_DIFF:-}" in
      hang) exec sleep 100;;
      crash) echo "Traceback: the comparison blew up" >&2; exit 2;;
    esac;;
esac
exec $(type -ap python3 | grep -v /shims/ | head -n1) "\$@"   # skip a version-manager shim, which would find this one again
EOS
  chmod +x bin/docker bin/git bin/python3 bin/jq
  PATH="$TMP/bin:$PATH"
}

# testdata DIR: a corpus the runner accepts, with a preparation that matches the fake oracle image
testdata() {
  local d=$1 image=${2:-$PIN}
  mkdir -p "$d/config/data" "$d/config/root/default/Movies" "$d/media" "$d/jellyfin/config/root/default/Movies"
  echo db > "$d/config/data/jellyfin.db"
  echo '<LibraryOptions/>' | tee "$d/config/root/default/Movies/options.xml" > "$d/jellyfin/config/root/default/Movies/options.xml"
  echo '{"user": "u1", "user_name": "bench", "password": "pw", "movie": "m1"}' > "$d/ids.json"
  jq -n --arg id "sha256:$(echo "$image" | tr -c 'A-Za-z0-9\n' '-')" --arg db "$(sha256sum "$d/config/data/jellyfin.db" | cut -d' ' -f1)" \
    --arg ids "$(sha256sum "$d/ids.json" | cut -d' ' -f1)" --arg version "$FAKE_VERSION" \
    '{image_id: $id, source_db_sha256: $db, ids_sha256: $ids, validation: {system_info: {Version: $version}}}' > "$d/jellyfin/preparation.json"
}

parity() { # parity ARGS...: the runner against the fake corpus in td, the pinned oracle and a fake Ferrofin image
  "$PARITY/run.sh" --testdata td --out out --oracle "$PIN" --ferrofin "${FERROFIN_IMAGE:-ferrofin:ok}" "$@"
}

containers_gone() { # no container left in the fake docker, no server process left on either port
  if compgen -G "$FAKE_STATE/*.name" >/dev/null; then echo "containers left: $(ls "$FAKE_STATE")" >&2; return 1; fi
  [ -z "$(pgrep -f "fake_server.py ($PARITY_ORACLE_PORT|$PARITY_FERROFIN_PORT) " || true)" ]
}

# ── refusals: nothing boots, no run directory is left ───────────────────────────────────────────
@test "run.sh: both images are required" {
  run "$PARITY/run.sh" --oracle "$PIN"
  [ "$status" -eq 2 ]
  [[ "$output" == *"--oracle IMAGE and --ferrofin IMAGE are required"* ]]
}

@test "run.sh: an option without its value, and a bad cap or port pair, are refused" {
  run "$PARITY/run.sh" --oracle
  [ "$status" -eq 2 ]
  [[ "$output" == *"--oracle needs a value"* ]]
  PARITY_CAP_S=7201 run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"at most 7200"* ]]
  PARITY_FERROFIN_PORT=$ORACLE_PORT run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"ports are different"* ]]
  PARITY_ORACLE_PORT=70000 run parity
  [ "$status" -eq 2 ]
}

@test "run.sh: an unknown option and an image docker lacks are refused" {
  run parity --bogus
  [ "$status" -eq 2 ]
  FERROFIN_IMAGE=ferrofin:missing run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"image ferrofin:missing missing"* ]]
  [ ! -e out ]
}

@test "run.sh: the timeout, the cap and the pin setting are held to their ranges" {
  PARITY_REQUEST_TIMEOUT=9 run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"10 to 120"* ]]
  PARITY_REQUEST_TIMEOUT=121 run parity
  [ "$status" -eq 2 ]
  PARITY_CAP_S=0 run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"PARITY_CAP_S must be a positive integer"* ]]
  PARITY_PIN=2 run parity
  [ "$status" -eq 2 ]
  for bad in 0 9; do
    PARITY_CONCURRENCY=$bad run parity
    [ "$status" -eq 2 ]
  done
  [[ "$output" == *"PARITY_CONCURRENCY is 1 to 8"* ]]
  [ ! -e out ]
}

@test "run.sh: a ledger entry without a link fails the run before anything boots" {
  mkdir -p repo/gates && cp -r "$PARITY" repo/gates/parity && ln -s "$PARITY/../bench" repo/gates/bench \
    && ln -s "$PARITY/../lib.sh" repo/gates/lib.sh && ln -s "$PARITY/../isolation.sh" repo/gates/isolation.sh \
    && ln -s "$PARITY/../postgres.sh" repo/gates/postgres.sh   # the layout run.sh finds its helpers in
  printf 'version = 1\n[[entry]]\nrequest = "a"\npath = "X"\nreason = "no link"\n' > repo/gates/parity/ledger.toml
  run repo/gates/parity/run.sh --testdata td --out out --oracle "$PIN" --ferrofin ferrofin:ok
  [ "$status" -eq 2 ]
  [[ "$output" == *"exactly one link"* ]]
  [ ! -e out ]
  [ ! -e "$FAKE_STATE/calls" ]   # docker was never called
}

@test "run.sh: a corpus without the browse user, or a request template the ids cannot fill, is refused" {
  echo '{"movie": "m1"}' > td/ids.json
  run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"lacks the browse user"* ]]
  testdata td
  echo '{"id": "a", "method": "GET", "path": "/Items/{nothing}"}' > bad.jsonl
  run parity --requests bad.jsonl
  [ "$status" -eq 2 ]
  [[ "$output" == *"no \`nothing\`"* ]]
  [ ! -e "$FAKE_STATE/calls" ] || [ "$(grep -c '^run ' "$FAKE_STATE/calls" || true)" = 0 ]
}

@test "run.sh: a pinned run needs one even range of server cpus, and a container left over from another run is refused" {
  PARITY_PIN=1 SERVER_CPUS=8,9 run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"one range"* ]]
  PARITY_PIN=1 SERVER_CPUS=8-10 run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"even number"* ]]
  touch "$FAKE_STATE/parity-old.name"
  run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"a parity-* container exists"* ]]
  [ ! -e out ]
}

@test "run.sh: a corpus that was not prepared for this oracle image is refused" {
  testdata td other-oracle-image
  run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"preparation does not match"* ]]
  rm td/jellyfin/preparation.json
  run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"prepare Jellyfin first"* ]]
}

@test "run.sh: a newer Jellyfin release is noted and recorded, never refused; a gate run refuses an oracle that is not the pin" {
  local note="measured against Jellyfin $FAKE_LATEST_TAG, the release this branch pins; v99.0 is out"
  FAKE_LATEST_TAG=v99.0 run parity
  [ "$status" -eq 0 ]
  [[ "$output" == *"oracle: $note"* ]]
  [ "$(jq -r .oracle.note out/run.json)" = "$note" ]
  rm -rf out
  testdata td other:oracle
  # A release-gate run gets past a newer release to the pin's own check, which it refuses.
  PARITY_PIN=1 FAKE_LATEST_TAG=v99.0 run "$PARITY/run.sh" --testdata td --out out --oracle other:oracle --ferrofin ferrofin:ok --gate
  [ "$status" -eq 2 ]
  [[ "$output" == *"oracle: $note"* ]]
  [[ "$output" == *"is not the pinned oracle"* ]]
  [ ! -e out ]
}

@test "run.sh: a release-gate run is pinned, and refused before the network is asked anything" {
  unset FAKE_LATEST_TAG   # the fake git would refuse the pin lookup: this must fail first
  PARITY_PIN=0 run parity --gate
  [ "$status" -eq 2 ]
  [[ "$output" == *"release-gate run is pinned"* ]]
}

@test "run.sh: a corpus on a network filesystem is refused" {
  printf '#!/usr/bin/env bash\necho nfs4\n' > bin/findmnt; chmod +x bin/findmnt
  run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"network filesystem (nfs4)"* ]]
  [ ! -e out ]
}

# ── the run ───────────────────────────────────────────────────────────────────────────────────
@test "run.sh: servers that agree pass; the report and run.json are written and both containers are removed" {
  run parity
  [ "$status" -eq 0 ]
  [ "$(jq -r .verdict out/results.json)" = pass ]
  [ "$(jq -r '.requests | length' out/results.json)" = 1 ]
  grep -q "PASS" out/report.html
  [ "$(jq -r .cap_s out/run.json)" = 7200 ]
  [ "$(jq -r .ferrofin.image out/run.json)" = ferrofin:ok ]
  [ "$(jq -r .oracle.version out/run.json)" = "$FAKE_VERSION" ]
  grep -q '^rm -fv parity-oracle' "$FAKE_STATE/calls"
  grep -q '^rm -fv parity-ferrofin' "$FAKE_STATE/calls"
  [ -f out/oracle/server.log ]
  containers_gone
}

@test "run.sh: the servers' media is mounted read-only and each runs on a copy of the corpus" {
  run parity
  [ "$status" -eq 0 ]
  grep -q -- "-v $TMP/td/media:/media:ro" "$FAKE_STATE/calls"
  grep -q -- "-v $TMP/out/oracle/config:/config" "$FAKE_STATE/calls"
  grep -q -- "-v $TMP/out/ferrofin/config:/config" "$FAKE_STATE/calls"
  grep -q 'FERROFIN_DATA_DIR=/config' "$FAKE_STATE/calls"
  # the library copies stopped watching the filesystem; the corpus itself is untouched
  grep -q '<EnableRealtimeMonitor>false' out/oracle/config/root/default/Movies/options.xml
  [ "$(grep -c 'EnableRealtimeMonitor' td/config/root/default/Movies/options.xml || true)" = 0 ]
}

@test "run.sh: a field Ferrofin nulls fails the run, and the report names it" {
  FERROFIN_IMAGE=ferrofin:nulled run parity
  [ "$status" -eq 1 ]
  [ "$(jq -r .verdict out/results.json)" = "new differences" ]
  grep -q "Overview" out/report.html
  grep -q "NEW DIFFERENCES" out/report.html
  containers_gone
}

@test "run.sh: a run directory is never reused" {
  mkdir out
  run parity
  [ "$status" -eq 2 ]
  [[ "$output" == *"never reused"* ]]
}

@test "run.sh: a server that does not start fails the run with a report, and the other one is removed" {
  FERROFIN_IMAGE=ferrofin:wontstart run parity
  [ "$status" -eq 1 ]
  grep -q "RUN FAILED" out/report.html
  grep -q "docker could not start" out/report.html
  [ "$(jq -r .verdict out/results.json)" = "run failed" ]
  grep -q '^rm -fv parity-oracle' "$FAKE_STATE/calls"
  containers_gone
}

@test "run.sh: a WASM plugin in the corpus copy fails the run: the answers are the core servers'" {
  mkdir -p td/jellyfin/config/plugins && touch td/jellyfin/config/plugins/x.wasm
  run parity
  [ "$status" -eq 1 ]
  grep -q "WASM plugin" out/report.html
  containers_gone
}

@test "run.sh: an oracle that is not the release the corpus was prepared with fails the run" {
  jq '.validation.system_info.Version = "1.0.0"' td/jellyfin/preparation.json > prep.json && mv prep.json td/jellyfin/preparation.json
  run parity
  [ "$status" -eq 1 ]
  grep -q "expected Jellyfin 1.0.0" out/report.html
  containers_gone
}

@test "run.sh: a server whose automatic tasks cannot be switched off fails the run" {
  FERROFIN_IMAGE=ferrofin:leaky run parity
  [ "$status" -eq 1 ]
  grep -q "automatic task triggers remain enabled" out/report.html
  containers_gone
}

@test "run.sh: a server that never answers fails the run, naming the ping" {
  READY_TIMEOUT_S=3 FERROFIN_IMAGE=ferrofin:quiet run parity
  [ "$status" -eq 1 ]
  grep -q "System/Ping" out/report.html
  containers_gone
}

@test "run.sh: a request directory is every *.jsonl in it, read PARITY_CONCURRENCY at a time, and run.json records both" {
  mkdir set
  echo '{"id": "a", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' > set/1.jsonl
  echo '{"id": "b", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' > set/2.jsonl
  echo 'not requests' > set/notes.txt
  PARITY_CONCURRENCY=2 run parity --requests set
  [ "$status" -eq 0 ]
  [ "$(jq -c '[.requests[].id]' out/results.json)" = '["a","b"]' ]
  [ "$(jq -r .concurrency out/run.json)" = 2 ]
  [ "$(jq -r .timing.reads.concurrency out/results.json)" = 2 ]
  [ "$(jq -r .requests_sha256 out/run.json)" = "$(cat set/1.jsonl set/2.jsonl | sha256sum | cut -d' ' -f1)" ]
  containers_gone
}

@test "run.sh: several request sets given with --requests are sent as one, in the order given" {
  mkdir set
  echo '{"id": "a", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' > set/1.jsonl
  echo '{"id": "e", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' > edge.jsonl
  run parity --requests edge.jsonl --requests set
  [ "$status" -eq 0 ]
  [ "$(jq -c '[.requests[].id]' out/results.json)" = '["e","a"]' ]
  [ "$(jq -r .requests_sha256 out/run.json)" = "$(cat edge.jsonl set/1.jsonl | sha256sum | cut -d' ' -f1)" ]
  containers_gone
}

# ── writes ────────────────────────────────────────────────────────────────────────────────────
@test "run.sh: each write runs after every read, on a fresh copy of the isolated configuration, followed by its read-backs" {
  printf '%s\n' '{"id": "fav-a", "method": "POST", "path": "/UserFavoriteItems/a", "readbacks": [{"id": "list", "path": "/favourites"}]}' \
                '{"id": "read", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' \
                '{"id": "fav-b", "method": "POST", "path": "/UserFavoriteItems/b", "readbacks": [{"id": "list", "path": "/favourites"}]}' > writes.jsonl
  run parity --requests writes.jsonl
  [ "$status" -eq 0 ]
  [ "$(jq -c '[.requests[] | [.id, .state]]' out/results.json)" = '[["read","match"],["fav-a","match"],["fav-a/list","match"],["fav-b","match"],["fav-b/list","match"]]' ]
  [ "$(jq -r .resets out/results.json)" = 2 ]
  # b was written on a fresh copy: a's write did not survive the reset, and the snapshot holds neither
  [ "$(cat out/oracle/config/favourites.json)" = '["b"]' ]
  [ "$(cat out/ferrofin/config/favourites.json)" = '["b"]' ]
  [ ! -e out/oracle/pristine/config/favourites.json ]
  # the boot's isolation restart and one reset per write, on both servers
  [ "$(grep -c '^stop .*parity-oracle$' "$FAKE_STATE/calls")" = 3 ]
  [ "$(grep -c '^start parity-ferrofin$' "$FAKE_STATE/calls")" = 3 ]
  # the read was answered before any write was sent
  read_at=$(grep -n "$PARITY_ORACLE_PORT GET /Users/u1/Items/m1" "$FAKE_STATE/requests.log" | cut -d: -f1)
  write_at=$(grep -n "$PARITY_ORACLE_PORT POST /UserFavoriteItems/" "$FAKE_STATE/requests.log" | head -n1 | cut -d: -f1)
  [ "$read_at" -lt "$write_at" ]
  grep -q "Writes (2)" out/report.html
  grep -q "2 resets" out/report.html
  containers_gone
}

@test "run.sh: a server that does not come back from a reset fails the run, naming it, and both containers are removed" {
  echo '{"id": "fav-a", "method": "POST", "path": "/UserFavoriteItems/a", "readbacks": [{"id": "list", "path": "/favourites"}]}' > writes.jsonl
  FERROFIN_IMAGE=ferrofin:brittle run parity --requests writes.jsonl
  [ "$status" -eq 1 ]
  [ "$(jq -r .verdict out/results.json)" = "run failed" ]
  grep -q "resetting the servers before .fav-a. failed: " out/report.html
  grep -q "ferrofin: docker could not start it again" out/report.html
  grep -q "ferrofin: fake docker: cannot start" out/report.html   # what docker said, from reset.log
  containers_gone
}

# ── the cap ───────────────────────────────────────────────────────────────────────────────────
@test "run.sh: past the cap the run stops, fails with a named reason, writes a partial report and removes both containers" {
  printf '%s\n' '{"id": "a", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' \
                '{"id": "b", "method": "GET", "path": "/Users/{user}/Items/{movie}"}' > two.jsonl
  start=$SECONDS
  # one read at a time, so the second starts with less than its timeout left (in parallel both finish in time)
  PARITY_CAP_S=20 PARITY_REQUEST_TIMEOUT=10 PARITY_CONCURRENCY=1 FERROFIN_IMAGE=ferrofin:slow run parity --requests two.jsonl
  [ "$status" -eq 1 ]
  [ "$(jq -r .verdict out/results.json)" = "run failed" ]
  grep -q "before every request was sent" out/report.html   # the comparison hit the cap, not the boot
  [ "$(jq -r '.requests | length' out/results.json)" -lt 2 ]   # the request the cap cut short is not among them
  [ $((SECONDS - start)) -lt 45 ]   # the slow server would have held it for 60 s per request
  containers_gone
}

@test "run.sh: a comparison that hangs past the cap is killed by the backstop, and the run fails with a report" {
  PARITY_CAP_S=16 CLEANUP_TIMEOUT_S=2 FAKE_DIFF=hang run parity
  [ "$status" -eq 1 ]
  grep -q "RUN FAILED" out/report.html
  grep -q "was killed" out/report.html
  containers_gone
}

@test "run.sh: a comparison that crashes fails the run (exit 1, not the crash's own code) and the report keeps the message" {
  FAKE_DIFF=crash run parity
  [ "$status" -eq 1 ]
  grep -q "the comparison blew up" out/report.html
  containers_gone
}

@test "run.sh: an unexpected abort exits 1, not the failing command's own status, and still leaves a report" {
  FAKE_JQ_FAIL=3 run parity
  [ "$status" -eq 1 ]
  grep -q "RUN FAILED" out/report.html
  containers_gone
}

# ── teardown ──────────────────────────────────────────────────────────────────────────────────
@test "run.sh: the teardown leaves a process outside the run alone, whatever its command line says" {
  # bash waits on a pipe that never ends. Not sleep: Alpine's coreutils is one program that picks its command by the
  # name it is started under. Not python3: here that is a script (fake_binaries), and a script loses the name.
  setsid bash -c 'exec -a "docker run --name parity-oracle image" bash -c "read -rt 60 <> <(:)"' &
  outsider=$!
  FAKE_JQ_FAIL=3 run parity
  [ "$status" -eq 1 ]
  kill "$outsider"   # still there
  containers_gone
}

@test "run.sh: a termination while a container is still being created leaves no container behind" {
  FAKE_RUN_DELAY=$((READY_TIMEOUT_S - 2)) setsid "$PARITY/run.sh" --testdata td --out out --oracle "$PIN" --ferrofin ferrofin:ok &
  leader=$!
  echo "$leader" > "$TMP/leader"
  for _ in $(seq 1 40); do [ -f "$FAKE_STATE/calls" ] && grep -q '^run ' "$FAKE_STATE/calls" && break; sleep 0.25; done
  grep -q '^run ' "$FAKE_STATE/calls"   # docker run is in flight
  asked=$SECONDS
  kill -TERM -- "-$leader"
  wait "$leader" || true
  [ $((SECONDS - asked)) -lt 5 ]        # the create is stopped, not waited out (it would take 6 s, and end by itself after READY_TIMEOUT_S)
  sleep 9                               # longer than the delay: a leaked create would have registered by now
  [ -f out/report.html ]
  containers_gone
}

@test "run.sh: a hangup (a closed terminal) removes both containers, leaves a failure report and exits 129" {
  PARITY_CAP_S=300 setsid "$PARITY/run.sh" --testdata td --out out --oracle "$PIN" --ferrofin ferrofin:slow &
  leader=$!
  echo "$leader" > "$TMP/leader"
  for _ in $(seq 1 60); do [ -f out/ferrofin/boot.json ] && [ -f out/oracle/boot.json ] && break; sleep 0.5; done
  [ -f out/oracle/boot.json ]
  sleep 1
  kill -HUP -- "-$leader"
  status=0; wait "$leader" || status=$?
  [ "$status" -eq 129 ]
  grep -q "RUN FAILED" out/report.html
  containers_gone
}

@test "run.sh: a termination mid-comparison removes both containers and leaves a failure report" {
  PARITY_CAP_S=300 setsid "$PARITY/run.sh" --testdata td --out out --oracle "$PIN" --ferrofin ferrofin:slow &
  leader=$!
  echo "$leader" > "$TMP/leader"   # teardown stops the group if an assertion below fails first
  for _ in $(seq 1 60); do [ -f out/ferrofin/boot.json ] && [ -f out/oracle/boot.json ] && break; sleep 0.5; done
  [ -f out/oracle/boot.json ]
  sleep 1
  kill -TERM -- "-$leader"   # an asynchronous job ignores SIGINT; a terminal ^C reaches the foreground run the same way
  wait "$leader" || true
  [ -f out/report.html ]
  grep -q "RUN FAILED" out/report.html
  grep -q '^rm -fv parity-oracle' "$FAKE_STATE/calls"
  grep -q '^rm -fv parity-ferrofin' "$FAKE_STATE/calls"
  containers_gone
}

@test "run.sh: a TERM to run.sh alone, not its group, does the same and leaves nothing of the run's own session" {
  PARITY_CAP_S=300 setsid "$PARITY/run.sh" --testdata td --out out --oracle "$PIN" --ferrofin ferrofin:slow &
  leader=$!
  echo "$leader" > "$TMP/leader"
  for _ in $(seq 1 60); do [ -f out/ferrofin/boot.json ] && [ -f out/oracle/boot.json ] && break; sleep 0.5; done
  [ -f out/oracle/boot.json ]
  sleep 1
  worker=$(pgrep -P "$leader")   # the run goes to a worker in a session of its own (gates_supervise)
  [ -n "$worker" ]
  kill -TERM "$leader"
  status=0; wait "$leader" || status=$?
  [ "$status" -eq 143 ]
  grep -q "RUN FAILED" out/report.html
  containers_gone
  [ -z "$(pgrep -s "$worker")" ]
}

# ── two databases ───────────────────────────────────────────────────────────────────────────────
databases() { # databases DATABASE ARGS...: the fake Ferrofin on SQLite against itself on DATABASE
  rm -f td/jellyfin/preparation.json   # no Jellyfin takes part: its preparation is not asked for
  mkdir -p td/jellyfin/config/data
  python3 - "$PARITY" td <<'EOS'
import json, sqlite3, sys
from pathlib import Path
sys.path[:0] = [sys.argv[1], sys.argv[1] + "/tests"]
import test_diff
ids = Path(sys.argv[2], "ids.json")
ids.write_text(json.dumps({**json.loads(ids.read_text()), "pools": {"movies": [f"m{n}" for n in range(500)]}}))
database = Path(sys.argv[2], "jellyfin/config/data/jellyfin.db")
if not database.exists():
    with sqlite3.connect(database) as db:
        test_diff.create_tables(db)
        db.execute('INSERT INTO "Users" VALUES (?)', ("U1",))
EOS
  "$PARITY/run.sh" --testdata td --out out --ferrofin "${FERROFIN_IMAGE:-ferrofin:ok}" --requests "$PARITY/requests/tracer.jsonl" --databases "$@"
}

@test "run.sh --databases: one image, no oracle and no gate run" {
  run databases sqlite --oracle "$PIN"
  [ "$status" -eq 2 ]
  [[ "$output" == *"it takes no --oracle and no --gate"* ]]
  run databases sqlite --gate
  [ "$status" -eq 2 ]
  run databases postgres:missing
  [ "$status" -eq 2 ]
  [[ "$output" == *"image postgres:missing missing"* ]]
  [ ! -e out ]
}

@test "run.sh --databases sqlite: the second server starts from the first one's edited snapshot, and nothing differs" {
  run databases sqlite
  [ "$status" -eq 0 ]
  grep -q "PASS" out/report.html
  [ "$(jq -r '.sides | join(" ")' out/run.json)" = "SQLite SQLite again" ]
  # the edits go to the first server alone; the second one takes them over with the snapshot
  grep -q "^$PARITY_ORACLE_PORT POST /Items/m0$" "$FAKE_STATE/requests.log"
  ! grep -q "^$PARITY_FERROFIN_PORT POST /Items/" "$FAKE_STATE/requests.log" || false
  [ -f out/ferrofin/config/data/jellyfin.db ]
  ! grep -q -e "--name parity-database " -e "FERROFIN_DATABASE" "$FAKE_STATE/calls" || false   # no server of its own
  containers_gone
}

@test "run.sh --databases postgres: the copy fills the database, the second server finds no SQLite file, a reset restores both" {
  run databases postgres:17 --requests "$PARITY/tests/favourite.jsonl"
  [ "$status" -eq 0 ]
  grep -q "^run .*--name parity-database .* postgres:17$" "$FAKE_STATE/calls"
  grep -q "^run .*/oracle/pristine/config:/config .*--name parity-copy ferrofin:ok database copy --to postgres --to-host 172.17.0.9 " "$FAKE_STATE/calls"
  grep -q "^run .*--name parity-ferrofin .*FERROFIN_DATABASE_BACKEND=postgres .*FERROFIN_DATABASE_HOST=172.17.0.9 " "$FAKE_STATE/calls"
  ! grep "^run .*--name parity-oracle " "$FAKE_STATE/calls" | grep -q FERROFIN_DATABASE || false
  [ "$(grep "^run .*--name parity-\(oracle\|ferrofin\) " "$FAKE_STATE/calls" | grep -c "HTTPS_PROXY=http://127.0.0.1:9 ")" = 2 ]   # neither asks the internet
  [ -f out/oracle/config/data/jellyfin.db ]
  [ ! -e out/ferrofin/config/data/jellyfin.db ]
  # the snapshot is taken once, right after the copy, and every write starts from it
  [ "$(grep -A1 "^run .*--name parity-copy " "$FAKE_STATE/calls" | tail -n1)" = "exec parity-database createdb -U postgres -T ferrofin pristine" ]
  [ "$(grep -c "^exec parity-database createdb -U postgres -T ferrofin pristine$" "$FAKE_STATE/calls")" = 1 ]
  [ "$(grep -c "^exec parity-database dropdb -U postgres --force ferrofin$" "$FAKE_STATE/calls")" = 1 ]
  [ "$(grep -c "^exec parity-database createdb -U postgres -T pristine ferrofin$" "$FAKE_STATE/calls")" = 1 ]
  [ -s out/database/server.log ]
  grep -q "^rm -fv parity-database$" "$FAKE_STATE/calls"
  containers_gone
}

@test "run.sh --databases postgres: an answer that only PostgreSQL gives fails the run, and the report names the database" {
  FERROFIN_IMAGE=ferrofin:emptied run databases postgres:17
  [ "$status" -eq 1 ]
  grep -q "PostgreSQL response" out/report.html
  ! grep -q "Jellyfin response" out/report.html || false
}

@test "run.sh --databases postgres: a PostgreSQL that does not start ends the run with its message" {
  run databases postgres:wontstart
  [ "$status" -eq 1 ]
  [[ "$output" == *"database: docker could not start PostgreSQL"* ]]
  ! grep -q "database copy" "$FAKE_STATE/calls" || false
  containers_gone
}

@test "run.sh --databases postgres: a copy that fails ends the run with its message" {
  FAKE_COPY_FAIL="database copy" run databases postgres:17
  [ "$status" -eq 1 ]
  [[ "$output" == *"database copy failed: the copy blew up"* ]]
  containers_gone
}
