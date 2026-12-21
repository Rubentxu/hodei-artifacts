//! Administrative, process-local readings of the composed data-plane sources.

use axum::{Json, extract::State, response::IntoResponse};
use serde::Serialize;
use std::sync::OnceLock;

use crate::{app_state::AppState, upload_budget::BudgetPulse};

/// Reads process-local data-plane observations.
///
/// Disabled by default. Requires the administrative API opt-in, a configured
/// authenticator and authorizer, a verified Bearer JWT, and a Cedar
/// `AccessAdminApi` permit for the account's `adminapi/get-metrics` resource.
/// This is a process-wide observation, not a tenant-isolated view.
///
/// The process instance UUID is initialized on the first authorized snapshot
/// and survives state recomposition. It is not a timestamp, PID, metric label
/// or proof that the retained sources reset their counters.
///
/// The epoch identifies application-state composition, not counter creation:
/// retained source instances can keep their counters across recomposition.
/// Reads are approximate and non-transactional, with no global aggregation,
/// persistence or atomic snapshot guarantee. An unconfigured proxy has neither
/// backend nor counters. Budget measurements are separate from configuration
/// declarations; an unlimited spool is not measured, not zero available bytes.
/// A content store that is not S3 has neither S3 route counters nor a backend;
/// the ledger is explicitly not measured, and neither absence is ever a
/// fabricated zero counter.
#[utoipa::path(
    get,
    path = "/api/v1/metrics",
    operation_id = "get_metrics",
    tag = "metrics",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Approximate process-local readings of retained sources; configuration declarations are not measurements.", body = Snapshot, content_type = "application/json"),
        (status = 401, description = "Missing or invalid Bearer credential. Plain-text body: unauthorized.", body = String, content_type = "text/plain", headers(("WWW-Authenticate" = String, description = "Bearer"))),
        (status = 403, description = "Administrative API disabled, authentication/authorization wiring absent, or exact Cedar permission denied. Plain-text explanation.", body = String, content_type = "text/plain"),
        (status = 500, description = "Administrative authorization gate failed. Plain-text body: authorization unavailable.", body = String, content_type = "text/plain")
    )
)]
pub(crate) async fn snapshot(State(state): State<AppState>) -> Json<Snapshot> {
    Json(snapshot_of(&state))
}

/// The one snapshot both surfaces read: the gated JSON admin endpoint
/// above and the root Prometheus exposition below take their readings
/// from the same retained sources, so the two never disagree about
/// which sources exist or what they counted.
fn snapshot_of(state: &AppState) -> Snapshot {
    static PROCESS_INSTANCE_ID: OnceLock<uuid::Uuid> = OnceLock::new();
    Snapshot {
        scope: Scope::Process,
        process_instance_id: *PROCESS_INSTANCE_ID.get_or_init(uuid::Uuid::new_v4),
        observation_epoch: state.observation_epoch,
        epoch_semantics: EpochSemantics::StateComposition,
        counter_lifetime: CounterLifetime::RetainedSourceInstance,
        consistency: Consistency::ApproximateNonTransactional,
        proxy: match state.proxy_plane.as_ref() {
            Some(plane) => ProxySnapshot::Configured {
                backend: Backend::ProxyPlane,
                counters: plane.metrics.snapshot().into(),
            },
            None => ProxySnapshot::NotConfigured,
        },
        budget: BudgetSnapshot::of(state.upload_budget.the_budget_pulse()),
        s3: match state.s3_observability.as_deref() {
            Some(observability) => S3Snapshot::Configured {
                counters: S3Counters::of(observability),
            },
            None => S3Snapshot::NotConfigured,
        },
        ledger: Unmeasured::NotMeasured,
    }
}

/// Prometheus text exposition at the root `GET /metrics` (DIST-06 /
/// HSP-541), the scrape surface the chart's opt-in ServiceMonitor
/// targets. It is deliberately not the admin snapshot: it carries no
/// credential check, like the `/health` probes it sits beside, so it
/// exposes only series that are safe to read in-cluster without
/// authentication -- the build identity (already public at `/health`)
/// and aggregate error counters. The detailed readings (budget
/// gauges and declarations, route counters, identities) stay behind
/// the gated `/api/v1/metrics` JSON snapshot above. A source that is
/// not configured emits no series at all: absence is never a
/// fabricated zero, exactly as in the JSON projection.
///
/// The series emitted here are the only ones the chart's
/// PrometheusRule alerts on; there are no HTTP-by-status counters in
/// this process, so no error-ratio rule over request status exists.
pub(crate) async fn prometheus(State(state): State<AppState>) -> axum::response::Response {
    let body = render_prometheus(&snapshot_of(&state));
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
        .into_response()
}

/// Renders the scrapeable subset of one snapshot in Prometheus
/// exposition format (version 0.0.4): HELP/TYPE lines followed by
/// one sample per series, in a fixed order.
fn render_prometheus(snapshot: &Snapshot) -> String {
    let mut out = String::new();
    out.push_str("# HELP hodei_build_info Build identity of this process.\n");
    out.push_str("# TYPE hodei_build_info gauge\n");
    out.push_str(&format!(
        "hodei_build_info{{service=\"hodei-artifacts-api\",version=\"{}\"}} 1\n",
        escape_label_value(env!("CARGO_PKG_VERSION"))
    ));
    if let ProxySnapshot::Configured { counters, .. } = &snapshot.proxy {
        out.push_str(
            "# HELP hodei_proxy_upstream_requests_total Egress calls to a proxy upstream.\n",
        );
        out.push_str("# TYPE hodei_proxy_upstream_requests_total counter\n");
        out.push_str(&format!(
            "hodei_proxy_upstream_requests_total {}\n",
            counters.upstream_requests
        ));
        out.push_str(
            "# HELP hodei_proxy_upstream_errors_total Egress calls to a proxy upstream that failed.\n",
        );
        out.push_str("# TYPE hodei_proxy_upstream_errors_total counter\n");
        out.push_str(&format!(
            "hodei_proxy_upstream_errors_total {}\n",
            counters.upstream_errors
        ));
    }
    if let S3Snapshot::Configured { counters } = &snapshot.s3 {
        out.push_str(
            "# HELP hodei_s3_read_route_integrity_failures_total Integrity verdicts raised by the S3 read route.\n",
        );
        out.push_str("# TYPE hodei_s3_read_route_integrity_failures_total counter\n");
        out.push_str(&format!(
            "hodei_s3_read_route_integrity_failures_total {}\n",
            counters.read_route.integrity_failures
        ));
    }
    out
}

/// Escapes a label value for the text exposition format: backslash,
/// double quote and line feed are backslash-escaped, in that order.
fn escape_label_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// The closed projection of the sources retained by this application state.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct Snapshot {
    /// Process scope, not a tenant view or a deployment aggregate.
    scope: Scope,
    /// Opaque UUIDv4 per process execution, initialized on the first snapshot.
    /// Not a start timestamp, PID, metric label or source-counter reset signal.
    process_instance_id: uuid::Uuid,
    /// Identifies state composition; retained sources can outlive this epoch.
    observation_epoch: uuid::Uuid,
    epoch_semantics: EpochSemantics,
    counter_lifetime: CounterLifetime,
    consistency: Consistency,
    /// No counters or backend are returned when the source is not configured.
    proxy: ProxySnapshot,
    /// Available gauges and configuration declarations occupy separate objects.
    budget: BudgetSnapshot,
    /// The retained S3 content store's route readings; no counters when
    /// the content store is not S3.
    s3: S3Snapshot,
    /// Ledger telemetry is not measured by this endpoint.
    ledger: Unmeasured,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Process,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum EpochSemantics {
    StateComposition,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum CounterLifetime {
    RetainedSourceInstance,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum Consistency {
    ApproximateNonTransactional,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum Backend {
    ProxyPlane,
    UploadAdmission,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Unmeasured {
    NotMeasured,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ProxySnapshot {
    NotConfigured,
    Configured {
        backend: Backend,
        counters: ProxyCounters,
    },
}

#[derive(Serialize, utoipa::ToSchema)]
struct ProxyCounters {
    hits: u64,
    misses: u64,
    revalidated: u64,
    refreshed: u64,
    stale: u64,
    negative_hits: u64,
    offline_hits: u64,
    offline_misses: u64,
    quarantined: u64,
    coalesced: u64,
    upstream_requests: u64,
    upstream_errors: u64,
}

impl From<crate::proxy::cache::MetricsSnapshot> for ProxyCounters {
    fn from(source: crate::proxy::cache::MetricsSnapshot) -> Self {
        Self {
            hits: source.hits,
            misses: source.misses,
            revalidated: source.revalidated,
            refreshed: source.refreshed,
            stale: source.stale,
            negative_hits: source.negative_hits,
            offline_hits: source.offline_hits,
            offline_misses: source.offline_misses,
            quarantined: source.quarantined,
            coalesced: source.coalesced,
            upstream_requests: source.upstream_requests,
            upstream_errors: source.upstream_errors,
        }
    }
}

/// The S3 content store's route readings. The state follows the proxy's
/// discipline: a store wired at composition publishes its four measured
/// groups, and a deployment whose content store is not S3 has neither
/// counters nor backend -- absence is `not_configured`, never a zero.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum S3Snapshot {
    NotConfigured,
    Configured {
        counters: S3Counters,
    },
}

/// The four measured groups the retained S3 store already publishes:
/// the routes' object-store operations and bytes, the staging cleanups
/// and the publication settlements. The counters travel verbatim from
/// the store's own snapshots; this endpoint adds no instrumentation.
#[derive(Serialize, utoipa::ToSchema)]
struct S3Counters {
    /// The write route's object-store operations, hash starts and
    /// publication-barrier waits.
    write_route: S3WriteRouteCounters,
    /// The read route's wire operations, the bytes it served and the
    /// integrity verdicts it raised.
    read_route: S3ReadRouteCounters,
    /// The staging objects dropped after terminal publications, and the
    /// drops that failed.
    staging_cleanup: S3StagingCleanupCounters,
    /// The typed verdicts the publications ended in, and the refusal
    /// kinds that fed them.
    settlements: S3SettlementCounters,
}

impl S3Counters {
    fn of(observability: &dyn crate::app_state::S3Observability) -> Self {
        Self {
            write_route: S3WriteRouteCounters::from(observability.the_write_route_snapshot()),
            read_route: S3ReadRouteCounters::from(observability.the_read_route_snapshot()),
            staging_cleanup: S3StagingCleanupCounters::from(
                observability.the_staging_cleanup_snapshot(),
            ),
            settlements: S3SettlementCounters::from(observability.the_settlements()),
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct S3WriteRouteCounters {
    put_object: u64,
    create_multipart: u64,
    upload_part: u64,
    upload_part_copy: u64,
    complete_multipart: u64,
    copy_object: u64,
    abort_multipart: u64,
    hashers_started: u64,
    gate_lock_waits: u64,
    gate_lock_wait_nanos: u64,
}

impl From<hodei_hub_s3::WriteRouteSnapshot> for S3WriteRouteCounters {
    fn from(source: hodei_hub_s3::WriteRouteSnapshot) -> Self {
        Self {
            put_object: source.put_object,
            create_multipart: source.create_multipart,
            upload_part: source.upload_part,
            upload_part_copy: source.upload_part_copy,
            complete_multipart: source.complete_multipart,
            copy_object: source.copy_object,
            abort_multipart: source.abort_multipart,
            hashers_started: source.hashers_started,
            gate_lock_waits: source.gate_lock_waits,
            gate_lock_wait_nanos: source.gate_lock_wait_nanos,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct S3ReadRouteCounters {
    gets: u64,
    range_gets: u64,
    heads: u64,
    bytes_served: u64,
    integrity_failures: u64,
}

impl From<hodei_hub_s3::ReadRouteSnapshot> for S3ReadRouteCounters {
    fn from(source: hodei_hub_s3::ReadRouteSnapshot) -> Self {
        Self {
            gets: source.gets,
            range_gets: source.range_gets,
            heads: source.heads,
            bytes_served: source.bytes_served,
            integrity_failures: source.integrity_failures,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct S3StagingCleanupCounters {
    dropped: u64,
    failed: u64,
}

impl From<hodei_hub_s3::StagingCleanupSnapshot> for S3StagingCleanupCounters {
    fn from(source: hodei_hub_s3::StagingCleanupSnapshot) -> Self {
        Self {
            dropped: source.dropped,
            failed: source.failed,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct S3SettlementCounters {
    written_under_condition: u64,
    written_verified: u64,
    settled_deduplicated: u64,
    settled_repaired: u64,
    settled_unsettled: u64,
    refused_precondition: u64,
    refused_conflict: u64,
    refused_lost_acks: u64,
}

impl From<hodei_hub_s3::PublicationSettlements> for S3SettlementCounters {
    fn from(source: hodei_hub_s3::PublicationSettlements) -> Self {
        Self {
            written_under_condition: source.written_under_condition,
            written_verified: source.written_verified,
            settled_deduplicated: source.settled_deduplicated,
            settled_repaired: source.settled_repaired,
            settled_unsettled: source.settled_unsettled,
            refused_precondition: source.refused_precondition,
            refused_conflict: source.refused_conflict,
            refused_lost_acks: source.refused_lost_acks,
        }
    }
}

/// A gauge's availability; absence never implies a measured zero.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reading<T> {
    Measured { value: T },
    NotConfigured,
    NotMeasured,
}

impl<T> Reading<T> {
    fn of(value: Option<T>) -> Self {
        match value {
            Some(value) => Self::Measured { value },
            None => Self::NotConfigured,
        }
    }
}

/// A configuration declaration, not a measured gauge or a durability promise.
#[derive(Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Declaration<T> {
    Declared { value: T },
    NotConfigured,
    NotMeasured,
}

impl<T> Declaration<T> {
    fn of(value: Option<T>) -> Self {
        match value {
            Some(value) => Self::Declared { value },
            None => Self::NotConfigured,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum BudgetMode {
    Joint,
    Isolated,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
enum Profile {
    Lean,
    Balanced,
    Throughput,
}

impl Profile {
    fn of(name: Option<&str>) -> Declaration<Self> {
        let value = match name {
            Some("lean") => Self::Lean,
            Some("balanced") => Self::Balanced,
            Some("throughput") => Self::Throughput,
            None => return Declaration::NotConfigured,
            Some(_) => return Declaration::NotMeasured,
        };
        Declaration::Declared { value }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct BudgetSnapshot {
    backend: Backend,
    mode: BudgetMode,
    measured: BudgetMeasured,
    declared: BudgetDeclared,
    admission_histograms: AdmissionHistograms,
}

/// The two successful-admission operations, not transfer or upstream durations.
#[derive(Serialize, utoipa::ToSchema)]
struct AdmissionHistograms {
    validation: AdmissionHistogramReading,
    maintenance: AdmissionHistogramReading,
}

#[derive(Serialize, utoipa::ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum AdmissionHistogramReading {
    Measured {
        /// Retained successful admissions; refused or cancelled attempts are excluded.
        count: u64,
        /// Sum of their admission latencies in nanoseconds, not a percentile.
        sum_ns: u64,
        /// Inclusive cumulative buckets, ending with the infinite bucket.
        buckets: Vec<AdmissionBucket>,
        /// False after at least one sample was omitted; the counts are then partial.
        complete: bool,
    },
    /// A busy or poisoned recorder could not be read; no fabricated counters.
    NotMeasured,
}

#[derive(Serialize, utoipa::ToSchema)]
struct AdmissionBucket {
    /// Inclusive nanosecond bound; explicit null represents positive infinity.
    #[schema(required = true)]
    upper_bound_ns: Option<u64>,
    count: u64,
}

impl AdmissionHistogramReading {
    fn of(source: Option<crate::upload_budget::AdmissionHistogramSnapshot>) -> Self {
        match source {
            None => Self::NotMeasured,
            Some(source) => Self::Measured {
                count: source.count,
                sum_ns: source.sum_ns,
                complete: source.complete,
                buckets: crate::upload_budget::ADMISSION_BUCKET_UPPER_BOUNDS_NS
                    .into_iter()
                    .map(Some)
                    .chain(std::iter::once(None))
                    .zip(source.cumulative_counts)
                    .map(|(upper_bound_ns, count)| AdmissionBucket {
                        upper_bound_ns,
                        count,
                    })
                    .collect(),
            },
        }
    }
}

impl AdmissionHistograms {
    fn of(source: crate::upload_budget::AdmissionHistogramsPulse) -> Self {
        Self {
            validation: AdmissionHistogramReading::of(source.validation),
            maintenance: AdmissionHistogramReading::of(source.maintenance),
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
struct BudgetMeasured {
    available_pool_bytes: usize,
    available_upload_slots: usize,
    available_validation_slots: Reading<usize>,
    available_multipart_sessions: Reading<usize>,
    available_multipart_bytes: Reading<usize>,
    available_maintenance_transfers: Reading<usize>,
    available_maintenance_bytes: Reading<usize>,
    available_spool_bytes: Reading<usize>,
    recorded_verdicts: usize,
}

#[derive(Serialize, utoipa::ToSchema)]
struct BudgetDeclared {
    profile: Declaration<Profile>,
    per_replica_bytes: Declaration<usize>,
    replicas: Declaration<u32>,
    deployment_ceiling_bytes: Declaration<usize>,
    spool_limit_bytes: Declaration<usize>,
}

impl BudgetSnapshot {
    fn of(pulse: BudgetPulse) -> Self {
        // An unlimited spool has no semaphore to read. It is not zero free
        // bytes; its zero declaration and its unmeasured gauge stay separate.
        let available_spool_bytes = match pulse.spool.as_ref() {
            None => Reading::NotConfigured,
            Some(spool) => match spool.available_bytes {
                Some(value) => Reading::Measured { value },
                None => Reading::NotMeasured,
            },
        };
        Self {
            backend: Backend::UploadAdmission,
            admission_histograms: AdmissionHistograms::of(pulse.admission_histograms),
            mode: if pulse.joint {
                BudgetMode::Joint
            } else {
                BudgetMode::Isolated
            },
            measured: BudgetMeasured {
                available_pool_bytes: pulse.available_pool_bytes,
                available_upload_slots: pulse.available_upload_slots,
                available_validation_slots: Reading::of(pulse.available_validation_slots),
                available_multipart_sessions: Reading::of(pulse.available_multipart_sessions),
                available_multipart_bytes: Reading::of(pulse.available_multipart_bytes),
                available_maintenance_transfers: Reading::of(pulse.available_maintenance_transfers),
                available_maintenance_bytes: Reading::of(pulse.available_maintenance_bytes),
                available_spool_bytes,
                recorded_verdicts: pulse.recorded_verdicts,
            },
            declared: BudgetDeclared {
                profile: Profile::of(pulse.profile),
                per_replica_bytes: Declaration::of(pulse.per_replica_bytes),
                replicas: Declaration::of(pulse.replicas),
                deployment_ceiling_bytes: Declaration::of(pulse.deployment_ceiling_bytes),
                spool_limit_bytes: Declaration::of(
                    pulse.spool.map(|spool| spool.declared_limit_bytes),
                ),
            },
        }
    }
}

#[cfg(test)]
mod snapshot_pull_tests {
    use async_trait::async_trait;
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const SECRET: &[u8] = b"snapshot-test-secret-with-at-least-32-bytes";

    fn token() -> String {
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &json!({"sub": "hrn:hodei:iam::acme:User/alice", "account": "acme",
                "iss": "snapshot-fixture", "aud": "snapshot-pull", "exp": 4000000000u64}),
            &jsonwebtoken::EncodingKey::from_secret(SECRET),
        )
        .unwrap()
    }

    async fn request(
        state: crate::AppState,
        enabled: bool,
        credential: Option<&str>,
    ) -> (StatusCode, Value) {
        let (status, headers, body) = response(state, enabled, credential, "/api/v1/metrics").await;
        let expected_media = if status == StatusCode::OK {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        };
        assert_eq!(headers["content-type"], expected_media);
        if status == StatusCode::UNAUTHORIZED {
            assert_eq!(headers["www-authenticate"], "Bearer");
            assert_eq!(body, "unauthorized");
        }
        if status == StatusCode::FORBIDDEN {
            assert!(
                [
                    "administrative API disabled",
                    "administrative API requires authentication",
                    "administrative permission denied",
                ]
                .contains(&body.as_str())
            );
        }
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }

    async fn response(
        state: crate::AppState,
        enabled: bool,
        credential: Option<&str>,
        uri: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut config = crate::AppConfig::default();
        config.security.admin_api_enabled = enabled;
        let app = crate::router::build_router(state, &config);
        let mut request = Request::builder().uri(uri);
        if let Some(credential) = credential {
            request = request.header("authorization", format!("Bearer {credential}"));
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let limit = if uri == crate::openapi::DOCUMENT_URL {
            1024 * 1024
        } else {
            65536
        };
        let bytes = axum::body::to_bytes(response.into_body(), limit)
            .await
            .unwrap();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn the_root_metrics_exposition_is_scrapeable_without_the_admin_gate() {
        // The Prometheus scrape surface is not the admin surface: with
        // the administrative API disabled and no credential, the root
        // exposition still answers, in text format, with the build
        // identity only. Unconfigured sources emit no series at all,
        // and no admin-snapshot detail (budget gauges, identities)
        // leaks into the scrapeable subset.
        let (status, headers, body) = response(state(Some(EXACT)), false, None, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers["content-type"],
            "text/plain; version=0.0.4; charset=utf-8"
        );
        assert!(body.contains("# TYPE hodei_build_info gauge\n"));
        assert!(body.contains(&format!(
            "hodei_build_info{{service=\"hodei-artifacts-api\",version=\"{}\"}} 1\n",
            env!("CARGO_PKG_VERSION")
        )));
        assert!(!body.contains("hodei_proxy_upstream"), "{body}");
        assert!(!body.contains("hodei_s3_read_route"), "{body}");
        assert!(!body.contains("available_pool_bytes"), "{body}");
        assert!(!body.contains("process_instance_id"), "{body}");
        assert!(body.ends_with('\n'), "{body}");
    }

    #[tokio::test]
    async fn the_root_metrics_exposition_carries_the_configured_error_counters() {
        use hodei_hub_s3::ReadRouteSnapshot;

        let fixture = FixtureS3Store {
            write_route: Default::default(),
            read_route: ReadRouteSnapshot {
                integrity_failures: 2,
                ..Default::default()
            },
            staging_cleanup: Default::default(),
            settlements: Default::default(),
        };
        let fetcher = crate::proxy::fetch::ProxyFetcher::new(
            crate::proxy::egress::EgressPolicy::default(),
            crate::proxy::fetch::FetchLimits::default(),
            4,
        )
        .with_offline(true);
        let plane = Arc::new(crate::proxy::ProxyPlane::new(
            fetcher,
            Arc::new(UnusedLedger),
        ));
        plane.metrics.record_upstream_request();
        plane.metrics.record_upstream_request();
        plane.metrics.record_upstream_error();
        let state = state(Some(EXACT))
            .with_proxy_plane(plane)
            .with_s3_observability(Arc::new(fixture));
        let (status, _, body) = response(state, false, None, "/metrics").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("# TYPE hodei_proxy_upstream_errors_total counter\n"));
        assert!(
            body.contains("hodei_proxy_upstream_requests_total 2\n"),
            "{body}"
        );
        assert!(
            body.contains("hodei_proxy_upstream_errors_total 1\n"),
            "{body}"
        );
        assert!(
            body.contains("hodei_s3_read_route_integrity_failures_total 2\n"),
            "{body}"
        );
    }

    #[test]
    fn label_values_escape_backslash_quote_and_line_feed() {
        assert_eq!(super::escape_label_value("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
        assert_eq!(super::escape_label_value("plain-0.7.0"), "plain-0.7.0");
    }
    use hodei_iam::features::{
        create_policy::{
            dto::{CreatePolicyCommand, CreatedPolicy},
            error::CreatePolicyError,
            ports::CreatePolicyPort,
        },
        delete_policy::{error::DeletePolicyError, ports::DeletePolicyPort},
        evaluate_iam_policies::ports::{PolicyFinderError, PolicyFinderPort},
        get_policy::{dto::PolicyView, error::GetPolicyError, ports::PolicyReader},
        list_policies::{
            dto::{ListPoliciesQuery, ListPoliciesResponse},
            error::ListPoliciesError,
            ports::PolicyLister,
        },
        update_policy::{
            dto::{PolicyView as UpdatedPolicyView, UpdatePolicyCommand},
            error::UpdatePolicyError,
            ports::UpdatePolicyPort,
        },
    };
    use hodei_policies::build_schema::{error::BuildSchemaError, ports::SchemaStoragePort};
    use kernel::{
        Hrn,
        domain::policy::{HodeiPolicy, HodeiPolicySet, PolicyId},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    const SCHEMA_ID: &str = "partial-iam-schema";
    const UNUSED_OPERATION: &str = "operation outside the memory fixture's scope";

    // Only the storage ports are doubles. Recorded commands survive router clones
    // within this test, not a process restart or a database failure.
    #[derive(Clone, Default)]
    struct MemoryIamStorage {
        writes: Arc<Mutex<Vec<CreatePolicyCommand>>>,
        list_calls: Arc<AtomicUsize>,
        schema_reads: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl SchemaStoragePort for MemoryIamStorage {
        async fn save_schema(
            &self,
            _schema_json: String,
            _version: Option<String>,
        ) -> Result<String, BuildSchemaError> {
            Err(BuildSchemaError::SchemaStorageError(
                UNUSED_OPERATION.into(),
            ))
        }

        async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
            Err(BuildSchemaError::SchemaStorageError(
                UNUSED_OPERATION.into(),
            ))
        }

        async fn get_schema_by_version(
            &self,
            version: &str,
        ) -> Result<Option<String>, BuildSchemaError> {
            assert_eq!(
                version, SCHEMA_ID,
                "validation must use the declared schema"
            );
            self.schema_reads.fetch_add(1, Ordering::SeqCst);
            Ok(Some(
                json!({
                    "format": "cedar-schema-fragments-v1",
                    "fragments": [serde_json::from_str::<serde_json::Value>(SCHEMA).unwrap()]
                })
                .to_string(),
            ))
        }

        async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
            Err(BuildSchemaError::SchemaStorageError(
                UNUSED_OPERATION.into(),
            ))
        }

        async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
            Err(BuildSchemaError::SchemaStorageError(
                UNUSED_OPERATION.into(),
            ))
        }
    }

    #[async_trait]
    impl CreatePolicyPort for MemoryIamStorage {
        async fn create(
            &self,
            command: CreatePolicyCommand,
        ) -> Result<CreatedPolicy, CreatePolicyError> {
            let mut writes = self.writes.lock().unwrap();
            if writes
                .iter()
                .any(|stored| stored.policy_id == command.policy_id)
            {
                return Err(CreatePolicyError::PolicyAlreadyExists(command.policy_id));
            }
            let policy = HodeiPolicy::new(
                PolicyId::new(command.policy_id.clone()),
                command.policy_content.clone(),
            );
            writes.push(command);
            Ok(CreatedPolicy {
                policy,
                created_at: None,
                updated_at: None,
            })
        }
    }

    #[async_trait]
    impl PolicyReader for MemoryIamStorage {
        async fn get_by_hrn(&self, _hrn: &Hrn) -> Result<PolicyView, GetPolicyError> {
            Err(GetPolicyError::RepositoryError(UNUSED_OPERATION.into()))
        }
    }

    #[async_trait]
    impl PolicyLister for MemoryIamStorage {
        async fn list(
            &self,
            _query: ListPoliciesQuery,
        ) -> Result<ListPoliciesResponse, ListPoliciesError> {
            self.list_calls.fetch_add(1, Ordering::SeqCst);
            Err(ListPoliciesError::RepositoryError(UNUSED_OPERATION.into()))
        }
    }

    #[async_trait]
    impl UpdatePolicyPort for MemoryIamStorage {
        async fn update(
            &self,
            _command: UpdatePolicyCommand,
        ) -> Result<UpdatedPolicyView, UpdatePolicyError> {
            Err(UpdatePolicyError::StorageError(UNUSED_OPERATION.into()))
        }
    }

    #[async_trait]
    impl DeletePolicyPort for MemoryIamStorage {
        async fn delete(&self, _policy_id: &str) -> Result<(), DeletePolicyError> {
            Err(DeletePolicyError::StorageError(UNUSED_OPERATION.into()))
        }
    }

    #[async_trait]
    impl PolicyFinderPort for MemoryIamStorage {
        async fn get_effective_policies(
            &self,
            _principal_hrn: &Hrn,
        ) -> Result<HodeiPolicySet, PolicyFinderError> {
            Err(PolicyFinderError::RepositoryError(UNUSED_OPERATION.into()))
        }
    }

    const SCHEMA: &str = r#"{"Iam":{"entityTypes":{"User":{}},"actions":{}},"Admin":{"entityTypes":{"Adminapi":{}},"actions":{"AccessAdminApi":{"appliesTo":{"principalTypes":["Iam::User"],"resourceTypes":["Admin::Adminapi"]}}}}}"#;

    fn state(policy: Option<&str>) -> crate::AppState {
        let storage = Arc::new(MemoryIamStorage::default());
        let root = crate::composition_root::CompositionRoot::production(storage.clone(), storage);
        let state = crate::AppState::from_composition_root("test".into(), root);
        let Some(policy) = policy else {
            return state;
        };
        let cedar = hodei_authz::cedar::CedarAuthorizer::from_policies(
            policy,
            cedar_policy::Entities::empty(),
            Arc::new(hodei_authz::hrn_mapper::HrnCedarMapper),
            cedar_policy::Schema::from_json_str(SCHEMA).unwrap(),
        )
        .unwrap();
        state
            .with_authenticator(Arc::new(
                crate::auth::JwtAuthenticator::new(
                    SECRET,
                    "snapshot-fixture".into(),
                    "snapshot-pull".into(),
                )
                .unwrap(),
            ))
            .with_authorization(Arc::new(crate::authorization::SharedAuthorizer::new(
                Arc::new(cedar),
            )))
    }

    const EXACT: &str = r#"permit(principal, action == Admin::Action::"AccessAdminApi", resource == Admin::Adminapi::"hrn:hodei:admin:global:acme:adminapi/get-metrics");"#;
    const OTHER: &str = r#"permit(principal, action == Admin::Action::"AccessAdminApi", resource == Admin::Adminapi::"hrn:hodei:admin:global:acme:adminapi/get-schemas-load");"#;

    #[tokio::test]
    async fn metrics_require_opt_in_complete_authentication_and_exact_cedar_permission() {
        // JWT verification, Cedar and the production router are real; only storage is in memory.
        let token = token();
        assert_eq!(
            request(state(Some(EXACT)), false, Some(&token)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(state(None), true, Some(&token)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(state(Some(EXACT)), true, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(state(Some(EXACT)), true, Some("invalid")).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(state(Some("")), true, Some(&token)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(state(Some(OTHER)), true, Some(&token)).await.0,
            StatusCode::FORBIDDEN
        );
        let (status, body) = request(state(Some(EXACT)), true, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["scope"], "process");
        assert_eq!(body["proxy"]["status"], "not_configured");
        assert!(body["proxy"].get("counters").is_none());
        assert_eq!(body["s3"], json!({"status": "not_configured"}));
        assert_eq!(body["ledger"]["status"], "not_measured");
        assert_eq!(body["budget"]["mode"], "isolated");
        assert_eq!(
            body["budget"]["measured"]["available_validation_slots"]["status"],
            "not_configured"
        );
        assert_eq!(
            body["budget"]["declared"]["deployment_ceiling_bytes"]["status"],
            "not_configured"
        );
        let document = served_metrics_document().await;
        assert_snapshot_contract(&document, &body);
    }

    #[tokio::test]
    async fn a_failing_audit_sink_is_reported_and_never_turns_into_a_decision() {
        // The audit trail is best-effort: a sink that cannot persist reports
        // the loss and moves on, so the caller's answer is decided before the
        // trail is written and never held hostage by the observability path.
        use crate::audit::{AuditResult, FailingAuditSink, InMemoryAuditSink};
        use crate::handlers::record_audit;

        let failing = Arc::new(FailingAuditSink::new());
        let failing_state = state(Some(EXACT)).with_audit_sink(failing.clone());
        record_audit(
            &failing_state,
            "hrn:hodei:iam::acme:User/alice",
            "acme",
            "read",
            "resource",
            AuditResult::Allowed,
            "correlation-1",
        );
        assert_eq!(failing.attempts(), 1, "the sink received the event");

        // Contrast: the same call on a healthy sink persists the event with
        // the same correlation, so the difference is the sink, not the caller.
        let memory = Arc::new(InMemoryAuditSink::new());
        let healthy_state = state(Some(EXACT)).with_audit_sink(memory.clone());
        record_audit(
            &healthy_state,
            "hrn:hodei:iam::acme:User/alice",
            "acme",
            "read",
            "resource",
            AuditResult::Allowed,
            "correlation-1",
        );
        let events = memory.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].correlation_id(), "correlation-1");
        assert_eq!(events[0].actor(), "hrn:hodei:iam::acme:User/alice");
        assert_eq!(events[0].tenant(), "acme");
    }

    #[tokio::test]
    async fn successful_public_admissions_publish_histograms_from_the_same_budget() {
        use crate::upload_budget::{UploadBudget, UploadBudgetLimits};
        use std::{future::Future, task::Poll, time::Duration};

        let budget = UploadBudget::new(UploadBudgetLimits {
            max_metadata_bytes: 1024,
            max_payload_bytes: 1024,
            max_in_flight_bytes: 1024,
            max_concurrent_uploads: 1,
            acquire_timeout: Duration::from_secs(30),
            retry_after_secs: 1,
        });
        let state = state(Some(EXACT)).with_upload_budget(budget.clone());
        let credential = token();
        let (status, before) = request(state.clone(), true, Some(&credential)).await;
        assert_eq!(status, StatusCode::OK);

        // The existing isolated fallback uses the same slot and byte pool.
        // Poll while its real permit is held, then release it; no timer or sleep
        // stands in for actual queueing and admission.
        let blocker = budget.acquire(1024).await.unwrap();
        let validation_budget = budget.clone();
        let mut validation = Box::pin(validation_budget.acquire_validation(8));
        std::future::poll_fn(|cx| {
            assert!(matches!(validation.as_mut().poll(cx), Poll::Pending));
            Poll::Ready(())
        })
        .await;
        drop(blocker);
        let validation_lease = validation
            .await
            .expect("real validation admission succeeds");
        drop(validation_lease);

        let blocker = budget.acquire(1024).await.unwrap();
        let maintenance_budget = budget.clone();
        let mut maintenance = Box::pin(maintenance_budget.acquire_maintenance(8));
        std::future::poll_fn(|cx| {
            assert!(matches!(maintenance.as_mut().poll(cx), Poll::Pending));
            Poll::Ready(())
        })
        .await;
        drop(blocker);
        let maintenance_lease = maintenance
            .await
            .expect("real maintenance admission succeeds");
        drop(maintenance_lease);
        let (status, after) = request(state.clone(), true, Some(&credential)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before["process_instance_id"], after["process_instance_id"]);
        assert_eq!(before["observation_epoch"], after["observation_epoch"]);
        assert_eq!(before["budget"]["measured"], after["budget"]["measured"]);
        eprintln!(
            "both queued public admissions succeeded through budget clones; HTTP snapshots read the retained state"
        );

        // Inspect the new wire fields only AFTER both public operations succeed.
        let before_histograms = before["budget"]["admission_histograms"]
            .as_object()
            .expect("the HTTP budget snapshot must expose admission histograms");
        let after_histograms = after["budget"]["admission_histograms"].as_object().unwrap();
        let mut names: Vec<_> = after_histograms.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["maintenance", "validation"]);
        for operation in ["validation", "maintenance"] {
            let before = &before_histograms[operation];
            let after = &after_histograms[operation];
            assert_eq!(before["status"], "measured");
            assert_eq!(after["status"], "measured");
            assert_eq!(before["count"], 0);
            assert_eq!(
                after["count"].as_u64().unwrap(),
                before["count"].as_u64().unwrap() + 1
            );
            assert!(after["sum_ns"].as_u64().is_some());
            assert_eq!(after["complete"], true);
            let buckets = after["buckets"].as_array().unwrap();
            assert!(!buckets.is_empty());
            let mut previous = 0;
            for bucket in buckets {
                let count = bucket["count"].as_u64().unwrap();
                assert!(count >= previous && count <= 1);
                previous = count;
            }
            assert_eq!(buckets.last().unwrap()["upper_bound_ns"], Value::Null);
            assert_eq!(
                previous, 1,
                "the infinite bucket counts the actual admission"
            );
        }
        let recomposed = self::state(Some(EXACT)).with_upload_budget(budget);
        let other = request(recomposed, true, Some(&credential)).await.1;
        assert_ne!(other["observation_epoch"], after["observation_epoch"]);
        assert_eq!(
            other["budget"]["admission_histograms"],
            after["budget"]["admission_histograms"]
        );
        let document = served_metrics_document().await;
        for sample in [&before, &after, &other] {
            assert_snapshot_contract(&document, sample);
        }
    }

    /// An S3 store double: the four snapshot types are plain copyable
    /// counters, so the fixture carries the exact instant it reports.
    struct FixtureS3Store {
        write_route: hodei_hub_s3::WriteRouteSnapshot,
        read_route: hodei_hub_s3::ReadRouteSnapshot,
        staging_cleanup: hodei_hub_s3::StagingCleanupSnapshot,
        settlements: hodei_hub_s3::PublicationSettlements,
    }

    impl crate::app_state::S3Observability for FixtureS3Store {
        fn the_write_route_snapshot(&self) -> hodei_hub_s3::WriteRouteSnapshot {
            self.write_route
        }

        fn the_read_route_snapshot(&self) -> hodei_hub_s3::ReadRouteSnapshot {
            self.read_route
        }

        fn the_staging_cleanup_snapshot(&self) -> hodei_hub_s3::StagingCleanupSnapshot {
            self.staging_cleanup
        }

        fn the_settlements(&self) -> hodei_hub_s3::PublicationSettlements {
            self.settlements
        }
    }

    #[tokio::test]
    async fn a_connected_s3_store_publishes_its_route_counters_and_an_absent_one_reports_closed() {
        use hodei_hub_s3::{PublicationSettlements, ReadRouteSnapshot, StagingCleanupSnapshot, WriteRouteSnapshot};

        let fixture = FixtureS3Store {
            write_route: WriteRouteSnapshot {
                put_object: 3,
                create_multipart: 1,
                upload_part: 5,
                upload_part_copy: 2,
                complete_multipart: 1,
                copy_object: 1,
                abort_multipart: 1,
                hashers_started: 4,
                gate_lock_waits: 2,
                gate_lock_wait_nanos: 125_000,
            },
            read_route: ReadRouteSnapshot {
                gets: 7,
                range_gets: 2,
                heads: 4,
                bytes_served: 65_536,
                integrity_failures: 1,
            },
            staging_cleanup: StagingCleanupSnapshot {
                dropped: 3,
                failed: 1,
            },
            settlements: PublicationSettlements {
                written_under_condition: 2,
                written_verified: 1,
                settled_deduplicated: 1,
                settled_repaired: 1,
                settled_unsettled: 0,
                refused_precondition: 1,
                refused_conflict: 0,
                refused_lost_acks: 1,
            },
        };
        let credential = token();
        let (status, body) = request(
            state(Some(EXACT)).with_s3_observability(Arc::new(fixture)),
            true,
            Some(&credential),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["s3"]["status"], "configured");
        assert_eq!(body["s3"]["counters"]["write_route"]["put_object"], 3);
        assert_eq!(body["s3"]["counters"]["write_route"]["gate_lock_wait_nanos"], 125_000);
        assert_eq!(body["s3"]["counters"]["read_route"]["bytes_served"], 65_536);
        assert_eq!(body["s3"]["counters"]["read_route"]["integrity_failures"], 1);
        assert_eq!(body["s3"]["counters"]["staging_cleanup"]["dropped"], 3);
        assert_eq!(body["s3"]["counters"]["staging_cleanup"]["failed"], 1);
        assert_eq!(
            body["s3"]["counters"]["settlements"]["settled_deduplicated"],
            1
        );
        assert_eq!(
            body["s3"]["counters"]["settlements"]["written_under_condition"],
            2
        );
        assert_eq!(body["s3"]["counters"]["settlements"]["refused_lost_acks"], 1);
        // The wire vocabulary is closed: exactly the four measured groups,
        // each with exactly the fields its wrapper snapshot publishes.
        let counters = body["s3"]["counters"]
            .as_object()
            .expect("a configured section carries its counters");
        let mut groups: Vec<_> = counters.keys().map(String::as_str).collect();
        groups.sort_unstable();
        assert_eq!(
            groups,
            ["read_route", "settlements", "staging_cleanup", "write_route"]
        );
        for (group, expected) in [
            ("write_route", 10),
            ("read_route", 5),
            ("staging_cleanup", 2),
            ("settlements", 8),
        ] {
            assert_eq!(
                counters[group].as_object().unwrap().len(),
                expected,
                "the {group} group must carry exactly its measured fields"
            );
        }
        let document = served_metrics_document().await;
        assert_snapshot_contract(&document, &body);

        // The same composition without a store: the section closes and
        // carries no counters, and a zero was never fabricated.
        let (status, bare) = request(state(Some(EXACT)), true, Some(&credential)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bare["s3"], json!({"status": "not_configured"}));
        assert!(bare["s3"].get("counters").is_none());
        assert_snapshot_contract(&document, &bare);
    }

    fn process_instance_id(body: &Value) -> uuid::Uuid {
        let text = body["process_instance_id"]
            .as_str()
            .expect("the authorized snapshot must expose process_instance_id");
        let id = uuid::Uuid::parse_str(text).expect("the process identity must be a UUID");
        assert_eq!(id.as_bytes()[6] & 0xf0, 0x40, "UUID version must be four");
        assert_eq!(
            id.as_bytes()[8] & 0xc0,
            0x80,
            "UUID variant must be RFC 4122"
        );
        id
    }

    async fn process_instance_sample() -> Value {
        let token = token();
        assert_eq!(
            request(state(Some(EXACT)), false, Some(&token)).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request(state(Some(EXACT)), true, None).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            request(state(Some(OTHER)), true, Some(&token)).await.0,
            StatusCode::FORBIDDEN
        );
        let first = state(Some(EXACT));
        let (status, before) = request(first.clone(), true, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, again) = request(first, true, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, recomposed) = request(state(Some(EXACT)), true, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(before["scope"], "process");
        assert_eq!(before["observation_epoch"], again["observation_epoch"]);
        assert_ne!(before["observation_epoch"], recomposed["observation_epoch"]);
        assert_eq!(before["epoch_semantics"], "state_composition");
        assert_eq!(before["counter_lifetime"], "retained_source_instance");
        let id = process_instance_id(&before);
        assert_eq!(id, process_instance_id(&again));
        assert_eq!(id, process_instance_id(&recomposed));
        json!({"process_instance_id": id})
    }

    const PROCESS_PROBE_MARKER: &str = "PROCESS_INSTANCE_PROBE=";

    struct ProbeDeadline {
        done: Option<std::sync::mpsc::Sender<()>>,
        watcher: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for ProbeDeadline {
        fn drop(&mut self) {
            drop(self.done.take());
            if let Some(watcher) = self.watcher.take() {
                let _ = watcher.join();
            }
        }
    }

    #[tokio::test]
    async fn process_instance_probe() {
        let _deadline = if std::env::var_os("HODEI_PROCESS_INSTANCE_PROBE_CHILD").is_some() {
            let (done, completion) = std::sync::mpsc::channel::<()>();
            let watcher = std::thread::spawn(move || {
                if matches!(
                    completion.recv_timeout(std::time::Duration::from_secs(10)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    eprintln!("the child process probe exceeded its self-watchdog deadline");
                    std::process::exit(124);
                }
            });
            Some(ProbeDeadline {
                done: Some(done),
                watcher: Some(watcher),
            })
        } else {
            None
        };
        let sample = process_instance_sample().await;
        println!("{PROCESS_PROBE_MARKER}{sample}");
    }

    #[cfg(target_os = "linux")]
    async fn process_probe_from_new_execution() -> Value {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;

        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "handlers::metrics::snapshot_pull_tests::process_instance_probe",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("RUST_BACKTRACE", "0")
            .env("HODEI_PROCESS_INSTANCE_PROBE_CHILD", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the same test binary as a new process");
        // The unreaped child owns this PID until wait completes; opening its
        // pidfd now fences a later timeout signal against PID reuse.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, child.id().unwrap(), 0) };
        let mut custody_error =
            (fd < 0).then(|| format!("open child pidfd: {}", std::io::Error::last_os_error()));
        // A successful pidfd_open returns a new descriptor owned by this scope.
        let pidfd = (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd as i32) });
        let mut waited =
            tokio::time::timeout(std::time::Duration::from_secs(15), child.wait()).await;
        if !matches!(waited, Ok(Ok(_))) {
            custody_error.get_or_insert_with(|| "the child did not reach a reaped verdict".into());
            if let Some(pidfd) = &pidfd {
                // The signal targets the retained kernel handle, never a raw PID.
                let signaled = unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        pidfd.as_raw_fd(),
                        libc::SIGTERM,
                        std::ptr::null::<libc::siginfo_t>(),
                        0,
                    )
                };
                if signaled != 0 {
                    custody_error = Some(format!(
                        "signal child pidfd: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            waited = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
        }
        let status = match waited {
            Ok(Ok(status)) => status,
            _ => {
                // An OS failure cannot honestly promise bounded reaping. Keep
                // ownership alive for the native runner instead of orphaning it.
                eprintln!(
                    "UNKNOWN: probe not reaped after the post-signal deadline; retaining ownership"
                );
                loop {
                    if let Ok(status) = child.wait().await {
                        break status;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        };
        assert!(
            custody_error.is_none(),
            "probe infrastructure failed after reap: {custody_error:?}"
        );
        let mut stdout = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(16384)
            .read_to_string(&mut stdout)
            .await
            .unwrap();
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .take(16384)
            .read_to_string(&mut stderr)
            .await
            .unwrap();
        assert!(
            status.success(),
            "probe failed: {status}\n{stdout}\n{stderr}"
        );
        assert!(
            stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "the child must execute exactly one non-ignored case: {stdout}"
        );
        let samples: Vec<_> = stdout
            .lines()
            .filter_map(|line| {
                line.split_once(PROCESS_PROBE_MARKER)
                    .map(|(_, sample)| sample)
            })
            .collect();
        assert_eq!(samples.len(), 1, "one structured probe result: {stdout}");
        let sample: Value = serde_json::from_str(samples[0]).expect("the child's JSON result");
        process_instance_id(&sample);
        eprintln!("new execution native stdout:\n{stdout}");
        if !stderr.is_empty() {
            eprintln!("new execution native stderr:\n{stderr}");
        }
        sample
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn process_identity_survives_recomposition_and_changes_between_executions() {
        let parent = process_instance_sample().await;
        let first = process_probe_from_new_execution().await;
        let second = process_probe_from_new_execution().await;
        assert_ne!(
            process_instance_id(&first),
            process_instance_id(&second),
            "separate executions must not share a process identity"
        );
        assert_ne!(process_instance_id(&parent), process_instance_id(&first));
        assert_ne!(process_instance_id(&parent), process_instance_id(&second));
    }

    struct UnusedLedger;

    #[async_trait]
    impl hodei_catalog::ProvenanceLedger for UnusedLedger {
        async fn record(
            &self,
            _: &hodei_catalog::ProvenanceReceipt,
        ) -> Result<(), hodei_catalog::CatalogError> {
            panic!("offline absence must not record a receipt")
        }

        async fn receipts_of(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<Vec<hodei_catalog::ProvenanceReceipt>, hodei_catalog::CatalogError> {
            panic!("an absent asset has no receipts to read")
        }
    }

    #[tokio::test]
    async fn instrumented_offline_resolution_is_published_without_network_or_identity_labels() {
        use hodei_catalog::{
            DigestScope, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode,
        };
        let fetcher = crate::proxy::fetch::ProxyFetcher::new(
            crate::proxy::egress::EgressPolicy::default(),
            crate::proxy::fetch::FetchLimits::default(),
            4,
        )
        .with_offline(true);
        let plane = Arc::new(crate::proxy::ProxyPlane::new(
            fetcher,
            Arc::new(UnusedLedger),
        ));
        let catalog = Arc::new(crate::upload_budget::test_support::InMemoryCatalog::default());
        let state = state(Some(EXACT))
            .with_proxy_plane(plane.clone())
            .with_catalog(catalog.clone(), catalog)
            .with_content_store(Arc::new(hodei_hub::blob::InMemoryBlobStore::empty()));
        let repository = RepositoryDescriptor {
            hrn: Hrn::from_string("hrn:hodei:artifacts:eu:acme:repository/private-repo").unwrap(),
            account: "acme".into(),
            repo_key: "private-repo".into(),
            format: RepositoryFormat::Raw,
            mode: RepositoryMode::Proxy,
            config: RepositoryConfig {
                version: 1,
                digest_scope: DigestScope::Global,
                config_settings: json!({"proxy": {"upstream": {"id": "private-upstream", "url": "https://private.invalid/releases/", "scopes": ["private/"]}}}),
            },
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        assert!(
            hodei_catalog::UpstreamConfig::of(&repository.config)
                .unwrap()
                .is_some()
        );
        let token = token();
        let before = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(before["proxy"]["status"], "configured");
        assert_eq!(before["proxy"]["counters"]["offline_misses"], 0);
        let result = crate::resolution::the_proxy_asset_as(
            &state,
            "acme",
            "private-actor",
            &repository,
            "private/missing.bin",
            None,
            None,
            "private-correlation",
        )
        .await;
        assert!(matches!(
            result,
            Err(crate::resolution::ResolutionError::Offline(_))
        ));
        let after = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(plane.metrics.snapshot().offline_misses, 1);
        assert_eq!(after["proxy"]["counters"]["offline_misses"], 1);
        assert_eq!(after["proxy"]["counters"]["upstream_requests"], 0);
        assert_eq!(after["observation_epoch"], before["observation_epoch"]);
        assert_eq!(after["proxy"]["counters"].as_object().unwrap().len(), 12);
        let encoded = after.to_string();
        for private in [
            "acme",
            "private-repo",
            "private-upstream",
            "private.invalid",
            "private-actor",
            "private-correlation",
            "missing.bin",
            &token,
        ] {
            assert!(!encoded.contains(private));
        }
        // A fresh composition can observe an existing plane; it must not reset its counters.
        let recomposed = self::state(Some(EXACT)).with_proxy_plane(plane);
        let other = request(recomposed, true, Some(&token)).await.1;
        assert_ne!(other["observation_epoch"], after["observation_epoch"]);
        assert_eq!(other["proxy"]["counters"]["offline_misses"], 1);
        let document = served_metrics_document().await;
        for sample in [&before, &after, &other] {
            assert_snapshot_contract(&document, sample);
        }

        // Pure counterprobes: the same configured wire sample must reject a
        // document with its variant removed or its discriminator corrupted.
        let schema = snapshot_schema(&document);
        let snapshot = resolve_schema(&document, schema);
        let proxy_reference = snapshot["properties"]["proxy"]["$ref"].as_str().unwrap();
        let proxy_pointer = proxy_reference.strip_prefix('#').unwrap();
        let mut missing_variant = document.clone();
        let variants = missing_variant.pointer_mut(proxy_pointer).unwrap()["oneOf"]
            .as_array_mut()
            .unwrap();
        let original_count = variants.len();
        variants.retain(|variant| variant["properties"]["status"]["enum"] != json!(["configured"]));
        assert_eq!(variants.len() + 1, original_count);
        assert!(!wire_matches(&missing_variant, schema, &after));
        let mut wrong_tag = document.clone();
        let configured = wrong_tag.pointer_mut(proxy_pointer).unwrap()["oneOf"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|variant| variant["properties"]["status"]["enum"] == json!(["configured"]))
            .unwrap();
        configured["properties"]["status"]["enum"] = json!(["not_configured"]);
        assert!(!wire_matches(&wrong_tag, schema, &after));
        assert!(!wire_matches(&document, &json!({"type": "object"}), &after));
    }

    #[tokio::test]
    async fn closed_local_projection_keeps_joint_declarations_out_of_measurements() {
        use crate::upload_budget::{
            BudgetProfile, DataPlaneLimits, UploadBudget, UploadBudgetLimits,
        };
        let budget = UploadBudget::the_joint_budget(
            UploadBudgetLimits {
                max_metadata_bytes: 1024,
                max_payload_bytes: 4096,
                max_in_flight_bytes: 1024,
                max_concurrent_uploads: 2,
                acquire_timeout: std::time::Duration::ZERO,
                retry_after_secs: 1,
            },
            DataPlaneLimits {
                profile: BudgetProfile::Lean,
                max_concurrent_validations: 1,
                max_multipart_sessions: 2,
                max_multipart_bytes: 1024,
                max_maintenance_transfers: 1,
                max_maintenance_bytes: 256,
                max_concurrent_per_account: 0,
                max_spool_bytes: 0,
                replicas: 2,
                per_replica_bytes: 1024,
            },
        );
        let state = state(Some(EXACT)).with_upload_budget(budget);
        let token = token();
        let (status, body) = request(state, true, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        let mut keys: Vec<_> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "budget",
                "consistency",
                "counter_lifetime",
                "epoch_semantics",
                "ledger",
                "observation_epoch",
                "process_instance_id",
                "proxy",
                "s3",
                "scope"
            ]
        );
        assert_eq!(body["epoch_semantics"], "state_composition");
        assert_eq!(body["counter_lifetime"], "retained_source_instance");
        assert_eq!(body["consistency"], "approximate_non_transactional");
        assert_eq!(body["budget"]["backend"], "upload_admission");
        assert_eq!(body["budget"]["mode"], "joint");
        assert_eq!(body["budget"]["measured"]["available_pool_bytes"], 1024);
        assert_eq!(
            body["budget"]["declared"]["deployment_ceiling_bytes"],
            json!({"status": "declared", "value": 2048})
        );
        assert!(
            body["budget"]["measured"]
                .get("deployment_ceiling_bytes")
                .is_none()
        );
        assert_eq!(
            body["budget"]["declared"]["profile"],
            json!({"status": "declared", "value": "lean"})
        );
        assert_eq!(
            body["budget"]["declared"]["spool_limit_bytes"],
            json!({"status": "declared", "value": 0})
        );
        assert_eq!(
            body["budget"]["measured"]["available_spool_bytes"],
            json!({"status": "not_measured"})
        );
        let document = served_metrics_document().await;
        assert_snapshot_contract(&document, &body);
    }

    #[tokio::test]
    async fn budget_reads_change_with_real_admission_and_restore_after_release() {
        let state = state(Some(EXACT));
        let token = token();
        let before = request(state.clone(), true, Some(&token)).await.1;
        let lease = state.upload_budget.acquire(1024).await.unwrap();
        let during = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(
            during["budget"]["measured"]["available_pool_bytes"]
                .as_u64()
                .unwrap()
                + 1024,
            before["budget"]["measured"]["available_pool_bytes"]
                .as_u64()
                .unwrap()
        );
        assert_eq!(
            during["budget"]["measured"]["available_upload_slots"]
                .as_u64()
                .unwrap()
                + 1,
            before["budget"]["measured"]["available_upload_slots"]
                .as_u64()
                .unwrap()
        );
        drop(lease);
        let after = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(before["budget"], after["budget"]);
        assert_eq!(before["observation_epoch"], during["observation_epoch"]);
        assert_eq!(before["observation_epoch"], after["observation_epoch"]);
        let other = request(self::state(Some(EXACT)), true, Some(&token))
            .await
            .1;
        assert_ne!(before["observation_epoch"], other["observation_epoch"]);

        // Read the public document only after the runtime admission assertions.
        let document = served_metrics_document().await;
        let operation = &document["paths"]["/api/v1/metrics"]["get"];
        assert!(
            operation.is_object(),
            "served contract is missing GET metrics"
        );
        assert!(operation.get("requestBody").is_none());
        assert!(
            operation
                .get("parameters")
                .is_none_or(|value| value.as_array().unwrap().is_empty())
        );
        assert_eq!(operation["security"], json!([{"bearer_auth": []}]));
        let responses = &operation["responses"];
        let mut statuses: Vec<_> = responses
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        statuses.sort_unstable();
        assert_eq!(statuses, ["200", "401", "403", "500"]);
        let schema = &responses["200"]["content"]["application/json"]["schema"];
        for sample in [&before, &during, &after, &other] {
            assert_wire_schema(&document, schema, sample);
        }
        for status in ["401", "403", "500"] {
            assert_eq!(
                responses[status]["content"]["text/plain"]["schema"]["type"],
                "string"
            );
        }
        assert_eq!(
            responses["401"]["headers"]["WWW-Authenticate"]["schema"]["type"],
            "string"
        );
        let canonical: Value =
            serde_json::from_slice(&crate::openapi::export_api_doc().unwrap()).unwrap();
        assert_eq!(document["paths"], canonical["paths"]);
    }

    async fn served_metrics_document() -> Value {
        let (status, headers, document) =
            response(state(Some(EXACT)), true, None, crate::openapi::DOCUMENT_URL).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["content-type"], "application/json");
        serde_json::from_str(&document).unwrap()
    }

    fn snapshot_schema(document: &Value) -> &Value {
        &document["paths"]["/api/v1/metrics"]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"]
    }

    fn resolve_schema<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
        match schema["$ref"].as_str() {
            Some(reference) => document
                .pointer(reference.strip_prefix('#').unwrap())
                .unwrap(),
            None => schema,
        }
    }

    fn assert_snapshot_contract(document: &Value, value: &Value) {
        assert_wire_schema(document, snapshot_schema(document), value);
    }

    fn assert_wire_schema(document: &Value, schema: &Value, value: &Value) {
        assert!(
            wire_matches(document, schema, value),
            "wire value does not match derived schema: {value}"
        );
    }

    #[test]
    fn wire_matcher_discriminates_histogram_value_families() {
        let document = json!({"components":{"schemas":{"Counter":{"type":"integer","minimum":0}}}});
        let cases = [
            (json!({"type":"boolean"}), json!(true), json!("true")),
            (
                json!({"type":"number","minimum":0}),
                json!(0.25),
                json!("0.25"),
            ),
            (
                json!({"type":["integer","null"],"minimum":0}),
                Value::Null,
                json!(false),
            ),
            (
                json!({"type":["integer","null"],"minimum":0}),
                json!(12),
                json!(0.5),
            ),
            (
                json!({"type":"array","items":{"$ref":"#/components/schemas/Counter"}}),
                json!([0, 2]),
                json!([0, "2"]),
            ),
            (
                json!({"type":"array","items":{"type":["integer","null"]}}),
                json!([1, null]),
                json!([true]),
            ),
        ];
        for (schema, valid, wrong_type) in cases {
            assert!(
                wire_matches(&document, &schema, &valid),
                "valid {valid} for {schema}"
            );
            assert!(
                !wire_matches(&document, &schema, &wrong_type),
                "wrong type {wrong_type} for {schema}"
            );
        }
        assert!(!wire_matches(
            &document,
            &json!({"type":"array"}),
            &json!([1])
        ));
        assert!(!wire_matches(
            &document,
            &json!({"type":"number","minimum":0}),
            &json!(-1)
        ));
        assert!(!wire_matches(
            &document,
            &json!({"type":"unsupported"}),
            &json!(true)
        ));
    }

    fn wire_matches(document: &Value, schema: &Value, value: &Value) -> bool {
        // This checks the derived metrics projection only, not arbitrary JSON Schema.
        if schema.get("$ref").is_some() {
            return wire_matches(document, resolve_schema(document, schema), value);
        }
        if let Some(variants) = schema["oneOf"].as_array() {
            return variants
                .iter()
                .filter(|variant| wire_matches(document, variant, value))
                .count()
                == 1;
        }
        if let Some(types) = schema["type"].as_array() {
            return !types.is_empty()
                && types.iter().any(|kind| {
                    if !kind.is_string() {
                        return false;
                    }
                    let mut branch = schema.clone();
                    branch["type"] = kind.clone();
                    wire_matches(document, &branch, value)
                });
        }
        if let Some(options) = schema["enum"].as_array() {
            if !options.contains(value) {
                return false;
            }
        }
        match schema["type"].as_str() {
            Some("object") => value.as_object().is_some_and(|object| {
                let (Some(required), Some(properties)) = (
                    schema["required"].as_array(),
                    schema["properties"].as_object(),
                ) else {
                    return false;
                };
                required
                    .iter()
                    .all(|key| object.contains_key(key.as_str().unwrap()))
                    && object.iter().all(|(key, value)| {
                        properties
                            .get(key)
                            .is_some_and(|child| wire_matches(document, child, value))
                    })
            }),
            Some("string") => value.is_string(),
            Some("boolean") => value.is_boolean(),
            Some("null") => value.is_null(),
            Some("array") => schema.get("items").is_some_and(|items| {
                value.as_array().is_some_and(|values| {
                    schema["minItems"]
                        .as_u64()
                        .is_none_or(|minimum| values.len() as u64 >= minimum)
                        && schema["maxItems"]
                            .as_u64()
                            .is_none_or(|maximum| values.len() as u64 <= maximum)
                        && values
                            .iter()
                            .all(|value| wire_matches(document, items, value))
                })
            }),
            Some("number") => value.as_f64().is_some_and(|number| {
                number.is_finite()
                    && schema["minimum"]
                        .as_f64()
                        .is_none_or(|minimum| number >= minimum)
                    && schema["maximum"]
                        .as_f64()
                        .is_none_or(|maximum| number <= maximum)
            }),
            Some("integer") => value.as_u64().is_some_and(|number| {
                schema["minimum"]
                    .as_u64()
                    .is_none_or(|minimum| number >= minimum)
                    && schema["maximum"]
                        .as_u64()
                        .is_none_or(|maximum| number <= maximum)
            }),
            _ => false,
        }
    }
}
