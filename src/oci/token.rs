//! The token endpoint: the door through which Docker clients enter.
//!
//! The Docker protocol does not send the platform token: it sends some
//! credentials and receives a token. When a real client (`podman`,
//! `oras`, the CLI `docker`) reaches a registry, the first thing it does
//! is **ask how to authenticate**: a `GET /v2/` without a credential,
//! and read the `WWW-Authenticate` of the response. If the response says
//! `Bearer realm="..."`, the client goes to that `realm` with its
//! credentials and receives a token that it uses in the requests that
//! follow.
//!
//! Without that endpoint, a Docker client does not know how to talk to
//! the registry: it is not that the registry does not accept the token,
//! it is that the client never finds out that it has to send it.
//!
//! # What the returned token is and is not
//!
//! The registry **does not issue** tokens: what it returns is **the
//! platform credential**, verified at the door. The client presents it
//! as `Bearer` in each request, and it is the same credential the
//! client already had.
//!
//! And what decides what the client can do **is not the token**: it is
//! Cedar, on every request and on the specific resource. A token from
//! this registry carries no permissions inside: it carries an identity,
//! and permissions are decided with the bundle, as in the rest of the
//! platform. Pretending otherwise --issuing tokens with permissions
//! inside-- would mean having two authorities, and the one that is not
//! consulted is the one that lies.
//!
//! # The secret
//!
//! The credential travels as the **password** of basic credentials,
//! which is how the Docker protocol carries them. The user is
//! informative: what is verified is the password.

use axum::extract::State;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;

use crate::app_state::AppState;
use crate::oci::failure::OciFailure;
use crate::public_url::TheOrigin;

/// The service name in the authentication challenge.
///
/// The protocol uses it so the client knows which registry it is
/// talking to. It is the product name, and says nothing about who asks.
pub const SERVICE_NAME: &str = "hodei";

/// The path of the token endpoint.
///
/// It is the protocol convention, and that is why it is used: a client
/// that ignores the `realm` the registry announces finds it anyway.
pub const TOKEN_PATH: &str = "/token";

/// The `expires_in` declared to the client.
///
/// It is **derived from the verified expiration** of the credential this
/// endpoint just accepted: what the client is told is how long what it
/// received actually stays valid, and renewing it means going back to
/// this endpoint with the same credentials. When the wired authenticator
/// cannot contribute a verified expiration, this endpoint answers `503`
/// instead of inventing a lifetime.
fn the_expires_in(
    source: Option<&dyn crate::auth::CredentialExpiry>,
    password: &str,
) -> Result<i64, OciFailure> {
    let expiry = source
        .and_then(|source| source.verified_expiry(&hodei_authz::Credentials::bearer(password)))
        .ok_or_else(|| {
            OciFailure::unavailable("the verified expiration of this credential is not available")
        })?;
    let remaining = expiry
        .signed_duration_since(chrono::Utc::now())
        .num_seconds();
    if remaining <= 0 {
        return Err(OciFailure::unavailable(
            "the verified expiration of this credential is not available",
        ));
    }
    Ok(remaining)
}

/// The token endpoint.
///
/// Credentials arrive in the `Authorization` header in basic form:
/// the user is informative and the password is the platform
/// credential. Without a credential there is no token, and what is
/// returned is the same challenge the client already knows.
pub async fn token(
    State(state): State<AppState>,
    origin: TheOrigin,
    headers: HeaderMap,
) -> Result<Response, OciFailure> {
    let Some(credentials) = the_basic_credentials(&headers) else {
        return Err(OciFailure::unauthorized().with_challenge(the_realm(&origin)));
    };

    // The password is the platform credential, and it is verified the
    // same way as in any other request: with the same authenticator and
    // the same path.
    if hodei_authz::verify_principal(
        state.authenticator.as_ref(),
        &hodei_authz::Credentials::bearer(credentials.password.clone()),
    )
    .await
    .is_err()
    {
        return Err(OciFailure::unauthorized().with_challenge(the_realm(&origin)));
    }

    let expires_in = the_expires_in(state.credential_expiry.as_deref(), &credentials.password)?;

    let body = serde_json::json!({
        "token": credentials.password,
        "expires_in": expires_in,
        "issued_at": chrono::Utc::now().to_rfc3339(),
        // The scope the client asks for, and the scope it has. The
        // registry does not trim it: what decides what the client can do
        // is Cedar, on every request.
        "scope": "repository:*:pull,push",
    });

    let mut response = (axum::http::StatusCode::OK, body.to_string()).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

/// The basic credentials of the request.
///
/// The Docker protocol sends them in the `Authorization` header. The
/// password is the platform credential; the user is informative, and
/// therefore decides nothing.
struct BasicCredentials {
    /// The user name the client sends.
    #[allow(dead_code)]
    user: String,
    /// The platform credential.
    password: String,
}

/// The basic credentials from the header, if there are any.
fn the_basic_credentials(headers: &HeaderMap) -> Option<BasicCredentials> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Basic") {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .ok()?;
    let decoded = String::from_utf8(decoded).ok()?;
    let (user, password) = decoded.split_once(':')?;
    if password.is_empty() {
        return None;
    }
    Some(BasicCredentials {
        user: user.to_string(),
        password: password.to_string(),
    })
}

/// The realm of the token endpoint, as the client sees it.
///
/// It is the **public** address of the deployment, the one its
/// configuration decides: the one the client used to arrive and the only
/// one it can use. The request does not decide it, because the `Host` and
/// `X-Forwarded-Proto` of a request can be written by anyone, and a
/// challenge pointing elsewhere is a credential asked for somewhere
/// else.
///
/// When the deployment does not say where it lives and the request does
/// not carry a valid authority, the challenge says `localhost`: it is
/// the address the service itself declares when it knows of no other.
pub fn the_realm(origin: &TheOrigin) -> String {
    origin.url_or(TOKEN_PATH, "http://localhost/token")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[derive(Serialize)]
    struct TestClaims {
        sub: String,
        account: String,
        exp: i64,
        iss: String,
        aud: String,
    }

    fn known_token(expires_in_seconds: i64) -> String {
        let claims = TestClaims {
            sub: "hrn:hodei:iam::acme:User/alice".to_string(),
            account: "acme".to_string(),
            exp: chrono::Utc::now().timestamp() + expires_in_seconds,
            iss: "https://issuer.example".to_string(),
            aud: "hodei-artifacts".to_string(),
        };
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(SECRET),
        )
        .expect("a signed token")
    }

    fn jwt_expiry_source() -> crate::auth::JwtAuthenticator {
        crate::auth::JwtAuthenticator::from_secret(
            SECRET,
            "https://issuer.example".to_string(),
            "hodei-artifacts".to_string(),
        )
        .expect("a valid secret")
    }

    /// The declared lifetime is the verified remaining lifetime, not a
    /// fixed guess: a token with ten minutes left declares about ten
    /// minutes, and a token with an hour left declares about an hour.
    #[test]
    fn expires_in_derives_from_the_verified_expiration() {
        let source = jwt_expiry_source();
        for expected in [600, 3600] {
            let declared = the_expires_in(Some(&source), &known_token(expected))
                .expect("the verified remaining lifetime");
            assert!(
                declared > 0 && (expected - declared).abs() <= 5,
                "declared {declared} for a token with {expected}s left"
            );
            assert_ne!(declared, 300, "the declared lifetime is not a fixed guess");
        }
    }

    /// Without a verified-expiry source the exchange refuses honestly
    /// with `503`, and a forged token gets the same refusal: no lifetime
    /// is ever invented.
    #[test]
    fn without_verified_expiration_the_exchange_is_503() {
        let failure = the_expires_in(None, "whatever").expect_err("no source, no lifetime");
        assert_eq!(
            failure.the_status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );

        let source = jwt_expiry_source();
        let failure = the_expires_in(Some(&source), "not-a-real-token")
            .expect_err("a forged token contributes no expiration");
        assert_eq!(
            failure.the_status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    /// The challenge says where the token endpoint is and which service
    /// it is about.
    ///
    /// The realm is the address the deployment declares, not the one the
    /// request writes: a hostile `Host` does not reach the challenge.
    #[test]
    fn the_challenge_names_the_realm_and_the_service() {
        let origin = TheOrigin::default();
        assert_eq!(the_realm(&origin), "http://localhost/token");

        let public = crate::public_url::PublicUrl::of(Some("https://artifacts.example"), &[])
            .expect("a public base URL");
        let origin = TheOrigin::of(&public, None, &HeaderMap::new());
        assert_eq!(the_realm(&origin), "https://artifacts.example/token");
    }

    /// Basic credentials are read, and what is not them is not read.
    #[test]
    fn the_basic_credentials_are_read_when_they_are_there() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "Basic YWxpY2U6c2VjcmV0".parse().expect("a header"),
        );
        let credentials = the_basic_credentials(&headers).expect("the credentials");
        assert_eq!(credentials.user, "alice");
        assert_eq!(credentials.password, "secret");

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "Bearer the-token".parse().expect("a header"),
        );
        assert!(the_basic_credentials(&headers).is_none());
    }
}
