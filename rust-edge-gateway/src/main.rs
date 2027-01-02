mod rate_limit;

use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::header::{HeaderName, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{info, info_span, warn};

use crate::rate_limit::{KeyedRateLimiter, DEFAULT_MAX_KEYS};

const DEFAULT_CAPACITY: u64 = 100;
const DEFAULT_REFILL_PER_SEC: u64 = 50;
const DEFAULT_SINK_CAPACITY: usize = 1024;
const SINK_BATCH_SIZE: usize = 64;
const SINK_FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const SINK_HTTP_TIMEOUT: Duration = Duration::from_secs(5);
const SINK_RETRY_BACKOFF: Duration = Duration::from_millis(100);

const HISTOGRAM_BUCKETS_MICROS: [u64; 8] =
    [500, 1_000, 2_500, 5_000, 10_000, 25_000, 50_000, 100_000];
const HISTOGRAM_BUCKET_LABELS: [&str; 8] = [
    "0.0005", "0.001", "0.0025", "0.005", "0.01", "0.025", "0.05", "0.1",
];

#[derive(Debug, Clone, Deserialize, Serialize)]
struct EventPayload {
    #[serde(default)]
    source: String,
    #[serde(default)]
    payload: serde_json::Value,
}

#[derive(Debug)]
struct AppMetrics {
    requests_total: AtomicU64,
    rejected_total: AtomicU64,
    latency_micros_sum: AtomicU64,
    sink_dropped_total: AtomicU64,
    sink_errors_total: AtomicU64,
    duration_buckets: [AtomicU64; 8],
}

impl AppMetrics {
    fn new() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            rejected_total: AtomicU64::new(0),
            latency_micros_sum: AtomicU64::new(0),
            sink_dropped_total: AtomicU64::new(0),
            sink_errors_total: AtomicU64::new(0),
            duration_buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn record_request(&self, rejected: bool, elapsed_micros: u64) {
        self.requests_total.fetch_add(1, Ordering::Relaxed);
        if rejected {
            self.rejected_total.fetch_add(1, Ordering::Relaxed);
        }
        self.latency_micros_sum
            .fetch_add(elapsed_micros, Ordering::Relaxed);

        for (idx, bound) in HISTOGRAM_BUCKETS_MICROS.iter().enumerate() {
            if elapsed_micros <= *bound {
                self.duration_buckets[idx].fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn record_sink_dropped(&self) {
        self.sink_dropped_total.fetch_add(1, Ordering::Relaxed);
    }

    fn record_sink_error(&self) {
        self.sink_errors_total.fetch_add(1, Ordering::Relaxed);
    }

    fn render_prometheus(&self) -> String {
        let requests = self.requests_total.load(Ordering::Relaxed);
        let rejected = self.rejected_total.load(Ordering::Relaxed);
        let latency_sum_micros = self.latency_micros_sum.load(Ordering::Relaxed);
        let sink_dropped = self.sink_dropped_total.load(Ordering::Relaxed);
        let sink_errors = self.sink_errors_total.load(Ordering::Relaxed);
        let latency_sum_secs = latency_sum_micros as f64 / 1_000_000.0;

        let mut out = String::with_capacity(1024);
        let _ = writeln!(
            out,
            "# HELP edge_gateway_requests_total Total event ingestion requests received.\n\
             # TYPE edge_gateway_requests_total counter\n\
             edge_gateway_requests_total {requests}\n\
             # HELP edge_gateway_rejected_total Total event ingestion requests rejected by rate limiter.\n\
             # TYPE edge_gateway_rejected_total counter\n\
             edge_gateway_rejected_total {rejected}\n\
             # HELP edge_gateway_latency_micros_sum Cumulative event ingestion handler latency in microseconds.\n\
             # TYPE edge_gateway_latency_micros_sum counter\n\
             edge_gateway_latency_micros_sum {latency_sum_micros}\n\
             # HELP edge_gateway_sink_dropped_total Total accepted events dropped due to sink channel backpressure.\n\
             # TYPE edge_gateway_sink_dropped_total counter\n\
             edge_gateway_sink_dropped_total {sink_dropped}\n\
             # HELP edge_gateway_sink_errors_total Total sink batch flushes that failed after retry.\n\
             # TYPE edge_gateway_sink_errors_total counter\n\
             edge_gateway_sink_errors_total {sink_errors}\n\
             # HELP edge_gateway_request_duration_seconds Event ingestion request latency in seconds.\n\
             # TYPE edge_gateway_request_duration_seconds histogram"
        );

        for (idx, label) in HISTOGRAM_BUCKET_LABELS.iter().enumerate() {
            let count = self.duration_buckets[idx].load(Ordering::Relaxed);
            let _ = writeln!(
                out,
                "edge_gateway_request_duration_seconds_bucket{{le=\"{label}\"}} {count}"
            );
        }
        let _ = writeln!(
            out,
            "edge_gateway_request_duration_seconds_bucket{{le=\"+Inf\"}} {requests}\n\
             edge_gateway_request_duration_seconds_sum {latency_sum_secs:.6}\n\
             edge_gateway_request_duration_seconds_count {requests}"
        );

        out
    }
}

#[derive(Clone)]
struct AppState {
    limiter: Arc<KeyedRateLimiter>,
    metrics: Arc<AppMetrics>,
    sink_tx: mpsc::Sender<EventPayload>,
}

async fn run_sink_worker(
    mut rx: mpsc::Receiver<EventPayload>,
    sink_url: Option<String>,
    metrics: Arc<AppMetrics>,
) {
    let client = sink_url.as_ref().and_then(|_| {
        reqwest::Client::builder()
            .timeout(SINK_HTTP_TIMEOUT)
            .build()
            .ok()
    });

    let mut batch = Vec::with_capacity(SINK_BATCH_SIZE);
    let mut interval = tokio::time::interval(SINK_FLUSH_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe_event = rx.recv() => {
                match maybe_event {
                    Some(event) => {
                        batch.push(event);
                        if batch.len() >= SINK_BATCH_SIZE {
                            flush_batch(&mut batch, sink_url.as_deref(), client.as_ref(), &metrics).await;
                        }
                    }
                    None => {
                        if !batch.is_empty() {
                            flush_batch(&mut batch, sink_url.as_deref(), client.as_ref(), &metrics).await;
                        }
                        break;
                    }
                }
            }
            _ = interval.tick() => {
                if !batch.is_empty() {
                    flush_batch(&mut batch, sink_url.as_deref(), client.as_ref(), &metrics).await;
                }
            }
        }
    }
}

async fn flush_batch(
    batch: &mut Vec<EventPayload>,
    sink_url: Option<&str>,
    client: Option<&reqwest::Client>,
    metrics: &AppMetrics,
) {
    if let (Some(url), Some(http_client)) = (sink_url, client) {
        let mut ndjson = String::with_capacity(batch.len() * 128);
        for event in batch.iter() {
            if let Ok(line) = serde_json::to_string(event) {
                ndjson.push_str(&line);
                ndjson.push('\n');
            }
        }
        if !ndjson.is_empty() {
            for attempt in 0..=1 {
                let result = http_client
                    .post(url)
                    .header(CONTENT_TYPE, "application/x-ndjson")
                    .body(ndjson.clone())
                    .send()
                    .await;
                match result {
                    Ok(resp) if resp.status().is_success() => break,
                    Ok(resp) => {
                        warn!(
                            status = %resp.status(),
                            url,
                            attempt = attempt + 1,
                            "sink HTTP POST returned non-success status"
                        );
                    }
                    Err(err) => {
                        warn!(
                            error = %err,
                            url,
                            attempt = attempt + 1,
                            "sink HTTP POST failed"
                        );
                    }
                }
                if attempt == 0 {
                    tokio::time::sleep(SINK_RETRY_BACKOFF).await;
                } else {
                    metrics.record_sink_error();
                }
            }
        }
    }
    batch.clear();
}

async fn healthz() -> StatusCode {
    StatusCode::OK
}

async fn ingest_event(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(event): Json<EventPayload>,
) -> Response {
    let started = Instant::now();
    let traceparent = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("none");
    let _span = info_span!("ingest_event", source = %event.source, traceparent).entered();

    match state.limiter.try_acquire(&event.source) {
        Ok(()) => {
            let elapsed_micros = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            state.metrics.record_request(false, elapsed_micros);

            if state.sink_tx.try_send(event).is_err() {
                state.metrics.record_sink_dropped();
            }

            let mut resp = StatusCode::ACCEPTED.into_response();
            if let Some(tp) = headers.get("traceparent") {
                if let Ok(val) = HeaderValue::from_bytes(tp.as_bytes()) {
                    resp.headers_mut()
                        .insert(HeaderName::from_static("traceparent"), val);
                }
            }
            resp
        }
        Err(retry_after_secs) => {
            let elapsed_micros = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            state.metrics.record_request(true, elapsed_micros);

            let mut resp = StatusCode::TOO_MANY_REQUESTS.into_response();
            if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(RETRY_AFTER, val);
            }
            resp
        }
    }
}

async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    (
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        state.metrics.render_prometheus(),
    )
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/events", post(ingest_event))
        .route("/metrics", get(metrics))
        .with_state(state)
}

fn init_tracing() {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let use_json = std::env::var("LOG_FORMAT")
        .ok()
        .is_some_and(|v| v.eq_ignore_ascii_case("json"));

    if use_json {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sigterm.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }

    info!("shutdown signal received, draining in-flight requests and sink channel");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_tracing();

    let capacity = std::env::var("RATE_LIMIT_CAPACITY")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_CAPACITY);
    let refill_per_sec = std::env::var("RATE_LIMIT_REFILL_PER_SEC")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_REFILL_PER_SEC);
    let max_keys = std::env::var("RATE_LIMIT_MAX_KEYS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_KEYS);
    let sink_capacity = std::env::var("SINK_CHANNEL_CAPACITY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(DEFAULT_SINK_CAPACITY);
    let sink_url = std::env::var("SINK_URL").ok().filter(|s| !s.is_empty());

    let metrics = Arc::new(AppMetrics::new());
    let (sink_tx, sink_rx) = mpsc::channel::<EventPayload>(sink_capacity);
    let sink_worker = tokio::spawn(run_sink_worker(
        sink_rx,
        sink_url.clone(),
        Arc::clone(&metrics),
    ));

    let state = AppState {
        limiter: Arc::new(KeyedRateLimiter::new(capacity, refill_per_sec, max_keys)),
        metrics,
        sink_tx,
    };

    let addr = SocketAddr::from(([0, 0, 0, 0], 8080));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!(
        %addr,
        capacity,
        refill_per_sec,
        max_keys,
        sink_capacity,
        sink_configured = sink_url.is_some(),
        "rust-edge-gateway listening"
    );

    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    // Router and AppState are dropped here, closing sink_tx so the worker drains cleanly.
    let _ = sink_worker.await;
    info!("rust-edge-gateway shutdown complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_router(capacity: u64, refill_per_sec: u64) -> Router {
        let metrics = Arc::new(AppMetrics::new());
        let (sink_tx, sink_rx) = mpsc::channel::<EventPayload>(16);
        tokio::spawn(run_sink_worker(sink_rx, None, Arc::clone(&metrics)));
        let state = AppState {
            limiter: Arc::new(KeyedRateLimiter::new(
                capacity,
                refill_per_sec,
                DEFAULT_MAX_KEYS,
            )),
            metrics,
            sink_tx,
        };
        build_router(state)
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let app = test_router(10, 10);
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/healthz")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn ingest_returns_202_and_propagates_traceparent() {
        let app = test_router(10, 10);
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .header("traceparent", tp)
                    .body(Body::from(
                        r#"{"source":"sensor-1","payload":{"temp":21.5}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        assert_eq!(
            resp.headers()
                .get("traceparent")
                .and_then(|v| v.to_str().ok()),
            Some(tp)
        );
    }

    #[tokio::test]
    async fn ingest_returns_429_with_retry_after_header() {
        let app = test_router(1, 1);

        let first = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"source":"burst-src","payload":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::ACCEPTED);

        let second = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"source":"burst-src","payload":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry_after = second
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        assert!(
            retry_after.is_some_and(|secs| secs >= 1),
            "expected Retry-After header >= 1s, got {:?}",
            second.headers().get(RETRY_AFTER)
        );
    }

    #[tokio::test]
    async fn ingest_rejects_malformed_json() {
        let app = test_router(10, 10);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from("{not valid json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(
            resp.status() == StatusCode::BAD_REQUEST
                || resp.status() == StatusCode::UNPROCESSABLE_ENTITY,
            "expected 400 or 422, got {}",
            resp.status()
        );
    }

    #[tokio::test]
    async fn metrics_exports_prometheus_histogram_and_counters() {
        let app = test_router(10, 10);

        let _ = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/events")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"source":"metrics-test","payload":{"ok":true}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body = String::from_utf8(bytes.to_vec()).unwrap();

        assert!(body.contains("edge_gateway_requests_total 1"));
        assert!(body.contains("edge_gateway_rejected_total 0"));
        assert!(body.contains("edge_gateway_latency_micros_sum "));
        assert!(body.contains("edge_gateway_sink_dropped_total 0"));
        assert!(body.contains("edge_gateway_sink_errors_total 0"));
        assert!(body.contains("edge_gateway_request_duration_seconds_bucket{le=\"0.0005\"}"));
        assert!(body.contains("edge_gateway_request_duration_seconds_bucket{le=\"0.1\"}"));
        assert!(body.contains("edge_gateway_request_duration_seconds_bucket{le=\"+Inf\"} 1"));
        assert!(body.contains("edge_gateway_request_duration_seconds_sum "));
        assert!(body.contains("edge_gateway_request_duration_seconds_count 1"));
    }
}
