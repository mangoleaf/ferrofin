bats_require_minimum_version 1.5.0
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
  # shellcheck source=gates/k8s-rolling-update/lib.sh
  . "$GATE/lib.sh"
  unset FERROFIN_IMAGE FERROFIN_RWX_STORAGE_CLASS FERROFIN_MEDIA_FILE FERROFIN_ADMIN_PASSWORD
}



# fake_kubectl_run: records calls and emulates only the namespace/secret/apply
# steps a refusal or early-failure run reaches. No cluster is touched.
fake_kubectl_run() {
  cat > "$TMP/bin/kubectl" <<'EOS'
#!/bin/sh
printf '%s\n' "$*" >> "$CALLS"
case " $* " in
  *" get namespace "*)
    [ "${NS_EXISTS:-0}" = 1 ] && exit 0 || exit 1 ;;
  *" create namespace "*)
    [ "${FAIL_CREATE_NS:-0}" = 1 ] && exit 1 || exit 0 ;;
  *" create secret generic "*)
    [ "${FAIL_SECRET:-0}" = 1 ] && exit 1
    exit 0 ;;
  *" apply -f - "*)
    exit 0 ;;
  *" apply -f "*manifests.yaml*)
    exit 1 ;;
  *" delete namespace "*)
    exit 0 ;;
esac
exit 0
EOS
  chmod +x "$TMP/bin/kubectl"
}

gate_env() {
  export FERROFIN_IMAGE=ferrofin:test FERROFIN_RWX_STORAGE_CLASS=rwx
  : > "$TMP/movie.mp4"
  export FERROFIN_MEDIA_FILE="$TMP/movie.mp4" FERROFIN_ADMIN_PASSWORD='p"w\ord'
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


@test "namespace safety: refuses a pre-existing namespace and touches nothing" {
  fake_kubectl_run
  gate_env
  export CALLS="$TMP/calls" NS_EXISTS=1 FERROFIN_NAMESPACE=existing-ns
  run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"already exists"* ]]
  grep -q "get namespace existing-ns" "$CALLS"
  run ! grep -q "create namespace" "$CALLS"
  run ! grep -q "delete namespace" "$CALLS"
  run ! grep -q "apply" "$CALLS"
}

@test "namespace safety: does not delete a namespace it failed to create" {
  fake_kubectl_run
  gate_env
  export CALLS="$TMP/calls" FAIL_CREATE_NS=1 FERROFIN_NAMESPACE=rolling-new
  run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -eq 2 ]
  [[ "$output" == *"could not create namespace"* ]]
  grep -q "create namespace rolling-new" "$CALLS"
  run ! grep -q "delete namespace" "$CALLS"
}

@test "namespace safety: deletes the namespace it created when a later step fails" {
  fake_kubectl_run
  gate_env
  export CALLS="$TMP/calls" FERROFIN_NAMESPACE=rolling-created
  run bash "$GATE/run.sh" --out "$TMP/out"
  [ "$status" -ne 0 ]
  grep -q "create namespace rolling-created" "$CALLS"
  grep -q "delete namespace rolling-created" "$CALLS"
}

@test "secrets: not in kubectl args, files are 0600 and removed, values exact" {
  cat > "$TMP/bin/kubectl" <<'EOS'
#!/bin/sh
printf '%s\n' "$*" >> "$ARGS_FILE"
case " $* " in
  *" create secret generic "*)
    for arg in "$@"; do
      case $arg in
        --from-file=*)
          pair=${arg#--from-file=}
          name=${pair%%=*}
          path=${pair#*=}
          printf '%s=' "$name" >> "$DATA_FILE"
          cat "$path" >> "$DATA_FILE"
          printf ' mode=%s\n' "$(stat -c '%a' "$path")" >> "$DATA_FILE"
          ;;
      esac
    done
    exit 0 ;;
  *" apply -f - "*) exit 0 ;;
esac
exit 0
EOS
  chmod +x "$TMP/bin/kubectl"
  export ARGS_FILE="$TMP/secret-args" DATA_FILE="$TMP/secret-data"
  mkdir -p "$TMP/secrets"
  rolling_apply_secrets test-ns 'db"pass\1' 'admin"u' 'adm"in\pw' "$TMP/secrets"
  [ "$(stat -c '%a' "$TMP/secrets")" = 700 ]
  run ! grep -q 'db"pass' "$ARGS_FILE"
  run ! grep -q 'adm"in' "$ARGS_FILE"
  run cat "$TMP/secret-data"
  [[ "$output" == *'db-password=db"pass\1 mode=600'* ]]
  [[ "$output" == *'admin-password=adm"in\pw mode=600'* ]]
  [ -z "$(ls -A "$TMP/secrets")" ]
}

@test "owner resolution: joins FerrofinInstances.PodName and returns the owner pod" {
  cat > "$TMP/bin/kubectl" <<'EOS'
#!/bin/sh
if [ "$1" = exec ]; then printf 'ferrofin-owner-pod\n'; exit 0; fi
if [ "$1" = get ] && [ "$2" = pod ]; then [ "${FAKE_POD_EXISTS:-0}" = 1 ] && exit 0 || exit 1; fi
exit 0
EOS
  chmod +x "$TMP/bin/kubectl"
  export FAKE_POD_EXISTS=1
  run rolling_resolve_owner_pod test-ns postgres-0
  [ "$status" -eq 0 ]
  [ "$output" = ferrofin-owner-pod ]
  run rolling_owner_sql
  [[ "$output" == *'JOIN "FerrofinInstances"'* ]]
  [[ "$output" == *'i."PodName"'* ]]
}

@test "owner resolution: fails closed on an unmapped owner, no arbitrary pod fallback" {
  cat > "$TMP/bin/kubectl" <<'EOS'
#!/bin/sh
printf '%s\n' "$*" >> "$CALLS"
if [ "$1" = exec ]; then exit 0; fi
if [ "$1" = get ] && [ "$2" = pod ]; then exit 0; fi
exit 0
EOS
  chmod +x "$TMP/bin/kubectl"
  export CALLS="$TMP/calls"
  run rolling_resolve_owner_pod test-ns postgres-0
  [ "$status" -eq 1 ]
  [[ "$output" == *"could not resolve the running transcode owner pod"* ]]
  run ! grep -q "get pod" "$CALLS"
}

@test "owner resolution: fails closed when the resolved owner pod does not exist" {
  cat > "$TMP/bin/kubectl" <<'EOS'
#!/bin/sh
printf '%s\n' "$*" >> "$CALLS"
if [ "$1" = exec ]; then printf 'missing-pod\n'; exit 0; fi
if [ "$1" = get ] && [ "$2" = pod ]; then exit 1; fi
exit 0
EOS
  chmod +x "$TMP/bin/kubectl"
  export CALLS="$TMP/calls"
  run rolling_resolve_owner_pod test-ns postgres-0
  [ "$status" -eq 1 ]
  [[ "$output" == *"resolved owner pod 'missing-pod' does not exist"* ]]
  run ! grep -q -- "-l app=ferrofin" "$CALLS"
}
