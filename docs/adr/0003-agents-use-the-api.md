# 0003. Agents talk to the control plane over HTTPS, never to the database

- Status: accepted
- Date: 2026-11-23

## Decision

Probe and analyze agents register, receive assignments and send observation batches through
an authenticated HTTPS API. They hold no database credentials and no database code.

## Consequences

One write path, credentials in one place, and the same agent runs in the home cluster, in
another region, or inside a customer network. When the API is unreachable an agent buffers a
bounded window and retries. A low-volume JSON protocol does not justify a second API style
such as gRPC.
