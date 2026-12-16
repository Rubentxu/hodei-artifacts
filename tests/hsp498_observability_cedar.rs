//! HSP-498: explicit Cedar permissions inside the account for the
//! tenant observability reads (audit history, artifact usage,
//! contextual risk, runtime observations), over the real router.
//!
//! What these cases pin:
//!
//! - In the least-privilege profile (a Cedar bundle wired), allow,
//!   deny and indeterminate are resolved BEFORE the store is
//!   consulted: the counting outbox double and the counting risk
//!   facts double record every store call, and a refused identity
//!   adds none. Two identities of the same account (alice and carol,
//!   both `acme`) receive different decisions.
//! - Cross-account isolation is unchanged and is not what the gate
//!   adds: a foreign subject never reaches the Cedar question — it
//!   answers the honest unknown/empty/503 exactly as before.
//! - Tenant mode (an authenticator wired, no authorizer) keeps the
//!   pre-HSP-498 contract: every verified identity of the account
//!   reads. That is the declared default of that profile.
//! - Runtime: a denied own-account read answers 403 even where a
//!   permitted one answers 503 (no evidence context wired), which
//!   makes the decision-before-context order observable; the
//!   foreign artifact answers the same 503 body as the permitted
//!   own one — no oracle.
//! - HSP-508: every bundle here is validated against the shipped
//!   community schema (`CedarAuthorizer::from_policies`, never
//!   unchecked), and the usage read decides `ReadRepository` on the
//!   catalog repository — its real HRN and trusted `namespace`/`tags`
//!   scope — so a grant by HRN and a policy by scope see the same
//!   identity as the rest of the catalog; a grant on the former
//!   synthetic global identity no longer permits, and a repository
//!   the catalog cannot resolve refuses in bundle mode.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::{Entities, Schema};
use chrono::{DateTime, Utc};
use hodei_artifacts_api::app_state::AppState;
use hodei_artifacts_api::authorization::AuthorizerPort;
use hodei_artifacts_api::composition_root::CompositionRoot;
use hodei_artifacts_api::{AppConfig, router::build_router};
use hodei_audit::outbox::{HistoryCursor, HistoryPage, OutboxQueue};
use hodei_audit::{
    AuditContext, AuditEntry, AuditError, AuditEvent, AuditOutbox, AuditResult,
    InMemoryAuditOutbox,
};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, AuthorizationOutcome, Credentials, IndeterminateReason,
    PrincipalAuthenticator, PrincipalClaims, PrincipalId,
};
use hodei_catalog::{
    CatalogError, CatalogReader, CatalogWriter, DigestScope, RepositoryConfig,
    RepositoryDescriptor, RepositoryFormat, RepositoryMode,
};
use hodei_policies::build_schema::error::BuildSchemaError;
use hodei_policies::build_schema::ports::SchemaStoragePort;
use hodei_risk_storage::subject_risk::{RiskFactsError, RiskFactsReader, SubjectFacts};
use kernel::Hrn;
use serde_json::Value;
use tower::ServiceExt;

const ACME: &str = "acme";
const GLOBEX: &str = "globex";
const ACME_SUBJECT: &str = "hrn:hodei:artifacts:eu:acme:artifact/web-1.0.0";
const GLOBEX_SUBJECT: &str = "hrn:hodei:artifacts:eu:globex:artifact/web-1.0.0";
const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// The credential verifier of the test: the token is the name of the
/// person; alice and carol share the acme account on purpose.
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
            "alice" | "carol" => ACME,
            "bob" => GLOBEX,
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{token}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

/// The schema storage of the test: these surfaces do not touch it.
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

/// The policy adapter of the test: these surfaces do not touch it.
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

/// A Cedar authorizer built the production way: the policies are
/// validated against the shipped community schema, never trusted
/// unchecked (HSP-508). A policy that does not validate against the
/// real schema fails the test that builds it.
fn authorizer_for(policies: &str) -> Arc<dyn AuthorizerPort> {
    let schema = Schema::from_json_str(include_str!("../config/community/schema.json"))
        .expect("the shipped community schema");
    Arc::new(hodei_artifacts_api::authorization::SharedAuthorizer::new(
        Arc::new(
            CedarAuthorizer::from_policies(
                policies,
                Entities::empty(),
                Arc::new(HrnCedarMapper),
                schema,
            )
            .expect("the policies validate against the community schema"),
        ),
    ))
}

/// A real Cedar bundle that grants alice — and only alice, of the
/// acme identities — the two capabilities the observability reads
/// ask for. The `ReadRepository` grant names the catalog repository
/// by its real HRN, the identity the usage read decides on since
/// HSP-508. Carol, of the same account, matches nothing.
fn alice_grants() -> Arc<dyn AuthorizerPort> {
    authorizer_for(
        r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"Investigate", resource);
permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"ReadRepository", resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/releases");"#,
    )
}

/// The one catalog repository the usage identity needs: acme's
/// `releases` in the `eu` region, carrying the trusted scope the
/// catalog contract publishes — namespace from the account, tags
/// from its validated settings.
fn scoped_repository() -> RepositoryDescriptor {
    let now = Utc::now();
    RepositoryDescriptor {
        hrn: hodei_catalog::repository_hrn("hodei", "artifacts", "eu", ACME, "releases"),
        account: ACME.to_string(),
        repo_key: "releases".to_string(),
        format: RepositoryFormat::Raw,
        mode: RepositoryMode::Hosted,
        config: RepositoryConfig {
            version: 1,
            digest_scope: DigestScope::Global,
            config_settings: serde_json::json!({ "tags": ["prod"] }),
        },
        created_at: now,
        updated_at: now,
    }
}

/// The catalog of the test: `releases` exists for acme, nothing
/// exists for anyone else — the same answer a foreign or absent
/// repository gets from the real catalog.
struct ScopedCatalog;

impl ScopedCatalog {
    fn new() -> Arc<Self> {
        Arc::new(Self)
    }
}

#[async_trait]
impl CatalogReader for ScopedCatalog {
    async fn repository(
        &self,
        principal_account: &str,
        repo_key: &str,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        if principal_account == ACME && repo_key == "releases" {
            Ok(scoped_repository())
        } else {
            Err(CatalogError::missing("repository", repo_key))
        }
    }

    async fn assets_under(
        &self,
        _principal_account: &str,
        repository: &str,
        _prefix: &str,
    ) -> Result<Vec<hodei_catalog::AssetRecord>, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
    ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn version(
        &self,
        _principal_account: &str,
        repository: &str,
        _coordinates: &hodei_catalog::PackageCoordinates,
    ) -> Result<hodei_catalog::PackageVersion, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn tag(
        &self,
        _principal_account: &str,
        repository: &str,
        _tag_name: &str,
    ) -> Result<hodei_catalog::MutableTag, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn reference(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
    ) -> Result<hodei_catalog::BlobReference, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn tags(
        &self,
        _principal_account: &str,
        _repository: &str,
    ) -> Result<Vec<hodei_catalog::MutableTag>, CatalogError> {
        Ok(Vec::new())
    }

    async fn referrers(
        &self,
        _principal_account: &str,
        _repository: &str,
        _subject: &hodei_evidence::domain::content::ContentDigest,
    ) -> Result<Vec<hodei_catalog::ReferrerRecord>, CatalogError> {
        Ok(Vec::new())
    }
}

/// The writer of the test never writes: these surfaces only read.
#[async_trait]
impl CatalogWriter for ScopedCatalog {
    async fn create_repository(
        &self,
        _principal_account: &str,
        _descriptor: RepositoryDescriptor,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        Err(CatalogError::Unavailable {
            detail: "the test writes no repository".to_string(),
        })
    }

    async fn update_config(
        &self,
        _principal_account: &str,
        repo_key: &str,
        _config: RepositoryConfig,
    ) -> Result<RepositoryDescriptor, CatalogError> {
        Err(CatalogError::missing("repository", repo_key))
    }

    async fn publish(
        &self,
        _principal_account: &str,
        _publication: hodei_catalog::Publication,
    ) -> Result<hodei_catalog::PublishOutcome, CatalogError> {
        Err(CatalogError::Unavailable {
            detail: "the test writes no content".to_string(),
        })
    }

    async fn move_tag(
        &self,
        _principal_account: &str,
        repository: &str,
        _tag_name: &str,
        _coordinates: hodei_catalog::PackageCoordinates,
    ) -> Result<hodei_catalog::MutableTag, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn move_asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
        _coordinates: hodei_catalog::PackageCoordinates,
    ) -> Result<hodei_catalog::AssetRecord, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }

    async fn delete_asset(
        &self,
        _principal_account: &str,
        repository: &str,
        _asset_path: &str,
        _actor: &str,
        _correlation_id: &str,
    ) -> Result<hodei_catalog::AssetDeletion, CatalogError> {
        Err(CatalogError::missing("repository", repository))
    }
}

/// An authorizer that can decide nothing: every request is
/// indeterminate, and only an explicit permit may read.
struct IndeterminateAuthorizer;

impl AuthorizerPort for IndeterminateAuthorizer {
    fn authorize(
        &self,
        _request: &hodei_authz::AuthorizationRequest,
    ) -> AuthorizationOutcome {
        AuthorizationOutcome::indeterminate(IndeterminateReason::EvaluationError)
    }
}

/// The audit outbox of the test: the real in-memory rules, counting
/// every history read so a case can prove the store was — or was
/// not — consulted.
struct CountingOutbox {
    inner: Arc<InMemoryAuditOutbox>,
    history_calls: AtomicUsize,
}

impl CountingOutbox {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(InMemoryAuditOutbox::empty()),
            history_calls: AtomicUsize::new(0),
        })
    }

    fn history_calls(&self) -> usize {
        self.history_calls.load(Ordering::SeqCst)
    }

    async fn seed(&self, event: AuditEvent) {
        self.inner
            .put_pending(&event)
            .await
            .expect("the event is stated");
    }
}

#[async_trait]
impl AuditOutbox for CountingOutbox {
    async fn put_pending(&self, event: &AuditEvent) -> Result<(), AuditError> {
        self.inner.put_pending(event).await
    }

    async fn claim(
        &self,
        event_id: &str,
        worker: &str,
        lease_until: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<AuditEntry>, AuditError> {
        self.inner.claim(event_id, worker, lease_until, now).await
    }

    async fn mark_delivered(
        &self,
        event_id: &str,
        worker: &str,
        at: DateTime<Utc>,
    ) -> Result<(), AuditError> {
        self.inner.mark_delivered(event_id, worker, at).await
    }

    async fn mark_undelivered(
        &self,
        event_id: &str,
        worker: &str,
        detail: &str,
    ) -> Result<(), AuditError> {
        self.inner.mark_undelivered(event_id, worker, detail).await
    }

    async fn pending(
        &self,
        now: DateTime<Utc>,
        budget: usize,
    ) -> Result<Vec<AuditEntry>, AuditError> {
        self.inner.pending(now, budget).await
    }

    async fn queue(&self, now: DateTime<Utc>) -> Result<OutboxQueue, AuditError> {
        self.inner.queue(now).await
    }

    async fn entry(&self, event_id: &str) -> Result<Option<AuditEntry>, AuditError> {
        self.inner.entry(event_id).await
    }

    async fn history(
        &self,
        tenant: &str,
        after: Option<HistoryCursor>,
        limit: usize,
    ) -> Result<HistoryPage, AuditError> {
        self.history_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.history(tenant, after, limit).await
    }
}

/// The risk facts reader of the test: unmeasured for every subject,
/// every call recorded so a case can prove whose tenant was read —
/// or that none was.
#[derive(Default)]
struct StubRiskFacts {
    calls: std::sync::Mutex<Vec<(String, String)>>,
}

impl StubRiskFacts {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl RiskFactsReader for StubRiskFacts {
    async fn risk_facts(
        &self,
        tenant: &Hrn,
        subject: &Hrn,
    ) -> Result<SubjectFacts, RiskFactsError> {
        self.calls
            .lock()
            .unwrap()
            .push((tenant.to_string(), subject.to_string()));
        Ok(SubjectFacts::unknown())
    }
}

/// The router of the test over the doubles it is told to run. With
/// `authorizer: None` no bundle is wired: tenant mode.
fn the_router(
    outbox: Option<Arc<CountingOutbox>>,
    risk_facts: Arc<StubRiskFacts>,
    authorizer: Option<Arc<dyn AuthorizerPort>>,
) -> axum::Router {
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let catalog = ScopedCatalog::new();
    let mut state = AppState::from_composition_root("test".to_string(), root)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_catalog(catalog.clone(), catalog);
    if let Some(authorizer) = authorizer {
        state = state.with_authorization(authorizer);
    }
    if let Some(outbox) = outbox {
        let dyn_outbox: Arc<dyn AuditOutbox> = outbox;
        state = state.with_audit_outbox(dyn_outbox);
    }
    let state = state.with_risk_facts(risk_facts);
    build_router(state, &AppConfig::default())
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

async fn get(router: &axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    if let Some(token) = token {
        request
            .headers_mut()
            .insert("authorization", format!("Bearer {token}").parse().unwrap());
    }
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

fn risk_uri(subject: &str) -> String {
    format!("/api/v1/risk/assessments?artifact_hrn={subject}")
}

fn runtime_uri(subject: &str) -> String {
    format!("/api/v1/runtime/observations?artifact_hrn={subject}")
}

#[tokio::test]
async fn audit_identities_of_one_account_get_different_decisions_before_the_store() {
    let outbox = CountingOutbox::new();
    outbox.seed(the_event("evt-acme", ACME, at(10))).await;
    let router = the_router(
        Some(outbox.clone()),
        StubRiskFacts::new(),
        Some(alice_grants()),
    );

    // Alice is permitted: she reads her account's history, and the
    // store was consulted exactly once.
    let (status, body) = get(&router, "/api/v1/audit/events", Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["events"][0]["tenant"], ACME);
    assert_eq!(outbox.history_calls(), 1);

    // Carol is of the SAME account and holds no grant: 403, and the
    // outbox was not consulted for her — the decision came first.
    let (status, body) = get(&router, "/api/v1/audit/events", Some("carol")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "permission");
    assert_eq!(
        outbox.history_calls(),
        1,
        "a refused read must not consult the store"
    );
}

#[tokio::test]
async fn audit_and_risk_indeterminate_denies_before_the_store() {
    let outbox = CountingOutbox::new();
    outbox.seed(the_event("evt-acme", ACME, at(10))).await;
    let risk_facts = StubRiskFacts::new();
    let router = the_router(
        Some(outbox.clone()),
        risk_facts.clone(),
        Some(Arc::new(IndeterminateAuthorizer)),
    );

    let (status, body) = get(&router, "/api/v1/audit/events", Some("alice")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(outbox.history_calls(), 0, "indeterminate must not read");

    let (status, body) = get(&router, &risk_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        risk_facts.calls().is_empty(),
        "indeterminate must not read the risk facts: {:?}",
        risk_facts.calls()
    );
}

#[tokio::test]
async fn tenant_mode_without_a_bundle_keeps_the_tenant_contract_and_isolation() {
    let outbox = CountingOutbox::new();
    outbox.seed(the_event("evt-acme", ACME, at(10))).await;
    outbox.seed(the_event("evt-globex", GLOBEX, at(20))).await;
    let risk_facts = StubRiskFacts::new();
    // No authorizer wired: tenant mode, the declared default.
    let router = the_router(Some(outbox.clone()), risk_facts.clone(), None);

    // Carol (acme, no grant anywhere) reads, as she did before
    // HSP-498: no bundle, no Cedar question.
    let (status, body) = get(&router, "/api/v1/audit/events", Some("carol")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(
        body["events"][0]["tenant"], ACME,
        "carol sees only her own account's history"
    );

    // Cross-account isolation holds in tenant mode too.
    let (status, body) = get(&router, "/api/v1/audit/events", Some("bob")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"].as_array().map(Vec::len), Some(1));
    assert_eq!(body["events"][0]["tenant"], GLOBEX);

    // And the risk read keeps the tenant contract: carol's own
    // subject is assessed (unmeasured, honestly) with the facts read.
    let (status, body) = get(&router, &risk_uri(ACME_SUBJECT), Some("carol")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dependency"]["state"], "unknown");
    assert_eq!(risk_facts.calls().len(), 1);
}

#[tokio::test]
async fn risk_decides_before_the_facts_and_a_foreign_subject_never_reaches_cedar() {
    let risk_facts = StubRiskFacts::new();
    let router = the_router(None, risk_facts.clone(), Some(alice_grants()));

    // Alice, permitted on the subject: assessed, facts read once.
    let (status, body) = get(&router, &risk_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(risk_facts.calls().len(), 1);

    // Carol, same account, no grant: 403 before the facts.
    let (status, body) = get(&router, &risk_uri(ACME_SUBJECT), Some("carol")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "permission");
    assert_eq!(
        risk_facts.calls().len(),
        1,
        "a refused read must not consult the risk facts"
    );

    // Bob asking for acme's subject: the tenant gate answers the
    // honest unknown — 200, no facts read, no Cedar refusal leaking
    // that the subject exists.
    let (status, body) = get(&router, &risk_uri(ACME_SUBJECT), Some("bob")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["dependency"]["state"], "unknown");
    assert_eq!(body["dependency"]["criticals"], Value::Null);
    assert_eq!(risk_facts.calls().len(), 1);

    // Bob asking for his OWN subject in bundle mode: now the Cedar
    // question is reached, and without a grant it refuses.
    let (status, body) = get(&router, &risk_uri(GLOBEX_SUBJECT), Some("bob")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(risk_facts.calls().len(), 1);
}

#[tokio::test]
async fn usage_identities_of_one_account_get_different_decisions() {
    let router = the_router(None, StubRiskFacts::new(), Some(alice_grants()));
    let uri = format!("/api/v1/observability/artifact-usage?repository=releases&digest={DIGEST}");

    let (status, body) = get(&router, &uri, Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["account"], ACME);
    assert_eq!(body["windows"].as_array().map(Vec::len), Some(0));

    let (status, body) = get(&router, &uri, Some("carol")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "permission");
}

#[tokio::test]
async fn usage_hrn_grant_and_scope_policy_see_the_same_catalog_repository() {
    let uri = format!("/api/v1/observability/artifact-usage?repository=releases&digest={DIGEST}");

    // By exact repository HRN: the grant names the catalog identity,
    // region included — the same resource every other repository
    // decision in the catalog sees.
    let by_hrn = the_router(
        None,
        StubRiskFacts::new(),
        Some(authorizer_for(
            r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"ReadRepository", resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/releases");"#,
        )),
    );
    let (status, body) = get(&by_hrn, &uri, Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(&by_hrn, &uri, Some("carol")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // By trusted scope: namespace and tags come from the catalog
    // descriptor, carried into the decision exactly as the rest of
    // the catalog carries them.
    let by_scope = the_router(
        None,
        StubRiskFacts::new(),
        Some(authorizer_for(
            r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"ReadRepository", resource) when { resource has namespace && resource.namespace == "acme" && resource has tags && resource.tags.contains("prod") };"#,
        )),
    );
    let (status, body) = get(&by_scope, &uri, Some("alice")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = get(&by_scope, &uri, Some("carol")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn usage_grant_on_the_former_synthetic_global_identity_no_longer_permits() {
    // Transition (HSP-508): a grant written against the synthetic
    // region-less HRN this read decided on before decides nothing
    // now — the decided resource is the catalog repository. A
    // migrating deployment re-grants on the HRN or the scope above.
    let router = the_router(
        None,
        StubRiskFacts::new(),
        Some(authorizer_for(
            r#"permit(principal == Iam::User::"hrn:hodei:iam::acme:User/alice", action == Artifacts::Action::"ReadRepository", resource == Artifacts::Repository::"hrn:hodei:artifacts:global:acme:repository/releases");"#,
        )),
    );
    let uri = format!("/api/v1/observability/artifact-usage?repository=releases&digest={DIGEST}");
    let (status, body) = get(&router, &uri, Some("alice")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "permission");
}

#[tokio::test]
async fn usage_of_a_repository_the_catalog_cannot_resolve_is_refused_in_bundle_mode() {
    // No trusted identity, no permit: in the least-privilege profile
    // a repository the catalog does not resolve for this account
    // refuses before the registry is read, even for a permitted
    // principal. (Tenant mode keeps its honest empty; these cases
    // run with a bundle wired.)
    let router = the_router(None, StubRiskFacts::new(), Some(alice_grants()));
    let uri =
        format!("/api/v1/observability/artifact-usage?repository=never-created&digest={DIGEST}");
    let (status, body) = get(&router, &uri, Some("alice")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "permission");
}

#[tokio::test]
async fn runtime_decides_before_the_evidence_context_without_an_oracle() {
    // No knowledge stores are wired in this harness: a permitted
    // read answers 503 (unavailable). A refused read answers 403,
    // which is only possible if the decision came first.
    let router = the_router(None, StubRiskFacts::new(), Some(alice_grants()));

    let (status, body) = get(&router, &runtime_uri(ACME_SUBJECT), Some("carol")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "permission");

    let (own_status, own_body) = get(&router, &runtime_uri(ACME_SUBJECT), Some("alice")).await;
    assert_eq!(own_status, StatusCode::SERVICE_UNAVAILABLE, "{own_body}");

    // The foreign artifact: never reaches Cedar, and with the
    // context unwired it answers the very same 503 body.
    let (foreign_status, foreign_body) =
        get(&router, &runtime_uri(ACME_SUBJECT), Some("bob")).await;
    assert_eq!(foreign_status, StatusCode::SERVICE_UNAVAILABLE, "{foreign_body}");
    assert_eq!(foreign_body, own_body, "no oracle through the unwired surface");
}

