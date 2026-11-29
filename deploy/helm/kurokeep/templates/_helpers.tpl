{{/*
Expand the name of the chart.
*/}}
{{- define "kurokeep.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "kurokeep.fullname" -}}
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

{{/*
Chart name and version label
*/}}
{{- define "kurokeep.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{/*
Common labels
*/}}
{{- define "kurokeep.labels" -}}
helm.sh/chart: {{ include "kurokeep.chart" . }}
{{ include "kurokeep.selectorLabels" . }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end -}}

{{/*
Selector labels
*/}}
{{- define "kurokeep.selectorLabels" -}}
app.kubernetes.io/name: {{ include "kurokeep.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end -}}

{{/*
Service account name
*/}}
{{- define "kurokeep.serviceAccountName" -}}
{{- if .Values.serviceAccount.create -}}
{{- default (include "kurokeep.fullname" .) .Values.serviceAccount.name -}}
{{- else -}}
{{- default "default" .Values.serviceAccount.name -}}
{{- end -}}
{{- end -}}

{{/*
Probe host header: explicit override or first configured origin host
*/}}
{{- define "kurokeep.probeHost" -}}
{{- if .Values.config.probeHost -}}
{{- .Values.config.probeHost -}}
{{- else -}}
{{- $host := "" -}}
{{- range .Values.config.origins -}}
{{- if eq .kind "management" -}}
{{- $host = .host -}}
{{- end -}}
{{- end -}}
{{- required "Set a management origin host in config.origins." $host -}}
{{- end -}}
{{- end -}}

{{/*
Listen port derived from config.listen
*/}}
{{- define "kurokeep.listenPort" -}}
{{- default "8080" (last (splitList ":" .Values.config.listen)) -}}
{{- end -}}
