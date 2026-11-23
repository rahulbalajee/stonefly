{{/* Shared names, labels and fragments. */}}

{{- define "stonefly.fullname" -}}
{{- if contains .Chart.Name .Release.Name -}}
{{- .Release.Name | trunc 63 | trimSuffix "-" -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 63 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "stonefly.component" -}}
{{- printf "%s-%s" (include "stonefly.fullname" .root) .component | trunc 63 | trimSuffix "-" -}}
{{- end -}}

{{- define "stonefly.selectorLabels" -}}
app.kubernetes.io/name: {{ .root.Chart.Name }}
app.kubernetes.io/instance: {{ .root.Release.Name }}
app.kubernetes.io/component: {{ .component }}
{{- end -}}

{{- define "stonefly.labels" -}}
{{ include "stonefly.selectorLabels" . }}
app.kubernetes.io/version: {{ .root.Chart.AppVersion | quote }}
app.kubernetes.io/part-of: stonefly
app.kubernetes.io/managed-by: {{ .root.Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .root.Chart.Name .root.Chart.Version }}
{{- end -}}

{{- define "stonefly.image" -}}
{{- $tag := .root.Values.image.tag | default .root.Chart.AppVersion -}}
{{- if .root.Values.image.registry -}}
{{- printf "%s/%s:%s" .root.Values.image.registry .image.repository $tag -}}
{{- else -}}
{{- printf "%s:%s" .image.repository $tag -}}
{{- end -}}
{{- end -}}

{{/* Restricted Pod Security Standard, for every container. */}}
{{- define "stonefly.containerSecurityContext" -}}
allowPrivilegeEscalation: false
readOnlyRootFilesystem: true
runAsNonRoot: true
capabilities:
  drop: ["ALL"]
seccompProfile:
  type: RuntimeDefault
{{- end -}}

{{- define "stonefly.podSecurityContext" -}}
runAsNonRoot: true
runAsUser: {{ .uid }}
runAsGroup: {{ .uid }}
fsGroup: {{ .uid }}
seccompProfile:
  type: RuntimeDefault
{{- end -}}

{{/* Environment shared by the API and the migration job. */}}
{{- define "stonefly.serverEnv" -}}
- name: DATABASE_URL
  valueFrom:
    secretKeyRef:
      name: {{ .Values.server.database.existingSecret }}
      key: {{ .Values.server.database.urlKey }}
- name: STONEFLY_DB_MAX_CONNECTIONS
  value: {{ .Values.server.database.maxConnections | quote }}
- name: STONEFLY_LOG_FORMAT
  value: {{ .Values.server.log.format | quote }}
- name: STONEFLY_LOG
  value: {{ .Values.server.log.filter | quote }}
{{- end -}}

{{/*
NetworkPolicy peers for one ingress rule. Fails instead of rendering an empty list, because
Kubernetes reads a missing or empty `from` as "every source". The values schema refuses an
empty list too; this guards a schema that was bypassed or loosened.
*/}}
{{- define "stonefly.networkPeers" -}}
{{- if not .peers -}}
{{- fail (printf "networkPolicy.%s must list at least one peer; an empty list would admit every source" .name) -}}
{{- end -}}
{{- toYaml .peers -}}
{{- end -}}
