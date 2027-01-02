# ADR 0003: CloudNativePG consolidation and R2 WAL archiving

- Status: Accepted
- Date: 2026-04-12

## Context

Previously, individual applications (Immich, Gitea, Windmill, and internal tools) each ran standalone Postgres deployments backed by K3s `local-path` PVCs. Nightly backups relied on `pg_dumpall` scripts inside `ansible/backup.yml` followed by Restic uploads to Cloudflare R2. That setup carried three problems: up to 24 hours of RPO between nightly dumps, duplicated Postgres memory overhead across multiple pods, and manual PVC UUID remapping during restores.

## Decision

Consolidate relational workloads onto CloudNativePG (CNPG) with continuous WAL archiving to Cloudflare R2 via Barman Cloud.

1. Deploy the CNPG operator (~49 MiB RSS) via ArgoCD to manage Postgres lifecycle, automated readiness probes, and declarative database bootstrapping.
2. Stream write-ahead logs (WAL) continuously and schedule base backups directly to an encrypted Cloudflare R2 bucket, enabling point-in-time recovery (PITR) down to the second.
3. Retain Restic only for non-database PVC data and host configuration (`/opt/backup`, `/var/lib/tailscale`).

## Consequences

Positive:
- RPO drops from 24 hours (nightly `pg_dumpall`) to seconds via continuous WAL archiving.
- Consolidating databases under CNPG reduces per-instance Postgres memory duplication and standardizes upgrades, TLS, and Prometheus metrics (`/metrics` on port 9187).
- Recovery from R2 becomes a declarative `bootstrap.recovery` spec instead of a custom shell restore script.

Negative:
- Sharing a Postgres cluster increases blast radius: a runaway query or storage exhaustion affects multiple apps unless connection limits and `pg_stat_statements` monitoring are enforced.
- Adds the CNPG operator (~49 MiB) and CRD schema management to the ArgoCD sync pipeline.

## Trade-offs

We considered keeping per-app Bitnami Postgres charts with `pg_dump` CronJobs, or running Zalando Postgres Operator. Per-app charts waste RAM on a 12.6 GiB host and lack native PITR. Zalando's operator is heavier and more complex to configure for single-node homelab storage. CNPG gives native Kubernetes CRDs, built-in Barman R2 support, and a 49 MiB operator footprint.
