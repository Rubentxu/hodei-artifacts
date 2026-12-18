//! Browser human login (HSP-570): the composition-root wiring of the
//! published `hodei-authn` flow.
//!
//! The declaration lives in `security.authentication` and is validated
//! as a bundle by [`crate::config::SecurityConfig::validate_authentication_login`]
//! (all-or-none, exactly one key source, rotation agreement). This
//! module only maps that declaration onto a crate `ProviderConfig`.
//! URL discipline (https, loopback-only http, no fragment or userinfo,
//! no `?` in the issuer) is the crate's, enforced by
//! `ProviderConfig::validate` here: artifacts keeps no mirror of it.
//!
//! Wiring, when the declaration is present:
//! - discovery is fetched at startup through the crate's reqwest
//!   adapter and the document's issuer must match the declared one
//!   byte-for-byte (a mismatch fails the boot, never a runtime surprise);
//! - the provider registry, the Code+PKCE flow and the crate's
//!   in-memory transaction store are built once: the store is
//!   process-local, so a login started on one replica cannot complete
//!   on another (single-replica deployment until a shared store port
//!   implementation exists);
//! - the crate's `/auth/login` and `/auth/callback` handlers are
//!   returned as a router for [`crate::router::build_router`] to merge.
//! - with sessions ([`wire_oidc_login_with_sessions`]), the callback
//!   also establishes the crate's login session (opaque httpOnly
//!   cookie + double-submit CSRF cookie) and `/me` +
//!   `POST /auth/logout` mount beside login/callback. The session
//!   service re-checks the same link resolver on every validation
//!   under the policy's freshness commitment (authoritative by
//!   default: a withdrawn link or changed evidence invalidates on
//!   that request). The session store is the crate's bounded
//!   in-memory one unless the composition root supplies another
//!   `SessionStore`: process-local, single-replica, exactly like
//!   the transaction store.
//!
//! What is deliberately not wired yet, and says so at startup instead
//! of degrading silently:
//! - No IAM `(issuer, subject)` link authority exists in `hodei-iam`
//!   today (there is no link table or lookup port). The production
//!   resolver therefore resolves no link: every callback fails closed
//!   as unlinked (so no session is ever minted in production yet),
//!   no identity is invented and none is ever derived from an email
//!   claim. Bootstrap declares this gap at error level. The same
//!   resolver is the session layer's revocation source: when IAM
//!   owns links (HSP-572) it plugs in there without this module
//!   changing, and membership withdrawal then invalidates sessions
//!   under the declared freshness commitment.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use hodei_authn::{
    CallbackSink, ClaimMapping, IdentityLinkResolver, InMemoryLoginTransactionStore,
    JwksCachePolicy, KeySource, LinkedIdentity, OidcLoginFlow, ProviderConfig, ProviderId,
    ProviderRegistry, ReqwestJwksFetcher, ReqwestTokenEndpoint, ResolutionMode, RotationPolicy,
    SecretBytes, SecretText, SessionCookiePolicy, SessionPolicy, SessionService, SessionStore,
    SessionWebConfig, SystemClock, TokenPurpose, fetch_discovery, http_client, oidc_login_router,
    oidc_login_router_with_sessions,
};
use hodei_authz::{ExternalIdentity, VerifiedPrincipal};
use jsonwebtoken::jwk::JwkSet;

use crate::config::SecurityConfig;

/// Configuration-side id of the single login provider. The declaration
/// carries exactly one provider (`oidc`), selected by configuration,
/// never by request data.
pub const LOGIN_PROVIDER_ID: &str = "oidc";

fn declared<'a>(value: &'a Option<String>, name: &str) -> Result<&'a str, String> {
    value
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| format!("browser OIDC login (security.authentication): {name} is required"))
}

/// Map the validated declaration onto a crate provider configuration
/// and let the crate validate it. `discovered` carries the endpoints
/// resolved from the issuer's discovery document at startup;
/// `local_jwks` carries the startup-supplied key set for the
/// `local-jwks-file` source. Every error names the exact cause and
/// never echoes secret material (the crate's errors are static,
/// log-safe strings).
pub fn provider_config(
    security: &SecurityConfig,
    discovered: &hodei_authn::DiscoveredEndpoints,
    local_jwks: Option<JwkSet>,
) -> Result<ProviderConfig, String> {
    let issuer = declared(&security.authentication_issuer, "issuer")?;
    let client_id = declared(&security.authentication_client_id, "client id")?;
    let redirect_uri = declared(&security.authentication_redirect_uri, "redirect URI")?;
    let key_source_name = declared(&security.authentication_key_source, "key source")?;
    let rotation_name = declared(&security.authentication_rotation, "rotation")?;
    let rotation = match rotation_name {
        "reload" => RotationPolicy::Reload,
        "restart" => RotationPolicy::RestartRequired,
        other => {
            return Err(format!(
                "browser OIDC login (security.authentication): unsupported rotation {other:?}"
            ));
        }
    };
    let key_source = match key_source_name {
        "remote-jwks" => {
            let declared_jwks_url = declared(&security.authentication_jwks_url, "JWKS URL")?;
            if declared_jwks_url != discovered.jwks_uri {
                return Err(format!(
                    "browser OIDC login (security.authentication): declared JWKS URL {declared_jwks_url:?} does not match the discovery document's jwks_uri {:?}",
                    discovered.jwks_uri
                ));
            }
            KeySource::RemoteJwks {
                jwks_uri: discovered.jwks_uri.clone(),
            }
        }
        "local-jwks-file" => KeySource::LocalJwks {
            jwks: local_jwks.ok_or_else(|| {
                "browser OIDC login (security.authentication): local-jwks-file source without a loaded JWKS set".to_string()
            })?,
        },
        "hs256" => {
            let secret = security.authentication_hs256_secret.as_deref().ok_or_else(|| {
                "browser OIDC login (security.authentication): hs256 source without its_secret (supplied from a Secret reference)"
                    .to_string()
            })?;
            KeySource::Hs256 {
                secret: SecretBytes::hs256(secret.as_bytes()).map_err(|error| {
                    format!("browser OIDC login (security.authentication): {error}")
                })?,
            }
        }
        other => {
            return Err(format!(
                "browser OIDC login (security.authentication): unsupported key source {other:?}"
            ));
        }
    };
    let client_secret = match &security.authentication_client_secret {
        Some(secret) => Some(SecretText::new(secret.clone()).map_err(|error| {
            format!("browser OIDC login (security.authentication): client secret: {error}")
        })?),
        None => None,
    };
    let config = ProviderConfig {
        id: ProviderId::new(LOGIN_PROVIDER_ID)
            .map_err(|error| format!("browser OIDC login (security.authentication): {error}"))?,
        purpose: TokenPurpose::HumanLogin,
        issuer: issuer.to_string(),
        client_id: Some(client_id.to_string()),
        audience: None,
        redirect_uri: Some(redirect_uri.to_string()),
        authorization_endpoint: Some(discovered.authorization_endpoint.clone()),
        token_endpoint: Some(discovered.token_endpoint.clone()),
        scopes: vec!["openid".to_string()],
        key_source,
        rotation,
        jwks_cache: JwksCachePolicy::default(),
        claim_mapping: ClaimMapping::default(),
        resolution: ResolutionMode::LinkedByIssuerSubject,
        client_secret,
    };
    // The crate is the authority for every provider invariant (URL
    // discipline included: an issuer carrying `?` is refused here).
    config
        .validate()
        .map_err(|error| format!("browser OIDC login (security.authentication): {error}"))?;
    Ok(config)
}

fn load_local_jwks(security: &SecurityConfig) -> Result<Option<JwkSet>, String> {
    if security.authentication_key_source.as_deref() != Some("local-jwks-file") {
        return Ok(None);
    }
    let path = declared(&security.authentication_jwks_path, "JWKS file path")?;
    let text = std::fs::read_to_string(path).map_err(|error| {
        format!(
            "browser OIDC login (security.authentication): cannot read JWKS file {path}: {error}"
        )
    })?;
    let jwks: JwkSet = serde_json::from_str(&text).map_err(|error| {
        format!("browser OIDC login (security.authentication): invalid JWKS file {path}: {error}")
    })?;
    Ok(Some(jwks))
}

/// The flow built from a declared `security.authentication`:
/// discovery verified at startup, one provider in the registry, the
/// crate's Code+PKCE flow over its reqwest token/JWKS adapters, and
/// the clock every piece shares. Any failure is a startup error
/// with the exact cause; nothing falls back to another provider or
/// to bearer-only behaviour.
async fn build_login_flow(
    security: &SecurityConfig,
    resolver: Arc<dyn IdentityLinkResolver>,
) -> Result<
    (
        Arc<OidcLoginFlow>,
        hodei_authn::DiscoveredEndpoints,
        Arc<dyn hodei_authn::Clock>,
    ),
    String,
> {
    let issuer = declared(&security.authentication_issuer, "issuer")?;
    let client = http_client(hodei_authn::DEFAULT_HTTP_TIMEOUT_SECS).map_err(|error| {
        format!(
            "browser OIDC login (security.authentication): could not build the HTTP client: {error}"
        )
    })?;
    let discovered = fetch_discovery(&client, issuer).await.map_err(|error| {
        format!(
            "browser OIDC login (security.authentication): discovery failed for the declared issuer: {error}"
        )
    })?;
    let local_jwks = load_local_jwks(security)?;
    let provider = provider_config(security, &discovered, local_jwks)?;
    let clock: Arc<dyn hodei_authn::Clock> = Arc::new(SystemClock);
    let registry = Arc::new(
        ProviderRegistry::new(
            vec![provider],
            resolver,
            Arc::new(ReqwestJwksFetcher::new(client.clone())),
            clock.clone(),
        )
        .map_err(|error| format!("browser OIDC login (security.authentication): {error}"))?,
    );
    let flow = Arc::new(OidcLoginFlow::new(
        registry,
        Arc::new(ReqwestTokenEndpoint::new(client)),
        clock.clone(),
    ));
    Ok((flow, discovered, clock))
}

/// Build the login router for a declared `security.authentication`,
/// with the crate's bounded in-memory transaction store and browser
/// handlers. No session is issued: the sink alone continues the
/// flow (the pre-session wiring, kept for composition roots that
/// establish their own continuation).
pub async fn wire_oidc_login(
    security: &SecurityConfig,
    resolver: Arc<dyn IdentityLinkResolver>,
    sink: Arc<dyn CallbackSink>,
) -> Result<Router, String> {
    let (flow, _discovered, clock) = build_login_flow(security, resolver).await?;
    let store = Arc::new(InMemoryLoginTransactionStore::new(clock));
    Ok(oidc_login_router(flow, store, sink))
}

/// Whether session cookies carry `Secure` for this deployment: yes
/// exactly when the registered redirect URI is https. Loopback http
/// (local development, fixture IdP) is the only insecure case, and
/// it is visible in the declaration rather than guessed from hosts.
pub(crate) fn cookie_secure_for_redirect(redirect_uri: &str) -> bool {
    redirect_uri
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// The RP-initiated logout return address: the origin of the
/// registered redirect URI with path `/`. The redirect URI has
/// already passed the crate's URL discipline via `provider_config`;
/// this derivation only reuses its scheme and authority.
pub(crate) fn post_logout_redirect_uri_for(redirect_uri: &str) -> Result<String, String> {
    let (scheme, rest) = redirect_uri.split_once("://").ok_or_else(|| {
        format!(
            "browser OIDC login (security.authentication): redirect URI {redirect_uri:?} has no scheme for the post-logout derivation"
        )
    })?;
    let authority = rest.split('/').next().unwrap_or_default();
    if scheme.is_empty() || authority.is_empty() {
        return Err(format!(
            "browser OIDC login (security.authentication): redirect URI {redirect_uri:?} has no authority for the post-logout derivation"
        ));
    }
    Ok(format!("{scheme}://{authority}/"))
}

fn session_web_config(
    security: &SecurityConfig,
    discovered: &hodei_authn::DiscoveredEndpoints,
) -> Result<SessionWebConfig, String> {
    let redirect_uri = declared(&security.authentication_redirect_uri, "redirect URI")?;
    let client_id = declared(&security.authentication_client_id, "client id")?;
    let config = SessionWebConfig {
        cookies: SessionCookiePolicy {
            secure: cookie_secure_for_redirect(redirect_uri),
            ..SessionCookiePolicy::default()
        },
        end_session_endpoint: discovered.end_session_endpoint.clone(),
        post_logout_redirect_uri: post_logout_redirect_uri_for(redirect_uri)?,
        client_id: Some(client_id.to_string()),
    };
    config.validate().map_err(|error| {
        format!("browser OIDC login (security.authentication): session web configuration: {error}")
    })?;
    Ok(config)
}

/// What session wiring mounts: the login/callback/me/logout router
/// plus the session service handle (for administrative revocation
/// once IAM owns memberships, and for tests).
pub struct SessionWiring {
    pub router: Router,
    pub sessions: Arc<SessionService>,
}

/// Build the login router with observable login sessions (HSP-571):
/// everything [`wire_oidc_login`] builds, plus a `SessionService`
/// over `store` and `policy` — the same resolver instance re-checks
/// every session validation (the revocation source), and the flow
/// itself is the refresher. The cookie `Secure` attribute follows
/// the redirect URI scheme; the federated-logout endpoint comes
/// from discovery when the provider advertises one.
pub async fn wire_oidc_login_with_sessions(
    security: &SecurityConfig,
    resolver: Arc<dyn IdentityLinkResolver>,
    sink: Arc<dyn CallbackSink>,
    policy: SessionPolicy,
    store: Arc<dyn SessionStore>,
) -> Result<SessionWiring, String> {
    let (flow, discovered, clock) = build_login_flow(security, resolver.clone()).await?;
    let web = session_web_config(security, &discovered)?;
    let sessions = Arc::new(
        SessionService::new(store, resolver, clock.clone(), policy)
            .map_err(|error| {
                format!(
                    "browser OIDC login (security.authentication): login session service: {error}"
                )
            })?
            .with_refresher(flow.clone()),
    );
    let transactions = Arc::new(InMemoryLoginTransactionStore::new(clock));
    let router = oidc_login_router_with_sessions(flow, transactions, sink, sessions.clone(), web);
    Ok(SessionWiring { router, sessions })
}

/// Production link resolver until IAM owns a link authority.
///
/// `hodei-iam` keeps people and memberships but has no
/// `(issuer, subject)` link table or lookup port yet, so there is
/// nothing truthful to resolve against: this resolver resolves no
/// link, invents none and never derives one from an email claim.
/// Every callback therefore fails closed as unlinked (and no login
/// session is minted). Bootstrap declares this gap at error level
/// at startup. Replacing this resolver with the IAM-backed one
/// (HSP-572) is simultaneously the login link authority and the
/// session layer's revocation source: session validations
/// re-resolve through the very same port on every request under
/// the authoritative freshness commitment, so a withdrawn link
/// or membership there invalidates live sessions at once.
#[derive(Debug, Default)]
pub struct NoLinkTableResolver;

#[async_trait]
impl IdentityLinkResolver for NoLinkTableResolver {
    async fn resolve(
        &self,
        _external: &ExternalIdentity,
    ) -> Result<Option<LinkedIdentity>, hodei_authn::AuthnError> {
        Ok(None)
    }
}

/// Production continuation after a verified login.
///
/// The verified principal is recorded (subject, account and the
/// verified external `(issuer, subject)` only — no token or proof
/// material) and the browser is redirected to `/`. When sessions
/// are wired, the crate's handlers establish the login session
/// right after this hook succeeds; this sink neither sees tokens
/// nor sets cookies.
#[derive(Debug, Default)]
pub struct ConsoleLoginSink;

#[async_trait]
impl CallbackSink for ConsoleLoginSink {
    async fn on_authenticated(
        &self,
        principal: VerifiedPrincipal,
        external: ExternalIdentity,
    ) -> Result<String, hodei_authn::AuthnError> {
        tracing::info!(
            subject = %principal.subject().as_str(),
            account = %principal.account().as_str(),
            issuer = %external.issuer(),
            external_subject = %external.subject().as_str(),
            "browser OIDC login verified"
        );
        Ok("/".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hodei_authn::DiscoveredEndpoints;

    fn discovered() -> DiscoveredEndpoints {
        DiscoveredEndpoints {
            issuer: "https://idp.example.test".to_string(),
            authorization_endpoint: "https://idp.example.test/authorize".to_string(),
            token_endpoint: "https://idp.example.test/token".to_string(),
            jwks_uri: "https://idp.example.test/jwks".to_string(),
            end_session_endpoint: Some("https://idp.example.test/endsession".to_string()),
        }
    }

    fn remote_oidc() -> SecurityConfig {
        SecurityConfig {
            authentication_provider: Some("oidc".into()),
            authentication_issuer: Some("https://idp.example.test".into()),
            authentication_client_id: Some("hodei-web".into()),
            authentication_redirect_uri: Some("https://app.example.test/auth/callback".into()),
            authentication_key_source: Some("remote-jwks".into()),
            authentication_jwks_url: Some("https://idp.example.test/jwks".into()),
            authentication_rotation: Some("reload".into()),
            ..SecurityConfig::default()
        }
    }

    #[test]
    fn mapping_builds_the_login_provider_and_the_crate_validates_urls() {
        let config = provider_config(&remote_oidc(), &discovered(), None).expect("mapping");
        assert_eq!(config.purpose, TokenPurpose::HumanLogin);
        assert_eq!(config.client_id.as_deref(), Some("hodei-web"));
        assert_eq!(config.audience, None);
        assert_eq!(config.resolution, ResolutionMode::LinkedByIssuerSubject);

        // The crate's URL discipline is authoritative at wiring time:
        // an issuer carrying a query is refused even though the
        // artifacts declaration validator (all-or-none, one source,
        // rotation) does not mirror URL rules any more.
        let mut query_issuer = remote_oidc();
        query_issuer.authentication_issuer = Some("https://idp.example.test?tenant=x".into());
        assert!(
            query_issuer.validate_authentication_login().is_ok(),
            "declaration shape is complete; URL rules belong to the crate"
        );
        let error = provider_config(&query_issuer, &discovered(), None)
            .expect_err("crate must refuse an issuer with a query");
        assert!(error.contains("issuer"), "{error}");

        // Plain-http remote issuers are refused by the crate too.
        let mut plain = remote_oidc();
        plain.authentication_issuer = Some("http://idp.example.test".into());
        assert!(provider_config(&plain, &discovered(), None).is_err());

        // A declared JWKS URL that disagrees with discovery fails with
        // the exact cause, instead of trusting either one silently.
        let mut drifted = remote_oidc();
        drifted.authentication_jwks_url = Some("https://idp.example.test/other-jwks".into());
        let error =
            provider_config(&drifted, &discovered(), None).expect_err("JWKS drift must fail");
        assert!(error.contains("does not match"), "{error}");
    }

    #[test]
    fn mapping_rejects_short_hs256_secret_without_echoing_it() {
        let mut hs256 = remote_oidc();
        hs256.authentication_key_source = Some("hs256".into());
        hs256.authentication_jwks_url = None;
        hs256.authentication_rotation = Some("restart".into());
        hs256.authentication_hs256_secret = Some("hs256-login-secret-too-short".into());
        let error =
            provider_config(&hs256, &discovered(), None).expect_err("short HS256 secret must fail");
        assert!(error.contains("32 bytes"), "{error}");
        assert!(!error.contains("too-short"), "secret leaked: {error}");
    }

    #[test]
    fn session_cookie_secure_follows_the_redirect_uri_scheme() {
        assert!(cookie_secure_for_redirect(
            "https://app.example.test/auth/callback"
        ));
        assert!(cookie_secure_for_redirect(
            "HTTPS://app.example.test/auth/callback"
        ));
        assert!(!cookie_secure_for_redirect(
            "http://127.0.0.1:8080/auth/callback"
        ));
        assert!(!cookie_secure_for_redirect(
            "app.example.test/auth/callback"
        ));
    }

    #[test]
    fn post_logout_uri_is_the_redirect_origin() {
        assert_eq!(
            post_logout_redirect_uri_for("https://app.example.test/auth/callback").expect("origin"),
            "https://app.example.test/"
        );
        assert_eq!(
            post_logout_redirect_uri_for("http://127.0.0.1:8080/auth/callback?x=1")
                .expect("origin"),
            "http://127.0.0.1:8080/"
        );
        assert!(post_logout_redirect_uri_for("not-a-uri").is_err());
        assert!(post_logout_redirect_uri_for("https:///auth/callback").is_err());
    }

    #[test]
    fn session_web_config_carries_discovery_and_declared_values() {
        let security = remote_oidc();
        let config = session_web_config(&security, &discovered()).expect("web config");
        assert!(config.cookies.secure, "https redirect => Secure cookies");
        assert_eq!(
            config.end_session_endpoint.as_deref(),
            Some("https://idp.example.test/endsession")
        );
        assert_eq!(config.post_logout_redirect_uri, "https://app.example.test/");
        assert_eq!(config.client_id.as_deref(), Some("hodei-web"));

        // Without an advertised end-session endpoint the config
        // stays honestly local: no endpoint is invented.
        let mut silent = discovered();
        silent.end_session_endpoint = None;
        let config = session_web_config(&security, &silent).expect("web config");
        assert_eq!(config.end_session_endpoint, None);
    }
}
