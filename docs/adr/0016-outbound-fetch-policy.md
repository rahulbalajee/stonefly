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

These facts about the HTTP stack shaped the design:

- reqwest calls a custom DNS resolver only for hostnames. A URL whose host is an IP literal
  connects straight away, so a resolver-only guard misses `http://169.254.169.254/`.
- reqwest 0.13 reads `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` from the environment unless
  told not to, and a proxy makes the connection, and so the address check, someone else's.
- reqwest 0.13 retries some failed requests by default: an HTTP/2 stream the server refused
  (`REFUSED_STREAM`) and a graceful `GOAWAY`, up to twice. A monitor must see every failure,
  and a hidden retry would also inflate the timings it reports.
- The url crate turns the IPv4 spellings browsers accept (`2130706433`, `0x7f000001`,
  `0177.0.0.1`, `127.1`) into plain addresses while parsing, so a check on the parsed host
  sees the address that would be dialled.
- Bodies are decompressed while they are read: the tests' gzip body is under 64 KiB on the
  wire and 16 MiB once decompressed.
- `getaddrinfo` cannot be cancelled. A lookup the caller stopped waiting for keeps its thread
  until the system resolver's own timeouts end it. And in a pod, resolv.conf sets `ndots:5`
  with the cluster's search domains, so `cdn.example.com` is first tried as
  `cdn.example.com.<namespace>.svc.cluster.local` and the other cluster suffixes.

Stream URLs are also credentials. A BLIVE viewer URL is
`https://<cdn>/<job>/<region>/<account>/<pathmap JWT>/<file>`; the pathmap token has no expiry
and grants playback. Watermarked jobs carry `/wmt:<jwt>/`. Other CDNs put tokens in path
parameters (`/token=<t>/`, Akamai's `/hdntl=exp=...~hmac=.../`), in the query (`?token=<t>`),
or make the whole query the token (`?<t>`, as Edgecast token auth does). And the NOC needs the
details of failed requests most: a 503 with the edge's address and its cache headers says which
edge failed and whether the error was cached.

## Decision

`stonefly-infra-http` owns every outbound request of an agent.

**One client.** A `Fetcher` wraps one reqwest client per agent (rustls, HTTP/2, gzip, brotli,
deflate and zstd), with connection reuse as a player has. It takes no proxy from the
environment, never retries, never follows redirects by itself and never sends `Referer`.

**Addresses.** `AddressPolicy` decides which addresses the fetcher may connect to.

- IPv4: refused are the ranges the IANA special-purpose registry marks as not globally
  reachable (this network, private, carrier-grade NAT, loopback, link-local with the metadata
  endpoint, protocol assignments, documentation, benchmarking, the deprecated 6to4 relay,
  reserved and broadcast), and multicast. The registry's few globally reachable anycast
  entries (AS112, AMT) are treated like any public address.
- IPv6: only global unicast, 2000::/3, is allowed, minus its reserved blocks: 2001::/23
  (protocol assignments, Teredo among them; refused whole, though a few anycast entries in it
  are globally reachable), 2001:db8::/32 and 3fff::/20 (documentation). Allowing one known
  space instead of refusing a list closes the forms nobody listed: SIIT
  (`::ffff:0:a9fe:a9fe` reaches the metadata address), the RFC 9780 dummy prefix
  `100:0:0:1::/64`, unassigned space such as `::1:0:0:1`.
- IPv6 forms that embed an IPv4 address (IPv4-mapped `::ffff:0:0/96`, NAT64 `64:ff9b::/96`,
  6to4 `2002::/16`) are judged by the address they embed, before the 2000::/3 rule.
- NAT64 network-specific prefixes are configured on the policy (`AddressPolicy::nat64`, which
  the agent binary will expose as `--fetch-nat64-prefix`). Behind DNS64 (RFC 6147), a
  hostname whose A record is private resolves to an AAAA record the resolver synthesizes
  under the translator's prefix, embedding the private address; under a prefix taken from
  global unicast space it would pass the 2000::/3 rule. Under a configured prefix the IPv4
  address is read as RFC 6052 section 2.2 lays it out for each length it allows (/32, /40,
  /48, /56, /64, /96): after the prefix, skipping the u octet (bits 64 to 71) below /96, the
  suffix ignored. It is then judged exactly as under the well-known prefix, which goes
  through the same code, deny and allow lists included. The u octet is not required to be
  zero: a translator that enforces the RFC drops such a packet, and one that does not reaches
  the address judged here. A prefix must have one of those lengths and lie in global unicast,
  unique local, `64:ff9b::/96` or the local-use `64:ff9b:1::/48` (RFC 8215), so a typo such
  as `fe80::/64` cannot make link-local addresses pass on their low bits.
  EKS needs none: an IPv6 cluster reaches IPv4-only hosts through the node's own IPv4 (the
  A record's address is checked as it is) or through the VPC's DNS64 and the NAT gateway's
  NAT64, which use the well-known `64:ff9b::/96`, already covered. An operator configures a
  prefix when the agent's resolver synthesizes under any other: a self-run DNS64 with Jool or
  Tayga, a carrier or on-premises IPv6-only network, the local-use prefix. Without it, an
  agent there could reach every private IPv4 address the translator can.
- An allowlist of networks admits what the rules refuse. It exists for the fake origin in kind
  and CI (`--fetch-allow-cidr`). kind allowlists the test origin's own address as a /32, never
  the Service range (10.96.0.0/12), which would open every Service in the cluster. Production
  leaves it empty.
- A deny list refuses what the rules admit: internal addresses that are globally routable,
  such as an EKS cluster's IPv6 pod and Service ranges, VPC CIDRs outside RFC 1918 and the
  cluster's own public addresses (NAT gateways, load balancers). The agent binary will expose
  it as `--fetch-deny-cidr`. Deny wins over allow, and both lists match an embedded IPv4
  address in either form. The agent logs both lists and the NAT64 prefixes at start.

**DNS.** A `HostResolver` port turns a hostname into addresses; the system resolver
(`getaddrinfo` on tokio's blocking pool) is the first implementation, and hickory or a fixed
table can replace it. reqwest is given a guarded resolver around it: one lookup may take 2 s,
every address is checked, refused ones are dropped, and reqwest connects only to what is left.
The check and the connection use the same answer, so rebinding cannot slip between them.

- A name with only refused addresses fails as blocked with
  `<host> resolves only to addresses the fetch policy refuses`. The failure detail reaches
  whoever added the stream, so it names neither the addresses nor their ranges: otherwise
  anyone who may add a stream could map the cluster's internal names. The addresses and
  reasons go to a debug log. Whether a name exists at all still shows (an unknown name fails
  as a network error); existence is all it reveals.
- At most 64 system lookups run at once. Each holds its permit until `getaddrinfo` returns,
  whoever still waits for it, so a DNS server that stops answering cannot fill the blocking
  pool the agent shares; a lookup past the bound fails at once as a DNS timeout. Any resolver
  reports giving up the same way, with an error of kind `TimedOut`.
- A name with a dot is looked up as absolute (a trailing dot is added), so the cluster's
  search list is not tried first: no wasted queries, and `postgres.default` does not reach the
  cluster's own service. A single label is left as written; the policy still applies to
  whatever it resolves to.

**URL rules, before every request and every redirect hop.** `http` and `https` only. No user
information (credentials belong in auth profiles). An IP-literal host is checked against the
policy before anything is sent. At most 5 redirects; a redirect from https to http, a redirect
back to a URL already requested, or a sixth redirect stops the fetch as blocked. The record
keeps the hop that was refused. A 3xx whose `Location` is missing, empty or not a usable URL is
the server's fault and fails as its status; an empty one is caught before it could resolve to
the URL itself and read as a loop.

**Limits.** A `Limits` struct with production defaults, validated so no value is zero: DNS
2 s; connect 3 s for DNS, TCP and TLS together; first byte 5 s from sending to the response
headers, connecting included; a total given by the caller for each request, capped at 30 s.
`FetchRequest` refuses a zero total. `Limits::total_budget` gives the agent's value: three
segment durations, at most 30 s and never less than the first-byte limit, so a zero or tiny
segment duration from a broken playlist cannot fail every request as a timeout. Bodies are
capped by request kind: playlists at 5 MiB and kept, segments at 50 MiB, counted and dropped.
The cap counts decompressed bytes while the body is read chunk by chunk, and a declared
`Content-Length` above it is refused before reading.

**Records.** Every fetch returns a `FetchRecord` and an outcome. The record holds the start
time, the redacted URL, each redirect with its status and redacted target, the elapsed time,
and for the response to the last request sent: status, server IP, time to first byte measured
from the start of the fetch (redirects included, as a player experiences it), body bytes, and
the response headers on an allowlist (`age`, `cache-control`, `via`, `server`, `x-cache`,
`x-served-by`, `x-amz-cf-pop`, `cf-ray`, `x-amzn-mediapackage-*`), at most 32 of them, values
cut at 256 bytes. Headers we sent are never stored, and a secret a server echoes back is
scrubbed from all of it (below). Wall-clock times come from the application
`Clock` port (the system clock unless the builder is given another), so tests and signing
schemes see one controllable time; durations come from a monotonic clock. `Debug` on a fetch
shows the body's length, never the body, because a media playlist lists tokenized segment
URIs. The outcome is the body or a domain `FetchFailure`:

| Failure | Kind |
|---|---|
| Final status outside 2xx, or a redirect without a usable `Location` | `HttpStatus` |
| A DNS, connect, first-byte or total limit ran out, or too many lookups in flight | `Timeout` |
| Unknown host, refused connection, TLS error, connection lost mid-body | `Network` |
| Address policy, URL rules, redirect rules, something a credential scheme was refused | `Blocked` |
| Body over its cap, declared or counted | `TooLarge` |

**Redaction.** URLs reach records, failure texts and logs only through `Redaction`, whose
rules are few so they can be stated and checked:

- Decoding: path segments, query names and query values are percent-decoded until no escape
  is left, so `%252F` reads as `/`. A server, or a proxy in front of it, may decode more than
  once, and the text must be judged as the last of them reads it. Nested escapes are undone
  from the tail as each byte is read, so the work stays linear however deep they go.
- Query: the query is cut into parts at `&` and `;`. A `name=value` part keeps its name and
  its value becomes `REDACTED`; a part without `=` is a value as a whole (`?<token>`). A name
  that holds a JWT is replaced too (`?<jwt>=1` shows as `?REDACTED=1`), because a stored
  stream URL can carry a token anywhere in its query. An
  endpoint may opt in to keeping query values; even then a value is redacted when its name is
  one the credential scheme sets, or when a JWT (three base64url parts, the first starting
  with `eyJ`) appears anywhere in it. Which names are secret is decided in one place, the
  request: its `Debug`, its record and every failure text take the endpoint's setting plus
  the scheme's names from it, so an old value of the scheme's parameter still written in the
  stored URL (`?token=old`, replaced on the wire) is hidden in all of them alike.
  `OutgoingRequest`, which does not know the endpoint's setting, shows every query value
  redacted.
- Path: each segment is cut into pieces at `:`, `=`, `;`, `~` and `,`. A piece that follows
  `=` is a path parameter's value and is redacted whole. A JWT anywhere in a piece is
  redacted, keeping a file extension after it (`<jwt>.m3u8` shows as `REDACTED.m3u8`). JWTs
  are looked for in runs of base64url characters and dots, so any other byte ends a run: a
  decoded `/` or `\`, which a server that decodes `%2F` or `%5C` reads as a path separator
  (`/job%2F<jwt>/` shows as `/job%2FREDACTED/`), a `?`, a space. A decoded `/` does not end a
  path parameter's value, because base64 values are often written with `%2F` and their tail
  would show. A segment with nothing redacted keeps its exact spelling.
- JWTs inside a run: text of the same bytes can sit against a token (`/_<jwt>/`,
  `/<jwt>.playlist/`, two tokens joined by `_` or `.`), so the whole run is never what is
  judged. Every stretch shaped like a JWT is redacted: from the first `eyJ` of a dot-separated
  part to the end of the part two dots on, when the part between is not empty. A header may
  follow other text in its part, and a signature cannot be told from base64url text after it,
  hence those bounds. Every part with an `eyJ` and two parts after it starts a stretch,
  payloads included (a payload is a JSON object too and starts the same way), and overlapping
  stretches merge, so neither a false start before a token nor a second token joined to it
  can leave part of one showing. The one exception keeps records readable: a last part of at
  most five letters and digits after a complete JWT is its file extension, because no real
  signature is that short (HMAC-SHA-256 takes 43 characters). Each part is searched once, so
  the work stays linear in the segment. The cost is the other way: a word with `eyJ` inside
  it followed by two dotted parts (`keyJar.v2.tar`) is redacted too, and a run such as
  `<jwt>.playlist` loses its suffix along with the token.
- User information and fragments are dropped, and reqwest errors are formatted only after
  `without_url()`.

What the rules cannot recognise is a token that is a whole path segment of no particular
shape (`/a1b2c3d4/`), or one in the host name. An endpoint whose CDN works that way should get
its token from a credential scheme at request time, so the stored URL holds none; if that is
not possible, it needs a redaction rule of its own, decided when such a stream appears.

**The way back (Copy full URL).** Records keep only redacted URLs (owner decision 20), so an
operator who needs one whole asks the server: `POST /api/v1/endpoints/{id}/full-url` with the
URL as the request log shows it. The server puts each hidden piece back from the endpoint's own
stored URL, at view time, and only from the place that holds it
(`stonefly_application::monitoring::fill_url`, beside the server's record scrubber):

- the URL must be on the endpoint's scheme, host and port; a redirect to an edge has pieces of
  its own, so it is refused;
- a path segment holding `REDACTED` takes the endpoint's segment at the same position, when
  every segment up to the last one filled is the endpoint's as redacted. A URL relative to the
  endpoint's keeps its directory, so renditions and segments under it are filled; the
  endpoint's own file name comes back only into the endpoint's URL itself;
- a query part takes the endpoint's whole query when the query shown is it as redacted, or else
  the one part of it that redacts the same way. A part whose name the auth profile's credential
  sets is refused: the credential replaces it on the wire, and its values are write-only. Names
  come from the profile's clear summary; the sealed values are never opened. The caller chooses
  the text, so the work stays linear in it and the answer is bounded by it: the endpoint's query
  is indexed once, each part shown is one lookup, a query of more parts than an endpoint's URL
  can hold (`PlaybackUrl::MAX_LEN`) is refused before any is read, and a fill that would grow
  past the query shown and the endpoint's query together (only a query asking for one long piece
  over and over does) is refused as it grows;
- last, these redaction rules, through the application's `UrlRedaction` port, must turn the
  result back into the URL shown, exactly. That proves the copy is a URL its record could show,
  not that it is the URL that was requested. A fill the rules would show otherwise is refused,
  whatever caused it: a drift between the fill and the rules, an edited record, or a piece only
  a scrub hid (a credential's value found in a path). The redaction tests check the way back for
  every case they hold. A fill the rules show the same way passes, so a token swapped for
  another of the same shape is not detected.

Every refusal is a 422 on `url` that names the part by position, never by its text. What no rule
can see is a URL a ladder lists with a token of its own where the endpoint's URL holds one that
redacts alike: it gets the endpoint's. The console knows a copy went through the server, because
the URL it sent held `REDACTED`, so after such a copy it says that the hidden pieces came from
the endpoint's URL and that a token of the request's own would not be in it. The route reveals
nothing `channels:read` does not already show (the endpoint's URL whole, decision 9), so that is
its permission until Phase 3 gives reveals their own (`endpoint_urls:reveal`) and an audit entry
each. Copy full URL assumes the default redaction, every query value hidden (the server wires
`Redaction::new()`, and `keep_query_values` is used only in tests today), so when an endpoint can
opt in to keeping query values the fill must take that endpoint's redaction, or every fill of
its URLs is refused as not exact.

**Rendition keys.** A rendition is named by its key wherever it appears: in the agent's reads,
samples and ladder lists, in `probe_polls`, `segment_samples` and the endpoint's stored memory,
in check reasons, and in what the API returns. The key is not a URL and never goes through
`Redaction`, so it must hold no secret by construction. It was first the URI the ladder lists,
without its query, which kept a token in the path: a BLIVE ladder may list
`https://<cdn>/<job>/<region>/<account>/<pathmap JWT>/720p/index.m3u8`, or a relative
`<jwt>/720p/index.m3u8`, and the JWT has no expiry. `RenditionKey::from_uri`, in the domain
crate, is now the one place a key is made from a URI, for a listed rendition (`ladder_entries`,
so the ladder's list and the reads cannot drift) and for an endpoint URL read as its only
rendition (`direct_key`, its last segment only):

- The key is the last two path segments (`720p/index.m3u8`): the scheme, host, query, fragment
  and every earlier segment are left out. Tokens sit before a rendition's own name in every
  layout seen, so they are left out whatever their shape, the unrecognisable ones included,
  and two segments still tell a ladder's renditions apart in the layouts packagers use.
- A kept segment that may carry a credential is replaced, keeping a file extension of up to
  five lower-case letters and digits: one that holds `eyJ` once percent-decoded becomes
  `REDACTED` (`<jwt>.m3u8` reads `REDACTED.m3u8`); one longer than 64 characters, or with a
  control character, too, because the opaque tokens no shape rule finds are long and no
  rendition name is; one with `=` keeps a plain name and becomes `name=REDACTED`. This is
  stricter than redaction, which looks for a whole JWT: a key loses only readability (a
  segment named `keyJar` reads `REDACTED`), so the simpler rule is the safer one.
- Two renditions of one ladder whose keys would be equal (they differ only in a token, or
  before their last two segments) are told apart by a number in ladder order:
  `REDACTED/low.m3u8`, then `REDACTED/low.m3u8 (2)`. The same URI listed twice is still one
  rendition. The rule depends on nothing a reload changes but the ladder's order, so a token
  minted per request leaves every key as it was; a digest of the URI would not.
- The agent's spec warnings never quote free text from a playlist longer than 16 characters
  or holding `eyJ`: a broken attribute list quoted whole would carry the URI in it. Quoted
  text that short cannot be a JWT.
- Ingestion takes every reported key in the form an agent makes it (`RenditionKey::reported`):
  an agent's own keys come back unchanged, and a key that holds a URL or a token (an older
  agent, or a bug) is stored without it, the same in the ladder's list, the read and the
  sample. A second guard behind the agent's own, at no cost to the report.

A key's meaning changed, so `MEMORY_FORMAT` went from 3 to 4 (ADR 0015): a memory stored under
format 3 is set aside, and with it any path token its keys held. Rows of `probe_polls` and
`segment_samples` written before keep their keys until their partition is dropped; no build
before this one probed a real stream outside a development cluster, so none exist elsewhere.

**Scrubbing echoes.** Redaction recognises a secret by its shape and its place in a URL, but a
server can echo one anywhere it controls: an allowlisted response header (`server`, `x-cache`,
`via`), a redirect's `Location`, a host name a failure then quotes, an error text. So the
fetcher keeps every secret value its requests carried: each header, cookie and query value a
credential scheme sets, collected by the `OutgoingRequest` setters so no scheme can forget one
and a signing scheme's per-request values count too; the credentials alone of a header written
`<scheme> <credentials>`, as `Authorization: Bearer <t>` is, because a server may echo the
token without its scheme; and every value redaction hides in a URL the fetcher requests (path
tokens, path parameter values, redacted query values). Before the record and the failure leave
the fetch, every occurrence of one of them becomes `REDACTED` in the requested URL, each
redirect target (its host included), each recorded header value and the failure detail.
Header values are scrubbed before their 256-byte cut as well, so a secret across the cut
leaves no prefix of itself. Values stay `SecretString` from the setter to the scrub and are
wiped when the fetch ends; plain copies exist only while one value is prepared or one text
searched.

- Matching: the recorded text is percent-decoded to a fixed point, as redaction decodes it, and
  each value is matched in its decoded form, with a space also written `+` as forms write it,
  and the reverse. An echo is therefore found as sent, percent-encoded by any encoder, encoded
  twice or form-encoded. The rest of the text keeps its spelling, and overlapping or touching
  occurrences become one `REDACTED`.
- Case: letters are compared without regard to ASCII case, everywhere in the text. The URL
  parser lowercases a host name, so a credential with upper-case letters that a server echoes
  into a redirect's host (`http://<value>.test/`) is recorded, and quoted by the failure,
  lowercased; percent escapes may be written with either case of hex digits, and a server may
  change a value's case in a header too. Folding only where text may have been normalised
  (hosts) would leave the other places to an origin that uppercases what it reflects, and the
  cost of folding everywhere is small: a credential matched in another case is still that
  credential, and the short values that already garble diagnostics (a `region=eu` cookie) now
  also hide `EU`. The `REDACTED` merge below compares without case too, so a short value
  found inside a `redacted` the server wrote leaves one `REDACTED`. Non-ASCII letters are not
  folded: a header or cookie credential is ASCII by grammar, and a non-ASCII value echoed into
  a host becomes punycode, a transformation like those listed under "Not matched".
- Time: each kept form is searched for in one pass over the text (Knuth, Morris and Pratt),
  and the occurrences are merged in one more, so scrubbing is linear in the text for each
  form, however long a credential is or however often the text nearly matches it; comparing
  each value at every position would take the product of the two lengths, and a server
  chooses the text.
- Length: a value a credential scheme set is scrubbed whatever its length (only an empty one
  is skipped). The scheme declared it a credential, and a six-character query or bearer token
  is no guess away: a minimum would record it verbatim the moment an allowlisted header
  echoed it. A value redaction only hid is scrubbed from 8 bytes: redaction hides every query
  value of an endpoint that keeps none, and most are flags, regions and renditions (`eu`,
  `720p`, `true`), common inside ordinary header values and URLs, so scrubbing them would
  garble the diagnostics the record exists for. A short scheme value garbles them the same
  way (a `region=eu` cookie in an auth profile hides every `eu` in that endpoint's records),
  which is the price of never showing a credential. `REDACTED` is then longer than what it
  replaces, so header values are cut after every scrub, the final pass included. And once a
  text holds a match, every `REDACTED` already in it is hidden with it, so a short value found
  inside or across one (`ACT` in a redacted query value) leaves one `REDACTED`, never pieces.
- No minimum at the source either: the `static` builders and the auth-profile validation of
  PR 1.3 accept any non-empty value. Refusing short values there was considered and left out.
  It would refuse non-secret companions an auth profile is the only home for (a `region=eu`
  cookie); it would have to match in both places, or a saved profile would fail on the agent
  instead of when saved; and it would not bind a scheme of another kind. Every scheme's
  values reach the scrub, so that is where short values are handled.
- Not matched: transformed echoes. Base64 is the cheapest to add for a value echoed alone, but
  inside a larger encoded blob it takes every value at three alignments in two alphabets, and
  it would still leave hex, JSON and HTML escapes and hashes. The recorded
  headers are cache and server diagnostics, where CDNs do not transform request credentials,
  and an origin that does is one to stop sending credentials to. Also not scrubbed: host names
  in the resolver's debug log (it serves the shared connection pool and does not know which
  fetch asked), and the body, which is the payload the probe parses and which `Debug` shows as
  a length only.

**Credentials.** A `CredentialScheme` port adds credentials to each request, and
`CredentialKind` names the kinds (endpoints store the name, agents advertise the kinds they
support). `CredentialSpec::into_scheme` is the one place a kind is registered. The first kind,
`static`, holds headers, query parameters, cookies and a bearer token as `SecretString`,
validated when built so a bad profile is refused when it is saved. A scheme can only add
headers, cookies and query parameters; it cannot re-point a request, because CDN tokens are
bound to their host. Every scheme, of any kind, adds them through the setters of
`OutgoingRequest`, and those setters, not each scheme's own checks, refuse what no credential
may set:

- a header the fetcher owns: framing and connection headers, `Proxy-Authorization`, `Host`
  (hyper sends a `Host` it is given instead of the checked URL's, so the server at the checked
  address would route the request to another virtual host) and `Accept-Encoding` (negotiated
  by the decompression the body caps rely on); `Expect`, which no GET needs; or a header that
  routes the request, the forwarding, rewrite and method override headers some CDNs and
  origins honour (`Forwarded`, `X-Forwarded-Host`, `X-Original-URL`, `X-HTTP-Method-Override`
  and their kin), which could send the request and its credential to another site, path or
  method than its URL names. The list is the auth-profile validation's own (`RESERVED_HEADERS`
  in the domain crate), plus `Cookie`, so the two cannot drift: the fetcher's copy had kept
  only the headers it owns;
- a `Cookie` header written by hand: cookies go through `set_cookie`, which holds names and
  values to RFC 6265, so a value cannot carry cookies of its own, and keeps one `Cookie`
  header;
- a name outside the auth-profile grammar of PR 1.3. The domain crate holds that grammar once
  (`check_header_name`, `check_cookie_name`, `check_query_name`), and both the auth-profile
  validation and these setters call it, so every setter takes a name a saved profile holds,
  and no scheme of another kind can set a name a profile could not hold: header and cookie
  names are RFC 9110 tokens of 1 to 128 bytes, and a query name is 1 to 128 characters with
  no `&`, `=`, `#` or control character. Records keep query names as written (names are not
  secret, and the API shows them so an operator can tell profiles apart), so a name that could
  carry a value (`token=<secret>`, `a&sig=<secret>`) would put the value in the record;
- a name that holds a JWT, looked for as redaction looks for one in a value (percent-decoded,
  anywhere in the name) and with its `eyJ` in any case, since a header name reaches the setter
  lowercased. Such a name is a credential in the wrong place, and the record would show it.
  The auth-profile validation does not refuse it yet, so a profile holding one is accepted
  when saved and fails as `Blocked`, naming the kind of name, on its first probe; refusing it
  when saved changes what PR 1.3 accepts and belongs with a change to that validation. A
  secret name of no recognisable shape cannot be refused by any grammar: names are not secret
  by the port's contract, and the scrub does not take them, because the names a scheme sets
  (`token`, `session`) are ordinary words it would hide from every record;
- a query parameter the scheme does not list in `secret_query_names`. Redaction knows only the
  listed names, so a server that echoed an unlisted parameter in a redirect would have its
  value recorded on an endpoint that keeps query values. The check runs where the fetcher
  applies the credentials, against the scheme's own list.

A refused setter hands the error to the scheme, which passes it on from `apply`, and the
request remembers it too, so a scheme that ignores the error still has its request refused.
Either way nothing is sent and the fetch fails as `Blocked`, with a detail that names the
scheme's kind and the refused field, never a value: a request the scheme did not mean to make
would otherwise read as a stream fault, such as a 403 for a missing header. A name that fails
its grammar or holds a JWT is not quoted either, only its kind: it may be anything, a value
written where the name belongs included (`session=<token>` passed as a cookie name), and the
setter that refused it kept nothing for the scrub to find. A query credential replaces every
parameter of its name, after an `&` or a `;`: the setter and redaction cut the query with one
splitter, so a stale token after a `;` cannot be sent beside the new one. Every other part
keeps its bytes and the separator written after it, so a CDN signature over them survives;
empty parts are dropped, and the new parameter goes last. Values are marked sensitive on the
wire, and `Debug` shows names only. `CredentialScheme` is deliberately not `Debug`: a scheme of
another kind could derive its `Debug` over the secrets it holds, so nothing can format a scheme
object, and a request shows its scheme by `kind()` alone. Credentials are sent while the
redirect chain stays on the endpoint's origin; once it leaves, they are not sent again for the
rest of the chain, even if it comes back.

**Trusting a test origin.** The TLS tests need the fetcher to trust a throwaway certificate
authority. `FetcherBuilder::trust_only_test_root` exists only under the crate's
`test-tls-root` feature, which only the crate's dev-dependency on itself enables. It replaces
the platform's roots rather than adding one, so a build that enabled the feature by mistake
would fail every real host instead of trusting more.

## Consequences

Every case of plan task 1.2.1 is an end-to-end test through the fetcher against a local server
that misbehaves: redirects to loopback, `[::1]`, `[::ffff:...]`, 169.254.169.254 and decimal,
hex and octal spellings; private literals; DNS answers that are private or flip to private;
oversize, trickled and compression-bomb bodies; a server that never answers; a TLS handshake
that never finishes; redirect loops and chains; and a redirect from https to http, served by an
HTTP/2 origin behind TLS. One substitution: the test servers listen on 127.0.0.1, which the
tests allowlist as kind allowlists the fake origin, so loopback is exercised as 127.0.0.2; unit
tests of the policy and the resolver refuse 127.0.0.1 and `::ffff:127.0.0.1` themselves under
the default policy. The client settings have end-to-end tests too: proxy variables are set on a
child run of the test binary (setting them in-process needs the unsafe `std::env::set_var`) and
the proxy must see no connection, and a refused HTTP/2 stream must reach the origin once. The
downgrade guard, the proxy setting, the retry setting, the IPv6 rule, the reserved-header
check, the request's memory of a refusal, the declared-name check, the configured NAT64
prefixes and the u-octet skip were each removed in turn and their tests seen to fail. The
setters are tested to take a name exactly when an auth profile does, over names at and past
each length limit and the characters the grammars treat apart, and to refuse a name holding a
JWT as written, after a prefix, percent-encoded and upper-cased; the shared grammar at each of
the three setters, the JWT check at each, its search in any case, and the reserved-header list
shared with the auth-profile validation were each removed in turn and their tests seen to
fail. The
policy's NAT64 tests take their vectors from RFC 6052's own examples and cover every prefix
length with private and public addresses embedded. Redaction's JWT scan is tested with
prefixes, long suffixes, several tokens in one segment, ordinary file names and a half-megabyte
segment; finding a header after a prefix, merging overlapping stretches, the extension
exception, its condition and the empty-payload check were each removed in turn and their tests
seen to fail. The crate holds a 90% line-coverage floor in CI, as the rule crates do.

The secret test of task 1.2.2 here fetches with credentials through success, an error status, a
refused redirect, a timeout and a network failure, and finds no secret value in any record,
failure, `Debug` output or request, nor does a scheme whose own `Debug` prints its token, or
one that writes its token where a cookie name belongs. A reflecting origin then echoes every
credential value, as sent, percent-encoded, form-encoded and encoded twice, into recorded
headers (one across the cut), a redirect's path and query, a host name that does not resolve
and a refused redirect, and a path JWT and a path parameter's value into a header; none reaches
the record or the failure. The same holds for six-character header, query, cookie and bearer
values and a two-character cookie, and for values with upper-case letters echoed into a
redirect's host (which the URL parser lowercases), into headers lowercased and uppercased, and
percent-encoded with lower-case hex. Scrubbing itself, the scrub before the header cut, keeping
the values redaction hides, the final pass over the record and the failure, the absence of a
minimum for scheme values, the minimum for values redaction hides, the merge with an earlier
`REDACTED`, the second cut, showing a scheme by its kind and leaving a refused name unquoted
were each removed in turn and their tests seen to fail, and so were folding the case of the
text, of the kept values and of the `REDACTED` merge. The search is checked against a
comparison at every position over every short text of a small alphabet, and a megabyte of one
letter against two 100 KB values that match it everywhere or nearly is scrubbed in a fraction
of a second. The other half of task 1.2.2, that a
serialized observation never holds a secret, lands with PR 1.4, which defines the observation.
Records and `RedactedUrl` will need serde then, and the rule that only `Redaction` makes a
`RedactedUrl` must survive it: a `Deserialize` implementation would be a second way to make
one. PR 1.4 decides whether the type deserializes at all or only serializes.

With no retries, a single reset connection is recorded as a failed read. The checks already
wait for two failures in a row before warning (ADR 0012), which is where that tolerance
belongs. With connection reuse, a DNS change reaches the agent only on a new connection, as it
does a player.

What a record cannot show yet: the split of a request into DNS, connect and TLS time (reqwest
offers no hook; a hickory resolver and a connector layer could add them), and the TTL of a DNS
answer. Both are reasons to put hickory behind `HostResolver`, and neither changes the guard.

A CDN whose tokens expire needs a signed-URL kind: a new `CredentialKind`, a `CredentialSpec`
variant and its adapter, with the fetcher unchanged. Revisit the redirect limit, the body caps
or the bound on concurrent lookups when a real stream or a measurement needs more, and record
the reason here.
