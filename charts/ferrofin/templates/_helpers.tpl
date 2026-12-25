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
