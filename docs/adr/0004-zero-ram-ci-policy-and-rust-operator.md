# ADR 0004: Zero-RAM CI policy gate and Rust kube-rs operator

- Status: Accepted
- Date: 2026-04-12

## Context

The production K3s node runs on a Dell OptiPlex with 12.6 GiB of usable RAM hosting 27+ ArgoCD applications, Postgres, Authelia, media workloads, and Prometheus. Standard cloud-native platform stacks consume several gigabytes of idle memory before running a single user workload: in-cluster Kyverno admission webhooks (400-800 MiB), Grafana Loki + Promtail (500 MiB-1.5 GiB), Chaos Mesh (300+ MiB), and Go/Java operators with large GC heaps. On a 12.6 GiB host, that overhead triggers OOMKills and eviction cascades.

## Decision

Shift policy enforcement to GitHub Actions CI (0 MiB cluster RAM) and build custom cluster automation and observability on low-footprint Rust and Go binaries.

1. Run a 6-check CI Policy Gate (`.github/workflows/ci.yml`) on every pull request in ~30 seconds: Kyverno CLI against `policies/` (`disallow-latest-tag`, `disallow-privileged`, `require-resources-and-probes`), `kubeconform`, `trivy` config scan, and manifest validation. Cluster RAM cost: 0 MiB.
2. Replace Loki/Promtail with Vector (~16 MiB RSS) shipping structured logs to VictoriaLogs (~2 MiB RSS idle).
3. Implement custom cluster reconciliation and edge routing in Rust (`rust-platform-operator` using `kube-rs`, <15 MiB RSS; `rust-edge-gateway` with `proptest` property tests), packaged as distroless images signed with Cosign and accompanied by CycloneDX SBOMs.

## Consequences

Positive:
- Saves roughly 1.5-2.5 GiB of resident RAM compared to Loki + in-cluster Kyverno + Chaos Mesh, leaving headroom for stateful workloads.
- Policy violations fail fast in PR checks (~30s) rather than silently stalling ArgoCD sync loops in-cluster.
- Rust binaries have predictable memory ceilings with no garbage-collection spikes.

Negative:
- Shift-left CI policies do not block manual `kubectl apply` mutations that bypass Git; ArgoCD `selfHeal: true` is required to revert out-of-band drift.
- Writing and maintaining a `kube-rs` operator takes more upfront engineering effort than wiring an off-the-shelf Helm chart.

## Trade-offs

We evaluated running Kyverno admission webhooks in-cluster and deploying Grafana Loki. In-cluster webhooks add both RAM overhead and a single-node deadlock risk during K3s restarts if the webhook pod is not yet ready. Offloading policy evaluation to CI and keeping runtime components under 20 MiB each matches the hardware envelope.
