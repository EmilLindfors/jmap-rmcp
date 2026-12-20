//! Agents that sign in as themselves: their requests to /mcp, and /connect, the page where a
//! person connects a mailbox and says which agents may work in it.

use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};

use super::{
    App,
    oauth::{self, Pending},
    pages::{self, esc},
};
use crate::{
    agents::Agents,
    backend::OAuthBackend,
    store::{Store, random_token},
    tools::{AgentCtx, UserCtx, withdrawn},
};

/// Names the mailbox an agent's request is for.
pub const MAILBOX_HEADER: HeaderName = HeaderName::from_static("jmap-mcp-mailbox");
const SESSION_HEADER: &str = "mcp-session-id";

/// How long the page stays open after signing in at the mail server.
const PAGE_TTL: Duration = Duration::from_secs(900);
const PAGE_COOKIE: &str = "jmap_mcp_connect";

/// Why an agent's request is refused.
pub enum Refusal {
    /// The token does not count.
    Token,
    /// No mailbox for this agent. Every reason gives the same answer, so that an agent cannot
    /// find out who is connected; the log tells them apart.
    Mailbox,
    Unavailable,
}

impl Refusal {
    pub fn response(self, app: &App, headers: &HeaderMap) -> Response {
        match self {
            Self::Token => super::unauthorized(app, headers, Some("invalid_token")),
            Self::Mailbox => (
                StatusCode::FORBIDDEN,
                "name a mailbox that allowed this agent in the Jmap-Mcp-Mailbox header\n",
            )
                .into_response(),
            Self::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable\n").into_response(),
        }
    }
}

/// Whether a bearer token may be an agent's: a signed token has dots, the bridge's own have none.
pub fn may_be_agent(token: &str) -> bool {
    token.contains('.')
}

/// The agent a request comes from and the mailbox it may use.
pub async fn authenticate(
    agents: &Agents,
    backend: &OAuthBackend,
    headers: &HeaderMap,
    token: &str,
) -> Result<(String, AgentCtx), Refusal> {
    let agent = agents.verify(token).await.map_err(|e| {
        tracing::info!("an agent's token was refused: {e:#}");
        Refusal::Token
    })?;
    let refused = |mailbox: &str, why: &str| {
        tracing::info!(agent = %agent.name, mailbox = ?mailbox, "agent refused: {why}");
        Refusal::Mailbox
    };
    let Some(email) = mailbox(headers) else {
        return Err(refused("", "the request names no mailbox"));
    };
    let unavailable = |e: anyhow::Error| {
        tracing::error!(agent = %agent.name, "looking up an agent's mailbox: {e:#}");
        Refusal::Unavailable
    };
    let Some(account) = backend
        .agent_account(&agent.subject, &email)
        .await
        .map_err(unavailable)?
    else {
        return Err(refused(&email, "no mailbox with this address allowed it"));
    };
    if !backend.sign_in_lasts(&account).await.map_err(unavailable)? {
        return Err(refused(
            &email,
            "the mail server no longer renews the sign-in, so the permission ended",
        ));
    }
    tracing::info!(agent = %agent.name, mailbox = %account.email, "agent request");
    Ok((
        account.user_id,
        AgentCtx {
            name: agent.name.clone(),
            subject: agent.subject.clone(),
            mailbox: account.email,
            account_id: account.id,
        },
    ))
}

/// The address in the mailbox header, if there is exactly one.
fn mailbox(headers: &HeaderMap) -> Option<String> {
    let mut all = headers.get_all(MAILBOX_HEADER).iter();
    let (one, None) = (all.next()?, all.next()) else {
        return None;
    };
    let s = std::str::from_utf8(one.as_bytes()).ok()?.trim();
    (!s.is_empty() && s.len() <= 320).then(|| s.to_lowercase())
}

pub fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers.get(SESSION_HEADER)?.to_str().ok()
}

/// The MCP sessions agents opened. rmcp takes a session id from anyone who knows it, while an
/// agent's session belongs to the agent and the mailbox that opened it.
#[derive(Default)]
pub struct Sessions(std::sync::Mutex<HashMap<String, String>>);

impl Sessions {
    /// Whether a caller may use a session: an agent only its own, anyone else none of an agent.
    pub fn permits(&self, id: &str, user: &UserCtx) -> bool {
        let owner = self.0.lock().unwrap().get(id).cloned();
        owner == user.agent.as_ref().map(|_| user.caller())
    }

    /// Records who opened a session, and forgets those that ended.
    pub async fn opened(
        &self,
        id: &str,
        user: &UserCtx,
        live: &rmcp::transport::streamable_http_server::session::local::LocalSessionManager,
    ) {
        let live = live.sessions.read().await;
        let mut owners = self.0.lock().unwrap();
        owners.retain(|id, _| live.contains_key(id.as_str()));
        owners.insert(id.to_string(), user.caller());
    }
}

/// What rmcp answers for a session it does not know, which makes the client open a new one.
pub fn unknown_session() -> Response {
    (StatusCode::NOT_FOUND, "Not Found: Session not found").into_response()
}

/// Ends a response that is still open when the person withdraws the agent's permission.
pub fn until_withdrawn(app: &Arc<App>, user: UserCtx, resp: Response) -> Response {
    let backend = app.backend.clone();
    let end = Box::pin(async move { withdrawn(&*backend, &user).await });
    let (parts, body) = resp.into_parts();
    Response::from_parts(
        parts,
        Body::from_stream(body.into_data_stream().take_until(end)),
    )
}

/// A person who signed in at their mail server to say which agents may work in the mailbox.
#[derive(Serialize, Deserialize, Clone)]
pub struct Owner {
    pub account_id: String,
    /// The address the mail server gave for the mailbox.
    pub email: String,
    pub issuer: String,
}

fn cookie(base: &str, value: &str, max_age: u64) -> HeaderValue {
    oauth::set_cookie(base, PAGE_COOKIE, value, max_age)
}

/// Opens the page for a person who just signed in.
pub async fn open_page(st: &Store, base: &str, owner: &Owner) -> anyhow::Result<Response> {
    let id = random_token("");
    // Stored under its hash, like every other secret the bridge gives out.
    st.save_auth_request(&st.hash(&id), owner, PAGE_TTL).await?;
    let mut resp = Redirect::to(&format!("{base}/connect")).into_response();
    resp.headers_mut()
        .append(header::SET_COOKIE, cookie(base, &id, PAGE_TTL.as_secs()));
    Ok(resp)
}

fn retry() -> Response {
    pages::page(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Error",
        "Please retry.",
        &[],
    )
}

/// The person the page is open for, if they signed in.
async fn owner(st: &Store, headers: &HeaderMap, close: bool) -> Option<Owner> {
    let id = oauth::cookie_value(headers, PAGE_COOKIE)?;
    st.auth_request(&st.hash(&id), close).await.ok()
}

/// The agents' page, or the sign-in that leads to it.
pub async fn connect(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    let Some((st, agents)) = app.agents() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(o) = owner(st, &headers, false).await {
        return agents_page(&app, st, agents, &o, "").await;
    }
    match oauth::start(st, Pending::for_agents()).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!("saving a sign-in request: {e:#}");
            retry()
        }
    }
}

/// Saves which agents are allowed, or closes the page.
pub async fn connect_submit(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((st, agents)) = app.agents() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let form: Vec<(String, String)> = url::form_urlencoded::parse(&body).into_owned().collect();
    let close = form.iter().any(|(k, v)| k == "action" && v == "close");
    let Some(o) = owner(st, &headers, close).await else {
        return pages::page(
            StatusCode::BAD_REQUEST,
            "Expired",
            "Nothing was changed: you have to sign in again first. Open this page once more.",
            &[],
        );
    };
    if close {
        let mut resp = pages::page(StatusCode::OK, "Done", "You can close this page.", &[]);
        resp.headers_mut()
            .append(header::SET_COOKIE, cookie(&app.base(&headers), "", 0));
        return resp;
    }
    let chosen: Vec<String> = form
        .into_iter()
        .filter(|(k, _)| k == "agent")
        .map(|(_, v)| v)
        .collect();
    if let Err(e) = agents_backend(&app)
        .set_allowed_agents(&o.account_id, &o.issuer, &o.email, &chosen)
        .await
    {
        tracing::error!("saving the allowed agents: {e:#}");
        return retry();
    }
    let names: Vec<_> = agents
        .list()
        .iter()
        .filter(|a| chosen.contains(&a.subject))
        .map(|a| a.name.as_str())
        .collect();
    tracing::info!(mailbox = %o.email, agents = %names.join(", "), "the owner set the allowed agents");
    agents_page(&app, st, agents, &o, "Saved.").await
}

fn agents_backend(app: &App) -> &OAuthBackend {
    app.oauth().expect("agents need the bridge").1
}

async fn agents_page(
    app: &App,
    st: &Store,
    agents: &Agents,
    owner: &Owner,
    notice: &str,
) -> Response {
    let allowed = match st.allowed_agents(agents.issuer(), &owner.account_id).await {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("reading the allowed agents: {e:#}");
            return retry();
        }
    };
    let list: String = agents
        .list()
        .iter()
        .map(|a| {
            format!(
                r#"<label class="check"><input type="checkbox" name="agent" value="{}"{}> {}</label>"#,
                esc(&a.subject),
                if allowed.contains(&a.subject) {
                    " checked"
                } else {
                    ""
                },
                esc(&a.name)
            )
        })
        .collect();
    let notice = if notice.is_empty() {
        String::new()
    } else {
        format!(r#"<p role="status"><strong>{}</strong></p>"#, esc(notice))
    };
    let send = if app.enable_send {
        ", and send email as you"
    } else {
        ""
    };
    pages::render(
        StatusCode::OK,
        "Agents",
        &format!(
            r#"<h1>Agents in {}</h1>{notice}
<p>An agent you allow can work in this mailbox at any time, without you being there. It can read, move and delete your email, change your calendars, contacts and files{send}.</p>
<p class="muted">It keeps this until you withdraw it here, or until your mail server ends the sign-in.</p>
<form method="post" action="connect">{list}
<div class="row"><button type="submit" name="action" value="close">Close</button><button class="primary" type="submit" name="action" value="save">Save</button></div></form>"#,
            esc(&owner.email)
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_mailbox() {
        let mut h = HeaderMap::new();
        assert_eq!(mailbox(&h), None);
        h.insert(MAILBOX_HEADER, HeaderValue::from_static("  "));
        assert_eq!(mailbox(&h), None);
        h.insert(
            MAILBOX_HEADER,
            HeaderValue::from_static(" Anna@Example.com "),
        );
        assert_eq!(mailbox(&h).as_deref(), Some("anna@example.com"));
        h.append(MAILBOX_HEADER, HeaderValue::from_static("ben@example.com"));
        assert_eq!(mailbox(&h), None);
    }
}
