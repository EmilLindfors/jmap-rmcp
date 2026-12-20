//! The few HTML pages of the bridge: home, sign-in, error pages and static-client admin.

use std::sync::Arc;

use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD};
use subtle::ConstantTimeEq;
use url::Url;

use super::{App, oauth::Pending};
use crate::{
    backend::HOST_KIND,
    mailauth::Registration,
    store::{Host, Keys},
};

/// Escapes text for HTML element content and quoted attribute values.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const STYLE: &str = r#":root{color-scheme:light dark;--fg:#1d2330;--muted:#5b6475;--bg:#f6f7f9;--card:#fff;--line:#d9dde4;--accent:#2b59c3;--err:#b42318}
@media (prefers-color-scheme:dark){:root{--fg:#e7e9ee;--muted:#a3abba;--bg:#14171c;--card:#1d2128;--line:#343a45;--accent:#7aa2ff;--err:#ff8a80}}
*{box-sizing:border-box}body{margin:0;background:var(--bg);color:var(--fg);font:16px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif}
main{max-width:30rem;margin:8vh auto;padding:0 1rem}.card{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:1.5rem}
h1{font-size:1.3rem;margin:0 0 .75rem}p{margin:.5rem 0}.muted{color:var(--muted);font-size:.9rem}.err{color:var(--err)}
label{display:block;font-weight:600;margin:1rem 0 .25rem}input,select{width:100%;padding:.6rem .7rem;border:1px solid var(--line);border-radius:8px;background:transparent;color:inherit;font:inherit}
.row{display:flex;gap:.5rem;margin-top:1.25rem}button{flex:1;padding:.65rem;border-radius:8px;border:1px solid var(--line);background:transparent;color:inherit;font:inherit;cursor:pointer}
.check{display:flex;gap:.6rem;align-items:center;font-weight:400}.check input{width:auto}button.primary{background:var(--accent);border-color:var(--accent);color:#fff}code{word-break:break-all}dl{margin:.75rem 0}dt{font-weight:600}dd{margin:0 0 .5rem}"#;

pub fn render(status: StatusCode, title: &str, body: &str) -> Response {
    let html = format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{} · jmap-rmcp</title><style>{STYLE}</style></head><body><main><div class="card">{body}</div>
<p class="muted">jmap-rmcp · <a href="https://github.com/emillindfors/jmap-rmcp">source</a></p></main></body></html>"#,
        esc(title)
    );
    (status, Html(html)).into_response()
}

fn details(d: &[(&str, &str)]) -> String {
    if d.is_empty() {
        return String::new();
    }
    let items: String = d
        .iter()
        .map(|(k, v)| format!("<dt>{}</dt><dd><code>{}</code></dd>", esc(k), esc(v)))
        .collect();
    format!("<dl>{items}</dl>")
}

/// A page with a title, a message and optional details.
pub fn page(status: StatusCode, title: &str, msg: &str, d: &[(&str, &str)]) -> Response {
    render(
        status,
        title,
        &format!("<h1>{}</h1><p>{}</p>{}", esc(title), esc(msg), details(d)),
    )
}

/// The sign-in page: asks for the email address of the mailbox to connect.
pub fn login(id: &str, p: &Pending, error: &str) -> Response {
    let (intro, cancel) = if p.for_agents {
        (
            "Sign in to your mailbox to choose which agents may work in it.".to_string(),
            "Cancel",
        )
    } else {
        (client_intro(p), "Deny")
    };
    let err = if error.is_empty() {
        String::new()
    } else {
        format!(r#"<p class="err">{}</p>"#, esc(error))
    };
    let body = format!(
        r#"<h1>Connect your mailbox</h1>
<p>{intro}</p>
<p class="muted">Enter your email address. You will then sign in on your own mail server's page; your password never goes through this bridge or the assistant.</p>
{err}<form method="post" action="authorize"><input type="hidden" name="request" value="{}">
<label for="email">Email address</label><input id="email" name="email" type="email" autocomplete="email" required autofocus value="{}">
<div class="row"><button type="submit" name="action" value="deny">{cancel}</button><button class="primary" type="submit" name="action" value="allow">Continue</button></div>
</form>"#,
        esc(id),
        esc(&p.email)
    );
    render(
        if error.is_empty() {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        },
        "Connect your mailbox",
        &body,
    )
}

/// What the MCP client asks for, and where it receives it.
fn client_intro(p: &Pending) -> String {
    let host = Url::parse(&p.redirect_uri)
        .ok()
        .map(|u| match u.host_str() {
            Some(h) => match u.port() {
                Some(port) => format!("{h}:{port}"),
                None => h.to_string(),
            },
            None => format!("{}:", u.scheme()),
        })
        .unwrap_or_default();
    let name = if p.client_name.is_empty() {
        "An application"
    } else {
        &p.client_name
    };
    let host_note = if host.is_empty() {
        String::new()
    } else {
        format!(" (it will receive access at <code>{}</code>)", esc(&host))
    };
    format!(
        "<strong>{}</strong> asks to read and organize your email through this bridge{host_note}.",
        esc(name)
    )
}

pub async fn home(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let how = if app.oauth().is_some() {
        "Add its MCP address to your assistant; you will be asked to sign in with your mail account."
    } else {
        "Add its MCP address to your assistant with the API token configured on this server as a bearer token."
    };
    let msg = format!("This is an MCP server giving AI assistants access to JMAP mailboxes. {how}");
    let resource = app.resource(&headers);
    let connect = format!("{}/connect", app.base(&headers));
    let mut details = vec![("MCP address", resource.as_str())];
    if app.agents().is_some() {
        details.push(("Choose which agents may work in your mailbox", &connect));
    }
    page(StatusCode::OK, "jmap-rmcp", &msg, &details)
}

/// The token protecting /admin, printed by `jmap-rmcp admin-token`.
pub fn admin_token(keys: &Keys) -> String {
    URL_SAFE_NO_PAD.encode(keys.key("admin-page"))[..32].to_string()
}

fn basic_password(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, b) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let s = String::from_utf8(STANDARD.decode(b.trim()).ok()?).ok()?;
    Some(s.split_once(':')?.1.to_string())
}

pub async fn admin(
    State(app): State<Arc<App>>,
    method: Method,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Some((st, _)) = app.oauth() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let ok = basic_password(&headers)
        .is_some_and(|p| bool::from(p.as_bytes().ct_eq(admin_token(&app.keys).as_bytes())));
    if !ok {
        let mut r = (
            StatusCode::UNAUTHORIZED,
            "the admin token is printed by: jmap-rmcp admin-token\n",
        )
            .into_response();
        r.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(r#"Basic realm="jmap-rmcp admin", charset="UTF-8""#),
        );
        return r;
    }
    let callback = format!("{}/callback", app.base(&headers));
    let (mut status, mut notice) = (StatusCode::OK, String::new());
    if method == Method::POST {
        let form: std::collections::HashMap<String, String> =
            url::form_urlencoded::parse(&body).into_owned().collect();
        let get = |k: &str| form.get(k).map(String::as_str).unwrap_or_default();
        let mut reg = Registration {
            client_id: get("client_id").trim().to_string(),
            client_secret: get("client_secret").to_string(),
            auth_method: get("auth_method").to_string(),
            redirect_uris: vec![callback.clone()],
            ..Default::default()
        };
        let saved = match app.env.static_client(get("server").trim(), &mut reg).await {
            Ok(meta) => {
                st.save_host(
                    &meta.issuer.clone(),
                    HOST_KIND,
                    &Host {
                        meta,
                        registration: reg,
                    },
                )
                .await
            }
            Err(e) => Err(e),
        };
        match saved {
            Ok(()) => notice = "<p>Saved.</p>".into(),
            Err(e) => {
                status = StatusCode::BAD_REQUEST;
                notice = format!(r#"<p class="err">{}</p>"#, esc(&format!("{e:#}")));
            }
        }
    }
    let hosts = st.static_hosts(HOST_KIND).await.unwrap_or_default();
    let configured = if hosts.is_empty() {
        String::new()
    } else {
        let list: String = hosts
            .iter()
            .map(|h| format!("<code>{}</code> ", esc(h)))
            .collect();
        format!(r#"<p class="muted">Configured: {list}</p>"#)
    };
    let body = format!(
        r#"<h1>Static mail-server clients</h1>
<p>Use this page only when a mail server refuses dynamic client registration. Declare an OAuth client on the mail server with this redirect address, then enter its credentials below.</p>
<dl><dt>Redirect address</dt><dd><code>{}</code></dd></dl>
{notice}{configured}<form method="post" action="admin">
<label for="server">Mail server</label><input id="server" name="server" required placeholder="user@example.com or https://mail.example.com">
<label for="client_id">Client ID</label><input id="client_id" name="client_id" required autocomplete="off">
<label for="client_secret">Client secret (empty for a public client)</label><input id="client_secret" name="client_secret" type="password" autocomplete="off">
<label for="auth_method">Client authentication</label><select id="auth_method" name="auth_method">
<option value="client_secret_basic">client_secret_basic</option><option value="client_secret_post">client_secret_post</option><option value="none">none (public client with PKCE)</option></select>
<div class="row"><button class="primary" type="submit">Save</button></div></form>"#,
        esc(&callback)
    );
    render(status, "Admin", &body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        assert_eq!(
            esc(r#"<a href="x">'&'</a>"#),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }
}
