{{/*
Expand the name of the chart.
*/}}
{{- define "rise.name" -}}
{{- default .Chart.Name .Values.nameOverride | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Create a default fully qualified app name.
*/}}
{{- define "rise.fullname" -}}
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

{{/*
Create chart name and version as used by the chart label.
*/}}
{{- define "rise.chart" -}}
{{- printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimSuffix "-" }}
{{- end }}

{{/*
Common labels
*/}}
{{- define "rise.labels" -}}
helm.sh/chart: {{ include "rise.chart" . }}
{{ include "rise.selectorLabels" . }}
{{- if .Chart.AppVersion }}
app.kubernetes.io/version: {{ .Chart.AppVersion | quote }}
{{- end }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
{{- end }}

{{/*
Selector labels
*/}}
{{- define "rise.selectorLabels" -}}
app.kubernetes.io/name: {{ include "rise.name" . }}
app.kubernetes.io/instance: {{ .Release.Name }}
{{- end }}

{{/*
Create the name of the service account to use
*/}}
{{- define "rise.serviceAccountName" -}}
{{- if .Values.serviceAccount.create }}
{{- default (include "rise.fullname" .) .Values.serviceAccount.name }}
{{- else }}
{{- default "default" .Values.serviceAccount.name }}
{{- end }}
{{- end }}

{{/*
Name of the Secret holding the Metacontroller webhook token
*/}}
{{- define "rise.webhookTokenSecretName" -}}
{{- .Values.metacontroller.webhookToken.existingSecret | default (printf "%s-webhook-token" (include "rise.fullname" . | trunc 49 | trimSuffix "-")) }}
{{- end }}

{{/*
Non-empty unless the CompositeController CRD in the cluster has no webhook
`authorization` field (added in Metacontroller 4.16). Helm never upgrades CRDs
from a chart's crds/ directory, so an upgraded release can still have such a CRD,
and the API server rejects the unknown field. Where `lookup` finds nothing (first
install, `helm template`, GitOps renderers), assume the CRDs match the chart.
*/}}
{{- define "rise.webhookTokenSupported" -}}
{{- $crd := lookup "apiextensions.k8s.io/v1" "CustomResourceDefinition" "" "compositecontrollers.metacontroller.k8s.io" }}
{{- if not $crd -}}
true
{{- else }}
{{- range $crd.spec.versions }}
{{- if and .served (dig "schema" "openAPIV3Schema" "properties" "spec" "properties" "hooks" "properties" "sync" "properties" "webhook" "properties" "authorization" "" .) -}}
true
{{- end }}
{{- end }}
{{- end }}
{{- end }}

{{/*
Image name
*/}}
{{- define "rise.image" -}}
{{- $tag := .Values.image.tag | default .Chart.AppVersion }}
{{- printf "%s:%s" .Values.image.repository $tag }}
{{- end }}
