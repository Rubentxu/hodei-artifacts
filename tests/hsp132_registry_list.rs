//! The list of the repositories of the account.
//!
//! The contract of `GET /api/v1/repositories` promises a list with `limit`
//! and `offset`, and the code used to answer `400` to everything that did
//! not name an `hrn`. This suite measures what the route serves now, and
//! what the contract says about it.
//!
//! What is measured here:
//!
//! 1. The list is the account's, and the account comes from the verified
//!    principal: a repository of another account does not come out and is
//!    not counted.
//! 2. Cedar decides one repository at a time: what it denies does not come
//!    out, and it is not counted either.
//! 3. The page is the one that was asked for, and a page outside of what
//!    the contract promises is a bad request.
//! 4. A decision that could not be taken is not an empty list.
//! 5. The read by `hrn` keeps answering with the repository, and a
//!    repository of another account keeps being the same `404` that a
//!    repository that does not exist is.
//! 6. The contract and the code say the same thing.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use cedar_policy::Entities;
use hodei_artifacts_api::authorization::{AuthorizerPort, SharedAuthorizer};
use hodei_artifacts_api::repository::{
    InMemoryRepositoryReader, InMemoryRepositoryStore, RepositoryReadError, RepositoryReader,
    RepositoryView, RepositoryWriteError, RepositoryWriter,
};
use hodei_artifacts_api::{
    AppConfig, AppState, composition_root::CompositionRoot, router::build_router,
};
use hodei_authz::cedar::CedarAuthorizer;
use hodei_authz::hrn_mapper::HrnCedarMapper;
use hodei_authz::{
    AccountId, AuthenticationError, AuthorizationOutcome, AuthorizationRequest, Credentials,
    IndeterminateReason, PrincipalAuthenticator, PrincipalClaims, PrincipalId,
};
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
use kernel::Hrn;
use kernel::domain::policy::HodeiPolicySet;
use serde_json::Value;
// IAM is outside this router fixture's exercised surface. Every unused operation
// fails explicitly rather than creating storage or contacting a graph service.
#[derive(Clone)]
struct UnusedIamStorage;
const UNUSED_IAM: &str = "IAM operation outside the repository fixture's scope";

#[async_trait]
impl SchemaStoragePort for UnusedIamStorage {
    async fn save_schema(&self, _: String, _: Option<String>) -> Result<String, BuildSchemaError> {
        Err(BuildSchemaError::SchemaStorageError(UNUSED_IAM.into()))
    }
    async fn get_latest_schema(&self) -> Result<Option<String>, BuildSchemaError> {
        Err(BuildSchemaError::SchemaStorageError(UNUSED_IAM.into()))
    }
    async fn get_schema_by_version(&self, _: &str) -> Result<Option<String>, BuildSchemaError> {
        Err(BuildSchemaError::SchemaStorageError(UNUSED_IAM.into()))
    }
    async fn delete_schema(&self, _: &str) -> Result<bool, BuildSchemaError> {
        Err(BuildSchemaError::SchemaStorageError(UNUSED_IAM.into()))
    }
    async fn list_schema_versions(&self) -> Result<Vec<String>, BuildSchemaError> {
        Err(BuildSchemaError::SchemaStorageError(UNUSED_IAM.into()))
    }
}

#[async_trait]
impl CreatePolicyPort for UnusedIamStorage {
    async fn create(&self, _: CreatePolicyCommand) -> Result<CreatedPolicy, CreatePolicyError> {
        Err(CreatePolicyError::StorageError(UNUSED_IAM.into()))
    }
}
#[async_trait]
impl PolicyReader for UnusedIamStorage {
    async fn get_by_hrn(&self, _: &Hrn) -> Result<PolicyView, GetPolicyError> {
        Err(GetPolicyError::RepositoryError(UNUSED_IAM.into()))
    }
}
#[async_trait]
impl PolicyLister for UnusedIamStorage {
    async fn list(&self, _: ListPoliciesQuery) -> Result<ListPoliciesResponse, ListPoliciesError> {
        Err(ListPoliciesError::RepositoryError(UNUSED_IAM.into()))
    }
}
#[async_trait]
impl UpdatePolicyPort for UnusedIamStorage {
    async fn update(&self, _: UpdatePolicyCommand) -> Result<UpdatedPolicyView, UpdatePolicyError> {
        Err(UpdatePolicyError::StorageError(UNUSED_IAM.into()))
    }
}
#[async_trait]
impl DeletePolicyPort for UnusedIamStorage {
    async fn delete(&self, _: &str) -> Result<(), DeletePolicyError> {
        Err(DeletePolicyError::StorageError(UNUSED_IAM.into()))
    }
}
#[async_trait]
impl PolicyFinderPort for UnusedIamStorage {
    async fn get_effective_policies(&self, _: &Hrn) -> Result<HodeiPolicySet, PolicyFinderError> {
        Err(PolicyFinderError::RepositoryError(UNUSED_IAM.into()))
    }
}

fn repository_state(authorizer: Arc<dyn AuthorizerPort>) -> AppState {
    let storage = Arc::new(UnusedIamStorage);
    let root =
        CompositionRoot::production_with_authoritative_schema(storage.clone(), storage, None);
    AppState::from_composition_root("test".into(), root).with_authorization(authorizer)
}
use tower::ServiceExt;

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
        let (account, name) = match token {
            "alice" => ("acme", "alice"),
            "carol" => ("other", "carol"),
            _ => return Err(AuthenticationError::InvalidCredentials),
        };
        Ok(PrincipalClaims::new(
            PrincipalId::new(format!("hrn:hodei:iam::{account}:User/{name}")).unwrap(),
            AccountId::new(account).unwrap(),
        ))
    }
}

struct IndeterminateAuthorizer;

impl AuthorizerPort for IndeterminateAuthorizer {
    fn authorize(&self, _request: &AuthorizationRequest) -> AuthorizationOutcome {
        AuthorizationOutcome::indeterminate(IndeterminateReason::EvaluationError)
    }
}

/// A writer that exposes the existing unavailable-storage error path.
struct UnavailableWriter;

#[async_trait]
impl RepositoryWriter for UnavailableWriter {
    async fn create(
        &self,
        _: &str,
        _: &Hrn,
        _: RepositoryView,
    ) -> Result<RepositoryView, RepositoryWriteError> {
        Err(RepositoryWriteError::Unavailable)
    }
}

/// The canonical name of a repository of an account.
fn hrn_of(account: &str, name: &str) -> Hrn {
    Hrn::with_region(
        "hodei".to_string(),
        "artifacts".to_string(),
        "eu".to_string(),
        account.to_string(),
        "repository".to_string(),
        name.to_string(),
    )
}

/// The row of a repository of an account.
fn view_of(account: &str, name: &str) -> RepositoryView {
    RepositoryView::new(
        hrn_of(account, name).to_string(),
        account.to_string(),
        name.to_string(),
        Some(format!("the {name} repository")),
    )
}

/// The reader of a registry with three repositories of `acme` and one of
/// `other`.
fn the_reader() -> Arc<InMemoryRepositoryReader> {
    Arc::new(
        InMemoryRepositoryReader::empty()
            .with(hrn_of("acme", "releases"), view_of("acme", "releases"))
            .with(hrn_of("acme", "snapshots"), view_of("acme", "snapshots"))
            .with(hrn_of("acme", "nightly"), view_of("acme", "nightly"))
            .with(hrn_of("other", "private"), view_of("other", "private")),
    )
}

/// A policy that lets alice read every repository of her account.
fn cedar_everything() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource
    );"#;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

/// A policy that lets alice read one repository and not the others.
fn cedar_one() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource == Artifacts::Repository::"hrn:hodei:artifacts:eu:acme:repository/releases"
    );"#;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

/// A policy that lets alice create a repository and read it.
fn cedar_create_and_read() -> Arc<dyn AuthorizerPort> {
    let policy = r#"permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"CreateRepository",
        resource
    );
    permit(
        principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
        action == Artifacts::Action::"ReadRepository",
        resource
    );"#;
    Arc::new(SharedAuthorizer::new(Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .expect("authorizer"),
    )))
}

async fn app_with(
    authorizer: Arc<dyn AuthorizerPort>,
    reader: Arc<dyn RepositoryReader>,
) -> axum::Router {
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    let state =
        repository_state(authorizer).with_repository_auth(Arc::new(TestAuthenticator), reader);
    build_router(state, &config)
}

/// The application over one shared, process-local reader/writer store.
async fn app_with_store(
    authorizer: Arc<dyn AuthorizerPort>,
    store: Arc<InMemoryRepositoryStore>,
) -> axum::Router {
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    let state = repository_state(authorizer)
        .with_authenticator(Arc::new(TestAuthenticator))
        .with_repository_store(store);
    build_router(state, &config)
}

async fn get(app: &axum::Router, token: Option<&str>, query: &str) -> (StatusCode, Value) {
    let (status, _, body) = get_with_media(app, token, query).await;
    (status, body)
}

async fn get_with_media(
    app: &axum::Router,
    token: Option<&str>,
    query: &str,
) -> (StatusCode, String, Value) {
    let uri = if query.is_empty() {
        "/api/v1/repositories".to_string()
    } else {
        format!("/api/v1/repositories?{query}")
    };
    let mut builder = Request::builder().uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_string();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    eprintln!(
        "GET repositories query={query:?} status={status} content-type={content_type} body={}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        content_type,
        if status.is_success() {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        }
    );
    let body = serde_json::from_slice(&bytes).expect("the wire body contains JSON text");
    (status, content_type, body)
}

/// A reader that exposes the existing unavailable-storage error path.
struct UnavailableReader;

#[async_trait]
impl RepositoryReader for UnavailableReader {
    async fn find_by_hrn(
        &self,
        _account: &str,
        _hrn: &Hrn,
    ) -> Result<Option<RepositoryView>, RepositoryReadError> {
        Err(RepositoryReadError::Unavailable)
    }

    async fn list(&self, _account: &str) -> Result<Vec<RepositoryView>, RepositoryReadError> {
        Err(RepositoryReadError::Unavailable)
    }
}

/// A reader whose row cannot be read as a canonical name.
struct CorruptReader;

#[async_trait]
impl RepositoryReader for CorruptReader {
    async fn find_by_hrn(
        &self,
        _account: &str,
        _hrn: &Hrn,
    ) -> Result<Option<RepositoryView>, RepositoryReadError> {
        Ok(None)
    }

    async fn list(&self, _account: &str) -> Result<Vec<RepositoryView>, RepositoryReadError> {
        Ok(vec![RepositoryView::new(
            "no es un nombre canonico".to_string(),
            "acme".to_string(),
            "releases".to_string(),
            None,
        )])
    }
}

/// A reader whose storage returns a row of another account.
struct ForeignAccountReader;

#[async_trait]
impl RepositoryReader for ForeignAccountReader {
    async fn find_by_hrn(
        &self,
        _account: &str,
        _hrn: &Hrn,
    ) -> Result<Option<RepositoryView>, RepositoryReadError> {
        Ok(None)
    }

    async fn list(&self, _account: &str) -> Result<Vec<RepositoryView>, RepositoryReadError> {
        Ok(vec![
            view_of("acme", "releases"),
            view_of("other", "private"),
        ])
    }
}

/// A reader whose storage returns a row that disagrees with itself: the
/// account of the row and the account of its canonical name are not the
/// same.
struct ContradictingReader;

#[async_trait]
impl RepositoryReader for ContradictingReader {
    async fn find_by_hrn(
        &self,
        _account: &str,
        _hrn: &Hrn,
    ) -> Result<Option<RepositoryView>, RepositoryReadError> {
        Ok(None)
    }

    async fn list(&self, _account: &str) -> Result<Vec<RepositoryView>, RepositoryReadError> {
        Ok(vec![RepositoryView::new(
            hrn_of("other", "private").to_string(),
            "acme".to_string(),
            "releases".to_string(),
            None,
        )])
    }
}

/// What is stored and cannot be read is reported: a list that
/// shrinks silently asserts that there are no repositories where there is one that
/// cannot be read.
#[tokio::test]
async fn a_row_that_cannot_be_read_is_corruption_and_not_an_empty_list() {
    let app = app_with(cedar_everything(), Arc::new(CorruptReader)).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "corruption");
}

/// A row of another account does not come out of the list: it does not exist for this
/// principal, and it is not counted.
#[tokio::test]
async fn a_row_of_another_account_is_not_shown_and_is_not_counted() {
    let app = app_with(cedar_everything(), Arc::new(ForeignAccountReader)).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(the_names(&body), ["releases"]);
    assert_eq!(
        body["total"], 1,
        "the total counted a repository of another account: {body}"
    );
}

/// A row that contradicts itself is corruption, and not an empty list: what
/// is stored and cannot be read is reported.
#[tokio::test]
async fn a_row_that_contradicts_itself_is_corruption() {
    let app = app_with(cedar_everything(), Arc::new(ContradictingReader)).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "corruption");
}

/// The read by `hrn` does not turn into a `400` because the client sends a
/// page that is of no use to it.
#[tokio::test]
async fn the_read_by_hrn_ignores_the_page_parameters() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (status, body) = get(
        &app,
        Some("alice"),
        "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aacme%3Arepository%2Freleases&limit=0",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "releases");
}

/// The names of the repositories of a page.
fn the_names(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .expect("the items of the page")
        .iter()
        .map(|item| item["name"].as_str().expect("the name").to_string())
        .collect()
}

/// Creates a repository through the route.
async fn post(app: &axum::Router, token: Option<&str>, body: &str) -> (StatusCode, Value) {
    post_with_media(app, token, body, "application/json").await
}

async fn post_with_media(
    app: &axum::Router,
    token: Option<&str>,
    body: &str,
    media: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/v1/repositories")
        .header("content-type", media);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    assert_eq!(
        response.headers()["content-type"],
        if status.is_success() {
            "application/json"
        } else {
            "text/plain; charset=utf-8"
        }
    );
    if status == StatusCode::CREATED {
        assert!(!response.headers()["x-request-id"].is_empty());
    }
    if status == StatusCode::UNAUTHORIZED {
        assert_eq!(response.headers()["www-authenticate"], "Bearer");
    }
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes).expect("POST wire body contains JSON text");
    (status, body)
}

/// The repository that is created is in the list: the list and the
/// creation are the same registry.
#[tokio::test]
async fn a_created_repository_is_in_the_list() {
    let store = Arc::new(InMemoryRepositoryStore::empty());
    let app = app_with_store(cedar_create_and_read(), store).await;

    let (status, created) = post(&app, Some("alice"), r#"{"name":" releases "}"#).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(created["name"], "releases");
    assert_eq!(created["account"], "acme");
    assert_eq!(
        created["hrn"],
        "hrn:hodei:artifacts:global:acme:repository/releases"
    );
    assert!(created["description"].is_null());

    let (status, failure) = post(&app, Some("alice"), r#"{"name":"releases"}"#).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(failure["error"], "conflict");

    let (status, failure) = post(&app, Some("alice"), "not JSON").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(failure["error"], "invalid");
    let (status, failure) = post(&app, None, "not JSON").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(failure["error"], "unauthenticated");

    let denied = app_with_store(
        cedar_everything(),
        Arc::new(InMemoryRepositoryStore::empty()),
    )
    .await;
    let (status, failure) = post(&denied, Some("alice"), r#"{"name":"denied"}"#).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(failure["error"], "permission");

    let indeterminate = app_with_store(
        Arc::new(IndeterminateAuthorizer),
        Arc::new(InMemoryRepositoryStore::empty()),
    )
    .await;
    let mut config = AppConfig::default();
    config.security.admin_api_enabled = false;
    let unavailable = build_router(
        repository_state(cedar_create_and_read())
            .with_authenticator(Arc::new(TestAuthenticator))
            .with_repository_writer(Arc::new(UnavailableWriter)),
        &config,
    );
    for (app, expected, class) in [
        (
            &indeterminate,
            StatusCode::INTERNAL_SERVER_ERROR,
            "indeterminate",
        ),
        (&unavailable, StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    ] {
        let (status, failure) = post(app, Some("alice"), r#"{"name":"unwritten"}"#).await;
        assert_eq!(status, expected);
        assert_eq!(failure["error"], class);
        assert!(failure["message"].is_string());
        assert_eq!(
            failure
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["error", "message"]
        );
    }

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(the_names(&body), ["releases"]);
    assert_eq!(body["items"][0], created);

    let (status, _) = post_with_media(
        &app,
        Some("alice"),
        r#"{"name":"plain","region":null,"description":"accepted"}"#,
        "text/plain",
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = get(&app, Some("alice"), "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 2);
    assert_eq!(the_names(&body), ["plain", "releases"]);
}

#[tokio::test]
async fn the_list_serves_the_repositories_of_the_account() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert_eq!(body["limit"], 20);
    assert_eq!(body["offset"], 0);
    assert_eq!(the_names(&body), ["nightly", "releases", "snapshots"]);
}

#[tokio::test]
async fn the_list_does_not_name_the_repositories_of_another_account() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert!(
        !the_names(&body).contains(&"private".to_string()),
        "the list named a repository of another account: {body}"
    );
}

#[tokio::test]
async fn the_list_only_shows_what_cedar_permits_and_does_not_count_the_rest() {
    let app = app_with(cedar_one(), the_reader()).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(the_names(&body), ["releases"]);
    assert_eq!(
        body["total"], 1,
        "the total counted a repository that Cedar denied: {body}"
    );
}

#[tokio::test]
async fn the_page_is_the_one_that_was_asked_for() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (status, body) = get(&app, Some("alice"), "limit=2&offset=1").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert_eq!(body["limit"], 2);
    assert_eq!(body["offset"], 1);
    assert_eq!(the_names(&body), ["releases", "snapshots"]);
}

#[tokio::test]
async fn a_page_outside_of_the_contract_is_a_bad_request() {
    let app = app_with(cedar_everything(), the_reader()).await;

    for query in [
        "limit=0",
        "limit=101",
        "limit=many",
        "offset=-1",
        "limit=2&limit=3",
    ] {
        let (status, body) = get(&app, Some("alice"), query).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "the query {query} was answered with {status}: {body}"
        );
        assert_eq!(body["error"], "invalid");
    }
}

#[tokio::test]
async fn a_decision_that_could_not_be_taken_is_not_an_empty_list() {
    let app = app_with(Arc::new(IndeterminateAuthorizer), the_reader()).await;

    let (status, body) = get(&app, Some("alice"), "").await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"], "indeterminate");
}

#[tokio::test]
async fn the_list_needs_a_credential() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (status, body) = get(&app, None, "").await;

    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "unauthenticated");
}

#[tokio::test]
async fn the_read_by_hrn_still_answers_with_the_repository() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (status, body) = get(
        &app,
        Some("alice"),
        "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aacme%3Arepository%2Freleases",
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["name"], "releases");
    assert_eq!(
        body["hrn"],
        "hrn:hodei:artifacts:eu:acme:repository/releases"
    );
    assert!(
        body.get("total").is_none(),
        "the read by hrn answered with the list: {body}"
    );
}

#[tokio::test]
async fn a_repository_of_another_account_is_the_same_404_that_a_missing_one_is() {
    let app = app_with(cedar_everything(), the_reader()).await;

    let (foreign_status, foreign_body) = get(
        &app,
        Some("alice"),
        "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aother%3Arepository%2Fprivate",
    )
    .await;
    let (missing_status, missing_body) = get(
        &app,
        Some("alice"),
        "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aacme%3Arepository%2Fmissing",
    )
    .await;

    assert_eq!(foreign_status, StatusCode::NOT_FOUND);
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert_eq!(foreign_body, missing_body);
}

/// The document consumed by clients, served from the embedded Rust derivative.
async fn the_contract(app: &axum::Router) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(hodei_artifacts_api::openapi::DOCUMENT_URL)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let document: Value = serde_json::from_slice(&bytes).expect("the served OpenAPI JSON");
    assert_eq!(
        document,
        serde_json::to_value(hodei_artifacts_api::openapi::create_api_doc()).unwrap()
    );
    document
}

/// The names of the properties of a Rust-derived schema.
fn the_properties(schema: &Value) -> Vec<String> {
    schema["properties"]
        .as_object()
        .expect("the properties of the schema")
        .keys()
        .cloned()
        .collect()
}

#[tokio::test]
async fn the_contract_and_the_code_say_the_same_thing() {
    let app = app_with(cedar_everything(), the_reader()).await;
    let contract = the_contract(&app).await;
    let (status, page_media, body) = get_with_media(&app, Some("alice"), "").await;
    assert_eq!(status, StatusCode::OK);

    // The path the service serves is the one the contract declares.
    let operation = &contract["paths"]["/api/v1/repositories"]["get"];
    assert!(
        !operation.is_null(),
        "the contract does not declare the path the service serves"
    );

    // The parameters of the contract are the ones the route reads.
    let parameters: Vec<String> = operation["parameters"]
        .as_array()
        .expect("the parameters of the operation")
        .iter()
        .map(|parameter| parameter["name"].as_str().expect("the name").to_string())
        .collect();
    for name in ["hrn", "limit", "offset"] {
        assert!(
            parameters.contains(&name.to_string()),
            "the contract does not declare the parameter {name}: {parameters:?}"
        );
    }

    // The page the route serves is the page the contract declares.
    let list = &contract["components"]["schemas"]["RepositoryListView"];
    let declared = the_properties(list);
    let served: Vec<String> = body
        .as_object()
        .expect("the body of the list")
        .keys()
        .map(|key| key.to_string())
        .collect();
    for name in ["total", "items", "limit", "offset"] {
        assert!(
            declared.contains(&name.to_string()),
            "the contract does not declare {name}: {declared:?}"
        );
        assert!(
            served.contains(&name.to_string()),
            "the route does not serve {name}: {served:?}"
        );
    }

    // The repository of the page is the repository the contract declares.
    let repository = &contract["components"]["schemas"]["RepositoryView"];
    let declared = the_properties(repository);
    let served: Vec<String> = body["items"][0]
        .as_object()
        .expect("the first repository of the page")
        .keys()
        .map(|key| key.to_string())
        .collect();
    for name in ["hrn", "account", "name", "description"] {
        assert!(
            declared.contains(&name.to_string()),
            "the contract does not declare {name}: {declared:?}"
        );
        assert!(
            served.contains(&name.to_string()),
            "the route does not serve {name}: {served:?}"
        );
    }

    // The failures the route serves are the failures the contract declares.
    let responses = operation["responses"]
        .as_object()
        .expect("the responses of the operation")
        .keys()
        .cloned()
        .collect::<Vec<String>>();
    for status in ["200", "400", "401", "403", "404", "500", "503"] {
        assert!(
            responses.contains(&status.to_string()),
            "the contract does not declare the {status}: {responses:?}"
        );
    }

    // Failures are JSON text carried as text/plain, not a public JSON DTO.
    // Keep the semantic body checks separate from the documented wire schema.
    for status in ["400", "401", "403", "404", "500", "503"] {
        let content = operation["responses"][status]["content"]
            .as_object()
            .expect("error media");
        assert_eq!(
            content.keys().map(String::as_str).collect::<Vec<_>>(),
            ["text/plain"]
        );
        assert_eq!(content["text/plain"]["schema"]["type"], "string");
    }
    let required = ["error", "message"];

    let (status, error_media, failure) = get_with_media(
        &app,
        Some("alice"),
        "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aacme%3Arepository%2Fmissing",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let served: Vec<String> = failure
        .as_object()
        .expect("the body of the failure")
        .keys()
        .map(|key| key.to_string())
        .collect();
    assert_eq!(error_media, "text/plain; charset=utf-8");
    assert_eq!(served, required);
    for name in required {
        assert!(
            failure[name].is_string(),
            "the error field {name}: {failure}"
        );
    }

    // Both 200 shapes use the actual DTO schemas, without another HRN grammar.
    let success = &operation["responses"]["200"]["content"][&page_media]["schema"];
    let variants = success["oneOf"]
        .as_array()
        .expect("page or repository response");
    assert_eq!(variants.len(), 2);
    for schema_name in ["RepositoryListView", "RepositoryView"] {
        let reference = format!("#/components/schemas/{schema_name}");
        assert!(variants.iter().any(|variant| variant["$ref"] == reference));
    }
    assert_eq!(
        list["properties"]["items"]["items"]["$ref"],
        "#/components/schemas/RepositoryView"
    );
    assert_eq!(repository["properties"]["hrn"]["type"], "string");
    assert!(repository["properties"]["hrn"].get("pattern").is_none());
    assert_eq!(
        the_properties(list)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        body.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    );
    assert_eq!(
        the_properties(repository)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        body["items"][0]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    );
    let (status, hrn_media, direct) = get_with_media(
        &app,
        Some("alice"),
        "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aacme%3Arepository%2Freleases",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hrn_media, page_media);
    assert_eq!(direct, body["items"][1]);
    assert_eq!(
        the_properties(repository)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        direct
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
    );

    let parameters = operation["parameters"].as_array().unwrap();
    for name in ["hrn", "limit", "offset"] {
        let parameter = parameters.iter().find(|p| p["name"] == name).unwrap();
        assert_eq!(parameter["in"], "query");
        assert_eq!(parameter["required"], false);
        if name == "hrn" {
            assert_eq!(parameter["schema"]["type"], "string");
        } else {
            for field in ["type", "format"] {
                assert_eq!(parameter["schema"][field], list["properties"][name][field]);
            }
        }
    }
    let limit = &parameters.iter().find(|p| p["name"] == "limit").unwrap()["schema"];
    assert_eq!(limit["minimum"], 1);
    assert_eq!(limit["maximum"], 100);
    assert_eq!(limit["default"], body["limit"]);
    let offset = &parameters.iter().find(|p| p["name"] == "offset").unwrap()["schema"];
    assert_eq!(offset["minimum"], 0);
    assert_eq!(offset["default"], body["offset"]);

    let denied = app_with(cedar_one(), the_reader()).await;
    let unavailable = app_with(cedar_everything(), Arc::new(UnavailableReader)).await;
    for (app, query, expected, class) in [
        (
            &denied,
            "hrn=hrn%3Ahodei%3Aartifacts%3Aeu%3Aacme%3Arepository%2Fsnapshots",
            StatusCode::FORBIDDEN,
            "permission",
        ),
        (
            &unavailable,
            "",
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
        ),
    ] {
        let (status, media, failure) = get_with_media(app, Some("alice"), query).await;
        assert_eq!(status, expected);
        assert_eq!(media, "text/plain; charset=utf-8");
        assert_eq!(
            operation["responses"][status.as_str()]["content"]["text/plain"]["schema"]["type"],
            "string"
        );
        assert_eq!(failure["error"], class);
        assert!(failure["message"].is_string());
        assert_eq!(
            failure
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            required
        );
    }

    let creation = &contract["paths"]["/api/v1/repositories"]["post"];
    assert!(
        creation.is_object(),
        "the served contract omits repository creation"
    );
    assert_eq!(creation["requestBody"]["required"], true);
    assert_eq!(
        creation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/CreateRepositoryRequest"
    );
    let request = &contract["components"]["schemas"]["CreateRepositoryRequest"];
    assert_eq!(the_properties(request), ["description", "name", "region"]);
    assert_eq!(request["required"], serde_json::json!(["name"]));
    assert_eq!(request["additionalProperties"], false);
    assert_eq!(
        creation["responses"]["201"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/RepositoryView"
    );
    assert!(creation["responses"]["201"]["headers"]["x-request-id"].is_object());
    assert!(creation["responses"]["401"]["headers"]["WWW-Authenticate"].is_object());
    for status in ["400", "401", "403", "409", "500", "503"] {
        let content = creation["responses"][status]["content"]
            .as_object()
            .expect("POST error media");
        assert_eq!(
            content.keys().map(String::as_str).collect::<Vec<_>>(),
            ["text/plain"]
        );
        assert_eq!(content["text/plain"]["schema"]["type"], "string");
    }
    for status in ["404", "415", "422"] {
        assert!(creation["responses"].get(status).is_none());
    }
}
