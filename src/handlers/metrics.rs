//! Administrative, process-local readings of the composed data-plane sources.

#[cfg(test)]
mod snapshot_pull_tests {
    use async_trait::async_trait;
    use axum::{body::Body, http::{Request, StatusCode}};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    const SECRET: &[u8] = b"snapshot-test-secret-with-at-least-32-bytes";

    fn token() -> String {
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &json!({"sub": "hrn:hodei:iam::acme:User/alice", "account": "acme",
                "iss": "snapshot-fixture", "aud": "snapshot-pull", "exp": 4000000000u64}),
            &jsonwebtoken::EncodingKey::from_secret(SECRET),
        ).unwrap()
    }

    async fn request(state: crate::AppState, enabled: bool, credential: Option<&str>) -> (StatusCode, Value) {
        let mut config = crate::AppConfig::default();
        config.security.admin_api_enabled = enabled;
        let app = crate::router::build_router(state, &config);
        let mut request = Request::builder().uri("/api/v1/metrics");
        if let Some(credential) = credential {
            request = request.header("authorization", format!("Bearer {credential}"));
        }
        let response = app.oneshot(request.body(Body::empty()).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 65536).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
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


    const SCHEMA: &str = r#"{"Iam":{"entityTypes":{"User":{}},"actions":{}},"Admin":{"entityTypes":{"AdminApi":{}},"actions":{"AccessAdminApi":{"appliesTo":{"principalTypes":["Iam::User"],"resourceTypes":["Admin::AdminApi"]}}}}}"#;

    fn state(policy: Option<&str>) -> crate::AppState {
        let storage = Arc::new(MemoryIamStorage::default());
        let root = crate::composition_root::CompositionRoot::production(storage.clone(), storage);
        let state = crate::AppState::from_composition_root("test".into(), root);
        let Some(policy) = policy else { return state; };
        let cedar = hodei_authz::cedar::CedarAuthorizer::from_policies(
            policy, cedar_policy::Entities::empty(), Arc::new(hodei_authz::hrn_mapper::HrnCedarMapper),
            cedar_policy::Schema::from_json_str(SCHEMA).unwrap(),
        ).unwrap();
        state.with_authenticator(Arc::new(crate::auth::JwtAuthenticator::new(
            SECRET, "snapshot-fixture".into(), "snapshot-pull".into(),
        ).unwrap())).with_authorization(Arc::new(crate::authorization::SharedAuthorizer::new(Arc::new(cedar))))
    }

    const EXACT: &str = r#"permit(principal, action == Admin::Action::"AccessAdminApi", resource == Admin::AdminApi::"hrn:hodei:admin:global:acme:AdminApi/get-metrics");"#;
    const OTHER: &str = r#"permit(principal, action == Admin::Action::"AccessAdminApi", resource == Admin::AdminApi::"hrn:hodei:admin:global:acme:AdminApi/get-schemas-load");"#;

    #[tokio::test]
    async fn metrics_require_opt_in_complete_authentication_and_exact_cedar_permission() {
        // JWT verification, Cedar and the production router are real; only storage is in memory.
        let token = token();
        assert_eq!(request(state(Some(EXACT)), false, Some(&token)).await.0, StatusCode::FORBIDDEN);
        assert_eq!(request(state(None), true, Some(&token)).await.0, StatusCode::FORBIDDEN);
        assert_eq!(request(state(Some(EXACT)), true, None).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(request(state(Some(EXACT)), true, Some("invalid")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(request(state(Some("")), true, Some(&token)).await.0, StatusCode::FORBIDDEN);
        assert_eq!(request(state(Some(OTHER)), true, Some(&token)).await.0, StatusCode::FORBIDDEN);
        let (status, body) = request(state(Some(EXACT)), true, Some(&token)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["scope"], "process");
        assert_eq!(body["proxy"]["status"], "not_configured");
        assert!(body["proxy"].get("counters").is_none());
        assert_eq!(body["s3"]["status"], "not_measured");
        assert_eq!(body["ledger"]["status"], "not_measured");
    }

    struct UnusedLedger;

    #[async_trait]
    impl hodei_catalog::ProvenanceLedger for UnusedLedger {
        async fn record(&self, _: &hodei_catalog::ProvenanceReceipt) -> Result<(), hodei_catalog::CatalogError> {
            panic!("offline absence must not record a receipt")
        }

        async fn receipts_of(&self, _: &str, _: &str, _: &str) -> Result<Vec<hodei_catalog::ProvenanceReceipt>, hodei_catalog::CatalogError> {
            panic!("an absent asset has no receipts to read")
        }
    }

    #[tokio::test]
    async fn instrumented_offline_resolution_is_published_without_network_or_identity_labels() {
        use hodei_catalog::{DigestScope, RepositoryConfig, RepositoryDescriptor, RepositoryFormat, RepositoryMode};
        let fetcher = crate::proxy::fetch::ProxyFetcher::new(
            crate::proxy::egress::EgressPolicy::default(), crate::proxy::fetch::FetchLimits::default(), 4,
        ).with_offline(true);
        let plane = Arc::new(crate::proxy::ProxyPlane::new(fetcher, Arc::new(UnusedLedger)));
        let catalog = Arc::new(crate::upload_budget::test_support::InMemoryCatalog::default());
        let state = state(Some(EXACT)).with_proxy_plane(plane.clone())
            .with_catalog(catalog.clone(), catalog)
            .with_content_store(Arc::new(hodei_hub::blob::InMemoryBlobStore::empty()));
        let repository = RepositoryDescriptor {
            hrn: Hrn::from_string("hrn:hodei:artifacts:eu:acme:repository/private-repo").unwrap(),
            account: "acme".into(), repo_key: "private-repo".into(), format: RepositoryFormat::Raw,
            mode: RepositoryMode::Proxy,
            config: RepositoryConfig { version: 1, digest_scope: DigestScope::Global,
                config_settings: json!({"proxy": {"upstream": {"id": "private-upstream", "url": "https://private.invalid/releases/", "scopes": ["private/"]}}}) },
            created_at: chrono::Utc::now(), updated_at: chrono::Utc::now(),
        };
        assert!(hodei_catalog::UpstreamConfig::of(&repository.config).unwrap().is_some());
        let token = token();
        let before = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(before["proxy"]["status"], "configured");
        assert_eq!(before["proxy"]["counters"]["offline_misses"], 0);
        let result = crate::resolution::the_proxy_asset_as(&state, "acme", "private-actor", &repository,
            "private/missing.bin", None, None, "private-correlation").await;
        assert!(matches!(result, Err(crate::resolution::ResolutionError::Offline(_))));
        let after = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(plane.metrics.snapshot().offline_misses, 1);
        assert_eq!(after["proxy"]["counters"]["offline_misses"], 1);
        assert_eq!(after["proxy"]["counters"]["upstream_requests"], 0);
        assert_eq!(after["observation_epoch"], before["observation_epoch"]);
        assert_eq!(after["proxy"]["counters"].as_object().unwrap().len(), 12);
        let encoded = after.to_string();
        for private in ["acme", "private-repo", "private-upstream", "private.invalid", "private-actor", "private-correlation", "missing.bin", &token] {
            assert!(!encoded.contains(private));
        }
        // A fresh composition can observe an existing plane; it must not reset its counters.
        let recomposed = self::state(Some(EXACT)).with_proxy_plane(plane);
        let other = request(recomposed, true, Some(&token)).await.1;
        assert_ne!(other["observation_epoch"], after["observation_epoch"]);
        assert_eq!(other["proxy"]["counters"]["offline_misses"], 1);
    }

    #[tokio::test]
    async fn budget_reads_change_with_real_admission_and_restore_after_release() {
        let state = state(Some(EXACT));
        let token = token();
        let before = request(state.clone(), true, Some(&token)).await.1;
        let lease = state.upload_budget.acquire(1024).await.unwrap();
        let during = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(during["budget"]["measured"]["available_pool_bytes"].as_u64().unwrap() + 1024,
            before["budget"]["measured"]["available_pool_bytes"].as_u64().unwrap());
        assert_eq!(during["budget"]["measured"]["available_upload_slots"].as_u64().unwrap() + 1,
            before["budget"]["measured"]["available_upload_slots"].as_u64().unwrap());
        drop(lease);
        let after = request(state.clone(), true, Some(&token)).await.1;
        assert_eq!(before["budget"], after["budget"]);
        assert_eq!(before["observation_epoch"], during["observation_epoch"]);
        assert_eq!(before["observation_epoch"], after["observation_epoch"]);
        let other = request(self::state(Some(EXACT)), true, Some(&token)).await.1;
        assert_ne!(before["observation_epoch"], other["observation_epoch"]);
    }
}
