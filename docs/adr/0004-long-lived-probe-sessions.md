# 0004. One long-lived probe session per stream, assigned by rendezvous hashing

- Status: accepted
- Date: 2026-11-23

## Context

Judging a live stream needs continuity: the last media sequence, the newest segment, and the
reload timing RFC 8216 prescribes. A queue of one-shot "probe now" jobs would move that state
into shared storage and add timing jitter to the measurement.

## Decision

Each stream is owned by one agent at a time. Ownership is computed by rendezvous hashing over
the live agents of a region and carries a generation number. When an agent disappears its
streams move within seconds. Missing data makes a stream "unknown", never "down".

## Consequences

Measurements are precise and cheap. Reassignment, not retry, handles agent failure, and the
generation number rejects late reports from a previous owner.
