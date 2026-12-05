{{/*
Common helpers for the microwave chart.
*/}}
{{- define "microwave.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "microwave.fullname" -}}
{{- if .Values.fullnameOverride }}
{{- .Values.fullnameOverride | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- $name := default .Chart.Name .Values.nameOverride }}
{{- if contains $name .Release.Name }}
{{- .Release.Name | trunc 63 | trimSuffix "-" }}
{{- else }}
{{- printf "%s-%s" .Release.Name $name | trunc 63 | trimSuffix "-" }}
{{- end }}
{{- end }}
{{- end }}

{{- define "microwave.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "microwave.labels" -}}
helm.sh/chart: {{ include "microwave.chart" . }}
{{ include "microwave.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{- define "microwave.selectorLabels" -}}
app.kubernetes.io/name: {{ include "microwave.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{- define "microwave.secretsMode" -}}
{{- .Values.secrets.mode | default "generate" }}
{{- end }}

{{- define "microwave.pivotalMode" -}}
{{- $mode := .Values.pivotal.mode | default "inherit" }}
{{- if eq $mode "inherit" }}
{{- include "microwave.secretsMode" . }}
{{- else }}
{{- $mode }}
{{- end }}
{{- end }}

{{- define "microwave.pivotalSecretName" -}}
microwave-pivotal
{{- end }}

{{- define "microwave.garageSecretName" -}}
microwave-garage-credentials
{{- end }}

{{- define "microwave.postgresName" -}}
{{- printf "%s-postgres" (include "microwave.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "microwave.garageSourceName" -}}
{{- default "microwave-garage" .Values.garage.fullnameOverride }}
{{- end }}

{{- define "microwave.garagebackupName" -}}
{{- default "microwave-garage-backup" .Values.garagebackup.fullnameOverride }}
{{- end }}

{{- define "microwave.scheme" -}}
{{- if eq .Values.edge.tls.mode "disabled" }}http{{ else }}https{{ end }}
{{- end }}

{{- define "microwave.opensearchURL" -}}
{{- if .Values.external.opensearch.enabled }}
{{- required "external.opensearch.url is required when external.opensearch.enabled=true" .Values.external.opensearch.url }}
{{- else }}
{{- printf "http://%s-master:9200" .Values.opensearch.clusterName }}
{{- end }}
{{- end }}

{{- define "microwave.objectStoreEndpoint" -}}
{{- if .Values.external.objectStore.enabled }}
{{- required "external.objectStore.endpoint is required when external.objectStore.enabled=true" .Values.external.objectStore.endpoint }}
{{- else }}
{{- printf "%s://%s" (include "microwave.scheme" .) .Values.edge.hosts.s3 }}
{{- end }}
{{- end }}

{{- define "microwave.objectStoreBucket" -}}
{{- if .Values.external.objectStore.enabled }}
{{- required "external.objectStore.bucket is required when external.objectStore.enabled=true" .Values.external.objectStore.bucket }}
{{- else }}
{{- .Values.objectStore.bucket }}
{{- end }}
{{- end }}

{{- define "microwave.configMapName" -}}
{{- printf "%s-config" (include "microwave.fullname" .) }}
{{- end }}

{{- define "microwave.edgeName" -}}
{{- printf "%s-edge" (include "microwave.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "microwave.edgeTLSSecretName" -}}
{{- default (printf "%s-tls" (include "microwave.edgeName" .)) .Values.edge.tls.secretName }}
{{- end }}

{{- define "microwave.serviceAccountName" -}}
{{- include "microwave.fullname" . }}
{{- end }}

{{- define "microwave.toml" -}}
[paths]
data_dir = {{ .Values.microwave.dataDir | quote }}

[server]
bind = "0.0.0.0:8000"
worker_threads = {{ .Values.config.server.workerThreads }}
public_url = {{ default (printf "%s://%s" (include "microwave.scheme" .) .Values.edge.hosts.api) .Values.config.server.publicUrl | quote }}
trusted_proxies = {{ .Values.edge.trustedProxyCIDRs | toJson }}
{{- with .Values.config.server.defaultOrgname }}
default_orgname = {{ . | quote }}
{{- end }}

[database]
driver = "postgres"
pool_size = {{ .Values.config.database.poolSize }}

[search]
backend = "opensearch"
url = {{ include "microwave.opensearchURL" . | quote }}
timeout_ms = {{ .Values.config.search.timeoutMs }}
strict_result_acls = {{ .Values.config.search.strictResultAcls }}

[object_store]
backend = {{ ternary "s3" "garage" .Values.external.objectStore.enabled | quote }}
bucket = {{ include "microwave.objectStoreBucket" . | quote }}
endpoint = {{ include "microwave.objectStoreEndpoint" . | quote }}
region = {{ ternary .Values.external.objectStore.region "garage" .Values.external.objectStore.enabled | quote }}
path_style = {{ .Values.objectStore.pathStyle }}

[auth]
skew_seconds = {{ .Values.config.auth.skewSeconds }}
superuser_name = "pivotal"

[limits]
enabled = {{ .Values.config.limits.enabled }}
{{- with .Values.extraConfig }}

{{- . | nindent 0 }}
{{- end }}
{{- end }}
