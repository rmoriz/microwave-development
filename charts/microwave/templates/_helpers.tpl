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
{{- if eq (include "microwave.pivotalMode" .) "existing" }}
{{- required "secrets.existingSecrets.pivotal is required when secrets.mode=existing" .Values.secrets.existingSecrets.pivotal }}
{{- else }}
microwave-pivotal
{{- end }}
{{- end }}

{{- define "microwave.garageSecretName" -}}
{{- if eq (include "microwave.secretsMode" .) "existing" }}
{{- required "secrets.existingSecrets.garage is required when secrets.mode=existing" .Values.secrets.existingSecrets.garage }}
{{- else }}
microwave-garage-credentials
{{- end }}
{{- end }}

{{- define "microwave.veleroSecretName" -}}
{{- if eq (include "microwave.secretsMode" .) "existing" }}
{{- required "secrets.existingSecrets.velero is required when secrets.mode=existing" .Values.secrets.existingSecrets.velero }}
{{- else }}
microwave-velero-credentials
{{- end }}
{{- end }}

{{- define "microwave.postgresName" -}}
{{- printf "%s-postgres" (include "microwave.fullname" .) | trunc 63 | trimSuffix "-" }}
{{- end }}

{{- define "microwave.garageSourceName" -}}
{{- default "microwave-garage" .Values.garage.fullnameOverride }}
{{- end }}

{{- define "microwave.garageBackupName" -}}
{{- default "microwave-garage-backup" .Values.garageBackup.fullnameOverride }}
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
{{- printf "https://%s" .Values.caddy.hosts.s3 }}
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

{{- define "microwave.caddyName" -}}
{{- printf "%s-caddy" (include "microwave.fullname" .) }}
{{- end }}

{{- define "microwave.serviceAccountName" -}}
{{- include "microwave.fullname" . }}
{{- end }}
