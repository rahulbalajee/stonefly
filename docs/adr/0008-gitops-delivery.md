# 0008. Workloads are delivered by GitOps; Terraform never deploys app versions

- Status: accepted
- Date: 2026-11-23

## Decision

Terraform builds infrastructure. Argo CD deploys the chart from this repository. CI builds and
pushes images to GitHub Container Registry; a pull request bumps the image tag for an
environment, and merging it is the deployment.

## Consequences

Every deployment is a reviewed commit and can be reverted like one. Images live in GHCR, so
they survive a destroyed AWS environment and CI needs no AWS credentials. At Brightcove the
images move to ECR through the standard pipeline.
