//! "What's new since last time" for agents run on a schedule.
//!
//! The server keeps, per user, mail account and checkpoint name, where the last check left off:
//! the JMAP states of emails, calendar events and contacts (or, for a checkpoint that follows one
//! mailbox, the emails of it already reported). `whats_new` reports what changed since then and
//! leaves the result pending; `mark_handled` moves the checkpoint past it. Until then the same
//! items come back, so an agent that stops half-way loses nothing (at-least-once delivery).

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use chrono::{DateTime, Utc};
use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Account, MailServer, Stop, UNTRUSTED, UNTRUSTED_CAL,
    accounts::MailContext,
    calendar::{CalContext, event_view},
    contacts::{ContactsContext, card_view},
    dialog::Dialog,
    json,
    read::{find_mailbox, mailbox_paths},
    tool,
};
use crate::{
    jmap::{self, Client, JmapError, Request, types::*},
    mailview,
    store::Store,
};

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;
/// First checks report mail received this long ago, unless told otherwise.
const FIRST_CHECK_HOURS: i64 = 24;
/// When the server can no longer list changes since a state, mail received this much before
/// the last check is reported again, to be safe.
const FALLBACK_MARGIN_SECS: i64 = 600;
const CHANGES_PAGE: u64 = 500;
const MAX_CHANGE_PAGES: usize = 40;
const QUERY_PAGE: u64 = 1000;
const MAX_MAILBOX_IDS: u64 = 50_000;
/// Mailboxes whose emails are not news: the user's own or discarded mail.
const QUIET_ROLES: &[&str] = &["sent", "drafts", "trash", "junk"];

pub fn tools() -> Vec<Tool> {
    vec![
        tool::<WhatsNewInput>(
            "whats_new",
            format!(
                "List what is new since the last check: emails that arrived and, with include, calendar events and contacts that were \
added, changed or removed. Made for agents run on a schedule: the server remembers where each named checkpoint left off, so nothing \
needs to be remembered between runs. The first check of a checkpoint reports mail received in the last {FIRST_CHECK_HOURS} hours (or since \
first_check_since), and calendar and contact changes from then on. Mail in Sent, Drafts, Trash and Junk is left out. With mailbox, only \
emails that arrive in or are moved into that mailbox are reported (for example a folder a filter sorts bookings into). Emails with a \
calendar or contact attachment are marked importable: use import_from_email. When the items are dealt with, call mark_handled with \
the returned token; until then they are reported again. Changes this assistant made itself also appear.{UNTRUSTED}{UNTRUSTED_CAL}"
            ),
            ToolAnnotations::with_title("What's new")
                .read_only(true)
                .open_world(true),
        ),
        tool::<MarkHandledInput>(
            "mark_handled",
            "Confirm that the items of a whats_new result have been dealt with, so that the checkpoint moves past them. Pass the token and \
checkpoint of that result. Only the latest whats_new result of a checkpoint can be marked handled."
                .into(),
            ToolAnnotations::with_title("Mark handled")
                .read_only(false)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
    ]
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WhatsNewInput {
    /// Account email address; defaults to the default account.
    #[serde(default)]
    pub account: Option<String>,
    /// Checkpoint name, for example the name of the automation: each checkpoint keeps its own
    /// place. Letters, digits, '-', '_' and '.'; default "default".
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// What to report: any of "mail" (default), "calendar", "contacts".
    #[serde(default)]
    pub include: Option<Vec<String>>,
    /// Only report emails that arrive in or are moved into this mailbox (id, role, path or name).
    /// Fixed when the checkpoint is first used.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// For the first check of a checkpoint: report mail received since this date or time
    /// (YYYY-MM-DD, or RFC 3339). Default: the last 24 hours.
    #[serde(default)]
    pub first_check_since: Option<String>,
    /// Maximum items per kind (default 25, at most 100). More are reported after mark_handled.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkHandledInput {
    /// Account email address; defaults to the default account.
    #[serde(default)]
    pub account: Option<String>,
    /// Checkpoint name given to whats_new (default "default").
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// The token of the whats_new result.
    pub token: String,
}

/// Where checkpoints are kept: the database when there is one, otherwise memory.
pub struct Checkpoints {
    db: Option<Arc<Store>>,
    mem: Mutex<HashMap<(String, String, String), String>>,
    /// Serializes read-modify-write of other per-account state kept beside the checkpoints.
    pub(super) state_lock: tokio::sync::Mutex<()>,
}

impl Checkpoints {
    pub fn new(db: Option<Arc<Store>>) -> Self {
        Self {
            db,
            mem: Mutex::new(HashMap::new()),
            state_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn persistent(&self) -> bool {
        self.db.is_some()
    }

    async fn load(
        &self,
        user: &str,
        account: &str,
        name: &str,
    ) -> anyhow::Result<Option<Checkpoint>> {
        Ok(match self.load_raw(user, account, name).await? {
            Some(d) => Some(serde_json::from_str(&d)?),
            None => None,
        })
    }

    /// Saved JSON under a name. Checkpoint names cannot start with '#': those names hold other
    /// per-account state, such as the moves filter suggestions learn from.
    pub(super) async fn load_raw(
        &self,
        user: &str,
        account: &str,
        name: &str,
    ) -> anyhow::Result<Option<String>> {
        Ok(match &self.db {
            Some(db) => db.checkpoint(user, account, name).await?,
            None => self
                .mem
                .lock()
                .unwrap()
                .get(&key(user, account, name))
                .cloned(),
        })
    }

    async fn save(
        &self,
        user: &str,
        account: &str,
        name: &str,
        cp: &Checkpoint,
    ) -> anyhow::Result<()> {
        self.save_raw(user, account, name, serde_json::to_string(cp)?)
            .await
    }

    pub(super) async fn save_raw(
        &self,
        user: &str,
        account: &str,
        name: &str,
        data: String,
    ) -> anyhow::Result<()> {
        match &self.db {
            Some(db) => db.save_checkpoint(user, account, name, &data).await,
            None => {
                self.mem
                    .lock()
                    .unwrap()
                    .insert(key(user, account, name), data);
                Ok(())
            }
        }
    }
}

fn key(user: &str, account: &str, name: &str) -> (String, String, String) {
    (
        user.to_owned(),
        account.trim().to_lowercase(),
        name.to_owned(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Kind {
    Mail,
    Calendar,
    Contacts,
}

/// The kinds named by an include list; mail when it is empty.
pub(super) fn parse_kinds<S: AsRef<str>>(include: &[S]) -> Result<Vec<Kind>, Stop> {
    let mut kinds = Vec::new();
    for k in include {
        let k = Kind::parse(k.as_ref())?;
        if !kinds.contains(&k) {
            kinds.push(k);
        }
    }
    if kinds.is_empty() {
        kinds.push(Kind::Mail);
    }
    Ok(kinds)
}

/// One whats_new check.
struct Check<'a> {
    name: &'a str,
    /// None: what the checkpoint was last used with.
    kinds: Option<Vec<Kind>>,
    mailbox: Option<&'a str>,
    first_check_since: Option<&'a str>,
    limit: usize,
    /// Report without saving anything.
    peek: bool,
}

/// The result of a check, and the items it reports ("Kind:id"), for telling whether there is
/// anything not reported before.
pub(super) struct News {
    pub result: Value,
    pub items: BTreeSet<String>,
}

impl Kind {
    fn parse(s: &str) -> Result<Self, Stop> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mail" | "email" | "emails" => Ok(Self::Mail),
            "calendar" | "calendars" | "events" => Ok(Self::Calendar),
            "contacts" | "contact" => Ok(Self::Contacts),
            other => Err(Stop::msg(format!(
                "unknown include {other:?}: use \"mail\", \"calendar\" or \"contacts\""
            ))),
        }
    }

    fn jmap_type(self) -> &'static str {
        match self {
            Self::Mail => "Email",
            Self::Calendar => "CalendarEvent",
            Self::Contacts => "ContactCard",
        }
    }
}

/// The saved place of one checkpoint.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Checkpoint {
    /// First checks report mail received since this time (Unix seconds).
    since: i64,
    /// Time of the last check whose items were all handled (0: none yet).
    #[serde(default)]
    checked_at: i64,
    /// The mailbox followed, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mailbox: Option<String>,
    /// Mailbox checkpoints: emails of the mailbox already reported and handled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    seen: Vec<String>,
    #[serde(default)]
    mail: Track,
    #[serde(default)]
    calendar: Track,
    #[serde(default)]
    contacts: Track,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
    /// What the last whats_new call included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    kinds: Vec<Kind>,
}

/// Where one kind of object left off.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Track {
    /// The JMAP state all changes up to which were handled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    /// Objects changed after that state that were reported and handled already.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    handled: Vec<String>,
}

/// A whats_new result waiting for mark_handled.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Pending {
    token: String,
    at: i64,
    kinds: Vec<PendingKind>,
    /// Mailbox checkpoints: the new value of `seen`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seen: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingKind {
    kind: Kind,
    /// The state to move to once everything up to it is handled.
    state: Option<String>,
    /// The objects reported.
    ids: Vec<String>,
    /// Whether every change up to `state` was reported.
    complete: bool,
}

impl Checkpoint {
    /// What the checkpoint follows; older checkpoints did not record it.
    fn kinds(&self) -> Vec<Kind> {
        if !self.kinds.is_empty() {
            return self.kinds.clone();
        }
        let mut k = vec![Kind::Mail];
        if self.calendar.state.is_some() {
            k.push(Kind::Calendar);
        }
        if self.contacts.state.is_some() {
            k.push(Kind::Contacts);
        }
        k
    }

    fn track(&mut self, k: Kind) -> &mut Track {
        match k {
            Kind::Mail => &mut self.mail,
            Kind::Calendar => &mut self.calendar,
            Kind::Contacts => &mut self.contacts,
        }
    }

    /// Moves past a pending result.
    fn apply(&mut self, p: Pending) {
        if p.kinds.iter().all(|k| k.complete) {
            self.checked_at = p.at;
        }
        for pk in p.kinds {
            let t = self.track(pk.kind);
            if pk.complete {
                t.state = pk.state;
                t.handled.clear();
            } else {
                for id in pk.ids {
                    if !t.handled.contains(&id) {
                        t.handled.push(id);
                    }
                }
            }
        }
        if let Some(seen) = p.seen {
            self.seen = seen;
        }
        self.pending = None;
    }
}

pub(super) fn checkpoint_name(n: Option<&str>) -> Result<String, Stop> {
    let n = n
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("default");
    if n.len() > 64
        || !n
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(Stop::msg(
            "invalid checkpoint name: use up to 64 letters, digits, '-', '_' or '.'",
        ));
    }
    Ok(n.to_string())
}

fn iso(t: i64) -> String {
    DateTime::<Utc>::from_timestamp(t, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn parse_since(s: &str) -> Result<i64, Stop> {
    let s = s.trim();
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.timestamp());
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Ok(d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp());
    }
    Err(Stop::msg(format!(
        "invalid first_check_since {s:?}: use YYYY-MM-DD or an RFC 3339 time"
    )))
}

fn is_state_error(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<JmapError>(),
        Some(JmapError::Method { kind, .. }) if kind == "cannotCalculateChanges" || kind == "invalidArguments"
    )
}

/// Changes of one object type since a state.
struct Changes {
    created: Vec<String>,
    updated: Vec<String>,
    destroyed: Vec<String>,
    state: String,
}

/// Lists changes since `since`, or None if the server can no longer tell (the state is too
/// old or unknown).
async fn changes(
    c: &Client,
    account: &str,
    ty: &str,
    since: &str,
) -> anyhow::Result<Option<Changes>> {
    let mut out = Changes {
        created: vec![],
        updated: vec![],
        destroyed: vec![],
        state: since.to_string(),
    };
    for _ in 0..MAX_CHANGE_PAGES {
        let mut r = Request::new();
        let id = r.invoke(
            &format!("{ty}/changes"),
            json!({"accountId": account, "sinceState": out.state, "maxChanges": CHANGES_PAGE}),
        );
        let resp = match c.call(r).await?.get::<Value>(&id) {
            Ok(v) => v,
            Err(e) if is_state_error(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        let ids = |k: &str| -> Vec<String> {
            resp[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        };
        out.created.extend(ids("created"));
        out.updated.extend(ids("updated"));
        out.destroyed.extend(ids("destroyed"));
        out.state = resp["newState"].as_str().unwrap_or(&out.state).to_string();
        if !resp["hasMoreChanges"].as_bool().unwrap_or(false) {
            // An object created then changed is new; one created then destroyed never existed.
            let destroyed: HashSet<&String> = out.destroyed.iter().collect();
            let created: HashSet<String> = out.created.iter().cloned().collect();
            out.updated
                .retain(|i| !created.contains(i) && !destroyed.contains(i));
            out.created.retain(|i| !destroyed.contains(i));
            out.destroyed.retain(|i| !created.contains(i));
            dedup(&mut out.created);
            dedup(&mut out.updated);
            dedup(&mut out.destroyed);
            return Ok(Some(out));
        }
    }
    Ok(None)
}

fn dedup(v: &mut Vec<String>) {
    let mut seen = HashSet::new();
    v.retain(|i| seen.insert(i.clone()));
}

/// The current state of an object type.
async fn current_state(c: &Client, account: &str, ty: &str) -> anyhow::Result<String> {
    let mut r = Request::new();
    let id = r.invoke(
        &format!("{ty}/get"),
        json!({"accountId": account, "ids": []}),
    );
    let resp = c.call(r).await?.get::<Value>(&id)?;
    Ok(resp["state"].as_str().unwrap_or_default().to_string())
}

/// Email ids matching a filter, oldest first.
async fn query_emails(m: &MailContext, filter: Value, max: u64) -> anyhow::Result<Vec<String>> {
    let mut ids = Vec::new();
    loop {
        let mut r = Request::new();
        let q = r.invoke(
            "Email/query",
            json!({"accountId": m.id, "filter": filter, "sort": [{"property": "receivedAt", "isAscending": true}],
                   "position": ids.len(), "limit": QUERY_PAGE}),
        );
        let resp: QueryResponse = m.c().call(r).await?.get(&q)?;
        let n = resp.ids.len() as u64;
        ids.extend(resp.ids);
        if n < QUERY_PAGE || ids.len() as u64 >= max {
            return Ok(ids);
        }
    }
}

/// What one check found for one kind.
struct Found {
    items: Vec<Value>,
    removed: Vec<String>,
    more: usize,
    pending: PendingKind,
}

impl Found {
    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.removed.is_empty()
    }
}

/// Email summaries for the result, oldest first, without drafts and quiet mailboxes.
/// Returns the reportable summaries and the ids of the emails left out.
async fn email_items(
    m: &MailContext,
    ids: &[String],
    paths: &HashMap<String, String>,
    quiet: &HashSet<String>,
) -> anyhow::Result<(Vec<(String, Value)>, Vec<String>)> {
    let mut found: Vec<(Option<DateTime<Utc>>, String, Value)> = Vec::new();
    for chunk in ids.chunks(200) {
        let mut props: Vec<&str> = mailview::SUMMARY_PROPERTIES.to_vec();
        props.push("bodyStructure");
        let mut r = Request::new();
        let g = r.invoke(
            "Email/get",
            json!({"accountId": m.id, "ids": chunk, "properties": props,
                   "bodyProperties": ["partId", "blobId", "name", "type", "subParts"]}),
        );
        let resp = m.c().call(r).await?.get::<GetResponse<Value>>(&g)?;
        for v in resp.list {
            let e: Email = serde_json::from_value(v.clone())?;
            found.push((e.received_at, e.id.clone(), {
                let mut s = serde_json::to_value(mailview::summarize(&e, paths))?;
                let mut kinds = Vec::new();
                super::import::importable(&v["bodyStructure"], &mut kinds);
                if !kinds.is_empty() {
                    s["importable"] = kinds.into();
                }
                let draft = e.keywords.get("$draft").copied().unwrap_or(false);
                let all_quiet = !e.mailbox_ids.is_empty()
                    && e.mailbox_ids
                        .iter()
                        .filter(|(_, on)| **on)
                        .all(|(id, _)| quiet.contains(id));
                if draft || all_quiet {
                    s = Value::Null;
                }
                s
            }));
        }
    }
    found.sort_by_key(|a| a.0);
    let mut keep = Vec::new();
    let mut skipped = Vec::new();
    for (_, id, s) in found {
        if s.is_null() {
            skipped.push(id);
        } else {
            keep.push((id, s));
        }
    }
    Ok((keep, skipped))
}

impl MailServer {
    pub(super) async fn whats_new(
        &self,
        d: &mut Dialog<'_>,
        input: WhatsNewInput,
    ) -> Result<CallToolResult, Stop> {
        let name = checkpoint_name(input.checkpoint.as_deref())?;
        let kinds = parse_kinds(input.include.as_deref().unwrap_or_default())?;
        let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        let acct = self.account(d, input.account.as_deref()).await?;
        let user = d.user.user_id.clone();
        let mailbox_ref = input
            .mailbox
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let check = Check {
            name: &name,
            kinds: Some(kinds),
            mailbox: mailbox_ref,
            first_check_since: input.first_check_since.as_deref(),
            limit,
            peek: false,
        };
        let news = self.news(&user, &acct, check).await?;
        json(&news.result)
    }

    /// What whats_new reports for a checkpoint now, without changing the checkpoint.
    pub(super) async fn peek_news(
        &self,
        user: &str,
        acct: &Account,
        name: &str,
        kinds: Option<Vec<Kind>>,
    ) -> Result<News, Stop> {
        let check = Check {
            name,
            kinds,
            mailbox: None,
            first_check_since: None,
            limit: MAX_LIMIT,
            peek: true,
        };
        self.news(user, acct, check).await
    }

    async fn news(&self, user: &str, acct: &Account, check: Check<'_>) -> Result<News, Stop> {
        let Check {
            name,
            kinds,
            mut mailbox,
            first_check_since,
            limit,
            peek,
        } = check;
        let name = name.to_string();
        let user = user.to_string();
        let store = &self.inner.checkpoints;
        let now = Utc::now().timestamp();
        let existing = store.load(&user, &acct.email, &name).await?;
        // A peek follows the checkpoint as whats_new last used it.
        let kinds = match kinds {
            Some(k) => k,
            None => existing
                .as_ref()
                .map_or_else(|| vec![Kind::Mail], Checkpoint::kinds),
        };
        let stored_mailbox = existing.as_ref().and_then(|c| c.mailbox.clone());
        if peek {
            mailbox = stored_mailbox.as_deref();
        }
        let mailbox_ref = mailbox;
        if mailbox_ref.is_some() && !kinds.contains(&Kind::Mail) {
            return Err(Stop::msg("mailbox applies to mail: include \"mail\""));
        }
        let mail_ctx = if kinds.contains(&Kind::Mail) || mailbox_ref.is_some() {
            let id = acct.client.mail_account().await?;
            Some(MailContext {
                acct: acct.clone(),
                id,
            })
        } else {
            None
        };
        let (mailboxes, mailbox_id) = match &mail_ctx {
            Some(m) => {
                let list = m.mailboxes().await?;
                let id = match mailbox_ref {
                    Some(r) => Some(find_mailbox(&list, r)?.id.clone()),
                    None => None,
                };
                (list, id)
            }
            None => (vec![], None),
        };

        let first = existing.is_none();
        let mut cp = existing.unwrap_or_else(|| Checkpoint {
            since: now - FIRST_CHECK_HOURS * 3600,
            mailbox: mailbox_id.clone(),
            ..Default::default()
        });
        if first && let Some(s) = first_check_since.filter(|s| !s.trim().is_empty()) {
            cp.since = parse_since(s)?;
        }
        if kinds.contains(&Kind::Mail) && cp.mailbox != mailbox_id {
            let paths = mailbox_paths(&mailboxes);
            let follows = match &cp.mailbox {
                Some(id) => format!(
                    "the mailbox {}",
                    paths.get(id).map_or(id.as_str(), String::as_str)
                ),
                None => "all mail".to_string(),
            };
            return Err(Stop::msg(format!(
                "the checkpoint {name:?} follows {follows}: use another checkpoint name for a different mailbox"
            )));
        }

        let mut notes: Vec<String> = Vec::new();
        let mut found: Vec<(Kind, Found)> = Vec::new();
        let mut new_seen = None;
        for &k in &kinds {
            let f = match k {
                Kind::Mail => {
                    let m = mail_ctx.as_ref().expect("mail context");
                    let paths = mailbox_paths(&mailboxes);
                    match &cp.mailbox {
                        Some(mb) => {
                            let (f, seen) = self.mailbox_news(m, &cp, mb, &paths, limit).await?;
                            new_seen = Some(seen);
                            f
                        }
                        None => {
                            let quiet: HashSet<String> = mailboxes
                                .iter()
                                .filter(|mb| {
                                    mb.role.as_deref().is_some_and(|r| {
                                        QUIET_ROLES.contains(&r.to_ascii_lowercase().as_str())
                                    })
                                })
                                .map(|mb| mb.id.clone())
                                .collect();
                            self.mail_news(m, &cp, &paths, &quiet, limit, &mut notes)
                                .await?
                        }
                    }
                }
                Kind::Calendar => {
                    if !acct.client.has_capability(jmap::CAP_CALENDARS).await {
                        return Err(Stop::msg(format!(
                            "the account {} has no calendar",
                            acct.email
                        )));
                    }
                    let id = acct.client.primary_account(jmap::CAP_CALENDARS).await?;
                    let cal = CalContext::primary(acct.clone(), id);
                    self.object_news(
                        Kind::Calendar,
                        &cal.acct.client,
                        &cal.id,
                        &cp.calendar,
                        limit,
                        &mut notes,
                        async |ids| {
                            let names: HashMap<String, String> = cal
                                .calendars()
                                .await?
                                .into_iter()
                                .map(|c| (c.id, c.name))
                                .collect();
                            Ok(cal
                                .events(ids)
                                .await?
                                .iter()
                                .map(|e| {
                                    (
                                        e["id"].as_str().unwrap_or_default().to_string(),
                                        event_view(e, &names, false),
                                    )
                                })
                                .collect())
                        },
                    )
                    .await?
                }
                Kind::Contacts => {
                    if !acct.client.has_capability(jmap::CAP_CONTACTS).await {
                        return Err(Stop::msg(format!(
                            "the account {} has no contacts",
                            acct.email
                        )));
                    }
                    let id = acct.client.primary_account(jmap::CAP_CONTACTS).await?;
                    let cc = ContactsContext::primary(acct.clone(), id);
                    self.object_news(
                        Kind::Contacts,
                        &cc.acct.client,
                        &cc.id,
                        &cp.contacts,
                        limit,
                        &mut notes,
                        async |ids| {
                            let names: HashMap<String, String> = cc
                                .books()
                                .await?
                                .into_iter()
                                .map(|b| (b.id, b.name))
                                .collect();
                            Ok(cc
                                .cards(ids)
                                .await?
                                .iter()
                                .map(|c| {
                                    (
                                        c["id"].as_str().unwrap_or_default().to_string(),
                                        card_view(c, &names, false),
                                    )
                                })
                                .collect())
                        },
                    )
                    .await?
                }
            };
            found.push((k, f));
        }

        let since = if cp.checked_at > 0 {
            cp.checked_at
        } else {
            cp.since
        };
        let mut res = json!({"account": acct.email, "checkpoint": name, "since": iso(since)});
        if first {
            res["first_check"] = true.into();
        }
        if !store.persistent() {
            notes.push("checkpoints are kept in memory only (the server has no data directory): they are lost when it restarts".into());
        }
        let pending = Pending {
            token: format!("{:032x}", rand::random::<u128>()),
            at: now,
            kinds: found.iter().map(|(_, f)| f.pending.clone()).collect(),
            seen: new_seen,
        };
        let nothing = found.iter().all(|(_, f)| f.is_empty());
        let mut items = BTreeSet::new();
        for (k, f) in &found {
            for id in f.pending.ids.iter().chain(&f.removed) {
                items.insert(format!("{k:?}:{id}"));
            }
            if f.more > 0 {
                items.insert(format!("{k:?}+{}", f.more));
            }
        }
        if peek {
            return Ok(News { result: res, items });
        }
        cp.kinds = kinds;
        let mut more = false;
        for (k, f) in found {
            let (items, removed, more_key) = match k {
                Kind::Mail => ("emails", "removed_emails", "more_emails"),
                Kind::Calendar => ("events", "removed_events", "more_events"),
                Kind::Contacts => ("contacts", "removed_contacts", "more_contacts"),
            };
            res[items] = f.items.into();
            if !f.removed.is_empty() {
                res[removed] = f.removed.into();
            }
            if f.more > 0 {
                res[more_key] = f.more.into();
                more = true;
            }
        }
        if nothing {
            // Nothing to deal with: move on at once.
            cp.apply(pending);
            res["nothing_new"] = true.into();
        } else {
            res["token"] = pending.token.clone().into();
            res["next_step"] = if more {
                "Deal with these items, then call mark_handled with this checkpoint and token, then call whats_new again: more items are waiting."
            } else {
                "Deal with these items, then call mark_handled with this checkpoint and token. Until then they are reported again."
            }
            .into();
            cp.pending = Some(pending);
        }
        if let Some(m) = &mail_ctx
            && let Some(h) = self.filter_hint(&user, m).await
        {
            res["filter_suggestions"] = h;
            notes.push("Mail is often filed by hand: suggest_filters proposes Sieve rules for it; ask the user before installing one.".into());
        }
        if !notes.is_empty() {
            res["notes"] = notes.into();
        }
        store.save(&user, &acct.email, &name, &cp).await?;
        Ok(News { result: res, items })
    }

    /// New mail anywhere (except quiet mailboxes), from JMAP email changes.
    async fn mail_news(
        &self,
        m: &MailContext,
        cp: &Checkpoint,
        paths: &HashMap<String, String>,
        quiet: &HashSet<String>,
        limit: usize,
        notes: &mut Vec<String>,
    ) -> anyhow::Result<Found> {
        let mut candidates = None;
        let mut state = None;
        if let Some(s) = &cp.mail.state {
            match changes(m.c(), &m.id, "Email", s).await? {
                Some(ch) => {
                    candidates = Some(ch.created);
                    state = Some(ch.state);
                }
                None => notes.push(
                    "the mail server could no longer list changes since the last check: mail received since shortly before it is reported, some of it possibly again".into(),
                ),
            }
        }
        let candidates = match candidates {
            Some(c) => c,
            None => {
                // First check, or the state is no longer usable: take the state, then query by date
                // (an email arriving in between is reported twice rather than never).
                state = Some(current_state(m.c(), &m.id, "Email").await?);
                let since = if cp.mail.state.is_some() && cp.checked_at > 0 {
                    cp.checked_at - FALLBACK_MARGIN_SECS
                } else {
                    cp.since
                };
                query_emails(m, json!({"after": iso(since)}), 5000).await?
            }
        };
        let handled: HashSet<&String> = cp.mail.handled.iter().collect();
        let ids: Vec<String> = candidates
            .into_iter()
            .filter(|i| !handled.contains(i))
            .collect();
        let (items, _) = email_items(m, &ids, paths, quiet).await?;
        Ok(page(Kind::Mail, items, vec![], state, limit))
    }

    /// Emails that arrived in, or were moved into, a mailbox since they were last reported.
    async fn mailbox_news(
        &self,
        m: &MailContext,
        cp: &Checkpoint,
        mailbox: &str,
        paths: &HashMap<String, String>,
        limit: usize,
    ) -> anyhow::Result<(Found, Vec<String>)> {
        let current = query_emails(m, json!({"inMailbox": mailbox}), MAX_MAILBOX_IDS).await?;
        let seen: HashSet<String> = if cp.checked_at == 0 {
            // First check: what arrived before `since` counts as seen.
            let recent: HashSet<String> = query_emails(
                m,
                json!({"inMailbox": mailbox, "after": iso(cp.since)}),
                MAX_MAILBOX_IDS,
            )
            .await?
            .into_iter()
            .collect();
            current
                .iter()
                .filter(|i| !recent.contains(*i))
                .cloned()
                .collect()
        } else {
            cp.seen.iter().cloned().collect()
        };
        let new: Vec<String> = current
            .iter()
            .filter(|i| !seen.contains(*i))
            .cloned()
            .collect();
        let (items, skipped) = email_items(m, &new, paths, &HashSet::new()).await?;
        let f = page(Kind::Mail, items, vec![], None, limit);
        // Once handled: what is still in the mailbox and was seen, plus what was reported or left out.
        let mut next: Vec<String> = current
            .iter()
            .filter(|i| seen.contains(*i))
            .cloned()
            .collect();
        next.extend(f.pending.ids.iter().cloned());
        next.extend(skipped);
        dedup(&mut next);
        let mut f = f;
        // A mailbox checkpoint keeps no state: each check compares with what was seen.
        f.pending.complete = true;
        Ok((f, next))
    }

    /// Created, changed and removed calendar events or contacts, from JMAP changes.
    #[allow(clippy::too_many_arguments)]
    async fn object_news<F>(
        &self,
        kind: Kind,
        c: &Client,
        account: &str,
        track: &Track,
        limit: usize,
        notes: &mut Vec<String>,
        views: F,
    ) -> anyhow::Result<Found>
    where
        F: AsyncFnOnce(&[String]) -> anyhow::Result<Vec<(String, Value)>>,
    {
        let ty = kind.jmap_type();
        let what = if kind == Kind::Calendar {
            "calendar"
        } else {
            "contact"
        };
        let Some(since) = &track.state else {
            notes.push(format!(
                "first {what} check: {what} changes are reported from now on"
            ));
            let state = current_state(c, account, ty).await?;
            return Ok(page(kind, vec![], vec![], Some(state), limit));
        };
        let Some(ch) = changes(c, account, ty, since).await? else {
            notes.push(format!(
                "the server could no longer list {what} changes since the last check: they are reported from now on"
            ));
            let state = current_state(c, account, ty).await?;
            return Ok(page(kind, vec![], vec![], Some(state), limit));
        };
        let handled: HashSet<&String> = track.handled.iter().collect();
        let mut ids: Vec<String> = ch.created.into_iter().chain(ch.updated).collect();
        ids.retain(|i| !handled.contains(i));
        let removed: Vec<String> = ch
            .destroyed
            .into_iter()
            .filter(|i| !handled.contains(i))
            .collect();
        // Views of at most `limit` objects, in the order of the changes.
        let shown: Vec<String> = ids.iter().take(limit).cloned().collect();
        let mut by_id: HashMap<String, Value> = views(&shown).await?.into_iter().collect();
        let mut items: Vec<(String, Value)> = shown
            .iter()
            .filter_map(|i| by_id.remove(i).map(|v| (i.clone(), v)))
            .collect();
        // Objects changed and then gone since are neither news nor removed.
        let rest = ids.len().saturating_sub(limit);
        let mut f = page(
            kind,
            std::mem::take(&mut items),
            removed,
            Some(ch.state),
            limit,
        );
        f.more += rest;
        f.pending.complete = f.more == 0;
        // Objects that disappeared while listing count as handled.
        for i in shown {
            if !f.pending.ids.contains(&i) {
                f.pending.ids.push(i);
            }
        }
        Ok(f)
    }

    pub(super) async fn mark_handled(
        &self,
        d: &mut Dialog<'_>,
        input: MarkHandledInput,
    ) -> Result<CallToolResult, Stop> {
        let name = checkpoint_name(input.checkpoint.as_deref())?;
        let acct = self.account(d, input.account.as_deref()).await?;
        let user = d.user.user_id.clone();
        let store = &self.inner.checkpoints;
        let mut cp = store
            .load(&user, &acct.email, &name)
            .await?
            .ok_or_else(|| {
                Stop::msg(format!(
                    "there is no checkpoint {name:?} for {}: call whats_new first",
                    acct.email
                ))
            })?;
        let token = input.token.trim();
        let Some(p) = cp.pending.take().filter(|p| p.token == token) else {
            return Err(Stop::msg(
                "this token is not the latest whats_new result of the checkpoint (or it was already marked handled): call whats_new again",
            ));
        };
        let count: usize = p.kinds.iter().map(|k| k.ids.len()).sum();
        cp.apply(p);
        store.save(&user, &acct.email, &name, &cp).await?;
        json(&json!({"account": acct.email, "checkpoint": name, "handled": count}))
    }
}

/// Keeps the first `limit` items and records what a mark_handled covers.
fn page(
    kind: Kind,
    items: Vec<(String, Value)>,
    removed: Vec<String>,
    state: Option<String>,
    limit: usize,
) -> Found {
    let more = items.len().saturating_sub(limit) + removed.len().saturating_sub(limit);
    let mut ids = Vec::new();
    let mut shown = Vec::new();
    for (id, v) in items.into_iter().take(limit) {
        ids.push(id);
        shown.push(v);
    }
    let removed: Vec<String> = removed.into_iter().take(limit).collect();
    ids.extend(removed.iter().cloned());
    Found {
        items: shown,
        removed,
        more,
        pending: PendingKind {
            kind,
            state,
            ids,
            complete: more == 0,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pk(kind: Kind, state: &str, ids: &[&str], complete: bool) -> PendingKind {
        PendingKind {
            kind,
            state: Some(state.into()),
            ids: ids.iter().map(|s| s.to_string()).collect(),
            complete,
        }
    }

    #[test]
    fn apply_moves_on() {
        let mut cp = Checkpoint {
            since: 1,
            mail: Track {
                state: Some("s1".into()),
                handled: vec![],
            },
            ..Default::default()
        };
        // partial: the state stays, the ids are remembered
        cp.apply(Pending {
            token: "t".into(),
            at: 10,
            kinds: vec![pk(Kind::Mail, "s2", &["a", "b"], false)],
            seen: None,
        });
        assert_eq!(cp.mail.state.as_deref(), Some("s1"));
        assert_eq!(cp.mail.handled, ["a", "b"]);
        assert_eq!(cp.checked_at, 0);
        // complete: the state moves and the ids are forgotten
        cp.apply(Pending {
            token: "u".into(),
            at: 20,
            kinds: vec![
                pk(Kind::Mail, "s3", &["c"], true),
                pk(Kind::Calendar, "c1", &[], true),
            ],
            seen: None,
        });
        assert_eq!(cp.mail.state.as_deref(), Some("s3"));
        assert!(cp.mail.handled.is_empty());
        assert_eq!(cp.calendar.state.as_deref(), Some("c1"));
        assert_eq!(cp.checked_at, 20);
        assert!(cp.pending.is_none());
    }

    #[test]
    fn paging() {
        let items: Vec<(String, Value)> = (0..5).map(|i| (format!("e{i}"), json!(i))).collect();
        let f = page(Kind::Mail, items, vec!["gone".into()], Some("s".into()), 3);
        assert_eq!(f.items.len(), 3);
        assert_eq!(f.more, 2);
        assert!(!f.pending.complete);
        assert_eq!(f.pending.ids, ["e0", "e1", "e2", "gone"]);
        let f = page(Kind::Mail, vec![], vec![], Some("s".into()), 3);
        assert!(f.is_empty() && f.pending.complete);
    }

    #[test]
    fn names_and_dates() {
        assert_eq!(checkpoint_name(None).ok().unwrap(), "default");
        assert_eq!(
            checkpoint_name(Some(" bookings-v2 ")).ok().unwrap(),
            "bookings-v2"
        );
        assert!(checkpoint_name(Some("a b")).is_err());
        assert_eq!(parse_since("2026-12-01").ok().unwrap(), 1796083200);
        assert_eq!(
            parse_since("2026-12-01T01:00:00+01:00").ok().unwrap(),
            1796083200
        );
        assert!(parse_since("yesterday").is_err());
        assert_eq!(iso(1796083200), "2026-12-01T00:00:00Z");
    }

    #[tokio::test]
    async fn checkpoint_round_trip() {
        let c = Checkpoints::new(None);
        assert!(c.load("u", "A@x", "n").await.unwrap().is_none());
        let cp = Checkpoint {
            since: 5,
            seen: vec!["x".into()],
            ..Default::default()
        };
        c.save("u", "A@x", "n", &cp).await.unwrap();
        let back = c.load("u", "a@x", "n").await.unwrap().unwrap();
        assert_eq!(back.since, 5);
        assert_eq!(back.seen, ["x"]);
    }
}
