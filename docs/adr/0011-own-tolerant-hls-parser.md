# 0011. Parse HLS with our own tolerant parser behind a reader port

- Status: accepted
- Date: 2026-11-23

## Context

The probe reads every playlist of every monitored stream, several times a minute. What it needs
from a playlist is narrow: the segment list, sequence numbers, durations, program date times,
keys, the ladder's renditions. What it needs from a parser is unusual. A playlist that breaks
RFC 8216 in a way players tolerate must still be judged, and the breach must be reported with
its line ("line 14: EXTINF 6.6 rounds to 7, above the target duration 6"), because that is the
finding a NOC can hand to whoever runs the packager.

m3u8-rs, the usual crate, returns one error for the whole playlist and stops there. It has no
low-latency HLS tags, and it depends on chrono, which `cargo deny` rejects as unmaintained
(ADR 0009). Using it would mean a standing advisory exception plus our own diagnostics layer on
top anyway.

DASH arrives in Phase 6. The checks and the state machine must not change when it does.

## Decision

`stonefly-infra-media` owns manifest reading.

- `hls::parse` is our own parser: one pass over the lines, never panicking, collecting
  findings instead of stopping at the first. Findings carry a line, a severity and a stable
  code. Fatal findings are the ones a player would refuse too: not UTF-8, no `#EXTM3U`, media
  and multivariant tags mixed, no target duration, an unreadable `EXTINF`, no segments or
  variants. Everything else is a warning, and the playlist is used. At most 100 findings are
  kept per playlist, plus a count of the rest.
- Numbers follow the grammar of RFC 8216 section 4.2, not Rust's parsers, which also accept
  `+6`, `6e0` and `inf`. A tag value outside the grammar that still reads as a number is used
  with a warning, as players use it; an attribute value outside it is reported and dropped.
- Unknown tags are ignored, as RFC 8216 section 6.3.1 tells clients to. Low-latency tags are
  recognised (`EXT-X-PART-INF`, `EXT-X-SKIP`) so delta playlists number their segments right;
  parts themselves are not read.
- The parser's model renders back to text. The round trip (`parse(render(p)) == p`) is a
  property test, and the fake origin of PR 1.2 serves playlists rendered from the same model.
- `ManifestReader` is the port: bytes in, a `Manifest` out (a `LadderSnapshot` or a
  `RenditionSnapshot` from the domain), or `Unreadable`, which becomes an invalid read.
  `reader_for(ManifestFormat)` is the one place a format is registered. Readers are pure: no
  I/O, no clock, no state.
- Ladder and rendition snapshots both carry the tolerated breaches, so `ManifestInvalid` can
  warn about either.
- A rendition snapshot lists where the playlist says its timeline breaks (`TimelineBreak`: the
  first segment after the break, and how far the timestamps jump across it when both sides are
  timestamped), which the HLS reader takes from `EXT-X-DISCONTINUITY` and
  `EXT-X-PROGRAM-DATE-TIME` and a DASH reader will take from period boundaries. The live edge
  uses it to tell a signalled clock step from a stream falling behind (ADR 0012).

## Consequences

About 1,300 lines of parser to maintain (2,800 with its tests), covered by the RFC 8216 section 8 examples,
a table of every finding with its line, the round-trip property and an arbitrary-bytes property.
New tags are a match arm. DASH is a second `ManifestReader` and a `ManifestFormat` variant; the
checks see the same snapshots. The dash-mpd crate has the same chrono problem, so Phase 6 faces
this choice again.
