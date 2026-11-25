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
NetworkPolicy peers for one rule. Fails instead of rendering an empty list, because
Kubernetes reads a missing or empty `from` as "every source" and a missing or empty `to` as
"every destination". The values schema refuses an empty list too; this guards a schema that
was bypassed or loosened.
*/}}
{{- define "stonefly.networkPeers" -}}
{{- if not .peers -}}
{{- fail (printf "networkPolicy.%s must list at least one peer; an empty list would match every address, inside or outside the cluster" .name) -}}
{{- end -}}
{{- toYaml .peers -}}
{{- end -}}

{{/*
Egress rules of every process that runs the server image (the API, the migration job, the
engine): DNS and PostgreSQL, nothing else.
*/}}
{{- define "stonefly.serverEgress" -}}
- ports:
    - port: 53
      protocol: UDP
    - port: 53
      protocol: TCP
  to:
    {{- include "stonefly.networkPeers" (dict "peers" .Values.networkPolicy.dnsTo "name" "dnsTo") | nindent 4 }}
- ports:
    - port: {{ .Values.networkPolicy.databasePort }}
      protocol: TCP
  to:
    {{- include "stonefly.networkPeers" (dict "peers" .Values.networkPolicy.databaseTo "name" "databaseTo") | nindent 4 }}
{{- end -}}

{{/*
The secrets key (ADR 0014): the files of the Secret named by server.secretsKey, mounted
read-only for every process that seals or opens auth profile credentials. Nothing renders
without a Secret, which only a local server accepts.
*/}}
{{- define "stonefly.secretsKey.dir" -}}
/var/run/secrets/stonefly
{{- end -}}

{{/*
Refuses what the values schema refuses, in case a schema was bypassed or loosened: a
production server without a key, and an entry that is both active and retired.
*/}}
{{- define "stonefly.secretsKey.check" -}}
{{- $k := .Values.server.secretsKey -}}
{{- if and (eq .Values.server.environment "production") (not $k.existingSecret) -}}
{{- fail "server.secretsKey.existingSecret is required when server.environment is production: the server refuses to start without its secrets key" -}}
{{- end -}}
{{- if has $k.activeKey $k.retiredKeys -}}
{{- fail (printf "server.secretsKey.retiredKeys lists the active key %q: an entry is either active or retired" $k.activeKey) -}}
{{- end -}}
{{- end -}}

{{/* Settings naming the key files. Changing them rolls the pods, which read keys only at start. */}}
{{- define "stonefly.secretsKey.env" -}}
{{- $k := .Values.server.secretsKey -}}
{{- if $k.existingSecret -}}
{{- $dir := include "stonefly.secretsKey.dir" . -}}
- name: STONEFLY_SECRETS_KEY_FILE
  value: {{ printf "%s/%s" $dir $k.activeKey | quote }}
{{- if $k.retiredKeys }}
{{- $retired := list -}}
{{- range $k.retiredKeys -}}
{{- $retired = append $retired (printf "%s/%s" $dir .) -}}
{{- end }}
- name: STONEFLY_SECRETS_RETIRED_KEY_FILES
  value: {{ join "," $retired | quote }}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "stonefly.secretsKey.volumeMounts" -}}
{{- if .Values.server.secretsKey.existingSecret -}}
- name: secrets-key
  mountPath: {{ include "stonefly.secretsKey.dir" . }}
  readOnly: true
{{- end -}}
{{- end -}}

{{/*
Only the listed entries are mounted, so a Secret holding other data exposes none of it, and a
missing entry stops the pod from starting instead of starting it without its key.
*/}}
{{- define "stonefly.secretsKey.volumes" -}}
{{- $k := .Values.server.secretsKey -}}
{{- if $k.existingSecret -}}
- name: secrets-key
  secret:
    secretName: {{ $k.existingSecret }}
    # 0400 (decimal 256): readable by the file's owner (root) only. Kubernetes adds group read
    # for the pod's fsGroup, the server's own group, so the non-root server can open it. The
    # server accepts that group read (mode 0440) and warns only when others have access.
    defaultMode: 256
    items:
      - key: {{ $k.activeKey }}
        path: {{ $k.activeKey }}
      {{- range $k.retiredKeys }}
      - key: {{ . }}
        path: {{ . }}
      {{- end }}
{{- end -}}
{{- end -}}
