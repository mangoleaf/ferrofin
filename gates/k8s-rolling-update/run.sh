#!/usr/bin/env bash
# gates/k8s-rolling-update/run.sh [--out DIR]
#
# Nightly/manual HA-12 gate: a rolling update and an owner-pod deletion must not
# cut an active HLS playback. It deploys two Ferrofin replicas on one PostgreSQL
# with RWX config/transcode/media volumes into the current Kubernetes cluster
# (a kind cluster with an RWX provisioner is the documented setup), bootstraps
# one movie, starts hls_client.py polling the variant playlist and fetching every
# new segment, then runs `kubectl rollout restart`, waits for completion, finds
# the running transcode's owner pod in FerrofinTranscodeJobs and deletes it, and
# lets the client prove the segment numbers are strictly contiguous (no gap, no
# duplicate).
#
# Required environment:
#   FERROFIN_IMAGE             Ferrofin image built from this commit
#   FERROFIN_RWX_STORAGE_CLASS StorageClass that really provides ReadWriteMany
#   FERROFIN_MEDIA_FILE        local path to a short H.264/AAC video (at least 30 s)
#   FERROFIN_ADMIN_PASSWORD    password for the throwaway admin user
# Optional: FERROFIN_ADMIN_USER (default rolling-admin), FERROFIN_NAMESPACE
# (default rolling-$RUN_ID; must not exist, this gate creates and deletes it),
# FERROFIN_PG_IMAGE (postgres:17-alpine),
# FERROFIN_PREP_IMAGE (alpine:3.20), ROLLING_CLIENT_SECONDS (240),
# ROLLING_TIMEOUT_S (300), KEEP_NAMESPACE=1 to keep the namespace for debugging.
# Writes OUT/report.md and OUT/report.json (plus client log/summary; never a
# password or access token: credentials live in a private 0700 temp directory
# and the Secret is created from 0600 files).
# Exit: 0 contiguous playback across both disruptions, 1 invariant failed, 2 refused.
set -euo pipefail
CALLER=$PWD
SELF=$(cd "$(dirname "$0")" && pwd)/${0##*/}
cd "$(dirname "$0")/../.." || exit 2
# shellcheck source=gates/lib.sh
. gates/lib.sh
# shellcheck source=gates/k8s-rolling-update/lib.sh
. gates/k8s-rolling-update/lib.sh
gates_supervise "$CALLER" "$0" "$@"

usage() { awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$SELF"; }
die() { echo "k8s-rolling-update: $*" >&2; exit 2; }
HERE=gates/k8s-rolling-update
OUT=
while [ $# -gt 0 ]; do
  case $1 in
    --out) [ $# -ge 2 ] || die "--out needs a value"; OUT=$2; shift 2;;
    -h|--help) usage; exit 0;;
    *) die "unknown argument $1";;
  esac
done
for tool in kubectl python3 curl; do command -v "$tool" >/dev/null || die "$tool not installed"; done
IMAGE=${FERROFIN_IMAGE:-}
SC=${FERROFIN_RWX_STORAGE_CLASS:-}
MEDIA=${FERROFIN_MEDIA_FILE:-}
ADMIN_USER=${FERROFIN_ADMIN_USER:-rolling-admin}
ADMIN_PASSWORD=${FERROFIN_ADMIN_PASSWORD:-}
[ -n "$IMAGE" ] || die "set FERROFIN_IMAGE to the Ferrofin image built from this commit"
[ -n "$SC" ] || die "set FERROFIN_RWX_STORAGE_CLASS to a StorageClass that provides ReadWriteMany"
[ -n "$MEDIA" ] && [ -f "$MEDIA" ] || die "set FERROFIN_MEDIA_FILE to a local H.264/AAC video file"
[ -n "$ADMIN_PASSWORD" ] || die "set FERROFIN_ADMIN_PASSWORD"
PG_IMAGE=${FERROFIN_PG_IMAGE:-postgres:17-alpine}
PREP_IMAGE=${FERROFIN_PREP_IMAGE:-alpine:3.20}
CLIENT_SECONDS=${ROLLING_CLIENT_SECONDS:-240}
K8S_TIMEOUT_S=${ROLLING_TIMEOUT_S:-300}
[[ "$CLIENT_SECONDS" =~ ^[1-9][0-9]*$ ]] || die "ROLLING_CLIENT_SECONDS must be a positive integer"
[[ "$K8S_TIMEOUT_S" =~ ^[1-9][0-9]*$ ]] || die "ROLLING_TIMEOUT_S must be a positive integer"
kubectl version --request-timeout=10s >/dev/null 2>&1 || die "kubectl cannot reach a cluster"
RUN_ID=$(date +%Y%m%d-%H%M%S)-$$
NS=${FERROFIN_NAMESPACE:-rolling-$RUN_ID}
if [ -z "$OUT" ]; then
  RUNS=$(gates_dir k8s-rolling-update runs) || exit 2
  OUT=$RUNS/rolling-$RUN_ID
fi
[ ! -e "$OUT" ] || die "$OUT exists: a run directory is never reused"
mkdir -p "$OUT" || die "cannot create $OUT"
chmod 700 "$OUT" || die "cannot restrict $OUT"
umask 077
STARTED=$(date -Iseconds)
PG_PASSWORD=$(head -c 24 /dev/urandom | base64 | tr -dc 'A-Za-z0-9')
PF_PID=
CLIENT_PID=
CREATED_NS=0
SECRETS=

# shellcheck disable=SC2317,SC2329  # invoked by the EXIT trap
cleanup() {
  local rc=$?
  trap '' INT TERM HUP
  gates_ack
  if [ -n "$CLIENT_PID" ]; then kill -TERM "$CLIENT_PID" 2>/dev/null || true; wait "$CLIENT_PID" 2>/dev/null || true; fi
  if [ -n "$PF_PID" ]; then kill "$PF_PID" 2>/dev/null || true; wait "$PF_PID" 2>/dev/null || true; fi
  if [ "${KEEP_NAMESPACE:-0}" != 1 ] && [ "$CREATED_NS" = 1 ]; then
    kubectl delete namespace "$NS" --wait=false >/dev/null 2>&1 || true
  fi
  if [ -n "${SECRETS:-}" ]; then rm -rf -- "$SECRETS" 2>/dev/null || true; fi
  exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

rolling_require_new_namespace "$NS" || exit 2
SECRETS=$(umask 077; mktemp -d "${TMPDIR:-/tmp}/ferrofin-rolling-secrets.XXXXXX") ||
  die "cannot create a private directory for credentials"
chmod 700 "$SECRETS" || die "cannot restrict $SECRETS"
kubectl create namespace "$NS" >/dev/null || die "could not create namespace $NS"
CREATED_NS=1
kubectl label namespace "$NS" ferrofin-gate=rolling-update >/dev/null 2>&1 || true
rolling_apply_secrets "$NS" "$PG_PASSWORD" "$ADMIN_USER" "$ADMIN_PASSWORD" "$SECRETS" ||
  die "could not create the namespace Secret"

cat > "$OUT/manifests.yaml" <<YAML
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: ferrofin-config
  namespace: $NS
spec:
  accessModes: [ReadWriteMany]
  storageClassName: $SC
  resources:
    requests:
      storage: 1Gi
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: ferrofin-transcode
  namespace: $NS
spec:
  accessModes: [ReadWriteMany]
  storageClassName: $SC
  resources:
    requests:
      storage: 20Gi
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: ferrofin-media
  namespace: $NS
spec:
  accessModes: [ReadWriteMany]
  storageClassName: $SC
  resources:
    requests:
      storage: 1Gi
---
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: postgres-data
  namespace: $NS
spec:
  accessModes: [ReadWriteOnce]
  resources:
    requests:
      storage: 2Gi
---
apiVersion: v1
kind: Service
metadata:
  name: postgres
  namespace: $NS
spec:
  selector:
    app: postgres
  ports:
    - port: 5432
      targetPort: 5432
---
apiVersion: apps/v1
kind: StatefulSet
metadata:
  name: postgres
  namespace: $NS
spec:
  serviceName: postgres
  replicas: 1
  selector:
    matchLabels:
      app: postgres
  template:
    metadata:
      labels:
        app: postgres
    spec:
      containers:
        - name: postgres
          image: $PG_IMAGE
          env:
            - name: POSTGRES_USER
              value: postgres
            - name: POSTGRES_DB
              value: ferrofin
            - name: POSTGRES_PASSWORD
              valueFrom:
                secretKeyRef:
                  name: ferrofin-secrets
                  key: db-password
          ports:
            - containerPort: 5432
          readinessProbe:
            exec:
              command: [pg_isready, -U, postgres]
            periodSeconds: 2
          volumeMounts:
            - name: data
              mountPath: /var/lib/postgresql/data
      volumes:
        - name: data
          persistentVolumeClaim:
            claimName: postgres-data
---
apiVersion: v1
kind: Service
metadata:
  name: ferrofin
  namespace: $NS
spec:
  selector:
    app: ferrofin
  ports:
    - port: 8096
      targetPort: 8096
---
apiVersion: apps/v1
kind: Deployment
metadata:
  name: ferrofin
  namespace: $NS
spec:
  replicas: 2
  strategy:
    type: RollingUpdate
    rollingUpdate:
      maxUnavailable: 0
      maxSurge: 1
  selector:
    matchLabels:
      app: ferrofin
  template:
    metadata:
      labels:
        app: ferrofin
    spec:
      terminationGracePeriodSeconds: 120
      containers:
        - name: ferrofin
          image: $IMAGE
          ports:
            - name: http
              containerPort: 8096
          env:
            - name: FERROFIN_DATA_DIR
              value: /config
            - name: FERROFIN_CACHE_DIR
              value: /transcode
            - name: FERROFIN_DATABASE_BACKEND
              value: postgres
            - name: FERROFIN_DATABASE_HOST
              value: postgres
            - name: FERROFIN_DATABASE_PORT
              value: "5432"
            - name: FERROFIN_DATABASE_USER
              value: postgres
            - name: FERROFIN_DATABASE_NAME
              value: ferrofin
            - name: FERROFIN_DATABASE_PASSWORD
              valueFrom:
                secretKeyRef:
                  name: ferrofin-secrets
                  key: db-password
            - name: FERROFIN_ADMIN_USER
              valueFrom:
                secretKeyRef:
                  name: ferrofin-secrets
                  key: admin-user
            - name: FERROFIN_ADMIN_PASSWORD
              valueFrom:
                secretKeyRef:
                  name: ferrofin-secrets
                  key: admin-password
            - name: FERROFIN_ENABLE_METRICS
              value: "true"
          readinessProbe:
            httpGet:
              path: /health/ready
              port: http
            periodSeconds: 2
          livenessProbe:
            httpGet:
              path: /health/live
              port: http
            periodSeconds: 10
          volumeMounts:
            - name: config
              mountPath: /config
            - name: transcode
              mountPath: /transcode
            - name: media
              mountPath: /media
      volumes:
        - name: config
          persistentVolumeClaim:
            claimName: ferrofin-config
        - name: transcode
          persistentVolumeClaim:
            claimName: ferrofin-transcode
        - name: media
          persistentVolumeClaim:
            claimName: ferrofin-media
YAML

echo "k8s-rolling-update: deploying into namespace $NS"
kubectl apply -f "$OUT/manifests.yaml" > "$OUT/apply.log"
kubectl wait --for=condition=Ready "pod/postgres-0" -n "$NS" --timeout="${K8S_TIMEOUT_S}s" >/dev/null ||
  die "PostgreSQL did not become ready"

# Copy the media file into the shared media PVC with a short-lived pod.
cat > "$OUT/prepare.yaml" <<YAML
apiVersion: v1
kind: Pod
metadata:
  name: prepare-media
  namespace: $NS
spec:
  restartPolicy: Never
  containers:
    - name: prepare
      image: $PREP_IMAGE
      command: ["sh", "-c", "mkdir -p /media/movies && sleep 3600"]
      volumeMounts:
        - name: media
          mountPath: /media
  volumes:
    - name: media
      persistentVolumeClaim:
        claimName: ferrofin-media
YAML
kubectl apply -f "$OUT/prepare.yaml" >/dev/null
kubectl wait --for=condition=Ready "pod/prepare-media" -n "$NS" --timeout="${K8S_TIMEOUT_S}s" >/dev/null ||
  die "media preparation pod did not start"
kubectl cp "$MEDIA" "$NS/prepare-media:/media/movies/movie.mp4" >/dev/null ||
  die "could not copy $MEDIA into the media PVC"
kubectl delete pod prepare-media -n "$NS" --wait=true >/dev/null

kubectl rollout status deployment/ferrofin -n "$NS" --timeout="${K8S_TIMEOUT_S}s" > "$OUT/rollout-initial.log" ||
  die "Ferrofin replicas did not become ready (see $OUT/rollout-initial.log)"
LOCAL_PORT=${ROLLING_LOCAL_PORT:-18096}
kubectl port-forward -n "$NS" svc/ferrofin "$LOCAL_PORT:8096" > "$OUT/port-forward.log" 2>&1 &
PF_PID=$!
BASE="http://127.0.0.1:$LOCAL_PORT"
for _ in $(seq 1 60); do
  if curl -sf --max-time 2 "$BASE/health/ready" >/dev/null; then break; fi
  sleep 1
done
curl -sf --max-time 5 "$BASE/health/ready" >/dev/null || die "port-forward to ferrofin is not ready"

IDS="$SECRETS/ids.json"
python3 "$HERE/bootstrap.py" "$BASE" "$ADMIN_USER" "$ADMIN_PASSWORD" /media/movies "$IDS" > "$OUT/bootstrap.log" 2>&1 ||
  die "could not create the library and movie (see $OUT/bootstrap.log)"
TOKEN=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["token"])' "$IDS")
ITEM=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["stream"])' "$IDS")
rm -f -- "$IDS"
FERROFIN_TOKEN=$TOKEN python3 "$HERE/hls_client.py" "$BASE" - "$ITEM" "$OUT/client.jsonl" "$OUT/summary.json" "$CLIENT_SECONDS" > "$OUT/client.log" 2>&1 &
CLIENT_PID=$!
unset TOKEN FERROFIN_TOKEN

count_segments() { [ -f "$OUT/client.jsonl" ] && wc -l < "$OUT/client.jsonl" | tr -d ' ' || echo 0; }
wait_for_segments() { # target timeout
  local target=$1 deadline=$((SECONDS + $2)) count
  while (( SECONDS < deadline )); do
    count=$(count_segments)
    (( count >= target )) && return 0
    kill -0 "$CLIENT_PID" 2>/dev/null || return 1
    sleep 1
  done
  return 1
}
wait_for_segments 2 "$K8S_TIMEOUT_S" || die "client produced fewer than 2 segments before the rollout (see $OUT/client.log)"
BEFORE_ROLLOUT=$(count_segments)

echo "k8s-rolling-update: rollout restart at segment $BEFORE_ROLLOUT"
kubectl rollout restart deployment/ferrofin -n "$NS" >> "$OUT/rollout-restart.log" 2>&1
kubectl rollout status deployment/ferrofin -n "$NS" --timeout="${K8S_TIMEOUT_S}s" >> "$OUT/rollout-restart.log" 2>&1 ||
  die "rollout restart did not complete"
wait_for_segments $((BEFORE_ROLLOUT + 3)) "$K8S_TIMEOUT_S" ||
  die "client did not observe 3 more segments after the rollout"
BEFORE_DELETE=$(count_segments)

echo "k8s-rolling-update: deleting the transcode owner pod at segment $BEFORE_DELETE"
if ! TARGET_POD=$(rolling_resolve_owner_pod "$NS" postgres-0); then
  echo "k8s-rolling-update: owner pod could not be resolved; failing the gate" >&2
  kill -TERM "$CLIENT_PID" 2>/dev/null || true
  exit 1
fi
echo "$TARGET_POD" > "$OUT/deleted-pod.txt"
kubectl delete pod -n "$NS" "$TARGET_POD" --wait=false >> "$OUT/owner-delete.log" 2>&1
wait_for_segments $((BEFORE_DELETE + 3)) "$K8S_TIMEOUT_S" ||
  die "client did not observe 3 more segments after deleting the owner pod"
kubectl rollout status deployment/ferrofin -n "$NS" --timeout="${K8S_TIMEOUT_S}s" >> "$OUT/owner-delete.log" 2>&1 || true

if kill -0 "$CLIENT_PID" 2>/dev/null; then kill -TERM "$CLIENT_PID" 2>/dev/null || true; fi
CLIENT_RC=0
wait "$CLIENT_PID" || CLIENT_RC=$?
CLIENT_PID=
[ -s "$OUT/summary.json" ] || die "client wrote no summary (see $OUT/client.log)"

python3 - "$OUT/summary.json" "$OUT/report.json" "$OUT/report.md" "$NS" "$TARGET_POD" "$STARTED" <<'PY'
import datetime, json, sys
summary_path, json_path, md_path, namespace, deleted, started = sys.argv[1:7]
with open(summary_path, encoding="utf-8") as handle:
    summary = json.load(handle)
obs = summary.get("segments_observed", 0)
problems = summary.get("problems", [])
verdict = summary.get("verdict", "failed")
report = {
    "schema": 1,
    "gate": "k8s-rolling-update",
    "verdict": verdict,
    "counts": {"segments": obs, "problems": len(problems)},
    "namespace": namespace,
    "deleted_pod": deleted,
    "started": started,
    "ended": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    "detail": summary,
}
with open(json_path, "w", encoding="utf-8") as handle:
    json.dump(report, handle, indent=2)
    handle.write("\n")
lines = [
    "# Rolling update gate (HA-12)",
    "",
    f"- verdict: **{verdict}**",
    f"- segments observed: {obs} (first {summary.get('first_segment')}, last {summary.get('last_segment')})",
    f"- namespace: {namespace}; owner pod deleted: {deleted}",
    "",
]
if problems:
    lines.append("## Problems")
    lines.append("")
    lines.extend(f"- {problem}" for problem in problems)
else:
    lines.append("Strictly contiguous segment numbering across the rollout restart and owner pod deletion.")
lines.append("")
with open(md_path, "w", encoding="utf-8") as handle:
    handle.write("\n".join(lines))
PY
if [ "$CLIENT_RC" != 0 ]; then exit 1; fi
VERDICT=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["verdict"])' "$OUT/report.json")
[ "$VERDICT" = passed ] || exit 1
exit 0
