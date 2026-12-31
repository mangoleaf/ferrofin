# shellcheck shell=bash
# Shared helpers for gates/k8s-rolling-update/run.sh. Sourced, never executed;
# the bats tests drive these functions with a fake kubectl.

# rolling_require_new_namespace <namespace>: refuse an existing namespace. The
# gate creates its namespace explicitly and deletes only what it created; an
# existing namespace may hold unrelated workloads.
rolling_require_new_namespace() {
  local ns=$1
  if kubectl get namespace "$ns" >/dev/null 2>&1; then
    echo "k8s-rolling-update: namespace $ns already exists; refusing to reuse a namespace this gate deletes on exit" >&2
    return 1
  fi
}

# rolling_apply_secrets <namespace> <db-password> <admin-user> <admin-password> <dir>:
# creates the namespace Secret from 0600 files in a private directory and
# removes those files afterwards. Secrets never enter the run output directory,
# never appear in kubectl arguments, and are not interpreted as YAML.
rolling_apply_secrets() {
  local ns=$1 db_password=$2 admin_user=$3 admin_password=$4 dir=$5
  mkdir -p "$dir" || return 1
  chmod 700 "$dir" || return 1
  (
    umask 077
    printf '%s' "$db_password" > "$dir/db-password" && \
      printf '%s' "$admin_user" > "$dir/admin-user" && \
      printf '%s' "$admin_password" > "$dir/admin-password"
  ) || { rm -f -- "$dir/db-password" "$dir/admin-user" "$dir/admin-password"; return 1; }
  chmod 600 "$dir/db-password" "$dir/admin-user" "$dir/admin-password" || {
    rm -f -- "$dir/db-password" "$dir/admin-user" "$dir/admin-password"
    return 1
  }
  local rc=0
  kubectl create secret generic ferrofin-secrets -n "$ns" \
    --from-file=db-password="$dir/db-password" \
    --from-file=admin-user="$dir/admin-user" \
    --from-file=admin-password="$dir/admin-password" \
    --dry-run=client -o yaml | kubectl apply -f - >/dev/null || rc=$?
  rm -f -- "$dir/db-password" "$dir/admin-user" "$dir/admin-password"
  return "$rc"
}

# The SQL that maps a running transcode's OwnerInstanceId (a random per-process
# UUID) to the Kubernetes pod name recorded in FerrofinInstances.PodName. No
# fallback exists: an unmapped owner must fail the gate, never delete an
# arbitrary pod.
rolling_owner_sql() {
  cat <<'SQL'
SELECT i."PodName"
  FROM "FerrofinTranscodeJobs" j
  JOIN "FerrofinInstances" i ON i."Id" = j."OwnerInstanceId"
 WHERE j."State" IN ('starting', 'running')
   AND j."OwnerInstanceId" IS NOT NULL
   AND i."PodName" IS NOT NULL
   AND i."PodName" <> ''
 ORDER BY j."UpdatedAtMs" DESC
 LIMIT 1
SQL
}

# rolling_resolve_owner_pod <namespace> [postgres-pod]: prints the pod that owns
# the running transcode, or returns 1 with a reason when it cannot be resolved
# or the pod does not exist. Never deletes or falls back to another pod.
rolling_resolve_owner_pod() {
  local ns=$1 db_pod=${2:-postgres-0} owner
  owner=$(kubectl exec -n "$ns" "$db_pod" -- psql -U postgres -d ferrofin -tAc "$(rolling_owner_sql)" 2>/dev/null | tr -d '[:space:]' || true)
  if [ -z "$owner" ]; then
    echo "k8s-rolling-update: could not resolve the running transcode owner pod from FerrofinTranscodeJobs/FerrofinInstances" >&2
    return 1
  fi
  if ! kubectl get pod -n "$ns" "$owner" >/dev/null 2>&1; then
    echo "k8s-rolling-update: resolved owner pod '$owner' does not exist in namespace $ns" >&2
    return 1
  fi
  printf '%s\n' "$owner"
}
