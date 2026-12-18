//! HSP-570: browser OIDC login wired in artifacts, end to end over
//! loopback HTTP against a minimal fixture IdP.
//!
//! The fixture is a trimmed local IdP (discovery, authorize with
//! Code+PKCE S256, token, JWKS with one test-only RSA key copied from
//! the `hodei-authn` fixture set). It signs RS256 id-tokens and never
//! leaves the test process.
//!
//! What is proven through artifacts' own wiring (`crate::login`):
//! - `GET /auth/login` redirects to the IdP authorization endpoint and
//!   the callback completes Code+PKCE, producing the verified
//!   `(issuer, subject)` identity in the sink: internal HRN/account
//!   come from the link resolver, never from token claims.
//! - A token whose email matches the linked user but whose subject is
//!   not linked is rejected (401): no link is invented by email.
//! - A replayed callback is rejected (401): the transaction is
//!   consumed exactly once.
//!
//! The fixture resolver/link here stand in for the IAM link authority
//! that does not exist yet (see `crate::login::NoLinkTableResolver`);
//! production bootstrap wires the deny-all resolver and declares the
//! gap at startup.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hodei_artifacts_api::config::SecurityConfig;
use hodei_artifacts_api::login::wire_oidc_login;
use hodei_authn::{AuthnError, CallbackSink, IdentityLinkResolver, LinkedIdentity};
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
    let state = Arc::new(Mutex::new(FixtureState::default()));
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
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(byte);
                i += 3;
                continue;
            }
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

fn sign_id_token(state: &FixtureState, base: &str, pending: &PendingCode) -> String {
    let _ = state;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
    header.kid = Some("fixture-key-1".to_string());
    let claims = json!({
        "iss": base,
        "aud": pending.client_id,
        "sub": pending.user.sub,
        "email": pending.user.email,
        "name": "Fixture User",
        "nonce": pending.nonce,
        "iat": 1_700_000_000,
        "exp": FAR_FUTURE_EXP,
    });
    jsonwebtoken::encode(
        &header,
        &claims,
        &jsonwebtoken::EncodingKey::from_rsa_pem(KEY_PEM.as_bytes()).expect("fixture PEM"),
    )
    .expect("sign fixture token")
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
                let code = params.get("code").cloned().unwrap_or_default();
                let verifier = params.get("code_verifier").cloned().unwrap_or_default();
                match guard.codes.remove(&code) {
                    None => (400, json!({ "error": "invalid_grant" }).to_string()),
                    Some(pending) => {
                        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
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
                            let id_token = sign_id_token(&guard, &base, &pending);
                            let payload = json!({
                                "access_token": "fixture-access-token",
                                "id_token": id_token,
                                "token_type": "Bearer",
                                "expires_in": 3600,
                            });
                            (200, payload.to_string())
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
    links: HashMap<(String, String), LinkedIdentity>,
    calls: Mutex<Vec<(String, String)>>,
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
        self.calls.lock().unwrap().push(key.clone());
        Ok(self.links.get(&key).cloned())
    }
}

/// (subject HRN, account, issuer, external subject) per completed login.
type CapturedLogins = Arc<Mutex<Vec<(String, String, String, String)>>>;

struct CaptureSink {
    captured: CapturedLogins,
}

#[async_trait]
impl CallbackSink for CaptureSink {
    async fn on_authenticated(
        &self,
        principal: VerifiedPrincipal,
        external: ExternalIdentity,
    ) -> Result<String, AuthnError> {
        self.captured.lock().unwrap().push((
            principal.subject().as_str().to_string(),
            principal.account().as_str().to_string(),
            external.issuer().to_string(),
            external.subject().as_str().to_string(),
        ));
        Ok("/".to_string())
    }
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// Drive `/auth/login` once and return the callback URL the IdP issued,
/// without following it.
async fn start_login(app_addr: &str, idp_base: &str) -> String {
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
    response
        .headers()
        .get(reqwest::header::LOCATION)
        .expect("callback Location")
        .to_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn oidc_login_callback_links_verified_issuer_subject_and_rejects_replay_and_unlinked_email() {
    let idp = spawn_fixture_idp().await;
    // Bind the app first so the registered redirect URI is exact.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app_addr = format!("http://{}", listener.local_addr().unwrap());
    let redirect_uri = format!("{app_addr}/auth/callback");

    let mut links = HashMap::new();
    links.insert(
        (idp.base.clone(), "user-42".to_string()),
        LinkedIdentity {
            subject: PrincipalId::new("hrn:hodei:iam::acme:User/alice").unwrap(),
            account: AccountId::new("acme").unwrap(),
            groups: [GroupId::new("acme-users").unwrap()].into_iter().collect(),
            attributes: Default::default(),
        },
    );
    let resolver = Arc::new(FixtureResolver {
        links,
        calls: Mutex::new(Vec::new()),
    });
    let captured: CapturedLogins = Arc::new(Mutex::new(Vec::new()));
    let sink: Arc<dyn CallbackSink> = Arc::new(CaptureSink {
        captured: Arc::clone(&captured),
    });

    let security = SecurityConfig {
        authentication_provider: Some("oidc".into()),
        authentication_issuer: Some(idp.base.clone()),
        authentication_client_id: Some("hodei-web".into()),
        authentication_redirect_uri: Some(redirect_uri),
        authentication_key_source: Some("remote-jwks".into()),
        authentication_jwks_url: Some(format!("{}/jwks", idp.base)),
        authentication_rotation: Some("reload".into()),
        ..SecurityConfig::default()
    };
    security
        .validate_authentication_login()
        .expect("declaration shapes valid");

    let login_router = wire_oidc_login(&security, resolver.clone(), sink)
        .await
        .expect("artifacts wiring: discovery + registry + store + routes");
    tokio::spawn(async move {
        let _ = axum::serve(listener, login_router).await;
    });

    let client = no_redirect_client();

    // Happy path: login -> authorize -> callback completes the flow and
    // the sink receives the verified issuer-subject identity. The HRN
    // and account come from the link, never from the email claim.
    let callback_url = start_login(&app_addr, &idp.base).await;
    let done = client.get(&callback_url).send().await.unwrap();
    assert_eq!(done.status().as_u16(), 303, "callback must complete");
    assert_eq!(
        done.headers()
            .get(reqwest::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "/"
    );
    {
        let seen = captured.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "sink captured exactly one login: {seen:?}");
        assert_eq!(seen[0].0, "hrn:hodei:iam::acme:User/alice");
        assert_eq!(seen[0].1, "acme");
        assert_eq!(seen[0].2, idp.base, "verified issuer");
        assert_eq!(seen[0].3, "user-42", "verified external subject");
    }
    assert_eq!(
        resolver.calls.lock().unwrap().clone(),
        vec![(idp.base.clone(), "user-42".to_string())],
        "resolution is by verified (issuer, subject) only"
    );

    // Replay: the identical callback URL finds its transaction consumed.
    let replay = client.get(&callback_url).send().await.unwrap();
    assert_eq!(replay.status().as_u16(), 401, "replayed callback must fail");
    assert_eq!(captured.lock().unwrap().len(), 1, "replay reaches no sink");

    // Email coincidence without a link: the mailbox belongs to the
    // linked user, the subject does not. The callback must reject and
    // never invent the link from the email claim.
    idp.state.lock().unwrap().current_user = Some(FixtureUser {
        sub: "unlinked-7".into(),
        email: "alice@acme.test".into(),
    });
    let callback_url = start_login(&app_addr, &idp.base).await;
    let rejected = client.get(&callback_url).send().await.unwrap();
    assert_eq!(
        rejected.status().as_u16(),
        401,
        "email match without issuer-subject link must be rejected"
    );
    assert_eq!(
        captured.lock().unwrap().len(),
        1,
        "unlinked login reaches no sink"
    );
    assert_eq!(
        resolver.calls.lock().unwrap().last().cloned(),
        Some((idp.base.clone(), "unlinked-7".to_string())),
        "resolution was asked for the verified pair, by email never"
    );
}
