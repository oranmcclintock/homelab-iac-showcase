# Standard Kubernetes App Template

Every new application deployed to `k8s/apps/<app-name>/` must follow this baseline. The CI Policy Gate (`.github/workflows/ci.yml`) enforces these rules on all new and modified manifests in `k8s/apps/` using `kubeconform`, `trivy config --exit-code 1`, and `kyverno apply --audit-warn=false`.

## Required Standards
1. **Pinned image tag:** Never use `:latest` (enforced by `policies/disallow-latest-tag.yaml`).
2. **Standard labels:** Set `app.kubernetes.io/name` on all Deployments and Services (enforced by `policies/require-standard-labels-and-nonroot.yaml`).
3. **Restricted security context:** `runAsNonRoot: true`, `seccompProfile.type: RuntimeDefault`, `allowPrivilegeEscalation: false`, `readOnlyRootFilesystem: true`, `capabilities.drop: [ALL]`, and `automountServiceAccountToken: false` unless the app talks to the Kubernetes API.
4. **Resources and probes:** Declare `requests.cpu`, `requests.memory`, `limits.memory`, `livenessProbe`, and `readinessProbe` (enforced by `policies/require-resources-and-probes.yaml`).
5. **Observability:** Include a `ServiceMonitor` with `release: kube-prometheus-stack` if the service exposes `/metrics`, or add a Blackbox probe in `k8s/monitoring-config/probes/`.
6. **Databases:** Use CloudNativePG `pg-shared-rw:5432` with a dedicated least-privilege role instead of deploying a new standalone Postgres pod.
