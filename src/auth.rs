//! Production JWT verification for the executable.
//!
//! Supports an HS256 shared secret (at least 32 bytes) or a local JWKS with
//! explicit asymmetric algorithms (`RS256/384/512`, `ES256/384`, `PS256/384/512`).
//! Tokens must pass header/algorithm policy, signature, issuer, audience and
//! expiration checks. The subject must be a canonical HRN whose account matches
//! the token's account claim; `verify_principal` repeats that cross-check before
//! producing a verified principal.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, PrincipalAuthenticator, PrincipalClaims,
    PrincipalId,
};
use jsonwebtoken::jwk::{JwkSet, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;

/// Minimum byte length required for HS256 shared secrets (256 bits, RFC 7518 §3.2).
pub const MIN_HS256_SECRET_BYTES: usize = 32;

/// Configuration errors returned when constructing a [`JwtAuthenticator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JwtConfigError {
    /// The HS256 secret is empty or contains only ASCII whitespace.
    EmptySecret,
    /// The HS256 secret is shorter than [`MIN_HS256_SECRET_BYTES`].
    WeakSecret {
        actual_bytes: usize,
        min_bytes: usize,
    },
}

impl fmt::Display for JwtConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySecret => write!(f, "HS256 JWT secret cannot be empty or whitespace-only"),
            Self::WeakSecret {
                actual_bytes,
                min_bytes,
            } => write!(
                f,
                "HS256 JWT secret must be at least {min_bytes} bytes (got {actual_bytes} bytes)"
            ),
        }
    }
}

impl std::error::Error for JwtConfigError {}

/// Explicit verification policy for JWKS key selection.
///
/// The default policy is strictly fail-closed: tokens must carry a `kid` that
/// matches a key in the JWKS, every matched JWK must declare an allowed
/// asymmetric `alg`, and unknown `kid` values are never downgraded to a
/// single-key fallback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JwksPolicy {
    /// Allow falling back to the sole JWK ONLY when the token header omits
    /// `kid` (`header.kid.is_none()`) AND the JWKS contains exactly one key.
    ///
    /// Default: `false` (fail-closed). Tokens presenting an unknown `kid` are
    /// ALWAYS rejected regardless of this setting.
    pub allow_single_key_fallback_without_kid: bool,
}

#[derive(Debug, Deserialize)]
struct Claims {
    sub: String,
    account: String,
    exp: i64,
}

/// The verified expiration of a credential, for seams that must declare
/// how long what was just verified stays valid.
///
/// Only an authenticator that verified the credential itself can answer:
/// the expiration comes out of the same verified decode that accepted the
/// credential, never out of an unverified reading of somebody else's
/// token. An authenticator that cannot contribute one answers `None`,
/// and the caller must refuse to invent a lifetime.
pub trait CredentialExpiry: Send + Sync {
    /// The verified expiration of this credential, if this authenticator
    /// can contribute one.
    fn verified_expiry(&self, credentials: &Credentials) -> Option<chrono::DateTime<chrono::Utc>>;
}

impl CredentialExpiry for JwtAuthenticator {
    fn verified_expiry(&self, credentials: &Credentials) -> Option<chrono::DateTime<chrono::Utc>> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return None,
        };
        // The same verified decode `authenticate` runs: signature,
        // issuer, audience and expiration have already been checked by
        // the time the claims come back.
        let claims = self.decode(token).ok()?;
        chrono::DateTime::from_timestamp(claims.exp, 0)
    }
}

enum JwtKey {
    Secret(Arc<Vec<u8>>),
    Jwks {
        jwks: Arc<JwkSet>,
        policy: JwksPolicy,
    },
}

/// JWT authenticator configured from the security settings.
pub struct JwtAuthenticator {
    key: JwtKey,
    issuer: String,
    audience: String,
}

impl JwtAuthenticator {
    /// Construct an HS256 authenticator after enforcing the 32-byte minimum
    /// secret length in depth.
    pub fn new(
        secret: impl Into<Vec<u8>>,
        issuer: String,
        audience: String,
    ) -> Result<Self, JwtConfigError> {
        Self::from_secret(secret, issuer, audience)
    }

    /// Construct an HS256 authenticator from raw secret bytes, rejecting empty,
    /// whitespace-only, or short (`< 32` bytes) secrets.
    pub fn from_secret(
        secret: impl Into<Vec<u8>>,
        issuer: String,
        audience: String,
    ) -> Result<Self, JwtConfigError> {
        let secret = secret.into();
        if secret.is_empty() || secret.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(JwtConfigError::EmptySecret);
        }
        if secret.len() < MIN_HS256_SECRET_BYTES {
            return Err(JwtConfigError::WeakSecret {
                actual_bytes: secret.len(),
                min_bytes: MIN_HS256_SECRET_BYTES,
            });
        }
        Ok(Self {
            key: JwtKey::Secret(Arc::new(secret)),
            issuer,
            audience,
        })
    }

    /// Construct a JWKS authenticator using the default fail-closed [`JwksPolicy`].
    pub fn from_jwks(jwks: JwkSet, issuer: String, audience: String) -> Self {
        Self::from_jwks_with_policy(jwks, issuer, audience, JwksPolicy::default())
    }

    /// Construct a JWKS authenticator with an explicit [`JwksPolicy`].
    pub fn from_jwks_with_policy(
        jwks: JwkSet,
        issuer: String,
        audience: String,
        policy: JwksPolicy,
    ) -> Self {
        Self {
            key: JwtKey::Jwks {
                jwks: Arc::new(jwks),
                policy,
            },
            issuer,
            audience,
        }
    }

    fn decode(&self, token: &str) -> Result<Claims, AuthenticationError> {
        let header = decode_header(token).map_err(|_| AuthenticationError::InvalidCredentials)?;
        let (key, algorithm) = match &self.key {
            JwtKey::Secret(secret) => {
                // Fail-closed: reject `alg=none` or any algorithm other than HS256.
                if header.alg != Algorithm::HS256 {
                    return Err(AuthenticationError::InvalidCredentials);
                }
                (
                    DecodingKey::from_secret(secret.as_slice()),
                    Algorithm::HS256,
                )
            }
            JwtKey::Jwks { jwks, policy } => {
                let jwk = match header.kid.as_deref() {
                    Some(kid) => {
                        if kid.is_empty() {
                            return Err(AuthenticationError::InvalidCredentials);
                        }
                        // Fail-closed: an explicit `kid` MUST match a key in the JWKS.
                        // Never fall back to `jwks.keys[0]` when `kid` is unknown.
                        jwks.find(kid)
                            .ok_or(AuthenticationError::InvalidCredentials)?
                    }
                    None => {
                        if policy.allow_single_key_fallback_without_kid && jwks.keys.len() == 1 {
                            &jwks.keys[0]
                        } else {
                            return Err(AuthenticationError::InvalidCredentials);
                        }
                    }
                };

                if let Some(key_use) = &jwk.common.public_key_use
                    && *key_use != PublicKeyUse::Signature
                {
                    return Err(AuthenticationError::InvalidCredentials);
                }

                // Explicit asymmetric-only allowlist for JWKS verification.
                // Symmetric algorithms (HS256/384/512) and missing `alg` (None)
                // are always rejected fail-closed to prevent algorithm confusion.
                let algorithm = match jwk.common.key_algorithm {
                    Some(KeyAlgorithm::RS256) => Algorithm::RS256,
                    Some(KeyAlgorithm::RS384) => Algorithm::RS384,
                    Some(KeyAlgorithm::RS512) => Algorithm::RS512,
                    Some(KeyAlgorithm::ES256) => Algorithm::ES256,
                    Some(KeyAlgorithm::ES384) => Algorithm::ES384,
                    Some(KeyAlgorithm::PS256) => Algorithm::PS256,
                    Some(KeyAlgorithm::PS384) => Algorithm::PS384,
                    Some(KeyAlgorithm::PS512) => Algorithm::PS512,
                    Some(KeyAlgorithm::HS256 | KeyAlgorithm::HS384 | KeyAlgorithm::HS512)
                    | Some(_)
                    | None => {
                        return Err(AuthenticationError::InvalidCredentials);
                    }
                };

                if header.alg != algorithm {
                    return Err(AuthenticationError::InvalidCredentials);
                }

                (
                    DecodingKey::from_jwk(jwk)
                        .map_err(|_| AuthenticationError::InvalidCredentials)?,
                    algorithm,
                )
            }
        };

        let mut validation = Validation::new(algorithm);
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.set_audience(&[self.audience.as_str()]);
        validation.required_spec_claims = ["exp", "iss", "aud", "sub"]
            .into_iter()
            .map(str::to_string)
            .collect();

        decode::<Claims>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|error| match error.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => AuthenticationError::Expired,
                jsonwebtoken::errors::ErrorKind::InvalidAudience => {
                    AuthenticationError::WrongAudience
                }
                _ => AuthenticationError::InvalidCredentials,
            })
    }
}

#[async_trait]
impl PrincipalAuthenticator for JwtAuthenticator {
    async fn authenticate(
        &self,
        credentials: &Credentials,
    ) -> Result<PrincipalClaims, AuthenticationError> {
        let token = match credentials {
            Credentials::Bearer(token) => token.as_str(),
            _ => return Err(AuthenticationError::MissingCredentials),
        };
        let claims = self.decode(token)?;

        let hrn: hodei_authz::hodei_hrn::Hrn = claims
            .sub
            .parse()
            .map_err(|_| AuthenticationError::InvalidCredentials)?;
        if hrn.account() != claims.account {
            return Err(AuthenticationError::InvalidCredentials);
        }

        Ok(PrincipalClaims::new(
            PrincipalId::new(claims.sub).map_err(|_| AuthenticationError::InvalidCredentials)?,
            AccountId::new(claims.account).map_err(|_| AuthenticationError::InvalidCredentials)?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde::Serialize;

    const ISSUER: &str = "https://issuer.example";
    const AUDIENCE: &str = "hodei-artifacts";
    const VALID_SECRET_32: &str = "0123456789abcdef0123456789abcdef";
    const TEST_RSA_PRIVATE_KEY: &str = include_str!("../tests/fixtures/rsa-private.pem");
    const TEST_JWKS_JSON: &str = include_str!("../tests/fixtures/jwks.json");

    #[derive(Serialize)]
    struct TestClaims {
        sub: String,
        account: String,
        exp: usize,
        iss: String,
        aud: String,
    }

    fn sample_claims() -> TestClaims {
        TestClaims {
            sub: "hrn:hodei:iam::acme:User/alice".to_string(),
            account: "acme".to_string(),
            exp: 4_000_000_000,
            iss: ISSUER.to_string(),
            aud: AUDIENCE.to_string(),
        }
    }

    fn sign_rs256(kid: Option<&str>) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = kid.map(str::to_string);
        encode(
            &header,
            &sample_claims(),
            &EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY.as_bytes()).expect("rsa key"),
        )
        .expect("rs256 token")
    }

    #[test]
    fn hs256_constructor_rejects_empty_whitespace_and_short_secrets() {
        assert_eq!(
            JwtAuthenticator::new("", ISSUER.to_string(), AUDIENCE.to_string()).err(),
            Some(JwtConfigError::EmptySecret)
        );
        assert_eq!(
            JwtAuthenticator::new(" ".repeat(32), ISSUER.to_string(), AUDIENCE.to_string()).err(),
            Some(JwtConfigError::EmptySecret)
        );
        assert_eq!(
            JwtAuthenticator::new("a".repeat(31), ISSUER.to_string(), AUDIENCE.to_string()).err(),
            Some(JwtConfigError::WeakSecret {
                actual_bytes: 31,
                min_bytes: MIN_HS256_SECRET_BYTES,
            })
        );
        assert!(
            JwtAuthenticator::new(VALID_SECRET_32, ISSUER.to_string(), AUDIENCE.to_string())
                .is_ok()
        );
    }

    #[tokio::test]
    async fn hs256_accepts_valid_token_and_rejects_alg_none_or_other_algorithms() {
        let auth = JwtAuthenticator::from_secret(
            VALID_SECRET_32,
            ISSUER.to_string(),
            AUDIENCE.to_string(),
        )
        .expect("valid 32-byte secret");

        let valid = encode(
            &Header::new(Algorithm::HS256),
            &sample_claims(),
            &EncodingKey::from_secret(VALID_SECRET_32.as_bytes()),
        )
        .expect("hs256 token");
        assert!(
            auth.authenticate(&Credentials::bearer(&valid))
                .await
                .is_ok()
        );

        // Forge an unsigned `alg: "none"` JWT.
        let header_none = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&sample_claims()).expect("serialize claims"));
        let alg_none = format!("{header_none}.{payload}.");
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&alg_none)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // Sign with HS384 using the same secret: must be rejected because Secret only permits HS256.
        let hs384 = encode(
            &Header::new(Algorithm::HS384),
            &sample_claims(),
            &EncodingKey::from_secret(VALID_SECRET_32.as_bytes()),
        )
        .expect("hs384 token");
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&hs384)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn the_verified_expiry_is_the_exp_of_the_verified_decode() {
        let auth = JwtAuthenticator::from_secret(
            VALID_SECRET_32,
            ISSUER.to_string(),
            AUDIENCE.to_string(),
        )
        .expect("valid 32-byte secret");
        let expires = chrono::Utc::now().timestamp() + 600;
        let mut claims = sample_claims();
        claims.exp = expires as usize;
        let valid = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(VALID_SECRET_32.as_bytes()),
        )
        .expect("hs256 token");

        let expiry = auth
            .verified_expiry(&Credentials::bearer(&valid))
            .expect("the verified expiry");
        assert_eq!(expiry.timestamp(), expires);

        // A forged token contributes no expiry: there is no unverified
        // reading to fall back to.
        let forged = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(b"a-different-secret-that-is-32-bytes!!"),
        )
        .expect("forged token");
        assert!(
            auth.verified_expiry(&Credentials::bearer(&forged))
                .is_none()
        );
    }

    #[tokio::test]
    async fn jwks_rejects_unknown_kid_even_when_single_key_and_fallback_enabled() {
        let jwks: JwkSet = serde_json::from_str(TEST_JWKS_JSON).expect("jwks");
        assert_eq!(jwks.keys.len(), 1);

        let token_unknown_kid = sign_rs256(Some("unknown-key-id"));

        let default_auth =
            JwtAuthenticator::from_jwks(jwks.clone(), ISSUER.to_string(), AUDIENCE.to_string());
        assert!(matches!(
            default_auth
                .authenticate(&Credentials::bearer(&token_unknown_kid))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        let permissive_auth = JwtAuthenticator::from_jwks_with_policy(
            jwks,
            ISSUER.to_string(),
            AUDIENCE.to_string(),
            JwksPolicy {
                allow_single_key_fallback_without_kid: true,
            },
        );
        assert!(matches!(
            permissive_auth
                .authenticate(&Credentials::bearer(&token_unknown_kid))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn jwks_rejects_missing_kid_by_default_and_allows_only_with_explicit_single_key_policy() {
        let jwks: JwkSet = serde_json::from_str(TEST_JWKS_JSON).expect("jwks");
        let token_without_kid = sign_rs256(None);

        // Default policy is fail-closed: missing `kid` is rejected.
        let default_auth =
            JwtAuthenticator::from_jwks(jwks.clone(), ISSUER.to_string(), AUDIENCE.to_string());
        assert!(matches!(
            default_auth
                .authenticate(&Credentials::bearer(&token_without_kid))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // Explicit opt-in allows single-key fallback when `kid` is absent.
        let opt_in_auth = JwtAuthenticator::from_jwks_with_policy(
            jwks.clone(),
            ISSUER.to_string(),
            AUDIENCE.to_string(),
            JwksPolicy {
                allow_single_key_fallback_without_kid: true,
            },
        );
        assert!(
            opt_in_auth
                .authenticate(&Credentials::bearer(&token_without_kid))
                .await
                .is_ok()
        );

        // With more than one key in the JWKS, missing `kid` is rejected even with opt-in.
        let mut two_keys = jwks;
        let mut second = two_keys.keys[0].clone();
        second.common.key_id = Some("second-key".to_string());
        two_keys.keys.push(second);
        let multi_key_auth = JwtAuthenticator::from_jwks_with_policy(
            two_keys,
            ISSUER.to_string(),
            AUDIENCE.to_string(),
            JwksPolicy {
                allow_single_key_fallback_without_kid: true,
            },
        );
        assert!(matches!(
            multi_key_auth
                .authenticate(&Credentials::bearer(&token_without_kid))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn jwks_rejects_symmetric_algorithms_and_missing_alg() {
        // Symmetric `oct` JWK with HS256 must never be accepted via JWKS.
        let encoded_secret = URL_SAFE_NO_PAD.encode(VALID_SECRET_32.as_bytes());
        let hs_jwks_json = serde_json::json!({
            "keys": [{
                "kty": "oct",
                "use": "sig",
                "alg": "HS256",
                "kid": "sym-key",
                "k": encoded_secret
            }]
        });
        let hs_jwks: JwkSet = serde_json::from_value(hs_jwks_json).expect("hs jwks");
        let hs_auth =
            JwtAuthenticator::from_jwks(hs_jwks, ISSUER.to_string(), AUDIENCE.to_string());

        let mut hs_header = Header::new(Algorithm::HS256);
        hs_header.kid = Some("sym-key".to_string());
        let hs_token = encode(
            &hs_header,
            &sample_claims(),
            &EncodingKey::from_secret(VALID_SECRET_32.as_bytes()),
        )
        .expect("hs token");
        assert!(matches!(
            hs_auth.authenticate(&Credentials::bearer(&hs_token)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // JWK missing explicit `alg` (`key_algorithm: None`) must fail closed.
        let mut jwks_no_alg: JwkSet = serde_json::from_str(TEST_JWKS_JSON).expect("jwks");
        jwks_no_alg.keys[0].common.key_algorithm = None;
        let no_alg_auth =
            JwtAuthenticator::from_jwks(jwks_no_alg, ISSUER.to_string(), AUDIENCE.to_string());
        let valid_rs_token = sign_rs256(Some("test-key"));
        assert!(matches!(
            no_alg_auth
                .authenticate(&Credentials::bearer(&valid_rs_token))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn jwks_rejects_non_signature_key_use_and_header_alg_mismatch() {
        let mut jwks_enc: JwkSet = serde_json::from_str(TEST_JWKS_JSON).expect("jwks");
        jwks_enc.keys[0].common.public_key_use = Some(PublicKeyUse::Encryption);
        let enc_auth =
            JwtAuthenticator::from_jwks(jwks_enc, ISSUER.to_string(), AUDIENCE.to_string());
        let valid_rs_token = sign_rs256(Some("test-key"));
        assert!(matches!(
            enc_auth
                .authenticate(&Credentials::bearer(&valid_rs_token))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // Token signed with RS384 against a JWK pinned to RS256 must fail closed.
        let jwks: JwkSet = serde_json::from_str(TEST_JWKS_JSON).expect("jwks");
        let rs256_auth =
            JwtAuthenticator::from_jwks(jwks, ISSUER.to_string(), AUDIENCE.to_string());
        let mut rs384_header = Header::new(Algorithm::RS384);
        rs384_header.kid = Some("test-key".to_string());
        let rs384_token = encode(
            &rs384_header,
            &sample_claims(),
            &EncodingKey::from_rsa_pem(TEST_RSA_PRIVATE_KEY.as_bytes()).expect("rsa key"),
        )
        .expect("rs384 token");
        assert!(matches!(
            rs256_auth
                .authenticate(&Credentials::bearer(&rs384_token))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // Sanity check: matching kid + RS256 + use=sig succeeds.
        assert!(
            rs256_auth
                .authenticate(&Credentials::bearer(&valid_rs_token))
                .await
                .is_ok()
        );
    }
}
