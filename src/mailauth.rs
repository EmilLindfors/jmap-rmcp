//! The OAuth client of the mail server: discovery, registration, tokens.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, anyhow, bail};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures::future::BoxFuture;
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use crate::{
    jmap::{self, JmapError, discover},
    netguard,
};

/// The JMAP mail scope advertised by Stalwart and other JMAP servers.
pub const MAIL_SCOPE: &str = "urn:ietf:params:oauth:scope:mail";
pub const CALENDARS_SCOPE: &str = "urn:ietf:params:oauth:scope:calendars";
pub const CONTACTS_SCOPE: &str = "urn:ietf:params:oauth:scope:contacts";
pub const FILES_SCOPE: &str = "urn:ietf:params:oauth:scope:files";

/// RFC 8414 authorization server metadata (the fields this project reads).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Meta {
    pub issuer: String,
    #[serde(default)]
    pub authorization_endpoint: String,
    #[serde(default)]
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub registration_endpoint: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub device_authorization_endpoint: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    pub authorization_response_iss_parameter_supported: bool,
}

/// This program's client registration at one authorization server.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Registration {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_secret: String,
    pub auth_method: String,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default, rename = "static", skip_serializing_if = "std::ops::Not::not")]
    pub is_static: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub grant_types: Vec<String>,
}

/// A mail-server token.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MailToken {
    pub access_token: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Expiry as a Unix timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<i64>,
}

impl MailToken {
    fn expired(&self) -> bool {
        self.expiry
            .is_some_and(|e| e - 30 <= chrono::Utc::now().timestamp())
    }
}

/// A token endpoint response.
#[derive(Debug, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub id_token: Option<String>,
}

impl TokenResponse {
    pub fn token(&self, previous_refresh: Option<&str>) -> MailToken {
        MailToken {
            access_token: self.access_token.clone(),
            token_type: self.token_type.clone().unwrap_or_else(|| "Bearer".into()),
            refresh_token: self
                .refresh_token
                .clone()
                .or_else(|| previous_refresh.map(str::to_owned)),
            expiry: self
                .expires_in
                .filter(|s| *s > 0)
                .map(|s| chrono::Utc::now().timestamp() + s),
        }
    }
}

/// A discovered mail server.
#[derive(Debug, Clone)]
pub struct Server {
    pub session_url: String,
    pub meta: Meta,
}

/// The guarded HTTP client used for every request to mail servers.
#[derive(Clone)]
pub struct Env {
    pub http: reqwest::Client,
    pub net: netguard::Options,
}

impl Env {
    pub fn new(net: netguard::Options) -> Self {
        Self {
            http: net.client(Duration::from_secs(30)),
            net,
        }
    }

    /// Finds the JMAP session and the authorization server of an email address.
    pub async fn discover(&self, email: &str) -> anyhow::Result<Server> {
        let session_url = discover::session_url(&self.http, email).await?;
        let meta = self.discover_auth_server(&session_url).await?;
        let su = Url::parse(&session_url)?;
        let same = Url::parse(&meta.issuer)
            .ok()
            .and_then(|iu| {
                iu.host_str()
                    .map(|h| same_site(su.host_str().unwrap_or_default(), h))
            })
            .unwrap_or(false);
        if !same {
            bail!(
                "the JMAP server {} and the authorization server {} it names are not under the same domain",
                su.host_str().unwrap_or_default(),
                meta.issuer
            );
        }
        Ok(Server { session_url, meta })
    }

    /// Finds the authorization server protecting a session URL: RFC 9728 resource metadata first,
    /// then RFC 8414 and OpenID discovery on the same origin.
    pub async fn discover_auth_server(&self, session_url: &str) -> anyhow::Result<Meta> {
        let u = Url::parse(session_url)?;
        let mut issuers = Vec::new();
        if let Some(iss) = self.protected_resource_issuer(&u).await {
            issuers.push(iss);
        }
        let origin = origin(&u);
        if !issuers.contains(&origin) {
            issuers.push(origin);
        }
        let mut errs = Vec::new();
        let mut i = 0;
        while i < issuers.len() {
            let mut claimed = None;
            match self.auth_server_meta(&issuers[i], &mut claimed).await {
                Ok(m) => return Ok(m),
                Err(e) => errs.push(format!("{e:#}")),
            }
            // A server may publish metadata on every host while naming its canonical host as
            // issuer (Stalwart on the bare domain). Follow it only within the same site; the
            // issuer's own metadata must then name itself.
            if let Some(c) = claimed
                && issuers.len() < 4
                && !issuers.contains(&c)
                && Url::parse(&c).is_ok_and(|cu| {
                    same_site(
                        u.host_str().unwrap_or_default(),
                        cu.host_str().unwrap_or_default(),
                    )
                })
            {
                issuers.push(c);
            }
            i += 1;
        }
        bail!(
            "no OAuth authorization server found for {}: {}",
            u.host_str().unwrap_or_default(),
            errs.join("; ")
        )
    }

    async fn protected_resource_issuer(&self, session: &Url) -> Option<String> {
        let mut meta_urls = Vec::new();
        if let Ok(resp) = self.http.get(session.as_str()).send().await {
            for v in resp.headers().get_all(header::WWW_AUTHENTICATE) {
                if let Some(r) = v
                    .to_str()
                    .ok()
                    .and_then(|v| auth_param(v, "resource_metadata"))
                    && let Ok(mu) = resp.url().join(&r)
                {
                    meta_urls.push(mu.to_string());
                }
            }
        }
        meta_urls.push(format!(
            "{}/.well-known/oauth-protected-resource",
            origin(session)
        ));
        for mu in meta_urls {
            #[derive(Deserialize)]
            struct Prm {
                #[serde(default)]
                authorization_servers: Vec<String>,
            }
            if let Ok(p) = self.get_json::<Prm>(&mu).await
                && let Some(first) = p.authorization_servers.into_iter().next()
            {
                return Some(first);
            }
        }
        None
    }

    async fn auth_server_meta(
        &self,
        issuer: &str,
        claimed: &mut Option<String>,
    ) -> anyhow::Result<Meta> {
        let iu = Url::parse(issuer)?;
        let path = iu.path().trim_end_matches('/');
        let o = origin(&iu);
        let candidates = [
            format!("{o}/.well-known/oauth-authorization-server{path}"),
            format!("{o}{path}/.well-known/openid-configuration"),
        ];
        let mut errs = Vec::new();
        for c in candidates {
            let m: Meta = match self.get_json(&c).await {
                Ok(m) => m,
                Err(e) => {
                    errs.push(format!("{e:#}"));
                    continue;
                }
            };
            if m.issuer.trim_end_matches('/') != issuer.trim_end_matches('/') {
                if m.issuer.starts_with("https://") || self.net.allow_http {
                    *claimed = Some(m.issuer.trim_end_matches('/').to_string());
                }
                errs.push(format!(
                    "{c}: issuer {:?} does not match {issuer:?}",
                    m.issuer
                ));
                continue;
            }
            if !m
                .code_challenge_methods_supported
                .iter()
                .any(|s| s == "S256")
            {
                errs.push(format!("{issuer}: PKCE S256 is not supported"));
                continue;
            }
            for ep in [&m.authorization_endpoint, &m.token_endpoint] {
                self.net.check_url(ep)?;
            }
            for ep in [&m.registration_endpoint, &m.device_authorization_endpoint] {
                if !ep.is_empty() {
                    self.net.check_url(ep)?;
                }
            }
            return Ok(m);
        }
        bail!("{}", errs.join("; "))
    }

    pub async fn get_json<T: DeserializeOwned>(&self, u: &str) -> anyhow::Result<T> {
        self.net.check_url(u)?;
        let resp = self
            .http
            .get(u)
            .header(header::ACCEPT, "application/json")
            .send()
            .await?;
        if resp.status() != StatusCode::OK {
            bail!("{u}: HTTP {}", resp.status().as_u16());
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > 1 << 20 {
            bail!("{u}: document too large");
        }
        serde_json::from_slice(&bytes).with_context(|| u.to_string())
    }

    /// Registers a client dynamically (RFC 7591). A confidential registration falls back to a
    /// public PKCE client when the server only allows anonymous public clients (Stalwart).
    pub async fn register(
        &self,
        m: &Meta,
        name: &str,
        redirect_uris: &[String],
        confidential: bool,
    ) -> Result<Registration, RegisterError> {
        if m.registration_endpoint.is_empty() {
            return Err(RegisterError::Unsupported);
        }
        let methods: &[&str] = if confidential {
            &["client_secret_basic", "client_secret_post", "none"]
        } else {
            &["none"]
        };
        let grants = ["authorization_code", "refresh_token"];
        let mut errs = Vec::new();
        for method in methods {
            if !m.token_endpoint_auth_methods_supported.is_empty()
                && !m
                    .token_endpoint_auth_methods_supported
                    .iter()
                    .any(|s| s == method)
            {
                continue;
            }
            let body = json!({
                "redirect_uris": redirect_uris,
                "token_endpoint_auth_method": method,
                "grant_types": grants,
                "response_types": ["code"],
                "client_name": name,
                "client_uri": "https://github.com/emillindfors/jmap-rmcp",
                "scope": scopes(m).join(" "),
            });
            let resp = match self
                .http
                .post(&m.registration_endpoint)
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    errs.push(format!("{method}: {e}"));
                    continue;
                }
            };
            let status = resp.status();
            let v: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                errs.push(format!(
                    "{method}: HTTP {} {}",
                    status.as_u16(),
                    oauth_error_text(&v)
                ));
                continue;
            }
            let client_id = v["client_id"].as_str().unwrap_or_default().to_string();
            let secret = v["client_secret"].as_str().unwrap_or_default().to_string();
            if client_id.is_empty() {
                errs.push(format!("{method}: no client_id issued"));
                continue;
            }
            if *method != "none" && secret.is_empty() {
                errs.push(format!("{method}: no client secret issued"));
                continue;
            }
            let granted = v["grant_types"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|g| g.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_else(|| grants.iter().map(|g| g.to_string()).collect());
            return Ok(Registration {
                client_id,
                client_secret: secret,
                auth_method: method.to_string(),
                redirect_uris: redirect_uris.to_vec(),
                is_static: false,
                grant_types: granted,
            });
        }
        Err(RegisterError::Refused(errs.join("; ")))
    }

    /// Validates a client declared by the operator for a server (email address or JMAP session URL)
    /// and returns the metadata of its authorization server.
    pub async fn static_client(&self, server: &str, r: &mut Registration) -> anyhow::Result<Meta> {
        if r.client_id.is_empty() {
            bail!("the client ID is required");
        }
        if !["none", "client_secret_basic", "client_secret_post"].contains(&r.auth_method.as_str())
        {
            bail!("unknown client authentication");
        }
        if r.auth_method != "none" && r.client_secret.is_empty() {
            bail!("this client authentication needs a secret");
        }
        r.is_static = true;
        if server.contains('@') {
            return Ok(self.discover(server).await?.meta);
        }
        self.net.check_url(server)?;
        self.discover_auth_server(server).await
    }

    /// Exchanges an authorization code (with its PKCE verifier) for tokens.
    pub async fn exchange(
        &self,
        m: &Meta,
        r: &Registration,
        redirect_uri: &str,
        code: &str,
        verifier: &str,
    ) -> anyhow::Result<TokenResponse> {
        self.token_request(
            m,
            r,
            &[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", verifier),
            ],
        )
        .await
    }

    /// Refreshes an access token.
    pub async fn refresh(
        &self,
        m: &Meta,
        r: &Registration,
        refresh_token: &str,
    ) -> anyhow::Result<TokenResponse> {
        self.token_request(
            m,
            r,
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
            ],
        )
        .await
    }

    async fn token_request(
        &self,
        m: &Meta,
        r: &Registration,
        params: &[(&str, &str)],
    ) -> anyhow::Result<TokenResponse> {
        self.net.check_url(&m.token_endpoint)?;
        let mut form: Vec<(&str, &str)> = params.to_vec();
        let mut req = self
            .http
            .post(&m.token_endpoint)
            .header(header::ACCEPT, "application/json");
        match r.auth_method.as_str() {
            "client_secret_basic" => {
                req = req.basic_auth(
                    form_escape(&r.client_id),
                    Some(form_escape(&r.client_secret)),
                );
            }
            "client_secret_post" => {
                form.push(("client_id", &r.client_id));
                form.push(("client_secret", &r.client_secret));
            }
            _ => form.push(("client_id", &r.client_id)),
        }
        let resp = req.form(&form).send().await?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            bail!(
                "token endpoint: HTTP {} {}",
                status.as_u16(),
                oauth_error_text(&v)
            );
        }
        serde_json::from_slice(&bytes).context("token endpoint: invalid response")
    }
}

/// Errors of dynamic client registration.
#[derive(Debug, thiserror::Error)]
pub enum RegisterError {
    #[error("does not support dynamic client registration")]
    Unsupported,
    #[error("dynamic client registration refused: {0}")]
    Refused(String),
}

fn oauth_error_text(v: &Value) -> String {
    match (v["error"].as_str(), v["error_description"].as_str()) {
        (Some(e), Some(d)) => format!("{e}: {d}"),
        (Some(e), None) => e.to_string(),
        _ => String::new(),
    }
}

/// application/x-www-form-urlencoded escaping, used for client_secret_basic (RFC 6749 §2.3.1).
fn form_escape(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn origin(u: &Url) -> String {
    u.origin().ascii_serialization()
}

/// Extracts an auth-param from a WWW-Authenticate header value.
pub fn auth_param(header: &str, name: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(name) {
        let start = from + pos;
        from = start + name.len();
        let before_ok = start == 0 || matches!(header.as_bytes()[start - 1], b' ' | b',' | b'\t');
        let rest = header[from..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let rest = rest[1..].trim_start();
        if let Some(q) = rest.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = q.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => out.extend(chars.next()),
                    '"' => return Some(out),
                    c => out.push(c),
                }
            }
            return None;
        }
        return Some(
            rest.split([',', ' '])
                .next()
                .unwrap_or_default()
                .to_string(),
        );
    }
    None
}

/// Reports whether two host names share their registrable domain (eTLD+1). A JMAP host may only
/// send its users to an authorization server of the same domain, otherwise it could collect the
/// tokens another server issues.
pub fn same_site(a: &str, b: &str) -> bool {
    let a = a.trim_end_matches('.').to_ascii_lowercase();
    let b = b.trim_end_matches('.').to_ascii_lowercase();
    if a == b {
        return true;
    }
    match (psl::domain_str(&a), psl::domain_str(&b)) {
        (Some(da), Some(db)) => da == db,
        _ => false,
    }
}

/// The scopes to request: openid, email, the JMAP mail scope and offline_access when advertised.
pub fn scopes(m: &Meta) -> Vec<String> {
    [
        "openid",
        "email",
        MAIL_SCOPE,
        CALENDARS_SCOPE,
        CONTACTS_SCOPE,
        FILES_SCOPE,
        "offline_access",
    ]
    .into_iter()
    .filter(|s| m.scopes_supported.iter().any(|x| x == s))
    .map(str::to_owned)
    .collect()
}

/// PKCE S256 transform (RFC 7636 §4.2).
pub fn s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Builds the authorization request URL of the mail server.
pub fn auth_code_url(
    m: &Meta,
    r: &Registration,
    redirect_uri: &str,
    state: &str,
    verifier: &str,
    login_hint: &str,
    nonce: &str,
) -> anyhow::Result<String> {
    let mut u = Url::parse(&m.authorization_endpoint)?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &r.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("code_challenge", &s256(verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("login_hint", login_hint)
            .append_pair("nonce", nonce);
        let s = scopes(m);
        if !s.is_empty() {
            q.append_pair("scope", &s.join(" "));
        }
    }
    Ok(u.to_string())
}

/// Validates the RFC 9207 iss parameter of an authorization response.
pub fn check_issuer(m: &Meta, iss: Option<&str>) -> anyhow::Result<()> {
    match iss {
        None | Some("") if m.authorization_response_iss_parameter_supported => {
            bail!("missing iss parameter in the authorization response")
        }
        None | Some("") => Ok(()),
        Some(i) if i.trim_end_matches('/') != m.issuer.trim_end_matches('/') => {
            bail!("unexpected issuer {i:?} in the authorization response")
        }
        Some(_) => Ok(()),
    }
}

/// Verifies the ID token of a token response (nonce, issuer, audience) and returns its subject.
/// An ID token is required when openid was requested. It comes straight from the token endpoint
/// over TLS, which authenticates it (OpenID Connect Core §3.1.3.7).
pub fn id_token_subject(
    m: &Meta,
    client_id: &str,
    tok: &TokenResponse,
    nonce: &str,
) -> anyhow::Result<Option<String>> {
    let Some(raw) = tok.id_token.as_deref().filter(|s| !s.is_empty()) else {
        if scopes(m).iter().any(|s| s == "openid") {
            bail!("the authorization server returned no id_token");
        }
        return Ok(None);
    };
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() != 3 {
        bail!("malformed id_token");
    }
    let payload = URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .context("malformed id_token")?;
    #[derive(Deserialize)]
    struct Claims {
        #[serde(default)]
        iss: String,
        #[serde(default)]
        sub: String,
        #[serde(default)]
        aud: Value,
        #[serde(default)]
        nonce: String,
    }
    let c: Claims = serde_json::from_slice(&payload).context("malformed id_token")?;
    let aud: Vec<&str> = match &c.aud {
        Value::String(s) => vec![s.as_str()],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    if c.nonce != nonce {
        bail!("id_token nonce mismatch");
    }
    if c.iss.trim_end_matches('/') != m.issuer.trim_end_matches('/') {
        bail!("id_token issuer {:?} does not match {:?}", c.iss, m.issuer);
    }
    if !aud.contains(&client_id) {
        bail!("id_token audience mismatch");
    }
    if c.sub.is_empty() {
        bail!("id_token without subject");
    }
    Ok(Some(c.sub))
}

/// Where the token of a [`TokenSource`] is kept, shared by every instance of the server.
pub trait TokenStore: Send + Sync {
    /// The stored token, which another instance may have refreshed.
    fn load(&self) -> BoxFuture<'_, Option<MailToken>>;
    /// Stores a refreshed token.
    fn save<'a>(&'a self, t: &'a MailToken) -> BoxFuture<'a, ()>;
}

/// JMAP credentials backed by an OAuth token that refreshes transparently.
pub struct TokenSource {
    env: Env,
    meta: Meta,
    registration: Registration,
    token: tokio::sync::Mutex<MailToken>,
    store: Option<Arc<dyn TokenStore>>,
}

impl TokenSource {
    pub fn new(
        env: Env,
        meta: Meta,
        registration: Registration,
        token: MailToken,
        store: Option<Arc<dyn TokenStore>>,
    ) -> Self {
        Self {
            env,
            meta,
            registration,
            token: tokio::sync::Mutex::new(token),
            store,
        }
    }

    async fn current(&self) -> anyhow::Result<String> {
        let mut tok = self.token.lock().await;
        if tok.expired()
            && let Some(store) = &self.store
            && let Some(fresh) = store.load().await
        {
            // Another instance may have refreshed it (and the refresh token with it).
            *tok = fresh;
        }
        if tok.expired() {
            let Some(rt) = tok.refresh_token.clone() else {
                return Err(anyhow!(JmapError::Unauthorized).context("the mail token expired"));
            };
            let resp = self
                .env
                .refresh(&self.meta, &self.registration, &rt)
                .await
                .map_err(|e| anyhow!(JmapError::Unauthorized).context(format!("{e:#}")))?;
            *tok = resp.token(Some(&rt));
            if let Some(store) = &self.store {
                store.save(&tok).await;
            }
        }
        Ok(tok.access_token.clone())
    }
}

impl jmap::Credentials for TokenSource {
    fn authorization(&self) -> BoxFuture<'_, anyhow::Result<header::HeaderValue>> {
        Box::pin(async move {
            Ok(header::HeaderValue::from_str(&format!(
                "Bearer {}",
                self.current().await?
            ))?)
        })
    }
}

/// Fixed credentials of static mode: HTTP Basic (app password) or a bearer token.
pub struct StaticCredentials(header::HeaderValue);

impl StaticCredentials {
    pub fn basic(user: &str, password: &str) -> Self {
        let v = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
        let mut h =
            header::HeaderValue::from_str(&format!("Basic {v}")).expect("base64 is a valid header");
        h.set_sensitive(true);
        Self(h)
    }

    pub fn bearer(token: &str) -> anyhow::Result<Self> {
        let mut h = header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        h.set_sensitive(true);
        Ok(Self(h))
    }
}

impl jmap::Credentials for StaticCredentials {
    fn authorization(&self) -> BoxFuture<'_, anyhow::Result<header::HeaderValue>> {
        Box::pin(std::future::ready(Ok(self.0.clone())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sites() {
        assert!(same_site("mail.example.com", "auth.example.com"));
        assert!(same_site("example.com", "mail.example.com."));
        assert!(!same_site("mail.example.com", "example.org"));
        assert!(!same_site("a.github.io", "b.github.io"));
        assert!(same_site("mail.example.co.uk", "auth.example.co.uk"));
        assert!(!same_site("example.co.uk", "other.co.uk"));
    }

    #[test]
    fn www_authenticate() {
        let h = r#"Bearer realm="x", resource_metadata="https://mail.example.com/.well-known/oauth-protected-resource""#;
        assert_eq!(
            auth_param(h, "resource_metadata").unwrap(),
            "https://mail.example.com/.well-known/oauth-protected-resource"
        );
        assert_eq!(
            auth_param("Bearer error=invalid_token", "error").unwrap(),
            "invalid_token"
        );
        assert!(auth_param("Bearer realm=\"x\"", "resource_metadata").is_none());
    }

    #[test]
    fn issuer_param() {
        let m = Meta {
            issuer: "https://auth.example.com/".into(),
            ..Default::default()
        };
        assert!(check_issuer(&m, None).is_ok());
        assert!(check_issuer(&m, Some("https://auth.example.com")).is_ok());
        assert!(check_issuer(&m, Some("https://evil.example")).is_err());
        let strict = Meta {
            authorization_response_iss_parameter_supported: true,
            ..m
        };
        assert!(check_issuer(&strict, None).is_err());
    }

    fn id_token(claims: Value) -> String {
        format!("e30.{}.sig", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    #[test]
    fn id_tokens() {
        let m = Meta {
            issuer: "https://auth.example.com".into(),
            scopes_supported: vec!["openid".into()],
            ..Default::default()
        };
        let tok = |c: Value| TokenResponse {
            access_token: "a".into(),
            token_type: None,
            refresh_token: None,
            expires_in: None,
            id_token: Some(id_token(c)),
        };
        let ok = tok(
            json!({"iss": "https://auth.example.com", "sub": "u1", "aud": ["cid"], "nonce": "n"}),
        );
        assert_eq!(
            id_token_subject(&m, "cid", &ok, "n").unwrap().as_deref(),
            Some("u1")
        );
        assert!(id_token_subject(&m, "cid", &ok, "other").is_err());
        assert!(id_token_subject(&m, "other", &ok, "n").is_err());
        let bad_iss = tok(json!({"iss": "https://evil", "sub": "u1", "aud": "cid", "nonce": "n"}));
        assert!(id_token_subject(&m, "cid", &bad_iss, "n").is_err());
        let none = TokenResponse {
            id_token: None,
            ..ok
        };
        assert!(id_token_subject(&m, "cid", &none, "n").is_err());
    }

    #[test]
    fn pkce() {
        // Cross-checked with Python: base64url(sha256(verifier)) without padding.
        assert_eq!(
            s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWg4J8Ss"),
            "tG3_Bzm7_Pcv4JpJ_tiXJaCNlKVfwz-tOWZeLDM69ME"
        );
    }
}
