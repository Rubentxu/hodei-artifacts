//! HTTP routing for the Hodei Artifacts API.
//!
//! The router is built once during bootstrap and owns:
//! - the health probes (`/health`, `/health/ready`, `/health/live`)
//! - the versioned API surface (`/api/v1`)
//! - the OpenAPI / Swagger UI documentation
//! - the cross-cutting middleware (tracing, timeout, CORS)
//!
//! Keeping the router in the library target (instead of `main.rs`) is what
//! allows the HTTP contract to be asserted in-process without spawning a
//! server and binding a port.

use crate::app_state::AppState;
use crate::config::AppConfig;
use crate::handlers::health::{health_check, liveness, readiness};
use crate::openapi::{CONTRACT_VERSION, DOCUMENT_URL, SERVED_DOCUMENT, served_document_sha256};
use axum::{
    Extension, Router,
    body::Body,
    extract::State,
    http::{HeaderValue, Method, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use hodei_authz::{Credentials, VerifiedContext, verify_principal};
use kernel::Hrn;
use kernel::application::ports::clock::Identity;
use std::time::Duration;
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    timeout::TimeoutLayer,
    trace::{DefaultOnResponse, TraceLayer},
};
use tracing::Level;
use utoipa_swagger_ui::SwaggerUi;

/// How much room the `multipart` envelope gets on top of the file.
///
/// The limit that applies to an upload is the configured one, and it is the
/// limit of the *file*. The envelope --the boundaries and the headers of
/// the parts-- travels with it, so the transport gets this much more room
/// to read the body before it refuses it. It is a bound and not a
/// reservation: a client that sends fewer parts uses less.
const MULTIPART_ENVELOPE_SLACK: usize = 256 * 1024;

/// Build the Axum router with all routes and middleware.
pub fn build_router(mut app_state: AppState, config: &AppConfig) -> Router {
    let identity = app_state.identity.clone();
    app_state.content_routes_enabled = config.security.raw_api_enabled;
    app_state.investigation_api_enabled = config.security.investigation_api_enabled;
    // The administrative surface is closed unless it is explicitly enabled.
    // This service does not authenticate requests yet, so the default must
    // deny before any handler runs.
    let admin_api = admin_v1_routes(app_state.clone()).layer(middleware::from_fn_with_state(
        (config.security.admin_api_enabled, app_state.clone()),
        admin_gate,
    ));
    let repositories =
        repository_v1_routes(app_state.clone(), app_state.investigation_api_enabled);
    let api = admin_api.merge(repositories);
    // The raw content surface is a surface of its own, and it is **not**
    // under `/api/v1`: the administrative API and the endpoint that serves
    // packages are different things, and a client that talks to one has
    // no reason to believe it is talking to the other.
    let raw = if app_state.content_routes_enabled {
        raw_routes(app_state.clone())
    } else {
        Router::new()
    };
    // The packslip surface: the two signed lists a `mise` client reads.
    //
    // It is a surface of its own, and it does **not** depend on the raw
    // content surface: the specification of the profile says that a client
    // looks for the lists at the well-known paths of the host, and a
    // deployment that publishes packslip releases and closes the raw
    // surface would otherwise answer 404 to a client that is asking for
    // the lists of a profile it does publish. The bundles and the artifacts
    // the lists point at are assets of a raw repository, and the raw
    // surface serves them.
    //
    // The surface only exists when the profile is enabled: a deployment
    // that does not publish packslip releases has no such path, and the
    // answer is the 404 of a path that is not there.
    let packslip = if config.packslip.enabled {
        packslip_routes(app_state.clone())
    } else {
        Router::new()
    };
    // The OCI distribution pull surface (`/v2`), also a surface of its
    // own: the distribution protocol and the raw content surface serve
    // different clients, and neither is under the administrative API.
    let oci = if config.security.oci_api_enabled {
        oci_routes(app_state.clone())
    } else {
        Router::new()
    };

    // The MCP descriptor registry: the read dialect of the contract v0.1.
    // It is a surface of its own, like the raw content and the OCI
    // distribution ones: a client that talks to the registry of the
    // descriptors does not talk to the API of the administration.
    let mcp = mcp_routes(app_state.clone());

    // The health surface. The three endpoints answer three different
    // questions: `/health` is the legacy check, `/health/live` says that
    // the process lives and `/health/ready` says that the deployment can
    // serve. The last two are not the same answer, and answering the
    // readiness with the liveness is a lie that takes the deployment out
    // of rotation when it could still recover.
    let health = Router::new()
        .route("/health", get(health_check))
        .route("/health/ready", get(readiness))
        .route("/health/live", get(liveness))
        // The Prometheus scrape surface (DIST-06 / HSP-541): text
        // exposition at the root, beside the probes and outside the
        // gated `/api/v1` nest, so an in-cluster scraper needs no
        // administrative credential. The detailed snapshot stays at
        // `/api/v1/metrics` behind the admin gate.
        .route("/metrics", get(crate::handlers::metrics::prometheus))
        .with_state(app_state.clone());

    // The browser login surface (HSP-570): present only when the
    // deployment declared `security.authentication` and bootstrap wired
    // it; otherwise the paths are simply not mounted (404).
    let login = browser_login_routes(app_state.clone());

    let mut router = Router::new()
        // Health check endpoints
        .merge(health)
        // Browser OIDC login (`/auth/login`, `/auth/callback`).
        .merge(login)
        // The service discovery the Terraform CLI does at the host root:
        // the document that names the module registry of the account. The
        // CLI always fetches it over https, so a plain-http hub declares
        // the service in its CLI config (`host` + `services`) instead.
        .route(
            "/.well-known/terraform.json",
            get(crate::handlers::terraform_modules::discovery).with_state(app_state.clone()),
        )
        // API v1 routes
        .nest("/api/v1", api)
        // The raw content surface.
        .merge(raw)
        // The packslip surface, with the lists of the profile.
        .merge(packslip)
        // The read surface of the MCP descriptor registry.
        .merge(mcp)
        // The OCI distribution pull surface.
        .merge(oci)
        // Swagger UI - serve at /swagger-ui
        .merge(documentation_routes());
    router = with_http_layers(router, config);

    // The web console: the paths that belong to no surface of the service
    // are answered by the build of the console, and the routes of the
    // application are answered by the document that opens it. The paths
    // of the service keep their own answers: the console never captures
    // them.
    match crate::console::ConsoleAssets::the_console(&config.console) {
        Ok(Some(assets)) => {
            tracing::info!(
                base_path = %assets.base_path(),
                api_base_url = %assets.api_base_url(),
                "the web console is served by this service"
            );
            router = router.fallback_service(crate::console::ConsoleFallback::new(assets));
        }
        Ok(None) => {}
        Err(error) => {
            // The boot refuses a deployment that declares a console and
            // does not have one; this is the path of a service that was
            // wired without the boot, and it says what is wrong instead
            // of answering as if there were no console.
            tracing::error!(%error, "the console was declared but cannot be served");
        }
    }

    with_request_correlation(router, identity)
}

fn with_request_correlation(router: Router, identity: Identity) -> Router {
    router.layer(middleware::from_fn_with_state(
        identity,
        normalize_request_id,
    ))
}

async fn normalize_request_id(
    State(identity): State<Identity>,
    mut request: Request<Body>,
    next: Next,
) -> Response {
    // Use the audit contract before tracing sees the request. Inserting the
    // selected value also collapses repeated headers, so all later readers
    // observe the same ID without allocating another one.
    let correlation_id = crate::handlers::correlation_id(request.headers(), &identity);
    let value = match HeaderValue::from_str(&correlation_id) {
        Ok(value)
            if !correlation_id.is_empty()
                && correlation_id.len() <= 128
                && correlation_id.bytes().all(|byte| byte.is_ascii_graphic()) =>
        {
            value
        }
        _ => {
            use sha2::{Digest, Sha256};

            // Identity is a general String port, not an HTTP-safe ID port.
            // Canonicalize an unsafe generated value without allocating another
            // identity. Valid client IDs have already passed the audit contract
            // and never take this branch. SHA-256 hex is always 64 ASCII bytes.
            let canonical = format!("{:x}", Sha256::digest(correlation_id.as_bytes()));
            HeaderValue::from_str(&canonical).expect("SHA-256 hex is an HTTP header value")
        }
    };
    request.headers_mut().insert("x-request-id", value);
    next.run(request).await
}

fn with_http_layers(router: Router, config: &AppConfig) -> Router {
    router
        // Middleware layers (applied in reverse order)
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &Request<Body>| {
                    let correlation_id = request
                        .headers()
                        .get("x-request-id")
                        .and_then(|value| value.to_str().ok())
                        .filter(|value| {
                            !value.is_empty()
                                && value.len() <= 128
                                && value.chars().all(|character| {
                                    !character.is_control() && !character.is_whitespace()
                                })
                        })
                        .unwrap_or("-");
                    tracing::info_span!(
                        "http_request",
                        method = %request.method(),
                        // The path and not the URI: a query carries
                        // credentials --a token, a signed address-- and a
                        // trace is a place where they would stay.
                        uri = %request.uri().path(),
                        correlation_id = %correlation_id,
                    )
                })
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(config.server.request_timeout_secs),
        ))
        .layer(cors_layer(config))
}

/// The browser login surface mount (HSP-570): the router the
/// composition root wired into `app_state.login_routes` — the
/// `oidc_login_router_with_sessions` router of the `hodei-authn`
/// crate, handed over as an opaque router — or an empty router when
/// the deployment declared no `security.authentication`. The route
/// catalog extractor pins this mount by name and declares the
/// crate's four routes unannounced with their written justification.
fn browser_login_routes(app_state: AppState) -> Router {
    app_state.login_routes.clone().unwrap_or_default()
}

fn documentation_routes() -> Router {
    Router::new()
        .route(DOCUMENT_URL, get(served_document))
        .merge(SwaggerUi::new("/swagger-ui").config(utoipa_swagger_ui::Config::new([DOCUMENT_URL])))
}

async fn served_document() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE.as_str(), "application/json"),
            ("x-openapi-contract-version", CONTRACT_VERSION),
            ("x-openapi-sha256", served_document_sha256()),
            ("x-binary-version", env!("CARGO_PKG_VERSION")),
        ],
        SERVED_DOCUMENT,
    )
}

#[cfg(test)]
mod http_correlation_tests {
    use super::*;
    use crate::audit::{AuditContext, AuditEvent, AuditResult, AuditSink, InMemoryAuditSink};
    use kernel::application::ports::clock::{IdGenerator, SystemClock};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::ServiceExt;
    use tracing::{
        field::{Field, Visit},
        instrument::WithSubscriber,
    };
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    #[derive(Default)]
    struct CountingIds(AtomicUsize, String);

    impl IdGenerator for CountingIds {
        fn new_id(&self) -> String {
            format!(
                "{}generated-{}",
                self.1,
                self.0.fetch_add(1, Ordering::SeqCst)
            )
        }
    }

    #[derive(Clone, Default)]
    struct SpanCorrelations(Arc<Mutex<Vec<String>>>);

    struct CorrelationVisitor(Option<String>);

    impl Visit for CorrelationVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "correlation_id" {
                self.0 = Some(format!("{value:?}"));
            }
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "correlation_id" {
                self.0 = Some(value.to_owned());
            }
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for SpanCorrelations {
        fn on_new_span(
            &self,
            attributes: &tracing::span::Attributes<'_>,
            _: &tracing::span::Id,
            _: Context<'_, S>,
        ) {
            if attributes.metadata().name() == "http_request" {
                let mut visitor = CorrelationVisitor(None);
                attributes.record(&mut visitor);
                self.0
                    .lock()
                    .unwrap()
                    .push(visitor.0.expect("real span correlation field"));
            }
        }
    }

    struct Observation {
        header: Option<HeaderValue>,
        header_count: usize,
        first: String,
        second: String,
        generated_before_audit: usize,
    }

    struct Fixture {
        router: Router,
        ids: Arc<CountingIds>,
        observations: Arc<Mutex<Vec<Observation>>>,
        sink: Arc<InMemoryAuditSink>,
        spans: SpanCorrelations,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_generated_prefix("")
        }

        fn with_generated_prefix(prefix: &str) -> Self {
            let ids = Arc::new(CountingIds(AtomicUsize::new(0), prefix.to_owned()));
            let identity = Identity::new(Arc::new(SystemClock), ids.clone());
            let observations = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::new(InMemoryAuditSink::new());
            // This fixture checks the production HTTP stack and audit context, not
            // authentication, an authenticated handler, or durable audit delivery.
            let router = Router::new().route(
                "/operation",
                get({
                    let identity = identity.clone();
                    let ids = ids.clone();
                    let observations = observations.clone();
                    let sink = sink.clone();
                    move |headers: axum::http::HeaderMap| {
                        let identity = identity.clone();
                        let ids = ids.clone();
                        let observations = observations.clone();
                        let sink = sink.clone();
                        async move {
                            let first = crate::handlers::correlation_id(&headers, &identity);
                            let second = crate::handlers::correlation_id(&headers, &identity);
                            observations.lock().unwrap().push(Observation {
                                header: headers.get("x-request-id").cloned(),
                                header_count: headers.get_all("x-request-id").iter().count(),
                                first: first.clone(),
                                second,
                                generated_before_audit: ids.0.load(Ordering::SeqCst),
                            });
                            sink.record(&AuditEvent::new(
                                identity.new_id(),
                                AuditContext::new("fixture-actor", "fixture-account", first),
                                identity.now(),
                                "read",
                                "fixture-resource",
                                None,
                                AuditResult::Allowed,
                            ))
                            .unwrap();
                            StatusCode::NO_CONTENT
                        }
                    }
                }),
            );
            let router =
                with_request_correlation(with_http_layers(router, &AppConfig::default()), identity);
            Self {
                router,
                ids,
                observations,
                sink,
                spans: SpanCorrelations::default(),
            }
        }

        async fn request(&self, values: &[HeaderValue]) {
            let mut request = Request::builder()
                .uri("/operation?secret=not-in-span")
                .body(Body::empty())
                .unwrap();
            for value in values {
                request.headers_mut().append("x-request-id", value.clone());
            }
            let subscriber = tracing_subscriber::registry().with(self.spans.clone());
            let response = self
                .router
                .clone()
                .oneshot(request)
                .with_subscriber(subscriber)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert!(
                !response.headers().contains_key("x-request-id"),
                "no new response echo"
            );
        }

        fn assert_request(&self, index: usize, expected: &str, generated_before_audit: usize) {
            let observations = self.observations.lock().unwrap();
            let observed = &observations[index];
            assert_eq!(
                self.spans.0.lock().unwrap()[index],
                expected,
                "real span must see normalized header before it is constructed"
            );
            assert_eq!(
                observed.header.as_ref().unwrap().as_bytes(),
                expected.as_bytes()
            );
            assert_eq!(observed.header_count, 1);
            assert_eq!(observed.first, expected);
            assert_eq!(
                observed.second, expected,
                "repeated helper reads must not generate IDs"
            );
            assert_eq!(observed.generated_before_audit, generated_before_audit);
            let event = &self.sink.events()[index];
            assert_eq!(event.correlation_id(), expected);
            assert_ne!(
                event.event_id, expected,
                "audit event identity stays independent"
            );
            assert_eq!(event.actor(), "fixture-actor");
            assert_eq!(event.tenant(), "fixture-account");
        }
    }

    #[tokio::test]
    async fn valid_request_ids_are_preserved_without_correlation_generation() {
        for value in [
            HeaderValue::from_static("Client-ID_42:abc"),
            HeaderValue::from_str(&"a".repeat(128)).unwrap(),
        ] {
            let fixture = Fixture::new();
            fixture
                .request(&[value.clone(), HeaderValue::from_static("ignored-second")])
                .await;
            fixture.assert_request(0, value.to_str().unwrap(), 0);
            assert_eq!(
                fixture.ids.0.load(Ordering::SeqCst),
                1,
                "only the audit event allocates an ID"
            );
        }
    }

    #[tokio::test]
    async fn absent_or_invalid_request_ids_generate_once_before_span_and_audit() {
        for value in [
            None,
            Some(HeaderValue::from_static("")),
            Some(HeaderValue::from_static("has space")),
            Some(HeaderValue::from_static("has\ttab")),
            Some(HeaderValue::from_str(&"a".repeat(129)).unwrap()),
            Some(HeaderValue::from_bytes(&[0xff]).unwrap()),
        ] {
            let fixture = Fixture::new();
            fixture
                .request(&value.into_iter().collect::<Vec<_>>())
                .await;
            fixture.assert_request(0, "generated-0", 1);
            assert_eq!(
                fixture.ids.0.load(Ordering::SeqCst),
                2,
                "one correlation and one independent event ID"
            );
        }
    }

    #[tokio::test]
    async fn separate_requests_do_not_share_generated_correlation() {
        let fixture = Fixture::new();
        fixture.request(&[]).await;
        fixture.request(&[]).await;
        fixture.assert_request(0, "generated-0", 1);
        fixture.assert_request(1, "generated-2", 3);
        assert_eq!(fixture.ids.0.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn unsafe_generated_ids_are_canonicalized_without_another_allocation() {
        use sha2::{Digest, Sha256};

        for prefix in [
            "has space".to_owned(),
            "line\nbreak".to_owned(),
            "á".to_owned(),
            "x".repeat(129),
        ] {
            let fixture = Fixture::with_generated_prefix(&prefix);
            fixture.request(&[]).await;
            let expected = format!("{:x}", Sha256::digest(format!("{prefix}generated-0")));
            fixture.assert_request(0, &expected, 1);
            assert_eq!(fixture.ids.0.load(Ordering::SeqCst), 2);
        }
    }

    #[derive(Default)]
    struct FailingReferenceLedger(AtomicUsize, bool, AtomicUsize);

    #[async_trait::async_trait]
    impl hodei_catalog::ContentLedger for FailingReferenceLedger {
        fn supports_fenced_pass(&self) -> bool {
            self.1
        }

        async fn root_page(
            &self,
            _: &str,
            _: Option<&str>,
            _: usize,
        ) -> Result<hodei_catalog::RootPage, hodei_catalog::CatalogError> {
            assert!(self.1, "only the paged fixture may read root pages");
            self.0.fetch_add(1, Ordering::SeqCst);
            self.2.fetch_add(1, Ordering::SeqCst);
            Err(hodei_catalog::CatalogError::unavailable(
                "reference page unavailable",
            ))
        }

        async fn content_roots(
            &self,
        ) -> Result<Vec<hodei_catalog::ContentRoot>, hodei_catalog::CatalogError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(hodei_catalog::CatalogError::unavailable(
                "reference probe unavailable",
            ))
        }

        async fn holds(
            &self,
        ) -> Result<Vec<hodei_catalog::ContentHold>, hodei_catalog::CatalogError> {
            panic!("the reference failure must precede hold reads")
        }

        async fn place_hold(
            &self,
            _: &hodei_catalog::ContentHold,
        ) -> Result<(), hodei_catalog::CatalogError> {
            panic!("the reference failure must precede hold writes")
        }

        async fn release_hold(&self, _: &str) -> Result<bool, hodei_catalog::CatalogError> {
            panic!("the reference failure must precede hold release")
        }

        async fn pending_run(
            &self,
        ) -> Result<Option<hodei_catalog::GcRun>, hodei_catalog::CatalogError> {
            panic!("the reference failure must precede journal reads")
        }

        async fn last_swept_run(
            &self,
        ) -> Result<Option<hodei_catalog::GcRun>, hodei_catalog::CatalogError> {
            panic!("the reference failure must precede journal reads")
        }

        async fn open_run(
            &self,
            _: &hodei_catalog::GcRun,
        ) -> Result<(), hodei_catalog::CatalogError> {
            panic!("the reference failure must precede journal writes")
        }

        async fn complete_run(
            &self,
            _: &str,
            _: u64,
            _: u64,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<(), hodei_catalog::CatalogError> {
            panic!("the reference failure must precede journal completion")
        }

        async fn record_deletion(
            &self,
            _: &hodei_catalog::GcDeletion,
        ) -> Result<(), hodei_catalog::CatalogError> {
            panic!("the reference failure must precede deletion writes")
        }

        async fn deletion_of(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<Option<hodei_catalog::GcDeletion>, hodei_catalog::CatalogError> {
            panic!("the reference failure must precede deletion reads")
        }
    }

    struct NoMigrationData;

    #[async_trait::async_trait]
    impl hodei_hub::BlobStore for NoMigrationData {
        fn reclaimer(&self) -> Option<&dyn hodei_hub::reclaim::BlobReclaim> {
            Some(self)
        }

        async fn put(
            &self,
            _: &[u8],
        ) -> Result<hodei_evidence::ContentDigest, hodei_hub::BlobError> {
            panic!("no migration data may be written")
        }

        async fn get(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<Vec<u8>, hodei_hub::BlobError> {
            panic!("no migration data may be read")
        }

        async fn exists(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<bool, hodei_hub::BlobError> {
            panic!("no migration data may be probed")
        }

        async fn begin(
            &self,
        ) -> Result<Box<dyn hodei_hub::blob::BlobWriteSession>, hodei_hub::BlobError> {
            panic!("no migration write session may open")
        }

        async fn get_with(
            &self,
            _: &hodei_evidence::ContentDigest,
            _: hodei_hub::blob::ReadPolicy,
        ) -> Result<Vec<u8>, hodei_hub::BlobError> {
            panic!("no migration data may be read")
        }

        async fn length(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<u64, hodei_hub::BlobError> {
            panic!("no migration data metadata may be probed")
        }

        async fn read_range(
            &self,
            _: &hodei_evidence::ContentDigest,
            _: u64,
            _: u64,
        ) -> Result<Vec<u8>, hodei_hub::BlobError> {
            panic!("no migration range may be read")
        }

        async fn open_read(
            &self,
            _: &hodei_evidence::ContentDigest,
            _: hodei_hub::blob::ReadRequest,
        ) -> Result<Box<dyn hodei_hub::blob::BlobReadSession>, hodei_hub::BlobError> {
            panic!("no migration read session may open")
        }

        async fn verify(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<(), hodei_hub::BlobError> {
            panic!("no migration data may be verified")
        }
    }

    #[async_trait::async_trait]
    impl hodei_hub::reclaim::BlobReclaim for NoMigrationData {
        async fn list_blobs(
            &self,
        ) -> Result<Vec<hodei_hub::reclaim::StoredBlob>, hodei_hub::BlobError> {
            panic!("no content may be listed")
        }

        async fn delete_if_older_than(
            &self,
            _: &hodei_evidence::ContentDigest,
            _: Duration,
        ) -> Result<hodei_hub::reclaim::Reclaimed, hodei_hub::BlobError> {
            panic!("no content may be reclaimed")
        }
    }

    #[derive(Clone, Default)]
    struct MigrationFailureScopes(Arc<Mutex<Vec<Vec<String>>>>);

    struct MessageVisitor(bool, &'static str);

    impl Visit for MessageVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}") == self.1;
            }
        }
    }

    impl<S> Layer<S> for MigrationFailureScopes
    where
        S: tracing::Subscriber + for<'lookup> tracing_subscriber::registry::LookupSpan<'lookup>,
    {
        fn on_new_span(
            &self,
            attributes: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            context: Context<'_, S>,
        ) {
            if attributes.metadata().name() == "http_request" {
                let mut visitor = CorrelationVisitor(None);
                attributes.record(&mut visitor);
                context
                    .span(id)
                    .unwrap()
                    .extensions_mut()
                    .insert(visitor.0.unwrap());
            }
        }

        fn on_event(&self, event: &tracing::Event<'_>, context: Context<'_, S>) {
            let mut message = MessageVisitor(false, "the migration could not read the references");
            event.record(&mut message);
            if event.metadata().target() == "hodei_artifacts_api::handlers::storage_migration"
                && *event.metadata().level() == Level::ERROR
                && message.0
            {
                let correlations = context
                    .event_scope(event)
                    .into_iter()
                    .flatten()
                    .filter(|span| span.metadata().name() == "http_request")
                    .map(|span| span.extensions().get::<String>().unwrap().clone())
                    .collect();
                self.0.lock().unwrap().push(correlations);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn migration_reference_failure_retains_http_span_across_spawn() {
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};

        let ids = Arc::new(CountingIds(AtomicUsize::new(0), String::new()));
        let identity = Identity::new(Arc::new(SystemClock), ids.clone());
        let ledger = Arc::new(FailingReferenceLedger::default());
        let sink = Arc::new(InMemoryAuditSink::new());
        // The existing harness uses an in-memory catalog, authenticator and permit-all
        // authorizer, not GraphData. Its owned temporary directories only prepare
        // local metadata; the migrator has panic-only source and destination stores.
        let harness = UploadTestHarness::new_wired(
            hodei_catalog::RepositoryFormat::Raw,
            "migration-origin",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024),
            crate::quota::QuotaLimits::default(),
            |state| {
                let gc = crate::gc::GcService::new(
                    ledger.clone(),
                    state.content_store.clone().unwrap(),
                    Duration::from_secs(60),
                )
                .unwrap();
                state
                    .with_gc(Arc::new(gc))
                    .with_migrator(Arc::new(crate::recovery::Migrator::new(
                        Arc::new(NoMigrationData),
                        Arc::new(NoMigrationData),
                        1024,
                        1024,
                    )))
                    .with_identity(identity)
                    .with_audit_sink(sink.clone())
            },
        );
        let mut config = AppConfig::default();
        config.security.admin_api_enabled = true;
        let router = build_router(harness.state.clone(), &config);
        let spans = SpanCorrelations::default();
        let failures = MigrationFailureScopes::default();
        let subscriber = tracing_subscriber::registry()
            .with(spans.clone())
            .with(failures.clone());
        // A thread-local root on this single-thread runtime captures the baseline
        // spawned event even without its parent. Missing dispatch is not the oracle.
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/storage/migrate")
                    .header(header::AUTHORIZATION, "Bearer fixture-credential")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-request-id", "invalid request id")
                    .header("x-account-id", "untrusted-account")
                    .header("x-actor", "untrusted-actor")
                    .body(Body::from(
                        serde_json::json!({
                            "repository": "migration-origin",
                            "digests": [format!("sha256:{}", "a".repeat(64))],
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            ledger.0.load(Ordering::SeqCst),
            1,
            "the failure must come from the reference ledger, not the admin gate"
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert!(
            std::str::from_utf8(&body)
                .unwrap()
                .contains("the surface is not available")
        );
        // The production TraceLayer reads this field from the normalized request
        // header before entering the handler; no response-header echo is introduced.
        assert_eq!(*spans.0.lock().unwrap(), ["generated-0"]);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].correlation_id(), "generated-0");
        assert_eq!(events[0].actor(), "hrn:hodei:iam::acme:User/alice");
        assert_eq!(events[0].tenant(), "acme");
        assert_eq!(events[0].result, AuditResult::Failed);
        assert_eq!(
            ids.0.load(Ordering::SeqCst),
            2,
            "one correlation and one independent audit event identity"
        );
        let failures = failures.0.lock().unwrap();
        assert_eq!(
            failures.len(),
            1,
            "the existing error event must be positively captured even in the baseline"
        );
        assert_eq!(
            failures[0],
            ["generated-0"],
            "the captured migration error must inherit the HTTP span across spawn"
        );
    }

    #[derive(Clone)]
    struct ReferenceFailureScopes(Arc<Mutex<Vec<Vec<String>>>>, &'static str, &'static str);

    impl ReferenceFailureScopes {
        fn new(target: &'static str, message: &'static str) -> Self {
            Self(Arc::default(), target, message)
        }
    }

    impl<S> Layer<S> for ReferenceFailureScopes
    where
        S: tracing::Subscriber + for<'lookup> tracing_subscriber::registry::LookupSpan<'lookup>,
    {
        fn on_new_span(
            &self,
            attributes: &tracing::span::Attributes<'_>,
            id: &tracing::span::Id,
            context: Context<'_, S>,
        ) {
            if attributes.metadata().name() == "http_request" {
                let mut visitor = CorrelationVisitor(None);
                attributes.record(&mut visitor);
                context
                    .span(id)
                    .unwrap()
                    .extensions_mut()
                    .insert(visitor.0.unwrap());
            }
        }

        fn on_event(&self, event: &tracing::Event<'_>, context: Context<'_, S>) {
            if event.metadata().target() != self.1 {
                return;
            }
            let mut message = MessageVisitor(false, self.2);
            event.record(&mut message);
            if *event.metadata().level() == Level::ERROR && message.0 {
                let correlations = context
                    .event_scope(event)
                    .into_iter()
                    .flatten()
                    .filter(|span| span.metadata().name() == "http_request")
                    .map(|span| span.extensions().get::<String>().unwrap().clone())
                    .collect();
                self.0.lock().unwrap().push(correlations);
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn tiering_reference_failure_retains_request_dispatcher_and_http_span_across_spawn() {
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};

        let ids = Arc::new(CountingIds(AtomicUsize::new(0), String::new()));
        let identity = Identity::new(Arc::new(SystemClock), ids.clone());
        let ledger = Arc::new(FailingReferenceLedger(
            AtomicUsize::new(0),
            true,
            AtomicUsize::new(0),
        ));
        let sink = Arc::new(InMemoryAuditSink::new());
        let config: crate::tiering::TieringConfig = serde_json::from_value(serde_json::json!({
            "tiers": [{"name": "hot", "monthly_cost_micro_per_gib": 1}],
            "placement_enabled": false
        }))
        .unwrap();
        let advisor = crate::tiering::TieringAdvisor::new(config).unwrap();
        assert!(!advisor.placement_enabled());
        assert!(advisor.config().usage_guard.is_none());
        // StaticAuth and PermitAll are harness doubles, not JWT or Cedar validation.
        // The paged ledger fails before blob facts or recommendations are read.
        let harness = UploadTestHarness::new_wired(
            hodei_catalog::RepositoryFormat::Raw,
            "tiering-origin",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024),
            crate::quota::QuotaLimits::default(),
            |state| {
                let gc = crate::gc::GcService::new(
                    ledger.clone(),
                    state.content_store.clone().unwrap(),
                    Duration::from_secs(60),
                )
                .unwrap();
                state
                    .with_content_store(Arc::new(NoMigrationData))
                    .with_gc(Arc::new(gc))
                    .with_tiering(Arc::new(advisor))
                    .with_identity(identity)
                    .with_audit_sink(sink.clone())
            },
        );
        let router = build_router(harness.state.clone(), &AppConfig::default());
        let spans = SpanCorrelations::default();
        let request_failures = ReferenceFailureScopes::new(
            "hodei_artifacts_api::handlers::storage_tiering",
            "the tiering advice could not read the references",
        );
        let outer_failures = ReferenceFailureScopes::new(
            "hodei_artifacts_api::handlers::storage_tiering",
            "the tiering advice could not read the references",
        );
        let outer = tracing_subscriber::registry().with(outer_failures.clone());
        let request_subscriber = tracing_subscriber::registry()
            .with(spans.clone())
            .with(request_failures.clone());
        // Spawn drops a request-local dispatcher unless the task explicitly carries it.
        // The outer dispatcher positively captures the uninstrumented baseline event.
        let _outer = tracing::subscriber::set_default(outer);
        let response = router
            .oneshot(
                Request::builder()
                    .uri("/api/v1/storage/tiering/advice?repository=tiering-origin")
                    .header(header::AUTHORIZATION, "Bearer fixture-credential")
                    .header("x-request-id", "invalid request id")
                    .header("x-account-id", "untrusted-account")
                    .header("x-actor", "untrusted-actor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .with_subscriber(request_subscriber)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            ledger.0.load(Ordering::SeqCst),
            1,
            "one real root_page failure"
        );
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"], "E_TIERING_FAILED");
        assert_eq!(body["message"], "the references could not be read");
        assert_eq!(*spans.0.lock().unwrap(), ["generated-0"]);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor(), "hrn:hodei:iam::acme:User/alice");
        assert_eq!(events[0].tenant(), "acme");
        assert_eq!(events[0].correlation_id(), "generated-0");
        assert_eq!(events[0].result, AuditResult::Failed);
        assert_ne!(events[0].event_id, events[0].correlation_id());
        assert_eq!(ids.0.load(Ordering::SeqCst), events.len() + 1);
        let request = request_failures.0.lock().unwrap();
        let outer = outer_failures.0.lock().unwrap();
        assert_eq!(
            request.len() + outer.len(),
            1,
            "positively capture the production error"
        );
        if request.is_empty() {
            assert_eq!(
                outer.as_slice(),
                [Vec::<String>::new()],
                "baseline loses HTTP scope"
            );
        }
        eprintln!("tiering error: request_scopes={request:?}, outer_scopes={outer:?}");
        assert_eq!(
            request.as_slice(),
            [vec!["generated-0".to_owned()]],
            "the error must retain both the request dispatcher and HTTP span"
        );
    }

    #[derive(Default)]
    struct NoRelocationJournal(AtomicUsize);

    impl NoRelocationJournal {
        fn accessed(&self) -> ! {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("the reference failure must precede location journal access")
        }
    }

    #[async_trait::async_trait]
    impl hodei_catalog::LocationJournal for NoRelocationJournal {
        async fn location_of(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<Option<hodei_catalog::LocationEntry>, hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn acquire_location(
            &self,
            _: &hodei_evidence::ContentDigest,
            _: &str,
            _: Duration,
            _: chrono::DateTime<chrono::Utc>,
        ) -> Result<hodei_catalog::LocationLease, hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn advance_location(
            &self,
            _: &hodei_catalog::LocationLease,
            _: hodei_catalog::Phase,
            _: hodei_catalog::Phase,
        ) -> Result<hodei_catalog::LocationEntry, hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn release_location(
            &self,
            _: &hodei_catalog::LocationLease,
        ) -> Result<(), hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn digest_owners(
            &self,
            _: &hodei_evidence::ContentDigest,
        ) -> Result<Vec<(String, String)>, hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn destination_of(&self) -> Result<Option<String>, hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn bind_destination(
            &self,
            _: Option<&str>,
            _: &str,
        ) -> Result<(), hodei_catalog::CatalogError> {
            self.accessed()
        }

        async fn has_live_placements(&self) -> Result<bool, hodei_catalog::CatalogError> {
            self.accessed()
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn relocation_reference_failure_retains_request_dispatcher_and_http_span_across_spawn() {
        use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};

        let ids = Arc::new(CountingIds(AtomicUsize::new(0), String::new()));
        let identity = Identity::new(Arc::new(SystemClock), ids.clone());
        let ledger = Arc::new(FailingReferenceLedger(
            AtomicUsize::new(0),
            true,
            AtomicUsize::new(0),
        ));
        let journal = Arc::new(NoRelocationJournal::default());
        let sink = Arc::new(InMemoryAuditSink::new());
        // StaticAuth, PermitAll and the in-memory catalog are harness doubles.
        // The reference page fails before either blob store or the journal is used.
        let harness = UploadTestHarness::new_wired(
            hodei_catalog::RepositoryFormat::Raw,
            "relocation-origin",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024),
            crate::quota::QuotaLimits::default(),
            |state| {
                let store = Arc::new(NoMigrationData);
                let gc = crate::gc::GcService::new(
                    ledger.clone(),
                    store.clone(),
                    Duration::from_secs(60),
                )
                .unwrap();
                let relocator = crate::recovery::Relocator::new(
                    store.clone(),
                    store.clone(),
                    journal.clone(),
                    ledger.clone(),
                    1024,
                );
                state
                    .with_content_store(store)
                    .with_gc(Arc::new(gc))
                    .with_relocator(Arc::new(relocator))
                    .with_identity(identity)
                    .with_audit_sink(sink.clone())
            },
        );
        let mut config = AppConfig::default();
        config.security.admin_api_enabled = true;
        let router = build_router(harness.state.clone(), &config);
        let spans = SpanCorrelations::default();
        let request_failures = ReferenceFailureScopes::new(
            "hodei_artifacts_api::handlers::storage_relocation",
            "the relocation could not read the references",
        );
        let outer_failures = ReferenceFailureScopes::new(
            "hodei_artifacts_api::handlers::storage_relocation",
            "the relocation could not read the references",
        );
        let outer = tracing_subscriber::registry().with(outer_failures.clone());
        let request_subscriber = tracing_subscriber::registry()
            .with(spans.clone())
            .with(request_failures.clone());
        // Distinct dispatchers distinguish losing context from missing capture.
        let _outer = tracing::subscriber::set_default(outer);
        let response = router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/storage/relocate")
                    .header(header::AUTHORIZATION, "Bearer fixture-credential")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("x-request-id", "invalid request id")
                    .header("x-account-id", "untrusted-account")
                    .header("x-actor", "untrusted-actor")
                    .body(Body::from(
                        serde_json::json!({
                            "repository": "relocation-origin",
                            "operation": "switch",
                            "digests": [format!("sha256:{}", "a".repeat(64))],
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .with_subscriber(request_subscriber)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(ledger.2.load(Ordering::SeqCst), 1, "one root_page failure");
        assert_eq!(
            ledger.0.load(Ordering::SeqCst),
            1,
            "no content_roots fallback"
        );
        assert_eq!(journal.0.load(Ordering::SeqCst), 0, "no journal access");
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "the surface is not available"
        );
        assert_eq!(*spans.0.lock().unwrap(), ["generated-0"]);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].actor(), "hrn:hodei:iam::acme:User/alice");
        assert_eq!(events[0].tenant(), "acme");
        assert_eq!(events[0].correlation_id(), "generated-0");
        assert_eq!(events[0].result, AuditResult::Failed);
        assert_ne!(events[0].event_id, events[0].correlation_id());
        assert_eq!(ids.0.load(Ordering::SeqCst), events.len() + 1);
        let request = request_failures.0.lock().unwrap();
        let outer = outer_failures.0.lock().unwrap();
        assert_eq!(
            request.len() + outer.len(),
            1,
            "capture the production error"
        );
        eprintln!("relocation error: request_scopes={request:?}, outer_scopes={outer:?}");
        assert_eq!(
            request.as_slice(),
            [vec!["generated-0".to_owned()]],
            "the error must retain both the request dispatcher and HTTP span"
        );
        assert!(
            outer.is_empty(),
            "the error belongs to the request dispatcher"
        );
    }

    #[test]
    fn final_router_keeps_correlation_outside_existing_layers_and_console_fallback() {
        let source = include_str!("router.rs");
        let build = source
            .split("pub fn build_router")
            .nth(1)
            .unwrap()
            .split("fn with_request_correlation")
            .next()
            .unwrap();
        let stack = build
            .find("router = with_http_layers(router, config)")
            .unwrap();
        let fallback = build.find("router.fallback_service(").unwrap();
        let correlation = build
            .find("with_request_correlation(router, identity)")
            .unwrap();
        assert!(stack < fallback && fallback < correlation);
    }
}

#[cfg(test)]
mod openapi_tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    #[tokio::test]
    async fn served_document_is_exact_embedded_and_exported_contract() {
        let response = documentation_routes()
            .oneshot(
                Request::builder()
                    .uri(DOCUMENT_URL)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
        assert_eq!(
            response.headers()["x-openapi-contract-version"],
            CONTRACT_VERSION
        );
        assert_eq!(
            response.headers()["x-binary-version"],
            env!("CARGO_PKG_VERSION")
        );
        let digest = response.headers()["x-openapi-sha256"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), SERVED_DOCUMENT);
        assert_eq!(body.as_ref(), crate::openapi::export_api_doc().unwrap());
        assert_eq!(digest, format!("{:x}", Sha256::digest(&body)));
    }

    #[tokio::test]
    async fn swagger_fetches_the_same_document_resource() {
        let response = documentation_routes()
            .oneshot(
                Request::builder()
                    .uri("/swagger-ui/swagger-initializer.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let initializer = std::str::from_utf8(&body).unwrap();
        assert!(initializer.contains(DOCUMENT_URL));
        assert!(!initializer.contains("petstore.swagger.io"));
    }
}

/// Fail closed on the administrative surface.
///
/// The opt-in only opens the surface when the state has both a real credential
/// verifier and a non-default authorizer. Even then every request must present
/// a bearer credential and receive a Cedar Permit for the concrete route.
/// CORS preflight (`OPTIONS`) is answered by the outer CORS layer and does not
/// reach this gate; no handler runs in that path either.
async fn admin_gate(
    State((enabled, app_state)): State<(bool, AppState)>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    if !enabled {
        return (StatusCode::FORBIDDEN, "administrative API disabled").into_response();
    }
    if !app_state.admin_surface_ready() {
        tracing::error!(
            "administrative API requested but no authenticator/authorizer is configured; keeping it closed"
        );
        return (
            StatusCode::FORBIDDEN,
            "administrative API requires authentication",
        )
            .into_response();
    }

    let token = match crate::handlers::bearer_token(req.headers()) {
        Some(token) => token,
        None => return unauthorized(),
    };
    let principal = match verify_principal(
        app_state.authenticator.as_ref(),
        &Credentials::bearer(token),
    )
    .await
    {
        Ok(principal) => principal,
        Err(_) => return unauthorized(),
    };
    let context = VerifiedContext::from_principal(principal);
    let action = crate::actions::access_admin_api();

    let path = req
        .uri()
        .path()
        .trim_start_matches("/api/v1/")
        .trim_start_matches('/');
    // Route parameters are untrusted data and may contain escapes that are
    // not valid HRN path material. Keep the existing concrete resource names
    // for established routes, but authorize MCP publication by its static
    // route identity so a server name/version cannot influence the HRN.
    let route = match req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|matched| matched.as_str())
    {
        Some("/api/v1/mcp/servers/{name}/versions/{version}") => {
            "mcp-servers-name-versions-version".to_string()
        }
        // The revision of a mirrored descriptor is authorized by its
        // static route identity too: the name of the server is
        // untrusted data and must not reach the HRN.
        Some("/api/v1/mcp/mirror/descriptors/{name}/versions/{version}") => {
            "mcp-mirror-descriptors-name-versions-version".to_string()
        }
        // The consultation of a started operation is authorized by its
        // static route identity: the identity the caller names is
        // untrusted data and must not reach the HRN.
        Some("/api/v1/operations/{id}") => "operations-id".to_string(),
        _ if path.is_empty() => "surface".to_string(),
        _ => path.replace('/', "-"),
    };
    // Include the HTTP method so a policy cannot grant "list" and silently
    // grant "create" on the same path.
    let resource_path = format!("{}-{route}", req.method().as_str().to_ascii_lowercase());
    // The resource type is the canonical lower-case `adminapi`: the
    // production HRN/Cedar mapper accepts only that spelling (an
    // upper-case variant is rejected fail-closed, which answered every
    // administrative request with Indeterminate; HSP-597, same pattern
    // as the `evidence` rename in HSP-589).
    let resource = Hrn::with_region(
        "hodei".to_string(),
        "admin".to_string(),
        "global".to_string(),
        context.account().as_str().to_string(),
        "adminapi".to_string(),
        resource_path,
    );
    let outcome =
        match app_state
            .authorize_resource
            .execute_canonical(context.clone(), action, &resource)
        {
            Ok(outcome) => outcome,
            Err(_) => {
                // The status and the type of content are the ones the
                // catalogue of the failure modes of the MCP surface names:
                // the gate and the catalogue share the constant, so the
                // answer of the code and the description of it cannot
                // stop agreeing.
                let status = StatusCode::from_u16(crate::handlers::mcp::ADMIN_GATE_UNAVAILABLE)
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                let mut response = (status, "authorization unavailable").into_response();
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static(
                        crate::handlers::mcp::ADMIN_GATE_UNAVAILABLE_FORM,
                    ),
                );
                return response;
            }
        };
    let context_for_next = context;
    if !outcome.allows_access() {
        return (StatusCode::FORBIDDEN, "administrative permission denied").into_response();
    }

    // The handlers use the verified account for object-level IAM scope; the
    // context comes from authentication, never from a request field.
    req.extensions_mut().insert(context_for_next);
    next.run(req).await
}

fn unauthorized() -> Response {
    let mut response = (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

/// Build the CORS policy from the explicit origin allowlist.
///
/// An empty allowlist means no cross-origin access. `*` is rejected by
/// `SecurityConfig::validate`, so the permissive layer cannot be reintroduced
/// by configuration.
fn cors_layer(config: &AppConfig) -> CorsLayer {
    if config.security.cors_allowed_origins.is_empty() {
        return CorsLayer::new();
    }

    // Normalize first so a value such as `"*/"` cannot slip past the wildcard
    // guard and reach `AllowOrigin::list`, which panics on a wildcard.
    let normalized: Vec<String> = config
        .security
        .cors_allowed_origins
        .iter()
        .map(|origin| origin.trim_end_matches('/').to_string())
        .collect();

    // `build_router` is public and callers may skip `AppConfig::validate`.
    // Enforce the same invariant here so a wildcard cannot reintroduce the
    // permissive policy through an unvalidated config.
    if normalized.iter().any(|origin| origin.trim() == "*") {
        tracing::error!("CORS wildcard is not allowed; cross-origin access stays closed");
        return CorsLayer::new();
    }

    let origins: Vec<HeaderValue> = normalized
        .iter()
        .filter_map(|origin| match HeaderValue::from_str(origin) {
            Ok(value) => Some(value),
            Err(_) => {
                tracing::error!(
                    origin = %origin,
                    "ignoring invalid CORS origin; cross-origin access stays closed for it"
                );
                None
            }
        })
        .collect();

    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        // `HEAD` goes with `GET`: the raw content surface answers to
        // `HEAD`, and a browser that asks for a header cannot be met with
        // a `405` on a method it cannot use.
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-request-id"),
            header::HeaderName::from_static("idempotency-key"),
            // The headers that the raw content surface needs to do what it
            // promises: without them, a browser cannot ask for a range,
            // nor write conditionally, nor declare the digest of what it
            // publishes.
            header::RANGE,
            header::IF_MATCH,
            header::IF_NONE_MATCH,
            header::HeaderName::from_static("x-checksum-sha256"),
        ])
        .expose_headers([header::ETAG, header::LOCATION])
}

#[cfg(test)]
mod cors_tests {
    use super::*;
    use tower::ServiceExt;

    const ALLOWED_ORIGIN: &str = "https://console.example.com";

    fn config(origins: &[&str]) -> AppConfig {
        let mut config = AppConfig::default();
        config.security.cors_allowed_origins =
            origins.iter().map(|origin| (*origin).to_string()).collect();
        config
    }

    fn app(config: &AppConfig) -> Router {
        Router::new()
            .route(
                "/artifact",
                get(|| async {
                    (
                        [
                            (header::ETAG, "\"digest\""),
                            (header::LOCATION, "/artifact/version"),
                        ],
                        "artifact",
                    )
                }),
            )
            .route("/empty", get(|| async { StatusCode::NO_CONTENT }))
            .route("/denied", get(|| async { StatusCode::FORBIDDEN }))
            .layer(cors_layer(config))
    }

    async fn preflight(config: &AppConfig, origin: &str, method: &str, headers: &str) -> Response {
        app(config)
            .oneshot(
                Request::builder()
                    .method(Method::OPTIONS)
                    .uri("/artifact")
                    .header(header::ORIGIN, origin)
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, method)
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, headers)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    fn tokens(response: &Response, name: header::HeaderName) -> Vec<String> {
        response
            .headers()
            .get_all(name)
            .iter()
            .flat_map(|value| value.to_str().unwrap().split(','))
            .map(|value| value.trim().to_ascii_lowercase())
            .collect()
    }

    #[tokio::test]
    async fn cors_preflight_allows_patch() {
        let response = preflight(
            &config(&[ALLOWED_ORIGIN]),
            ALLOWED_ORIGIN,
            "PATCH",
            "content-type",
        )
        .await;
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ALLOWED_ORIGIN
        );
        assert!(tokens(&response, header::ACCESS_CONTROL_ALLOW_METHODS).contains(&"patch".into()));
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
        );
    }

    #[tokio::test]
    async fn cors_preflight_allows_idempotency_key() {
        let response = preflight(
            &config(&[ALLOWED_ORIGIN]),
            ALLOWED_ORIGIN,
            "POST",
            "Idempotency-Key",
        )
        .await;
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            ALLOWED_ORIGIN
        );
        assert!(
            tokens(&response, header::ACCESS_CONTROL_ALLOW_HEADERS)
                .contains(&"idempotency-key".into())
        );
    }

    #[tokio::test]
    async fn cors_exposes_response_metadata_without_fabricating_it() {
        let app = app(&config(&[ALLOWED_ORIGIN]));
        for path in ["/artifact", "/empty", "/denied"] {
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(path)
                        .header(header::ORIGIN, ALLOWED_ORIGIN)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
                ALLOWED_ORIGIN
            );
            let exposed = tokens(&response, header::ACCESS_CONTROL_EXPOSE_HEADERS);
            assert!(exposed.contains(&"etag".into()));
            assert!(exposed.contains(&"location".into()));
            assert!(!exposed.contains(&"*".into()));
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            );
            if path == "/artifact" {
                assert_eq!(response.headers()[header::ETAG], "\"digest\"");
                assert_eq!(response.headers()[header::LOCATION], "/artifact/version");
            } else {
                assert!(!response.headers().contains_key(header::ETAG));
                assert!(!response.headers().contains_key(header::LOCATION));
                assert_eq!(
                    response.status(),
                    if path == "/empty" {
                        StatusCode::NO_CONTENT
                    } else {
                        StatusCode::FORBIDDEN
                    }
                );
            }
        }
    }

    #[tokio::test]
    async fn cors_keeps_existing_methods_and_headers_explicit() {
        let response = preflight(
            &config(&[ALLOWED_ORIGIN]),
            ALLOWED_ORIGIN,
            "PATCH",
            "authorization,content-type,idempotency-key",
        )
        .await;
        let methods = tokens(&response, header::ACCESS_CONTROL_ALLOW_METHODS);
        for method in ["get", "head", "post", "put", "delete"] {
            assert!(methods.contains(&method.into()), "missing {method}");
        }
        assert!(!methods.contains(&"*".into()));
        assert!(!methods.contains(&"trace".into()));
        let headers = tokens(&response, header::ACCESS_CONTROL_ALLOW_HEADERS);
        for name in [
            "authorization",
            "content-type",
            "x-request-id",
            "range",
            "if-match",
            "if-none-match",
            "x-checksum-sha256",
        ] {
            assert!(headers.contains(&name.into()), "missing {name}");
        }
        assert!(!headers.contains(&"*".into()));
        assert!(!headers.contains(&"x-untrusted".into()));
    }

    #[tokio::test]
    async fn cors_rejects_foreign_origins_empty_config_and_wildcards() {
        for (origins, origin) in [
            (vec![ALLOWED_ORIGIN], "https://foreign.example.com"),
            (vec![], ALLOWED_ORIGIN),
            (vec!["*"], ALLOWED_ORIGIN),
            (vec![ALLOWED_ORIGIN, "*/"], ALLOWED_ORIGIN),
        ] {
            let config = config(&origins);
            let response = preflight(&config, origin, "PATCH", "idempotency-key").await;
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
            let response = app(&config)
                .oneshot(
                    Request::builder()
                        .uri("/artifact")
                        .header(header::ORIGIN, origin)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            );
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
            );
        }
    }
}

/// IAM administration routes (HSP-572): mounted only when the IAM
/// authority is wired (`security.iam_admin_enabled`), exactly like
/// the login surface — an unwired deployment answers 404 here and
/// announces no IAM administration capability. Bootstrap is never
/// among these routes.
fn iam_admin_routes(app_state: AppState) -> Router<AppState> {
    if app_state.iam_admin().is_none() {
        return Router::new();
    }
    Router::new()
        .route(
            "/iam-admin/identities",
            post(crate::handlers::iam_admin::create_identity),
        )
        .route(
            "/iam-admin/identities/link",
            post(crate::handlers::iam_admin::link_identity),
        )
        .route(
            "/iam-admin/identities/suspend",
            post(crate::handlers::iam_admin::suspend_identity),
        )
        .route(
            "/iam-admin/identities/reinstate",
            post(crate::handlers::iam_admin::reinstate_identity),
        )
        .route(
            "/iam-admin/groups",
            post(crate::handlers::iam_admin::create_group),
        )
        .route(
            "/iam-admin/memberships",
            post(crate::handlers::iam_admin::add_membership),
        )
        .route(
            "/iam-admin/memberships/remove",
            post(crate::handlers::iam_admin::remove_membership),
        )
        .route(
            "/iam-admin/assignments",
            post(crate::handlers::iam_admin::assign_policy),
        )
        .route(
            "/iam-admin/assignments/remove",
            post(crate::handlers::iam_admin::unassign_policy),
        )
        .route(
            "/iam-admin/roles",
            post(crate::handlers::iam_admin::define_role),
        )
        .route(
            "/iam-admin/roles/assign",
            post(crate::handlers::iam_admin::assign_role),
        )
        .route(
            "/iam-admin/roles/unassign",
            post(crate::handlers::iam_admin::unassign_role),
        )
        .route(
            "/iam-admin/roles/deactivate",
            post(crate::handlers::iam_admin::deactivate_role),
        )
        .route(
            "/iam-admin/audit",
            get(crate::handlers::iam_admin::audit_trail),
        )
}

/// API v1 routes
fn admin_v1_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(crate::handlers::metrics::snapshot))
        // Schema management
        .route(
            "/schemas/build",
            post(crate::handlers::schemas::build_schema),
        )
        .route("/schemas/load", get(crate::handlers::schemas::load_schema))
        // The consultation of any started operation by its durable
        // identity: the state, the result and the declared retention; the
        // gate's route permission opens the read, and the handler filters
        // by the verified account.
        .route(
            "/operations/{id}",
            get(crate::handlers::reactions::operations_show),
        )
        // The state of the audit delivery source: counts of the whole
        // deployment's queue, not of one account, so it shares the
        // administrative surface of the metrics and the operation
        // consultation above. The gate's route permission opens the
        // read; the handler only reads the outbox it is handed.
        .route(
            "/observability/sources",
            get(crate::handlers::audit_events::list_audit_sources),
        )
        .route(
            "/schemas/register-iam",
            post(crate::handlers::schemas::register_iam_schema),
        )
        // Policy validation and evaluation
        .route(
            "/policies/validate",
            post(crate::handlers::policies::validate_policy),
        )
        .route(
            "/policies/evaluate",
            post(crate::handlers::policies::evaluate_policies),
        )
        // IAM Policy Management
        .route("/iam/policies", post(crate::handlers::iam::create_policy))
        .route("/iam/policies", get(crate::handlers::iam::list_policies))
        .route("/iam/policies/get", post(crate::handlers::iam::get_policy))
        .route(
            "/iam/policies/update",
            put(crate::handlers::iam::update_policy),
        )
        .route(
            "/iam/policies/delete",
            delete(crate::handlers::iam::delete_policy),
        )
        .route(
            "/iam/evaluate",
            post(crate::handlers::iam::evaluate_iam_policies),
        )
        // Garbage collection of the store of content. Each route is its own
        // resource for the gate: the plan can be granted without the sweep.
        .route("/gc/plan", get(crate::handlers::gc::plan))
        .route("/gc/sweep", post(crate::handlers::gc::sweep))
        .route(
            "/gc/holds",
            get(crate::handlers::gc::list_holds).post(crate::handlers::gc::place_hold),
        )
        .route("/gc/holds/release", post(crate::handlers::gc::release_hold))
        // The reactive CVE cycle: the admission of an advisory is its own
        // resource for the gate, because whoever holds it can turn off the
        // trusted channel of an artifact (HSP-137).
        .route(
            "/advisories/accept",
            post(crate::handlers::advisories::accept),
        )
        // The status of the effects of the reactive cycle (HSP-323 AC3):
        // read-only, scoped to the verified account, its own resource.
        .route(
            "/reactions/intents",
            get(crate::handlers::reactions::list_intents),
        )
        // Integrity scrub of the registry: read-only, its own resource.
        .route("/scrub", get(crate::handlers::scrub::report))
        // Migration from Nexus/Artifactory: inventory and import, both
        // read-only on the origin.
        .route(
            "/migrations/inventory",
            post(crate::handlers::migration::inventory),
        )
        .route(
            "/migrations/import",
            post(crate::handlers::migration::import),
        )
        // Playground routes
        .route(
            "/playground/evaluate",
            post(crate::handlers::playground::playground_evaluate),
        )
        .merge(policy_studio_routes())
        // The publication of a descriptor of the MCP registry (HSP-372).
        // It is administrative: the gate above asks Cedar for the
        // `access_admin_api` permission, and the publication itself
        // checks the name, the version, the namespace and the packages of
        // the document. There is no identity of the public registry here:
        // the namespace of an account belongs to that account.
        .route(
            "/mcp/servers/{name}/versions/{version}",
            put(crate::handlers::mcp::publish),
        )
        // The mirror of the upstream MCP registry (HSP-380): the
        // synchronization and the revision of what it synchronized. The
        // synchronization is administrative for the same reason the
        // publication is: it is an act of the administration of the
        // deployment, and it decides what enters the catalog of the
        // account.
        .route("/mcp/mirror/sync", post(crate::handlers::mcp_mirror::sync))
        // The review queue of the mirror (the pending descriptors and their
        // full detail): the inspection a decision of the revision is bound
        // to. It reads, it writes nothing; the revision below decides.
        .route(
            "/mcp/mirror/descriptors",
            get(crate::handlers::mcp_mirror::list_descriptors),
        )
        .route(
            "/mcp/mirror/descriptors/{name}/versions/{version}",
            put(crate::handlers::mcp_mirror::review),
        )
        // TODO: Add more routes as needed
        // .route("/users", post(crate::handlers::users::create_user))
        // .route("/users/:id", get(crate::handlers::users::get_user))
        // .route("/groups", post(crate::handlers::groups::create_group))
        // The IAM administration surface (HSP-572): mounted only when
        // the authority is wired (`security.iam_admin_enabled` with
        // bootstrap); an unwired deployment merges an empty router
        // here, so the paths answer 404 under the same nest and gate.
        .merge(iam_admin_routes(app_state.clone()))
        .with_state(app_state)
}

/// The routes of the OCI distribution surface.
///
/// The path is read **raw**, from the URI as it arrived: a `%2e%2e` that
/// has already become `..` cannot be refuted by an extractor that decoded
/// it. The handler validates the name before it looks anywhere.
///
/// The pull and the push share the same path because the protocol
/// shares it: `GET /v2/<name>/blobs/<digest>` reads and
/// `POST /v2/<name>/blobs/uploads/` writes. The dispatcher decides by
/// method and by path, and the pull is never confused with the push.
fn oci_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/v2/",
            axum::routing::get(crate::handlers::oci::version_check),
        )
        .route(
            "/v2/{*target}",
            axum::routing::get(crate::handlers::oci::dispatch)
                .head(crate::handlers::oci::dispatch)
                .post(crate::handlers::oci::dispatch)
                .patch(crate::handlers::oci::dispatch)
                .put(crate::handlers::oci::dispatch)
                .delete(crate::handlers::oci::dispatch),
        )
        // The token endpoint: where the Docker client goes for its
        // credential. It lives with the distribution surface because it is
        // part of its protocol, and it is opened and closed with it.
        .route(
            crate::oci::token::TOKEN_PATH,
            axum::routing::get(crate::oci::token::token).post(crate::oci::token::token),
        )
        .with_state(app_state)
}

/// The routes of the packslip surface.
///
/// The two signed lists of the profile live at the well-known paths of the
/// host, and not under `/repository`, because that is where the
/// specification of the profile says a client looks for them.
///
/// The surface does not depend on the raw content surface: the lists are
/// signed projections of what a raw repository holds, and a deployment that
/// publishes them answers at these paths whatever the raw surface is doing.
fn packslip_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/.well-known/packslip.json",
            axum::routing::get(crate::handlers::packslip::release_list),
        )
        .route(
            "/.well-known/packslip/{*project}",
            axum::routing::get(crate::handlers::packslip::approval_list),
        )
        .with_state(app_state)
}

/// The routes of the raw content surface.
///
/// The path is read **raw**, from the URI as it arrived, and not from the
/// `Path` extractor: the extractor decodes, and a `%2e%2e` that has
/// already become `..` cannot be refuted. That is why the path is
/// declared as a wildcard and read by the rules of `crate::raw::path`.
fn raw_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/repository/{*target}",
            axum::routing::put(crate::handlers::raw::publish)
                .get(crate::handlers::raw::download)
                .head(crate::handlers::raw::describe)
                .delete(crate::handlers::raw::delete),
        )
        // The npm registry surface. It is read raw as well: the name of a
        // scoped package arrives as `@scope%2fname` and only the protocol
        // grammar may decode it. Body limits (payload, metadata, and global
        // in-flight memory/concurrency) are enforced directly by the handler
        // through `app_state.upload_budget`.
        .route(
            "/npm/{*target}",
            axum::routing::get(crate::handlers::npm::handle)
                .head(crate::handlers::npm::handle)
                .put(crate::handlers::npm::handle)
                .delete(crate::handlers::npm::handle)
                // Any other method gets the same JSON error as the rest.
                .fallback(crate::handlers::npm::handle),
        )
        // The PyPI surface: `twine upload` and `pip install`. The project
        // name arrives normalized and the file name percent-encoded, and
        // only the protocol grammar may decode them.
        .route(
            "/pypi/{*target}",
            axum::routing::get(crate::handlers::pypi::handle)
                .head(crate::handlers::pypi::handle)
                .post(crate::handlers::pypi::handle)
                // Any other method gets the same error as the rest.
                .fallback(crate::handlers::pypi::handle)
                // The default limit of `axum` is 2 MiB, and a distribution
                // does not fit in 2 MiB. The transport caps the whole
                // multipart envelope (`max_payload_bytes + max_metadata_bytes +
                // envelope slack`), while the handler enforces payload and
                // metadata caps separately and streams the distribution file
                // directly into CAS staging.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state.upload_budget.pypi_transport_limit(),
                )),
        )
        // The Cargo sparse registry: `GET config.json`, the deterministic
        // index paths, the download and `PUT api/v1/crates/new`. The path
        // is the protocol grammar's own, so it arrives raw and the handler
        // is the one that decodes it.
        .route(
            "/cargo/{*target}",
            axum::routing::get(crate::handlers::cargo::handle)
                .put(crate::handlers::cargo::handle)
                // Any other method gets the same JSON error as the rest.
                .fallback(crate::handlers::cargo::handle)
                // A publish body carries the whole .crate, so the default
                // limit of `axum` would refuse it before the protocol.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // Debian APT: the pool of `.deb`, the generated `Packages` and
        // `Release`, its `Release.gpg` and the hub key. Paths are the
        // format's own and arrive raw to the handler.
        .route(
            "/apt/{*target}",
            axum::routing::get(crate::handlers::apt::handle)
                .put(crate::handlers::apt::handle)
                .fallback(crate::handlers::apt::handle)
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // RPM/yum: the pool of `.rpm`, the generated `primary` index and
        // `repomd`, its `repomd.xml.asc` and the hub key. Same contract
        // as apt for raw paths and body limits.
        .route(
            "/yum/{*target}",
            axum::routing::get(crate::handlers::yum::handle)
                .put(crate::handlers::yum::handle)
                .fallback(crate::handlers::yum::handle)
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // The Terraform/OpenTofu provider network mirror: `GET index.json`,
        // `{hostname}/{namespace}/{type}/index.json`, `{version}.json` and
        // the provider zips. Read-only: the mirror protocol has no writes,
        // and any other method gets the same JSON error as the rest.
        .route(
            "/terraform/{*target}",
            axum::routing::get(crate::handlers::terraform::handle)
                .fallback(crate::handlers::terraform::handle)
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // The Conan 2 remote surface: the v2 protocol with revisions
        // (`GET /v1/ping`, `GET /v2/users/authenticate`, search, snapshots
        // and the `PUT` of recipe and package files). The path is the
        // protocol grammar's own, so it arrives raw and the handler is the
        // one that decodes it.
        .route(
            "/conan/{*target}",
            axum::routing::get(crate::handlers::conan::handle)
                .head(crate::handlers::conan::handle)
                .put(crate::handlers::conan::handle)
                .fallback(crate::handlers::conan::handle)
                // A conan_package.tgz is a whole package, so the default
                // limit of `axum` would refuse it before the protocol.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // The Ansible Galaxy surface: the collections API v3 (`GET /api/`,
        // collection and version documents, the paginated versions, the
        // artifact bytes and the `POST` publish form). The path is the
        // protocol grammar's own, so it arrives raw and the handler is the
        // one that decodes it.
        .route(
            "/galaxy/{*target}",
            axum::routing::get(crate::handlers::galaxy::handle)
                .head(crate::handlers::galaxy::handle)
                .post(crate::handlers::galaxy::handle)
                .fallback(crate::handlers::galaxy::handle)
                // A collection tarball is a whole artifact, so the default
                // limit of `axum` would refuse it before the protocol.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // The Go module proxy: `GET {module}/@v/list|.info|.mod|.zip` and
        // `{module}/@latest`, plus the `PUT` of those same paths that
        // publishes into a hosted repository. Module paths carry `!` and
        // `%2f` escapes that must not be decoded by the router.
        .route(
            "/go/{*target}",
            axum::routing::get(crate::handlers::go::handle)
                .put(crate::handlers::go::handle)
                .fallback(crate::handlers::go::handle)
                // A module zip is a whole source tree, so the default
                // limit of `axum` would refuse it before the protocol.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // The Hugging Face surface: the dialect of the hub (`GET
        // /api/models/.../revision/...`, the `HEAD` resolve with its
        // relative `Location` and the streamed blob) and the publication of
        // a model with the real client (`hf upload`: the creation of the
        // repository, the preupload, the batch of LFS, the upload of the
        // bytes on a signed URL and the commit). The path is the protocol
        // grammar's own, so it arrives raw and the handler is the one that
        // decodes it.
        .route(
            "/hf/{*target}",
            axum::routing::get(crate::handlers::hf::handle)
                .head(crate::handlers::hf::handle)
                .post(crate::handlers::hf::handle)
                .put(crate::handlers::hf::handle)
                .fallback(crate::handlers::hf::handle),
        )
        // The APM surface (experimental): the APM Registry HTTP API v1
        // dialect over a hosted repository (`GET
        // /v1/packages/{owner}/{repo}/versions`, the streamed download and
        // the `PUT` publish, Cedar-gated and validated fail-closed). The
        // `{owner}/{repo}` identity arrives percent-encoded, so the path
        // is the protocol grammar's own and the handler is the one that
        // decodes it. A package zip is a whole archive, so the default
        // limit of `axum` would refuse it before the protocol.
        .route(
            "/apm/{*target}",
            axum::routing::get(crate::handlers::apm::handle)
                .head(crate::handlers::apm::handle)
                .put(crate::handlers::apm::handle)
                .fallback(crate::handlers::apm::handle)
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .min(hodei_catalog::apm::MAX_ARCHIVE_BYTES),
                )),
        )
        // The NuGet v3 surface: the service index, the flat container,
        // the registration leaf and the `PUT package/{id}/{version}` that
        // pushes a nupkg. Package ids and versions arrive raw: the
        // handler is the one that normalizes them.
        .route(
            "/nuget/{*target}",
            axum::routing::get(crate::handlers::nuget::handle)
                .put(crate::handlers::nuget::handle)
                .fallback(crate::handlers::nuget::handle)
                // A nupkg is a whole package, so the default limit of
                // `axum` would refuse it before the protocol.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        // The Helm classic chart repository surface: the derived
        // `index.yaml`, the chart archives and their provenance files, and
        // the `PUT` of a `.tgz`/`.prov` that publishes them (there is no
        // classic `helm push`). The path is the protocol grammar's own, so
        // it arrives raw and the handler is the one that decodes it.
        .route(
            "/helm/{*target}",
            axum::routing::get(crate::handlers::helm::handle)
                .head(crate::handlers::helm::handle)
                .put(crate::handlers::helm::handle)
                // Any other method gets the same JSON error as the rest.
                .fallback(crate::handlers::helm::handle)
                // A chart archive is a whole source tree, so the default
                // limit of `axum` would refuse it before the protocol.
                .layer(axum::extract::DefaultBodyLimit::max(
                    app_state
                        .max_body_size
                        .saturating_add(MULTIPART_ENVELOPE_SLACK),
                )),
        )
        .with_state(app_state)
}

/// The routes of the MCP descriptor registry.
///
/// The paths are the ones of the contract v0.1, so that a client written
/// for the contract finds here what it expects: the listing, the versions
/// of a server, one version of a server and the validation of a document.
///
/// The name of a server arrives percent-encoded (`io.github.user%2Fweather`)
/// and it is the handler that reads it as a name and not as a path.
fn mcp_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/v0.1/ping", get(crate::handlers::mcp::ping))
        .route("/v0.1/version", get(crate::handlers::mcp::version))
        .route("/v0.1/servers", get(crate::handlers::mcp::list_servers))
        .route(
            "/v0.1/servers/{name}/versions",
            get(crate::handlers::mcp::list_versions),
        )
        .route(
            "/v0.1/servers/{name}/versions/{version}",
            get(crate::handlers::mcp::get_version),
        )
        .route("/v0.1/validate", post(crate::handlers::mcp::validate))
        .with_state(app_state)
}

/// Repository routes have their own credential/authorization gate; they are
/// deliberately not behind `admin_api_enabled`.
fn repository_v1_routes(app_state: AppState, investigation_enabled: bool) -> Router {
    Router::new()
        .route("/capsules", get(crate::handlers::capsules::get_capsule))
        // The repositories of the catalog: the ones that hold content, and
        // the way they behave.
        .route(
            "/catalog/repositories",
            get(crate::handlers::catalog_repositories::list_repositories)
                .post(crate::handlers::catalog_repositories::create_repository),
        )
        // Declaring and releasing the publication freeze (HSP-322): its own
        // Cedar action, `ManageRepositoryFreeze`.
        .route(
            "/catalog/repositories/{name}/freeze",
            axum::routing::put(crate::handlers::catalog_repositories::put_freeze)
                .delete(crate::handlers::catalog_repositories::delete_freeze),
        )
        // Reading and editing the declared configuration of a catalog
        // repository: the redacted view and the partial, conditional edit
        // (the new Cedar action `ManageRepositoryConfiguration`).
        .route(
            "/catalog/repositories/{name}/configuration",
            get(crate::handlers::catalog_repositories::get_configuration)
                .patch(crate::handlers::catalog_repositories::patch_configuration),
        )
        // What can be created. The console offers the modalities that the
        // API serves, and it learns them here instead of keeping a table
        // of its own.
        .route(
            "/capabilities",
            get(crate::handlers::capabilities::get_capabilities),
        )
        // What the account has and what it may have. The quota says no
        // on the upload surfaces, and it says why here: a gate that
        // refuses without saying what it holds is a mystery, not a
        // contract. Only the caller's own ledger is readable.
        .route("/account/usage", get(crate::handlers::quota::get_usage))
        // The durable audit history of the verified caller's own
        // account: it reads the outbox the delivery worker drains and
        // answers unavailable — never an invented empty — where a
        // deployment wired none. No parameter names another account.
        // (The state of the audit delivery source is deployment-wide
        // counts and lives on the administrative surface above.)
        // Within the account (HSP-498): with a Cedar bundle wired it
        // requires `Investigate` on the account's synthetic
        // audit-history resource, decided before the outbox; without
        // a bundle the tenant contract applies (see the handler).
        .route(
            "/audit/events",
            get(crate::handlers::audit_events::list_audit_events),
        )
        // The transfer use this process registered for one exact triple
        // of the verified caller's own account: the hourly windows the
        // raw route counted, with the registry's partial coverage
        // declared. No parameter names another account, and there is
        // no traversal of the registry: the snapshot reads the exact
        // triple or answers an honest empty.
        // Within the account (HSP-498, HSP-508): with a Cedar bundle wired it
        // requires `ReadRepository` on the catalog repository descriptor
        // resolved for this account (real HRN with region and trusted
        // `namespace`/`tags` scope, via `execute_repository`), decided
        // before the registry snapshot; without a bundle the tenant
        // contract applies.
        .route(
            "/observability/artifact-usage",
            get(crate::handlers::artifact_usage::get_artifact_usage),
        )
        // The deployment observations admitted for one artifact of
        // the verified caller's own account and still asserted in
        // the projected graph: effective digest, instants,
        // deployment, TTL with expiry declared (expiry is not
        // withdrawal), and the producer the admitted evidence
        // names. No parameter names another account, a foreign
        // artifact reads the same honest empty as an unobserved
        // one, and without a configured inventory the answer is
        // partial, never a complete empty.
        // Within the account (HSP-498): with a Cedar bundle wired
        // it requires `Investigate` on the artifact itself, decided
        // before the evidence context; without a bundle the tenant
        // contract applies, and a foreign artifact never reaches
        // the Cedar question.
        .route(
            "/runtime/observations",
            get(crate::handlers::runtime_observations::get_runtime_observations),
        )
        // The contextual risk assessment of one subject of the verified
        // caller's own account: the separated report the impact graph
        // measured, published for reading only. It decides nothing —
        // the promotion keeps deciding on the legacy translation — and
        // a subject of another account reads the same honest unknown
        // as an unmeasured one: its tenant is never read.
        // Within the account (HSP-498): with a Cedar bundle wired
        // it requires `Investigate` on the subject itself, decided
        // before the risk facts; without a bundle the tenant
        // contract applies, and a foreign subject never reaches
        // the Cedar question.
        .route(
            "/risk/assessments",
            get(crate::handlers::risk_assessments::get_risk_assessment),
        )
        // The Hodei view of a descriptor of the MCP registry (HSP-372):
        // the document, its digest and the verdict of the registry about
        // the packages it points at. The dialect of the contract lives in
        // its own surface; this one says what this deployment hosts.
        .route(
            "/mcp/servers/{name}/versions/{version}",
            get(crate::handlers::mcp::describe),
        )
        // The mirror of the upstream MCP registry (HSP-380): the listing of
        // the mirrored descriptors of the account and the detail of one of
        // them. It is a **private** listing: it applies the approval, it
        // hides what the upstream retired, and it never shows the mirror of
        // another account.
        .route(
            "/mcp/mirror/servers",
            get(crate::handlers::mcp_mirror::list_servers),
        )
        .route(
            "/mcp/mirror/servers/{name}/versions/{version}",
            get(crate::handlers::mcp_mirror::get_server_version),
        )
        // The MCP tools endpoint: one JSON-RPC 2.0 operation
        // that lists and calls the read, investigation and simulation
        // operations of the served contract. It is a tenant operation:
        // the handler asks for the credential like its neighbours, and
        // every call it runs goes through the very handler the plain
        // route runs, with the caller's own credential, so the Cedar
        // decision stays where it has always been. The endpoint also
        // serves the reads that mount unconditionally, so the
        // investigation flag the flat routes mount under is layered on
        // this route alone: the handler closes the tools that delegate
        // to the unmounted surface before dispatching them.
        .route(
            "/mcp/tools",
            post(crate::handlers::mcp_tools::tools).layer(Extension(
                crate::handlers::mcp_tools::InvestigationApiEnabled(investigation_enabled),
            )),
        )
        // The search of the catalog and the detail of a package. They
        // answer with the account of the verified principal and with the
        // repositories that principal can read, and not one byte more.
        .route("/search", get(crate::handlers::search::get_search))
        .route(
            "/packages/{repository}/{*path}",
            get(crate::handlers::packages::get_package),
        )
        // Promotion to the trusted channel and its revocation. They are
        // tenant operations, not platform administration: each one
        // authenticates, and Cedar decides on the repository.
        // The provenance of what a proxy brought from its upstream.
        .route("/provenance", get(crate::handlers::raw::provenance))
        // Trusted publishers (HSP-152): the OIDC exchange authenticates with
        // the ID token itself, the management with Cedar on the repository.
        .route(
            "/publishers/exchange",
            post(crate::handlers::publishers::exchange),
        )
        .route(
            "/trusted-publishers/{repository}",
            get(crate::handlers::publishers::list),
        )
        .route(
            "/trusted-publishers/{repository}/{id}",
            axum::routing::put(crate::handlers::publishers::put_publisher)
                .delete(crate::handlers::publishers::delete_publisher),
        )
        // Dependency freeze (HSP-161): an immutable view of a hosted repository,
        // read only from its manifest and pinned against the GC. Creating and
        // releasing one is the dedicated action `ManageDependencyFreeze`.
        .route("/freezes", post(crate::handlers::freezes::create))
        // Execution receipts (HSP-37): links the receipt of the run that
        // produced an artifact to its exact identity, after re-hashing the
        // bytes; the dedicated action `IngestExecutionReceipt`.
        .route(
            "/execution-receipts",
            post(crate::handlers::execution_receipts::ingest),
        )
        .route("/freezes/unpin", post(crate::handlers::freezes::unpin))
        // Self-healing of one blob (HSP-164): writes into the content store from
        // the configured repair source; the dedicated action `ManageStorageRepair`.
        .route("/repair", post(crate::handlers::repair::repair))
        // Verified migration of blobs to the configured destination store
        // (HSP-163): copy and verify, never delete; `ManageStorageMigration`.
        .route(
            "/storage/migrate",
            post(crate::handlers::storage_migration::migrate),
        )
        // Location journal (HSP-325): switch the reads of a digest to the
        // destination, retire the origin copy only after a verified destination
        // and no hold, or roll back; `ManageStorageRelocation`.
        .route(
            "/storage/relocate",
            post(crate::handlers::storage_relocation::relocate),
        )
        // Read-only tiering advice (HSP-326): which configured tier each digest
        // of a repository would belong to, citing the facts used; it places
        // nothing; the dedicated action `ExploreStorageTiering`.
        .route(
            "/storage/tiering/advice",
            get(crate::handlers::storage_tiering::advice),
        )
        // The tiering plan the operator fixes (which digest goes to which
        // tier): judged by the executor, placed by nothing; the dedicated
        // action `ManageStorageTieringPlans`.
        .route(
            "/storage/tiering/plans",
            post(crate::handlers::storage_tiering::plan),
        )
        // The discoverable read of the fixed plans: the client that
        // confirms plan and version reads them here without knowing the
        // operation id; the read action is `ExploreStorageTiering`.
        .route(
            "/storage/tiering/plans",
            get(crate::handlers::storage_tiering::plans),
        )
        // The placement of a confirmed plan: the tiering executor copies,
        // verifies and switches; it never retires the origin and it
        // respects the holds; the dedicated action `PlaceStorageTiering`.
        .route(
            "/placements",
            post(crate::handlers::storage_tiering::placements),
        )
        // The selective reevaluation of a repository's trust: the same
        // criteria, intents and outbox the reactive cycle already runs,
        // with the selection explained; the dedicated action
        // `ManageTrustReevaluation`.
        .route(
            "/reevaluations",
            post(crate::handlers::reactions::reevaluations),
        )
        // Verification of a trust passport against the roots the deployment
        // pinned (HSP-321). A verdict, never a credential; the dedicated action
        // `VerifyTrustPassport`. The repository is a query parameter so that
        // Cedar decides before the document is read.
        .route(
            "/passports/verify",
            post(crate::handlers::passports::verify),
        )
        // Rollback/freeze state of a proxy's signed index (HSP-167); the
        // dedicated action `ManageMirrorMetadata`.
        .route(
            "/mirror-metadata",
            get(crate::handlers::mirror_metadata::show),
        )
        .route(
            "/mirror-metadata/reset",
            post(crate::handlers::mirror_metadata::reset),
        )
        // Time machine (HSP-165): read-only comparison of two freezes of one
        // repository; the dedicated action `ExploreRepositoryHistory`.
        .route("/freezes/diff", get(crate::handlers::time_machine::diff))
        .route("/freezes/{id}", get(crate::handlers::freezes::manifest))
        .route(
            "/freezes/{id}/content/{*path}",
            get(crate::handlers::freezes::content),
        )
        .route("/promotions", post(crate::handlers::promotions::promote))
        .route(
            "/promotions/revoke",
            post(crate::handlers::promotions::revoke),
        )
        .with_state(app_state.clone())
        .merge(investigation_route(
            app_state.clone(),
            investigation_enabled,
        ))
        .merge(knowledge_route(app_state.clone(), investigation_enabled))
        .merge(simulation_route(app_state.clone(), investigation_enabled))
}

/// The simulation and the counterfactual: the typed hypothesis question
/// and the same question joined with its cause. Both are reads, both
/// answer with `applied: false`, and both are mounted under the same
/// flag as the investigations because they ask for the same Cedar
/// action on every subject they touch: a bundle that does not declare
/// it cannot grant it, and a surface mounted without that declaration
/// would answer `500` to every request, which is a worse answer than a
/// `404`.
fn simulation_route(app_state: AppState, enabled: bool) -> axum::Router {
    if enabled {
        axum::Router::new()
            .route("/simulations", post(crate::handlers::simulation::simulate))
            .route(
                "/counterfactuals",
                post(crate::handlers::simulation::counterfactual),
            )
            .with_state(app_state)
    } else {
        axum::Router::new()
    }
}

/// The knowledge surface: the original evidence with its traceability,
/// the bounded query over the projected graph, and the admission of
/// already-stored content through a producer profile.
///
/// It is mounted under the same flag as the investigations because it
/// asks for the same Cedar action on every read: a bundle that does not
/// declare it cannot grant it, and a surface that is mounted without
/// that declaration would answer `500` to every request, which is a
/// worse answer than a `404`. The admission asks for the action the
/// receipts ask for, over the repository it admits evidence for.
fn knowledge_route(app_state: AppState, enabled: bool) -> axum::Router {
    if enabled {
        axum::Router::new()
            .route(
                "/evidence/{id}",
                get(crate::handlers::knowledge::evidence_detail),
            )
            .route(
                "/knowledge/query",
                post(crate::handlers::knowledge::knowledge_query),
            )
            .route(
                "/evidence/admissions",
                post(crate::handlers::knowledge::admit_content),
            )
            .with_state(app_state)
    } else {
        axum::Router::new()
    }
}

/// The investigation of a subject: a read that explains what the service
/// knows about it.
///
/// It is mounted only when the deployment says so: the Cedar bundle has to
/// declare the action it asks for, and a surface that is mounted without
/// that declaration answers `500` to every request, which is a worse
/// answer than a `404`.
fn investigation_route(app_state: AppState, enabled: bool) -> axum::Router {
    if enabled {
        axum::Router::new()
            .route(
                "/investigations",
                post(crate::handlers::investigation::investigate),
            )
            .route(
                "/investigations/citations",
                post(crate::handlers::investigation::resolve_citation),
            )
            .route(
                "/investigations/freshness",
                post(crate::handlers::investigation::freshness),
            )
            .with_state(app_state)
    } else {
        axum::Router::new()
    }
}

/// The Policy Studio routes (HSP-151). Each route is its own resource for
/// the gate; every request body is bounded (413 above the limit), because a
/// policy document is small and a revision is stored forever.
fn policy_studio_routes() -> Router<AppState> {
    Router::new()
        // Policy Studio: the lifecycle of a trust policy, server-side
        // (HSP-151). The gate asks Cedar per method and path, so each route
        // is its own resource: a revision can be read without being savable
        // and saved without being activatable. validate/simulate never
        // write (their answer carries `applied: false`); only
        // activate/rollback move the head, through the lifecycle's CAS.
        .route(
            "/policy-studio/revisions",
            get(crate::handlers::policy_studio::load_revision)
                .post(crate::handlers::policy_studio::save),
        )
        .route(
            "/policy-studio/head",
            get(crate::handlers::policy_studio::head),
        )
        .route(
            "/policy-studio/validate",
            post(crate::handlers::policy_studio::validate),
        )
        .route(
            "/policy-studio/simulate",
            post(crate::handlers::policy_studio::simulate),
        )
        .route(
            "/policy-studio/activate",
            post(crate::handlers::policy_studio::activate),
        )
        .route(
            "/policy-studio/rollback",
            post(crate::handlers::policy_studio::rollback),
        )
        .route(
            "/policy-studio/history",
            get(crate::handlers::policy_studio::history),
        )
        .layer(axum::extract::DefaultBodyLimit::max(
            crate::handlers::policy_studio::STUDIO_BODY_LIMIT,
        ))
}

// The honesty of the wire, beyond one dialect: what a response carries is
// decided by the method, not by whichever route answered.
//
// - `HEAD` mirrors the status and the protocol headers of the read it
//   describes and carries not one byte of its body -- on a success and on
//   an error alike. The emptiness is enforced at dispatch by the router;
//   what the handlers owe is the parity of the headers that describe the
//   content.
// - An address with no content is an honest refusal: availability is read
//   from the catalog, never from the mere existence of the route.
// - The browser preflight (`OPTIONS`) is answered by the CORS layer before
//   any gate: an origin that may ask is never met by a gate it cannot
//   reach, and the gate still guards the operation itself.
#[cfg(test)]
mod wire_honesty_tests {
    use super::*;
    use crate::quota::QuotaLimits;
    use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};
    use axum::body::to_bytes;
    use hodei_catalog::RepositoryFormat;
    use tower::ServiceExt;

    const TOKEN: &str = "test-token";

    fn harness(format: RepositoryFormat, repo: &str) -> UploadTestHarness {
        UploadTestHarness::new(
            format,
            repo,
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(64 * 1024),
            QuotaLimits::default(),
        )
    }

    async fn send(
        router: &Router,
        method: Method,
        uri: &str,
        body: Option<Vec<u8>>,
        extra: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        for (name, value) in extra {
            builder = builder.header(*name, *value);
        }
        let request = builder
            .body(body.map(Body::from).unwrap_or_else(Body::empty))
            .expect("the request is well formed");
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("the router must always produce a response");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .expect("the body")
            .to_vec();
        (status, headers, bytes)
    }

    /// Every content surface that routes `HEAD` to its own handler answers
    /// an absent address with the same status as `GET` and not one byte:
    /// the read is refused from the catalog, and the refusal of a `HEAD`
    /// is a status, not a body.
    #[tokio::test]
    async fn head_error_on_every_content_surface_mirrors_the_get_without_a_body() {
        for (format, repo, path) in [
            (RepositoryFormat::Raw, "wire-raw", "/repository/wire-raw/absent.bin"),
            (RepositoryFormat::Npm, "wire-npm", "/npm/wire-npm/ghost-package"),
            (RepositoryFormat::PyPi, "wire-pypi", "/pypi/wire-pypi/ghost-project/"),
            (
                RepositoryFormat::Conan,
                "wire-conan",
                "/conan/wire-conan/v2/ghost/recipe",
            ),
            (
                RepositoryFormat::Galaxy,
                "wire-galaxy",
                "/galaxy/wire-galaxy/api/v3/collections/ghost/none/",
            ),
            (
                // The versions document of the APM dialect answers a
                // package with nothing published with an **empty** list:
                // that empty document is the honest declaration of the
                // dialect, so the refusal pin here is the download of an
                // address with no archive behind it.
                RepositoryFormat::Apm,
                "wire-apm",
                "/apm/wire-apm/v1/packages/ghost/none/versions/1.0.0/download",
            ),
            (
                RepositoryFormat::Helm,
                "wire-helm",
                "/helm/wire-helm/ghost-1.0.0.tgz",
            ),
        ] {
            let harness = harness(format, repo);
            let (get_status, get_headers, get_body) =
                send(&harness.router, Method::GET, path, None, &[]).await;
            let (head_status, head_headers, head_body) =
                send(&harness.router, Method::HEAD, path, None, &[]).await;
            assert!(
                get_status.is_client_error() || get_status.is_server_error(),
                "{path}: the GET of an absent address is refused, got {get_status}"
            );
            assert!(
                !get_body.is_empty(),
                "{path}: the GET refusal carries its reason"
            );
            assert_eq!(
                head_status, get_status,
                "{path}: the HEAD of an absent address answers the same status"
            );
            assert!(
                head_body.is_empty(),
                "{path}: the HEAD refusal carries no body"
            );
            assert_eq!(
                head_headers.get(header::CONTENT_TYPE),
                get_headers.get(header::CONTENT_TYPE),
                "{path}: the HEAD keeps the content type of the read it mirrors"
            );
            if let Some(retry_after) = get_headers.get(header::RETRY_AFTER) {
                assert_eq!(
                    head_headers.get(header::RETRY_AFTER),
                    Some(retry_after),
                    "{path}: the HEAD keeps the retry advice"
                );
            }
        }
    }

    /// The `HEAD` of a published address describes the `GET`: the same
    /// status, the same digest, the same type, the length the `GET` would
    /// carry, and no byte of it.
    #[tokio::test]
    async fn head_of_raw_content_describes_the_get_without_materializing_it() {
        let harness = harness(RepositoryFormat::Raw, "wire-raw");
        let content = b"wire-body".to_vec();
        let path = "/repository/wire-raw/wire/file.bin";
        let (put_status, _, _) = send(
            &harness.router,
            Method::PUT,
            path,
            Some(content.clone()),
            &[(header::CONTENT_TYPE.as_str(), "application/octet-stream")],
        )
        .await;
        assert_eq!(put_status, StatusCode::CREATED, "the publication is created");

        let (get_status, get_headers, get_body) =
            send(&harness.router, Method::GET, path, None, &[]).await;
        assert_eq!(get_status, StatusCode::OK);
        assert_eq!(get_body, content, "the GET carries the published bytes");
        let get_etag = get_headers
            .get(header::ETAG)
            .expect("the GET carries the digest as ETag")
            .clone();

        let (head_status, head_headers, head_body) =
            send(&harness.router, Method::HEAD, path, None, &[]).await;
        assert_eq!(head_status, StatusCode::OK);
        assert!(head_body.is_empty(), "the HEAD carries no byte");
        assert_eq!(
            head_headers.get(header::ETAG),
            Some(&get_etag),
            "the HEAD carries the digest of the content"
        );
        assert_eq!(
            head_headers.get(header::CONTENT_TYPE),
            get_headers.get(header::CONTENT_TYPE),
            "the HEAD keeps the type of the content"
        );
        let described: usize = head_headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .expect("the HEAD declares the length of the GET");
        assert_eq!(
            described,
            content.len(),
            "the HEAD declares the length the GET carries"
        );
    }

    /// Availability is answered from the catalog: a `HEAD` that finds no
    /// content is a `404`, never a `200` that stands for the route being
    /// wired. The one discriminator is the same address with content,
    /// which does answer `200`.
    #[tokio::test]
    async fn availability_comes_from_the_content_not_from_the_route_existing() {
        let harness = harness(RepositoryFormat::Raw, "wire-raw");
        let absent = "/repository/wire-raw/never-published.bin";
        let (head_status, _, head_body) =
            send(&harness.router, Method::HEAD, absent, None, &[]).await;
        assert_eq!(head_status, StatusCode::NOT_FOUND);
        assert!(head_body.is_empty());

        let content = b"present".to_vec();
        let present = "/repository/wire-raw/present.bin";
        let (put_status, _, _) = send(
            &harness.router,
            Method::PUT,
            present,
            Some(content),
            &[(header::CONTENT_TYPE.as_str(), "application/octet-stream")],
        )
        .await;
        assert_eq!(put_status, StatusCode::CREATED);
        let (head_status, _, head_body) =
            send(&harness.router, Method::HEAD, present, None, &[]).await;
        assert_eq!(head_status, StatusCode::OK);
        assert!(head_body.is_empty());
    }

    /// The preflight of the browser is answered by the CORS layer before
    /// any gate, with the methods and headers the new clients ask for
    /// (`PATCH`, `Idempotency-Key`, the conditional edit of the
    /// configuration), and the gate still guards the operation itself: an
    /// allowed origin reaches the preflight, not the disabled surface.
    #[tokio::test]
    async fn preflight_is_answered_before_any_gate_and_the_gate_still_guards_the_operation() {
        let origin = "https://console.example.com";
        let harness = harness(RepositoryFormat::Raw, "wire-cors");
        let mut config = AppConfig::default();
        config.security.raw_api_enabled = true;
        config.security.cors_allowed_origins = vec![origin.to_string()];
        // `admin_api_enabled` stays false: the gate of the administrative
        // plane is closed for this router.
        let router = build_router(harness.state.clone(), &config);

        let (_, preflight_headers, preflight_body) = send(
            &router,
            Method::OPTIONS,
            "/api/v1/policies/validate",
            None,
            &[
                (header::ORIGIN.as_str(), origin),
                (header::ACCESS_CONTROL_REQUEST_METHOD.as_str(), "POST"),
                (
                    header::ACCESS_CONTROL_REQUEST_HEADERS.as_str(),
                    "content-type, idempotency-key",
                ),
            ],
        )
        .await;
        assert!(
            preflight_body.is_empty(),
            "the preflight is answered by the CORS layer, not by a gate"
        );
        assert_eq!(
            preflight_headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static(origin)),
            "the allowed origin gets the answer of the preflight"
        );
        let methods: Vec<String> = preflight_headers
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(',').map(str::trim).map(String::from).collect())
            .unwrap_or_default();
        assert!(
            methods.iter().any(|method| method.eq_ignore_ascii_case("post")),
            "the preflight declares POST among the allowed methods"
        );
        let allowed_headers: Vec<String> = preflight_headers
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(',').map(str::trim).map(String::from).collect())
            .unwrap_or_default();
        assert!(
            allowed_headers
                .iter()
                .any(|name| name.eq_ignore_ascii_case("idempotency-key")),
            "the preflight declares Idempotency-Key among the allowed headers"
        );

        // The conditional edit of the configuration is a `PATCH` with
        // `If-Match`: a browser must be able to ask for both.
        let (_, patch_preflight_headers, _) = send(
            &router,
            Method::OPTIONS,
            "/api/v1/catalog/repositories/wire-cors/configuration",
            None,
            &[
                (header::ORIGIN.as_str(), origin),
                (header::ACCESS_CONTROL_REQUEST_METHOD.as_str(), "PATCH"),
                (
                    header::ACCESS_CONTROL_REQUEST_HEADERS.as_str(),
                    "content-type, if-match",
                ),
            ],
        )
        .await;
        let patch_headers: Vec<String> = patch_preflight_headers
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.split(',').map(str::trim).map(String::from).collect())
            .unwrap_or_default();
        assert!(
            patch_headers
                .iter()
                .any(|name| name.eq_ignore_ascii_case("if-match")),
            "the preflight declares If-Match for the conditional edit"
        );

        // The same origin against the operation itself meets the gate: the
        // answer of the CORS layer is not an opening of the surface.
        let (post_status, post_headers, post_body) = send(
            &router,
            Method::POST,
            "/api/v1/policies/validate",
            Some(br#"{"content":"permit(principal, action, resource);"}"#.to_vec()),
            &[
                (header::ORIGIN.as_str(), origin),
                (header::CONTENT_TYPE.as_str(), "application/json"),
                ("idempotency-key", "wire-preflight-probe"),
            ],
        )
        .await;
        assert_eq!(post_status, StatusCode::FORBIDDEN);
        assert_eq!(
            post_body,
            b"administrative API disabled",
            "the gate, not the handler, answered the operation"
        );
        assert_eq!(
            post_headers.get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static(origin)),
            "the actual response still carries the CORS answer for the allowed origin"
        );
    }
}
