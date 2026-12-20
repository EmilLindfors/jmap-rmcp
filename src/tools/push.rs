//! Notifications when there is something new: MCP resource subscriptions on whats_new
//! checkpoints, driven by JMAP push.
//!
//! A client subscribes to `jmap-mcp://changes/{checkpoint}` (with `resources/subscribe`, or
//! `subscriptions/listen` from protocol 2026-07-28 on). While any subscription of a mail account
//! is open, one JMAP event source (RFC 8620 §7.3) watches its emails, mailboxes, calendar events
//! and contacts. After a change, each subscription checks what whats_new would report for its
//! checkpoint, without moving the checkpoint, and sends `notifications/resources/updated` only
//! when that holds something it has not announced yet. So the many state changes that bring
//! nothing to report (flags, moves, the assistant's own edits) wake no one, and whats_new stays
//! the one place that says what changed.
//!
//! A dropped event source is opened again, and every (re)connection counts as a possible change:
//! a change made while it was down is found by the check, never lost. A server without an event
//! source is checked every minute instead.

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use futures::StreamExt;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use super::{
    Account, MailServer, Stop, UserCtx,
    changes::{Kind, checkpoint_name, parse_kinds},
};
use crate::jmap::Client;

pub(super) const CHANGES_PREFIX: &str = "jmap-mcp://changes/";
pub(super) const CHANGES_TEMPLATE: &str = "jmap-mcp://changes/{checkpoint}{?account,include}";
/// The data types watched.
const TYPES: &[&str] = &["Email", "Mailbox", "CalendarEvent", "ContactCard"];
/// The ping interval asked for (Stalwart sends one at least every 30 seconds).
const PING_SECS: u64 = 30;
/// How long a burst of changes may take to settle before checking.
const DEBOUNCE: Duration = Duration::from_secs(2);
/// The least time between two notifications of one subscription.
const MIN_GAP: Duration = Duration::from_secs(10);
/// How often a server without an event source is checked.
const POLL: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
/// Longest event-source line kept in memory.
const MAX_LINE: usize = 1 << 20;
/// Subscriptions one MCP session or listen request may hold.
pub(super) const MAX_SUBSCRIPTIONS: usize = 32;

/// A subscribable resource: what whats_new would report for one checkpoint.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Target {
    pub uri: String,
    pub checkpoint: String,
    pub account: Option<String>,
    /// What to check; by default what the checkpoint was last used with.
    pub include: Option<Vec<Kind>>,
}

impl Target {
    pub fn parse(uri: &str) -> Result<Self, String> {
        let rest = uri
            .strip_prefix(CHANGES_PREFIX)
            .ok_or_else(|| format!("unknown resource {uri}"))?;
        let (name, query) = rest.split_once('?').unwrap_or((rest, ""));
        let checkpoint = checkpoint_name(Some(name)).map_err(|e| e.text())?;
        let mut t = Target {
            uri: uri.to_string(),
            checkpoint,
            account: None,
            include: None,
        };
        for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
            match &*k {
                "account" if !v.trim().is_empty() => t.account = Some(v.trim().to_string()),
                "account" => {}
                "include" => {
                    let names: Vec<&str> = v.split(',').filter(|s| !s.trim().is_empty()).collect();
                    t.include = Some(parse_kinds(&names).map_err(|e| e.text())?);
                }
                other => {
                    return Err(format!(
                        "unknown parameter {other:?} in {uri}: use account and include"
                    ));
                }
            }
        }
        Ok(t)
    }
}

/// The event sources open, one per user and mail account, shared by its subscriptions.
#[derive(Default)]
pub struct Push {
    watchers: Mutex<HashMap<String, Weak<Watcher>>>,
}

/// One event source; it closes when the last subscription using it ends.
struct Watcher {
    tx: broadcast::Sender<()>,
    stop: CancellationToken,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Push {
    fn watch(&self, user_id: &str, acct: &Account) -> (Arc<Watcher>, broadcast::Receiver<()>) {
        let key = format!("{user_id}\u{0}{}", acct.email);
        let mut all = self.watchers.lock().unwrap();
        all.retain(|_, w| w.strong_count() > 0);
        if let Some(w) = all.get(&key).and_then(Weak::upgrade) {
            let rx = w.tx.subscribe();
            return (w, rx);
        }
        let (tx, rx) = broadcast::channel(16);
        let stop = CancellationToken::new();
        tokio::spawn(watch(
            acct.client.clone(),
            acct.email.clone(),
            tx.clone(),
            stop.clone(),
        ));
        let w = Arc::new(Watcher { tx, stop });
        all.insert(key, Arc::downgrade(&w));
        (w, rx)
    }

    /// Number of event sources open (for the status resource).
    pub(super) fn open(&self) -> usize {
        self.watchers
            .lock()
            .unwrap()
            .values()
            .filter(|w| w.strong_count() > 0)
            .count()
    }
}

/// Keeps an event source open until stopped, signalling every change and every (re)connection.
async fn watch(
    client: Arc<Client>,
    email: String,
    tx: broadcast::Sender<()>,
    stop: CancellationToken,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        let started = Instant::now();
        let r = tokio::select! {
            _ = stop.cancelled() => return,
            r = stream(&client, &tx) => r,
        };
        match r {
            Ok(false) => {
                tracing::info!(account = %email, "the mail server has no event source: checking every {}s", POLL.as_secs());
                loop {
                    tokio::select! {
                        _ = stop.cancelled() => return,
                        _ = tokio::time::sleep(POLL) => { let _ = tx.send(()); }
                    }
                }
            }
            Ok(true) => tracing::debug!(account = %email, "event source closed by the server"),
            Err(e) => tracing::warn!(account = %email, "event source: {e:#}"),
        }
        if started.elapsed() > 2 * MAX_BACKOFF {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Reads one event-source connection. Ok(false): the server has none; Ok(true): it ended.
async fn stream(client: &Client, tx: &broadcast::Sender<()>) -> anyhow::Result<bool> {
    let Some(resp) = client.event_source(TYPES, PING_SECS).await? else {
        return Ok(false);
    };
    tracing::debug!("event source open");
    // Whatever changed while there was no connection is found by the check this starts.
    let _ = tx.send(());
    let mut body = resp.bytes_stream();
    let mut sse = Sse::default();
    let mut idle = idle_limit(PING_SECS);
    loop {
        let chunk = match tokio::time::timeout(idle, body.next()).await {
            Err(_) => anyhow::bail!("no ping for {}s", idle.as_secs()),
            Ok(None) => return Ok(true),
            Ok(Some(c)) => c?,
        };
        for ev in sse.feed(&chunk)? {
            match ev.event.as_str() {
                "state" => {
                    let _ = tx.send(());
                }
                "ping" => {
                    if let Some(i) = serde_json::from_str::<Value>(&ev.data)
                        .ok()
                        .and_then(|v| v["interval"].as_u64())
                    {
                        idle = idle_limit(i);
                    }
                }
                _ => {}
            }
        }
    }
}

fn idle_limit(ping_secs: u64) -> Duration {
    Duration::from_secs(ping_secs.clamp(1, 3600) * 2 + 15)
}

/// A server-sent event.
#[derive(Debug, PartialEq)]
struct Event {
    event: String,
    data: String,
}

/// An incremental text/event-stream parser.
#[derive(Default)]
struct Sse {
    buf: Vec<u8>,
    event: String,
    data: String,
}

impl Sse {
    fn feed(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<Event>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(i) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !self.data.is_empty() || !self.event.is_empty() {
                    let mut data = std::mem::take(&mut self.data);
                    if data.ends_with('\n') {
                        data.pop();
                    }
                    let event = match std::mem::take(&mut self.event) {
                        e if e.is_empty() => "message".to_string(),
                        e => e,
                    };
                    out.push(Event { event, data });
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => self.event = value.to_string(),
                "data" => {
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                _ => {}
            }
            if self.data.len() > MAX_LINE {
                anyhow::bail!("event source sent an event over {MAX_LINE} bytes");
            }
        }
        if self.buf.len() > MAX_LINE {
            anyhow::bail!("event source sent a line over {MAX_LINE} bytes");
        }
        Ok(out)
    }
}

/// The subscriptions of one MCP session (resources/subscribe), ended with it.
#[derive(Default)]
pub(super) struct Subscriptions {
    pub(super) by_uri: Mutex<HashMap<String, CancellationToken>>,
}

impl Drop for Subscriptions {
    fn drop(&mut self) {
        for t in self.by_uri.get_mut().unwrap().values() {
            t.cancel();
        }
    }
}

impl MailServer {
    /// The account a subscription is about.
    pub(super) async fn target_account(&self, user: &UserCtx, t: &Target) -> Result<Account, Stop> {
        let accts = self.inner.backend.accounts(user).await?;
        if let Some(name) = &t.account {
            return accts
                .into_iter()
                .find(|a| a.email.eq_ignore_ascii_case(name))
                .ok_or_else(|| Stop::msg(format!("unknown account {name:?}")));
        }
        if accts.len() == 1 {
            return Ok(accts.into_iter().next().unwrap());
        }
        if let Some(a) = accts.iter().find(|a| a.is_default) {
            return Ok(a.clone());
        }
        Err(Stop::msg(if accts.is_empty() {
            "no mail account is connected"
        } else {
            "several accounts are connected: add ?account=<email address> to the resource URI"
        }))
    }

    /// The resource's content: whether whats_new has anything for the checkpoint.
    pub(super) async fn changes_resource(
        &self,
        user: &UserCtx,
        t: &Target,
    ) -> Result<String, Stop> {
        let acct = self.target_account(user, t).await?;
        let news = self
            .peek_news(&user.user_id, &acct, &t.checkpoint, t.include.clone())
            .await?;
        let n = news.items.len();
        let v = json!({
            "account": acct.email,
            "checkpoint": t.checkpoint,
            "new_items": n,
            "next_step": if n > 0 {
                "Call whats_new with this checkpoint to see what is new."
            } else {
                "Nothing new. Subscribe to this resource to be told when there is."
            },
        });
        Ok(serde_json::to_string(&v).map_err(anyhow::Error::from)?)
    }

    /// Runs one subscription until stopped or `notify` fails: notifies whenever the checkpoint's
    /// news holds an item not announced before, first at once if there is one.
    pub(super) async fn follow<F, Fut>(
        self,
        user: UserCtx,
        acct: Account,
        t: Target,
        stop: CancellationToken,
        notify: F,
    ) where
        F: Fn() -> Fut,
        Fut: Future<Output = bool>,
    {
        let backend = self.inner.backend.clone();
        let withdrawn = super::withdrawn(&*backend, &user);
        tokio::pin!(withdrawn);
        let (_watcher, mut rx) = self.inner.push.watch(&user.user_id, &acct);
        tracing::debug!(uri = %t.uri, account = %acct.email, "subscription started");
        let mut announced: BTreeSet<String> = BTreeSet::new();
        let mut last: Option<Instant> = None;
        loop {
            let check = self.peek_news(&user.user_id, &acct, &t.checkpoint, t.include.clone());
            let news = tokio::select! {
                _ = stop.cancelled() => break,
                _ = &mut withdrawn => break,
                n = check => n,
            };
            match news {
                Ok(n) => {
                    if !n.items.is_subset(&announced) {
                        // The permission may have been withdrawn since the last check.
                        if !super::still_allowed(&*backend, &user).await {
                            break;
                        }
                        tracing::debug!(uri = %t.uri, items = n.items.len(), "notifying");
                        if !notify().await {
                            break;
                        }
                        last = Some(Instant::now());
                    }
                    announced = n.items;
                }
                Err(e) => tracing::warn!(uri = %t.uri, "checking for news: {}", e.text()),
            }
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = &mut withdrawn => break,
                r = rx.recv() => if matches!(r, Err(broadcast::error::RecvError::Closed)) { break },
            }
            // Let a burst of changes settle, and keep notifications apart.
            let wait = last.map_or(DEBOUNCE, |l| {
                DEBOUNCE.max(MIN_GAP.saturating_sub(l.elapsed()))
            });
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(wait) => {}
            }
            while !matches!(
                rx.try_recv(),
                Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
            ) {}
        }
        tracing::debug!(uri = %t.uri, "subscription ended");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        let t = Target::parse("jmap-mcp://changes/inbox-agent").unwrap();
        assert_eq!(t.checkpoint, "inbox-agent");
        assert_eq!(t.account, None);
        assert_eq!(t.include, None);
        let t =
            Target::parse("jmap-mcp://changes/x?account=a%40b.test&include=mail,calendar").unwrap();
        assert_eq!(t.account.as_deref(), Some("a@b.test"));
        assert_eq!(t.include, Some(vec![Kind::Mail, Kind::Calendar]));
        assert_eq!(
            Target::parse("jmap-mcp://changes/").unwrap().checkpoint,
            "default"
        );
        assert!(Target::parse("jmap-mcp://status").is_err());
        assert!(Target::parse("jmap-mcp://changes/a b").is_err());
        assert!(Target::parse("jmap-mcp://changes/x?folder=1").is_err());
        assert!(Target::parse("jmap-mcp://changes/x?include=tasks").is_err());
    }

    #[test]
    fn server_sent_events() {
        let mut p = Sse::default();
        assert!(
            p.feed(b"event: ping\r\ndata: {\"interval\": 30}\r")
                .unwrap()
                .is_empty()
        );
        let evs = p
            .feed(b"\n\r\n: comment\nevent: state\ndata: {\"a\":\ndata: 1}\n\ndata: x\n\n")
            .unwrap();
        assert_eq!(
            evs,
            vec![
                Event {
                    event: "ping".into(),
                    data: "{\"interval\": 30}".into()
                },
                Event {
                    event: "state".into(),
                    data: "{\"a\":\n1}".into()
                },
                Event {
                    event: "message".into(),
                    data: "x".into()
                },
            ]
        );
        assert!(p.feed(&vec![b'a'; MAX_LINE + 1]).is_err());
    }
}
