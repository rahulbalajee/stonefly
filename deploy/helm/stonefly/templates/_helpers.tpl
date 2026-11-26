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


{{/*
The fake origin's media Service address (testorigin.clusterIP): one IPv4 address, which the
agents' fetch policy admits as a /32. Refuses what the schema refuses, in case it was bypassed
or loosened: no address, or anything but a plain IPv4 address (a range would admit every
Service in it).
*/}}
{{- define "stonefly.testorigin.address" -}}
{{- $address := toString .Values.testorigin.clusterIP -}}
{{- $octet := "(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])" -}}
{{- if not (regexMatch (printf "^(%s\\.){3}%s$" $octet $octet) $address) -}}
{{- fail (printf "testorigin.clusterIP must be one IPv4 address in the cluster's Service range, such as 10.96.0.240, when testorigin.enabled is true: the agents admit exactly that address, got %q" $address) -}}
{{- end -}}
{{- $address -}}
{{- end -}}

{{/*
The agents' fetch deny list (agent.fetch.denyCIDRs), checked. Refuses what the schema refuses,
in case it was bypassed or loosened: each entry is an IPv4 network of /1 to /32, or an IPv6
network of /4 to /128 inside global unicast (2000::/3), the only IPv6 space the agents reach,
in lower case. Kubernetes takes an exception only strictly inside its block, so an entry
outside both blocks could not reach the NetworkPolicy. With the fake origin, no IPv4 entry may
cover its address: deny wins over allow in the fetch policy, so the one private address kind
admits would be refused. The schema cannot compare two values; this does.
*/}}
{{- define "stonefly.agentFetch.check" -}}
{{- $octet := "(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])" -}}
{{- $v4 := printf "^(%s\\.){3}%s/([1-9]|[12][0-9]|3[0-2])$" $octet $octet -}}
{{- /* Every way to write eight groups with at most one ::, the first group written out. */ -}}
{{- $v6 := replace "H" "[0-9a-f]{1,4}" "^(H(:H){7}|H(:H){0,6}::|H(:H){0,5}::H|H(:H){0,4}::H(:H){0,1}|H(:H){0,3}::H(:H){0,2}|H(:H){0,2}::H(:H){0,3}|H(:H){0,1}::H(:H){0,4}|H::H(:H){0,5})/([4-9]|[1-9][0-9]|1[01][0-9]|12[0-8])$" -}}
{{- range $entry := .Values.agent.fetch.denyCIDRs -}}
{{- $raw := toString $entry -}}
{{- $isV4 := regexMatch $v4 $raw -}}
{{- $isV6 := and (regexMatch $v6 $raw) (regexMatch "^[23][0-9a-f]{3}:" $raw) -}}
{{- if not (or $isV4 $isV6) -}}
{{- fail (printf "agent.fetch.denyCIDRs: %q is not an IPv4 network of /1 to /32 or an IPv6 network of /4 to /128 inside global unicast (2000::/3) in lower case: the agents reach no other IPv6 address, and Kubernetes takes an exception only inside its block" $raw) -}}
{{- end -}}
{{- if and $isV4 $.Values.testorigin.enabled -}}
{{- $parts := splitList "/" $raw -}}
{{- $size := 1 -}}
{{- range until (sub 32 (atoi (index $parts 1)) | int) -}}
{{- $size = mul $size 2 -}}
{{- end -}}
{{- $address := include "stonefly.testorigin.address" $ -}}
{{- $network := include "stonefly.ipv4.number" (index $parts 0) | atoi -}}
{{- $origin := include "stonefly.ipv4.number" $address | atoi -}}
{{- if eq (div $network $size) (div $origin $size) -}}
{{- fail (printf "agent.fetch.denyCIDRs: %s covers the fake origin's address %s (testorigin.clusterIP), which the fetch policy would then refuse: deny wins over allow" $raw $address) -}}
{{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/*
The environment the chart sets for the agent, as the agent Deployment renders it. One
definition for both the Deployment and stonefly.agent.extraEnv.check, which refuses each of
these names in agent.extraEnv: a variable added here is refused there with no list to update.
*/}}
{{- define "stonefly.agent.env" -}}
{{- $a := .Values.agent -}}
# The server's agent listener, through its own Service in this namespace. Plain
# HTTP on the cluster network behind the server's NetworkPolicy (ADR 0013) until
# agents in other regions bring TLS (Phase 7).
- name: STONEFLY_AGENT_CONTROL_PLANE_URL
  value: {{ printf "http://%s-agent:8081" (include "stonefly.component" (dict "root" . "component" "server")) | quote }}
# A file, never a variable: the token stays out of the pod spec and `env` output.
- name: STONEFLY_AGENT_TOKEN_FILE
  value: {{ printf "/var/run/secrets/stonefly-agent/%s" $a.token.key | quote }}
- name: STONEFLY_AGENT_OPS_LISTEN
  value: "0.0.0.0:9090"
- name: STONEFLY_AGENT_SHUTDOWN_GRACE
  value: {{ printf "%ds" (int $a.shutdownGraceSeconds) | quote }}
- name: STONEFLY_LOG_FORMAT
  value: {{ $a.log.format | quote }}
- name: STONEFLY_LOG
  value: {{ $a.log.filter | quote }}
{{- if .Values.testorigin.enabled }}
# The fetch policy refuses private addresses (ADR 0016). The fake origin's Service
# address is admitted, as a /32 and nothing wider; only a local environment has a
# fake origin, so a deployed one admits nothing.
- name: STONEFLY_AGENT_FETCH_ALLOW_CIDR
  value: {{ printf "%s/32" (include "stonefly.testorigin.address" .) | quote }}
{{- end }}
{{- with include "stonefly.agentFetch.deny" . }}
# The fetch policy's deny list (ADR 0016): agent.fetch.denyCIDRs, and NAT64's
# well-known prefix unless agent.fetch.allowNat64, as the NetworkPolicy refuses the
# same. Deny wins over allow.
- name: STONEFLY_AGENT_FETCH_DENY_CIDR
  value: {{ . | quote }}
{{- end }}
{{- end -}}

{{/*
Refuses an agent.extraEnv entry naming a variable the chart sets (`env`, the rendered
stonefly.agent.env), or one that widens the agent's reach or exposes its token whether the
chart renders it or not. A name set twice is a contest whose winner depends on how the release
is applied: Helm 4's server-side apply refuses the duplicate, a client-side apply or Argo CD may
keep extraEnv's. The values schema lists the same names, in case a template is bypassed.
*/}}
{{- define "stonefly.agent.extraEnv.check" -}}
{{- $set := list -}}
{{- range fromYamlArray .env -}}
{{- $set = append $set (toString .name) -}}
{{- end -}}
{{- $widening := dict
  "STONEFLY_AGENT_TOKEN" "the token would sit in the release, the Deployment and kubectl describe; the agent reads it from agent.token's Secret, mounted as a file"
  "STONEFLY_AGENT_FETCH_ALLOW_CIDR" "an allowance admits addresses the fetch policy refuses, private ones included; the chart admits only the fake origin's address, on kind"
  "STONEFLY_AGENT_FETCH_DENY_CIDR" "the deny list must match the agents' NetworkPolicy; set agent.fetch.denyCIDRs and agent.fetch.allowNat64, which reach both"
-}}
{{- range .root.Values.agent.extraEnv -}}
{{- $name := toString .name -}}
{{- if hasKey $widening $name -}}
{{- fail (printf "agent.extraEnv must not set %s: %s" $name (get $widening $name)) -}}
{{- else if has $name $set -}}
{{- fail (printf "agent.extraEnv must not set %s: the chart sets it from its own values, and which of two entries wins depends on how the release is applied" $name) -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{/* An IPv4 address (a.b.c.d) as one number, to compare networks. */}}
{{- define "stonefly.ipv4.number" -}}
{{- $o := splitList "." . -}}
{{- add (mul (atoi (index $o 0)) 16777216) (mul (atoi (index $o 1)) 65536) (mul (atoi (index $o 2)) 256) (atoi (index $o 3)) -}}
{{- end -}}

{{/*
An IPv4 network (a.b.c.d/n) in its NAT64 form under the well-known prefix: the IPv4 address
in the last 32 bits (RFC 6052), the prefix 96 bits longer, written as RFC 5952 writes it.
*/}}
{{- define "stonefly.nat64" -}}
{{- $parts := splitList "/" . -}}
{{- $o := splitList "." (index $parts 0) -}}
{{- $high := add (mul (atoi (index $o 0)) 256) (atoi (index $o 1)) | int -}}
{{- $low := add (mul (atoi (index $o 2)) 256) (atoi (index $o 3)) | int -}}
{{- $length := add 96 (atoi (index $parts 1)) | int -}}
{{- if and (eq $high 0) (eq $low 0) -}}
{{- printf "64:ff9b::/%d" $length -}}
{{- else if eq $high 0 -}}
{{- printf "64:ff9b::%x/%d" $low $length -}}
{{- else -}}
{{- printf "64:ff9b::%x:%x/%d" $high $low $length -}}
{{- end -}}
{{- end -}}

{{/*
STONEFLY_AGENT_FETCH_DENY_CIDR: agent.fetch.denyCIDRs, and NAT64's well-known prefix unless
agent.fetch.allowNat64, so the fetch policy refuses what the NetworkPolicy refuses. Empty when
there is nothing to deny.
*/}}
{{- define "stonefly.agentFetch.deny" -}}
{{- $deny := list -}}
{{- range .Values.agent.fetch.denyCIDRs -}}
{{- $deny = append $deny (toString .) -}}
{{- end -}}
{{- if not .Values.agent.fetch.allowNat64 -}}
{{- $deny = append $deny "64:ff9b::/96" -}}
{{- end -}}
{{- join "," $deny -}}
{{- end -}}

{{/*
The agents' internet (phase plan 4.10): every IPv4 address but those the IANA special-purpose
registry marks as not globally reachable, and multicast, as the agent's fetch policy refuses
them (ADR 0016); and IPv6 global unicast only, minus its reserved blocks and 6to4, whose
embedded IPv4 address a NetworkPolicy cannot judge. These ranges are what the internet is not,
everywhere, so they are fixed. What they cannot know is the cluster's own globally routable
addresses: on an IPv4 cluster pods, nodes, Services and the database are private and refused
here, but on an IPv6 cluster they are global unicast, and only agent.fetch.denyCIDRs keeps
the agents from them. Each deny entry joins its own family's block. With
agent.fetch.allowNat64, NAT64's well-known prefix is a third block, minus every refused IPv4
range and IPv4 deny entry in NAT64 form, as the fetch policy judges such an address by the
IPv4 address it embeds.
*/}}
{{- define "stonefly.agentInternet" -}}
{{- $private := list "0.0.0.0/8" "10.0.0.0/8" "100.64.0.0/10" "127.0.0.0/8" "169.254.0.0/16" "172.16.0.0/12" "192.168.0.0/16" -}}
{{- $special := list "192.0.0.0/24" "192.0.2.0/24" "192.88.99.0/24" "198.18.0.0/15" "198.51.100.0/24" "203.0.113.0/24" -}}
{{- $multicast := list "224.0.0.0/4" "240.0.0.0/4" -}}
{{- $denyV4 := list -}}
{{- $denyV6 := list -}}
{{- range .Values.agent.fetch.denyCIDRs -}}
{{- if contains ":" (toString .) -}}
{{- $denyV6 = append $denyV6 (toString .) -}}
{{- else -}}
{{- $denyV4 = append $denyV4 (toString .) -}}
{{- end -}}
{{- end -}}
- ipBlock:
    cidr: 0.0.0.0/0
    except:
      # This network, RFC 1918, carrier-grade NAT, loopback and link-local (the cloud
      # metadata address 169.254.169.254 among them).
      {{- range $private }}
      - {{ . }}
      {{- end }}
      # Protocol assignments, documentation, the deprecated 6to4 relay and benchmarking.
      {{- range $special }}
      - {{ . }}
      {{- end }}
      # Multicast, reserved and broadcast.
      {{- range $multicast }}
      - {{ . }}
      {{- end }}
      {{- if $denyV4 }}
      # agent.fetch.denyCIDRs: the cluster's own globally routable IPv4 addresses.
      {{- range $denyV4 }}
      - {{ . }}
      {{- end }}
      {{- end }}
- ipBlock:
    # Global unicast: unique local (fc00::/7), link-local (fe80::/10), loopback and the
    # IPv4-mapped and NAT64 forms all lie outside it. An IPv6 cluster's own pods, nodes,
    # Services and database lie inside it, hence agent.fetch.denyCIDRs.
    cidr: 2000::/3
    except:
      # Protocol assignments (Teredo among them), 6to4, documentation.
      - 2001::/23
      - 2001:db8::/32
      - 2002::/16
      - 3fff::/20
      {{- if $denyV6 }}
      # agent.fetch.denyCIDRs: the cluster's own IPv6 ranges.
      {{- range $denyV6 }}
      - {{ . }}
      {{- end }}
      {{- end }}
{{- if .Values.agent.fetch.allowNat64 }}
- ipBlock:
    # NAT64's well-known prefix (agent.fetch.allowNat64): IPv4-only origins behind the VPC's
    # DNS64 and NAT64. Each address embeds an IPv4 one in its last 32 bits, so every range
    # refused above in IPv4 is refused here in NAT64 form, the IPv4 deny entries too.
    cidr: 64:ff9b::/96
    except:
      {{- range concat $private $special $multicast $denyV4 }}
      - {{ include "stonefly.nat64" . }}
      {{- end }}
{{- end }}
{{- end -}}
