#!/usr/bin/env sh
# HA-16/HA-17 guards and autoscaling: the chart renders the gated HA objects and
# refuses unsafe or unsupported combinations. Needs helm; no cluster.
#
#   charts/ferrofin/tests/render.sh
set -eu
chart=$(cd -- "$(dirname -- "$0")/.." && pwd)
fail=0

expect() { # expect <description> <needle> <text>
    case "$3" in
        *"$2"*) ;;
        *) echo "FAIL: $1 (missing: $2)"; fail=1 ;;
    esac
}
refute() { # refute <description> <needle> <text>
    case "$3" in
        *"$2"*) echo "FAIL: $1 (unexpected: $2)"; fail=1 ;;
    esac
}
refuses() { # refuses <description> <expected message> <helm args...>
    description=$1; message=$2; shift 2
    if out=$(helm template t "$chart" "$@" 2>&1); then
        echo "FAIL: $description was rendered"; fail=1
    else
        expect "$description refuses: $message" "$message" "$out"
    fi
}

# A PostgreSQL release with the settings every HA render needs.
render_pg() {
    helm template t "$chart" \
        --set ferrofin.database.backend=postgres \
        --set ferrofin.database.host=db \
        --set ferrofin.database.user=u \
        --set ferrofin.database.name=n \
        "$@"
}
refuses_pg() { # refuses_pg <description> <expected message> <extra helm args...>
    description=$1; message=$2; shift 2
    if out=$(render_pg "$@" 2>&1); then
        echo "FAIL: $description was rendered"; fail=1
    else
        expect "$description refuses: $message" "$message" "$out"
    fi
}
# The HA render is gated until the HA runtime lands.
render_ha() {
    render_pg --set highAvailability.enabled=true "$@"
}
refuses_ha() {
    description=$1; message=$2; shift 2
    if out=$(render_ha "$@" 2>&1); then
        echo "FAIL: $description was rendered"; fail=1
    else
        expect "$description refuses: $message" "$message" "$out"
    fi
}
render_ha_multi() {
    render_ha \
        --set persistence.config.accessMode=ReadWriteMany \
        --set persistence.transcode.enabled=true \
        --set strategy.type=RollingUpdate "$@"
}
refuses_ha_multi() {
    description=$1; message=$2; shift 2
    if out=$(render_ha_multi "$@" 2>&1); then
        echo "FAIL: $description was rendered"; fail=1
    else
        expect "$description refuses: $message" "$message" "$out"
    fi
}

# The chart itself lints cleanly with defaults.
if ! out=$(helm lint --strict "$chart" 2>&1); then
    echo "FAIL: helm lint --strict failed"; echo "$out"; fail=1
fi

# Default: one replica, SQLite, Recreate, no HA or autoscaling objects.
default=$(helm template t "$chart")
expect "default strategy is Recreate" "type: Recreate" "$default"
expect "default grace period" "terminationGracePeriodSeconds: 120" "$default"
expect "default preStop sleeps" "sleep 10" "$default"
expect "readiness drains quickly" "failureThreshold: 2" "$default"
expect "readiness polls every 5 s" "periodSeconds: 5" "$default"
refute "no PDB by default" "kind: PodDisruptionBudget" "$default"
refute "no HPA by default" "kind: HorizontalPodAutoscaler" "$default"
refute "no transcode volume by default" "-transcode" "$default"
refute "no cache dir override by default" "FERROFIN_CACHE_DIR" "$default"

# M2: missing new blocks (helm upgrade --reuse-values from the previous chart).
reuse=$(helm template t "$chart" \
    --set autoscaling=null \
    --set persistence.transcode=null \
    --set podDisruptionBudget=null \
    --set preStop=null \
    --set terminationGracePeriodSeconds=null \
    --set highAvailability=null)
expect "reused values keep Recreate" "type: Recreate" "$reuse"
expect "reused values default the grace period" "terminationGracePeriodSeconds: 120" "$reuse"
refute "reused values render no PDB" "kind: PodDisruptionBudget" "$reuse"
refute "reused values render no HPA" "kind: HorizontalPodAutoscaler" "$reuse"
refute "reused values render no lifecycle" "lifecycle:" "$reuse"

# M1: missing strategy still renders Recreate (no bypass of the SQLite guard).
nullstrategy=$(helm template t "$chart" --set strategy=null)
expect "strategy=null renders Recreate" "type: Recreate" "$nullstrategy"
nullhost=$(helm template t "$chart" --set hostNetwork=true --set strategy=null)
expect "hostNetwork with strategy=null renders Recreate" "type: Recreate" "$nullhost"
expect "hostNetwork with Recreate is allowed" "hostNetwork: true" "$nullhost"

# SQLite guards and strict types.
refuses "two replicas on SQLite" "requires ferrofin.database.backend: postgres" \
    --set replicaCount=2
refuses "RollingUpdate on SQLite" "requires strategy.type: Recreate" \
    --set strategy.type=RollingUpdate
refuses_pg "hostNetwork without Recreate" "hostNetwork: true requires strategy.type: Recreate" \
    --set hostNetwork=true --set strategy.type=RollingUpdate
refuses "non-integer replicaCount" "replicaCount must be an integer" \
    --set-string replicaCount=50%
refuses_pg "two replicas without the HA runtime gate" "require highAvailability.enabled: true" \
    --set replicaCount=2 --set persistence.config.accessMode=ReadWriteMany \
    --set persistence.transcode.enabled=true --set strategy.type=RollingUpdate

# Autoscaling guards.
refuses "autoscaling on SQLite" "autoscaling.enabled requires ferrofin.database.backend: postgres" \
    --set autoscaling.enabled=true
refuses_pg "autoscaling without the HA gate" "autoscaling.enabled requires highAvailability.enabled: true" \
    --set autoscaling.enabled=true
refuses_ha_multi "autoscaling maxReplicas below minReplicas" \
    "maxReplicas must be greater than or equal to autoscaling.minReplicas" \
    --set autoscaling.enabled=true \
    --set autoscaling.minReplicas=3 --set autoscaling.maxReplicas=2
refuses_ha_multi "autoscaling without any metric" "needs at least one metric" \
    --set autoscaling.enabled=true \
    --set autoscaling.targetCPUUtilizationPercentage=null
refuses_ha_multi "autoscaling CPU target without a CPU request" "requires resources.requests.cpu" \
    --set autoscaling.enabled=true
refuses_ha_multi "autoscaling memory target without a memory request" "requires resources.requests.memory" \
    --set autoscaling.enabled=true \
    --set autoscaling.targetCPUUtilizationPercentage=null \
    --set autoscaling.targetMemoryUtilizationPercentage=80 \
    --set resources.requests.cpu=500m
refuses_ha "autoscaling maxReplicas=3 needs the HA volumes" "the shared transcode volume" \
    --set strategy.type=RollingUpdate \
    --set persistence.config.accessMode=ReadWriteMany \
    --set resources.requests.cpu=500m --set autoscaling.enabled=true

# Multiple-replica guards.
refuses_ha "two replicas with Recreate" "multiple replicas require strategy.type: RollingUpdate" \
    --set replicaCount=2
refuses_ha_multi "two replicas with maxUnavailable 1" "maxUnavailable: 0" \
    --set replicaCount=2 --set strategy.rollingUpdate.maxUnavailable=1
refuses_ha_multi "two replicas with a percentage maxUnavailable" "maxUnavailable: 0" \
    --set replicaCount=2 --set-string strategy.rollingUpdate.maxUnavailable=50%
refuses_ha_multi "two replicas with a float maxUnavailable" "maxUnavailable: 0" \
    --set replicaCount=2 --set strategy.rollingUpdate.maxUnavailable=0.5
refuses_ha_multi "two replicas with a string maxUnavailable" "maxUnavailable: 0" \
    --set replicaCount=2 --set-string strategy.rollingUpdate.maxUnavailable=abc
refuses_ha "two replicas on an RWO data volume" "persistence.config.accessMode: ReadWriteMany" \
    --set replicaCount=2 --set strategy.type=RollingUpdate \
    --set persistence.transcode.enabled=true
refuses_ha "two replicas without a transcode volume" "the shared transcode volume" \
    --set replicaCount=2 --set strategy.type=RollingUpdate \
    --set persistence.config.accessMode=ReadWriteMany
refuses_ha "two replicas with an RWO transcode volume" "persistence.transcode.accessMode: ReadWriteMany" \
    --set replicaCount=2 --set strategy.type=RollingUpdate \
    --set persistence.config.accessMode=ReadWriteMany \
    --set persistence.transcode.enabled=true --set persistence.transcode.accessMode=ReadWriteOnce

# Transcode cache dir guards (M5 path cleaning and M3 precedence).
refuses "transcode volume with cache dir outside the mount" "outside that mount" \
    --set persistence.transcode.enabled=true --set ferrofin.config.FERROFIN_CACHE_DIR=/data/cache
refuses "transcode volume with cache dir traversal" "outside that mount" \
    --set persistence.transcode.enabled=true --set ferrofin.config.FERROFIN_CACHE_DIR=/transcode/../data
refuses "transcode volume with cache env outside the mount" "outside that mount" \
    --set persistence.transcode.enabled=true \
    --set-json 'ferrofin.env=[{"name":"FERROFIN_CACHE_DIR","value":"/data/cache"}]'
same=$(helm template t "$chart" \
    --set persistence.transcode.enabled=true \
    --set persistence.transcode.mountPath=/transcode/ \
    --set ferrofin.config.FERROFIN_CACHE_DIR=/transcode/cache)
expect "matching cache dir renders" 'FERROFIN_CACHE_DIR: "/transcode/cache"' "$same"
refute "matching config cache dir is not overridden by env" "- name: FERROFIN_CACHE_DIR" "$same"

# PDB guard on a single replica.
refuses "single-replica PDB with minAvailable" "would block node drains" \
    --set podDisruptionBudget.enabled=true
pdb_one=$(helm template t "$chart" --set podDisruptionBudget.enabled=true \
    --set podDisruptionBudget.maxUnavailable=1)
expect "single-replica PDB with maxUnavailable renders" "maxUnavailable: 1" "$pdb_one"

# Grace period / preStop consistency.
refuses "preStop sleep beyond grace" "must be greater than preStop.sleepSeconds" \
    --set preStop.sleepSeconds=120
no_lifecycle=$(helm template t "$chart" --set preStop.sleepSeconds=0)
refute "preStop 0 omits the lifecycle hook" "lifecycle:" "$no_lifecycle"

# The full HA render: postgres + RWX data volume + shared transcode volume.
ha=$(render_ha_multi --set replicaCount=2)
expect "the PDB is rendered automatically" "kind: PodDisruptionBudget" "$ha"
expect "the PDB keeps one pod" "minAvailable: 1" "$ha"
expect "preferred anti-affinity" "preferredDuringSchedulingIgnoredDuringExecution" "$ha"
expect "no surge, no unavailable" "maxUnavailable: 0" "$ha"
expect "the data volume is RWX" "ReadWriteMany" "$ha"
expect "the transcode PVC is rendered" "t-ferrofin-transcode" "$ha"
expect "the transcode cache is mounted" "mountPath: /transcode" "$ha"
expect "the cache dir points at the transcode mount" "FERROFIN_CACHE_DIR" "$ha"
expect "preStop sleeps" "sleep 10" "$ha"
expect "the grace period" "terminationGracePeriodSeconds: 120" "$ha"
expect "PostgreSQL settings are rendered" "FERROFIN_DATABASE_BACKEND" "$ha"
expect "readiness is the drain-aware probe" "path: /health/ready" "$ha"

# The HPA render: autoscaling/v2, CPU + memory + custom metric + behavior.
hpa=$(render_ha_multi \
    --set autoscaling.enabled=true --set autoscaling.maxReplicas=3 \
    --set resources.requests.cpu=500m --set resources.requests.memory=512Mi \
    --set autoscaling.targetMemoryUtilizationPercentage=80 \
    --set 'autoscaling.customMetrics[0].type=Pods' \
    --set 'autoscaling.customMetrics[0].pods.metric.name=ferrofin_active_transcodes' \
    --set 'autoscaling.customMetrics[0].pods.target.type=AverageValue' \
    --set 'autoscaling.customMetrics[0].pods.target.averageValue=2' \
    --set autoscaling.behavior.scaleDown.stabilizationWindowSeconds=300)
expect "the HPA is autoscaling/v2" "apiVersion: autoscaling/v2" "$hpa"
expect "the HPA targets the Deployment" "kind: Deployment" "$hpa"
expect "the HPA minimum" "minReplicas: 1" "$hpa"
expect "the HPA maximum" "maxReplicas: 3" "$hpa"
expect "CPU target" "averageUtilization: 70" "$hpa"
expect "memory target" "averageUtilization: 80" "$hpa"
expect "custom metric placeholder" "ferrofin_active_transcodes" "$hpa"
expect "HPA behavior" "stabilizationWindowSeconds: 300" "$hpa"
expect "HA PDB with autoscaling" "kind: PodDisruptionBudget" "$hpa"
refute "HPA owns replicas (Deployment omits replicas)" "  replicas:" "$hpa"

# Custom-metrics-only HPA needs no requests or Resource metric.
hpa_custom=$(render_ha_multi \
    --set autoscaling.enabled=true --set autoscaling.maxReplicas=2 \
    --set autoscaling.targetCPUUtilizationPercentage=null \
    --set 'autoscaling.customMetrics[0].type=External' \
    --set 'autoscaling.customMetrics[0].external.metric.name=ferrofin_active_transcodes' \
    --set 'autoscaling.customMetrics[0].external.target.type=AverageValue' \
    --set 'autoscaling.customMetrics[0].external.target.averageValue=2')
expect "custom-only HPA renders" "ferrofin_active_transcodes" "$hpa_custom"
refute "custom-only HPA has no Resource averageUtilization" "averageUtilization:" "$hpa_custom"

if [ "$fail" -ne 0 ]; then exit 1; fi
echo "chart render: all HA and autoscaling checks passed"
