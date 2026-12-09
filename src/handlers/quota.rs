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

/// `GET /api/v1/account/usage`
///
/// The ledger of the caller's own account, as it is now: a deployment
/// without quotas says so with nulls instead of inventing limits, and
/// an account that has never uploaded reads zeros instead of a 404 —
/// having nothing is an answer, not an absence.
pub async fn get_usage(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, UsageApiError> {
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
    Ok(Json(serde_json::json!({
        "account": account,
        "stored_bytes": stored_bytes,
        "in_flight_bytes": in_flight_bytes,
        "active_uploads": active_uploads,
        "limits": {
            "max_stored_bytes_per_account": limits.max_stored_bytes_per_account,
            "max_concurrent_uploads_per_account": limits.max_concurrent_uploads_per_account,
            "retry_after_secs": limits.retry_after_secs,
        },
        "accounting": {
            "durable_storage": {
                "authority": durable_authority,
                "durable": authority.is_some(),
                "stored_bytes": stored_bytes,
                "limit": limits.max_stored_bytes_per_account,
            },
            "in_flight": {
                "authority": durable_authority,
                "durable": authority.is_some(),
                "bytes": in_flight_bytes,
            },
            "session_counters": {
                "authority": "in-process",
                "durable": false,
                "active_uploads": shaping.active_uploads,
                "note": "the counters of this process: rate shaping, not accounting",
            },
        },
        "note": note,
    })))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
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
}
