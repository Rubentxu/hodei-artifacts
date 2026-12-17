//! What one account has, said to its owner and to nobody else.
//!
//! The quota is a gate, and a gate that refuses without saying why is a
//! mystery, not a contract. This endpoint is the saying: the stored
//! bytes, the bytes reserved by uploads in flight, the number of active
//! uploads and the limits the deployment declared — for the **caller's
//! own account**, read through the verified context. There is no route
//! to another account and no parameter to name one: what the ledger of
//! someone else holds is not this caller's to know.
//!
//! # What the numbers are
//!
//! The answer names the **kind** of every number it carries, because
//! they are not the same kind of thing:
//!
//! - The **stored bytes** are the authority's, when the deployment has
//!   one: the graph keeps them, every replica of the deployment reads
//!   the same ones, and they survive a restart. Without an authority
//!   there is no durable accounting at all, and the endpoint says so
//!   instead of presenting a local counter as one.
//! - The **bytes in flight** and the **active uploads** are the
//!   session counters of the process: rate shaping, best-effort, and
//!   forgotten by a restart. They are not accounting, and they are not
//!   presented as accounting.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::app_state::AppState;
use crate::handlers::{error_body, the_context};

/// What can fail when the usage is asked for.
#[derive(Debug)]
pub enum UsageApiError {
    /// The request could not be authenticated.
    Unauthorized,
    /// The service cannot answer.
    Unavailable,
}

impl IntoResponse for UsageApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                error_body("unauthenticated", "unauthorized"),
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                error_body("unavailable", "the usage is not available"),
            ),
        };
        let mut response = (status, body).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

impl From<crate::handlers::Authentication> for UsageApiError {
    fn from(error: crate::handlers::Authentication) -> Self {
        match error {
            crate::handlers::Authentication::Unauthorized => Self::Unauthorized,
            crate::handlers::Authentication::Unavailable => Self::Unavailable,
        }
    }
}

/// The usage observations of the verified caller's own account.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountUsage {
    /// The account taken from the verified principal, never from request parameters.
    pub account: String,
    /// Stored bytes from the configured authority, or the local shaping ledger.
    pub stored_bytes: u64,
    /// In-flight bytes from the configured authority, or the local shaping ledger.
    pub in_flight_bytes: u64,
    /// Active uploads from the configured authority, or the local shaping ledger.
    pub active_uploads: usize,
    /// Limits declared by the deployment, not by an observed ledger snapshot.
    pub limits: AccountUsageLimits,
    /// The provenance of the selected counters and the separate local session count.
    pub accounting: AccountUsageAccounting,
    /// The existing explanation of the configured accounting source.
    pub note: String,
}

/// The deployment's limits, including explicit nulls for unconfigured limits.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountUsageLimits {
    /// The configured stored-byte ceiling, or null when unconfigured.
    #[schema(required = true)]
    pub max_stored_bytes_per_account: Option<u64>,
    /// The configured concurrent-upload ceiling, or null when unconfigured.
    #[schema(required = true)]
    pub max_concurrent_uploads_per_account: Option<usize>,
    /// The deployment's retry hint in seconds.
    pub retry_after_secs: u64,
}

/// The sources of the account observations; the reads are not an atomic snapshot.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountUsageAccounting {
    /// The selected stored-byte observation and its configured limit.
    pub durable_storage: AccountStoredUsage,
    /// The selected in-flight observation.
    pub in_flight: AccountInFlightUsage,
    /// The process's separate session observation, even when an authority is present.
    pub session_counters: AccountSessionUsage,
}

/// The selected stored-byte observation and the provider-presence flag.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountStoredUsage {
    /// The provider's name, or in-process when no provider is configured.
    pub authority: String,
    /// Whether a provider is configured; not independent proof of physical durability.
    pub durable: bool,
    /// Stored bytes selected from the provider or the local shaping ledger.
    pub stored_bytes: u64,
    /// The deployment's stored-byte ceiling, or an explicit null.
    #[schema(required = true)]
    pub limit: Option<u64>,
}

/// The selected in-flight observation and the provider-presence flag.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountInFlightUsage {
    /// The provider's name, or in-process when no provider is configured.
    pub authority: String,
    /// Whether a provider is configured; not independent proof of physical durability.
    pub durable: bool,
    /// In-flight bytes selected from the provider or the local shaping ledger.
    pub bytes: u64,
}

/// The separate process-local session count and its explanation.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct AccountSessionUsage {
    /// The local observation source, currently in-process.
    pub authority: String,
    /// The local observation's flag, currently false.
    pub durable: bool,
    /// Active uploads in the local shaping ledger, not the provider's observation.
    pub active_uploads: usize,
    /// The existing explanation of the local counter's scope.
    pub note: String,
}

/// `GET /api/v1/account/usage`
///
/// The ledger of the caller's own account, as it is now: a deployment
/// without quotas says so with nulls instead of inventing limits, and
/// an account that has never uploaded reads zeros instead of a 404 —
/// having nothing is an answer, not an absence.
///
/// Reads the verified account without a resource authorization request. Returns
/// JSON observations or a plain-text JSON error with a Bearer challenge for an
/// invalid credential (401), or service unavailability (503). It does not admit
/// uploads or change their accounting.
#[utoipa::path(
    get,
    path = "/api/v1/account/usage",
    tag = "account-usage",
    summary = "Consultar el uso de la cuenta del solicitante",
    description = "Requiere una credencial Bearer verificada, no un permiso Cedar ni un parámetro de cuenta. Lee los límites configurados y selecciona los contadores superiores de la autoridad configurada o, si no existe, del registro local de regulación de carga. Los contadores de sesión siguen siendo locales al proceso. Los indicadores durable reflejan la presencia de un proveedor, no una verificación independiente de durabilidad física ni garantías de facturación. Las lecturas son secuenciales, no una instantánea atómica. Los límites no configurados se emiten como null; una cuenta sin actividad devuelve observaciones con valor cero.",
    security(("bearer_auth" = [])),
    responses(
        (status = 200, description = "Observaciones de la cuenta del solicitante verificado y límites configurados.", body = AccountUsage, content_type = "application/json"),
        (status = 401, description = "Credencial ausente o inválida. El cuerpo de texto plano contiene JSON con error unauthenticated y message unauthorized.", body = String, content_type = "text/plain; charset=utf-8", headers(("WWW-Authenticate" = String, description = "Desafío de autenticación Bearer"))),
        (status = 503, description = "El proveedor de autenticación o la autoridad de cuotas no pudo responder. El cuerpo de texto plano contiene JSON con error unavailable y message the usage is not available.", body = String, content_type = "text/plain; charset=utf-8")
    )
)]
pub async fn get_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<AccountUsage>, UsageApiError> {
    let context = the_context(&state, &headers).await?;
    let account = context.account().as_str();
    let limits = state.quota.limits();
    // The shaping device: the session counters of this process.
    let shaping = state.quota.usage(account);
    // The authority: the durable accounting, when the deployment has
    // one. An authority that cannot answer is a `503`: the deployment
    // does not know what the account has stored, and it does not answer
    // with a local guess.
    let durable = state
        .quota
        .durable_usage(account)
        .await
        .map_err(|_| UsageApiError::Unavailable)?;
    let authority = state.quota.the_authority_name();
    // The numbers the caller reads are the authority's when there is
    // one: the local counter is a rate-shaping observation, and it is
    // not what the account has stored.
    let (stored_bytes, in_flight_bytes, active_uploads) = match &durable {
        Some(observed) => (
            observed.stored_bytes,
            observed.in_flight_bytes,
            observed.active_uploads,
        ),
        None => (
            shaping.stored_bytes,
            shaping.in_flight_bytes,
            shaping.active_uploads,
        ),
    };
    let durable_authority = authority.unwrap_or("in-process");
    let note = match authority {
        Some(name) => format!(
            "the stored bytes and the bytes in flight are kept by '{name}': they survive a \
             restart and every replica of the deployment reads the same ones; the session \
             counters are this process's rate shaping"
        ),
        None => "this deployment has no durable quota authority: the ledger is in memory and \
                 rate-shaping, a restart forgets it, and it is not a billing book"
            .to_string(),
    };
    Ok(Json(AccountUsage {
        account: account.to_owned(),
        stored_bytes,
        in_flight_bytes,
        active_uploads,
        limits: AccountUsageLimits {
            max_stored_bytes_per_account: limits.max_stored_bytes_per_account,
            max_concurrent_uploads_per_account: limits.max_concurrent_uploads_per_account,
            retry_after_secs: limits.retry_after_secs,
        },
        accounting: AccountUsageAccounting {
            durable_storage: AccountStoredUsage {
                authority: durable_authority.to_owned(),
                durable: authority.is_some(),
                stored_bytes,
                limit: limits.max_stored_bytes_per_account,
            },
            in_flight: AccountInFlightUsage {
                authority: durable_authority.to_owned(),
                durable: authority.is_some(),
                bytes: in_flight_bytes,
            },
            session_counters: AccountSessionUsage {
                authority: "in-process".to_owned(),
                durable: false,
                active_uploads: shaping.active_uploads,
                note: "the counters of this process: rate shaping, not accounting".to_owned(),
            },
        },
        note,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use hodei_catalog::RepositoryFormat;
    use tower::ServiceExt;

    use super::*;
    use crate::quota::{
        QuotaAuthorityFailure, QuotaLimits, QuotaRefusal, QuotaUsage, StoredBytesAuthority,
    };
    use crate::upload_budget::{UploadBudgetLimits, test_support::UploadTestHarness};

    /// The authority of the test: the durable counters of the accounts,
    /// in memory. What the test measures is the **shape of the answer**,
    /// and the shape does not depend on the engine that holds the
    /// counters.
    #[derive(Debug, Default)]
    struct TheAuthority {
        stored: Mutex<HashMap<String, u64>>,
        limit: Option<u64>,
        observations: HashMap<String, QuotaUsage>,
        unavailable: bool,
    }

    #[async_trait]
    impl StoredBytesAuthority for TheAuthority {
        async fn reserve(
            &self,
            account: &str,
            _ticket: &str,
            declared: Option<u64>,
        ) -> Result<u64, QuotaAuthorityFailure> {
            let stored = self.stored.lock().expect("the counters");
            let current = stored.get(account).copied().unwrap_or(0);
            let wanted = declared.unwrap_or(0);
            if self.limit.is_some_and(|limit| current + wanted > limit) {
                return Err(QuotaAuthorityFailure::Refused(QuotaRefusal::StorageOver {
                    retry_after_secs: 1,
                }));
            }
            Ok(wanted)
        }

        async fn pin(
            &self,
            _account: &str,
            _ticket: &str,
            _total_so_far: u64,
        ) -> Result<(), QuotaAuthorityFailure> {
            Ok(())
        }

        async fn consume(
            &self,
            account: &str,
            _ticket: &str,
            stored_new_bytes: u64,
        ) -> Result<(), QuotaAuthorityFailure> {
            let mut stored = self.stored.lock().expect("the counters");
            *stored.entry(account.to_string()).or_insert(0) += stored_new_bytes;
            Ok(())
        }

        async fn release(
            &self,
            _account: &str,
            _ticket: &str,
        ) -> Result<(), QuotaAuthorityFailure> {
            Ok(())
        }

        async fn observe(&self, account: &str) -> Result<QuotaUsage, QuotaAuthorityFailure> {
            if self.unavailable {
                return Err(QuotaAuthorityFailure::Unavailable("offline".into()));
            }
            if let Some(observation) = self.observations.get(account) {
                return Ok(observation.clone());
            }
            let stored = self.stored.lock().expect("the counters");
            Ok(QuotaUsage {
                stored_bytes: stored.get(account).copied().unwrap_or(0),
                in_flight_bytes: 0,
                active_uploads: 0,
                limits: QuotaLimits::default(),
            })
        }

        fn the_name(&self) -> &'static str {
            "the-test-authority"
        }
    }

    /// The usage of the caller's own account, as the endpoint answers it.
    async fn the_usage(harness: &UploadTestHarness) -> serde_json::Value {
        let response = harness
            .router
            .clone()
            .oneshot(
                Request::get("/api/v1/account/usage")
                    .header("authorization", "Bearer test-token")
                    .body(Body::empty())
                    .expect("the request"),
            )
            .await
            .expect("the endpoint answers");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("the body answers");
        serde_json::from_slice(&bytes).expect("the body is JSON")
    }

    struct UsageAuthenticator;

    #[async_trait]
    impl hodei_authz::PrincipalAuthenticator for UsageAuthenticator {
        async fn authenticate(
            &self,
            credentials: &hodei_authz::Credentials,
        ) -> Result<hodei_authz::PrincipalClaims, hodei_authz::AuthenticationError> {
            use hodei_authz::{
                AccountId, AuthenticationError, Credentials, PrincipalClaims, PrincipalId,
            };
            let Credentials::Bearer(token) = credentials else {
                return Err(AuthenticationError::InvalidCredentials);
            };
            let account = match token.as_str() {
                "alice" => "acme",
                "bob" => "other",
                "offline" => {
                    return Err(AuthenticationError::ProviderUnavailable("offline".into()));
                }
                _ => return Err(AuthenticationError::InvalidCredentials),
            };
            Ok(PrincipalClaims::new(
                PrincipalId::new(format!("hrn:hodei:iam::{account}:User/reader")).unwrap(),
                AccountId::new(account).unwrap(),
            ))
        }
    }

    struct NoAuthorizationExpected(Arc<AtomicUsize>);

    impl crate::authorization::AuthorizerPort for NoAuthorizationExpected {
        fn authorize(
            &self,
            _request: &hodei_authz::AuthorizationRequest,
        ) -> hodei_authz::AuthorizationOutcome {
            self.0.fetch_add(1, Ordering::SeqCst);
            panic!("account usage must not consult the resource authorizer")
        }
    }

    fn usage_harness(
        authority: Option<Arc<dyn StoredBytesAuthority>>,
        authorization_calls: Arc<AtomicUsize>,
    ) -> UploadTestHarness {
        UploadTestHarness::new_wired(
            RepositoryFormat::Raw,
            "usage",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024 * 1024),
            QuotaLimits::default(),
            move |state| {
                let state = state
                    .with_authenticator(Arc::new(UsageAuthenticator))
                    .with_authorization(Arc::new(NoAuthorizationExpected(authorization_calls)));
                match authority {
                    Some(authority) => state.with_quota_authority(
                        QuotaLimits {
                            max_stored_bytes_per_account: Some(2000),
                            max_concurrent_uploads_per_account: Some(3),
                            retry_after_secs: 42,
                        },
                        authority,
                    ),
                    None => state,
                }
            },
        )
    }

    async fn usage_response(
        harness: &UploadTestHarness,
        path: &str,
        token: Option<&str>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut request = Request::get(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = harness
            .router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }

    fn expected_usage(
        account: &str,
        stored: u64,
        in_flight: u64,
        active: usize,
        local_active: usize,
        durable: bool,
    ) -> serde_json::Value {
        let authority = if durable {
            "the-test-authority"
        } else {
            "in-process"
        };
        let note = if durable {
            "the stored bytes and the bytes in flight are kept by 'the-test-authority': they survive a restart and every replica of the deployment reads the same ones; the session counters are this process's rate shaping"
        } else {
            "this deployment has no durable quota authority: the ledger is in memory and rate-shaping, a restart forgets it, and it is not a billing book"
        };
        serde_json::json!({
            "account": account,
            "stored_bytes": stored,
            "in_flight_bytes": in_flight,
            "active_uploads": active,
            "limits": {
                "max_stored_bytes_per_account": if durable { Some(2000) } else { None },
                "max_concurrent_uploads_per_account": if durable { Some(3) } else { None },
                "retry_after_secs": if durable { 42 } else { 1 },
            },
            "accounting": {
                "durable_storage": {
                    "authority": authority, "durable": durable,
                    "stored_bytes": stored, "limit": if durable { Some(2000) } else { None },
                },
                "in_flight": { "authority": authority, "durable": durable, "bytes": in_flight },
                "session_counters": {
                    "authority": "in-process", "durable": false, "active_uploads": local_active,
                    "note": "the counters of this process: rate shaping, not accounting",
                },
            },
            "note": note,
        })
    }

    fn assert_usage_schema(
        document: &serde_json::Value,
        schema: &serde_json::Value,
        value: &serde_json::Value,
    ) {
        if let Some(reference) = schema["$ref"].as_str() {
            assert_usage_schema(document, document.pointer(&reference[1..]).unwrap(), value);
            return;
        }
        let types = match &schema["type"] {
            serde_json::Value::String(kind) => vec![kind.as_str()],
            serde_json::Value::Array(types) => {
                types.iter().map(|kind| kind.as_str().unwrap()).collect()
            }
            _ => panic!("missing concrete schema type: {schema}"),
        };
        let kind = match value {
            serde_json::Value::Null => "null",
            serde_json::Value::Bool(_) => "boolean",
            serde_json::Value::Number(number) => {
                assert!(
                    number.as_u64().is_some(),
                    "usage counters must be unsigned integers"
                );
                "integer"
            }
            serde_json::Value::String(_) => "string",
            serde_json::Value::Object(_) => "object",
            _ => panic!("unexpected usage value: {value}"),
        };
        assert!(types.contains(&kind), "{value} does not match {schema}");
        if let Some(object) = value.as_object() {
            let properties = schema["properties"].as_object().unwrap();
            assert_eq!(
                object.len(),
                properties.len(),
                "complete HTTP object must be documented"
            );
            let required = schema["required"]
                .as_array()
                .expect("emitted fields must be required");
            for (name, value) in object {
                assert!(
                    required.iter().any(|field| field == name),
                    "{name} is always emitted"
                );
                assert_usage_schema(
                    document,
                    properties.get(name).expect("documented property"),
                    value,
                );
            }
        }
    }

    #[tokio::test]
    async fn account_usage_http_controls_then_served_contract() {
        const PATH: &str = "/api/v1/account/usage";
        let authorization_calls = Arc::new(AtomicUsize::new(0));
        let local = usage_harness(None, authorization_calls.clone());
        let mut samples = Vec::new();
        let (status, headers, bytes) = usage_response(&local, PATH, Some("alice")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value, expected_usage("acme", 0, 0, 0, 0, false));
        samples.push(value);
        let _local_ticket = local.state.quota.begin("acme", Some(13)).await.unwrap();
        let (status, headers, bytes) = usage_response(&local, PATH, Some("alice")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value, expected_usage("acme", 0, 13, 1, 1, false));
        samples.push(value);

        let poisoned_limits = QuotaLimits {
            max_stored_bytes_per_account: Some(9999),
            max_concurrent_uploads_per_account: Some(999),
            retry_after_secs: 999,
        };
        let authority = Arc::new(TheAuthority {
            observations: HashMap::from([
                (
                    "acme".into(),
                    QuotaUsage {
                        stored_bytes: 600,
                        in_flight_bytes: 77,
                        active_uploads: 9,
                        limits: poisoned_limits.clone(),
                    },
                ),
                (
                    "other".into(),
                    QuotaUsage {
                        stored_bytes: 901,
                        in_flight_bytes: 22,
                        active_uploads: 4,
                        limits: poisoned_limits,
                    },
                ),
            ]),
            ..Default::default()
        });
        let durable = usage_harness(Some(authority), authorization_calls.clone());
        let _durable_ticket = durable.state.quota.begin("acme", Some(13)).await.unwrap();
        for (token, expected) in [
            ("alice", expected_usage("acme", 600, 77, 9, 1, true)),
            ("bob", expected_usage("other", 901, 22, 4, 0, true)),
        ] {
            let (status, headers, bytes) = usage_response(&durable, PATH, Some(token)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers[header::CONTENT_TYPE], "application/json");
            let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value, expected);
            samples.push(value);
        }
        let broken = usage_harness(
            Some(Arc::new(TheAuthority {
                unavailable: true,
                ..Default::default()
            })),
            authorization_calls.clone(),
        );
        for (harness, token, expected_status, expected_error) in [
            (
                &local,
                None,
                StatusCode::UNAUTHORIZED,
                serde_json::json!({"error":"unauthenticated", "message":"unauthorized"}),
            ),
            (
                &local,
                Some("invalid"),
                StatusCode::UNAUTHORIZED,
                serde_json::json!({"error":"unauthenticated", "message":"unauthorized"}),
            ),
            (
                &local,
                Some("offline"),
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error":"unavailable", "message":"the usage is not available"}),
            ),
            (
                &broken,
                Some("alice"),
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error":"unavailable", "message":"the usage is not available"}),
            ),
        ] {
            let (status, headers, bytes) = usage_response(harness, PATH, token).await;
            assert_eq!(status, expected_status);
            assert_eq!(headers[header::CONTENT_TYPE], "text/plain; charset=utf-8");
            assert_eq!(
                headers
                    .get(header::WWW_AUTHENTICATE)
                    .map(|h| h.to_str().unwrap()),
                (status == StatusCode::UNAUTHORIZED).then_some("Bearer")
            );
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                expected_error
            );
        }
        assert_eq!(
            authorization_calls.load(Ordering::SeqCst),
            0,
            "the completed HTTP controls must not consult the resource authorizer"
        );
        println!(
            "HTTP controls complete: local/durable objects, account isolation, limits, auth, authority failure, media and no Cedar"
        );

        let (status, headers, bytes) =
            usage_response(&local, crate::openapi::DOCUMENT_URL, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/json");
        assert_eq!(bytes, crate::openapi::SERVED_DOCUMENT);
        let document: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let operation = &document["paths"][PATH]["get"];
        assert!(
            operation.is_object(),
            "GET account usage is absent from the served contract after passing HTTP controls"
        );
        assert!(operation.get("requestBody").is_none());
        assert!(
            operation
                .get("parameters")
                .is_none_or(|p| p.as_array().unwrap().is_empty())
        );
        assert_eq!(
            operation["security"],
            serde_json::json!([{"bearer_auth":[]}])
        );
        let responses = operation["responses"].as_object().unwrap();
        assert_eq!(
            responses.keys().map(String::as_str).collect::<Vec<_>>(),
            ["200", "401", "503"]
        );
        for (status, media) in [
            ("200", "application/json"),
            ("401", "text/plain; charset=utf-8"),
            ("503", "text/plain; charset=utf-8"),
        ] {
            let content = responses[status]["content"].as_object().unwrap();
            assert_eq!(
                content.keys().map(String::as_str).collect::<Vec<_>>(),
                [media]
            );
        }
        let schema = &responses["200"]["content"]["application/json"]["schema"];
        for sample in samples {
            assert_usage_schema(&document, schema, &sample);
        }
        for status in ["401", "503"] {
            assert_eq!(
                responses[status]["content"]["text/plain; charset=utf-8"]["schema"]["type"],
                "string"
            );
        }
        assert!(responses["401"]["headers"]["WWW-Authenticate"].is_object());
    }

    /// AC2 — a deployment WITHOUT a durable authority says so: the
    /// numbers it answers are the session counters of the process, and
    /// the answer does not present them as persistent accounting.
    #[tokio::test]
    async fn the_usage_without_an_authority_says_that_it_is_rate_shaping() {
        let harness = UploadTestHarness::new(
            RepositoryFormat::Raw,
            "acme",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024 * 1024),
            QuotaLimits::default(),
        );
        let usage = the_usage(&harness).await;
        assert_eq!(usage["account"], "acme");
        let accounting = &usage["accounting"];
        assert_eq!(accounting["durable_storage"]["durable"], false);
        assert_eq!(accounting["durable_storage"]["authority"], "in-process");
        assert_eq!(accounting["in_flight"]["durable"], false);
        assert_eq!(accounting["session_counters"]["durable"], false);
        assert_eq!(accounting["session_counters"]["authority"], "in-process");
        assert!(
            usage["note"]
                .as_str()
                .is_some_and(|note| note.contains("no durable quota authority")),
            "the note says that there is no durable accounting: {usage}"
        );
    }

    /// AC2 — a deployment WITH a durable authority says WHICH authority
    /// keeps the stored bytes, and the stored bytes it answers are the
    /// authority's.
    #[tokio::test]
    async fn the_usage_with_an_authority_names_it_and_answers_its_numbers() {
        let authority = Arc::new(TheAuthority {
            stored: Mutex::new(HashMap::from([("acme".to_string(), 600)])),
            limit: Some(2000),
            ..Default::default()
        });
        let limits = QuotaLimits {
            max_stored_bytes_per_account: Some(2000),
            max_concurrent_uploads_per_account: Some(3),
            retry_after_secs: 42,
        };
        let harness = UploadTestHarness::new_wired(
            RepositoryFormat::Raw,
            "acme",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024 * 1024),
            limits.clone(),
            |state| state.with_quota_authority(limits, authority as Arc<dyn StoredBytesAuthority>),
        );
        let usage = the_usage(&harness).await;
        assert_eq!(usage["account"], "acme");
        assert_eq!(usage["stored_bytes"], 600);
        let accounting = &usage["accounting"];
        assert_eq!(accounting["durable_storage"]["durable"], true);
        assert_eq!(
            accounting["durable_storage"]["authority"],
            "the-test-authority"
        );
        assert_eq!(accounting["durable_storage"]["stored_bytes"], 600);
        assert_eq!(accounting["durable_storage"]["limit"], 2000);
        assert_eq!(accounting["in_flight"]["durable"], true);
        // The session counters are the process's, and they say so.
        assert_eq!(accounting["session_counters"]["durable"], false);
        assert_eq!(accounting["session_counters"]["authority"], "in-process");
        assert_eq!(usage["limits"]["max_stored_bytes_per_account"], 2000);
        assert_eq!(usage["limits"]["max_concurrent_uploads_per_account"], 3);
        assert_eq!(usage["limits"]["retry_after_secs"], 42);
        assert!(
            usage["note"]
                .as_str()
                .is_some_and(|note| note.contains("the-test-authority")),
            "the note names the authority: {usage}"
        );
    }

    /// HSP-519 — end to end on the laboratory condition (no
    /// stored-bytes limit, hence no durable authority): a Raw upload
    /// answered `201` is already counted by the immediate
    /// `GET /account/usage` on the same process, because the
    /// settlement lands before the upload answers. There is no
    /// accounting delay. Re-uploading the same bytes under another
    /// path adds nothing: the CAS already held the digest, so the
    /// bytes are adopted at zero new physical bytes.
    #[tokio::test]
    async fn a_raw_upload_is_counted_immediately_in_the_same_process_without_an_authority() {
        let harness = UploadTestHarness::new(
            RepositoryFormat::Raw,
            "usage",
            serde_json::json!({}),
            UploadBudgetLimits::for_body_limit(1024 * 1024),
            QuotaLimits::default(),
        );
        let put_raw = |path: &'static str| {
            Request::builder()
                .method("PUT")
                .uri(path)
                .header("authorization", "Bearer [REDACTED]")
                .body(Body::from("hodei-519"))
                .expect("the request")
        };
        let created = harness
            .router
            .clone()
            .oneshot(put_raw("/repository/usage/prueba.txt"))
            .await
            .expect("the upload answers");
        assert_eq!(created.status(), StatusCode::CREATED);
        let usage = the_usage(&harness).await;
        assert_eq!(
            usage["stored_bytes"],
            9,
            "the immediate read on the serving process already counts the upload: {usage}"
        );
        assert_eq!(usage["accounting"]["durable_storage"]["durable"], false);
        assert_eq!(usage["accounting"]["durable_storage"]["authority"], "in-process");
        assert!(
            usage["note"]
                .as_str()
                .is_some_and(|note| note.contains("no durable quota authority")),
            "the note declares the in-memory ledger: {usage}"
        );

        let again = harness
            .router
            .clone()
            .oneshot(put_raw("/repository/usage/otra.txt"))
            .await
            .expect("the second upload answers");
        assert_eq!(again.status(), StatusCode::CREATED);
        let usage = the_usage(&harness).await;
        assert_eq!(
            usage["stored_bytes"], 9,
            "the same digest already in the CAS charges zero new bytes: {usage}"
        );
    }
}
