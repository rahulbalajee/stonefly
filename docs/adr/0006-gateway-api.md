# 0006. Route with the Kubernetes Gateway API

- Status: accepted
- Date: 2026-11-23

## Context

ingress-nginx reached end of life in March 2026. The Gateway API is the Kubernetes successor
to Ingress and is implemented by Envoy Gateway (used on kind) and by the AWS Load Balancer
Controller (used on EKS).

## Decision

The chart ships an `HTTPRoute`: `/api` to the server, everything else to the console. The
Gateway itself belongs to the environment (Envoy Gateway on kind, Auto Mode load balancing on
EKS), not to the chart.

## Consequences

The same chart runs on kind and EKS. The operations port (`/livez`, `/readyz`, `/metrics`) is
never routed through the Gateway.
