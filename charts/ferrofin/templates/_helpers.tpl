{{/* Chart name, overridable. */}}
{{- define "ferrofin.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/* Fully-qualified app name. */}}
{{- define "ferrofin.fullname" -}}
{{- if .Values.fullnameOverride -}}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- $name := default .Chart.Name .Values.nameOverride -}}
{{- if contains $name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "ferrofin.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "ferrofin.labels" -}}
helm.sh/chart: {{ include "ferrofin.chart" . }}
{{ include "ferrofin.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{- define "ferrofin.selectorLabels" -}}
app.kubernetes.io/name: {{ include "ferrofin.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/* Name of the service account to use. */}}
{{- define "ferrofin.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "ferrofin.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/*
The PostgreSQL settings (`ferrofin.database`), as env, volumeMounts and volumes. All three are
empty on SQLite, and a PostgreSQL setting there (but for `port` and the two `key` names, which have
defaults) fails the render, as it stops Ferrofin's start. The block is missing altogether in an
upgrade with --reuse-values from a chart that did not have it.
*/}}
{{- define "ferrofin.databaseEnv" -}}
{{- $db := .Values.ferrofin.database | default (dict "backend" "sqlite") -}}
{{- if eq $db.backend "postgres" -}}
{{- /* The port is always set: a Service named `ferrofin-database` puts a URL in its variable. */ -}}
- name: FERROFIN_DATABASE_BACKEND
  value: postgres
- name: FERROFIN_DATABASE_HOST
  value: {{ required "ferrofin.database.host is required with backend: postgres" $db.host | quote }}
- name: FERROFIN_DATABASE_PORT
  value: {{ $db.port | default 5432 | quote }}
- name: FERROFIN_DATABASE_USER
  value: {{ required "ferrofin.database.user is required with backend: postgres" $db.user | quote }}
- name: FERROFIN_DATABASE_NAME
  value: {{ required "ferrofin.database.name is required with backend: postgres" $db.name | quote }}
{{- if ($db.passwordSecret).name }}
- name: FERROFIN_DATABASE_PASSWORD_FILE
  value: /etc/ferrofin/database/password
{{- end }}
{{- with $db.sslMode }}
- name: FERROFIN_DATABASE_SSL_MODE
  value: {{ . | quote }}
{{- end }}
{{- if or ($db.sslRootCert).configMap ($db.sslRootCert).secret }}
- name: FERROFIN_DATABASE_SSL_ROOT_CERT
  value: /etc/ferrofin/database-ca/ca.crt
{{- end }}
{{- else if ne $db.backend "sqlite" -}}
{{- fail "ferrofin.database.backend must be sqlite or postgres" -}}
{{- else if or $db.host $db.user $db.name ($db.passwordSecret).name $db.sslMode ($db.sslRootCert).configMap ($db.sslRootCert).secret -}}
{{- fail "ferrofin.database has PostgreSQL settings while its backend is sqlite: set backend: postgres, or remove them" -}}
{{- end -}}
{{- end -}}

{{- define "ferrofin.databaseVolumeMounts" -}}
{{- $db := .Values.ferrofin.database | default (dict "backend" "sqlite") -}}
{{- if eq $db.backend "postgres" -}}
{{- if ($db.passwordSecret).name -}}
- name: database-password
  mountPath: /etc/ferrofin/database
  readOnly: true
{{ end -}}
{{- if or ($db.sslRootCert).configMap ($db.sslRootCert).secret -}}
- name: database-ca
  mountPath: /etc/ferrofin/database-ca
  readOnly: true
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "ferrofin.databaseVolumes" -}}
{{- $db := .Values.ferrofin.database | default (dict "backend" "sqlite") -}}
{{- if eq $db.backend "postgres" -}}
{{- with $db.passwordSecret -}}
{{- if .name -}}
- name: database-password
  secret:
    secretName: {{ .name | quote }}
    items:
      - key: {{ .key | default "password" | quote }}
        path: password
{{ end -}}
{{- end -}}
{{- with $db.sslRootCert -}}
{{- if and .configMap .secret -}}
{{- fail "ferrofin.database.sslRootCert: set configMap or secret, not both" -}}
{{- end -}}
{{- if .secret -}}
- name: database-ca
  secret:
    secretName: {{ .secret | quote }}
    items:
      - key: {{ .key | default "ca.crt" | quote }}
        path: ca.crt
{{- else if .configMap -}}
- name: database-ca
  configMap:
    name: {{ .configMap | quote }}
    items:
      - key: {{ .key | default "ca.crt" | quote }}
        path: ca.crt
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
The database backend the app runs on: `sqlite` (single process) or `postgres`.
*/}}
{{- define "ferrofin.databaseBackend" -}}
{{- $db := .Values.ferrofin.database | default (dict "backend" "sqlite") -}}
{{- $db.backend -}}
{{- end -}}

{{/*
The effective Deployment update strategy: the configured type, or Recreate when
the strategy block is absent or has no type (--reuse-values from an older chart).
*/}}
{{- define "ferrofin.strategyType" -}}
{{- $strategy := .Values.strategy | default (dict) -}}
{{- $strategy.type | default "Recreate" -}}
{{- end -}}

{{/*
A strict integer: accepts YAML/--set numbers (int, int64, whole float64) and fails
on strings, percentages, floats with a fraction or missing values.
*/}}
{{- define "ferrofin.requireInteger" -}}
{{- $name := .name -}}
{{- $value := .value -}}
{{- if not (or (kindIs "int" $value) (kindIs "int64" $value) (kindIs "float64" $value)) -}}
{{- fail (printf "%s must be an integer, not %s" $name (kindOf $value)) -}}
{{- end -}}
{{- $n := int64 $value -}}
{{- if kindIs "float64" $value -}}
{{- if ne $value (float64 $n) -}}
{{- fail (printf "%s must be an integer, not %s" $name (toString $value)) -}}
{{- end -}}
{{- end -}}
{{- $n -}}
{{- end -}}

{{/*
The highest replica count the release can reach: the HPA's maxReplicas when
autoscaling is on, otherwise replicaCount. Guards use this so maxReplicas > 1
gets the same HA requirements as replicaCount > 1. Safe with missing blocks.
*/}}
{{- define "ferrofin.effectiveReplicas" -}}
{{- $autoscaling := .Values.autoscaling | default (dict) -}}
{{- if $autoscaling.enabled -}}
{{- int (default 0 $autoscaling.maxReplicas) -}}
{{- else -}}
{{- int (default 0 .Values.replicaCount) -}}
{{- end -}}
{{- end -}}

{{/*
Fails the render for a combination that cannot work. Called from the Deployment
(and the other templates that depend on a valid HA configuration).

Multi-replica PostgreSQL HA needs the HA runtime, which is not part of this
release: the chart carries the guards, probes and manifests from the HA design
but gates multi-replica and HPA behind highAvailability.enabled so nobody turns
it on blindly.
*/}}
{{- define "ferrofin.validate" -}}
{{- $db := include "ferrofin.databaseBackend" . -}}
{{- if and (ne $db "sqlite") (ne $db "postgres") -}}
{{- fail (printf "ferrofin.database.backend must be sqlite or postgres, not %q" $db) -}}
{{- end -}}
{{- $replicaCount := include "ferrofin.requireInteger" (dict "name" "replicaCount" "value" .Values.replicaCount) | int64 -}}
{{- if lt $replicaCount 0 -}}
{{- fail "replicaCount must be 0 or more" -}}
{{- end -}}
{{- $strategy := .Values.strategy | default (dict) -}}
{{- $strategyType := include "ferrofin.strategyType" . -}}
{{- if and (ne $strategyType "Recreate") (ne $strategyType "RollingUpdate") -}}
{{- fail (printf "strategy.type must be Recreate or RollingUpdate, not %q" $strategyType) -}}
{{- end -}}
{{- $ha := .Values.highAvailability | default (dict) -}}
{{- $haEnabled := $ha.enabled | default false -}}
{{- $autoscaling := .Values.autoscaling | default (dict) -}}
{{- $resources := .Values.resources | default (dict) -}}
{{- $requests := $resources.requests | default (dict) -}}
{{- if $autoscaling.enabled -}}
{{- if ne $db "postgres" -}}
{{- fail "autoscaling.enabled requires ferrofin.database.backend: postgres: SQLite is single-process and must never be scaled or run alongside another writer; leave autoscaling disabled for SQLite" -}}
{{- end -}}
{{- if not $haEnabled -}}
{{- fail "autoscaling.enabled requires highAvailability.enabled: true: multi-replica runtime HA (shared sessions, leases and transcode ownership) is not part of this Ferrofin release; leave autoscaling disabled unless you run an HA-capable build" -}}
{{- end -}}
{{- $min := include "ferrofin.requireInteger" (dict "name" "autoscaling.minReplicas" "value" $autoscaling.minReplicas) | int64 -}}
{{- $max := include "ferrofin.requireInteger" (dict "name" "autoscaling.maxReplicas" "value" $autoscaling.maxReplicas) | int64 -}}
{{- if lt $min 1 -}}
{{- fail "autoscaling.minReplicas must be at least 1" -}}
{{- end -}}
{{- if lt $max $min -}}
{{- fail "autoscaling.maxReplicas must be greater than or equal to autoscaling.minReplicas" -}}
{{- end -}}
{{- $cpu := $autoscaling.targetCPUUtilizationPercentage -}}
{{- $mem := $autoscaling.targetMemoryUtilizationPercentage -}}
{{- $custom := $autoscaling.customMetrics | default (list) -}}
{{- if and (kindIs "invalid" $cpu) (kindIs "invalid" $mem) (eq (len $custom) 0) -}}
{{- fail "autoscaling.enabled needs at least one metric: targetCPUUtilizationPercentage, targetMemoryUtilizationPercentage or customMetrics" -}}
{{- end -}}
{{- if not (kindIs "invalid" $cpu) -}}
{{- $cpuInt := include "ferrofin.requireInteger" (dict "name" "autoscaling.targetCPUUtilizationPercentage" "value" $cpu) | int64 -}}
{{- if or (lt $cpuInt 1) (gt $cpuInt 100) -}}
{{- fail "autoscaling.targetCPUUtilizationPercentage must be between 1 and 100" -}}
{{- end -}}
{{- if not (and (hasKey $requests "cpu") (not (kindIs "invalid" (index $requests "cpu"))) (ne (toString (index $requests "cpu")) "")) -}}
{{- fail "autoscaling.targetCPUUtilizationPercentage requires resources.requests.cpu: HPA utilization targets compare against the container's request" -}}
{{- end -}}
{{- end -}}
{{- if not (kindIs "invalid" $mem) -}}
{{- $memInt := include "ferrofin.requireInteger" (dict "name" "autoscaling.targetMemoryUtilizationPercentage" "value" $mem) | int64 -}}
{{- if or (lt $memInt 1) (gt $memInt 100) -}}
{{- fail "autoscaling.targetMemoryUtilizationPercentage must be between 1 and 100" -}}
{{- end -}}
{{- if not (and (hasKey $requests "memory") (not (kindIs "invalid" (index $requests "memory"))) (ne (toString (index $requests "memory")) "")) -}}
{{- fail "autoscaling.targetMemoryUtilizationPercentage requires resources.requests.memory: HPA utilization targets compare against the container's request" -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- $replicas := int (include "ferrofin.effectiveReplicas" .) -}}
{{- if eq $db "sqlite" -}}
{{- if ne $strategyType "Recreate" -}}
{{- fail "ferrofin.database.backend: sqlite requires strategy.type: Recreate: SQLite is single-process and this chart does not allow a rolling overlap on its database file; use ferrofin.database.backend: postgres with the HA runtime for RollingUpdate" -}}
{{- end -}}
{{- end -}}
{{- if .Values.hostNetwork -}}
{{- if ne $strategyType "Recreate" -}}
{{- fail "hostNetwork: true requires strategy.type: Recreate: only one pod can hold the node's ports" -}}
{{- end -}}
{{- end -}}
{{- if gt $replicas 1 -}}
{{- if ne $db "postgres" -}}
{{- fail "replicaCount > 1 (or autoscaling.maxReplicas > 1) requires ferrofin.database.backend: postgres: SQLite is single-process and two pods must never open one database file" -}}
{{- end -}}
{{- if not $haEnabled -}}
{{- fail "multiple replicas require highAvailability.enabled: true: multi-replica runtime HA (shared sessions, SyncPlay, leases, transcode ownership and drain/handoff) is not part of this Ferrofin release; the chart carries the guards and templates for an HA-capable build only" -}}
{{- end -}}
{{- if ne $strategyType "RollingUpdate" -}}
{{- fail "multiple replicas require strategy.type: RollingUpdate" -}}
{{- end -}}
{{- $rolling := $strategy.rollingUpdate | default (dict) -}}
{{- if not (hasKey $rolling "maxUnavailable") -}}
{{- fail "multiple replicas require strategy.rollingUpdate.maxUnavailable: 0" -}}
{{- end -}}
{{- $maxUnavailable := index $rolling "maxUnavailable" -}}
{{- $muValid := or (kindIs "int" $maxUnavailable) (kindIs "int64" $maxUnavailable) -}}
{{- if kindIs "float64" $maxUnavailable -}}
{{- $muValid = eq $maxUnavailable (float64 (int64 $maxUnavailable)) -}}
{{- end -}}
{{- if or (not $muValid) (ne (int64 $maxUnavailable) 0) -}}
{{- fail "multiple replicas require strategy.rollingUpdate.maxUnavailable: 0 (a plain integer 0, not a percentage, float or string)" -}}
{{- end -}}
{{- if .Values.hostNetwork -}}
{{- fail "multiple replicas cannot use hostNetwork: true: one node's ports cannot be shared by two pods" -}}
{{- end -}}
{{- $config := .Values.persistence.config | default (dict) -}}
{{- if not $config.enabled -}}
{{- fail "multiple replicas require persistence.config.enabled: true with ReadWriteMany access: every pod mounts the data volume" -}}
{{- end -}}
{{- if and (not $config.existingClaim) (ne $config.accessMode "ReadWriteMany") -}}
{{- fail "multiple replicas require persistence.config.accessMode: ReadWriteMany: every pod mounts the data volume" -}}
{{- end -}}
{{- $transcode := .Values.persistence.transcode | default (dict) -}}
{{- if not $transcode.enabled -}}
{{- fail "multiple replicas require the shared transcode volume (persistence.transcode.enabled: true with ReadWriteMany access)" -}}
{{- end -}}
{{- if and (not $transcode.existingClaim) (ne $transcode.accessMode "ReadWriteMany") -}}
{{- fail "multiple replicas require persistence.transcode.accessMode: ReadWriteMany: every pod shares the transcode cache" -}}
{{- end -}}
{{- end -}}
{{- $pdb := .Values.podDisruptionBudget | default (dict) -}}
{{- if and $pdb.enabled (le $replicas 1) (kindIs "invalid" $pdb.maxUnavailable) -}}
{{- fail "podDisruptionBudget.enabled with fewer than 2 replicas and minAvailable: 1 would block node drains; set podDisruptionBudget.maxUnavailable or leave the PDB disabled until multiple replicas can run" -}}
{{- end -}}
{{- $transcode := .Values.persistence.transcode | default (dict) -}}
{{- if $transcode.enabled -}}
{{- $mount := clean ($transcode.mountPath | default "/transcode") -}}
{{- $cfg := .Values.ferrofin.config | default (dict) -}}
{{- if hasKey $cfg "FERROFIN_CACHE_DIR" -}}
{{- $dir := clean (index $cfg "FERROFIN_CACHE_DIR" | toString) -}}
{{- if not (or (eq $dir $mount) (and (ne $mount "/") (hasPrefix (printf "%s/" $mount) $dir))) -}}
{{- fail (printf "persistence.transcode.enabled sets FERROFIN_CACHE_DIR to %s, but ferrofin.config.FERROFIN_CACHE_DIR is %s outside that mount" $mount $dir) -}}
{{- end -}}
{{- end -}}
{{- range $entry := (.Values.ferrofin.env | default (list)) -}}
{{- if kindIs "map" $entry -}}
{{- if eq (get $entry "name") "FERROFIN_CACHE_DIR" -}}
{{- if hasKey $entry "value" -}}
{{- $dir := clean (get $entry "value" | toString) -}}
{{- if not (or (eq $dir $mount) (and (ne $mount "/") (hasPrefix (printf "%s/" $mount) $dir))) -}}
{{- fail (printf "persistence.transcode.enabled sets FERROFIN_CACHE_DIR to %s, but ferrofin.env sets it to %s outside that mount" $mount $dir) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- $preStop := .Values.preStop | default (dict) -}}
{{- $preStopSleep := int64 0 -}}
{{- if not (kindIs "invalid" $preStop.sleepSeconds) -}}
{{- $preStopSleep = include "ferrofin.requireInteger" (dict "name" "preStop.sleepSeconds" "value" $preStop.sleepSeconds) | int64 -}}
{{- if lt $preStopSleep 0 -}}
{{- fail "preStop.sleepSeconds must be 0 or more" -}}
{{- end -}}
{{- end -}}
{{- $grace := include "ferrofin.requireInteger" (dict "name" "terminationGracePeriodSeconds" "value" (default 120 .Values.terminationGracePeriodSeconds)) | int64 -}}
{{- if lt $grace 0 -}}
{{- fail "terminationGracePeriodSeconds must be 0 or more" -}}
{{- end -}}
{{- if le $grace $preStopSleep -}}
{{- fail "terminationGracePeriodSeconds must be greater than preStop.sleepSeconds" -}}
{{- end -}}
{{- end -}}
