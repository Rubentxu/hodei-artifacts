//! Production bootstrap with a real JWT verifier and Cedar policy bundle.
//! The partial-permission test composes the real HTTP/security/use-case stack
//! over test-only memory storage; it does not measure bootstrap or durability.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use hodei_artifacts_api::{AppConfig, BootstrapConfig, bootstrap, router::build_router};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;
use serde_json::{Value, json};
// The graph profile of the harness: a REAL Dgraph namespace per application.
#[path = "support/graph_profile.rs"]
mod graph_profile;
use graph_profile::Workdir;
use tower::ServiceExt;

const SECRET: &[u8] = b"production-test-secret-that-is-long-enough";
const ISSUER: &str = "https://issuer.example";
const AUDIENCE: &str = "hodei-artifacts";

const TEST_RSA_PRIVATE_KEY: &str = include_str!("fixtures/rsa-private.pem");
const TEST_JWKS: &str = include_str!("fixtures/jwks.json");

const SCHEMA: &str = r#"{
  "": { "entityTypes": {}, "actions": {} },
  "Iam": {
    "entityTypes": { "User": { "shape": { "type": "Record", "attributes": {} } } },
    "actions": {}
  },
  "Artifacts": {
    "entityTypes": {
      "Repository": { "shape": { "type": "Record", "attributes": { "namespace": { "type": "String", "required": false }, "tags": { "type": "Set", "element": { "type": "String" }, "required": false } } } },
      "Artifact": { "shape": { "type": "Record", "attributes": {} } }
    },
    "actions": {
      "CreateRepository": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "ManageRepositoryTags": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } }, "ManageRepositoryAdmission": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } }, "ManageStorageRelocation": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } }, "ExploreStorageTiering": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } }, "ManageRepositoryFreeze": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "ReadRepository": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "DownloadAsset": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "PromoteAsset": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "DeleteAsset": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "IngestExecutionReceipt": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "RevokePromotion": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "VerifyTrustPassport": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Repository"] } },
      "ReadCapsule": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Artifacts::Artifact"] } }
    }
  },
  "Admin": {
    "entityTypes": { "Adminapi": { "shape": { "type": "Record", "attributes": {} } } },
    "actions": {
      "AccessAdminApi": { "appliesTo": { "principalTypes": ["Iam::User"], "resourceTypes": ["Admin::Adminapi"] } }
    }
  }
}"#;

const POLICY: &str = r#"
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"CreateRepository",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Artifacts::Action::"ReadRepository",
    resource
);
permit(
    principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
    action == Admin::Action::"AccessAdminApi",
    resource
);
"#;

#[derive(Serialize)]
struct Claims {
    sub: String,
    account: String,
    exp: usize,
    iss: String,
    aud: String,
}

fn rs256_token(sub: &str, account: &str, audience: &str, exp: usize) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("test-key".to_string());
    encode(
        &header,
        &Claims {
            sub: sub.to_string(),
            account: account.to_string(),
            exp,
            iss: ISSUER.to_string(),
            aud: audience.to_string(),
        },
        &EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY.as_bytes()).expect("rsa key"),
    )
    .expect("token")
}

fn token(sub: &str, account: &str, audience: &str, exp: usize) -> String {
    encode(
        &Header::new(Algorithm::HS256),
        &Claims {
            sub: sub.to_string(),
            account: account.to_string(),
            exp,
            iss: ISSUER.to_string(),
            aud: audience.to_string(),
        },
        &EncodingKey::from_secret(SECRET),
    )
    .expect("token")
}

async fn production_jwks_app() -> (axum::Router, Workdir) {
    let tmp = Workdir::new();
    let policy_path = tmp.path().join("policies.cedar");
    let schema_path = tmp.path().join("schema.json");
    let jwks_path = tmp.path().join("jwks.json");
    std::fs::write(&policy_path, POLICY).unwrap();
    std::fs::write(&schema_path, SCHEMA).unwrap();
    std::fs::write(&jwks_path, TEST_JWKS).unwrap();

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.auth_jwks_path = Some(jwks_path.to_string_lossy().into_owned());
    config.security.auth_issuer = Some(ISSUER.to_string());
    config.security.auth_audience = Some(AUDIENCE.to_string());
    config.security.authorization_policy_path = Some(policy_path.to_string_lossy().into_owned());
    config.security.authorization_schema_path = Some(schema_path.to_string_lossy().into_owned());
    tmp.apply(&mut config);

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("jwks bootstrap");
    (build_router(state, &config), tmp)
}

async fn production_app() -> (axum::Router, Workdir) {
    let tmp = Workdir::new();
    let policy_path = tmp.path().join("policies.cedar");
    let schema_path = tmp.path().join("schema.json");
    std::fs::write(&policy_path, POLICY).unwrap();
    std::fs::write(&schema_path, SCHEMA).unwrap();

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.auth_jwt_secret = Some(String::from_utf8(SECRET.to_vec()).unwrap());
    config.security.auth_issuer = Some(ISSUER.to_string());
    config.security.auth_audience = Some(AUDIENCE.to_string());
    config.security.authorization_policy_path = Some(policy_path.to_string_lossy().into_owned());
    config.security.authorization_schema_path = Some(schema_path.to_string_lossy().into_owned());
    tmp.apply(&mut config);

    let state = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .expect("production bootstrap");
    (build_router(state, &config), tmp)
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        })
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn jwt_and_cedar_bootstrap_serves_authenticated_crud_and_admin() {
    let (app, _tmp) = production_app().await;
    let alice = token(
        "hrn:hodei:iam::acme:User/alice",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );

    let (created_status, created) = request(
        &app,
        "POST",
        "/api/v1/catalog/repositories",
        Some(&alice),
        Some(json!({"name": "releases", "format": "raw", "mode": "hosted"})),
    )
    .await;
    assert_eq!(created_status, StatusCode::CREATED, "body: {created:?}");
    assert_eq!(created["name"], "releases");

    let (read_status, read) = request(
        &app,
        "GET",
        "/api/v1/catalog/repositories",
        Some(&alice),
        None,
    )
    .await;
    assert_eq!(read_status, StatusCode::OK);
    let listed = read["repositories"]
        .as_array()
        .expect("the catalog listing");
    assert!(
        listed
            .iter()
            .any(|repository| repository["name"] == "releases"),
        "the created repository is listed: {read:?}"
    );

    let (admin_status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&alice), None).await;
    assert_eq!(admin_status, StatusCode::OK);
}

#[tokio::test]
async fn valid_token_without_policy_is_403() {
    let (app, _tmp) = production_app().await;
    let bob = token(
        "hrn:hodei:iam::acme:User/bob",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );
    let (status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&bob), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn invalid_audience_expired_and_bad_signature_are_401() {
    let (app, _tmp) = production_app().await;
    let wrong_audience = token(
        "hrn:hodei:iam::acme:User/alice",
        "acme",
        "other-audience",
        4_000_000_000,
    );
    let expired = token("hrn:hodei:iam::acme:User/alice", "acme", AUDIENCE, 1);
    let mut bad_signature = token(
        "hrn:hodei:iam::acme:User/alice",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );
    bad_signature.push('x');

    for token in [wrong_audience, expired, bad_signature] {
        let (status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&token), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "token must be rejected");
    }
}

#[tokio::test]
async fn partial_security_configuration_fails_bootstrap() {
    let tmp = Workdir::new();
    let mut config = AppConfig::default();
    config.security.auth_jwt_secret = Some(String::from_utf8(SECRET.to_vec()).unwrap());
    tmp.apply(&mut config);

    let result = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await;
    assert!(
        result.is_err(),
        "a partial security bundle must fail closed"
    );
}

#[tokio::test]
async fn mismatched_token_account_is_rejected() {
    let (app, _tmp) = production_app().await;
    // The subject belongs to other, but the claim says acme.
    let forged = token(
        "hrn:hodei:iam::other:User/alice",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );
    let (status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&forged), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn admin_requires_jwt_even_when_enabled() {
    let (app, _tmp) = production_app().await;
    // The production app has admin enabled; the JWT is still required at the
    // admin gate (no token -> 401).
    let (status, _) = request(&app, "GET", "/api/v1/schemas/load", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn jwks_rs256_authenticates_and_hs256_is_rejected() {
    let (app, _tmp) = production_jwks_app().await;
    let alice = rs256_token(
        "hrn:hodei:iam::acme:User/alice",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );
    let (status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&alice), None).await;
    assert_eq!(status, StatusCode::OK);

    let hs256 = token(
        "hrn:hodei:iam::acme:User/alice",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );
    let (status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&hs256), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn invalid_issuer_and_invalid_cedar_bundle_fail_closed() {
    let (app, _tmp) = production_app().await;
    // Build a token with a different issuer using the same claims shape.
    #[derive(Serialize)]
    struct WrongIssuerClaims {
        sub: String,
        account: String,
        exp: usize,
        iss: String,
        aud: String,
    }
    let wrong = encode(
        &Header::new(Algorithm::HS256),
        &WrongIssuerClaims {
            sub: "hrn:hodei:iam::acme:User/alice".to_string(),
            account: "acme".to_string(),
            exp: 4_000_000_000,
            iss: "https://evil.example".to_string(),
            aud: AUDIENCE.to_string(),
        },
        &EncodingKey::from_secret(SECRET),
    )
    .unwrap();
    let (status, _) = request(&app, "GET", "/api/v1/schemas/load", Some(&wrong), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let tmp = Workdir::new();
    let policy_path = tmp.path().join("bad-policy.cedar");
    let schema_path = tmp.path().join("schema.json");
    std::fs::write(&policy_path, "not cedar").unwrap();
    std::fs::write(&schema_path, SCHEMA).unwrap();
    let mut config = AppConfig::default();
    config.security.auth_jwt_secret = Some(String::from_utf8(SECRET.to_vec()).unwrap());
    config.security.auth_issuer = Some(ISSUER.to_string());
    config.security.auth_audience = Some(AUDIENCE.to_string());
    config.security.authorization_policy_path = Some(policy_path.to_string_lossy().into_owned());
    config.security.authorization_schema_path = Some(schema_path.to_string_lossy().into_owned());
    tmp.apply(&mut config);
    let result = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await;
    assert!(result.is_err(), "invalid Cedar must fail bootstrap");
}

#[tokio::test]
async fn empty_secret_and_invalid_schema_fail_closed() {
    let tmp = Workdir::new();
    let policy_path = tmp.path().join("policies.cedar");
    let schema_path = tmp.path().join("schema.json");
    std::fs::write(&policy_path, POLICY).unwrap();
    std::fs::write(&schema_path, "{not-json").unwrap();

    let mut config = AppConfig::default();
    config.security.auth_jwt_secret = Some(String::new());
    config.security.auth_issuer = Some(ISSUER.to_string());
    config.security.auth_audience = Some(AUDIENCE.to_string());
    config.security.authorization_policy_path = Some(policy_path.to_string_lossy().into_owned());
    config.security.authorization_schema_path = Some(schema_path.to_string_lossy().into_owned());
    tmp.apply(&mut config);
    assert!(
        bootstrap(
            &config,
            BootstrapConfig {
                register_iam_schema: false,
                schema_version: None,
                validate_schemas: false,
            },
        )
        .await
        .is_err()
    );

    config.security.auth_jwt_secret = Some(String::from_utf8(SECRET.to_vec()).unwrap());
    assert!(
        bootstrap(
            &config,
            BootstrapConfig {
                register_iam_schema: false,
                schema_version: None,
                validate_schemas: false,
            },
        )
        .await
        .is_err(),
        "invalid schema must fail bootstrap"
    );
}

#[tokio::test]
async fn iam_creation_uses_the_same_production_schema() {
    let (app, _tmp) = production_app().await;
    let alice = token(
        "hrn:hodei:iam::acme:User/alice",
        "acme",
        AUDIENCE,
        4_000_000_000,
    );
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/iam/policies",
        Some(&alice),
        Some(json!({
            "policy_id": "outside-schema",
            "policy_content": "permit(principal, action == Nope::Action::\"Bogus\", resource);"
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "schema must reject: {body:?}"
    );
}

#[tokio::test]
async fn short_hs256_secret_fails_bootstrap() {
    let tmp = Workdir::new();
    let policy_path = tmp.path().join("policies.cedar");
    let schema_path = tmp.path().join("schema.json");
    std::fs::write(&policy_path, POLICY).unwrap();
    std::fs::write(&schema_path, SCHEMA).unwrap();

    let mut config = AppConfig::default();
    config.security.admin_api_enabled = true;
    config.security.auth_jwt_secret = Some("too-short-hs256-secret-31-bytes".to_string());
    config.security.auth_issuer = Some(ISSUER.to_string());
    config.security.auth_audience = Some(AUDIENCE.to_string());
    config.security.authorization_policy_path = Some(policy_path.to_string_lossy().into_owned());
    config.security.authorization_schema_path = Some(schema_path.to_string_lossy().into_owned());
    tmp.apply(&mut config);

    let err = bootstrap(
        &config,
        BootstrapConfig {
            register_iam_schema: false,
            schema_version: None,
            validate_schemas: false,
        },
    )
    .await
    .err()
    .expect("short HS256 secret must fail bootstrap");
    assert!(
        err.to_string().contains("32 bytes"),
        "unexpected error: {err}"
    );
}

mod partial_iam_permissions {
    use super::{AUDIENCE, ISSUER, SCHEMA, TEST_JWKS, request, rs256_token};
    use async_trait::async_trait;
    use axum::http::StatusCode;
    use cedar_policy::{Entities, Schema};
    use hodei_artifacts_api::{
        AppConfig, app_state::AppState, auth::JwtAuthenticator, authorization::SharedAuthorizer,
        composition_root::CompositionRoot, router::build_router,
    };
    use hodei_authz::{cedar::CedarAuthorizer, hrn_mapper::HrnCedarMapper};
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
    use serde_json::json;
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

    fn partial_permissions_app(storage: Arc<MemoryIamStorage>) -> axum::Router {
        let policy = r#"permit(
            principal == Iam::User::"hrn:hodei:iam::acme:User/alice",
            action == Admin::Action::"AccessAdminApi",
            resource == Admin::Adminapi::"hrn:hodei:admin:global:acme:adminapi/post-iam-policies"
        );"#;
        let cedar = CedarAuthorizer::from_policies(
            policy,
            Entities::empty(),
            Arc::new(HrnCedarMapper),
            Schema::from_json_str(SCHEMA).unwrap(),
        )
        .unwrap();
        let root = CompositionRoot::production_with_authoritative_schema(
            storage.clone(),
            storage,
            Some(SCHEMA_ID.into()),
        );
        let state = AppState::from_composition_root("test".into(), root)
            .with_authenticator(Arc::new(JwtAuthenticator::from_jwks(
                serde_json::from_str(TEST_JWKS).unwrap(),
                ISSUER.into(),
                AUDIENCE.into(),
            )))
            .with_authorization(Arc::new(SharedAuthorizer::new(Arc::new(cedar))));
        let mut config = AppConfig::default();
        config.security.admin_api_enabled = true;
        build_router(state, &config)
    }

    #[tokio::test]
    async fn real_jwt_and_cedar_allow_create_without_list_over_memory_storage() {
        let storage = Arc::new(MemoryIamStorage::default());
        let app = partial_permissions_app(storage.clone());
        let alice = rs256_token(
            "hrn:hodei:iam::acme:User/alice",
            "acme",
            AUDIENCE,
            4_000_000_000,
        );
        let path = "/api/v1/iam/policies";
        let content =
            "permit(principal, action == Artifacts::Action::\"ReadRepository\", resource);";
        let payload = json!({
            "policy_id": "partial-access",
            "policy_content": content,
            "description": "Created without list permission",
            "attached_principals": ["hrn:hodei:iam::acme:User/alice"]
        });

        let (status, _) = request(&app, "GET", path, Some(&alice), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(storage.list_calls.load(Ordering::SeqCst), 0);
        assert!(storage.writes.lock().unwrap().is_empty());

        let (status, body) = request(&app, "POST", path, Some(&alice), Some(payload.clone())).await;
        assert_eq!(status, StatusCode::OK, "create: {body:?}");
        assert_eq!(body["hrn"], "hrn:hodei:iam::acme:Policy/partial-access");
        assert_eq!(body["content"], content);
        assert_eq!(body["description"], payload["description"]);
        assert_eq!(body["attached_principals"], payload["attached_principals"]);
        assert_eq!(storage.schema_reads.load(Ordering::SeqCst), 1);
        let stored_before_refresh = {
            let writes = storage.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            let mut expected = payload.clone();
            expected["policy_id"] = json!("acme~partial-access");
            let stored = serde_json::to_value(&writes[0]).unwrap();
            assert_eq!(stored, expected);
            stored
        };

        let (status, _) = request(&app, "GET", path, Some(&alice), None).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "refresh must remain independently denied"
        );
        assert_eq!(storage.list_calls.load(Ordering::SeqCst), 0);

        let wrong_audience = rs256_token(
            "hrn:hodei:iam::acme:User/alice",
            "acme",
            "other-audience",
            4_000_000_000,
        );
        let mut second_payload = payload;
        second_payload["policy_id"] = json!("invalid-jwt-write");
        let (status, _) = request(
            &app,
            "POST",
            path,
            Some(&wrong_audience),
            Some(second_payload),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let writes = storage.writes.lock().unwrap();
        assert_eq!(writes.len(), 1, "refresh and invalid JWT must not write");
        assert_eq!(
            serde_json::to_value(&writes[0]).unwrap(),
            stored_before_refresh
        );
        assert_eq!(storage.schema_reads.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn jwks_rejects_unknown_and_missing_kid_over_http() {
    let (app, _tmp) = production_jwks_app().await;

    let mut unknown_kid_header = Header::new(Algorithm::RS256);
    unknown_kid_header.kid = Some("nonexistent-kid".to_string());
    let unknown_kid_token = encode(
        &unknown_kid_header,
        &Claims {
            sub: "hrn:hodei:iam::acme:User/alice".to_string(),
            account: "acme".to_string(),
            exp: 4_000_000_000,
            iss: ISSUER.to_string(),
            aud: AUDIENCE.to_string(),
        },
        &EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY.as_bytes()).expect("rsa key"),
    )
    .expect("token");
    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/schemas/load",
        Some(&unknown_kid_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let missing_kid_header = Header::new(Algorithm::RS256);
    let missing_kid_token = encode(
        &missing_kid_header,
        &Claims {
            sub: "hrn:hodei:iam::acme:User/alice".to_string(),
            account: "acme".to_string(),
            exp: 4_000_000_000,
            iss: ISSUER.to_string(),
            aud: AUDIENCE.to_string(),
        },
        &EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY.as_bytes()).expect("rsa key"),
    )
    .expect("token");
    let (status, _) = request(
        &app,
        "GET",
        "/api/v1/schemas/load",
        Some(&missing_kid_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// HSP-597 control (AC3): the real published mapper accepts the
/// canonical lower-case `adminapi` segment the gate builds and
/// keeps rejecting non-canonical upper-case resource types,
/// legacy `AdminApi` included. The rejection lives in
/// hodei-authz and this rename does not relax it.
#[test]
fn real_mapper_accepts_adminapi_and_keeps_rejecting_uppercase_types() {
    use hodei_authz::{hodei_hrn::Hrn, hrn_mapper::HrnCedarMapper};

    let canonical: Hrn = "hrn:hodei:admin:global:acme:adminapi/post-iam-policies"
        .parse()
        .expect("canonical admin HRN parses");
    let uid = HrnCedarMapper::hrn_to_uid(&canonical).expect("mapper accepts adminapi");
    assert_eq!(
        uid.to_string(),
        r#"Admin::Adminapi::"hrn:hodei:admin:global:acme:adminapi/post-iam-policies""#
    );

    for legacy in [
        "hrn:hodei:admin:global:acme:AdminApi/post-iam-policies",
        "hrn:hodei:admin:global:acme:FooBar/post-iam-policies",
    ] {
        let hrn: Hrn = legacy.parse().expect("legacy HRN parses as HRN");
        assert!(
            HrnCedarMapper::hrn_to_uid(&hrn).is_err(),
            "mapper must keep rejecting {legacy}"
        );
    }
}
