# 0007. EKS in Auto Mode for the AWS environment

- Status: accepted
- Date: 2026-11-23

## Context

The AWS environment lives in a personal account during the first phases and is applied and
destroyed on demand by its owner, who pays for it. Node groups, add-ons and load balancer
controllers are work to keep current.

## Decision

EKS 1.37 in Auto Mode. AWS manages nodes, load balancing, storage and the Gateway API
controller. Terraform describes the environment; only the account owner runs `terraform
apply` and `terraform destroy`.

## Consequences

Less to maintain and a clean destroy. Auto Mode adds a per-node fee, stated in the cost
estimate of every infrastructure pull request.
