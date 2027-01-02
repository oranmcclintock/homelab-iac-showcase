# ADR 0002: Bitnami Sealed Secrets over SOPS

- Status: Accepted
- Date: 2026-04-12

## Context

This repository is public and reconciled continuously by ArgoCD (`k8s/argocd/argocd-root.yaml`). Every workload secret (database passwords, OIDC client secrets, Cloudflare API tokens, Telegram alert credentials) must live in Git in encrypted form so cluster rebuilds stay declarative and zero plaintext credentials ever enter version control.

## Decision

Use Bitnami Sealed Secrets for all Kubernetes secrets (`k8s/secrets/`) and Ansible Vault (`ansible/group_vars/all/vault.yml`) for host-level bootstrap variables.

1. ArgoCD deploys the Sealed Secrets controller in Wave `-2` (`k8s/argocd/apps/infra-secrets/`), ahead of `cluster-secrets` in Wave `-1`, `authelia` in Wave `0`, and workloads in Wave `1`.
2. Developers encrypt secrets client-side with `kubeseal` against the cluster public key and commit `SealedSecret` manifests.
3. Nightly backups (`ansible/backup.yml`) export the controller's master sealing key to `/opt/backup/sealed-secrets-key.yaml` and ship it to Cloudflare R2 via Restic so a bare-metal rebuild can decrypt existing manifests without re-sealing.

## Consequences

Positive:
- ArgoCD reconciles `SealedSecret` CRDs natively without custom `repo-server` plugins, sidecars, or `KSOPS` init containers.
- Public-key encryption allows any contributor or CI job to seal a new secret without holding the private decryption key.
- Sync wave ordering (`-2` -> `-1` -> `0` -> `1`) guarantees secrets exist before Authelia and application pods start.

Negative:
- `SealedSecret` values are opaque in Git diffs; reviewing a rotated key requires trusting the committer or decrypting offline with the backed-up master key.
- Losing the master key backup forces re-sealing every secret in `k8s/secrets/`.

## Trade-offs

We evaluated Mozilla SOPS with `age` keys and External Secrets Operator (ESO). SOPS requires patching ArgoCD's `argocd-repo-server` with a custom CMP plugin and injecting the `age` private key into the repo server, which increases upgrade friction. ESO adds an external secret store dependency (Vault or cloud KMS) and extra cluster RAM. Sealed Secrets fits inside a single lightweight controller and works with stock ArgoCD.
