//! Production JWT verification for the executable.
//!
//! Supports an HS256 shared secret (at least 32 bytes) or a local JWKS with
//! explicit asymmetric algorithms (`RS256/384/512`, `ES256/384`, `PS256/384/512`).
//! Tokens must pass header/algorithm policy, signature, issuer, audience,
//! expiration and — when present — not-before (`nbf`) checks. The subject must be a canonical HRN whose account matches
//! the token's account claim; `verify_principal` repeats that cross-check before
//! producing a verified principal.
//!
//! IAM authority for bearer (HSP-578, PROP-I-07): when the composition
//! root wires an [`IdentityLinkResolver`](hodei_authn::IdentityLinkResolver)
//! via [`JwtAuthenticator::with_link_resolver`], every accepted bearer
//! credential is re-resolved against that authority — the same port and
//! freshness commitment as session validation (authoritative, on every
//! authentication, no cache window): the `(issuer, subject)` link must
//! resolve to an active identity, and subject, account, groups and
//! attributes come from IAM, never from token claims. A suspended or
//! unlinked principal is refused exactly as the session path refuses
//! it. Group or email claims in the token are deliberately never read:
//! a group claim without IAM membership grants nothing, and an email
//! never links (the resolver port receives only the verified pair).
//! Without a wired resolver the authenticator keeps its previous
//! declared behaviour: the principal comes from the HRN subject and
//! account claims with no groups — fail-closed, nothing invented.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use hodei_authn::IdentityLinkResolver;
use hodei_authz::{
    AccountId, AuthenticationError, Credentials, ExternalIdentity, PrincipalAuthenticator,
    PrincipalClaims, PrincipalId,
};
use jsonwebtoken::jwk::{JwkSet, KeyAlgorithm, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;

/// Minimum byte length required for HS256 shared secrets (256 bits, RFC 7518 §3.2).
pub const MIN_HS256_SECRET_BYTES: usize = 32;

/// Clock-skew tolerance, in seconds, applied to the `exp` and `nbf` checks.
///
/// 60 seconds preserves the tolerance this verifier already applied to
/// `exp` implicitly (the `jsonwebtoken` default), so making it explicit
/// changes no existing accept/reject outcome for signature, expiration,
/// issuer or audience. The same window absorbs ordinary issuer/verifier
/// clock skew (NTP steps, VM drift) for `nbf` without meaningfully
/// widening validity: a token may be accepted at most this long before
/// its declared `nbf`, and `nbf` remains optional — tokens without it
/// are still accepted, exactly as before.
const CLOCK_LEEWAY_SECS: u64 = 60;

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
    /// Optional not-before instant. Absent stays valid (current contract);
    /// present must be respected within [`CLOCK_LEEWAY_SECS`].
    #[serde(default)]
    nbf: Option<i64>,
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
    /// IAM link authority (HSP-578), when the composition root wires
    /// one. `None` keeps the declared pre-IAM bearer behaviour (HRN
    /// claims, no groups); `Some` re-resolves every authentication
    /// through the port, exactly like session validation.
    link_resolver: Option<Arc<dyn IdentityLinkResolver>>,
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
            link_resolver: None,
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
            link_resolver: None,
        }
    }

    /// Wire the IAM link authority (HSP-578): after signature, issuer
    /// and audience verification, every bearer authentication resolves
    /// its `(issuer, subject)` link through this port — the same
    /// resolver instance and per-validation re-resolution the session
    /// path uses, with no cache window. Unlinked or suspended
    /// principals are refused; groups and attributes come from IAM.
    /// Composition roots that wire IAM administration pass the IAM
    /// service's link resolver here; authenticators built without it
    /// keep the declared no-groups behaviour.
    pub fn with_link_resolver(mut self, resolver: Arc<dyn IdentityLinkResolver>) -> Self {
        self.link_resolver = Some(resolver);
        self
    }

    fn decode(&self, token: &str) -> Result<Claims, AuthenticationError> {
        self.decode_at(token, chrono::Utc::now().timestamp())
    }

    /// Decode and verify `token` as of `now` (Unix seconds). Production
    /// code reaches this through [`Self::decode`] with the current time;
    /// tests inject a fixed `now` so `nbf` boundary cases are
    /// deterministic and never race the wall clock.
    fn decode_at(&self, token: &str, now: i64) -> Result<Claims, AuthenticationError> {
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
        // `nbf` is intentionally NOT added to `required_spec_claims`:
        // tokens without `nbf` remain valid, as before. When present,
        // its not-before instant must be respected (see the manual
        // re-check below for why the library flag alone is not enough
        // to test the boundary deterministically).
        validation.required_spec_claims = ["exp", "iss", "aud", "sub"]
            .into_iter()
            .map(str::to_string)
            .collect();
        validation.validate_nbf = true;
        validation.leeway = CLOCK_LEEWAY_SECS;

        let claims = decode::<Claims>(token, &key, &validation)
            .map(|data| data.claims)
            .map_err(|error| match error.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => AuthenticationError::Expired,
                jsonwebtoken::errors::ErrorKind::InvalidAudience => {
                    AuthenticationError::WrongAudience
                }
                // Not yet valid: `AuthenticationError` has no dedicated
                // variant for this case.
                jsonwebtoken::errors::ErrorKind::ImmatureSignature => {
                    AuthenticationError::InvalidCredentials
                }
                _ => AuthenticationError::InvalidCredentials,
            })?;

        // The library reads the wall clock internally and offers no way
        // to inject `now`, so its `nbf` boundary cannot be exercised
        // deterministically. Re-apply the same rule against the caller's
        // `now` (reject iff `nbf > now + leeway`, mirroring the library);
        // production passes the current time via `decode`. Absent `nbf`
        // skips the check, preserving the current contract.
        if let Some(nbf) = claims.nbf
            && nbf > now.saturating_add(CLOCK_LEEWAY_SECS as i64)
        {
            return Err(AuthenticationError::InvalidCredentials);
        }

        Ok(claims)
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

        let subject =
            PrincipalId::new(claims.sub).map_err(|_| AuthenticationError::InvalidCredentials)?;
        let account =
            AccountId::new(claims.account).map_err(|_| AuthenticationError::InvalidCredentials)?;

        // IAM authority wired (HSP-578): resolve the verified
        // `(issuer, subject)` pair on every authentication — the same
        // authoritative re-resolution session validation performs, no
        // cache window. Only the verified pair crosses this port: no
        // email, no token group claims. Unlinked, suspended (the
        // resolver resolves active identities only), account-mismatched
        // or unavailable authority all refuse fail-closed, exactly as
        // the session path refuses them.
        if let Some(resolver) = &self.link_resolver {
            let external = ExternalIdentity::new(self.issuer.clone(), subject)
                .map_err(|_| AuthenticationError::InvalidCredentials)?;
            let linked = resolver
                .resolve(&external)
                .await
                .map_err(|_| AuthenticationError::InvalidCredentials)?
                .ok_or(AuthenticationError::InvalidCredentials)?;
            if linked.account != account {
                return Err(AuthenticationError::InvalidCredentials);
            }
            // Same cross-check the login flow applies to a resolved
            // HRN subject: its tenant must be the resolved account.
            // (`verify_principal` repeats it, but refusing here keeps
            // the bearer contract self-contained.)
            if linked.subject.as_str().starts_with("hrn:") {
                let linked_hrn: hodei_authz::hodei_hrn::Hrn = linked
                    .subject
                    .as_str()
                    .parse()
                    .map_err(|_| AuthenticationError::InvalidCredentials)?;
                if linked_hrn.account() != linked.account.as_str() {
                    return Err(AuthenticationError::InvalidCredentials);
                }
            }
            return Ok(PrincipalClaims::new(linked.subject, linked.account)
                .with_groups(linked.groups)
                .with_attributes(linked.attributes)
                .with_external_identity(external));
        }

        Ok(PrincipalClaims::new(subject, account))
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
        #[serde(skip_serializing_if = "Option::is_none")]
        nbf: Option<usize>,
    }

    fn sample_claims() -> TestClaims {
        TestClaims {
            sub: "hrn:hodei:iam::acme:User/alice".to_string(),
            account: "acme".to_string(),
            exp: 4_000_000_000,
            iss: ISSUER.to_string(),
            aud: AUDIENCE.to_string(),
            nbf: None,
        }
    }

    fn test_auth() -> JwtAuthenticator {
        JwtAuthenticator::from_secret(VALID_SECRET_32, ISSUER.to_string(), AUDIENCE.to_string())
            .expect("valid 32-byte secret")
    }

    fn sign_hs256(claims: &TestClaims) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            claims,
            &EncodingKey::from_secret(VALID_SECRET_32.as_bytes()),
        )
        .expect("hs256 token")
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

    /// Fixed instant injected into `decode_at` so `nbf` boundary cases
    /// never depend on the wall clock. `exp` in `sample_claims` stays far
    /// in the future, so the library expiration check is unaffected.
    const FIXED_NOW: i64 = 1_700_000_000;

    #[test]
    fn nbf_in_the_past_and_absent_nbf_are_accepted_at_fixed_now() {
        let auth = test_auth();

        let mut past = sample_claims();
        past.nbf = Some((FIXED_NOW - 3600) as usize);
        assert!(auth.decode_at(&sign_hs256(&past), FIXED_NOW).is_ok());

        // Absent `nbf` stays valid: it is not a required claim.
        assert!(auth
            .decode_at(&sign_hs256(&sample_claims()), FIXED_NOW)
            .is_ok());
    }

    #[test]
    fn nbf_beyond_leeway_is_rejected_at_fixed_now() {
        let auth = test_auth();

        let mut future = sample_claims();
        future.nbf = Some((FIXED_NOW + 3600) as usize);
        assert!(matches!(
            auth.decode_at(&sign_hs256(&future), FIXED_NOW),
            Err(AuthenticationError::InvalidCredentials)
        ));

        // The first second outside the tolerance is already too early.
        let mut just_outside = sample_claims();
        just_outside.nbf = Some((FIXED_NOW + CLOCK_LEEWAY_SECS as i64 + 1) as usize);
        assert!(matches!(
            auth.decode_at(&sign_hs256(&just_outside), FIXED_NOW),
            Err(AuthenticationError::InvalidCredentials)
        ));
    }

    #[test]
    fn nbf_at_leeway_boundary_is_accepted_at_fixed_now() {
        let auth = test_auth();

        // Exactly `now + leeway` is still within tolerance: the rule
        // rejects only when `nbf > now + leeway`.
        let mut boundary = sample_claims();
        boundary.nbf = Some((FIXED_NOW + CLOCK_LEEWAY_SECS as i64) as usize);
        assert!(auth.decode_at(&sign_hs256(&boundary), FIXED_NOW).is_ok());
    }

    #[tokio::test]
    async fn authenticate_rejects_future_nbf_and_accepts_past_nbf() {
        // Production path (wall clock) with wide margins, so the outcome
        // cannot flip while the test runs; the exact boundary is pinned
        // by the fixed-`now` tests above.
        let auth = test_auth();
        let now = chrono::Utc::now().timestamp();

        let mut future = sample_claims();
        future.nbf = Some((now + 3600) as usize);
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&sign_hs256(&future)))
                .await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        let mut past = sample_claims();
        past.nbf = Some((now - 3600) as usize);
        assert!(auth
            .authenticate(&Credentials::bearer(&sign_hs256(&past)))
            .await
            .is_ok());
    }

    // --- HSP-578: IAM authority for bearer -----------------------------

    /// Controllable resolver double over the production port: records
    /// every lookup so freshness (one re-resolution per authentication,
    /// no cache) is observable, and can be flipped between linked,
    /// unlinked and failing mid-test like an IAM membership flip.
    #[derive(Default)]
    struct FakeResolver {
        linked: std::sync::Mutex<Option<hodei_authn::LinkedIdentity>>,
        fail: std::sync::Mutex<bool>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeResolver {
        fn linked_for_alice(groups: &[&str]) -> hodei_authn::LinkedIdentity {
            hodei_authn::LinkedIdentity {
                subject: PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
                account: AccountId::new("acme").unwrap(),
                groups: groups
                    .iter()
                    .map(|g| hodei_authz::GroupId::new(*g).unwrap())
                    .collect(),
                attributes: hodei_authz::Attributes::new(),
            }
        }
    }

    #[async_trait]
    impl IdentityLinkResolver for FakeResolver {
        async fn resolve(
            &self,
            external: &ExternalIdentity,
        ) -> Result<Option<hodei_authn::LinkedIdentity>, hodei_authn::AuthnError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // The port receives only the verified pair: assert the
            // issuer is the authenticator's and the subject the
            // token's, never anything derived from claims payloads
            // such as an email address.
            assert_eq!(external.issuer(), ISSUER);
            assert_eq!(external.subject().as_str(), "hrn:hodei:iam::acme:User/alice");
            if *self.fail.lock().unwrap() {
                return Err(hodei_authn::AuthnError::MissingCapability(
                    "fixture resolver outage",
                ));
            }
            Ok(self.linked.lock().unwrap().clone())
        }
    }

    fn auth_with_resolver(resolver: Arc<FakeResolver>) -> JwtAuthenticator {
        test_auth().with_link_resolver(resolver)
    }

    #[tokio::test]
    async fn bearer_with_resolver_takes_groups_from_iam_not_from_token_claims() {
        let resolver = Arc::new(FakeResolver {
            linked: std::sync::Mutex::new(Some(FakeResolver::linked_for_alice(&["readers"]))),
            ..FakeResolver::default()
        });
        let auth = auth_with_resolver(resolver.clone());

        // Token additionally carries group/email claims that the
        // verifier deliberately never reads: membership is IAM's word.
        #[derive(Serialize)]
        struct ClaimsWithExtras {
            #[serde(flatten)]
            base: TestClaims,
            groups: Vec<String>,
            email: String,
        }
        let token = encode(
            &Header::new(Algorithm::HS256),
            &ClaimsWithExtras {
                base: sample_claims(),
                groups: vec!["iam-admins".to_string()],
                email: "alice@elsewhere.example".to_string(),
            },
            &EncodingKey::from_secret(VALID_SECRET_32.as_bytes()),
        )
        .expect("hs256 token");

        let claims = auth
            .authenticate(&Credentials::bearer(&token))
            .await
            .expect("linked bearer authenticates");
        assert_eq!(
            claims.groups(),
            &FakeResolver::linked_for_alice(&["readers"]).groups,
            "groups come from IAM resolution, never from token claims"
        );
        assert_eq!(
            claims.external_identity().map(|e| e.issuer()),
            Some(ISSUER)
        );
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bearer_flip_unlinked_then_linked_changes_the_decision_without_new_credential() {
        let resolver = Arc::new(FakeResolver::default());
        let auth = auth_with_resolver(resolver.clone());
        let token = sign_hs256(&sample_claims());

        // No (issuer, subject) link: refused, exactly like an
        // unlinked login callback.
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&token)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // The flip lands (link + membership) and the SAME credential
        // now authenticates carrying the IAM groups — re-resolution on
        // every authentication, no cache window to wait out.
        *resolver.linked.lock().unwrap() =
            Some(FakeResolver::linked_for_alice(&["readers"]));
        let claims = auth
            .authenticate(&Credentials::bearer(&token))
            .await
            .expect("newly linked bearer authenticates with the same token");
        assert_eq!(claims.groups().len(), 1);
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Withdrawal flips it back on the very next authentication.
        *resolver.linked.lock().unwrap() = None;
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&token)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn bearer_resolver_outage_and_account_mismatch_refuse_fail_closed() {
        let resolver = Arc::new(FakeResolver {
            linked: std::sync::Mutex::new(Some(FakeResolver::linked_for_alice(&[]))),
            fail: std::sync::Mutex::new(true),
            ..FakeResolver::default()
        });
        let auth = auth_with_resolver(resolver.clone());
        let token = sign_hs256(&sample_claims());
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&token)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));

        // Authority answers for another account than the token's:
        // refuse rather than let the principal talk across tenants.
        *resolver.fail.lock().unwrap() = false;
        let mut wrong_account = FakeResolver::linked_for_alice(&[]);
        wrong_account.account = AccountId::new("other").unwrap();
        *resolver.linked.lock().unwrap() = Some(wrong_account);
        assert!(matches!(
            auth.authenticate(&Credentials::bearer(&token)).await,
            Err(AuthenticationError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn bearer_without_resolver_keeps_declared_empty_groups_behaviour() {
        // Pre-HSP-578 contract preserved: no IAM authority wired means
        // HRN claims with no groups — fail-closed, nothing invented,
        // and token group claims still grant nothing.
        let auth = test_auth();
        let claims = auth
            .authenticate(&Credentials::bearer(&sign_hs256(&sample_claims())))
            .await
            .expect("unwired authenticator keeps its declared behaviour");
        assert!(claims.groups().is_empty());
        assert!(claims.external_identity().is_none());
    }
}
