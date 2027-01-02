# ADR 0005: Argo Rollouts canary delivery and k6 latency gate

- Status: Accepted
- Date: 2026-04-12

## Context

Standard Kubernetes `Deployment` rolling updates only verify pod readiness probes before shifting 100% of traffic to a new revision. A regression in `rust-edge-gateway` or a backend service that passes `/healthz` but introduces tail-latency spikes or elevated 5xx rates under load will reach all users before Prometheus alerts fire.

## Decision

Adopt Argo Rollouts for progressive canary delivery paired with automated k6 load and latency verification gates.

1. Replace plain `Deployment` resources on critical edge and API workloads with Argo `Rollout` manifests defining stepped traffic weights (for example 20% -> 50% -> 100%) and pause intervals.
2. Run k6 scripts as an automated analysis gate during canary progression and in CI (`ha-e2e.yml` against a 3-node `k3d` HA cluster), enforcing strict p95/p99 latency and error-rate thresholds.
3. Configure automatic rollback if the k6 threshold check or Prometheus `AnalysisTemplate` metric query fails during any canary step.

## Consequences

Positive:
- Latency regressions and error bursts are caught at 20% traffic or in the 3-node `k3d` CI environment before full promotion.
- Rollbacks happen automatically without waiting for manual `kubectl rollout undo` or Telegram alert triage.
- k6 scripts serve as both pre-merge CI regression tests and live canary verification.

Negative:
- Running canary pods alongside stable pods briefly increases memory and CPU usage during a rollout, which requires explicit resource requests and limits.
- Developers must use `kubectl argo rollouts` (or the ArgoCD UI) to inspect and promote paused rollouts instead of standard `kubectl rollout status`.

## Trade-offs

We considered Flagger and plain Kubernetes rolling updates with post-deploy smoke tests. Flagger requires tighter coupling to a specific service mesh or ingress provider and adds another controller abstraction on top of ArgoCD. Argo Rollouts integrates natively with the existing ArgoCD control plane and supports both Traefik traffic splitting and Prometheus/k6 analysis templates.
