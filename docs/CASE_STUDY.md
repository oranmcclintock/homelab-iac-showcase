# Case study: Zero-touch GitOps platform and Rust control plane on constrained hardware

- Role: Platform Engineer / Systems Engineer (solo owner)
- Stack: Kubernetes (K3s), ArgoCD, Argo Rollouts, Terraform, Ansible, Rust (`kube-rs`, `tokio`, `proptest`), CloudNativePG, Vector, VictoriaLogs, Prometheus, Kyverno CLI, k6, Cosign, CycloneDX, GitHub Actions
- Hardware envelope: Single-node Dell OptiPlex (12.6 GiB usable RAM) running Proxmox VE + Ubuntu 22.04 LTS VM

## Problem

Running a Kubernetes platform on a 12.6 GiB host exposes every inefficiency in default cloud-native tooling. A standard stack with in-cluster Kyverno webhooks, Grafana Loki, Chaos Mesh, and per-app Postgres deployments consumes 2-3 GiB of idle RAM before user workloads start. On top of memory pressure, the platform needed:

- Zero inbound home-router port forwarding while still serving 4 public HTTPS apps and 35 ArgoCD-managed applications.
- Reproducible bare-metal recovery without plaintext secrets in a public Git repository.
- Automated policy enforcement, supply-chain signing, and canary latency verification without paying for managed cloud infrastructure.

## Architecture and engineering decisions

Each major subsystem follows strict memory budgets and deterministic GitOps reconciliation (documented in `docs/adr/0001` through `docs/adr/0005`).

### 1. Four-wave GitOps and zero-touch bootstrap
Terraform (`bpg/proxmox`) provisions the Ubuntu VM with `cloud-init` Tailscale join, then triggers GitHub Actions (`deploy.yml`) over Tailscale SSH. Ansible hardens the host (UFW, `fail2ban`), installs K3s, updates Cloudflare split-horizon DNS (`*.homelab.example.com` -> Tailscale CGNAT IP), and bootstraps ArgoCD. ArgoCD reconciles 36 applications (`Synced & Healthy`) across four sync waves (`-2` Sealed Secrets, `-1` cluster secrets and core infra, `0` Authelia OIDC/ForwardAuth and databases, `1` workloads) with `prune: true` and `selfHeal: true`.

### 2. Zero-RAM CI policy gate and 3-node HA verification
Instead of running admission webhooks inside the 12.6 GiB node, enforcing CI Policy Gates (`.github/workflows/ci.yml`) run on every PR using `trivy`, `kyverno` (`policies/disallow-latest-tag.yaml`, `disallow-privileged.yaml`, `require-resources-and-probes.yaml`), `kubeconform`, `terraform`, `gitleaks`, `cosign`, and `k3d` HA checks at 0 MiB cluster RAM cost. New workloads scaffold from `templates/k8s-app-standard/`. High-availability and failover behavior are tested in CI (`ha-e2e.yml`) on an ephemeral 3-node `k3d` cluster so multi-node scheduling and rollout logic stay verified even though home production is single-node.

### 3. Low-footprint observability and database DR
Log aggregation uses Rust `Vector` (16 MiB live RSS) shipping to `VictoriaLogs` (2 MiB live RSS) alongside `kube-prometheus-stack`, an ArgoCD `ServiceMonitor`, GitOps drift and capacity/OOM alerts, GitOps-provisioned Grafana dashboards (`grafana_dashboard: "1"`), and 29 Blackbox HTTP/TLS probes routing alerts to Telegram. Public telemetry on `status.homelab.example.com` is updated every 15 minutes by the `status-metrics-refresh` CronJob. CloudNativePG (49 MiB live operator RSS) runs `pg-shared` (PostgreSQL 16.8) hosting 5 consolidated production app databases (`gitea`, `finance_db`, `ocnoted_db`, `ocnoted_erp_db`, `sparkyfitness_db`) with `ContinuousArchiving=True`, automatic nightly Cloudflare R2 backups (`barmanObjectStore`, `pg-shared-daily-r2`), and a monthly `dr-gameday-verify` CronJob. A live PITR recovery drill into an ephemeral `pg-restore-test` cluster from R2 completed in 82 seconds and verified query readiness via `psql`.

### 4. Rust platform operator, edge gateway, and progressive delivery
Custom cluster reconciliation (`rust-platform-operator` on `kube-rs`, enforcing CNPG `Backup` RPO against `max_rpo_secs` with `finalizer`, Kubernetes `Event`s, `/readyz`, and JSON logs) and edge request handling (`rust-edge-gateway` on `tokio`/`axum`, with bounded `mpsc` async sink, per-`source` rate limiting with `Retry-After`, Prometheus latency histogram, graceful `SIGTERM` drain, and W3C `traceparent`) are written in Rust with `proptest` property-based tests covering token-bucket invariants. Both services run live in `platform-rust` under `restricted` Pod Security Admission and default-deny `NetworkPolicy` rules, scraped by Prometheus (`3/3 up`) via `ServiceMonitor` resources, and verified with `k6` `constant-arrival-rate` steady and burst load tests. `argo-rollouts` (41 MiB live RSS) manages canary delivery for `rust-edge-gateway` with Prometheus-backed `AnalysisTemplate` gates. The release pipeline (`rust-release.yml`) builds minimal static musl images on `distroless:nonroot`, generates CycloneDX SBOMs via `syft`, and signs and attests artifacts with keyless Cosign.

## Live and verified metrics (2026-12-14 cluster snapshot)

| Area | Verified metric / state |
| --- | --- |
| GitOps footprint | 35 ArgoCD applications (1 root + 34 child) `Synced` and `Healthy` across 4 deterministic sync waves |
| Alerting hygiene | 0 active Alertmanager alerts (only `Watchdog`) |
| Policy enforcement | Enforcing CI Policy Gates (`trivy`, `kyverno`, `kubeconform`, `terraform`, `gitleaks`, `cosign`) passing at 0 MiB cluster RAM; `templates/k8s-app-standard/` |
| Logging overhead | Vector 16 MiB RSS + VictoriaLogs 2 MiB RSS (`kubectl top pod`) |
| Database DR (CNPG + R2) | `pg-shared` hosts 5 consolidated production app DBs (`gitea`, `finance_db`, `ocnoted_db`, `ocnoted_erp_db`, `sparkyfitness_db`), `ContinuousArchiving=True`, automatic nightly R2 backups, live 82-second PITR recovery drill |
| Rust workloads (`platform-rust`) | `rust-platform-operator` (1/1) and `rust-edge-gateway` (2/2) live (`< 2 MiB` RAM total), Cosign-signed, Prometheus `3/3 up` |
| Live k6 gateway latency | `k6` `constant-arrival-rate` steady + burst verified; sub-millisecond median (`0.44 ms`), `1.42 ms` p95, `3.04 ms` max against `/v1/events` (`50 ms` p99 SLO) |
| Public status telemetry | `status.homelab.example.com` live with automated 15-minute Prometheus refresh CronJob (`status-metrics-refresh`) |
| Network exposure | 0 inbound router ports; 4 explicit `cloudflared` public routes; 29 Blackbox probes |

## Trade-offs and lessons learned

- Shifting Kyverno to CI saves 400-800 MiB of RAM and avoids single-node webhook deadlocks during K3s restarts, but relies on ArgoCD `selfHeal: true` to revert manual `kubectl` drift.
- Consolidating Postgres under CNPG lowers memory overhead and enables continuous R2 PITR, but increases shared blast radius, making per-database connection limits and Prometheus alerting mandatory.
- Running a 3-node `k3d` HA suite in GitHub Actions catches scheduling, PDB, and rollout bugs that a single-node homelab cannot reproduce locally.
