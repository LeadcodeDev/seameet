use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use seameet::{Admission, ParticipantId, Role, ShutdownHandle};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use uuid::Uuid;

const MAX_ROOM_ID_LEN: usize = 64;
const MAX_DISPLAY_NAME_LEN: usize = 64;
pub const TOO_MANY_ATTEMPTS: &str = "too many failed attempts, retry later";

/// Authentication contract for the HTTP layer. Integrators implement this
/// to plug their own remote auth provider (e.g. JWT validation against a
/// service like Ferriskey/Keycloak/Auth0). The example ships a permissive
/// default plus a shared-secret implementation toggled by env var.
pub trait AuthProvider: Send + Sync + 'static {
    fn authorize(
        &self,
        bearer: Option<&str>,
        room_id: &str,
        display_name: Option<&str>,
    ) -> AuthOutcome;
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AuthOutcome {
    /// Stable identity provided by the integrator (e.g. derived from JWT sub).
    /// Reserved for integrators wiring a real IdP — not used by the
    /// `OpenAuth` / `SharedSecretAuth` providers shipped with this example.
    Authenticated {
        identity: ParticipantId,
        display_name: Option<String>,
        role: Role,
    },
    /// Anonymous join accepted; server generates a fresh ParticipantId.
    Anonymous { role: Role },
    /// Refused. The reason is returned to the caller as `401 Unauthorized`.
    Rejected(String),
}

#[derive(Clone)]
pub struct AppState {
    pub auth: Arc<dyn AuthProvider>,
    /// Browser origins allowed to call the HTTP API.
    pub allowed_origins: Vec<HeaderValue>,
    /// The SFU's shutdown handle. Once shutdown is requested `/healthz`
    /// answers 503 so that a load balancer stops sending new clients while
    /// connections drain and recordings finalise.
    pub shutdown: Option<ShutdownHandle>,
    /// Failed authentications per client address, shared with the
    /// WebSocket `join`.
    pub failures: Arc<crate::throttle::AuthFailures>,
    /// Behind a reverse proxy the peer address is the proxy's: the client
    /// is the first address of `X-Forwarded-For`.
    pub behind_proxy: bool,
}

pub fn client_ip(behind_proxy: bool, headers: &HeaderMap, peer: Option<IpAddr>) -> Option<IpAddr> {
    if !behind_proxy {
        return peer;
    }
    headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .and_then(|first| first.trim().parse().ok())
        .or(peer)
}

async fn healthz(State(state): State<AppState>) -> StatusCode {
    match &state.shutdown {
        Some(shutdown) if shutdown.is_shutdown() => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::OK,
    }
}

/// Origins of the example frontend in development.
pub const DEFAULT_ALLOWED_ORIGINS: &str =
    "http://localhost:3000,http://127.0.0.1:3000,http://localhost:5173,http://127.0.0.1:5173";

/// Parses a comma-separated origin list, e.g. `SEAMEET_ALLOWED_ORIGINS`.
/// Entries that are not valid header values are skipped.
pub fn parse_allowed_origins(raw: &str) -> Vec<HeaderValue> {
    raw.split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .filter_map(|origin| HeaderValue::from_str(origin).ok())
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct CreateParticipantBody {
    pub display_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateParticipantResponse {
    pub room: RoomDto,
    pub participant: ParticipantDto,
}

#[derive(Debug, Serialize)]
pub struct RoomDto {
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct ParticipantDto {
    pub id: ParticipantId,
    pub display_name: Option<String>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/rooms/:room_id/participants", post(create_participant))
        .route("/healthz", get(healthz))
        .layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(state.allowed_origins.clone()))
                .allow_methods([Method::POST])
                .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE]),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// Mints a participant identity for `room_id`. The bearer token (if any)
/// is forwarded to the configured `AuthProvider` for validation. The
/// **same** bearer should then be sent by the client in the subsequent
/// WebSocket `Join` message — the SFU's `on_authenticate` hook will see it
/// there. The HTTP layer no longer issues its own session token.
async fn create_participant(
    State(state): State<AppState>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    Path(room_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<CreateParticipantBody>,
) -> Response {
    if room_id.is_empty()
        || room_id.len() > MAX_ROOM_ID_LEN
        || room_id.chars().any(|c| c.is_control())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_room_id",
            "invalid room id",
        );
    }

    let display_name = body.display_name.as_deref().map(|name| {
        name.chars()
            .filter(|c| !c.is_control())
            .take(MAX_DISPLAY_NAME_LEN)
            .collect::<String>()
    });

    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").map(str::trim))
        .filter(|s| !s.is_empty());

    let peer = connect_info.map(|ConnectInfo(addr)| addr.ip());
    let ip = client_ip(state.behind_proxy, &headers, peer);
    let now = Instant::now();
    if ip.is_some_and(|ip| !state.failures.allows(ip, now)) {
        return error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            TOO_MANY_ATTEMPTS,
        );
    }
    let outcome = state
        .auth
        .authorize(bearer, &room_id, display_name.as_deref());
    if let Some(ip) = ip {
        match outcome {
            AuthOutcome::Rejected(_) => state.failures.failed(ip, now),
            _ => state.failures.succeeded(ip),
        }
    }
    let pid = match outcome {
        AuthOutcome::Authenticated { identity, .. } => identity,
        AuthOutcome::Anonymous { .. } => ParticipantId::new(Uuid::new_v4()),
        AuthOutcome::Rejected(reason) => {
            warn!(room = %room_id, reason = %reason, "auth rejected");
            return error(StatusCode::UNAUTHORIZED, "unauthorized", &reason);
        }
    };

    info!(participant = %pid, room = %room_id, "participant created");

    let body = CreateParticipantResponse {
        room: RoomDto { id: room_id },
        participant: ParticipantDto {
            id: pid,
            display_name,
        },
    };
    (StatusCode::CREATED, Json(body)).into_response()
}

/// Authorizes a WebSocket `join` with the same provider as the HTTP route.
///
/// Returns the admission the token earns: the identity it proves (the server
/// then refuses a `join` that claims another participant id), its role and
/// its display name.
pub fn authorize_join(
    auth: &dyn AuthProvider,
    room_id: &str,
    token: Option<&str>,
) -> Result<Admission, String> {
    match auth.authorize(token.filter(|t| !t.is_empty()), room_id, None) {
        AuthOutcome::Authenticated {
            identity,
            display_name,
            role,
        } => {
            let admission = Admission::identified(identity).with_role(role);
            Ok(match display_name {
                Some(name) => admission.with_display_name(name),
                None => admission,
            })
        }
        AuthOutcome::Anonymous { role } => Ok(Admission::anonymous().with_role(role)),
        AuthOutcome::Rejected(reason) => Err(reason),
    }
}

fn error(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "error": code, "message": message }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(AuthOutcome);

    impl AuthProvider for Fixed {
        fn authorize(&self, _: Option<&str>, _: &str, _: Option<&str>) -> AuthOutcome {
            self.0.clone()
        }
    }

    fn pid(n: u128) -> ParticipantId {
        ParticipantId::new(Uuid::from_u128(n))
    }

    #[test]
    fn join_with_token_returns_its_identity() {
        let auth = Fixed(AuthOutcome::Authenticated {
            identity: pid(1),
            display_name: None,
            role: Role::Member,
        });
        let admission = authorize_join(&auth, "r", Some("t")).unwrap();
        assert_eq!(admission.identity, Some(pid(1)));
        assert_eq!(admission.role, Role::Member);
    }

    #[test]
    fn join_rejected_by_provider_is_refused() {
        let auth = Fixed(AuthOutcome::Rejected("invalid token".to_owned()));
        assert_eq!(
            authorize_join(&auth, "r", Some("t")),
            Err("invalid token".to_owned())
        );
    }

    async fn cors_origin_header(origin: &str) -> Option<HeaderValue> {
        use tower::ServiceExt;
        let app = router(AppState {
            auth: Arc::new(Fixed(AuthOutcome::Anonymous { role: Role::Member })),
            allowed_origins: parse_allowed_origins("https://meet.example.com"),
            shutdown: None,
            failures: Arc::default(),
            behind_proxy: false,
        });
        let request = axum::http::Request::builder()
            .method(Method::OPTIONS)
            .uri("/rooms/r/participants")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .cloned()
    }

    #[tokio::test]
    async fn cors_allows_only_listed_origins() {
        assert_eq!(
            cors_origin_header("https://meet.example.com").await,
            Some(HeaderValue::from_static("https://meet.example.com"))
        );
        assert_eq!(cors_origin_header("https://evil.example").await, None);
    }

    #[test]
    fn origin_list_is_parsed_and_trimmed() {
        let origins = parse_allowed_origins(" https://a.example , ,http://b.example:3000");
        assert_eq!(origins.len(), 2);
        assert_eq!(origins[1], "http://b.example:3000");
    }

    #[test]
    fn anonymous_join_is_accepted() {
        let auth = Fixed(AuthOutcome::Anonymous { role: Role::Member });
        let admission = authorize_join(&auth, "r", None).unwrap();
        assert_eq!(admission.identity, None);
        assert_eq!(admission.role, Role::Member);
    }

    #[test]
    fn anonymous_host_join_keeps_its_role() {
        let auth = Fixed(AuthOutcome::Anonymous { role: Role::Host });
        let admission = authorize_join(&auth, "r", None).unwrap();
        assert_eq!(admission.role, Role::Host);
        assert_eq!(admission.identity, None);
    }

    #[tokio::test]
    async fn repeated_failures_from_one_address_get_429() {
        use axum::extract::connect_info::MockConnectInfo;
        use tower::ServiceExt;
        let app = router(AppState {
            auth: Arc::new(Fixed(AuthOutcome::Rejected("no".to_owned()))),
            allowed_origins: Vec::new(),
            shutdown: None,
            failures: Arc::default(),
            behind_proxy: false,
        })
        .layer(MockConnectInfo(SocketAddr::from(([192, 0, 2, 9], 4000))));
        let attempt = |app: Router| async move {
            let request = axum::http::Request::builder()
                .method(Method::POST)
                .uri("/rooms/r/participants")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer guess")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            app.oneshot(request).await.unwrap().status()
        };
        for _ in 0..crate::throttle::MAX_FAILURES {
            assert_eq!(attempt(app.clone()).await, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(attempt(app).await, StatusCode::TOO_MANY_REQUESTS);
    }

    fn forwarded(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_str(value).unwrap());
        headers
    }

    #[test]
    fn client_ip_uses_the_peer_unless_behind_a_proxy() {
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let headers = forwarded("203.0.113.7");
        assert_eq!(client_ip(false, &headers, Some(peer)), Some(peer));
        assert_eq!(
            client_ip(true, &headers, Some(peer)),
            Some("203.0.113.7".parse().unwrap())
        );
    }

    #[test]
    fn client_ip_takes_the_first_forwarded_address() {
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        assert_eq!(
            client_ip(true, &forwarded(" 203.0.113.7 , 198.51.100.1"), Some(peer)),
            Some("203.0.113.7".parse().unwrap())
        );
        assert_eq!(
            client_ip(true, &forwarded("2001:db8::1, 10.0.0.1"), Some(peer)),
            Some("2001:db8::1".parse().unwrap())
        );
    }

    #[test]
    fn client_ip_falls_back_to_the_peer() {
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        assert_eq!(client_ip(true, &HeaderMap::new(), Some(peer)), Some(peer));
        assert_eq!(
            client_ip(true, &forwarded("unknown"), Some(peer)),
            Some(peer)
        );
        assert_eq!(client_ip(true, &forwarded(""), Some(peer)), Some(peer));
        assert_eq!(client_ip(true, &HeaderMap::new(), None), None);
    }

    #[tokio::test]
    async fn behind_a_proxy_failures_are_counted_per_forwarded_client() {
        use axum::extract::connect_info::MockConnectInfo;
        use tower::ServiceExt;
        let app = router(AppState {
            auth: Arc::new(Fixed(AuthOutcome::Rejected("no".to_owned()))),
            allowed_origins: Vec::new(),
            shutdown: None,
            failures: Arc::default(),
            behind_proxy: true,
        })
        .layer(MockConnectInfo(SocketAddr::from(([10, 0, 0, 1], 4000))));
        let attempt = |app: Router, client: &'static str| async move {
            let request = axum::http::Request::builder()
                .method(Method::POST)
                .uri("/rooms/r/participants")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::AUTHORIZATION, "Bearer guess")
                .header("x-forwarded-for", client)
                .body(axum::body::Body::from("{}"))
                .unwrap();
            app.oneshot(request).await.unwrap().status()
        };
        for _ in 0..crate::throttle::MAX_FAILURES {
            assert_eq!(
                attempt(app.clone(), "203.0.113.7").await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            attempt(app.clone(), "203.0.113.7").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(attempt(app, "203.0.113.8").await, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        use tower::ServiceExt;
        let app = router(AppState {
            auth: Arc::new(Fixed(AuthOutcome::Rejected("no".to_owned()))),
            allowed_origins: Vec::new(),
            shutdown: None,
            failures: Arc::default(),
            behind_proxy: false,
        });
        let request = axum::http::Request::builder()
            .method(Method::GET)
            .uri("/healthz")
            .body(axum::body::Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn healthz_reports_the_drain() {
        use tower::ServiceExt;
        let server = seameet::SeaMeetServer::builder()
            .without_listener()
            .udp_port(0)
            .local_only()
            .allow_unauthenticated_joins()
            .build()
            .await
            .unwrap();
        let shutdown = server.shutdown_handle();
        let app = router(AppState {
            auth: Arc::new(Fixed(AuthOutcome::Rejected("no".to_owned()))),
            allowed_origins: Vec::new(),
            shutdown: Some(shutdown.clone()),
            failures: Arc::default(),
            behind_proxy: false,
        });
        let status = |app: Router| async move {
            let request = axum::http::Request::builder()
                .method(Method::GET)
                .uri("/healthz")
                .body(axum::body::Body::empty())
                .unwrap();
            app.oneshot(request).await.unwrap().status()
        };
        assert_eq!(status(app.clone()).await, StatusCode::OK);

        shutdown.shutdown();

        assert_eq!(status(app).await, StatusCode::SERVICE_UNAVAILABLE);
    }
}
