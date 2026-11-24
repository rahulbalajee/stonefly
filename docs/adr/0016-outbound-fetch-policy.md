# 0016. Fetch every stream URL through one guarded client

- Status: accepted
- Date: 2026-11-24

## Context

Probe agents fetch URLs that operators and, later, customers type in. The agents run inside a
Kubernetes cluster, next to the API, PostgreSQL and a cloud metadata endpoint at
169.254.169.254. A fetcher that follows any URL is a way into that network (server-side
request forgery): through an internal address written as a literal, a hostname that resolves
to one, a hostname that resolves public once and private the next time (DNS rebinding), or a
redirect from a public server to any of these.

Four facts about the HTTP stack shaped the design:

- reqwest calls a custom DNS resolver only for hostnames. A URL whose host is an IP literal
  connects straight away, so a resolver-only guard misses `http://169.254.169.254/`.
- reqwest 0.13 retries some failed requests by default. A monitor must see every failure, and
  a hidden retry would also inflate the timings it reports.
- The url crate turns the IPv4 spellings browsers accept (`2130706433`, `0x7f000001`,
  `0177.0.0.1`, `127.1`) into plain addresses while parsing, so a check on the parsed host
  sees the address that would be dialled.
- Bodies are decompressed while they are read: the tests' gzip body is under 64 KiB on the
  wire and 16 MiB once decompressed.

Stream URLs are also credentials. A BLIVE viewer URL is
`https://<cdn>/<job>/<region>/<account>/<pathmap JWT>/<file>`; the pathmap token has no expiry
and grants playback. Watermarked jobs carry `/wmt:<jwt>/`. Other CDNs put tokens in the query.
And the NOC needs the details of failed requests most: a 503 with the edge's address and its
cache headers says which edge failed and whether the error was cached.

## Decision

`stonefly-infra-http` owns every outbound request of an agent.

**One client.** A `Fetcher` wraps one reqwest client per agent (rustls, HTTP/2, gzip, brotli,
deflate and zstd), with connection reuse as a player has. It takes no proxy from the
environment, never retries, never follows redirects by itself and never sends `Referer`.

**Addresses.** `AddressPolicy` refuses every IANA special-purpose range (loopback, private,
link-local with the metadata endpoint, CGNAT, multicast, unspecified, documentation,
benchmarking, reserved), and judges IPv6 forms that embed an IPv4 address (IPv4-mapped, NAT64,
6to4) by the address they embed. An explicit allowlist of networks exists for the fake origin
in kind and CI; production leaves it empty, and the agent logs it at start.

**DNS.** A `HostResolver` port turns a hostname into addresses; the system resolver
(`getaddrinfo` through tokio) is the first implementation, and hickory or a fixed table can
replace it. reqwest is given a guarded resolver around it: one lookup may take 2 s, every
address is checked, refused ones are dropped, and reqwest connects only to what is left. A
name with only refused addresses fails as blocked. The check and the connection use the same
answer, so rebinding cannot slip between them.

**URL rules, before every request and every redirect hop.** `http` and `https` only. No user
information (credentials belong in auth profiles). An IP-literal host is checked against the
policy before anything is sent. At most 5 redirects; a redirect from https to http, a redirect
back to a URL already requested, or a sixth redirect stops the fetch as blocked. The record
keeps the hop that was refused.

**Limits.** A `Limits` struct with production defaults, validated so no value is zero: DNS
2 s; connect 3 s for DNS, TCP and TLS together; first byte 5 s from sending to the response
headers, connecting included; a total given by the caller for each request, capped at 30 s
(`Limits::total_budget` gives three segment durations, the agent's value). Bodies are capped by
request kind: playlists at 5 MiB and kept, segments at 50 MiB, counted and dropped. The cap
counts decompressed bytes while the body is read chunk by chunk, and a declared
`Content-Length` above it is refused before reading.

**Records.** Every fetch returns a `FetchRecord` and an outcome. The record holds the start
time, the redacted URL, each redirect with its status and redacted target, the elapsed time,
and for the response to the last request sent: status, server IP, time to first byte measured
from the start of the fetch (redirects included, as a player experiences it), body bytes, and
the response headers on an allowlist (`age`, `cache-control`, `via`, `server`, `x-cache`,
`x-served-by`, `x-amz-cf-pop`, `cf-ray`, `x-amzn-mediapackage-*`), at most 32 of them, values
cut at 256 bytes. Headers we sent are never stored. The outcome is the body or a domain
`FetchFailure`:

| Failure | Kind |
|---|---|
| Final status outside 2xx, or a redirect without a usable `Location` | `HttpStatus` |
| A DNS, connect, first-byte or total limit ran out | `Timeout` |
| Unknown host, refused connection, TLS error, connection lost mid-body | `Network` |
| Address policy, URL rules, redirect rules | `Blocked` |
| Body over its cap, declared or counted | `TooLarge` |

**Redaction.** URLs reach records and failure texts only through `Redaction`: query values
become `REDACTED` unless the endpoint opts in; the query parameters a credential scheme sets
and values that look like JWTs stay redacted even then; path segments that look like JWTs
(three base64url parts, the first starting with `eyJ`), and the token in a `name:<jwt>` segment,
are always redacted; user information and fragments are dropped. reqwest errors are formatted
only after `without_url()`.

**Credentials.** A `CredentialScheme` port adds credentials to each request, and
`CredentialKind` names the kinds (endpoints store the name, agents advertise the kinds they
support). `CredentialSpec::into_scheme` is the one place a kind is registered. The first kind,
`static`, holds headers, query parameters, cookies and a bearer token as `SecretString`,
validated when built (headers the fetcher owns, such as `Host`, `Cookie` and
`Accept-Encoding`, are refused; cookie and bearer values follow their RFC grammars), so applying
them cannot fail. A scheme can only add headers and query parameters; it cannot re-point a
request, because CDN tokens are bound to their host. Values are marked sensitive on the wire,
and `Debug` shows names only. Credentials are sent while the redirect chain stays on the
endpoint's origin; once it leaves, they are not sent again for the rest of the chain, even if
it comes back.

## Consequences

Every case of plan task 1.2.1 is a test against a local server that misbehaves: redirects to
127.0.0.2, `[::1]`, `[::ffff:127.0.0.2]`, 169.254.169.254 and decimal, hex and octal forms; DNS
answers that are private or flip to private; oversize, trickled and compression-bomb bodies; a
server that never answers; a TLS handshake that never finishes; redirect loops and chains. The
secret test of task 1.2.2 fetches with credentials through success, error status, a refused
redirect, a timeout and a network failure and finds no secret value in any record, failure or
request.

With no retries, a single reset connection is recorded as a failed read. The checks already
wait for two failures in a row before warning (ADR 0012), which is where that tolerance
belongs. With connection reuse, a DNS change reaches the agent only on a new connection, as it
does a player.

What a record cannot show yet: the split of a request into DNS, connect and TLS time (reqwest
offers no hook; a hickory resolver and a connector layer could add them), and the TTL of a DNS
answer. The DNS limit bounds the wait, not the lookup: `getaddrinfo` keeps running on its
blocking thread after the limit. Each of these is a reason to put hickory behind
`HostResolver`, and none changes the guard.

A CDN whose tokens expire needs a signed-URL kind: a new `CredentialKind`, a `CredentialSpec`
variant and its adapter, with the fetcher unchanged. Revisit the redirect limit or the body
caps when a real stream needs more, and record the stream's reason here.
