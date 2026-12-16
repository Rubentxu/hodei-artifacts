//! The durable audit history and the audit source state, over the real
//! router in memory: the caller's own history only, the real delivery
//! state of each entry, the cursor walk, and the unknowns declared.
//!
//! The store is the in-memory outbox with the same rules as the durable
//! one; the binding over a real graph is the gated suite beside this one
//! (`hsp457_5_audit_events_dgraph_it`).

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use chrono::{DateTime, Utc};
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_audit::outbox::HistoryCursor;
use hodei_audit::{AuditContext, AuditEvent, AuditOutbox, AuditResult, InMemoryAuditOutbox};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use serde_json::{Value, json};
use tower::ServiceExt;

const ACME: &str = "acme";
const GLOBEX: &str = "globex";

/// The credential verifier of the test: the token is the name of the person.
struct TestAuthenticator;

#[async_trait]
impl PrincipalAuthenticator for TestAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        let account = match token {
            "alice" => ACME,
            "bob" => GLOBEX,
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{token}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The schema storage of the test: this surface does not touch it.
#[derive(Clone)]
struct StubSchemaStorage;

#[async_trait]
impl SchemaStoragePort for StubSchemaStorage {
    async fn save_schema(
        &self,
        _schema_json: String,
        _version: Option<String>,
    ) -> Result<String, BuildSchemaError> {
        Ok("stub".to_string())
    }

    async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn get_schema_by_version(
        &self,
        _version: &str,
    ) -> Result<Option<String>, BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(&self, _schema_id: &str) -> Result<bool, BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
        Ok(vec![])
    }
}

/// The policy adapter of the test: this surface does not touch the policies.
#[derive(Clone)]
struct StubPolicyAdapter;

#[async_trait]
impl hodei_iam::features::create_policy::ports::CreatePolicyPort for StubPolicyAdapter {
    async fn create(
        &self,
        _command: hodei_iam::features::create_policy::dto::CreatePolicyCommand,
    ) -> Result<
        hodei_iam::features::create_policy::dto::CreatedPolicy,
        hodei_iam::features::create_policy::error::CreatePolicyError,
    > {
        Err(
            hodei_iam::features::create_policy::error::CreatePolicyError::StorageError(
                "stub".into(),
            ),
        )
    }
}

#[async_trait]
impl hodei_iam::features::get_policy::ports::PolicyReader for StubPolicyAdapter {
    async fn get_by_hrn(
        &self,
        _hrn: &kernel::Hrn,
    ) -> Result<
        hodei_iam::features::get_policy::dto::PolicyView,
        hodei_iam::features::get_policy::error::GetPolicyError,
    > {
        Err(hodei_iam::features::get_policy::error::GetPolicyError::PolicyNotFound("stub".into()))
    }
}

#[async_trait]
impl hodei_iam::features::list_policies::ports::PolicyLister for StubPolicyAdapter {
    async fn list(
        &self,
        _query: hodei_iam::features::list_policies::dto::ListPoliciesQuery,
    ) -> Result<
        hodei_iam::features::list_policies::dto::ListPoliciesResponse,
        hodei_iam::features::list_policies::error::ListPoliciesError,
    > {
        Ok(
            hodei_iam::features::list_policies::dto::ListPoliciesResponse {
                policies: vec![],
                total_count: 0,
                has_next_page: false,
                has_previous_page: false,
            },
        )
    }
}

#[async_trait]
impl hodei_iam::features::update_policy::ports::UpdatePolicyPort for StubPolicyAdapter {
    async fn update(
        &self,
        _command: hodei_iam::features::update_policy::dto::UpdatePolicyCommand,
    ) -> Result<
        hodei_iam::features::update_policy::dto::PolicyView,
        hodei_iam::features::update_policy::error::UpdatePolicyError,
    > {
        Err(
            hodei_iam::features::update_policy::error::UpdatePolicyError::PolicyNotFound(
                "stub".into(),
            ),
        )
    }
}

#[async_trait]
impl hodei_iam::features::delete_policy::ports::DeletePolicyPort for StubPolicyAdapter {
    async fn delete(
        &self,
        _policy_id: &str,
    ) -> Result<(), hodei_iam::features::delete_policy::error::DeletePolicyError> {
        Ok(())
    }
}

#[async_trait]
impl hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderPort for StubPolicyAdapter {
    async fn get_effective_policies(
        &self,
        _principal_hrn: &kernel::Hrn,
    ) -> Result<
        kernel::domain::policy::HodeiPolicySet,
        hodei_iam::features::evaluate_iam_policies::ports::PolicyFinderError,
    > {
        Ok(kernel::domain::policy::HodeiPolicySet::new(Vec::new()))
    }
}

fn permit_all() -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                "permit(principal, action, resource);",
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the test"),
        ),
    ))
}

/// An authorizer that grants the administrative surface to the acme
/// account's alice only, on the exact resource the gate derives for
/// the sources route: every other principal is refused by default.
/// Bob additionally holds the HSP-498 grant for his own history
/// read (`Investigate` on his account's synthetic audit resource),
/// so the case below keeps pinning what it always pinned — the
/// history stays the caller's own tenant read — under the bundle
/// profile instead of the tenant one.
fn admin_alice_only() -> Arc<dyn AuthorizerPort> {
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies_unchecked(
                r#"permit(principal, action == Admin::Action::"AccessAdminApi", resource == Admin::AdminApi::"hrn:hodei:admin:global:acme:AdminApi/get-observability-sources");
permit(principal == Iam::User::"hrn:hodei:iam::globex:User/bob", action == Artifacts::Action::"Investigate", resource == Artifacts::Artifact::"hrn:hodei:artifacts:global:globex:artifact/audit-history");"#,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
            )
            .expect("the authorizer of the test"),
        ),
    ))
}

/// The router of the test, with the outbox it is told to run (or none).
fn the_router(outbox: Option<Arc<InMemoryAuditOutbox>>) -> axum::Router {
    the_router_with_authorizer(outbox, permit_all())
}

/// The router of the test, under the authorizer it is told to run.
fn the_router_with_authorizer(
    outbox: Option<Arc<InMemoryAuditOutbox>>,
    authorizer: Arc<dyn AuthorizerPort>,
) -> axum::Router {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let mut state = AppState::from_composition_root("test".to_string(), root)
        .with_authorization(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator));
    if let Some(outbox) = outbox {
        state = state.with_audit_outbox(outbox);
    }
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    build_router(state, &config)
}

fn the_event(event_id: &str, tenant: &str, at: DateTime<Utc>) -> AuditEvent {
    AuditEvent::new(
        event_id.to_string(),
        AuditContext::new(
            format!("hrn:hodei:iam::{tenant}:User/alice"),
            tenant,
            "corr-1",
        ),
        at,
        "publish",
        "raw/app/one.bin",
        Some("sha256:00".to_string()),
        AuditResult::Allowed,
    )
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000 + seconds, 0).expect("the moment")
}

/// A store with three facts of acme in three delivery states and one of
/// globex: pending newest, claimed in the middle, delivered oldest.
async fn the_seeded_outbox() -> Arc<InMemoryAuditOutbox> {
    let outbox = Arc::new(InMemoryAuditOutbox::empty());
    outbox
        .put_pending(&the_event("e-pending", ACME, at(30)))
        .await
        .expect("put");
    outbox
        .put_pending(&the_event("e-claimed", ACME, at(20)))
        .await
        .expect("put");
    outbox
        .put_pending(&the_event("e-delivered", ACME, at(10)))
        .await
        .expect("put");
    outbox
        .put_pending(&the_event("e-foreign", GLOBEX, at(40)))
        .await
        .expect("put");
    let until = at(20) + chrono::Duration::minutes(5);
    outbox
        .claim("e-claimed", "worker-1", until, at(20))
        .await
        .expect("claim")
        .expect("claimed");
    outbox
        .claim("e-delivered", "worker-1", until, at(20))
        .await
        .expect("claim")
        .expect("claimed");
    outbox
        .mark_delivered("e-delivered", "worker-1", at(21))
        .await
        .expect("delivered");
    outbox
}

async fn get(
    router: &axum::Router,
    path: &str,
    token: Option<&str>,
) -> (StatusCode, Value, String) {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let challenge = response
        .headers()
        .get(axum::http::header::WWW_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let text = String::from_utf8(bytes.to_vec()).expect("utf8");
    let value = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, value, challenge)
}

#[tokio::test]
async fn the_history_is_only_the_callers_and_a_claim_is_not_a_delivery() {
    let router = the_router(Some(the_seeded_outbox().await));
    let (status, body, _) = get(&router, "/api/v1/audit/events", Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let events = body["events"].as_array().expect("the events");
    let ids: Vec<&str> = events
        .iter()
        .map(|e| e["event_id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        vec!["e-pending", "e-claimed", "e-delivered"],
        "newest first, own account only"
    );
    let states: Vec<&str> = events
        .iter()
        .map(|e| e["delivery_state"].as_str().expect("state"))
        .collect();
    assert_eq!(
        states,
        vec!["pending", "claimed", "delivered"],
        "claimed is read as claimed, never as delivered"
    );
    assert_eq!(body["coverage"], json!("durable_outbox"));
    assert_eq!(
        body["retention"],
        json!("none_applied"),
        "the absent retention is declared, not invented"
    );
    assert!(body["next_cursor"].is_null(), "the walk ends here");
    assert!(
        !format!("{body}").contains("e-foreign"),
        "the foreign event is not even named"
    );
    assert!(events.iter().all(|e| e["tenant"] == json!(ACME)));
}

#[tokio::test]
async fn the_cursor_walks_the_history_and_a_bad_one_is_refused() {
    let router = the_router(Some(the_seeded_outbox().await));
    let (status, first, _) = get(&router, "/api/v1/audit/events?limit=2", Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {first}");
    let first_ids: Vec<&str> = first["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["event_id"].as_str().expect("id"))
        .collect();
    assert_eq!(first_ids, vec!["e-pending", "e-claimed"]);
    let cursor = first["next_cursor"]
        .as_str()
        .expect("the walk continues")
        .to_string();

    let (status, second, _) = get(
        &router,
        &format!("/api/v1/audit/events?limit=2&cursor={cursor}"),
        Some("alice"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {second}");
    let second_ids: Vec<&str> = second["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["event_id"].as_str().expect("id"))
        .collect();
    assert_eq!(second_ids, vec!["e-delivered"]);
    assert!(second["next_cursor"].is_null());

    let (status, refused, _) = get(
        &router,
        "/api/v1/audit/events?cursor=not-a-cursor",
        Some("alice"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a cursor that does not decode is refused: {refused}"
    );
    let (status, refused, _) = get(&router, "/api/v1/audit/events?limit=0", Some("alice")).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "a zero limit is refused: {refused}"
    );
}

#[tokio::test]
async fn bob_sees_his_own_history_and_not_alices() {
    let router = the_router(Some(the_seeded_outbox().await));
    let (status, body, _) = get(&router, "/api/v1/audit/events", Some("bob")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let ids: Vec<&str> = body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["event_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["e-foreign"]);
}

#[tokio::test]
async fn the_sources_say_unknown_where_nobody_stamps_a_signal() {
    let outbox = Arc::new(InMemoryAuditOutbox::empty());
    let waiting_since = Utc::now() - chrono::Duration::seconds(120);
    outbox
        .put_pending(&the_event("e-waiting", ACME, waiting_since))
        .await
        .expect("put");
    let router = the_router(Some(outbox));
    let (status, body, _) = get(&router, "/api/v1/observability/sources", Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let source = &body["sources"][0];
    assert_eq!(source["name"], json!("audit_delivery"));
    assert!(
        source["heartbeat_at"].is_null(),
        "no heartbeat producer: unknown declared, never a healthy instant"
    );
    assert!(
        source["checkpoint"].is_null(),
        "no checkpoint producer: unknown declared"
    );
    assert_eq!(source["waiting"], json!(1));
    let lag = source["lag_secs"]
        .as_i64()
        .expect("the real lag of the waiting event");
    assert!(
        (60..3600).contains(&lag),
        "the lag is the age of the oldest waiting event: {lag}"
    );
}

#[tokio::test]
async fn without_an_outbox_the_surface_is_unavailable_not_empty() {
    let router = the_router(None);
    for path in ["/api/v1/audit/events", "/api/v1/observability/sources"] {
        let (status, body, _) = get(&router, path, Some("alice")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
    }
}

#[tokio::test]
async fn an_anonymous_caller_is_refused_with_the_challenge() {
    let router = the_router(Some(the_seeded_outbox().await));
    let (status, _, challenge) = get(&router, "/api/v1/audit/events", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(challenge, "Bearer");
}

/// The sources are deployment-wide counts, so they live on the
/// administrative surface like the process metrics: a verified
/// principal without the route's Cedar permission is refused, the
/// permitted one reads them, and the caller's own history stays a
/// tenant read under the very same authorizer.
#[tokio::test]
async fn the_sources_are_administrative_and_the_history_stays_the_callers() {
    let router = the_router_with_authorizer(Some(the_seeded_outbox().await), admin_alice_only());

    let (status, refused, _) = get(&router, "/api/v1/observability/sources", Some("bob")).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a principal without the administrative permission does not read deployment counts: {refused}"
    );
    let (status, anonymous, _) = get(&router, "/api/v1/observability/sources", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "body: {anonymous}");

    let (status, body, _) = get(&router, "/api/v1/observability/sources", Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["sources"][0]["name"], json!("audit_delivery"));

    let (status, body, _) = get(&router, "/api/v1/audit/events", Some("bob")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let ids: Vec<&str> = body["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| e["event_id"].as_str().expect("id"))
        .collect();
    assert_eq!(
        ids,
        vec!["e-foreign"],
        "the history remains the caller's own tenant read"
    );
}

/// The HTTP cursor carries the port timestamp at full precision:
/// events that share a millisecond but differ below it are walked in
/// their instant order, with nothing skipped and nothing repeated.
#[tokio::test]
async fn the_http_walk_keeps_events_that_share_a_millisecond() {
    let outbox = Arc::new(InMemoryAuditOutbox::empty());
    // One millisecond, three distinct sub-millisecond instants; the
    // identifiers are dealt against the instant order on purpose.
    let newest = DateTime::from_timestamp(1_700_000_000, 123_300_000).expect("the moment");
    let middle = DateTime::from_timestamp(1_700_000_000, 123_200_000).expect("the moment");
    let oldest = DateTime::from_timestamp(1_700_000_000, 123_100_000).expect("the moment");
    outbox
        .put_pending(&the_event("e-1", ACME, newest))
        .await
        .expect("put");
    outbox
        .put_pending(&the_event("e-9", ACME, middle))
        .await
        .expect("put");
    outbox
        .put_pending(&the_event("e-5", ACME, oldest))
        .await
        .expect("put");
    let router = the_router(Some(outbox));

    let mut walked: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..10 {
        let path = match &cursor {
            None => "/api/v1/audit/events?limit=1".to_string(),
            Some(cursor) => format!("/api/v1/audit/events?limit=1&cursor={cursor}"),
        };
        let (status, body, _) = get(&router, &path, Some("alice")).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        for event in body["events"].as_array().expect("events") {
            walked.push(event["event_id"].as_str().expect("id").to_string());
        }
        cursor = body["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    assert!(cursor.is_none(), "the walk terminates");
    assert_eq!(
        walked,
        vec!["e-1".to_string(), "e-9".to_string(), "e-5".to_string()],
        "newest sub-millisecond first, nothing skipped, nothing repeated"
    );
}

#[tokio::test]
async fn the_cursor_round_trips_through_the_port_read() {
    // The port-level walk behind the HTTP cursor, with a shared instant:
    // the identifier tie-break keeps the walk total.
    let outbox = InMemoryAuditOutbox::empty();
    outbox
        .put_pending(&the_event("e-a", ACME, at(10)))
        .await
        .expect("put");
    outbox
        .put_pending(&the_event("e-b", ACME, at(10)))
        .await
        .expect("put");
    let first = outbox.history(ACME, None, 1).await.expect("history");
    assert_eq!(first.entries[0].event.event_id, "e-b");
    let last = &first.entries[0];
    let page = outbox
        .history(
            ACME,
            Some(HistoryCursor {
                occurred_at: last.event.timestamp,
                event_id: last.event.event_id.clone(),
            }),
            10,
        )
        .await
        .expect("history");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].event.event_id, "e-a");
}
