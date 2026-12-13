//! HTTP mode: MCP over Streamable HTTP, protected either by the built-in OAuth authorization
//! server (the bridge) or by static bearer tokens.

mod oauth;
mod pages;

pub use pages::admin_token;

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use crate::{
    backend::{OAuthBackend, verify_attachment},
    mailauth::Env,
    netguard,
    store::{self, Keys, Store},
    tools::{Backend, MailServer, UserCtx},
};

pub const MCP_SCOPE: &str = "mail";

/// How /mcp is protected.
pub enum Auth {
    /// The OAuth bridge.
    OAuth {
        store: Arc<Store>,
        backend: Arc<OAuthBackend>,
    },
    /// Static bearer tokens (static credentials mode).
    Static { tokens: Vec<String> },
}

pub struct App {
    pub public_url: Option<String>,
    pub auth: Auth,
    pub backend: Arc<dyn Backend>,
    pub keys: Keys,
    pub env: Env,
    pub enable_send: bool,
    limiter: RateLimiter,
    cimd: Mutex<HashMap<String, (store::Client, Instant)>>,
}

impl App {
    pub fn new(
        public_url: Option<String>,
        auth: Auth,
        backend: Arc<dyn Backend>,
        keys: Keys,
        env: Env,
        enable_send: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            public_url: public_url.map(|u| u.trim_end_matches('/').to_string()),
            auth,
            backend,
            keys,
            env,
            enable_send,
            limiter: RateLimiter::new(60, Duration::from_secs(60)),
            cimd: Mutex::new(HashMap::new()),
        })
    }

    /// The public base URL: --public-url, or the X-Forwarded-* headers set by the reverse proxy.
    pub fn base(&self, headers: &HeaderMap) -> String {
        if let Some(u) = &self.public_url {
            return u.clone();
        }
        base_from_headers(headers)
    }

    pub fn resource(&self, headers: &HeaderMap) -> String {
        format!("{}/mcp", self.base(headers))
    }

    fn oauth(&self) -> Option<(&Arc<Store>, &Arc<OAuthBackend>)> {
        match &self.auth {
            Auth::OAuth { store, backend } => Some((store, backend)),
            Auth::Static { .. } => None,
        }
    }
}

fn first_value(v: Option<&HeaderValue>) -> String {
    v.and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(',')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn valid_host(h: &str) -> bool {
    !h.is_empty()
        && h.len() <= 255
        && h.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c))
}

pub fn base_from_headers(h: &HeaderMap) -> String {
    let mut proto = "http".to_string();
    let p = first_value(h.get("x-forwarded-proto"));
    if p == "https" || p == "http" {
        proto = p;
    }
    let mut host = first_value(h.get(header::HOST));
    let fh = first_value(h.get("x-forwarded-host"));
    if valid_host(&fh) {
        host = fh;
    }
    if !valid_host(&host) {
        host = "localhost".into();
    }
    let mut prefix = first_value(h.get("x-forwarded-prefix"));
    if !prefix.starts_with('/') || prefix.contains(['"', '\'', '<', '>', ' ', '?', '#', '\\']) {
        prefix.clear();
    }
    format!("{proto}://{host}{}", prefix.trim_end_matches('/'))
}

/// Keys rate limits on the peer address, or on the address a reverse proxy on a private network
/// reports: a client reaching the server directly cannot pick its own key.
pub fn client_ip(peer: SocketAddr, headers: &HeaderMap) -> String {
    let ip = peer.ip();
    let ip = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    };
    if netguard::public_addr(ip) {
        return ip.to_string();
    }
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(last) = xff.split(',').next_back()
        && let Ok(fwd) = last.trim().parse::<IpAddr>()
    {
        return fwd.to_string();
    }
    ip.to_string()
}

struct RateLimiter {
    limit: u32,
    window: Duration,
    hits: Mutex<HashMap<String, (Instant, u32)>>,
}

impl RateLimiter {
    fn new(limit: u32, window: Duration) -> Self {
        Self {
            limit,
            window,
            hits: Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, key: &str) -> bool {
        let mut hits = self.hits.lock().unwrap();
        let now = Instant::now();
        if hits.len() > 10_000 {
            hits.retain(|_, (start, _)| now.duration_since(*start) < self.window);
        }
        let e = hits.entry(key.to_string()).or_insert((now, 0));
        if now.duration_since(e.0) >= self.window {
            *e = (now, 0);
        }
        e.1 += 1;
        e.1 <= self.limit
    }
}

async fn rate_limit(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    if !app.limiter.allow(&client_ip(peer, req.headers())) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "60")],
            "too many requests\n",
        )
            .into_response();
    }
    next.run(req).await
}

const CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src 'self'; form-action 'self' https: http://localhost:* http://127.0.0.1:*; frame-ancestors 'none'; base-uri 'none'";

async fn security_headers(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Rejects cross-origin form posts (like Go's http.CrossOriginProtection).
async fn cross_origin_protection(
    State(app): State<Arc<App>>,
    req: Request,
    next: Next,
) -> Response {
    if req.method() != Method::GET
        && req.method() != Method::HEAD
        && req.method() != Method::OPTIONS
    {
        let h = req.headers();
        let fetch_site = h.get("sec-fetch-site").and_then(|v| v.to_str().ok());
        let blocked = match fetch_site {
            Some(s) => s != "same-origin" && s != "none",
            None => match h.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
                Some(origin) => {
                    let host = url::Url::parse(origin).ok().and_then(|u| {
                        u.host_str().map(|hs| match u.port() {
                            Some(p) => format!("{hs}:{p}"),
                            None => hs.to_string(),
                        })
                    });
                    let base_host = url::Url::parse(&app.base(h)).ok().and_then(|u| {
                        u.host_str().map(|hs| match u.port() {
                            Some(p) => format!("{hs}:{p}"),
                            None => hs.to_string(),
                        })
                    });
                    let req_host = h
                        .get(header::HOST)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_owned);
                    host.is_none() || (host != base_host && host != req_host)
                }
                None => false,
            },
        };
        if blocked {
            return (StatusCode::FORBIDDEN, "cross-origin request refused\n").into_response();
        }
    }
    next.run(req).await
}

/// Logs method, path and status only: query strings carry codes and are never logged.
async fn log_requests(req: Request, next: Next) -> Response {
    let start = Instant::now();
    let method = req.method().clone();
    let mut path = req.uri().path().to_string();
    if path.starts_with("/attachments/") {
        path = "/attachments/…".into();
    }
    let resp = next.run(req).await;
    tracing::debug!(%method, %path, status = resp.status().as_u16(), ms = start.elapsed().as_millis() as u64, "http");
    resp
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim())
        .filter(|t| !t.is_empty())
}

fn unauthorized(app: &App, headers: &HeaderMap, error: Option<&str>) -> Response {
    let base = app.base(headers);
    let mut v = match &app.auth {
        Auth::OAuth { .. } => {
            format!(
                r#"Bearer resource_metadata="{base}/.well-known/oauth-protected-resource/mcp", scope="{MCP_SCOPE}""#
            )
        }
        Auth::Static { .. } => r#"Bearer realm="jmap-rmcp""#.to_string(),
    };
    if let Some(e) = error {
        v.push_str(&format!(r#", error="{e}""#));
    }
    let mut resp = (StatusCode::UNAUTHORIZED, "unauthorized\n").into_response();
    if let Ok(h) = HeaderValue::from_str(&v) {
        resp.headers_mut().insert(header::WWW_AUTHENTICATE, h);
    }
    resp
}

/// Normalizes a resource URI for comparison (RFC 8707: scheme and host are case-insensitive).
pub fn same_resource(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(x), Ok(y)) => {
            x.scheme() == y.scheme()
                && x.host_str() == y.host_str()
                && x.port_or_known_default() == y.port_or_known_default()
                && x.path().trim_end_matches('/') == y.path().trim_end_matches('/')
                && x.query() == y.query()
        }
        _ => false,
    }
}

/// Authenticates /mcp requests and attaches the caller to the request.
async fn mcp_auth(State(app): State<Arc<App>>, mut req: Request, next: Next) -> Response {
    let headers = req.headers().clone();
    let Some(token) = bearer(&headers) else {
        return unauthorized(&app, &headers, None);
    };
    let base = app.base(&headers);
    let user_id = match &app.auth {
        Auth::Static { tokens } => {
            let ok = tokens
                .iter()
                .any(|t| bool::from(t.as_bytes().ct_eq(token.as_bytes())));
            if !ok {
                return unauthorized(&app, &headers, Some("invalid_token"));
            }
            store::LOCAL_USER.to_string()
        }
        Auth::OAuth { store, .. } => {
            let g = match store.token(token, store::ACCESS_TOKEN).await {
                Ok(g) => g,
                Err(_) => return unauthorized(&app, &headers, Some("invalid_token")),
            };
            if !same_resource(&g.resource, &format!("{base}/mcp")) {
                return unauthorized(&app, &headers, Some("invalid_token"));
            }
            if !g.scope.split_whitespace().any(|s| s == MCP_SCOPE) {
                let mut resp = (StatusCode::FORBIDDEN, "insufficient scope\n").into_response();
                resp.headers_mut().insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_str(&format!(
                        r#"Bearer error="insufficient_scope", scope="{MCP_SCOPE}""#
                    ))
                    .unwrap(),
                );
                return resp;
            }
            g.user_id
        }
    };
    req.extensions_mut().insert(UserCtx {
        user_id,
        base_url: Some(base),
    });
    next.run(req).await
}

/// Serves a signed, short-lived attachment download.
async fn attachment(State(app): State<Arc<App>>, Path(token): Path<String>) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "invalid or expired link\n").into_response();
    let Some(c) = verify_attachment(&app.keys, &token) else {
        return not_found();
    };
    let user = UserCtx {
        user_id: c.user.clone(),
        base_url: None,
    };
    let accts = match app.backend.accounts(&user).await {
        Ok(a) => a,
        Err(_) => return (StatusCode::SERVICE_UNAVAILABLE, "unavailable\n").into_response(),
    };
    let Some(acct) = accts.into_iter().find(|a| a.email == c.email) else {
        return not_found();
    };
    let resp = match acct
        .client
        .download(&c.account, &c.blob, &c.name, &c.content_type)
        .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("attachment download failed: {e:#}");
            return (StatusCode::BAD_GATEWAY, "download failed\n").into_response();
        }
    };
    let name = if c.name.is_empty() {
        "attachment".to_string()
    } else {
        c.name
    };
    let ascii: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_graphic() && ch != '"' && ch != '\\' || ch == ' ' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let disposition = format!(
        "attachment; filename=\"{ascii}\"; filename*=UTF-8''{}",
        url::form_urlencoded::byte_serialize(name.as_bytes())
            .collect::<String>()
            .replace('+', "%20")
    );
    let mut out = Response::new(Body::from_stream(resp.bytes_stream()));
    let h = out.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) = HeaderValue::from_str(&disposition) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    out
}

/// Builds every route.
pub fn router(app: Arc<App>, server: MailServer, stateless: bool, ct: CancellationToken) -> Router {
    // Host validation guards local servers against DNS rebinding; bearer tokens already do here,
    // and the guard would reject a reverse proxy on 127.0.0.1 forwarding a public Host.
    let config = StreamableHttpServerConfig::default()
        .disable_allowed_hosts()
        .with_legacy_session_mode(!stateless)
        .with_cancellation_token(ct);
    let mcp = StreamableHttpService::new(
        move || Ok(server.for_session()),
        LocalSessionManager::default().into(),
        config,
    );

    let mut r = Router::new()
        .route("/healthz", get(|| async { "ok\n" }))
        .route(
            "/",
            get(pages::home).layer(middleware::from_fn(security_headers)),
        )
        .route("/attachments/{token}", get(attachment))
        .merge(
            Router::new()
                .route_service("/mcp", mcp)
                .layer(middleware::from_fn_with_state(app.clone(), mcp_auth)),
        );

    if app.oauth().is_some() {
        let forms = Router::new()
            .route(
                "/authorize",
                get(oauth::authorize).post(oauth::authorize_submit),
            )
            .route("/callback", get(oauth::callback))
            .route("/admin", get(pages::admin).post(pages::admin))
            .layer(middleware::from_fn_with_state(
                app.clone(),
                cross_origin_protection,
            ))
            .layer(middleware::from_fn(security_headers));
        let limited = Router::new()
            .route("/register", axum::routing::post(oauth::register))
            .route("/token", axum::routing::post(oauth::token))
            .route("/revoke", axum::routing::post(oauth::revoke))
            .merge(forms)
            .layer(middleware::from_fn_with_state(app.clone(), rate_limit));
        r = r
            .route(
                "/.well-known/oauth-protected-resource",
                get(oauth::resource_metadata),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(oauth::resource_metadata),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(oauth::auth_server_metadata),
            )
            .route(
                "/.well-known/oauth-authorization-server/mcp",
                get(oauth::auth_server_metadata),
            )
            .merge(limited);
    }
    r.layer(middleware::from_fn(log_requests)).with_state(app)
}

/// Serves until ct is cancelled.
pub async fn serve(
    app: Arc<App>,
    server: MailServer,
    listen: &str,
    stateless: bool,
    ct: CancellationToken,
) -> anyhow::Result<()> {
    if let Some((store, _)) = app.oauth() {
        let store = store.clone();
        let ct = ct.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(600));
            loop {
                tokio::select! {
                    _ = ct.cancelled() => return,
                    _ = t.tick() => if let Err(e) = store.purge().await { tracing::warn!("purging expired records: {e:#}") },
                }
            }
        });
    }
    let listener = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!(addr = %listener.local_addr()?, public_url = ?app.public_url, send_enabled = app.enable_send,
        mode = if app.oauth().is_some() { "oauth" } else { "static" }, "listening");
    let router = router(app, server, stateless, ct.clone());
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move { ct.cancelled().await })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn base_urls() {
        assert_eq!(
            base_from_headers(&headers(&[("host", "localhost:8080")])),
            "http://localhost:8080"
        );
        assert_eq!(
            base_from_headers(&headers(&[
                ("host", "127.0.0.1:8080"),
                ("x-forwarded-proto", "https"),
                ("x-forwarded-host", "mcp.example.com"),
                ("x-forwarded-prefix", "/mail/")
            ])),
            "https://mcp.example.com/mail"
        );
        assert_eq!(
            base_from_headers(&headers(&[("host", "evil\"<>")])),
            "http://localhost"
        );
        assert_eq!(
            base_from_headers(&headers(&[
                ("host", "a.example"),
                ("x-forwarded-prefix", "/x\"><script>")
            ])),
            "http://a.example"
        );
    }

    #[test]
    fn client_ips() {
        let h = headers(&[("x-forwarded-for", "1.2.3.4, 9.9.9.9")]);
        assert_eq!(client_ip("8.8.8.8:1".parse().unwrap(), &h), "8.8.8.8");
        assert_eq!(client_ip("10.0.0.2:1".parse().unwrap(), &h), "9.9.9.9");
        assert_eq!(
            client_ip("127.0.0.1:1".parse().unwrap(), &HeaderMap::new()),
            "127.0.0.1"
        );
    }

    #[test]
    fn resources() {
        assert!(same_resource(
            "https://MCP.example.com/mcp",
            "https://mcp.example.com:443/mcp/"
        ));
        assert!(!same_resource(
            "https://mcp.example.com/mcp",
            "https://other.example.com/mcp"
        ));
    }

    #[test]
    fn rate_limits() {
        let l = RateLimiter::new(2, Duration::from_secs(60));
        assert!(l.allow("a") && l.allow("a") && !l.allow("a") && l.allow("b"));
    }
}
