mod crd;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use k8s_openapi::api::core::v1::Namespace;
use kube::api::{
    Api, ApiResource, DynamicObject, GroupVersionKind, ListParams, Patch, PatchParams,
};
use kube::runtime::controller::{Action, Controller};
use kube::runtime::events::{Event, EventType, Recorder, Reporter};
use kube::runtime::finalizer::{finalizer, Event as FinalizerEvent};
use kube::runtime::watcher::Config;
use kube::{Client, Resource, ResourceExt};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::signal;
use tracing::{error, info, warn};

use crate::crd::{PlatformGuard, PlatformGuardCondition, PlatformGuardStatus};

const BIND_ADDR: &str = "0.0.0.0:8080";
const FIELD_MANAGER: &str = "rust-platform-operator";
const FINALIZER_NAME: &str = "platform.homelab.example.com/guard-cleanup";
const BASE_BACKOFF_SECS: u64 = 5;
const MAX_BACKOFF_SECS: u64 = 300;
const DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Debug, Error)]
enum OperatorError {
    #[error("kubernetes api error: {0}")]
    Kube(#[from] kube::Error),
    #[error("missing namespace on PlatformGuard resource")]
    MissingNamespace,
    #[error("finalizer error: {0}")]
    Finalizer(String),
}

struct DurationHistogram {
    buckets: Vec<u64>,
    count: u64,
    sum: f64,
}

impl Default for DurationHistogram {
    fn default() -> Self {
        Self {
            buckets: vec![0; DURATION_BUCKETS.len()],
            count: 0,
            sum: 0.0,
        }
    }
}

impl DurationHistogram {
    fn observe(&mut self, secs: f64) {
        self.count += 1;
        self.sum += secs;
        for (idx, bound) in DURATION_BUCKETS.iter().enumerate() {
            if secs <= *bound {
                self.buckets[idx] += 1;
            }
        }
    }
}

#[derive(Default)]
struct MetricsState {
    ready: AtomicBool,
    reconciles_total: AtomicU64,
    reconcile_errors_total: AtomicU64,
    guard_healthy: RwLock<BTreeMap<String, u8>>,
    reconcile_duration: RwLock<DurationHistogram>,
}

fn escape_prom_label(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

impl MetricsState {
    fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Release);
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    fn record_reconcile(&self, key: &str, healthy: bool, duration: Duration) {
        self.reconciles_total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.guard_healthy.write() {
            map.insert(key.to_string(), u8::from(healthy));
        }
        if let Ok(mut hist) = self.reconcile_duration.write() {
            hist.observe(duration.as_secs_f64());
        }
    }

    fn record_error(&self, key: &str) {
        self.reconcile_errors_total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut map) = self.guard_healthy.write() {
            map.insert(key.to_string(), 0);
        }
    }

    fn remove_guard(&self, key: &str) {
        if let Ok(mut map) = self.guard_healthy.write() {
            map.remove(key);
        }
    }

    fn render_prometheus(&self) -> String {
        let total = self.reconciles_total.load(Ordering::Relaxed);
        let errors = self.reconcile_errors_total.load(Ordering::Relaxed);
        let mut out = String::from(
            "# HELP platform_operator_reconciles_total Total PlatformGuard reconciliations.\n\
             # TYPE platform_operator_reconciles_total counter\n",
        );
        out.push_str(&format!("platform_operator_reconciles_total {total}\n"));

        out.push_str(
            "# HELP platform_operator_reconcile_errors_total Total PlatformGuard reconciliation errors.\n\
             # TYPE platform_operator_reconcile_errors_total counter\n",
        );
        out.push_str(&format!(
            "platform_operator_reconcile_errors_total {errors}\n"
        ));

        out.push_str(
            "# HELP platform_operator_guard_healthy Health status of each PlatformGuard (1=healthy, 0=unhealthy).\n\
             # TYPE platform_operator_guard_healthy gauge\n",
        );
        if let Ok(map) = self.guard_healthy.read() {
            for (guard, value) in map.iter() {
                let escaped = escape_prom_label(guard);
                out.push_str(&format!(
                    "platform_operator_guard_healthy{{guard=\"{escaped}\"}} {value}\n"
                ));
            }
        }

        out.push_str(
            "# HELP platform_operator_reconcile_duration_seconds Reconciliation duration in seconds.\n\
             # TYPE platform_operator_reconcile_duration_seconds histogram\n",
        );
        if let Ok(hist) = self.reconcile_duration.read() {
            for (idx, bound) in DURATION_BUCKETS.iter().enumerate() {
                out.push_str(&format!(
                    "platform_operator_reconcile_duration_seconds_bucket{{le=\"{bound}\"}} {}\n",
                    hist.buckets[idx]
                ));
            }
            out.push_str(&format!(
                "platform_operator_reconcile_duration_seconds_bucket{{le=\"+Inf\"}} {}\n",
                hist.count
            ));
            out.push_str(&format!(
                "platform_operator_reconcile_duration_seconds_sum {:.6}\n",
                hist.sum
            ));
            out.push_str(&format!(
                "platform_operator_reconcile_duration_seconds_count {}\n",
                hist.count
            ));
        }

        out
    }
}

struct ControllerContext {
    client: Client,
    metrics: Arc<MetricsState>,
    recorder: Recorder,
    error_counts: RwLock<BTreeMap<String, u32>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RpoEvaluation {
    healthy: bool,
    reason: &'static str,
    message: String,
}

fn evaluate_rpo(
    backups: &[DynamicObject],
    max_rpo_secs: u64,
    require_backups: bool,
    now: DateTime<Utc>,
) -> RpoEvaluation {
    if backups.is_empty() {
        if require_backups {
            return RpoEvaluation {
                healthy: false,
                reason: "NoBackupsFound",
                message: format!(
                    "no CNPG backups found (backups required); max_rpo_secs={max_rpo_secs}"
                ),
            };
        }
        return RpoEvaluation {
            healthy: true,
            reason: "NoBackupsFound",
            message: format!("no CNPG backups found; max_rpo_secs={max_rpo_secs}"),
        };
    }

    let mut latest_completed: Option<DateTime<Utc>> = None;
    for backup in backups {
        let Some(status) = backup.data.get("status") else {
            continue;
        };
        if status.get("phase").and_then(|v| v.as_str()) != Some("completed") {
            continue;
        }
        let Some(stopped_at_str) = status.get("stoppedAt").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Ok(parsed) = DateTime::parse_from_rfc3339(stopped_at_str) {
            let utc = parsed.with_timezone(&Utc);
            latest_completed = Some(match latest_completed {
                Some(current) if current >= utc => current,
                _ => utc,
            });
        }
    }

    match latest_completed {
        Some(stopped_at) => {
            let age_secs = now.signed_duration_since(stopped_at).num_seconds().max(0) as u64;
            if age_secs <= max_rpo_secs {
                RpoEvaluation {
                    healthy: true,
                    reason: "RpoSatisfied",
                    message: format!(
                        "latest completed CNPG backup age={age_secs}s <= max_rpo_secs={max_rpo_secs}s"
                    ),
                }
            } else {
                RpoEvaluation {
                    healthy: false,
                    reason: "RpoExceeded",
                    message: format!(
                        "latest completed CNPG backup age={age_secs}s exceeds max_rpo_secs={max_rpo_secs}s"
                    ),
                }
            }
        }
        None => RpoEvaluation {
            healthy: false,
            reason: "NoCompletedBackups",
            message: format!(
                "found {} CNPG backup(s) but none completed with status.stoppedAt",
                backups.len()
            ),
        },
    }
}

fn compute_backoff_secs(attempt: u32, jitter_seed: u64) -> u64 {
    let exp = attempt.saturating_sub(1).min(6);
    let base = BASE_BACKOFF_SECS
        .saturating_mul(1u64 << exp)
        .min(MAX_BACKOFF_SECS);
    let jitter_max = (base / 4).max(1);
    let jitter = jitter_seed % (jitter_max + 1);
    base.saturating_add(jitter).min(MAX_BACKOFF_SECS)
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, "ok\n")
}

async fn readyz(State(state): State<Arc<MetricsState>>) -> impl IntoResponse {
    if state.is_ready() {
        (StatusCode::OK, "ready\n")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready\n")
    }
}

async fn metrics(State(state): State<Arc<MetricsState>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        state.render_prometheus(),
    )
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_timestamp_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
}

async fn list_cnpg_backups(
    client: &Client,
    target_ns: &str,
) -> Result<Vec<DynamicObject>, kube::Error> {
    let gvk = GroupVersionKind::gvk("postgresql.cnpg.io", "v1", "Backup");
    let ar = ApiResource::from_gvk_with_plural(&gvk, "backups");
    let backups_api: Api<DynamicObject> = Api::namespaced_with(client.clone(), target_ns, &ar);
    match backups_api.list(&ListParams::default()).await {
        Ok(list) => Ok(list.items),
        Err(kube::Error::Api(err)) if err.code == 404 => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

async fn apply_guard(
    guard: Arc<PlatformGuard>,
    ctx: Arc<ControllerContext>,
) -> Result<Action, OperatorError> {
    let start = Instant::now();
    let ns = guard.namespace().ok_or(OperatorError::MissingNamespace)?;
    let name = guard.name_any();
    let target_ns = &guard.spec.target_namespace;
    let key = format!("{ns}/{name}");

    let namespaces: Api<Namespace> = Api::all(ctx.client.clone());
    let (healthy, reason, message) = match namespaces.get_opt(target_ns).await? {
        Some(found) => {
            let phase = found
                .status
                .as_ref()
                .and_then(|s| s.phase.as_deref())
                .unwrap_or("Unknown");
            if phase != "Active" {
                (
                    false,
                    "NamespaceInactive",
                    format!("target namespace {target_ns} phase={phase}"),
                )
            } else {
                let backups = list_cnpg_backups(&ctx.client, target_ns).await?;
                let eval = evaluate_rpo(
                    &backups,
                    guard.spec.max_rpo_secs,
                    guard.spec.require_backups,
                    Utc::now(),
                );
                (
                    eval.healthy,
                    eval.reason,
                    format!(
                        "target namespace {target_ns} phase=Active; {}",
                        eval.message
                    ),
                )
            }
        }
        None => (
            false,
            "NamespaceNotFound",
            format!("target namespace {target_ns} not found"),
        ),
    };

    let previous_healthy = guard.status.as_ref().map(|s| s.healthy);

    let condition = PlatformGuardCondition {
        type_: "Ready".to_string(),
        status: if healthy { "True" } else { "False" }.to_string(),
        reason: reason.to_string(),
        message: message.clone(),
    };

    let status = PlatformGuardStatus {
        healthy,
        last_checked_unix: unix_timestamp_secs(),
        message: message.clone(),
        observed_generation: guard.metadata.generation,
        conditions: vec![condition],
    };

    let guards: Api<PlatformGuard> = Api::namespaced(ctx.client.clone(), &ns);
    let patch = serde_json::json!({ "status": status });
    guards
        .patch_status(
            &name,
            &PatchParams::apply(FIELD_MANAGER),
            &Patch::Merge(&patch),
        )
        .await?;

    if previous_healthy != Some(healthy) {
        let event = Event {
            type_: if healthy {
                EventType::Normal
            } else {
                EventType::Warning
            },
            reason: reason.to_string(),
            note: Some(message),
            action: "Reconcile".to_string(),
            secondary: None,
        };
        if let Err(err) = ctx.recorder.publish(&event, &guard.object_ref(&())).await {
            warn!(guard = %key, error = %err, "failed to publish Kubernetes Event");
        }
    }

    if let Ok(mut counts) = ctx.error_counts.write() {
        counts.remove(&key);
    }

    ctx.metrics.record_reconcile(&key, healthy, start.elapsed());
    info!(guard = %key, target_namespace = %target_ns, healthy, reason, "reconciled PlatformGuard");

    let interval = guard.spec.check_interval_secs.max(5);
    Ok(Action::requeue(Duration::from_secs(interval)))
}

async fn cleanup_guard(
    guard: Arc<PlatformGuard>,
    ctx: Arc<ControllerContext>,
) -> Result<Action, OperatorError> {
    let ns = guard.namespace().ok_or(OperatorError::MissingNamespace)?;
    let name = guard.name_any();
    let key = format!("{ns}/{name}");

    ctx.metrics.remove_guard(&key);
    if let Ok(mut counts) = ctx.error_counts.write() {
        counts.remove(&key);
    }
    info!(guard = %key, "cleaned up PlatformGuard metrics on deletion");
    Ok(Action::await_change())
}

async fn reconcile(
    guard: Arc<PlatformGuard>,
    ctx: Arc<ControllerContext>,
) -> Result<Action, OperatorError> {
    let ns = guard.namespace().ok_or(OperatorError::MissingNamespace)?;
    let guards: Api<PlatformGuard> = Api::namespaced(ctx.client.clone(), &ns);

    finalizer(&guards, FINALIZER_NAME, guard, |event| async {
        match event {
            FinalizerEvent::Apply(guard) => apply_guard(guard, Arc::clone(&ctx)).await,
            FinalizerEvent::Cleanup(guard) => cleanup_guard(guard, Arc::clone(&ctx)).await,
        }
    })
    .await
    .map_err(|err| OperatorError::Finalizer(err.to_string()))
}

fn error_policy(
    guard: Arc<PlatformGuard>,
    err: &OperatorError,
    ctx: Arc<ControllerContext>,
) -> Action {
    let key = format!(
        "{}/{}",
        guard.namespace().unwrap_or_default(),
        guard.name_any()
    );
    let attempt = if let Ok(mut counts) = ctx.error_counts.write() {
        let entry = counts.entry(key.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    } else {
        1
    };

    ctx.metrics.record_error(&key);
    let backoff_secs = compute_backoff_secs(attempt, unix_timestamp_nanos());
    warn!(
        guard = %key,
        attempt,
        backoff_secs,
        error = %err,
        "reconciliation failed; scheduling retry with jittered exponential backoff"
    );
    Action::requeue(Duration::from_secs(backoff_secs))
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if std::env::var("LOG_FORMAT")
        .map(|v| v.eq_ignore_ascii_case("json"))
        .unwrap_or(false)
    {
        tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = signal::ctrl_c().await {
            error!(error = %err, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(err) => {
                error!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => info!("received SIGINT, shutting down"),
        () = terminate => info!("received SIGTERM, shutting down"),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let metrics_state = Arc::new(MetricsState::default());

    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .with_state(Arc::clone(&metrics_state));

    let addr: SocketAddr = BIND_ADDR.parse()?;
    let listener = TcpListener::bind(addr).await?;
    info!(%addr, "starting operator HTTP server");

    let client = Client::try_default().await?;
    let guards: Api<PlatformGuard> = Api::all(client.clone());
    let recorder = Recorder::new(
        client.clone(),
        Reporter {
            controller: FIELD_MANAGER.into(),
            instance: std::env::var("POD_NAME").ok(),
        },
    );
    let ctx = Arc::new(ControllerContext {
        client,
        metrics: Arc::clone(&metrics_state),
        recorder,
        error_counts: RwLock::new(BTreeMap::new()),
    });

    metrics_state.set_ready(true);

    let controller = Controller::new(guards, Config::default())
        .graceful_shutdown_on(shutdown_signal())
        .run(reconcile, error_policy, ctx)
        .for_each(|res| async move {
            if let Err(err) = res {
                error!(error = %err, "controller stream error");
            }
        });

    let server = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal());

    tokio::select! {
        () = controller => info!("controller stopped"),
        res = server => {
            if let Err(err) = res {
                error!(error = %err, "http server exited with error");
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn make_backup(name: &str, phase: &str, stopped_at: Option<&str>) -> DynamicObject {
        let gvk = GroupVersionKind::gvk("postgresql.cnpg.io", "v1", "Backup");
        let ar = ApiResource::from_gvk_with_plural(&gvk, "backups");
        let mut obj = DynamicObject::new(name, &ar);
        let mut status = serde_json::Map::new();
        status.insert("phase".to_string(), serde_json::Value::String(phase.into()));
        if let Some(ts) = stopped_at {
            status.insert(
                "stoppedAt".to_string(),
                serde_json::Value::String(ts.into()),
            );
        }
        obj.data = serde_json::json!({ "status": status });
        obj
    }

    #[test]
    fn rpo_no_backups_is_healthy() {
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let eval = evaluate_rpo(&[], 3600, false, now);
        assert!(eval.healthy);
        assert_eq!(eval.reason, "NoBackupsFound");
    }

    #[test]
    fn rpo_no_backups_fails_closed_when_required() {
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let eval = evaluate_rpo(&[], 3600, true, now);
        assert!(!eval.healthy);
        assert_eq!(eval.reason, "NoBackupsFound");
        assert!(eval.message.contains("required"));
    }

    #[test]
    fn rpo_latest_completed_within_threshold_is_healthy() {
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let backups = vec![
            make_backup("old", "completed", Some("2026-12-16T08:00:00Z")),
            make_backup("recent", "completed", Some("2026-12-16T11:30:00Z")),
            make_backup("running", "running", None),
        ];
        let eval = evaluate_rpo(&backups, 3600, false, now);
        assert!(eval.healthy);
        assert_eq!(eval.reason, "RpoSatisfied");
        assert!(eval.message.contains("age=1800s"));
    }

    #[test]
    fn rpo_latest_completed_exceeds_threshold_is_unhealthy() {
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let backups = vec![make_backup(
            "stale",
            "completed",
            Some("2026-12-16T10:00:00Z"),
        )];
        let eval = evaluate_rpo(&backups, 3600, false, now);
        assert!(!eval.healthy);
        assert_eq!(eval.reason, "RpoExceeded");
        assert!(eval.message.contains("age=7200s"));
    }

    #[test]
    fn rpo_backups_exist_but_none_completed_is_unhealthy() {
        let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
        let backups = vec![make_backup("in-progress", "running", None)];
        let eval = evaluate_rpo(&backups, 3600, false, now);
        assert!(!eval.healthy);
        assert_eq!(eval.reason, "NoCompletedBackups");
    }

    #[test]
    fn backoff_grows_exponentially_with_jitter_and_cap() {
        assert_eq!(compute_backoff_secs(1, 0), 5);
        assert_eq!(compute_backoff_secs(2, 0), 10);
        assert_eq!(compute_backoff_secs(3, 0), 20);
        assert_eq!(compute_backoff_secs(4, 0), 40);
        // Jitter adds up to base/4 (at least 1)
        let with_jitter = compute_backoff_secs(3, 5);
        assert!((20..=25).contains(&with_jitter));
        // Capped at MAX_BACKOFF_SECS
        assert_eq!(compute_backoff_secs(10, 999), MAX_BACKOFF_SECS);
    }

    #[test]
    fn metrics_render_includes_expected_series_and_escaping() {
        let state = MetricsState::default();
        state.record_reconcile("platform-rust/db-guard", true, Duration::from_millis(42));
        state.record_error("platform-rust/bad\"guard");
        let body = state.render_prometheus();
        assert!(body.contains("platform_operator_reconciles_total 1"));
        assert!(body.contains("platform_operator_reconcile_errors_total 1"));
        assert!(
            body.contains("platform_operator_guard_healthy{guard=\"platform-rust/db-guard\"} 1")
        );
        assert!(body
            .contains("platform_operator_guard_healthy{guard=\"platform-rust/bad\\\"guard\"} 0"));
        assert!(body.contains("platform_operator_reconcile_duration_seconds_count 1"));
        assert!(body.contains("platform_operator_reconcile_duration_seconds_bucket{le=\"0.05\"} 1"));

        state.remove_guard("platform-rust/db-guard");
        let body_after_remove = state.render_prometheus();
        assert!(!body_after_remove.contains("platform-rust/db-guard"));
    }
}
