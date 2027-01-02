# Homelab monorepo threat model

Trust boundaries, high-value assets, top abuse paths, and controls for the K3s cluster managed by this repository. Runtime manifests live under `k8s/`, GitOps definitions under `k8s/argocd/`, and CI/CD pipelines under `.github/workflows/`.

## System scope and assumptions

The cluster runs single-tenant personal infrastructure on K3s with ArgoCD reconciling 36 applications (`Synced & Healthy`) across four sync waves from `main` automatically (`prune: true`, `selfHeal: true`). Public services are reachable through Cloudflare Tunnel (`k8s/apps/cloudflared`), while administrative interfaces (ArgoCD, Portainer, Monitoring, Gitea) sit behind Tailscale CGNAT (`100.64.0.0/10`) and Authelia forward-auth (`k8s/apps/authelia`).

Assumptions that shape risk ranking:

- The repository is private, but a compromised GitHub token or laptop could still expose Git history.
- Cluster nodes share a single K3s control plane; compromise of a privileged pod on the node compromises host-level credentials.
- Third-party container images are treated as untrusted until pinned and constrained by Pod Security Admission.

## Trust boundaries

1. Public internet to Cloudflare Tunnel (`k8s/apps/cloudflared`): Untrusted HTTP/HTTPS traffic enters via Cloudflare edge and terminates inside `cloudflared` over outbound-only WireGuard/QUIC tunnels. No inbound router ports are opened.
2. Tailscale CGNAT to Traefik and Authelia (`k8s/apps/authelia`, `k8s/apps/argocd_ingress`): Authenticated Tailscale peers reach internal ingress routes. Traefik delegates session verification to Authelia forward-auth before forwarding requests to backend services.
3. Traefik ingress to K3s namespaces (`k8s/namespaces/platform-rust.yaml`, `k8s/apps/`): Application pods run in isolated namespaces. The `platform-rust` namespace is live with Pod Security Admission `restricted` mode and default-deny `NetworkPolicy` rules, running Cosign-signed `rust-platform-operator` and `rust-edge-gateway` pods scraped by Prometheus (`3/3 up`) and verified under `k6` `constant-arrival-rate` steady and burst load.
4. Workload pods to CloudNativePG and Cloudflare R2 (`k8s/argocd/apps/infra-core/cnpg-operator.yaml`, `k8s/apps/databases/`): Database credentials are injected via SealedSecrets (`k8s/secrets/`). CloudNativePG operator and `pg-shared` are live with `ContinuousArchiving=True`, automatic nightly Cloudflare R2 backups, 5 consolidated production app databases (`gitea`, `finance_db`, `ocnoted_db`, `ocnoted_erp_db`, `sparkyfitness_db`), and a live-measured 82-second R2 PITR recovery drill, alongside nightly Restic + `pg_dumpall` backups.
5. GitHub Actions CI/CD to GitOps and cluster (`.github/workflows/ci.yml`, `deploy.yml`, `restore.yml`): Enforcing CI Policy Gates (`trivy`, `kyverno`, `kubeconform`, `terraform`, `gitleaks`, `cosign`) validate manifests, Terraform, and container builds without running in-cluster admission webhooks, keeping cluster memory overhead at zero. New workloads scaffold from `templates/k8s-app-standard/`.

## High-value assets

- Encrypted secrets and sealing keys (`k8s/secrets/homelab-secrets.yaml`, `github-repo-creds.yaml`, `cloudflare-api-token-secret.yaml`).
- Stateful user data in CloudNativePG (`pg-shared`), Vaultwarden (`k8s/apps/vaultwarden`), Immich (`k8s/apps/immich_server`), and OpenCloud (`k8s/apps/opencloud`).
- ArgoCD reconciliation control (`k8s/argocd/`), which holds cluster-admin permissions to deploy arbitrary manifests.
- Cloudflare R2 backup buckets containing Restic snapshots and CNPG WAL segments.

## Top 5 abuse paths

### 1. Privileged container escape from a compromised public app

An attacker exploits a vulnerability in an internet-facing service behind `cloudflared` and attempts to escape to the K3s host to read kubelet credentials or other pods' volumes.

- Likelihood: Medium. Public web apps carry recurring CVE exposure.
- Impact: High. Host compromise exposes all cluster secrets and databases.
- Priority: High.
- Live controls: `platform-rust` enforces Pod Security Admission `restricted` (`runAsNonRoot`, dropped Linux capabilities, no privilege escalation, `RuntimeDefault` seccomp) via `k8s/namespaces/platform-rust.yaml`. Enforcing CI Policy Gates (`trivy`, `kyverno`, `kubeconform`, `terraform`) in `.github/workflows/ci.yml` reject privileged manifests before merge.
- Next step: Roll out `restricted` or `baseline` PSA labels to legacy namespaces in `k8s/namespaces/`.

### 2. Lateral movement from a compromised pod to databases or admin APIs

After gaining code execution inside a pod, an attacker scans cluster IPs to reach PostgreSQL, Authelia, or the ArgoCD API server.

- Likelihood: Medium. Flat pod networks allow unrestricted east-west traffic by default.
- Impact: High. Direct access to internal services bypasses Traefik and Authelia.
- Priority: High.
- Live controls: `default-deny-all` in `k8s/namespaces/platform-rust.yaml` blocks all ingress and egress by default. Only DNS (`kube-system` UDP/TCP 53), Kubernetes API (TCP 443/6443), and Prometheus scraping (`monitoring` namespace TCP 8080) are explicitly permitted.
- Next step: Add per-app egress policies for database namespaces as services migrate to `platform-rust`.

### 3. Secret exfiltration via Git history or CI logs

A developer commits a plaintext credential or a misconfigured workflow prints a secret to GitHub Actions logs.

- Likelihood: Medium. Manual YAML edits make accidental secret commits common.
- Impact: High. Leaked Cloudflare, GitHub, or database tokens grant external access.
- Priority: High.
- Live controls: All cluster secrets under `k8s/secrets/` are encrypted at rest with Bitnami SealedSecrets before entering Git, and `gitleaks` runs in `.github/workflows/ci.yml`. The public sealing key cannot decrypt ciphertexts outside the cluster.
- Next step: Rotate any token that ever touches a local shell history.

### 4. Supply-chain compromise through GitOps or CI actions

An attacker compromises a third-party GitHub Action or pushes a malicious manifest to `main`, causing ArgoCD to deploy a backdoor automatically.

- Likelihood: Low. The repository is private with a single maintainer.
- Impact: High. ArgoCD applies manifests with cluster-wide privileges.
- Priority: Medium.
- Live controls: Third-party GitHub Actions in `.github/workflows/` are pinned to full commit SHAs, use least-privilege `GITHUB_TOKEN` permissions, and run automated manifest validation and Cosign verification checks before deployment. ArgoCD syncs from a single repository (`git@github.com:oranmcclintock/homelab-monorepo.git`) with `selfHeal: true` to revert manual drift.
- Next step: Require signed commits on `main`.

### 5. Destructive data loss or ransomware against stateful databases

A rogue migration, compromised admin session, or operator error drops tables or corrupts persistent volumes in PostgreSQL.

- Likelihood: Low to Medium. Human error during schema or storage changes is more likely than external attack.
- Impact: High. Loss of Vaultwarden, Immich, or financial records is irreversible without off-cluster backups.
- Priority: High.
- Live controls: CloudNativePG operator and `pg-shared` are live with `ContinuousArchiving=True`, automatic nightly Cloudflare R2 backups, 5 consolidated production app databases (`gitea`, `finance_db`, `ocnoted_db`, `ocnoted_erp_db`, `sparkyfitness_db`), and a live-measured 82-second R2 PITR recovery drill. `rust-platform-operator` enforces CNPG `Backup` RPO against `max_rpo_secs` with `finalizer` and Kubernetes `Event`s. Nightly Restic + `pg_dumpall` backups also ship encrypted snapshots to Cloudflare R2 (`ansible/backup.yml`), with automated PVC UUID remapping in `ansible/restore.yml` and `.github/workflows/restore.yml`.
- Next step: Run scheduled quarterly PITR restore drills into an ephemeral namespace.

## Mitigation summary

| Control | Status | Location | Threats addressed |
| --- | --- | --- | --- |
| Enforcing CI Policy Gate | Live and verified | `.github/workflows/ci.yml` | Blocks privileged pods, leaked secrets, invalid manifests, and Terraform errors (`trivy`, `kyverno`, `kubeconform`, `terraform`) at 0 MiB cluster RAM |
| SealedSecrets | Live and verified | `k8s/secrets/` | Prevents plaintext credentials from entering Git history |
| Pod Security Admission (`restricted`) | Live and verified | `k8s/namespaces/platform-rust.yaml` | Blocks root containers, host mounts, and privilege escalation at the Kubernetes API server |
| Default-deny NetworkPolicies | Live and verified | `k8s/namespaces/platform-rust.yaml` | Stops east-west lateral movement; allows only DNS, K8s API, and `monitoring` scrapes |
| Nightly Restic + `pg_dumpall` to R2 | Live and verified | `ansible/backup.yml`, `.github/workflows/restore.yml` | Recovers stateful databases and PVCs from corruption, accidental drops, or node loss |
| CNPG R2 `barmanObjectStore` WAL archiving | Live and verified | `k8s/argocd/apps/infra-core/cnpg-operator.yaml`, `k8s/apps/databases/` | `ContinuousArchiving=True`, automatic nightly R2 backups, 5 consolidated DBs, 82-second R2 PITR drill verified |
| Live Rust workloads in `platform-rust` | Live and verified | `k8s/apps/rust-platform-operator/`, `k8s/apps/rust-edge-gateway/` | Cosign-signed `rust-platform-operator` (RPO guard) and `rust-edge-gateway` (rate-limited, `SIGTERM` drain, W3C `traceparent`), Prometheus `3/3 up`, `k6` steady + burst verified |
| Automated `status.homelab.example.com` telemetry | Live and verified | `k8s/apps/status-site/` | Automated 15-minute Prometheus refresh CronJob (`status-metrics-refresh`) |
| GitOps drift and capacity/OOM alerting | Live and verified | `k8s/monitoring-config/` | ArgoCD `ServiceMonitor`, drift and OOM/capacity alerts, GitOps-provisioned Grafana dashboards (`grafana_dashboard: "1"`) |
