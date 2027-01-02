use kube::CustomResource;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Default reconciliation interval in seconds.
pub const DEFAULT_CHECK_INTERVAL_SECS: u64 = 60;

/// Default maximum recovery point objective in seconds.
pub const DEFAULT_MAX_RPO_SECS: u64 = 3600;

fn default_check_interval_secs() -> u64 {
    DEFAULT_CHECK_INTERVAL_SECS
}

fn default_max_rpo_secs() -> u64 {
    DEFAULT_MAX_RPO_SECS
}

/// Desired state for a PlatformGuard custom resource.
#[derive(CustomResource, Debug, Clone, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[kube(
    group = "platform.homelab.example.com",
    version = "v1alpha1",
    kind = "PlatformGuard",
    namespaced,
    status = "PlatformGuardStatus"
)]
#[serde(rename_all = "camelCase")]
pub struct PlatformGuardSpec {
    /// Kubernetes namespace monitored by this guard.
    pub target_namespace: String,
    /// Interval between health evaluations, in seconds.
    #[serde(default = "default_check_interval_secs")]
    pub check_interval_secs: u64,
    /// Maximum allowed recovery point objective, in seconds.
    #[serde(default = "default_max_rpo_secs")]
    pub max_rpo_secs: u64,
    /// When true, fail closed if no CNPG backups are found in the target namespace.
    #[serde(default)]
    pub require_backups: bool,
}

/// Condition entry describing a specific aspect of PlatformGuard state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlatformGuardCondition {
    /// Condition type (for example, `Ready` or `RpoSatisfied`).
    #[serde(rename = "type")]
    pub type_: String,
    /// Condition status (`True`, `False`, or `Unknown`).
    pub status: String,
    /// Machine-readable reason for the condition's last transition.
    pub reason: String,
    /// Human-readable message indicating details about the transition.
    pub message: String,
}

/// Observed status reported by the operator for a PlatformGuard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PlatformGuardStatus {
    /// True when the guarded namespace satisfies its RPO and health checks.
    pub healthy: bool,
    /// Unix timestamp in seconds when the guard was last evaluated.
    pub last_checked_unix: u64,
    /// Human-readable summary of the latest reconciliation result.
    pub message: String,
    /// Most recent `.metadata.generation` observed by the controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    /// Detailed status conditions for the PlatformGuard.
    #[serde(default)]
    pub conditions: Vec<PlatformGuardCondition>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use kube::CustomResourceExt;

    #[test]
    fn spec_deserializes_with_defaults() {
        let json = r#"{"targetNamespace":"databases"}"#;
        let spec: PlatformGuardSpec = serde_json::from_str(json).expect("valid spec json");
        assert_eq!(spec.target_namespace, "databases");
        assert_eq!(spec.check_interval_secs, DEFAULT_CHECK_INTERVAL_SECS);
        assert_eq!(spec.max_rpo_secs, DEFAULT_MAX_RPO_SECS);
        assert!(!spec.require_backups);
    }

    #[test]
    fn spec_round_trips_camel_case_json() {
        let spec = PlatformGuardSpec {
            target_namespace: "monitoring".to_string(),
            check_interval_secs: 30,
            max_rpo_secs: 900,
            require_backups: true,
        };
        let encoded = serde_json::to_string(&spec).expect("serialize spec");
        assert!(encoded.contains("targetNamespace"));
        assert!(encoded.contains("checkIntervalSecs"));
        assert!(encoded.contains("maxRpoSecs"));
        assert!(encoded.contains("requireBackups"));

        let decoded: PlatformGuardSpec = serde_json::from_str(&encoded).expect("deserialize spec");
        assert_eq!(decoded, spec);
    }

    #[test]
    fn status_round_trips_json() {
        let status = PlatformGuardStatus {
            healthy: true,
            last_checked_unix: 1_700_000_000,
            message: "namespace healthy".to_string(),
            observed_generation: Some(3),
            conditions: vec![PlatformGuardCondition {
                type_: "Ready".to_string(),
                status: "True".to_string(),
                reason: "Healthy".to_string(),
                message: "namespace healthy".to_string(),
            }],
        };
        let encoded = serde_json::to_string(&status).expect("serialize status");
        assert!(encoded.contains("observedGeneration"));
        assert!(encoded.contains("\"type\":\"Ready\""));
        let decoded: PlatformGuardStatus =
            serde_json::from_str(&encoded).expect("deserialize status");
        assert_eq!(decoded, status);
    }

    #[test]
    fn crd_metadata_matches_contract() {
        let crd = PlatformGuard::crd();
        assert_eq!(
            crd.metadata.name.as_deref(),
            Some("platformguards.platform.homelab.example.com")
        );
        assert_eq!(crd.spec.group, "platform.homelab.example.com");
        assert_eq!(crd.spec.scope, "Namespaced");
    }
}
