mod auth_jwks;
mod config;
mod http;
mod throttle;

use std::collections::HashMap;
use std::env::{var, VarError};
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use seameet::recording::FsSink;
#[cfg(feature = "s3")]
use seameet::recording::{S3Sink, S3SinkConfig};
use seameet::{ParticipantId, Role, SeaMeetServer, SeaMeetServerBuilder, SystemIdentityKey};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::auth_jwks::JwksAuth;
use crate::config::{
    auth_config, behind_proxy, recording_shutdown_grace, system_identity_secret, ws_addr,
    AuthConfig,
};
use crate::http::{
    authorize_join, parse_allowed_origins, router, AppState, AuthOutcome, AuthProvider,
    DEFAULT_ALLOWED_ORIGINS, TOO_MANY_ATTEMPTS,
};
use crate::throttle::AuthFailures;

const JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(300);

const RATE_LIMIT_MSGS: u32 = 200;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);

/// Permissive provider for development: every request is accepted as
/// anonymous, the server mints a random ParticipantId. The bearer only
/// matters when it is the host secret.
struct OpenAuth {
    host_token: Option<String>,
}

impl AuthProvider for OpenAuth {
    fn authorize(
        &self,
        bearer: Option<&str>,
        _room_id: &str,
        _display_name: Option<&str>,
    ) -> AuthOutcome {
        match (bearer.filter(|t| !t.is_empty()), self.host_token.as_deref()) {
            (Some(token), Some(_)) if is_host_token(self.host_token.as_deref(), token) => {
                AuthOutcome::Anonymous { role: Role::Host }
            }
            (Some(_), Some(_)) => AuthOutcome::Rejected("invalid token".to_owned()),
            _ => AuthOutcome::Anonymous { role: Role::Member },
        }
    }
}

/// Shared-secret auth: the bearer token must match `SEAMEET_AUTH_TOKEN` to
/// join as a member, or `SEAMEET_HOST_TOKEN` to join as a host.
/// Useful for closed deployments and local testing without a real IdP.
struct SharedSecretAuth {
    expected: String,
    host_token: Option<String>,
}

impl AuthProvider for SharedSecretAuth {
    fn authorize(
        &self,
        bearer: Option<&str>,
        _room_id: &str,
        _display_name: Option<&str>,
    ) -> AuthOutcome {
        let Some(token) = bearer else {
            return AuthOutcome::Rejected("missing token".to_owned());
        };
        let host = is_host_token(self.host_token.as_deref(), token);
        let member = secrets_match(self.expected.as_bytes(), token.as_bytes());
        match (host, member) {
            (true, _) => AuthOutcome::Anonymous { role: Role::Host },
            (false, true) => AuthOutcome::Anonymous { role: Role::Member },
            (false, false) => AuthOutcome::Rejected("invalid token".to_owned()),
        }
    }
}

fn is_host_token(host_token: Option<&str>, bearer: &str) -> bool {
    host_token.is_some_and(|expected| secrets_match(expected.as_bytes(), bearer.as_bytes()))
}

fn secrets_match(expected: &[u8], given: &[u8]) -> bool {
    let mut diff = u8::from(expected.len() != given.len());
    for (i, &byte) in expected.iter().enumerate() {
        diff |= byte ^ given.get(i).copied().unwrap_or(!byte);
    }
    std::hint::black_box(diff) == 0
}

#[derive(Default)]
struct RateTable {
    entries: HashMap<ParticipantId, (Instant, u32)>,
    last_sweep: Option<Instant>,
}

impl RateTable {
    fn check(&mut self, pid: ParticipantId, now: Instant) -> bool {
        let sweep_due = self
            .last_sweep
            .is_none_or(|at| now.duration_since(at) >= RATE_LIMIT_WINDOW);
        if sweep_due {
            self.entries
                .retain(|_, (start, _)| now.duration_since(*start) < RATE_LIMIT_WINDOW);
            self.last_sweep = Some(now);
        }
        let entry = self.entries.entry(pid).or_insert((now, 0));
        if now.duration_since(entry.0) >= RATE_LIMIT_WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
        entry.1 <= RATE_LIMIT_MSGS
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// S3 settings from SEAMEET_RECORDING_S3_{BUCKET,ENDPOINT,REGION,ACCESS_KEY_ID,SECRET_ACCESS_KEY,PREFIX}.
/// None unless BUCKET, ACCESS_KEY_ID and SECRET_ACCESS_KEY are all non-empty. REGION defaults to us-east-1;
/// allow_http = endpoint starts with "http://".
#[cfg(feature = "s3")]
fn s3_config(env: impl Fn(&str) -> Option<String>) -> Option<S3SinkConfig> {
    let get = |name: &str| env(&format!("SEAMEET_RECORDING_S3_{name}")).filter(|s| !s.is_empty());
    let bucket = get("BUCKET")?;
    let access_key_id = get("ACCESS_KEY_ID")?;
    let secret_access_key = get("SECRET_ACCESS_KEY")?;
    let endpoint = get("ENDPOINT");
    let allow_http = endpoint
        .as_deref()
        .is_some_and(|e| e.starts_with("http://"));
    let mut config = S3SinkConfig::new(
        bucket,
        get("REGION").unwrap_or_else(|| "us-east-1".to_owned()),
        access_key_id,
        secret_access_key,
    );
    config.endpoint = endpoint;
    config.allow_http = allow_http;
    config.prefix = get("PREFIX");
    Some(config)
}

/// The address of the interface that routes to the internet, found by
/// connecting a UDP socket (no packet is sent). Used when `HOST_IP` is unset.
fn lan_ip() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    socket.local_addr().ok().map(|a| a.ip())
}

fn fs_recording(builder: SeaMeetServerBuilder) -> SeaMeetServerBuilder {
    let dir = var("SEAMEET_RECORDING_DIR").unwrap_or_else(|_| "recordings".to_owned());
    info!(%dir, "recording: filesystem sink");
    builder.recording_sink(FsSink::new(dir))
}

fn log_host_token(set: bool) {
    if set {
        info!("auth: SEAMEET_HOST_TOKEN grants the host role");
    } else {
        warn!("SEAMEET_HOST_TOKEN not set; nobody is host and clients cannot record");
    }
}

const DEFAULT_LOG_FILTER: &str =
    "meet=info,seameet=info,tower_http=info,str0m=warn,str0m::rtp_=error";

async fn drain_events<T: Clone>(mut events: broadcast::Receiver<T>, mut on_event: impl FnMut(T)) {
    loop {
        match events.recv().await {
            Ok(event) => on_event(event),
            Err(RecvError::Lagged(skipped)) => warn!(skipped, "server events lagged"),
            Err(RecvError::Closed) => break,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| DEFAULT_LOG_FILTER.parse().expect("filter")),
        )
        .init();

    let udp_port = var("UDP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(10000);

    let http_addr: SocketAddr = var("HTTP_ADDR")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| "0.0.0.0:3002".parse().unwrap());

    // ── Auth provider selection ────────────────────────────────────────
    let auth_config = match auth_config(|name| var(name).ok()) {
        Ok(config) => config,
        Err(error) => {
            error!(%error, "invalid configuration, not starting");
            return ExitCode::FAILURE;
        }
    };
    let auth: Arc<dyn AuthProvider> = match auth_config {
        AuthConfig::Jwks(config) => {
            let jwks_auth = match JwksAuth::new(config) {
                Ok(auth) => auth,
                Err(error) => {
                    error!(%error, "cannot build the JWKS http client, not starting");
                    return ExitCode::FAILURE;
                }
            };
            info!(
                issuer = %jwks_auth.config().issuer,
                audience = %jwks_auth.config().audience,
                jwks_url = %jwks_auth.config().jwks_url,
                "auth: JWKS (OIDC) provider enabled",
            );
            let arc = Arc::new(jwks_auth);
            Arc::clone(&arc).spawn_refresh_loop(JWKS_REFRESH_INTERVAL);
            arc
        }
        AuthConfig::SharedSecret { token, host_token } => {
            info!("auth: shared-secret enabled via SEAMEET_AUTH_TOKEN");
            log_host_token(host_token.is_some());
            Arc::new(SharedSecretAuth {
                expected: token,
                host_token,
            })
        }
        AuthConfig::Open { host_token } => {
            warn!(
                "SEAMEET_ALLOW_UNAUTHENTICATED is set; running in OPEN mode. \
                 Do not expose this on a public network."
            );
            log_host_token(host_token.is_some());
            Arc::new(OpenAuth { host_token })
        }
    };

    let behind_proxy = match behind_proxy(|name| var(name).ok()) {
        Ok(enabled) => enabled,
        Err(error) => {
            error!(%error, "invalid configuration, not starting");
            return ExitCode::FAILURE;
        }
    };
    let ws_addr = ws_addr(|name| var(name).ok());

    // ── SFU builder ────────────────────────────────────────────────────
    let mut builder = SeaMeetServer::builder()
        .ws_addr(ws_addr.as_str())
        .udp_port(udp_port)
        .require_e2ee(true);

    if let Ok(ip) = var("PUBLIC_IP").and_then(|s| s.parse().map_err(|_| VarError::NotPresent)) {
        builder = builder.public_ip(ip);
    }
    let host_ip = var("HOST_IP")
        .ok()
        .and_then(|s| s.parse().ok())
        .or_else(lan_ip);
    if let Some(ip) = host_ip {
        info!(%ip, "ICE host candidate");
        builder = builder.host_ip(ip);
    }

    // The WebSocket `join` goes through the same `AuthProvider` as the HTTP
    // route. With JWKS, the participant id must be the one derived from the
    // token's `sub`.
    let ws_auth = Arc::clone(&auth);
    let failures = Arc::new(AuthFailures::default());
    let ws_failures = Arc::clone(&failures);
    if behind_proxy {
        builder = builder.max_connections_per_ip(None);
        warn!(
            "SEAMEET_BEHIND_PROXY is set: WebSocket authentication failures are not throttled per client, limit connections and attempts at the proxy"
        );
    }
    builder = builder.on_authenticate(move |req| {
        let ip = req
            .remote_addr
            .map(|addr| addr.ip())
            .filter(|_| !behind_proxy);
        let now = Instant::now();
        let result = match ip {
            Some(ip) if !ws_failures.allows(ip, now) => Err(TOO_MANY_ATTEMPTS.to_owned()),
            _ => {
                let result = authorize_join(ws_auth.as_ref(), &req.room_id, req.token.as_deref());
                if let Some(ip) = ip {
                    match &result {
                        Ok(_) => ws_failures.succeeded(ip),
                        Err(_) => ws_failures.failed(ip, now),
                    }
                }
                result
            }
        };
        async move { result }
    });

    let rate_table = Arc::new(RwLock::new(RateTable::default()));
    builder = builder.on_rate_check(move |pid| {
        let rate_table = Arc::clone(&rate_table);
        async move { rate_table.write().await.check(pid, Instant::now()) }
    });

    #[cfg(feature = "s3")]
    let s3 = s3_config(|k| var(k).ok());
    #[cfg(feature = "s3")]
    if let Some(cfg) = s3 {
        info!(bucket = %cfg.bucket, endpoint = ?cfg.endpoint, "recording: S3 sink");
        builder = builder.recording_sink(S3Sink::new(cfg).expect("S3 recording sink"));
    } else {
        if var("SEAMEET_RECORDING_S3_BUCKET").is_ok_and(|b| !b.is_empty()) {
            warn!(
                "SEAMEET_RECORDING_S3_BUCKET is set but ACCESS_KEY_ID or SECRET_ACCESS_KEY is missing or empty; recording to the filesystem"
            );
        }
        builder = fs_recording(builder);
    }
    #[cfg(not(feature = "s3"))]
    {
        if var("SEAMEET_RECORDING_S3_BUCKET").is_ok_and(|b| !b.is_empty()) {
            warn!(
                "SEAMEET_RECORDING_S3_BUCKET is set but meet was built without --features s3; recording to the filesystem"
            );
        }
        builder = fs_recording(builder);
    }

    let pinned_identity = match system_identity_secret(|name| var(name).ok())
        .map(|secret| secret.map(|bytes| SystemIdentityKey::from_secret_bytes(&bytes)))
    {
        Ok(Some(Ok(key))) => {
            builder = builder.system_identity_key(key);
            true
        }
        Ok(None) => false,
        Ok(Some(Err(_))) | Err(_) => {
            error!("SEAMEET_SYSTEM_IDENTITY_KEY is not a valid P-256 secret key (64 hexadecimal characters), not starting");
            return ExitCode::FAILURE;
        }
    };

    match recording_shutdown_grace(|name| var(name).ok()) {
        Ok(Some(grace)) => builder = builder.recording_shutdown_grace(grace),
        Ok(None) => {}
        Err(error) => {
            error!(%error, "invalid configuration, not starting");
            return ExitCode::FAILURE;
        }
    }

    let server = builder.build().await.expect("server init");

    info!("HTTP → http://{http_addr}");
    info!("WS   → ws://{ws_addr}  (terminate TLS upstream in production)");
    info!("UDP  → 0.0.0.0:{}", server.udp_port());
    let fingerprint = server.system_identity_fingerprint();
    if pinned_identity {
        info!(%fingerprint, "server apps identity; clients pin it with VITE_APP_IDENTITY_FINGERPRINT");
    } else {
        warn!(
            %fingerprint,
            "SEAMEET_SYSTEM_IDENTITY_KEY not set; the identity of server apps changes at every start and clients cannot pin it"
        );
    }

    // ── Background: SFU events ─────────────────────────────────────────
    tokio::spawn(drain_events(server.events(), |event| info!(?event)));

    // ── HTTP server ────────────────────────────────────────────────────
    let origins =
        var("SEAMEET_ALLOWED_ORIGINS").unwrap_or_else(|_| DEFAULT_ALLOWED_ORIGINS.to_owned());
    info!(origins = %origins, "CORS allowed origins");
    let app = router(AppState {
        auth: auth.clone(),
        allowed_origins: parse_allowed_origins(&origins),
        shutdown: Some(server.shutdown_handle()),
        failures,
        behind_proxy,
    });
    let listener = tokio::net::TcpListener::bind(http_addr)
        .await
        .expect("HTTP bind");
    let http_handle = tokio::spawn(async move {
        let app = app.into_make_service_with_connect_info::<SocketAddr>();
        if let Err(e) = axum::serve(listener, app).await {
            warn!(error = %e, "HTTP server stopped");
        }
    });

    // ── Run SFU until shutdown ─────────────────────────────────────────
    let stopped = server.run_until(shutdown_signal()).await;

    http_handle.abort();
    if let Err(error) = stopped {
        error!(%error, "server stopped on a failure");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(error) => {
                warn!(%error, "SIGTERM handler not installed");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = interrupt => {}
        _ = terminate => {}
    }
    info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::{
        drain_events, secrets_match, OpenAuth, RateTable, SharedSecretAuth, DEFAULT_LOG_FILTER,
        RATE_LIMIT_MSGS, RATE_LIMIT_WINDOW,
    };
    use crate::http::{AuthOutcome, AuthProvider};
    use seameet::{ParticipantId, Role};
    use std::time::Instant;
    use tokio::sync::broadcast;
    use tracing::Level;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::EnvFilter;

    #[test]
    fn default_filter_shows_library_info() {
        let filter: EnvFilter = DEFAULT_LOG_FILTER.parse().unwrap();
        let subscriber = tracing_subscriber::registry().with(filter);
        tracing::subscriber::with_default(subscriber, || {
            assert!(tracing::enabled!(target: "seameet::recording", Level::INFO));
            assert!(tracing::enabled!(target: "seameet", Level::WARN));
            assert!(!tracing::enabled!(target: "str0m", Level::INFO));
        });
    }

    #[tokio::test]
    async fn event_loop_survives_lag() {
        let (tx, rx) = broadcast::channel(1);
        tx.send(1).unwrap();
        tx.send(2).unwrap();
        tx.send(3).unwrap();
        drop(tx);
        let mut seen = Vec::new();
        drain_events(rx, |event| seen.push(event)).await;
        assert_eq!(seen, vec![3]);
    }

    #[test]
    fn secrets_match_only_on_equal_bytes() {
        assert!(secrets_match(b"s3cret", b"s3cret"));
        assert!(!secrets_match(b"s3cret", b"s3creT"));
        assert!(!secrets_match(b"s3cret", b"s3cre"));
        assert!(!secrets_match(b"s3cret", b"s3crets"));
        assert!(!secrets_match(b"", b"s3cret"));
    }

    #[test]
    fn shared_secret_auth_accepts_only_the_secret() {
        let auth = SharedSecretAuth {
            expected: "s3cret".to_owned(),
            host_token: None,
        };
        assert!(matches!(
            auth.authorize(Some("s3cret"), "r", None),
            AuthOutcome::Anonymous { .. }
        ));
        assert!(matches!(
            auth.authorize(Some("s3cre"), "r", None),
            AuthOutcome::Rejected(_)
        ));
    }

    const MEMBER: AuthOutcome = AuthOutcome::Anonymous { role: Role::Member };
    const HOST: AuthOutcome = AuthOutcome::Anonymous { role: Role::Host };

    #[test]
    fn shared_secret_auth_grants_host_to_the_host_token_only() {
        let auth = SharedSecretAuth {
            expected: "s3cret".to_owned(),
            host_token: Some("h0st".to_owned()),
        };
        assert_eq!(auth.authorize(Some("h0st"), "r", None), HOST);
        assert_eq!(auth.authorize(Some("s3cret"), "r", None), MEMBER);
        assert!(matches!(
            auth.authorize(Some("h0s"), "r", None),
            AuthOutcome::Rejected(_)
        ));
        assert!(matches!(
            auth.authorize(None, "r", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[test]
    fn shared_secret_auth_without_host_token_has_no_host() {
        let auth = SharedSecretAuth {
            expected: "s3cret".to_owned(),
            host_token: None,
        };
        assert_eq!(auth.authorize(Some("s3cret"), "r", None), MEMBER);
        assert!(matches!(
            auth.authorize(Some(""), "r", None),
            AuthOutcome::Rejected(_)
        ));
    }

    #[test]
    fn open_auth_without_host_token_admits_members_only() {
        let auth = OpenAuth { host_token: None };
        assert_eq!(auth.authorize(None, "r", None), MEMBER);
        assert_eq!(auth.authorize(Some("anything"), "r", None), MEMBER);
        assert_eq!(auth.authorize(Some(""), "r", None), MEMBER);
    }

    #[test]
    fn open_auth_grants_host_to_the_host_token_only() {
        let auth = OpenAuth {
            host_token: Some("h0st".to_owned()),
        };
        assert_eq!(auth.authorize(Some("h0st"), "r", None), HOST);
        assert!(matches!(
            auth.authorize(Some("h0sT"), "r", None),
            AuthOutcome::Rejected(_)
        ));
        assert_eq!(auth.authorize(None, "r", None), MEMBER);
        assert_eq!(auth.authorize(Some(""), "r", None), MEMBER);
    }

    #[test]
    fn rate_table_limits_within_window() {
        let mut table = RateTable::default();
        let pid = ParticipantId::random();
        let t0 = Instant::now();
        for _ in 0..RATE_LIMIT_MSGS {
            assert!(table.check(pid, t0));
        }
        assert!(!table.check(pid, t0));
        assert!(table.check(pid, t0 + RATE_LIMIT_WINDOW));
    }

    #[test]
    fn rate_table_drops_stale_entries() {
        let mut table = RateTable::default();
        let t0 = Instant::now();
        for _ in 0..10 {
            table.check(ParticipantId::random(), t0);
        }
        let fresh = ParticipantId::random();
        table.check(fresh, t0 + RATE_LIMIT_WINDOW * 2);
        assert_eq!(table.len(), 1);
    }
}

#[cfg(all(test, feature = "s3"))]
mod s3_tests {
    use super::s3_config;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn s3_config_requires_bucket_and_keys() {
        assert!(s3_config(env(&[])).is_none());
        assert!(s3_config(env(&[
            ("SEAMEET_RECORDING_S3_ACCESS_KEY_ID", "a"),
            ("SEAMEET_RECORDING_S3_SECRET_ACCESS_KEY", "b"),
        ]))
        .is_none());
        assert!(s3_config(env(&[
            ("SEAMEET_RECORDING_S3_BUCKET", ""),
            ("SEAMEET_RECORDING_S3_ACCESS_KEY_ID", "a"),
            ("SEAMEET_RECORDING_S3_SECRET_ACCESS_KEY", "b"),
        ]))
        .is_none());

        let base = [
            ("SEAMEET_RECORDING_S3_BUCKET", "bk"),
            ("SEAMEET_RECORDING_S3_ACCESS_KEY_ID", "a"),
            ("SEAMEET_RECORDING_S3_SECRET_ACCESS_KEY", "b"),
        ];
        let cfg = s3_config(env(&base)).expect("config");
        assert_eq!(cfg.region, "us-east-1");
        assert_eq!(cfg.bucket, "bk");
        assert!(!cfg.allow_http);
        assert!(cfg.endpoint.is_none());

        let mut with_endpoint = base.to_vec();
        with_endpoint.push(("SEAMEET_RECORDING_S3_ENDPOINT", "http://127.0.0.1:9000"));
        let cfg = s3_config(env(&with_endpoint)).expect("config");
        assert!(cfg.allow_http);
        assert_eq!(cfg.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
    }
}
