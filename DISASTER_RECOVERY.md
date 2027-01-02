# HomelabExample disaster recovery runbook

Architecture: Proxmox VE, Ubuntu 22.04 LTS (`jammy`), K3s, ArgoCD App-of-Apps, Bitnami Sealed Secrets, Ansible Vault, and Restic to Cloudflare R2.

This runbook covers rebuilding the `homelab-example` K3s node from scratch after hardware failure, disk loss, or VM migration.

## Prerequisites

- Access to the Proxmox VE host (or bare-metal machine) and this GitHub repository.
- GitHub Actions repository secrets configured: `TAILSCALE_AUTHKEY`, `SSH_PRIVATE_KEY`, `SERVER_USER`, `SERVER_HOST`, `BECOME_PASSWORD`, and `ANSIBLE_VAULT_PASSWORD`.
- Offline or R2-archived copy of the Sealed Secrets master key (`/opt/backup/sealed-secrets-key.yaml`).
- External USB drive or network share holding the excluded bulk media libraries (Immich library and media stack data).

## 1. Bare-metal or Proxmox VM rebuild

1. Provision a fresh Ubuntu 22.04 LTS (`jammy`) VM via Terraform (`terraform/main.tf` with `bpg/proxmox`) or install Ubuntu 22.04 LTS directly on bare metal.
   - When using Terraform, `cloud-init.yaml` installs Tailscale, joins the tailnet, and dispatches the `Deploy Homelab GitOps` workflow automatically.
2. If rebuilding manually without Terraform, confirm SSH access and verify the host entry in `ansible/inventory.ini`.
3. Trigger the **Deploy Homelab GitOps** workflow in GitHub Actions (or run `ansible/deploy.yml` directly):
   ```bash
   ansible-playbook -i ansible/inventory.ini ansible/deploy.yml \
     --extra-vars "ansible_user=<user> ansible_become_pass=<pass> tailscale_authkey=<key>"
   ```
   This installs UFW, `fail2ban`, `unattended-upgrades`, Tailscale, K3s, and updates Cloudflare DNS (`*.homelab.example.com` to the node's Tailscale IP and the 4 public `cloudflared` CNAME records). It also runs `ansible/backup.yml` to install Restic and create `/opt/scripts/.backup.env`.

## 2. Restore the Sealed Secrets master key before ArgoCD syncs

ArgoCD reconciles `k8s/argocd/apps/infra-secrets/sealed-secrets.yaml` in Wave `-2` and `k8s/secrets/` in Wave `-1`. If the controller generates a new keypair before the archived key is present, decryption of every `SealedSecret` in `k8s/secrets/` will fail.

1. Retrieve `/opt/backup/sealed-secrets-key.yaml` from offline storage or pull it directly from the latest Restic snapshot in Cloudflare R2:
   ```bash
   source /opt/scripts/.backup.env
   export RESTIC_PASSWORD AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY
   export RESTIC_REPOSITORY="s3:https://00000000000000000000000000000000.r2.cloudflarestorage.com/homelab-example"
   restic restore latest --target /tmp/key-restore --include /opt/backup/sealed-secrets-key.yaml
   ```
2. Apply the master key into `kube-system` and restart the Sealed Secrets controller so it loads the restored key:
   ```bash
   sudo k3s kubectl apply -f /tmp/key-restore/opt/backup/sealed-secrets-key.yaml
   sudo k3s kubectl -n kube-system rollout restart deployment/sealed-secrets-controller
   sudo k3s kubectl -n kube-system rollout status deployment/sealed-secrets-controller
   rm -rf /tmp/key-restore
   ```
3. Force ArgoCD to hard-refresh `root-app` and reconcile all four waves:
   ```bash
   sudo k3s kubectl -n argocd annotate app root-app argocd.argoproj.io/refresh=hard --overwrite
   ```
4. Wait until `cluster-secrets` and Wave `1` PVCs are bound (`k3s kubectl get pvc -A`) before running the data restore.

## 3. PVC UUID-remapping restore (Restic to K3s)

Fresh K3s clusters assign new random UUID prefixes to `local-path` PVCs under `/var/lib/rancher/k3s/storage/pvc-<uuid>_<namespace>_<pvc-name>`. The restore playbook matches each newly bound PVC suffix (`_<namespace>_<pvc-name>`) against the archived directory in Cloudflare R2 and copies the restored contents into the new UUID path.

1. In GitHub, open **Actions** and select **Disaster Recovery Restore** (`.github/workflows/restore.yml`).
2. Click **Run workflow**.
3. The workflow connects over Tailscale and runs `ansible/restore.yml`, which:
   - Installs Restic `0.16.4` if absent and verifies `/opt/scripts/.backup.env`.
   - Scales all deployments in `default` to `0` replicas to release PVC file locks.
   - Lists archived PVCs in the Restic snapshot, runs `/tmp/migrate_pvcs.py` to restore and copy each matching PVC into its new UUID directory, and cleans up `/tmp/restic_restore`.
   - Scales all deployments in `default` back to `1` replica.
4. For Immich and Gitea PostgreSQL databases, restore the SQL dumps from `/opt/backup/db_dumps/immich.sql` and `/opt/backup/db_dumps/gitea.sql` (recovered from the same Restic snapshot) into the running `database` and `gitea-db` pods if the database PVCs were excluded from direct file backup.

## 4. Bulk media restore and workload restart

Restic excludes large replaceable media directories to keep R2 storage lean. Restore them from the external backup drive after the cluster is up:

```bash
sudo rsync -ahP /mnt/usb/immich_server/library/ /opt/appdata/immich_server/library/
sudo rsync -ahP /mnt/usb/media-stack/data/ /opt/appdata/media-stack/data/
```

OpenCloud stores files on its K3s `opencloud-data` PVC and is already restored in Step 3.

Restart the affected K3s workloads so they pick up the mounted media:

```bash
sudo k3s kubectl -n default rollout restart deployment/immich-server deployment/jellyfin deployment/qbittorrent deployment/radarr deployment/sonarr
sudo k3s kubectl -n default rollout status deployment/immich-server deployment/jellyfin
```

## 5. Live verification

Run these checks on the node (or over Tailscale) to confirm cluster health, ingress, and authentication:

```bash
# 1. Node and pod readiness
sudo k3s kubectl get nodes
sudo k3s kubectl get pods -A

# 2. ArgoCD application sync and health across all 35 apps
sudo k3s kubectl -n argocd get applications

# 3. Verify non-empty decrypted secrets (without printing values)
sudo k3s kubectl -n default get secrets

# 4. Traefik ingress and Authelia endpoint checks (from a Tailscale-connected client)
curl -sk https://auth.homelab.example.com/api/health
curl -skI https://vault.homelab.example.com
curl -skI https://grafana.homelab.example.com
```

Expected results:

- `k3s kubectl get nodes` shows `Ready`.
- `auth.homelab.example.com/api/health` returns `{"status":"OK"}`.
- `vault.homelab.example.com` returns `200` and `grafana.homelab.example.com` returns `200` or `302` redirecting to `https://auth.homelab.example.com`.
- Prometheus Blackbox probes report green for all 29 endpoints in Grafana and Alertmanager stops firing recovery alerts.

## 6. Authelia 2FA enrollment runbook

Authelia is configured with `access_control.rules` set to `one_factor` on `*.homelab.example.com` and uses a filesystem notifier at `/config/notification.txt` (`k8s/apps/authelia/configmap.yaml`). Before tightening access control to `two_factor`, enroll at least one TOTP or WebAuthn device so you do not lock yourself out.

1. Open `https://auth.homelab.example.com` in a browser on the tailnet and sign in with your username and password.
2. Open **Two-Factor Authentication** settings and click **Register Device** (TOTP authenticator app or WebAuthn security key).
3. Authelia writes the one-time verification link to `/config/notification.txt` inside the `authelia` pod instead of sending email. Read the link directly from the pod:
   ```bash
   sudo k3s kubectl -n default exec deploy/authelia -- cat /config/notification.txt
   ```
4. Copy the identity verification URL from the output, open it in your browser, and complete TOTP QR scan or WebAuthn registration.
5. Verify second-factor login works at `https://auth.homelab.example.com`.
6. Once verified, update `k8s/apps/authelia/configmap.yaml` to change `policy: one_factor` (and each OIDC client's `authorization_policy: one_factor`) to `two_factor`, commit and push, and hard-refresh `root-app` in ArgoCD.

## 7. CloudNativePG R2 PITR and current DR posture

Five production application databases (`gitea`, `finance_db`, `ocnoted_db`, `ocnoted_erp_db`, `sparkyfitness_db`) run on CloudNativePG `Cluster/pg-shared` (`k8s/apps/databases/pg-shared-cluster.yaml`) with continuous gzipped WAL archiving to Cloudflare R2 (`s3://homelab-example/cnpg-pg-shared/`), daily `ScheduledBackup` runs, and 7-day retention. A live PITR recovery drill bootstrapping an ephemeral PostgreSQL 16.8 cluster from R2 completed in 82 seconds and verified query readiness via `psql`.

`CronJob/restic-cluster-backup` (`k8s/apps/tools/restic-backup.yaml`) handles nightly off-site PVC backups to Cloudflare R2 (`--group-by paths --keep-daily 7 --prune`), excluding bulk media, ML caches, TSDBs, and hot Postgres data directories so total R2 storage stays under the 10 GB free tier (~1.1 GiB). `ansible/restore.yml` supports explicit `snapshot_id` selection (`{{ snapshot_id | default('latest') }}`) and removes temporary restore directories after each PVC copy.

Remaining tracked limitations:

| Limitation | Current behavior | Impact |
| --- | --- | --- |
| Single-node storage | `pg-shared` and app PVCs run on single-node `local-path` storage. | Host hardware failure requires VM rebuild and R2 restore (~82s for `pg-shared`, ~10-15m for Restic PVCs). |
| Standalone Postgres exceptions | `immich` (`pgvector`/`vectorchord`) and `windmill-db` (PostgreSQL 18) remain outside `pg-shared` due to custom extensions and major version differences. | Restored via Restic / logical dumps rather than CNPG WAL archiving. |
