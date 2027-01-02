# ADR 0001: Split-horizon Tailscale DNS over public ingress

- Status: Accepted
- Date: 2026-04-12

## Context

The cluster runs on a single K3s node behind a residential ISP connection with a dynamic public IP. Exposing ports 80 and 443 directly via router port forwarding requires dynamic DNS updates, exposes the Traefik ingress controller and internal admin interfaces (ArgoCD, Portainer, Grafana, Gitea) to internet scanners, and breaks if the ISP introduces CGNAT. At the same time, five media and family apps (`jellyfin`, `audiobookshelf`, `requests`, `schemafirst`, `sparkyfitness`) need public HTTPS access for devices outside the tailnet.

## Decision

Use Tailscale split-horizon DNS for all internal services and an outbound-only `cloudflared` tunnel for the five public hostnames.

1. During provisioning, `ansible/deploy.yml` reads `tailscale ip -4` and updates the wildcard `*.homelab.example.com` A record in Cloudflare (unproxied) to the node's private Tailscale CGNAT address (`100.x.y.z`).
2. Traefik terminates TLS on internal routes using Cloudflare DNS-01 ACME challenges, issuing valid certificates without opening inbound firewall ports.
3. Public access is restricted to five explicit hostnames in `k8s/apps/cloudflared/cloudflared-configmap.yaml`, with a catch-all `http_status:404` fallback.
4. Internal UIs without native OIDC sit behind Authelia ForwardAuth (`k8s/apps/authelia/configmap.yaml`).

## Consequences

Positive:
- Zero inbound ports opened on the home router; UFW drops unsolicited WAN traffic.
- Valid Let's Encrypt TLS certificates work on private tailnet IPs without maintaining a custom CA on client devices.
- Admin planes (ArgoCD, Grafana, K3s API) are unreachable from the public internet.

Negative:
- Internal clients must run the Tailscale agent to reach `*.homelab.example.com`.
- Public traffic for the five exposed apps traverses Cloudflare's edge and is subject to Cloudflare Tunnel bandwidth and terms of service.

## Trade-offs

We considered MetalLB with router port forwarding and CrowdSec, as well as a rented VPS running WireGuard + HAProxy. Port forwarding left the home IP and Traefik attack surface exposed. A VPS added monthly cost and a second host to patch. Tailscale plus `cloudflared` keeps monthly infrastructure cost at zero while separating private and public ingress paths.
