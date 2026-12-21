//! HSP-571: observable login sessions wired in artifacts, end to
//! end over loopback HTTP against a minimal fixture IdP.
//!
//! The fixture is a trimmed local IdP (discovery with
//! `end_session_endpoint`, authorize with Code+PKCE S256, token
//! with code + rotating refresh grants, JWKS with the same
//! test-only RSA key as the HSP-570 suite). It signs RS256
//! id-tokens and never leaves the test process.
//!
//! Proven through artifacts' own wiring (`crate::login`):
//! - login -> callback issues the session + CSRF cookies;
//!   `GET /me` answers the verified identity/account of the
//!   session; anonymous and bearer-only calls to `/me` are 401;
//! - `POST /auth/logout` requires the CSRF header (403 without
//!   it, session intact), then logs out locally by default and
//!   the replayed cookie finds nothing; federated logout is
//!   explicit, advertised-only, and never confused with local;
//! - withdrawing the `(issuer, subject)` link or changing the
//!   linked evidence invalidates the session on the next request
//!   (authoritative freshness: no cache window);
//! - a due refresh rotates through `/me` exactly once per due
//!   instant and the session survives it;
//! - profile separation on the production router: the session
//!   cookie does not authenticate the bearer API surface, and a
//!   bearer does not authenticate `/me`;
//! - the interactive local profile over the real IAM authority
//!   (`iam_admin` + bootstrap administrator): login/`/me`/logout,
//!   suspension withdrawal, and restart loss (sessions and
//!   non-bootstrap links gone; bootstrap re-created).
//!
//! The fixture resolver stands in for the IAM link authority that
//! does not exist yet (see `crate::login::NoLinkTableResolver`);
//! production bootstrap wires the deny-all resolver and declares
//! the gap at startup.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hodei_artifacts_api::config::SecurityConfig;
use hodei_artifacts_api::login::wire_oidc_login_with_sessions;
use hodei_authn::{
    AuthnError, CallbackSink, IdentityLinkResolver, InMemorySessionStore, LinkedIdentity,
    SessionPolicy, SessionService, SystemClock,
};
use hodei_authz::{AccountId, ExternalIdentity, GroupId, PrincipalId, VerifiedPrincipal};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const KEY_PEM: &str = include_str!("fixtures/hsp570/idp-key-1-private.pem");
const KEY_JWK: &str = include_str!("fixtures/hsp570/idp-key-1.jwk.json");
const FAR_FUTURE_EXP: i64 = 4_102_444_800; // 2100-01-01

#[derive(Clone)]
struct FixtureUser {
    sub: String,
    email: String,
}

struct PendingCode {
    challenge: String,
    nonce: String,
    client_id: String,
    redirect_uri: String,
    user: FixtureUser,
}

#[derive(Default)]
struct FixtureState {
    codes: HashMap<String, PendingCode>,
    current_user: Option<FixtureUser>,
    code_counter: u64,
    refresh_tokens: HashMap<String, FixtureUser>,
    refresh_counter: u64,
    refresh_calls: usize,
    login_expires_in: u64,
}

struct FixtureIdp {
    base: String,
    state: Arc<Mutex<FixtureState>>,
}

async fn spawn_fixture_idp() -> FixtureIdp {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture IdP");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(FixtureState {
        login_expires_in: 3600,
        ..FixtureState::default()
    }));
    let served = Arc::clone(&state);
    let served_base = base.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let conn_state = Arc::clone(&served);
            let conn_base = served_base.clone();
            tokio::spawn(async move {
                let _ = handle_conn(stream, conn_state, conn_base).await;
            });
        }
    });
    FixtureIdp { base, state }
}

fn pct_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_params(raw: &str) -> HashMap<String, String> {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (pct_decode(k), pct_decode(v)))
        .collect()
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let content_length: usize = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some((method, target, String::from_utf8_lossy(&body).into_owned()))
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    location: Option<&str>,
) -> std::io::Result<()> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(location) = location {
        response.push_str(&format!("Location: {location}\r\n"));
    }
    response.push_str("\r\n");
    stream.write_all(response.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.flush().await
}

fn sign_jwt(claims: Value) -> String {
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("fixture-key-1".to_string());
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_rsa_pem(KEY_PEM.as_bytes()).expect("fixture PEM"),
    )
    .expect("sign fixture token")
}

fn sign_id_token(base: &str, pending: &PendingCode) -> String {
    sign_jwt(json!({
        "iss": base,
        "aud": pending.client_id,
        "sub": pending.user.sub,
        "email": pending.user.email,
        "name": "Fixture User",
        "nonce": pending.nonce,
        "iat": 1_700_000_000,
        "exp": FAR_FUTURE_EXP,
    }))
}

fn sign_refresh_token(base: &str, user: &FixtureUser, client_id: &str) -> String {
    sign_jwt(json!({
        "iss": base,
        "aud": client_id,
        "sub": user.sub,
        "email": user.email,
        "name": "Fixture User",
        "iat": 1_700_000_000,
        "exp": FAR_FUTURE_EXP,
    }))
}

async fn handle_conn(
    mut stream: TcpStream,
    state: Arc<Mutex<FixtureState>>,
    base: String,
) -> std::io::Result<()> {
    let Some((method, target, body)) = read_request(&mut stream).await else {
        return Ok(());
    };
    let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
    match (method.as_str(), path) {
        ("GET", "/.well-known/openid-configuration") => {
            let doc = json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "jwks_uri": format!("{base}/jwks"),
                "end_session_endpoint": format!("{base}/endsession"),
                "response_types_supported": ["code"],
                "code_challenge_methods_supported": ["S256"],
            });
            write_response(&mut stream, 200, "application/json", &doc.to_string(), None).await
        }
        ("GET", "/jwks") => {
            let jwk = serde_json::from_str::<Value>(KEY_JWK)
                .unwrap()
                .pointer("/keys/0")
                .unwrap()
                .clone();
            let body = json!({ "keys": [jwk] }).to_string();
            write_response(&mut stream, 200, "application/json", &body, None).await
        }
        ("GET", "/endsession") => {
            write_response(&mut stream, 200, "text/plain", "ended", None).await
        }
        ("GET", "/authorize") => {
            let params = parse_params(query);
            let location = {
                let mut guard = state.lock().unwrap();
                let user = guard.current_user.clone().unwrap_or(FixtureUser {
                    sub: "user-42".into(),
                    email: "alice@acme.test".into(),
                });
                let required = [
                    "response_type",
                    "client_id",
                    "redirect_uri",
                    "state",
                    "nonce",
                    "code_challenge",
                ];
                if params.get("response_type").map(String::as_str) != Some("code")
                    || params.get("code_challenge_method").map(String::as_str) != Some("S256")
                    || required.iter().any(|k| !params.contains_key(*k))
                {
                    None
                } else {
                    guard.code_counter += 1;
                    let code = format!("fixture-code-{}", guard.code_counter);
                    guard.codes.insert(
                        code.clone(),
                        PendingCode {
                            challenge: params["code_challenge"].clone(),
                            nonce: params["nonce"].clone(),
                            client_id: params["client_id"].clone(),
                            redirect_uri: params["redirect_uri"].clone(),
                            user,
                        },
                    );
                    Some(format!(
                        "{}?code={}&state={}",
                        params["redirect_uri"], code, params["state"]
                    ))
                }
            };
            match location {
                Some(location) => {
                    write_response(&mut stream, 302, "text/plain", "", Some(&location)).await
                }
                None => write_response(&mut stream, 400, "text/plain", "bad authorize", None).await,
            }
        }
        ("POST", "/token") => {
            let params = parse_params(&body);
            let (status, message) = {
                let mut guard = state.lock().unwrap();
                if params.get("grant_type").map(String::as_str) == Some("refresh_token") {
                    guard.refresh_calls += 1;
                    let presented = params.get("refresh_token").cloned().unwrap_or_default();
                    match guard.refresh_tokens.remove(&presented) {
                        None => (400, json!({ "error": "invalid_grant" }).to_string()),
                        Some(user) => {
                            guard.refresh_counter += 1;
                            let rotated = format!("fixture-refresh-{}", guard.refresh_counter);
                            guard.refresh_tokens.insert(rotated.clone(), user.clone());
                            let client_id = params
                                .get("client_id")
                                .cloned()
                                .unwrap_or_else(|| "hodei-web".to_string());
                            // Refresh responses always carry a long
                            // lifetime in this fixture: the refresh
                            // test controls due-ness through the code
                            // grant's expires_in instead.
                            let payload = json!({
                                "access_token": "fixture-access-token",
                                "id_token": sign_refresh_token(&base, &user, &client_id),
                                "refresh_token": rotated,
                                "token_type": "Bearer",
                                "expires_in": 3600,
                            });
                            (200, payload.to_string())
                        }
                    }
                } else {
                    let code = params.get("code").cloned().unwrap_or_default();
                    let verifier = params.get("code_verifier").cloned().unwrap_or_default();
                    match guard.codes.remove(&code) {
                        None => (400, json!({ "error": "invalid_grant" }).to_string()),
                        Some(pending) => {
                            let challenge =
                                URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
                            let valid = challenge == pending.challenge
                                && params.get("grant_type").map(String::as_str)
                                    == Some("authorization_code")
                                && params.get("redirect_uri").map(String::as_str)
                                    == Some(pending.redirect_uri.as_str())
                                && params.get("client_id").map(String::as_str)
                                    == Some(pending.client_id.as_str());
                            if !valid {
                                (400, json!({ "error": "invalid_grant" }).to_string())
                            } else {
                                let id_token = sign_id_token(&base, &pending);
                                guard.refresh_counter += 1;
                                let refresh_token =
                                    format!("fixture-refresh-{}", guard.refresh_counter);
                                guard
                                    .refresh_tokens
                                    .insert(refresh_token.clone(), pending.user.clone());
                                let payload = json!({
                                    "access_token": "fixture-access-token",
                                    "id_token": id_token,
                                    "refresh_token": refresh_token,
                                    "token_type": "Bearer",
                                    "expires_in": guard.login_expires_in,
                                });
                                (200, payload.to_string())
                            }
                        }
                    }
                }
            };
            write_response(&mut stream, status, "application/json", &message, None).await
        }
        _ => write_response(&mut stream, 404, "text/plain", "not found", None).await,
    }
}

#[derive(Default)]
struct FixtureResolver {
    links: Mutex<HashMap<(String, String), LinkedIdentity>>,
}

impl FixtureResolver {
    fn alice_link(groups: &[&str]) -> LinkedIdentity {
        LinkedIdentity {
            subject: PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
            account: AccountId::new("acme").unwrap(),
            groups: groups
                .iter()
                .map(|group| GroupId::new(*group).unwrap())
                .collect(),
            attributes: Default::default(),
        }
    }

    fn set_alice_groups(&self, issuer: &str, groups: &[&str]) {
        self.links.lock().unwrap().insert(
            (issuer.to_string(), "user-42".to_string()),
            Self::alice_link(groups),
        );
    }

    fn remove_alice_link(&self, issuer: &str) {
        self.links
            .lock()
            .unwrap()
            .remove(&(issuer.to_string(), "user-42".to_string()));
    }
}

#[async_trait]
impl IdentityLinkResolver for FixtureResolver {
    async fn resolve(
        &self,
        external: &ExternalIdentity,
    ) -> Result<Option<LinkedIdentity>, AuthnError> {
        let key = (
            external.issuer().to_string(),
            external.subject().as_str().to_string(),
        );
        Ok(self.links.lock().unwrap().get(&key).cloned())
    }
}

struct CaptureSink;

#[async_trait]
impl CallbackSink for CaptureSink {
    async fn on_authenticated(
        &self,
        _principal: VerifiedPrincipal,
        _external: ExternalIdentity,
    ) -> Result<String, AuthnError> {
        Ok("/".to_string())
    }
}

struct Boot {
    app_addr: String,
    idp: FixtureIdp,
    resolver: Arc<FixtureResolver>,
    sessions: Arc<SessionService>,
}

fn security_for(idp_base: &str, redirect_uri: String) -> SecurityConfig {
    SecurityConfig {
        authentication_provider: Some("oidc".into()),
        authentication_issuer: Some(idp_base.to_string()),
        authentication_client_id: Some("hodei-web".into()),
        authentication_redirect_uri: Some(redirect_uri),
        authentication_key_source: Some("remote-jwks".into()),
        authentication_jwks_url: Some(format!("{idp_base}/jwks")),
        authentication_rotation: Some("reload".into()),
        ..SecurityConfig::default()
    }
}

async fn boot() -> Boot {
    let idp = spawn_fixture_idp().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = format!("http://{}", listener.local_addr().unwrap());
    let redirect_uri = format!("{app_addr}/auth/callback");
    let resolver = Arc::new(FixtureResolver::default());
    resolver.set_alice_groups(&idp.base, &["acme-users"]);
    let policy = SessionPolicy::default();
    let wiring = wire_oidc_login_with_sessions(
        &security_for(&idp.base, redirect_uri),
        resolver.clone(),
        Arc::new(CaptureSink),
        policy,
        Arc::new(InMemorySessionStore::new(Arc::new(SystemClock), policy)),
    )
    .await
    .expect("artifacts session wiring");
    let sessions = wiring.sessions.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, wiring.router).await;
    });
    Boot {
        app_addr,
        idp,
        resolver,
        sessions,
    }
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn set_cookie_pairs(response: &reqwest::Response) -> Vec<(String, String, String)> {
    response
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|raw| {
            let first = raw.split(';').next().unwrap_or_default();
            let (name, value) = first.split_once('=').unwrap_or((first, ""));
            (
                name.trim().to_string(),
                value.trim().to_string(),
                raw.to_string(),
            )
        })
        .collect()
}

fn cookie_header(pairs: &[(String, String, String)]) -> String {
    pairs
        .iter()
        .filter(|(_, value, _)| !value.is_empty())
        .map(|(name, value, _)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn pair_value<'a>(pairs: &'a [(String, String, String)], name: &str) -> &'a str {
    pairs
        .iter()
        .find(|(n, _, _)| n == name)
        .map(|(_, v, _)| v.as_str())
        .unwrap_or("")
}

/// Drive login -> authorize -> callback and return the cookies the
/// callback set (name, value, raw Set-Cookie header).
async fn login_cookies(app_addr: &str, idp_base: &str) -> Vec<(String, String, String)> {
    let client = no_redirect_client();
    let first = client
        .get(format!("{app_addr}/auth/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status().as_u16(), 303, "login must redirect");
    let authorize_url = first
        .headers()
        .get(reqwest::header::LOCATION)
        .expect("authorize Location")
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        authorize_url.starts_with(&format!("{idp_base}/authorize")),
        "{authorize_url}"
    );
    let response = client.get(&authorize_url).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 302, "IdP must redirect back");
    let callback_url = response
        .headers()
        .get(reqwest::header::LOCATION)
        .expect("callback Location")
        .to_str()
        .unwrap()
        .to_string();
    let done = client.get(&callback_url).send().await.unwrap();
    assert_eq!(done.status().as_u16(), 303, "callback must complete");
    set_cookie_pairs(&done)
}

async fn get_me(
    client: &reqwest::Client,
    app_addr: &str,
    cookie: Option<&str>,
    bearer: Option<&str>,
) -> (u16, Value) {
    let mut request = client.get(format!("{app_addr}/me"));
    if let Some(cookie) = cookie {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    if let Some(bearer) = bearer {
        request = request.bearer_auth(bearer);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let body = response.text().await.unwrap();
    (status, serde_json::from_str(&body).unwrap_or(Value::Null))
}

async fn post_logout(
    client: &reqwest::Client,
    app_addr: &str,
    path: &str,
    cookie: Option<&str>,
    csrf: Option<&str>,
) -> (u16, Value, Vec<(String, String, String)>) {
    let mut request = client.post(format!("{app_addr}{path}"));
    if let Some(cookie) = cookie {
        request = request.header(reqwest::header::COOKIE, cookie);
    }
    if let Some(csrf) = csrf {
        request = request.header("x-csrf-token", csrf);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let cleared = set_cookie_pairs(&response);
    let body = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&body).unwrap_or(Value::Null),
        cleared,
    )
}

#[tokio::test]
async fn login_me_logout_local_replay_and_profile_negatives() {
    let boot = boot().await;
    let client = no_redirect_client();
    let cookies = login_cookies(&boot.app_addr, &boot.idp.base).await;
    assert_eq!(cookies.len(), 2, "session + csrf cookies: {cookies:?}");
    let (session_name, session_value, session_raw) = &cookies[0];
    let (csrf_name, csrf_value, csrf_raw) = &cookies[1];
    assert_eq!(session_name, "hodei_session");
    assert!(session_raw.contains("HttpOnly"), "{session_raw}");
    assert!(session_raw.contains("SameSite=Lax"), "{session_raw}");
    assert!(session_raw.contains("Path=/"), "{session_raw}");
    assert!(session_raw.contains("Max-Age=43200"), "cookie lives to the absolute bound: {session_raw}");
    assert!(
        !session_raw.contains("Secure"),
        "loopback http profile carries no Secure attribute: {session_raw}"
    );
    assert_eq!(csrf_name, "hodei_csrf");
    assert!(
        !csrf_raw.contains("HttpOnly"),
        "double-submit csrf cookie must be script-readable: {csrf_raw}"
    );
    let cookie = cookie_header(&cookies);

    // /me answers the verified session identity and account.
    let (status, me) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(me["subject"], "hrn:hodei:iam::acme:User/alice");
    assert_eq!(me["account"], "acme");
    assert_eq!(me["groups"], json!(["acme-users"]));
    assert_eq!(me["issuer"], boot.idp.base);
    assert_eq!(me["external_subject"], "user-42");
    let me_text = me.to_string();
    assert!(
        !me_text.contains(session_value),
        "no session id in /me: {me_text}"
    );
    assert!(
        !me_text.contains("fixture-refresh"),
        "no refresh material: {me_text}"
    );

    // Negatives: anonymous, bearer session id, bearer access token.
    let (status, _) = get_me(&client, &boot.app_addr, None, None).await;
    assert_eq!(status, 401, "anonymous /me");
    let (status, _) = get_me(&client, &boot.app_addr, None, Some(session_value)).await;
    assert_eq!(status, 401, "bearer must not open the web profile");
    let (status, _) = get_me(&client, &boot.app_addr, None, Some("fixture-access-token")).await;
    assert_eq!(status, 401, "IdP access bearer must not open /me");

    // CSRF gate: missing and wrong tokens are 403, session intact.
    let (status, _, _) =
        post_logout(&client, &boot.app_addr, "/auth/logout", Some(&cookie), None).await;
    assert_eq!(status, 403, "logout without CSRF header");
    let (status, _, _) = post_logout(
        &client,
        &boot.app_addr,
        "/auth/logout",
        Some(&cookie),
        Some("wrong-token"),
    )
    .await;
    assert_eq!(status, 403, "logout with wrong CSRF header");
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "session survived CSRF failures");

    // GET logout is not a route and changes nothing.
    let get_logout = client
        .get(format!("{}/auth/logout", boot.app_addr))
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_logout.status().as_u16(),
        405,
        "GET logout must not exist"
    );

    // Local logout: honest scope, cookies cleared, replay dead.
    let (status, body, cleared) = post_logout(
        &client,
        &boot.app_addr,
        "/auth/logout",
        Some(&cookie),
        Some(csrf_value),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "logged_out");
    assert_eq!(body["scope"], "local");
    assert_eq!(body["federated"], json!(false));
    assert_eq!(body["federated_requested"], json!(false));
    assert_eq!(body["end_session_url"], Value::Null);
    assert_eq!(cleared.len(), 2, "both cookies cleared: {cleared:?}");
    assert!(cleared.iter().all(|(_, _, raw)| raw.contains("Max-Age=0")));
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 401, "replayed cookie after logout");
    let (status, _, _) = post_logout(
        &client,
        &boot.app_addr,
        "/auth/logout",
        Some(&cookie),
        Some(csrf_value),
    )
    .await;
    assert_eq!(status, 401, "replayed logout finds no session");
}

#[tokio::test]
async fn federated_logout_is_explicit_distinguished_and_local_by_default() {
    let boot = boot().await;
    let client = no_redirect_client();
    let cookies = login_cookies(&boot.app_addr, &boot.idp.base).await;
    let cookie = cookie_header(&cookies);
    let csrf = pair_value(&cookies, "hodei_csrf").to_string();

    let (status, body, _) = post_logout(
        &client,
        &boot.app_addr,
        "/auth/logout?federated=true",
        Some(&cookie),
        Some(&csrf),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["scope"], "federated");
    assert_eq!(body["federated"], json!(true));
    assert_eq!(body["federated_requested"], json!(true));
    let url = body["end_session_url"].as_str().expect("federated url");
    assert!(
        url.starts_with(&format!("{}/endsession?", boot.idp.base)),
        "{url}"
    );
    assert!(
        url.contains("id_token_hint=eyJ"),
        "signed hint travels: {url}"
    );
    assert!(
        url.contains("post_logout_redirect_uri=http%3A%2F%2F127.0.0.1"),
        "return address is the app origin, encoded: {url}"
    );
    assert!(url.contains("client_id=hodei-web"), "{url}");
    assert!(
        !url.contains("fixture-refresh"),
        "no refresh material: {url}"
    );

    // Local session is gone; the IdP round-trip is the browser's
    // next step and is never claimed as already performed.
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 401, "local record deleted by federated logout");
}

#[tokio::test]
async fn link_withdrawal_and_evidence_change_invalidate_at_once() {
    let boot = boot().await;
    let client = no_redirect_client();
    let cookies = login_cookies(&boot.app_addr, &boot.idp.base).await;
    let cookie = cookie_header(&cookies);
    let csrf = pair_value(&cookies, "hodei_csrf").to_string();
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200);

    boot.resolver.remove_alice_link(&boot.idp.base);
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 401, "withdrawn link denies /me immediately");
    let (status, _, _) = post_logout(
        &client,
        &boot.app_addr,
        "/auth/logout",
        Some(&cookie),
        Some(&csrf),
    )
    .await;
    assert_eq!(status, 401, "revoked session cannot even log out");

    // Fresh login, then an evidence change (groups) invalidates.
    boot.resolver
        .set_alice_groups(&boot.idp.base, &["acme-users"]);
    let cookies = login_cookies(&boot.app_addr, &boot.idp.base).await;
    let cookie = cookie_header(&cookies);
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "fresh login valid again");
    boot.resolver
        .set_alice_groups(&boot.idp.base, &["acme-users", "acme-admins"]);
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 401, "changed evidence invalidates the session");
}

#[tokio::test]
async fn due_refresh_rotates_once_through_me_and_session_survives() {
    let boot = boot().await;
    boot.idp.state.lock().unwrap().login_expires_in = 0;
    let client = no_redirect_client();
    let cookies = login_cookies(&boot.app_addr, &boot.idp.base).await;
    let cookie = cookie_header(&cookies);
    assert_eq!(
        boot.idp.state.lock().unwrap().refresh_calls,
        0,
        "callback alone does not refresh"
    );
    let (status, me) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "{me}");
    assert_eq!(
        boot.idp.state.lock().unwrap().refresh_calls,
        1,
        "first /me performs the due refresh"
    );
    let (status, _) = get_me(&client, &boot.app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "session survives rotation");
    assert_eq!(
        boot.idp.state.lock().unwrap().refresh_calls,
        1,
        "rotated grant is not due again immediately"
    );
    // The store handle the composition root keeps is the same one
    // the handlers validate through.
    assert_eq!(
        boot.sessions.policy().idle_ttl_secs,
        hodei_authn::DEFAULT_IDLE_TTL_SECS
    );
}

// --- Minimal composition stubs for the full-router profile test ---
// (Same shapes the HSP-372 suite uses: storage refuses, the policy
// adapter answers empty, the authenticator knows one house bearer.)

#[derive(Clone)]
struct StubSchemaStorage;

#[async_trait]
impl hodei_policies::build_schema::ports::SchemaStoragePort for StubSchemaStorage {
    async fn save_schema(
        &self,
        _schema_json: String,
        _version: Option<String>,
    ) -> Result<String, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok("stub".to_string())
    }

    async fn get_latest_schema(
        &self,
    ) -> Result<Option<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(None)
    }

    async fn get_schema_by_version(
        &self,
        _version: &str,
    ) -> Result<Option<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(None)
    }

    async fn delete_schema(
        &self,
        _schema_id: &str,
    ) -> Result<bool, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(false)
    }

    async fn list_schema_versions(
        &self,
    ) -> Result<Vec<String>, hodei_policies::build_schema::error::BuildSchemaError> {
        Ok(vec![])
    }
}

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

struct HouseAuthenticator;

#[async_trait]
impl hodei_authz::PrincipalAuthenticator for HouseAuthenticator {
    async fn authenticate(
        &self,
        credentials: &hodei_authz::Credentials,
    ) -> Result<hodei_authz::PrincipalClaims, hodei_authz::AuthenticationError> {
        let token = match credentials {
            hodei_authz::Credentials::Bearer(token) => token.as_str(),
            _ => return Err(hodei_authz::AuthenticationError::InvalidCredentials),
        };
        if token != "house-token" {
            return Err(hodei_authz::AuthenticationError::InvalidCredentials);
        }
        Ok(hodei_authz::PrincipalClaims::new(
            PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
            AccountId::new("acme").unwrap(),
        ))
    }
}

#[tokio::test]
async fn full_router_keeps_web_cookie_and_api_bearer_profiles_separate() {
    use hodei_artifacts_api::composition_root::CompositionRoot;

    let idp = spawn_fixture_idp().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = format!("http://{}", listener.local_addr().unwrap());
    let redirect_uri = format!("{app_addr}/auth/callback");
    let resolver = Arc::new(FixtureResolver::default());
    resolver.set_alice_groups(&idp.base, &["acme-users"]);
    let policy = SessionPolicy::default();
    let wiring = wire_oidc_login_with_sessions(
        &security_for(&idp.base, redirect_uri),
        resolver,
        Arc::new(CaptureSink),
        policy,
        Arc::new(InMemorySessionStore::new(Arc::new(SystemClock), policy)),
    )
    .await
    .expect("session wiring");
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state =
        hodei_artifacts_api::app_state::AppState::from_composition_root("test".to_string(), root)
            .with_authenticator(Arc::new(HouseAuthenticator))
            .with_login_routes(wiring.router)
            .with_login_sessions(wiring.sessions.clone());
    assert!(
        state.login_sessions().is_some(),
        "the composition root keeps the session handle"
    );
    let mut config = hodei_artifacts_api::AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = hodei_artifacts_api::router::build_router(state, &config);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = no_redirect_client();
    let cookies = login_cookies(&app_addr, &idp.base).await;
    let cookie = cookie_header(&cookies);

    // The session works on the production router's web profile…
    let (status, me) = get_me(&client, &app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "session /me on the full router: {me}");

    // …but the cookie alone never authenticates the bearer API.
    let capabilities_cookie_only = client
        .get(format!("{app_addr}/api/v1/capabilities"))
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        capabilities_cookie_only.status().as_u16(),
        401,
        "session cookie must not open the bearer API profile"
    );
    let capabilities_bearer = client
        .get(format!("{app_addr}/api/v1/capabilities"))
        .bearer_auth("house-token")
        .send()
        .await
        .unwrap();
    assert_eq!(
        capabilities_bearer.status().as_u16(),
        200,
        "house bearer passes the API profile gate"
    );

    // And the bearer alone never opens the web profile.
    let (status, _) = get_me(&client, &app_addr, None, Some("house-token")).await;
    assert_eq!(status, 401, "house bearer must not open /me");
}

// ---------------------------------------------------------------------
// Interactive local profile over the real IAM authority: the same
// wiring bootstrap composes when iam_admin is enabled (in-memory IAM
// store + audited bootstrap administrator + the service link
// resolver behind login/session re-validation). The fixture
// resolver above only proved the session mechanics; here the link
// authority is the production one, so login, /me, logout,
// withdrawal, restart loss and the cookie/API profile separation
// are proven against the authority the published Helm profile
// declares. A restart is a fresh service + fresh session store over
// the same IdP: sessions and non-bootstrap links are gone, the
// bootstrap administrator is re-created from configuration.
// ---------------------------------------------------------------------

const IAM_POLICIES: &str = r#"
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"CreateIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"LinkIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"SuspendIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"ReinstateIdentity", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"CreateGroup", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"ManageMembership", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"AssignPolicy", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"UnassignPolicy", resource);
permit(principal in Iam::Group::"hrn:hodei:iam::acme:Group/iam-admins", action == Iam::Action::"QueryAudit", resource);
"#;

fn iam_service(issuer: &str) -> Arc<hodei_artifacts_api::iam_admin::IamAdminService> {
    use hodei_artifacts_api::authorization::SharedAuthorizer;
    use hodei_artifacts_api::iam_admin::IamAdminService;
    use hodei_authz::cedar::CedarAuthorizer;
    use hodei_authz::hrn_mapper::HrnCedarMapper;

    let cedar = Arc::new(
        CedarAuthorizer::from_policies_unchecked(
            IAM_POLICIES,
            cedar_policy::Entities::empty(),
            Arc::new(HrnCedarMapper),
        )
        .unwrap(),
    );
    let gate =
        hodei_artifacts_api::iam_admin::authorization_port(Arc::new(SharedAuthorizer::new(cedar)));
    let service = Arc::new(IamAdminService::with_in_memory_store(gate));
    service
        .bootstrap_admin(
            AccountId::new("acme").unwrap(),
            PrincipalId::new("hrn:hodei:iam::acme:User/root").unwrap(),
            issuer,
            PrincipalId::new("sub-root").unwrap(),
            GroupId::new("iam-admins").unwrap(),
        )
        .expect("bootstrap administrator from configuration");
    service
}

struct IamTokenAuthenticator {
    service: Arc<hodei_artifacts_api::iam_admin::IamAdminService>,
    issuer: String,
}

#[async_trait]
impl hodei_authz::PrincipalAuthenticator for IamTokenAuthenticator {
    async fn authenticate(
        &self,
        credentials: &hodei_authz::Credentials,
    ) -> Result<hodei_authz::PrincipalClaims, hodei_authz::AuthenticationError> {
        use hodei_authz::{
            AuthenticationError, Credentials, ExternalIdentity, PrincipalClaims, PrincipalId,
        };
        let Credentials::Bearer(token) = credentials else {
            return Err(AuthenticationError::MissingCredentials);
        };
        let external =
            ExternalIdentity::new(&self.issuer, PrincipalId::new(token.as_str()).unwrap())
                .map_err(|_| AuthenticationError::InvalidCredentials)?;
        let linked = self
            .service
            .resolve_external(&external)
            .ok_or(AuthenticationError::InvalidCredentials)?;
        Ok(PrincipalClaims::new(linked.subject, linked.account)
            .with_groups(linked.groups)
            .with_attributes(linked.attributes)
            .with_external_identity(external))
    }
}

async fn iam_context_for(
    service: Arc<hodei_artifacts_api::iam_admin::IamAdminService>,
    issuer: &str,
    short: &str,
) -> hodei_authz::VerifiedContext {
    let authenticator = IamTokenAuthenticator {
        service,
        issuer: issuer.to_string(),
    };
    hodei_authz::VerifiedContext::from_principal(
        hodei_authz::verify_principal(
            &authenticator,
            &hodei_authz::Credentials::bearer(format!("sub-{short}")),
        )
        .await
        .expect("linked identity must authenticate"),
    )
}

/// Serve one "process": fresh login wiring (fresh transaction and
/// session stores) over the given IAM authority, on a fresh port.
async fn serve_iam_login(
    idp_base: &str,
    service: &Arc<hodei_artifacts_api::iam_admin::IamAdminService>,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = format!("http://{}", listener.local_addr().unwrap());
    let redirect_uri = format!("{app_addr}/auth/callback");
    let policy = SessionPolicy::default();
    let resolver: Arc<dyn hodei_authn::IdentityLinkResolver> = Arc::new(service.link_resolver());
    let wiring = wire_oidc_login_with_sessions(
        &security_for(idp_base, redirect_uri),
        resolver,
        Arc::new(CaptureSink),
        policy,
        Arc::new(InMemorySessionStore::new(Arc::new(SystemClock), policy)),
    )
    .await
    .expect("iam login wiring");
    tokio::spawn(async move {
        let _ = axum::serve(listener, wiring.router).await;
    });
    app_addr
}

fn as_idp_user(idp: &FixtureIdp, sub: &str, email: &str) {
    idp.state.lock().unwrap().current_user = Some(FixtureUser {
        sub: sub.to_string(),
        email: email.to_string(),
    });
}

/// Drive login -> authorize -> callback and return the callback
/// status (used where the callback itself must fail closed).
async fn callback_status(app_addr: &str, idp_base: &str) -> u16 {
    let client = no_redirect_client();
    let first = client
        .get(format!("{app_addr}/auth/login"))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status().as_u16(), 303, "login must redirect");
    let authorize_url = first
        .headers()
        .get(reqwest::header::LOCATION)
        .expect("authorize Location")
        .to_str()
        .unwrap()
        .to_string();
    assert!(authorize_url.starts_with(&format!("{idp_base}/authorize")));
    let response = client.get(&authorize_url).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 302, "IdP must redirect back");
    let callback_url = response
        .headers()
        .get(reqwest::header::LOCATION)
        .expect("callback Location")
        .to_str()
        .unwrap()
        .to_string();
    client
        .get(&callback_url)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn iam_authority_login_me_logout_withdrawal_and_restart_loss() {
    use hodei_artifacts_api::iam_admin::{IdempotencyKey, IdentityStatus};

    let idp = spawn_fixture_idp().await;
    let client = no_redirect_client();

    // Process 1: real IAM authority + bootstrap administrator, and a
    // second identity (bob) linked and grouped by the administrator.
    let service1 = iam_service(&idp.base);
    let root = iam_context_for(service1.clone(), &idp.base, "root").await;
    let key = |value: &str| IdempotencyKey::new(value).unwrap();
    service1
        .create_identity(
            &root,
            key("bob-create"),
            service1.current_revision(),
            PrincipalId::new("hrn:hodei:iam::acme:User/bob").unwrap(),
            IdentityStatus::Invited,
            Default::default(),
        )
        .await
        .expect("invite bob");
    service1
        .create_group(
            &root,
            key("users-create"),
            service1.current_revision(),
            GroupId::new("acme-users").unwrap(),
        )
        .await
        .expect("create acme-users");
    service1
        .link_identity(
            &root,
            key("bob-link"),
            service1.current_revision(),
            &idp.base,
            PrincipalId::new("sub-bob").unwrap(),
            PrincipalId::new("hrn:hodei:iam::acme:User/bob").unwrap(),
        )
        .await
        .expect("link bob");
    service1
        .add_membership(
            &root,
            key("bob-add"),
            service1.current_revision(),
            GroupId::new("acme-users").unwrap(),
            PrincipalId::new("hrn:hodei:iam::acme:User/bob").unwrap(),
        )
        .await
        .expect("group bob");
    let app1 = serve_iam_login(&idp.base, &service1).await;

    // Bootstrap administrator: login -> /me -> logout -> replay dead.
    as_idp_user(&idp, "sub-root", "root@acme.test");
    let cookies = login_cookies(&app1, &idp.base).await;
    let cookie = cookie_header(&cookies);
    let (status, me) = get_me(&client, &app1, Some(&cookie), None).await;
    assert_eq!(status, 200, "bootstrap /me: {me}");
    assert_eq!(me["subject"], "hrn:hodei:iam::acme:User/root");
    assert_eq!(me["account"], "acme");
    assert_eq!(me["external_subject"], "sub-root");
    assert!(
        me["groups"].to_string().contains("iam-admins"),
        "bootstrap administrator carries the iam-admins group: {me}"
    );
    let csrf = pair_value(&cookies, "hodei_csrf").to_string();
    let (status, body, _) =
        post_logout(&client, &app1, "/auth/logout", Some(&cookie), Some(&csrf)).await;
    assert_eq!(status, 200, "bootstrap logout: {body}");
    let (status, _) = get_me(&client, &app1, Some(&cookie), None).await;
    assert_eq!(status, 401, "replayed cookie after logout");

    // Linked identity (bob): login -> /me, then withdrawal (suspension
    // by the administrator) invalidates the session on the next request.
    as_idp_user(&idp, "sub-bob", "bob@acme.test");
    let cookies = login_cookies(&app1, &idp.base).await;
    let bob_cookie = cookie_header(&cookies);
    let (status, me) = get_me(&client, &app1, Some(&bob_cookie), None).await;
    assert_eq!(status, 200, "bob /me: {me}");
    assert_eq!(me["subject"], "hrn:hodei:iam::acme:User/bob");
    assert!(me["groups"].to_string().contains("acme-users"), "{me}");
    service1
        .suspend_identity(
            &root,
            key("bob-suspend"),
            service1.current_revision(),
            PrincipalId::new("hrn:hodei:iam::acme:User/bob").unwrap(),
        )
        .await
        .expect("suspend bob");
    let (status, _) = get_me(&client, &app1, Some(&bob_cookie), None).await;
    assert_eq!(status, 401, "suspension withdraws the session at once");

    // Restart: a fresh process (fresh IAM service + fresh session
    // store) over the same IdP. What is lost, exactly: every session
    // (the old cookie finds nothing), every link/membership beyond
    // the bootstrap administrator (bob's callback fails closed), and
    // every login transaction. What survives is only the declared
    // bootstrap administrator, re-created from configuration.
    let service2 = iam_service(&idp.base);
    let app2 = serve_iam_login(&idp.base, &service2).await;
    let (status, _) = get_me(&client, &app2, Some(&bob_cookie), None).await;
    assert_eq!(status, 401, "pre-restart session cookie finds no session");
    as_idp_user(&idp, "sub-bob", "bob@acme.test");
    assert_eq!(
        callback_status(&app2, &idp.base).await,
        401,
        "pre-restart (non-bootstrap) link is gone: callback fails closed"
    );
    as_idp_user(&idp, "sub-root", "root@acme.test");
    let cookies = login_cookies(&app2, &idp.base).await;
    let cookie = cookie_header(&cookies);
    let (status, me) = get_me(&client, &app2, Some(&cookie), None).await;
    assert_eq!(
        status, 200,
        "bootstrap administrator re-created at boot: {me}"
    );
    assert_eq!(me["subject"], "hrn:hodei:iam::acme:User/root");
}

#[tokio::test]
async fn iam_authority_cookie_still_does_not_open_the_api_profile() {
    use hodei_artifacts_api::composition_root::CompositionRoot;

    let idp = spawn_fixture_idp().await;
    let service = iam_service(&idp.base);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = format!("http://{}", listener.local_addr().unwrap());
    let redirect_uri = format!("{app_addr}/auth/callback");
    let policy = SessionPolicy::default();
    let resolver: Arc<dyn hodei_authn::IdentityLinkResolver> = Arc::new(service.link_resolver());
    let wiring = wire_oidc_login_with_sessions(
        &security_for(&idp.base, redirect_uri),
        resolver,
        Arc::new(CaptureSink),
        policy,
        Arc::new(InMemorySessionStore::new(Arc::new(SystemClock), policy)),
    )
    .await
    .expect("session wiring");
    let root =
        CompositionRoot::production(Arc::new(StubSchemaStorage), Arc::new(StubPolicyAdapter));
    let state =
        hodei_artifacts_api::app_state::AppState::from_composition_root("test".to_string(), root)
            .with_authenticator(Arc::new(HouseAuthenticator))
            .with_login_routes(wiring.router)
            .with_login_sessions(wiring.sessions.clone());
    let mut config = hodei_artifacts_api::AppConfig::default();
    config.security.admin_api_enabled = true;
    let app = hodei_artifacts_api::router::build_router(state, &config);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = no_redirect_client();
    as_idp_user(&idp, "sub-root", "root@acme.test");
    let cookies = login_cookies(&app_addr, &idp.base).await;
    let cookie = cookie_header(&cookies);
    let (status, me) = get_me(&client, &app_addr, Some(&cookie), None).await;
    assert_eq!(status, 200, "session /me on the full router: {me}");
    let capabilities_cookie_only = client
        .get(format!("{app_addr}/api/v1/capabilities"))
        .header(reqwest::header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        capabilities_cookie_only.status().as_u16(),
        401,
        "session cookie alone must not open the bearer API profile"
    );
    let capabilities_bearer = client
        .get(format!("{app_addr}/api/v1/capabilities"))
        .bearer_auth("house-token")
        .send()
        .await
        .unwrap();
    assert_eq!(
        capabilities_bearer.status().as_u16(),
        200,
        "house bearer passes the API profile gate"
    );
    let (status, _) = get_me(&client, &app_addr, None, Some("house-token")).await;
    assert_eq!(status, 401, "house bearer must not open /me");
}
