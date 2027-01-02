# Homelab GitOps platform

Single-node Kubernetes (K3s) platform running on a Dell OptiPlex (4 vCPU, 12.6 GiB usable RAM) under Proxmox VE. Terraform provisions the Ubuntu 22.04 LTS VM, Ansible hardens the host and bootstraps Tailscale, K3s, and ArgoCD, and ArgoCD reconciles 35 applications (1 root App-of-Apps plus 34 child manifests) across four sync waves.

Every architectural choice in this repository is shaped by the 12.6 GiB RAM ceiling and a zero-cloud-spend constraint. Instead of running heavy in-cluster admission webhooks, Loki, or per-app Postgres containers, policy enforcement runs in GitHub Actions at 0 MiB cluster RAM, logging uses Rust Vector and VictoriaLogs, five application databases share one CloudNativePG cluster backed by Cloudflare R2, and two custom Rust services handle RPO guarding and rate-limited event ingestion in a restricted namespace.

## Architecture

```mermaid
flowchart LR
    subgraph Ingress["Ingress and Identity"]
        TS["Tailscale Split-Horizon DNS<br/>*.homelab.example.com -> CGNAT IP"]
        CF["Cloudflare Tunnel<br/>4 Public Hostnames"]
        TR["Traefik Ingress<br/>Cloudflare DNS-01 TLS"]
        AU["Authelia<br/>OIDC + ForwardAuth"]
    end

    subgraph GitOps["GitOps Control Plane"]
        GH["GitHub + Actions CI<br/>Policy Gate, Cosign, k3d HA"]
        AR["ArgoCD App-of-Apps<br/>Waves -2 -> -1 -> 0 -> 1"]
    end

    subgraph Cluster["K3s Node (12.6 GiB OptiPlex)"]
        PR["platform-rust (restricted PSA)<br/>rust-platform-operator + rust-edge-gateway"]
        AP["Workload Stack<br/>34 Child Apps + Argo Rollouts"]
        PG["CloudNativePG (pg-shared)<br/>5 Consolidated App DBs"]
    end

    subgraph Ops["Observability and DR"]
        OB["Prometheus + Alertmanager<br/>Vector + VictoriaLogs (logs.homelab.example.com)"]
        R2["Cloudflare R2 (~1.1 GiB)<br/>CNPG WAL/PITR + Restic 7d"]
    end

    GH -->|"GitOps Poll"| AR
    AR --> PR
    AR --> AP
    AR --> PG
    TS --> TR
    CF --> AP
    TR --> AU
    AU --> AP
    AP --> PG
    PR --> OB
    AP --> OB
    PG -->|"Continuous WAL + Daily Backup"| R2
    AP -->|"Nightly Restic (Media Excluded)"| R2
```

## Key engineering trade-offs

Running 35 applications on one 12.6 GiB host forces concrete trade-offs that are documented in `docs/adr/0001` through `docs/adr/0005`:

- Shift-left policy enforcement: Kyverno CLI (`policies/`), Trivy, Kubeconform, Gitleaks, and Terraform checks run in `.github/workflows/ci.yml` at 0 MiB cluster RAM instead of running in-cluster admission webhooks that consume 400 to 800 MiB and can deadlock single-node K3s restarts. ArgoCD `selfHeal: true` reverts manual `kubectl` drift.
- Single-node production with multi-node CI: Production runs on one OptiPlex, so `.github/workflows/ha-e2e.yml` spins up an ephemeral 3-node `k3d` cluster on GitHub Actions to verify `topologySpreadConstraints`, PodDisruptionBudget `disruptionsAllowed == 1`, `restricted` Pod Security Admission, and `kubectl drain` against the real `rust-edge-gateway` image.
- Low-memory logging and database consolidation: Log aggregation uses Rust `Vector` and `VictoriaLogs` (7-day retention capped at `3GiB` disk, exposed behind Authelia at `logs.homelab.example.com`) instead of Loki. Five production app databases (`gitea`, `finance_db`, `ocnoted_db`, `ocnoted_erp_db`, `sparkyfitness_db`) share one CloudNativePG `pg-shared` instance with continuous Cloudflare R2 WAL archiving.
- Zero inbound router ports: `ansible/deploy.yml` points the wildcard `*.homelab.example.com` A record to the node's Tailscale CGNAT IP, while Traefik obtains valid TLS certificates via Cloudflare DNS-01. Public access is limited to four explicit outbound `cloudflared` routes (`jellyfin`, `audiobookshelf`, `requests`, `sparkyfitness`); all other hostnames return HTTP 404.

## Four-wave GitOps bootstrap

ArgoCD roots at `k8s/argocd/argocd-root.yaml` with `prune: true` and `selfHeal: true`. Sync waves guarantee that secret decryption, core infrastructure, and identity come up before dependent workloads during a cold rebuild.

| Sync wave | Path | Count | Applications |
| --- | --- | --- | --- |
| Wave `-2` | `k8s/argocd/apps/infra-secrets/` | 1 | `sealed-secrets` |
| Wave `-1` | `k8s/argocd/apps/infra-secrets/`, `infra-core/` | 10 | `cluster-secrets`, `adguardhome`, `argocd-ingress`, `argo-rollouts`, `cloudflared`, `cnpg-operator`, `kube-prometheus-stack`, `monitoring-config`, `monitoring-extras`, `namespaces` |
| Wave `0` | `k8s/argocd/apps/auth/`, `apps/` | 2 | `authelia`, `databases` |
| Wave `1` | `k8s/argocd/apps/apps/` | 21 | `audiobookshelf`, `code-server`, `financial-dashboard`, `freellmapi`, `gitea`, `glances`, `grace-app`, `immich-server`, `media-stack`, `ocnoted`, `opencloud`, `portainer`, `rust-edge-gateway`, `rust-platform-operator`, `seats-checkin`, `shelfarr`, `sparkyfitness`, `status-site`, `tools`, `vaultwarden`, `windmill` |

## Rust control plane and data plane

The `platform-rust` namespace enforces `pod-security.kubernetes.io/enforce=restricted` and default-deny `NetworkPolicy` rules. Both binaries compile as static musl executables on `gcr.io/distroless/static-debian12:nonroot`, are scanned with a blocking `trivy image` gate before GHCR push, and ship with CycloneDX SBOMs and keyless Cosign signatures (`.github/workflows/rust-release.yml`).

- `rust-platform-operator/` (`kube-rs`): Reconciles `PlatformGuard` custom resources, queries CloudNativePG `Backup` objects to enforce `maxRpoSecs` (with opt-in fail-closed `requireBackups`), records Kubernetes `Event`s on state transitions, cleans up metric series via a `finalizer`, and exposes `/healthz`, `/readyz`, and `/metrics`.
- `rust-edge-gateway/` (`tokio`, `axum`, `proptest`): Ingests JSON events into a bounded `mpsc` async batching sink with retry and `edge_gateway_sink_errors_total` accounting, enforces per-`source` token-bucket rate limiting with `Retry-After` headers, exports Prometheus latency histograms (`edge_gateway_request_duration_seconds`), propagates W3C `traceparent`, and drains cleanly on `SIGTERM`. Canary delivery uses Argo Rollouts with a Prometheus-backed `AnalysisTemplate` and a dual-scenario `k6` steady and burst test (`tests/k6/edge-gateway-canary.js`).

## Observability, backups, and disaster recovery

- Metrics and alerts: `kube-prometheus-stack` scrapes cluster metrics, `argocd-metrics`, CNPG `PodMonitor`, both Rust services, and 29 Blackbox HTTP/TLS probes. Alert rules cover 99.5% multi-window SLO burn rates, GitOps drift (`ArgoCDAppOutOfSync`, `ArgoCDAppDegraded`), host RAM/disk pressure, container `OOMKilled`, and DR job failures, routed to Telegram with grouped notifications.
- Public telemetry: `status.homelab.example.com` serves live cluster metrics refreshed every 15 minutes by `CronJob/status-metrics-refresh` (atomic kubelet ConfigMap mount, zero pod restarts).
- Database DR (CloudNativePG + R2): `pg-shared` streams gzipped WAL segments continuously to Cloudflare R2 (`s3://homelab-example/cnpg-pg-shared/`) with daily `ScheduledBackup` runs and 7-day retention. A live PITR drill restoring an ephemeral PostgreSQL 16.8 cluster from R2 completed in 82 seconds and passed `psql` verification. `CronJob/dr-gameday-verify` checks cluster health and completed backup status monthly.
- PVC backups and rebuilds: `CronJob/restic-cluster-backup` runs nightly Restic snapshots to Cloudflare R2 (`--group-by paths --keep-daily 7 --prune`), excluding bulk media, ML caches, TSDBs, and hot Postgres directories so total R2 storage stays around 1.1 GiB (within the 10 GB free tier). During a full VM rebuild, `ansible/restore.yml` maps archived PVC UUIDs onto newly provisioned K3s `local-path` volumes and cleans temporary directories per PVC. See [DISASTER_RECOVERY.md](DISASTER_RECOVERY.md).

## Repository layout

| Path | Purpose |
| --- | --- |
| `terraform/` | Proxmox VE VM provisioning (`bpg/proxmox`) and `cloud-init.yaml` bootstrap |
| `ansible/` | Host hardening (UFW, `fail2ban`, kubelet GC/eviction), Tailscale, K3s (`deploy.yml`), and PVC restore (`restore.yml`) |
| `k8s/argocd/` | Root App-of-Apps manifest and 34 child `Application` definitions |
| `k8s/apps/` | Application manifests, NetworkPolicies, and CloudNativePG `pg-shared` cluster |
| `k8s/monitoring-config/` | Vector, VictoriaLogs (`logs.homelab.example.com`), Blackbox probes, SLO/drift/capacity rules, and Grafana dashboards |
| `k8s/namespaces/` | `platform-rust` restricted PSA + NetworkPolicies and cluster `PriorityClass` definitions |
| `k8s/secrets/` | Encrypted Bitnami `SealedSecret` manifests (replaced by `.example` templates in the public mirror) |
| `rust-platform-operator/` | Custom `kube-rs` RPO guard operator and unit tests |
| `rust-edge-gateway/` | Rate-limited `axum` event gateway, `proptest` invariants, and `oneshot` HTTP tests |
| `policies/` | 4 Kyverno `ClusterPolicy` manifests enforced in CI |
| `templates/k8s-app-standard/` | Policy-compliant starter scaffold for new Kubernetes workloads |
| `tests/` | `k6` canary load tests and host integration checks |
| `docs/` | Architecture Decision Records (`docs/adr/0001`-`0005`), [THREAT_MODEL.md](docs/THREAT_MODEL.md), and [CASE_STUDY.md](docs/CASE_STUDY.md) |
| `.github/workflows/` | `ci.yml`, `deploy.yml`, `rust-release.yml`, `ha-e2e.yml`, `tests.yml`, and `restore.yml` |
