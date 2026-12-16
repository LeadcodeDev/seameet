use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use seameet::{ParticipantId, Role};
use serde::Deserialize;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::http::{AuthOutcome, AuthProvider};

/// Default UUID v5 namespace for mapping JWT `sub` → `ParticipantId`. Pinning
/// this means the same authenticated user always gets the same pid across
/// sessions, which is what makes reconnect identity coherent in front of a
/// real IdP. Override with `SEAMEET_PID_NAMESPACE` if you want to scope pids
/// per-deployment (e.g. so a user from staging cannot collide with prod).
#[allow(clippy::unusual_byte_groupings)]
pub const DEFAULT_PID_NAMESPACE: Uuid = Uuid::from_u128(0x73656d65_6574_5f70_6964_5f6e73313030);

pub const INVALID_TOKEN: &str = "invalid token";

pub const MAX_JWKS_BYTES: usize = 256 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const UNKNOWN_KID_REFETCH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwksConfig {
    pub issuer: String,
    pub audience: String,
    pub jwks_url: String,
    pub pid_namespace: Uuid,
}

#[derive(Debug, Deserialize)]
struct JwkSet {
    keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
struct Jwk {
    kid: Option<String>,
    kty: String,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    r#use: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OidcClaims {
    sub: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    seameet_role: Option<String>,
    #[serde(default)]
    seameet_room: Option<String>,
}

struct Validated {
    identity: ParticipantId,
    display_name: Option<String>,
    role: Role,
}

/// Minimal JWKS-backed `AuthProvider`. Validates RS256 JWTs against keys
/// fetched from a JWKS URL, checks issuer and audience, and maps `sub` to a
/// stable `ParticipantId` via UUID v5.
pub struct JwksAuth {
    config: JwksConfig,
    keys: Arc<RwLock<HashMap<String, DecodingKey>>>,
    http: reqwest::Client,
    last_kid_refetch: Mutex<Option<Instant>>,
}

impl JwksAuth {
    pub fn new(config: JwksConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            config,
            keys: Arc::new(RwLock::new(HashMap::new())),
            http,
            last_kid_refetch: Mutex::new(None),
        })
    }

    pub fn config(&self) -> &JwksConfig {
        &self.config
    }

    /// Fetch the JWKS document and atomically swap the key cache. Errors
    /// from the network or from a malformed document leave the existing
    /// cache untouched, so a transient outage doesn't lock everyone out.
    pub async fn refresh(&self) -> Result<usize, String> {
        refresh_keys(&self.http, &self.config.jwks_url, &self.keys).await
    }

    /// Spawn a background task that refreshes the JWKS at a fixed interval.
    /// Failures are logged at WARN; the loop continues so the next tick can
    /// recover. The first refresh is awaited synchronously inside the task
    /// so we don't deny tokens while waiting for the first poll.
    pub fn spawn_refresh_loop(self: Arc<Self>, interval: Duration) -> JoinHandle<()> {
        tokio::spawn(async move {
            match self.refresh().await {
                Ok(n) => info!(keys = n, "JWKS initial fetch ok"),
                Err(e) => warn!(error = %e, "JWKS initial fetch failed; will retry"),
            }
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // first tick fires immediately, drain it
            loop {
                ticker.tick().await;
                match self.refresh().await {
                    Ok(n) => debug!(keys = n, "JWKS refreshed"),
                    Err(e) => warn!(error = %e, "JWKS refresh failed"),
                }
            }
        })
    }

    /// Test/integration hook: install a key into the cache without going
    /// through the JWKS HTTP path.
    #[cfg(test)]
    pub fn insert_key(&self, kid: String, key: DecodingKey) {
        if let Ok(mut keys) = self.keys.write() {
            keys.insert(kid, key);
        }
    }

    fn validate(&self, bearer: &str, room_id: &str) -> Result<Validated, String> {
        let header = decode_header(bearer).map_err(|e| format!("bad token header: {e}"))?;
        let Some(kid) = header.kid else {
            return Err("token missing kid".to_owned());
        };
        let alg = header.alg;
        if alg != Algorithm::RS256 {
            return Err(format!("unsupported alg {alg:?}"));
        }

        let keys = self
            .keys
            .read()
            .map_err(|_| "key cache poisoned".to_owned())?;
        let Some(key) = keys.get(&kid) else {
            drop(keys);
            self.refetch_for_unknown_kid(Instant::now());
            return Err(format!("unknown kid {kid}"));
        };

        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.config.issuer]);
        validation.set_audience(&[&self.config.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_exp = true;
        validation.validate_nbf = true;

        let data = decode::<OidcClaims>(bearer, key, &validation)
            .map_err(|e| format!("token rejected: {e}"))?;
        let claims = data.claims;
        let role = match (
            claims.seameet_role.as_deref(),
            claims.seameet_room.as_deref(),
        ) {
            (Some("host"), Some(room)) if room == room_id => Role::Host,
            (Some(other), _) if !other.is_empty() && other != "host" && other != "member" => {
                warn!(
                    role = other,
                    "unrecognized seameet_role claim, admitting as member"
                );
                Role::Member
            }
            _ => Role::Member,
        };
        Ok(Validated {
            identity: map_sub_to_pid(self.config.pid_namespace, &claims.sub),
            display_name: claims.name,
            role,
        })
    }
}

impl JwksAuth {
    fn refetch_for_unknown_kid(&self, now: Instant) -> bool {
        let Ok(mut last) = self.last_kid_refetch.lock() else {
            return false;
        };
        if last.is_some_and(|at| now.duration_since(at) < UNKNOWN_KID_REFETCH_INTERVAL) {
            return false;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return false;
        };
        *last = Some(now);
        let http = self.http.clone();
        let url = self.config.jwks_url.clone();
        let keys = Arc::clone(&self.keys);
        runtime.spawn(async move {
            match refresh_keys(&http, &url, &keys).await {
                Ok(n) => info!(keys = n, "JWKS refetched for an unknown kid"),
                Err(e) => warn!(error = %e, "JWKS refetch for an unknown kid failed"),
            }
        });
        true
    }
}

async fn refresh_keys(
    http: &reqwest::Client,
    url: &str,
    keys: &RwLock<HashMap<String, DecodingKey>>,
) -> Result<usize, String> {
    let body = fetch_jwks(http, url).await?;
    let next = parse_jwks(&body)?;
    let count = next.len();
    *keys.write().map_err(|_| "key cache poisoned".to_owned())? = next;
    Ok(count)
}

async fn fetch_jwks(http: &reqwest::Client, url: &str) -> Result<String, String> {
    let mut response = http
        .get(url)
        .send()
        .await
        .map_err(|e| format!("jwks fetch failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("jwks fetch returned {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_JWKS_BYTES as u64)
    {
        return Err(format!("jwks body over {MAX_JWKS_BYTES} bytes"));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("jwks read body failed: {e}"))?
    {
        if body.len() + chunk.len() > MAX_JWKS_BYTES {
            return Err(format!("jwks body over {MAX_JWKS_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    String::from_utf8(body).map_err(|_| "jwks body is not utf-8".to_owned())
}

impl AuthProvider for JwksAuth {
    fn authorize(
        &self,
        bearer: Option<&str>,
        room_id: &str,
        _display_name: Option<&str>,
    ) -> AuthOutcome {
        let Some(token) = bearer else {
            return AuthOutcome::Rejected("missing token".to_owned());
        };
        match self.validate(token, room_id) {
            Ok(v) => AuthOutcome::Authenticated {
                identity: v.identity,
                display_name: v.display_name,
                role: v.role,
            },
            Err(reason) => {
                debug!(%reason, "jwt rejected");
                AuthOutcome::Rejected(INVALID_TOKEN.to_owned())
            }
        }
    }
}

pub fn map_sub_to_pid(namespace: Uuid, sub: &str) -> ParticipantId {
    ParticipantId::new(Uuid::new_v5(&namespace, sub.as_bytes()))
}

fn parse_jwks(body: &str) -> Result<HashMap<String, DecodingKey>, String> {
    let set: JwkSet =
        serde_json::from_str(body).map_err(|e| format!("jwks json parse failed: {e}"))?;
    let mut out = HashMap::with_capacity(set.keys.len());
    for jwk in set.keys {
        if jwk.kty != "RSA" {
            continue;
        }
        if matches!(jwk.r#use.as_deref(), Some(u) if u != "sig") {
            continue;
        }
        if matches!(jwk.alg.as_deref(), Some(a) if a != "RS256") {
            continue;
        }
        let Some(kid) = jwk.kid else { continue };
        let (Some(n), Some(e)) = (jwk.n, jwk.e) else {
            continue;
        };
        let key = DecodingKey::from_rsa_components(&n, &e)
            .map_err(|err| format!("jwk {kid} invalid rsa components: {err}"))?;
        out.insert(kid, key);
    }
    if out.is_empty() {
        return Err("jwks document had no usable RSA RS256 keys".to_owned());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{encode, EncodingKey, Header};
    use serde::Serialize;
    use std::time::{SystemTime, UNIX_EPOCH};

    const TEST_KID: &str = "test-key-1";
    const TEST_PRIV_PEM: &[u8] = include_bytes!("test_fixtures/jwks_test_priv.pem");
    const TEST_PUB_PEM: &[u8] = include_bytes!("test_fixtures/jwks_test_pub.pem");
    const TEST_N: &str = "vhIBPBbz6qoNX-uAOqL8Oommo0q2lCKz7snvAEdw3bboaMHON_PhY_7eFwEuNqvTm7SulaiR4rli-GcKQ3m5N5WimTULubDul3k15FVuxSJCQb7-_oUome3DI_ciT9j5qF8mW3WBKtQahjlV5WcfsCtvvxuBAPeHTDZ2GbA1TgpQCCrROIeZmVXDpsCcAFgWNBwrk_gcWb0vGMPDuiXaSQpD341k-5H8iZXBXCm7jqu6bgjhPbx7MgfurdfvFd1YQqGjsyp_7bYt4wKQnNXLEg0-Sk7CoofGzmomIGR10ltdh7gAZkFdQyVk0gvFV9-casVXpI3HHl7dylgJfhhCzw";
    const TEST_E: &str = "AQAB";

    #[derive(Serialize, Default)]
    struct Claims<'a> {
        iss: &'a str,
        aud: &'a str,
        sub: &'a str,
        exp: u64,
        iat: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        nbf: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seameet_role: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seameet_room: Option<&'a str>,
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    fn mint(claims: Claims<'_>) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(TEST_KID.to_owned());
        let key = EncodingKey::from_rsa_pem(TEST_PRIV_PEM).expect("priv pem");
        encode(&header, &claims, &key).expect("encode")
    }

    fn config() -> JwksConfig {
        JwksConfig {
            issuer: "https://idp.example.com/".to_owned(),
            audience: "seameet".to_owned(),
            jwks_url: "https://idp.example.com/.well-known/jwks.json".to_owned(),
            pid_namespace: DEFAULT_PID_NAMESPACE,
        }
    }

    fn auth_with_pem_key() -> JwksAuth {
        let auth = JwksAuth::new(config()).expect("http client");
        let key = DecodingKey::from_rsa_pem(TEST_PUB_PEM).expect("pub pem");
        auth.insert_key(TEST_KID.to_owned(), key);
        auth
    }

    #[tokio::test]
    async fn accepts_valid_rs256_token_and_maps_sub_to_pid() {
        let auth = auth_with_pem_key();
        let token = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            ..Default::default()
        });

        let outcome = auth.authorize(Some(&token), "any-room", None);
        match outcome {
            AuthOutcome::Authenticated { identity: pid, .. } => {
                let expected = map_sub_to_pid(DEFAULT_PID_NAMESPACE, "user-42");
                assert_eq!(pid, expected);
            }
            other => panic!("expected Authenticated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_expired_token() {
        let auth = auth_with_pem_key();
        // jsonwebtoken applies a default 60s leeway on exp, so back-date
        // the expiry well past that window to make the rejection deterministic.
        let token = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() - 600,
            iat: now() - 1200,
            ..Default::default()
        });
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_token_not_yet_valid() {
        let auth = auth_with_pem_key();
        let token = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 1200,
            iat: now(),
            nbf: Some(now() + 600),
            ..Default::default()
        });
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejection_reason_is_fixed() {
        let auth = auth_with_pem_key();
        let expired = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() - 600,
            iat: now() - 1200,
            ..Default::default()
        });
        let wrong_issuer = mint(Claims {
            iss: "https://attacker.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            ..Default::default()
        });
        for token in [expired.as_str(), wrong_issuer.as_str(), "not-a-jwt"] {
            match auth.authorize(Some(token), "any-room", None) {
                AuthOutcome::Rejected(reason) => assert_eq!(reason, INVALID_TOKEN),
                other => panic!("expected Rejected, got {other:?}"),
            }
        }
        match JwksAuth::new(config()).expect("http client").authorize(
            Some(&wrong_issuer),
            "any-room",
            None,
        ) {
            AuthOutcome::Rejected(reason) => assert_eq!(reason, INVALID_TOKEN),
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_wrong_issuer() {
        let auth = auth_with_pem_key();
        let token = mint(Claims {
            iss: "https://attacker.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            ..Default::default()
        });
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_wrong_audience() {
        let auth = auth_with_pem_key();
        let token = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "other-app",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            ..Default::default()
        });
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_unknown_kid() {
        let auth = JwksAuth::new(config()).expect("http client"); // no keys installed
        let token = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            ..Default::default()
        });
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_missing_bearer() {
        let auth = auth_with_pem_key();
        assert!(matches!(
            auth.authorize(None, "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_malformed_token() {
        let auth = auth_with_pem_key();
        assert!(matches!(
            auth.authorize(Some("not-a-jwt"), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    fn mint_without(claim: &str) -> String {
        let mut claims = serde_json::json!({
            "iss": "https://idp.example.com/",
            "aud": "seameet",
            "sub": "user-42",
            "exp": now() + 60,
            "iat": now(),
        });
        if let Some(map) = claims.as_object_mut() {
            map.remove(claim);
        }
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(TEST_KID.to_owned());
        let key = EncodingKey::from_rsa_pem(TEST_PRIV_PEM).expect("priv pem");
        encode(&header, &claims, &key).expect("encode")
    }

    #[tokio::test]
    async fn rejects_token_without_audience() {
        let auth = auth_with_pem_key();
        let token = mint_without("aud");
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_token_without_issuer() {
        let auth = auth_with_pem_key();
        let token = mint_without("iss");
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn rejects_token_without_subject() {
        let auth = auth_with_pem_key();
        let token = mint_without("sub");
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[tokio::test]
    async fn accepts_token_with_every_required_claim() {
        let auth = auth_with_pem_key();
        let token = mint_without("none");
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Authenticated { .. }
        ));
    }

    async fn serve(responses: Vec<String>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        tokio::spawn(async move {
            for response in responses.iter().cycle() {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                let mut request = [0u8; 2048];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });
        (format!("http://{addr}/jwks.json"), hits)
    }

    fn ok_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn jwks_body() -> String {
        format!(
            r#"{{"keys": [{{"kty":"RSA","kid":"{TEST_KID}","alg":"RS256","use":"sig","n":"{TEST_N}","e":"{TEST_E}"}}]}}"#
        )
    }

    fn auth_for(url: String) -> JwksAuth {
        JwksAuth::new(JwksConfig {
            jwks_url: url,
            ..config()
        })
        .expect("http client")
    }

    #[tokio::test]
    async fn refresh_loads_keys_from_the_url() {
        let (url, _) = serve(vec![ok_response(&jwks_body())]).await;
        assert_eq!(auth_for(url).refresh().await, Ok(1));
    }

    #[tokio::test]
    async fn refresh_does_not_follow_a_redirect() {
        let (target, target_hits) = serve(vec![ok_response(&jwks_body())]).await;
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nlocation: {target}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        let (url, _) = serve(vec![redirect]).await;
        assert!(auth_for(url).refresh().await.is_err());
        assert_eq!(target_hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn refresh_refuses_a_body_over_the_cap() {
        let padding = " ".repeat(MAX_JWKS_BYTES);
        let (url, _) = serve(vec![ok_response(&format!("{}{padding}", jwks_body()))]).await;
        let error = auth_for(url).refresh().await.unwrap_err();
        assert!(error.contains("bytes"), "{error}");
    }

    #[tokio::test]
    async fn refresh_refuses_an_unannounced_body_over_the_cap() {
        let padding = " ".repeat(MAX_JWKS_BYTES);
        let response = format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{}{padding}",
            jwks_body()
        );
        let (url, _) = serve(vec![response]).await;
        let error = auth_for(url).refresh().await.unwrap_err();
        assert!(error.contains("bytes"), "{error}");
    }

    #[tokio::test]
    async fn unknown_kid_triggers_one_refetch_then_the_token_validates() {
        let (url, hits) = serve(vec![ok_response(&jwks_body())]).await;
        let auth = auth_for(url);
        let token = mint_without("none");
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Rejected(_)
        ));
        for _ in 0..100 {
            if auth.keys.read().map(|k| !k.is_empty()).unwrap_or(false) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Authenticated { .. }
        ));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_kid_refetch_has_a_minimum_interval() {
        let auth = auth_for("https://idp.invalid/jwks.json".to_owned());
        let start = Instant::now();
        assert!(auth.refetch_for_unknown_kid(start));
        assert!(!auth.refetch_for_unknown_kid(start + Duration::from_secs(1)));
        assert!(auth.refetch_for_unknown_kid(start + UNKNOWN_KID_REFETCH_INTERVAL));
    }

    #[test]
    fn map_sub_to_pid_is_deterministic() {
        let a = map_sub_to_pid(DEFAULT_PID_NAMESPACE, "alice");
        let b = map_sub_to_pid(DEFAULT_PID_NAMESPACE, "alice");
        let c = map_sub_to_pid(DEFAULT_PID_NAMESPACE, "bob");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn map_sub_to_pid_changes_with_namespace() {
        let ns1 = Uuid::from_u128(1);
        let ns2 = Uuid::from_u128(2);
        let a = map_sub_to_pid(ns1, "alice");
        let b = map_sub_to_pid(ns2, "alice");
        assert_ne!(a, b);
    }

    #[test]
    fn parse_jwks_extracts_rs256_signing_keys() {
        let body = format!(
            r#"{{"keys": [
                {{"kty":"RSA","kid":"{TEST_KID}","alg":"RS256","use":"sig","n":"{TEST_N}","e":"{TEST_E}"}},
                {{"kty":"oct","kid":"oct-skip","k":"AAAA"}},
                {{"kty":"RSA","kid":"enc-skip","alg":"RS256","use":"enc","n":"{TEST_N}","e":"{TEST_E}"}}
            ]}}"#
        );
        let parsed = parse_jwks(&body).expect("parse ok");
        assert_eq!(parsed.len(), 1);
        assert!(parsed.contains_key(TEST_KID));
    }

    #[test]
    fn parse_jwks_rejects_empty_keyset() {
        let body = r#"{"keys": []}"#;
        assert!(parse_jwks(body).is_err());
    }

    #[tokio::test]
    async fn jwks_document_round_trip_lets_real_token_validate() {
        let auth = JwksAuth::new(config()).expect("http client");
        let body = format!(
            r#"{{"keys": [
                {{"kty":"RSA","kid":"{TEST_KID}","alg":"RS256","use":"sig","n":"{TEST_N}","e":"{TEST_E}"}}
            ]}}"#
        );
        let parsed = parse_jwks(&body).expect("parse ok");
        *auth.keys.write().unwrap() = parsed;

        let token = mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            ..Default::default()
        });
        assert!(matches!(
            auth.authorize(Some(&token), "any-room", None),
            AuthOutcome::Authenticated { .. }
        ));
    }

    fn claims_token(name: Option<&str>, role: Option<&str>, room: Option<&str>) -> String {
        mint(Claims {
            iss: "https://idp.example.com/",
            aud: "seameet",
            sub: "user-42",
            exp: now() + 60,
            iat: now(),
            nbf: None,
            name,
            seameet_role: role,
            seameet_room: room,
        })
    }

    #[tokio::test]
    async fn host_claim_for_this_room_admits_host() {
        let auth = auth_with_pem_key();
        let token = claims_token(None, Some("host"), Some("r1"));
        assert!(matches!(
            auth.authorize(Some(&token), "r1", None),
            AuthOutcome::Authenticated {
                role: Role::Host,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn unknown_role_claim_admits_member() {
        let auth = auth_with_pem_key();
        let token = claims_token(None, Some("admin"), Some("r1"));
        assert!(matches!(
            auth.authorize(Some(&token), "r1", None),
            AuthOutcome::Authenticated {
                role: Role::Member,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn host_claim_for_other_room_admits_member() {
        let auth = auth_with_pem_key();
        let token = claims_token(None, Some("host"), Some("r2"));
        assert!(matches!(
            auth.authorize(Some(&token), "r1", None),
            AuthOutcome::Authenticated {
                role: Role::Member,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn name_claim_becomes_display_name() {
        let auth = auth_with_pem_key();
        let token = claims_token(Some("Awen MILLE"), None, None);
        match auth.authorize(Some(&token), "r1", None) {
            AuthOutcome::Authenticated { display_name, .. } => {
                assert_eq!(display_name.as_deref(), Some("Awen MILLE"));
            }
            other => panic!("expected Authenticated, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn token_without_role_claims_is_member() {
        let auth = auth_with_pem_key();
        let token = claims_token(None, None, None);
        assert!(matches!(
            auth.authorize(Some(&token), "r1", None),
            AuthOutcome::Authenticated {
                role: Role::Member,
                ..
            }
        ));
    }
}
