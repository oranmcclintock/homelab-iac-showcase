# Proxmox VM provisioning (Terraform)

Provisions the Ubuntu 22.04 LTS (`jammy`) virtual machine on Proxmox VE using `bpg/proxmox` and hands off cluster bootstrap to GitHub Actions and Ansible over Tailscale SSH.

## What this configuration creates

1. Downloads the Ubuntu 22.04 cloud image to Proxmox storage.
2. Creates the `homelab-k3s-node` VM with your configured CPU, RAM, disk, and network bridge (`vmbr0`).
3. Renders `cloud-init.yaml` to create the `homelab` user with your SSH public key, install `qemu-guest-agent` and Tailscale, join the tailnet, and dispatch `.github/workflows/deploy.yml`.

## Prerequisites

- Terraform `1.10+`
- Proxmox API token (`Datacenter -> Permissions -> API Tokens`) with VM and storage permissions
- Reusable Tailscale auth key
- GitHub Personal Access Token (`workflow` / `repo` scope) for the bootstrap dispatch webhook
- SHA-512 password hash for the `homelab` user (`mkpasswd -m sha-512`)

## Usage

1. Copy the example variables file and fill in your values:
   ```bash
   cd terraform
   cp terraform.tfvars.example terraform.tfvars
   ```
   Optional hardening variables in `variables.tf`:
   - `proxmox_insecure` (default `false`): set to `true` only if Proxmox uses a self-signed certificate without a trusted CA.
   - `proxmox_ssh_private_key_path` (default `~/.ssh/id_ed25519`): path to the SSH key used by the Proxmox provider.
2. Optional remote state: copy `backend.tf.example` to `backend.tf` to store Terraform state in an S3-compatible bucket such as Cloudflare R2.
3. Validate and apply:
   ```bash
   terraform init
   terraform fmt -check
   terraform validate
   terraform plan
   terraform apply
   ```

Once the VM boots, `cloud-init` joins Tailscale and triggers `.github/workflows/deploy.yml`, which runs `ansible/deploy.yml` to harden the host (UFW, `fail2ban`, kubelet GC/eviction), install K3s, update Cloudflare DNS, and bootstrap ArgoCD.
