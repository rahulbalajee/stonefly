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

{{/*
Database and log settings of a process running the server image, with its own pool size:
`root` is the chart's context, `maxConnections` the pool.
*/}}
{{- define "stonefly.databaseEnv" -}}
{{- $server := .root.Values.server -}}
- name: DATABASE_URL
  valueFrom:
    secretKeyRef:
      name: {{ $server.database.existingSecret }}
      key: {{ $server.database.urlKey }}
- name: STONEFLY_DB_MAX_CONNECTIONS
  value: {{ .maxConnections | quote }}
- name: STONEFLY_LOG_FORMAT
  value: {{ $server.log.format | quote }}
- name: STONEFLY_LOG
  value: {{ $server.log.filter | quote }}
{{- end -}}

{{/* Environment shared by the API and the migration job, which share a pool size. */}}
{{- define "stonefly.serverEnv" -}}
{{- include "stonefly.databaseEnv" (dict "root" . "maxConnections" .Values.server.database.maxConnections) -}}
{{- end -}}

{{/*
STONEFLY_AGENT_LIVENESS_TIMEOUT: one value for the API, which holds an agent's assignments
poll for it less 5 s, and the engine, which declares an agent dead after it. Two values could
let a held poll outlast the engine's patience. Refuses what the schema refuses, in case it was
bypassed or loosened: anything but whole seconds above 5.
*/}}
{{- define "stonefly.agentLivenessTimeout" -}}
{{- $timeout := toString .Values.server.agents.livenessTimeout -}}
{{- if not (regexMatch "^[0-9]+s$" $timeout) -}}
{{- fail (printf "server.agents.livenessTimeout must be whole seconds such as 15s, got %q" $timeout) -}}
{{- end -}}
{{- if le (int (trimSuffix "s" $timeout)) 5 -}}
{{- fail (printf "server.agents.livenessTimeout must be above 5s, got %s: the API holds an agent's poll for it less 5 s" $timeout) -}}
{{- end -}}
{{- $timeout -}}
{{- end -}}

{{/*
Refuses an ingestion share the API would refuse at start (ADR 0015), in case the schema was
bypassed: ingestion must leave 2 connections of the pool to the public API and the agents'
polls (the server's INGEST_RESERVE), and a batch runs within ingestion's connections.
*/}}
{{- define "stonefly.ingest.check" -}}
{{- $pool := int .Values.server.database.maxConnections -}}
{{- $connections := int .Values.server.ingest.connections -}}
{{- $batch := int .Values.server.ingest.batchConcurrency -}}
{{- if gt (add $connections 2) $pool -}}
{{- fail (printf "server.ingest.connections (%d) must leave at least 2 of server.database.maxConnections (%d) to the public API and the agents' polls: lower it or raise the pool" $connections $pool) -}}
{{- end -}}
{{- if gt $batch $connections -}}
{{- fail (printf "server.ingest.batchConcurrency (%d) must be at most server.ingest.connections (%d)" $batch $connections) -}}
{{- end -}}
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
Egress rules of every process that runs the server image (the API, the engine, the migration
job): DNS and PostgreSQL, nothing else.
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
