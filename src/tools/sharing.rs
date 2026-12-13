//! A calendar for a household: sharing calendars and address books, invitations and replies,
//! free/busy across people, and notifications of what others changed.
//!
//! People are named by email address. JMAP addresses sharing and availability to principals, and
//! Stalwart refuses directory queries by default, so an address is looked up in this order: the
//! accounts others already share with the user (their account id is their principal id on
//! Stalwart), then a directory query. A principal id is accepted as well.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    Account, MailServer, Stop, UNTRUSTED_CAL,
    calendar::{CalContext, event_view},
    dialog::Dialog,
    json, read_only, tool,
};
use crate::{
    jmap::{self, Request, set_errors},
    jscal,
};

pub fn calendar_tools() -> Vec<Tool> {
    vec![
        tool::<ShareInput>(
            "share_calendar",
            "Share one of the user's calendars with another person (by email address), or change or remove their access: access is free_busy (only when busy), read, write (add and change events) or none (stop sharing). The person sees it in their calendar list. Requires the user's explicit confirmation.".into(),
            ToolAnnotations::with_title("Share calendar").destructive(false).idempotent(true),
        ),
        tool::<RespondInput>(
            "respond_to_invitation",
            format!("Answer an invitation in the calendar (an event someone else organizes that lists the user as a participant): accept, tentative or decline. The reply is sent to the organizer, after the user's explicit confirmation; with notify_organizer=false only the user's own calendar records the answer.{UNTRUSTED_CAL}"),
            ToolAnnotations::with_title("Respond to invitation").destructive(false).idempotent(true).open_world(true),
        ),
        tool::<FreeTimeInput>(
            "find_free_time",
            "Find times when the user and other people (email addresses) are all free, from their calendars' free/busy information: slots of at least duration within the given hours of each day, between after and before (default: the next 7 days). Only busy times are read, never event details.".into(),
            read_only("Find free time"),
        ),
        tool::<NotificationsInput>(
            "calendar_notifications",
            format!("What others did: events they added, changed or removed in calendars the user shares, invitations, and calendars or address books shared with the user. Pass dismiss (ids) to clear notifications once dealt with.{UNTRUSTED_CAL}"),
            ToolAnnotations::with_title("Calendar notifications").destructive(false).open_world(true),
        ),
    ]
}

pub fn contacts_tools() -> Vec<Tool> {
    vec![tool::<ShareBookInput>(
        "share_address_book",
        "Share one of the user's address books with another person (by email address), or change or remove their access: read, write or none (stop sharing). Requires the user's explicit confirmation.".into(),
        ToolAnnotations::with_title("Share address book").destructive(false).idempotent(true),
    )]
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Calendar name or id; default the default calendar
    #[serde(default)]
    pub calendar: Option<String>,
    /// Email address of the person to share with
    pub with: String,
    /// free_busy, read, write, or none to stop sharing
    pub access: String,
    /// Only when the client cannot ask the user itself: set it after the user explicitly approved
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareBookInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Address book name or id; default the default address book
    #[serde(default)]
    pub address_book: Option<String>,
    /// Email address of the person to share with
    pub with: String,
    /// read, write, or none to stop sharing
    pub access: String,
    /// Only when the client cannot ask the user itself: set it after the user explicitly approved
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RespondInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Event id
    pub id: String,
    /// accept, tentative or decline
    pub response: String,
    /// Send the reply to the organizer (default true)
    #[serde(default)]
    pub notify_organizer: Option<bool>,
    /// Only when the client cannot ask the user itself: set it after the user explicitly approved
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FreeTimeInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Email addresses of the other people
    #[serde(default)]
    pub people: Vec<String>,
    /// Include the user's own calendars (default true)
    #[serde(default)]
    pub include_me: Option<bool>,
    /// From (YYYY-MM-DD or YYYY-MM-DDTHH:MM, in time_zone); default now
    #[serde(default)]
    pub after: Option<String>,
    /// Until (exclusive); default 7 days after the start
    #[serde(default)]
    pub before: Option<String>,
    /// Shortest useful slot, ISO 8601 (PT1H, PT30M); default PT1H
    #[serde(default)]
    pub duration: Option<String>,
    /// Hours of the day to consider, HH:MM-HH:MM in time_zone; default 08:00-22:00
    #[serde(default)]
    pub hours: Option<String>,
    /// IANA time zone for after, before, hours and the results; default the calendar's, else UTC
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Maximum number of slots, default 10
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NotificationsInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Notification ids to clear
    #[serde(default)]
    pub dismiss: Vec<String>,
}

/// The user as a calendar participant.
pub struct Me {
    /// Calendar addresses ("mailto:..."), lowercase; the default first.
    pub addresses: Vec<String>,
    pub name: String,
}

impl Me {
    pub fn is_me(&self, address: &str) -> bool {
        let a = address.trim().to_lowercase();
        self.addresses.contains(&a)
    }

    pub fn address(&self) -> &str {
        &self.addresses[0]
    }
}

fn mailto(email: &str) -> String {
    let e = email.trim();
    if e.to_ascii_lowercase().starts_with("mailto:") {
        e.to_lowercase()
    } else {
        format!("mailto:{}", e.to_lowercase())
    }
}

fn bare(address: &str) -> &str {
    address
        .strip_prefix("mailto:")
        .or_else(|| address.strip_prefix("MAILTO:"))
        .unwrap_or(address)
}

impl CalContext {
    /// The user's calendar addresses (ParticipantIdentity), or the account's email address.
    pub async fn me(&self) -> anyhow::Result<Me> {
        let mut r = Request::new();
        let g = r.invoke("ParticipantIdentity/get", json!({"accountId": self.id}));
        let list = match self
            .c()
            .call(r)
            .await
            .and_then(|resp| resp.get::<Value>(&g))
        {
            Ok(v) => v["list"].as_array().cloned().unwrap_or_default(),
            Err(e) => {
                tracing::debug!("ParticipantIdentity/get: {e:#}");
                vec![]
            }
        };
        let mut ids: Vec<&Value> = list.iter().collect();
        ids.sort_by_key(|i| !i["isDefault"].as_bool().unwrap_or(false));
        let mut addresses: Vec<String> = ids
            .iter()
            .filter_map(|i| i["calendarAddress"].as_str())
            .map(|a| a.trim().to_lowercase())
            .collect();
        let own = mailto(&self.acct.email);
        if !addresses.contains(&own) {
            addresses.push(own);
        }
        let name = ids
            .first()
            .and_then(|i| i["name"].as_str())
            .filter(|n| !n.is_empty() && !n.contains('@'))
            .unwrap_or_default()
            .to_string();
        Ok(Me { addresses, name })
    }
}

/// The participants of an event the user organizes and invites people to.
pub fn participants(me: &Me, invitees: &[String]) -> Value {
    let mut p = Map::new();
    let mut organizer = json!({
        "@type": "Participant", "calendarAddress": me.address(),
        "roles": {"owner": true, "attendee": true}, "participationStatus": "accepted",
    });
    if !me.name.is_empty() {
        organizer["name"] = me.name.clone().into();
    }
    p.insert("organizer".into(), organizer);
    for (i, e) in invitees.iter().enumerate() {
        p.insert(
            format!("p{}", i + 1),
            json!({
                "@type": "Participant", "calendarAddress": mailto(e),
                "roles": {"attendee": true}, "participationStatus": "needs-action", "expectReply": true,
            }),
        );
    }
    Value::Object(p)
}

/// Checks and normalizes email addresses of people to invite.
pub fn invitees(list: &[String], me: &Me) -> Result<Vec<String>, Stop> {
    let mut out: Vec<String> = Vec::new();
    for e in list {
        let e = e.trim().trim_start_matches("mailto:").to_lowercase();
        if e.is_empty() {
            continue;
        }
        if !e.contains('@') || e.contains(char::is_whitespace) || e.contains(['<', '>']) {
            return Err(Stop::msg(format!(
                "invalid email address {e:?}: give plain addresses such as bob@example.com"
            )));
        }
        if !me.is_me(&mailto(&e)) && !out.contains(&e) {
            out.push(e);
        }
    }
    Ok(out)
}

/// How the user takes part in an event.
#[derive(Debug, PartialEq)]
pub enum Role {
    /// No participants: a private event.
    Private,
    /// The user organizes it; the other participants' addresses.
    Organizer(Vec<String>),
    /// Someone else organizes it: the user's participant key, the organizer and the user's answer.
    Attendee {
        key: String,
        organizer: String,
        status: String,
    },
    /// The user is not among the participants.
    Other,
}

pub fn role(ev: &Value, me: &Me) -> Role {
    let Some(parts) = ev["participants"].as_object().filter(|p| !p.is_empty()) else {
        return Role::Private;
    };
    let addr = |p: &Value| {
        p["calendarAddress"]
            .as_str()
            .or_else(|| p["sendTo"]["imip"].as_str())
            .or_else(|| p["email"].as_str().map(|_| ""))
            .unwrap_or_default()
            .to_string()
    };
    let organizer = ev["organizerCalendarAddress"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            parts
                .values()
                .find(|p| p["roles"]["owner"].as_bool() == Some(true))
                .map(addr)
        })
        .unwrap_or_default();
    if me.is_me(&organizer) {
        let others = parts
            .values()
            .map(addr)
            .filter(|a| !a.is_empty() && !me.is_me(a))
            .map(|a| bare(&a).to_string())
            .collect();
        return Role::Organizer(others);
    }
    match parts.iter().find(|(_, p)| me.is_me(&addr(p))) {
        Some((k, p)) => Role::Attendee {
            key: k.clone(),
            organizer: bare(&organizer).to_string(),
            status: p["participationStatus"]
                .as_str()
                .unwrap_or("needs-action")
                .to_string(),
        },
        None => Role::Other,
    }
}

/// Rights of a calendar share.
fn calendar_rights(access: &str) -> Result<Option<Value>, Stop> {
    let read = json!({"mayReadFreeBusy": true, "mayReadItems": true});
    Ok(Some(match access.trim().to_ascii_lowercase().as_str() {
        "none" | "remove" | "stop" => return Ok(None),
        "free_busy" | "freebusy" | "free-busy" => json!({"mayReadFreeBusy": true}),
        "read" => read,
        "write" => json!({"mayReadFreeBusy": true, "mayReadItems": true, "mayWriteAll": true,
                          "mayWriteOwn": true, "mayUpdatePrivate": true, "mayRSVP": true}),
        other => {
            return Err(Stop::msg(format!(
                "unknown access {other:?}: use free_busy, read, write or none"
            )));
        }
    }))
}

fn book_rights(access: &str) -> Result<Option<Value>, Stop> {
    Ok(Some(match access.trim().to_ascii_lowercase().as_str() {
        "none" | "remove" | "stop" => return Ok(None),
        "read" => json!({"mayRead": true}),
        "write" => json!({"mayRead": true, "mayWrite": true}),
        other => {
            return Err(Stop::msg(format!(
                "unknown access {other:?}: use read, write or none"
            )));
        }
    }))
}

/// A short description of share rights.
pub fn access_of(rights: &Value) -> &'static str {
    let t = |k: &str| rights[k].as_bool().unwrap_or(false);
    if t("mayWriteAll") || t("mayWrite") {
        "write"
    } else if t("mayReadItems") || t("mayRead") {
        "read"
    } else if t("mayReadFreeBusy") {
        "free_busy"
    } else {
        "none"
    }
}

/// Names of principals the user knows of (from shared accounts), by principal id.
pub async fn principal_names(acct: &Account) -> HashMap<String, String> {
    match acct.client.session().await {
        Ok(s) => s
            .accounts
            .iter()
            .map(|(k, v)| (k.clone(), v.name.clone()))
            .collect(),
        Err(_) => HashMap::new(),
    }
}

/// Shows who a calendar or address book is shared with.
pub fn shared_with_view(share: &Map<String, Value>, names: &HashMap<String, String>) -> Value {
    let mut v: Vec<Value> = share
        .iter()
        .map(|(id, rights)| {
            json!({"who": names.get(id).cloned().unwrap_or_else(|| id.clone()), "principal_id": id, "access": access_of(rights)})
        })
        .collect();
    v.sort_by(|a, b| a["who"].as_str().cmp(&b["who"].as_str()));
    Value::Array(v)
}

/// The principal id of a person given by email address (or by principal id).
async fn principal(acct: &Account, who: &str) -> Result<(String, String), Stop> {
    let who = who.trim().trim_start_matches("mailto:");
    if who.is_empty() {
        return Err(Stop::msg("give the person's email address"));
    }
    let session = acct.client.fresh_session().await?;
    if !who.contains('@') {
        let name = session
            .accounts
            .get(who)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| who.to_string());
        return Ok((who.to_string(), name));
    }
    if who.eq_ignore_ascii_case(&acct.email) {
        return Err(Stop::msg(format!("{who} is this account itself")));
    }
    if let Some((id, a)) = session
        .accounts
        .iter()
        .find(|(_, a)| !a.is_personal && a.name.eq_ignore_ascii_case(who))
    {
        return Ok((id.clone(), a.name.clone()));
    }
    if !session.capabilities.contains_key(jmap::CAP_PRINCIPALS) {
        return Err(Stop::msg(
            "this server does not let people be looked up (no JMAP Principals)",
        ));
    }
    let pacct = acct.client.primary_account(jmap::CAP_PRINCIPALS).await?;
    let mut r = Request::new();
    let q = r.invoke(
        "Principal/query",
        json!({"accountId": pacct, "filter": {"email": who}, "limit": 2}),
    );
    match acct.client.call(r).await?.get::<Value>(&q) {
        Ok(v) => match v["ids"]
            .as_array()
            .and_then(|i| i.first())
            .and_then(Value::as_str)
        {
            Some(id) => Ok((id.to_string(), who.to_string())),
            None => Err(Stop::msg(format!(
                "nobody with the address {who} has an account on this mail server: only people on the same server can be shared with or have their free/busy read"
            ))),
        },
        Err(e)
            if format!("{e:#}").contains("forbidden") || format!("{e:#}").contains("disabled") =>
        {
            Err(Stop::msg(format!(
                "cannot look up {who}: the mail server's administrator has disabled directory queries. It works once {who} has shared a calendar or address book with this account, or when an administrator enables directory queries."
            )))
        }
        Err(e) => Err(e.into()),
    }
}

/// Merges overlapping busy periods.
fn merge(mut busy: Vec<(DateTime<Utc>, DateTime<Utc>)>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    busy.sort();
    let mut out: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for (s, e) in busy {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Free slots of at least `min` within `hours` of each local day between `after` and `before`.
pub fn free_slots(
    busy: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    after: DateTime<Utc>,
    before: DateTime<Utc>,
    zone: chrono_tz::Tz,
    hours: (NaiveTime, NaiveTime),
    min: Duration,
    limit: usize,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let busy = merge(busy);
    let mut out = Vec::new();
    let mut day = after.with_timezone(&zone).date_naive();
    let last = before.with_timezone(&zone).date_naive();
    while day <= last && out.len() < limit {
        let local = |t: NaiveTime| {
            zone.from_local_datetime(&day.and_time(t))
                .earliest()
                .map(|x| x.with_timezone(&Utc))
        };
        let (Some(ws), Some(we)) = (local(hours.0), local(hours.1)) else {
            day = day.succ_opt().unwrap_or(day);
            continue;
        };
        let (mut cur, end) = (ws.max(after), we.min(before));
        for (bs, be) in &busy {
            if *be <= cur || *bs >= end {
                continue;
            }
            if *bs > cur && *bs - cur >= min {
                out.push((cur, *bs));
            }
            cur = cur.max(*be);
        }
        if end > cur && end - cur >= min {
            out.push((cur, end));
        }
        day = match day.succ_opt() {
            Some(d) => d,
            None => break,
        };
    }
    out.truncate(limit);
    out
}

fn parse_hours(s: &str) -> Result<(NaiveTime, NaiveTime), Stop> {
    let bad = || {
        Stop::msg(format!(
            "invalid hours {s:?}: use HH:MM-HH:MM, such as 08:00-22:00"
        ))
    };
    let (a, b) = s.split_once('-').ok_or_else(bad)?;
    let t = |x: &str| {
        NaiveTime::parse_from_str(x.trim(), "%H:%M")
            .or_else(|_| NaiveTime::parse_from_str(x.trim(), "%H"))
    };
    let (a, b) = (t(a).map_err(|_| bad())?, t(b).map_err(|_| bad())?);
    if b <= a {
        return Err(Stop::msg("hours must end after they start, within one day"));
    }
    Ok((a, b))
}

impl MailServer {
    pub(super) async fn share_calendar(
        &self,
        d: &mut Dialog<'_>,
        input: ShareInput,
    ) -> Result<CallToolResult, Stop> {
        let rights = calendar_rights(&input.access)?;
        let c = self.cal(d, input.account.as_deref()).await?;
        let cal = c.calendar(input.calendar.as_deref()).await?;
        if cal.owner.is_some() || !cal.may_share {
            return Err(Stop::msg(format!(
                "the calendar {:?} cannot be shared from this account{}",
                cal.name,
                cal.owner
                    .as_deref()
                    .map(|o| format!(": it belongs to {o}"))
                    .unwrap_or_default()
            )));
        }
        let (pid, who) = principal(&c.acct, &input.with).await?;
        let current = cal.share_with.get(&pid).map(access_of).unwrap_or("none");
        let wanted = rights.as_ref().map(access_of).unwrap_or("none");
        if current == wanted {
            return json(
                &json!({"calendar": cal.name, "with": who, "access": wanted, "note": "nothing to change"}),
            );
        }
        let what = match wanted {
            "none" => format!("Stop sharing the calendar {:?} with {who}?", cal.name),
            "free_busy" => format!(
                "Let {who} see when you are busy in the calendar {:?} (no event details)?",
                cal.name
            ),
            "read" => format!("Share the calendar {:?} with {who}, read only?", cal.name),
            _ => format!(
                "Share the calendar {:?} with {who}, who can then add, change and delete its events?",
                cal.name
            ),
        };
        d.confirm_or_arg("confirm_share", &what, input.confirm, "Sharing a calendar")
            .await?;
        let mut r = Request::new();
        let s = r.invoke(
            "Calendar/set",
            json!({"accountId": cal.account, "update": {cal.raw_id.clone(): {format!("shareWith/{pid}"): rights}}}),
        );
        let out: jmap::types::SetResponse = c.c().call(r).await?.get(&s)?;
        if let Some(e) = set_errors([&out.not_updated]) {
            return Err(Stop::msg(e));
        }
        json(
            &json!({"calendar": cal.name, "with": who, "access": wanted, "previous_access": current}),
        )
    }

    pub(super) async fn share_address_book(
        &self,
        d: &mut Dialog<'_>,
        input: ShareBookInput,
    ) -> Result<CallToolResult, Stop> {
        let rights = book_rights(&input.access)?;
        let c = self.contacts(d, input.account.as_deref()).await?;
        let book = c.book(input.address_book.as_deref()).await?;
        if book.owner.is_some() || !book.may_share {
            return Err(Stop::msg(format!(
                "the address book {:?} cannot be shared from this account",
                book.name
            )));
        }
        let (pid, who) = principal(&c.acct, &input.with).await?;
        let current = book.share_with.get(&pid).map(access_of).unwrap_or("none");
        let wanted = rights.as_ref().map(access_of).unwrap_or("none");
        if current == wanted {
            return json(
                &json!({"address_book": book.name, "with": who, "access": wanted, "note": "nothing to change"}),
            );
        }
        let what = match wanted {
            "none" => format!("Stop sharing the address book {:?} with {who}?", book.name),
            "read" => format!(
                "Share the address book {:?} with {who}, read only?",
                book.name
            ),
            _ => format!(
                "Share the address book {:?} with {who}, who can then add and change its contacts?",
                book.name
            ),
        };
        d.confirm_or_arg(
            "confirm_share",
            &what,
            input.confirm,
            "Sharing an address book",
        )
        .await?;
        let mut r = Request::new();
        let s = r.invoke(
            "AddressBook/set",
            json!({"accountId": book.account, "update": {book.raw_id.clone(): {format!("shareWith/{pid}"): rights}}}),
        );
        let out: jmap::types::SetResponse = c.c().call(r).await?.get(&s)?;
        if let Some(e) = set_errors([&out.not_updated]) {
            return Err(Stop::msg(e));
        }
        json(
            &json!({"address_book": book.name, "with": who, "access": wanted, "previous_access": current}),
        )
    }

    pub(super) async fn respond_to_invitation(
        &self,
        d: &mut Dialog<'_>,
        input: RespondInput,
    ) -> Result<CallToolResult, Stop> {
        let (status, verb) = match input.response.trim().to_ascii_lowercase().as_str() {
            "accept" | "accepted" | "yes" => ("accepted", "Accept"),
            "tentative" | "maybe" => ("tentative", "Tentatively accept"),
            "decline" | "declined" | "no" => ("declined", "Decline"),
            other => {
                return Err(Stop::msg(format!(
                    "unknown response {other:?}: use accept, tentative or decline"
                )));
            }
        };
        let notify = input.notify_organizer.unwrap_or(true);
        let c = self.cal(d, input.account.as_deref()).await?;
        let ev = c.event(&input.id).await?;
        let me = c.me().await?;
        let (key, organizer, current) = match role(&ev, &me) {
            Role::Attendee {
                key,
                organizer,
                status,
            } => (key, organizer, status),
            Role::Organizer(_) => {
                return Err(Stop::msg(
                    "the user organizes this event: there is nothing to answer",
                ));
            }
            Role::Private => {
                return Err(Stop::msg(
                    "this event has no participants, so there is no invitation to answer (events added with import_from_email are private copies; answer the original invitation email instead)",
                ));
            }
            Role::Other => {
                return Err(Stop::msg(
                    "the user is not among the participants of this event",
                ));
            }
        };
        let names: HashMap<String, String> = c
            .calendars()
            .await?
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        let view = event_view(&ev, &names, false);
        if notify {
            if !self.inner.send_enabled {
                return Err(Stop::msg(
                    "sending replies is disabled on this server (the operator can enable it with --enable-send); pass notify_organizer=false to record the answer only in the user's calendar",
                ));
            }
            let msg = format!(
                "{verb} the invitation to \"{}\" ({}) and send the reply to the organizer {organizer}?",
                view["title"].as_str().unwrap_or_default(),
                view["start"].as_str().unwrap_or_default()
            );
            d.confirm_or_arg(
                "confirm_rsvp",
                &msg,
                input.confirm,
                "Replying to an invitation",
            )
            .await?;
        }
        let mut patch = Map::new();
        patch.insert(
            format!("participants/{key}/participationStatus"),
            status.into(),
        );
        c.update_with(&input.id, patch, notify).await?;
        json(&json!({
            "event": view["title"], "start": view["start"], "response": status, "previous": current,
            "organizer": organizer, "reply_sent": notify,
        }))
    }

    pub(super) async fn find_free_time(
        &self,
        d: &mut Dialog<'_>,
        input: FreeTimeInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let s = c.c().session().await?;
        if !s.capabilities.contains_key(jmap::CAP_AVAILABILITY) {
            return Err(Stop::msg(
                "this server does not offer free/busy information (JMAP Principals availability)",
            ));
        }
        let zone_name = match input
            .time_zone
            .as_deref()
            .map(str::trim)
            .filter(|z| !z.is_empty())
        {
            Some(z) => z.to_string(),
            None => c
                .calendar(None)
                .await
                .ok()
                .and_then(|cal| cal.time_zone)
                .unwrap_or_else(|| "UTC".into()),
        };
        let zone = jscal::tz(&zone_name)?;
        let after = match input.after.as_deref().filter(|a| !a.trim().is_empty()) {
            Some(a) => jscal::bound(a, Some(&zone_name))?,
            None => Utc::now(),
        };
        let before = match input.before.as_deref().filter(|b| !b.trim().is_empty()) {
            Some(b) => jscal::bound(b, Some(&zone_name))?,
            None => after + Duration::days(7),
        };
        if before <= after {
            return Err(Stop::msg("before must be later than after"));
        }
        if before - after > Duration::days(62) {
            return Err(Stop::msg("look at most two months ahead at a time"));
        }
        let min = match input.duration.as_deref().filter(|x| !x.trim().is_empty()) {
            Some(x) => {
                let d = jscal::parse_duration(x.trim()).ok_or_else(|| {
                    Stop::msg(format!("invalid duration {x:?}: use ISO 8601 such as PT1H"))
                })?;
                Duration::days(d.days) + Duration::seconds(d.seconds)
            }
            None => Duration::hours(1),
        };
        if min <= Duration::zero() {
            return Err(Stop::msg("duration must be positive"));
        }
        let hours = parse_hours(input.hours.as_deref().unwrap_or("08:00-22:00"))?;
        let pacct = c.c().primary_account(jmap::CAP_PRINCIPALS).await?;
        let mut people: Vec<(String, String)> = Vec::new();
        if input.include_me.unwrap_or(true) {
            let me_id = s
                .accounts
                .get(&pacct)
                .and_then(|a| a.account_capabilities.get(jmap::CAP_PRINCIPALS))
                .and_then(|p| p["currentUserPrincipalId"].as_str())
                .unwrap_or(&pacct)
                .to_string();
            people.push((me_id, c.acct.email.clone()));
        }
        for p in &input.people {
            if p.trim().eq_ignore_ascii_case(&c.acct.email) {
                continue;
            }
            let found = principal(&c.acct, p).await?;
            if !people.iter().any(|(id, _)| *id == found.0) {
                people.push(found);
            }
        }
        if people.is_empty() {
            return Err(Stop::msg("give at least one person"));
        }
        let mut r = Request::new();
        let calls: Vec<String> = people
            .iter()
            .map(|(id, _)| {
                r.invoke(
                    "Principal/getAvailability",
                    json!({"accountId": pacct, "id": id, "utcStart": jscal::utc_string(&after), "utcEnd": jscal::utc_string(&before)}),
                )
            })
            .collect();
        let resp = c.c().call(r).await?;
        let mut busy = Vec::new();
        let mut per_person = Vec::new();
        for ((_, who), call) in people.iter().zip(&calls) {
            let v: Value = resp.get(call).map_err(|e| {
                Stop::msg(format!(
                    "cannot read the free/busy information of {who}: {e:#}"
                ))
            })?;
            let mut n = 0;
            for b in v["list"].as_array().into_iter().flatten() {
                let t = |k: &str| {
                    b[k].as_str()
                        .and_then(|x| DateTime::parse_from_rfc3339(x).ok())
                        .map(|x| x.with_timezone(&Utc))
                };
                if let (Some(s), Some(e)) = (t("utcStart"), t("utcEnd"))
                    && b["busyStatus"].as_str() != Some("free")
                {
                    busy.push((s, e));
                    n += 1;
                }
            }
            per_person.push(json!({"who": who, "busy_periods": n}));
        }
        let limit = input.limit.unwrap_or(10).clamp(1, 50);
        let slots = free_slots(busy, after, before, zone, hours, min, limit);
        let local = |t: &DateTime<Utc>| {
            t.with_timezone(&zone)
                .format("%Y-%m-%d %H:%M (%a)")
                .to_string()
        };
        let out: Vec<Value> = slots
            .iter()
            .map(|(s, e)| {
                let mins = (*e - *s).num_minutes();
                json!({"start": local(s), "end": local(e), "minutes": mins})
            })
            .collect();
        let mut res = json!({
            "time_zone": zone_name, "after": local(&after), "before": local(&before),
            "people": per_person, "free": out,
        });
        if out.is_empty() {
            res["note"] =
                "No common free time of that length in that period and those hours.".into();
        }
        json(&res)
    }

    pub(super) async fn calendar_notifications(
        &self,
        d: &mut Dialog<'_>,
        input: NotificationsInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let s = c.c().session().await?;
        let shares = s.capabilities.contains_key(jmap::CAP_PRINCIPALS);
        if !input.dismiss.is_empty() {
            let (share_ids, event_ids): (Vec<&String>, Vec<&String>) =
                input.dismiss.iter().partition(|i| i.starts_with("share:"));
            let mut r = Request::new();
            let mut calls = Vec::new();
            if !event_ids.is_empty() {
                calls.push(r.invoke(
                    "CalendarEventNotification/set",
                    json!({"accountId": c.id, "destroy": event_ids}),
                ));
            }
            if !share_ids.is_empty() && shares {
                let ids: Vec<&str> = share_ids.iter().map(|i| &i["share:".len()..]).collect();
                let pacct = c.c().primary_account(jmap::CAP_PRINCIPALS).await?;
                calls.push(r.invoke(
                    "ShareNotification/set",
                    json!({"accountId": pacct, "destroy": ids}),
                ));
            }
            let resp = c.c().call(r).await?;
            let mut done = 0;
            for call in calls {
                let out: jmap::types::SetResponse = resp.get(&call)?;
                done += out.destroyed.map_or(0, |d| d.len());
            }
            return json(&json!({"dismissed": done}));
        }
        let mut r = Request::new();
        let ev_call = r.invoke("CalendarEventNotification/get", json!({"accountId": c.id}));
        let share_call = if shares {
            let pacct = c.c().primary_account(jmap::CAP_PRINCIPALS).await?;
            Some(r.invoke("ShareNotification/get", json!({"accountId": pacct})))
        } else {
            None
        };
        let resp = c.c().call(r).await?;
        let names: HashMap<String, String> = c
            .calendars()
            .await?
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        let who = |v: &Value| {
            let n = v["name"].as_str().unwrap_or_default();
            let e = v["email"].as_str().unwrap_or_default();
            if n.is_empty() || n == e {
                e.to_string()
            } else {
                format!("{n} <{e}>")
            }
        };
        let mut events = Vec::new();
        let list: Value = resp.get(&ev_call)?;
        for n in list["list"].as_array().into_iter().flatten() {
            let mut ev = n["event"].clone();
            if let Some(p) = n["eventPatch"].as_object() {
                for (k, v) in p {
                    // Show the event as it is now for simple top-level changes.
                    if !k.contains('/') {
                        ev[k] = v.clone();
                    }
                }
            }
            let mut item = json!({
                "id": n["id"], "type": n["type"], "by": who(&n["changedBy"]), "at": n["created"],
                "event_id": n["calendarEventId"], "event": event_view(&ev, &names, false),
            });
            if let Some(cm) = n["comment"].as_str().filter(|c| !c.is_empty()) {
                item["comment"] = cm.into();
            }
            if let Some(p) = n["eventPatch"].as_object() {
                item["changed"] = json!(p.keys().collect::<Vec<_>>());
            }
            events.push(item);
        }
        let mut shared = Vec::new();
        if let Some(sc) = share_call {
            let list: Value = resp.get(&sc)?;
            for n in list["list"].as_array().into_iter().flatten() {
                shared.push(json!({
                    "id": format!("share:{}", n["id"].as_str().unwrap_or_default()),
                    "by": who(&n["changedBy"]), "at": n["created"],
                    "kind": match n["objectType"].as_str() { Some("Calendar") => "calendar", Some("AddressBook") => "address book", Some(o) => o, None => "" },
                    "name": n["name"], "access": access_of(&n["newRights"]), "previous_access": access_of(&n["oldRights"]),
                }));
            }
        }
        let mut out = json!({"account": c.acct.email, "event_changes": events, "shares": shared});
        if events.is_empty() && shared.is_empty() {
            out["nothing_new"] = true.into();
        } else {
            out["next_step"] =
                "When dealt with, call calendar_notifications with dismiss and these ids.".into();
        }
        json(&out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn slots() {
        let zone: chrono_tz::Tz = "Europe/Oslo".parse().unwrap();
        let hours = parse_hours("09:00-17:00").unwrap();
        // Monday 11 Jan 2027, Oslo is UTC+1: 09:00-17:00 local is 08:00-16:00 UTC.
        let busy = vec![
            (t("2027-01-11T09:00:00Z"), t("2027-01-11T10:00:00Z")),
            (t("2027-01-11T09:30:00Z"), t("2027-01-11T11:00:00Z")),
            (t("2027-01-11T15:30:00Z"), t("2027-01-11T18:00:00Z")),
        ];
        let s = free_slots(
            busy,
            t("2027-01-11T00:00:00Z"),
            t("2027-01-13T00:00:00Z"),
            zone,
            hours,
            Duration::hours(1),
            10,
        );
        assert_eq!(
            s,
            vec![
                (t("2027-01-11T08:00:00Z"), t("2027-01-11T09:00:00Z")),
                (t("2027-01-11T11:00:00Z"), t("2027-01-11T15:30:00Z")),
                (t("2027-01-12T08:00:00Z"), t("2027-01-12T16:00:00Z")),
            ]
        );
        // Too short gaps are skipped; the start of the range cuts the first day.
        let s = free_slots(
            vec![(t("2027-01-11T12:00:00Z"), t("2027-01-11T16:00:00Z"))],
            t("2027-01-11T11:30:00Z"),
            t("2027-01-11T23:00:00Z"),
            zone,
            hours,
            Duration::hours(1),
            10,
        );
        assert!(s.is_empty(), "{s:?}");
        assert!(parse_hours("17:00-09:00").is_err() && parse_hours("x").is_err());
    }

    #[test]
    fn roles() {
        let me = Me {
            addresses: vec!["mailto:alice@example.test".into()],
            name: String::new(),
        };
        let p = participants(&me, &["Bob@Example.test".into()]);
        let ev =
            json!({"participants": p, "organizerCalendarAddress": "mailto:alice@example.test"});
        assert_eq!(
            role(&ev, &me),
            Role::Organizer(vec!["bob@example.test".into()])
        );
        let bob = Me {
            addresses: vec!["mailto:bob@example.test".into()],
            name: String::new(),
        };
        assert_eq!(
            role(&ev, &bob),
            Role::Attendee {
                key: "p1".into(),
                organizer: "alice@example.test".into(),
                status: "needs-action".into()
            }
        );
        assert_eq!(role(&json!({}), &me), Role::Private);
        let carol = Me {
            addresses: vec!["mailto:carol@x".into()],
            name: String::new(),
        };
        assert_eq!(role(&ev, &carol), Role::Other);
        assert_eq!(
            invitees(
                &["a@b.c".into(), "A@B.C".into(), "alice@example.test".into()],
                &me
            )
            .unwrap(),
            vec!["a@b.c".to_string()]
        );
        assert!(invitees(&["Bob <b@c.d>".into()], &me).is_err());
    }

    #[test]
    fn rights() {
        assert_eq!(
            access_of(&calendar_rights("write").unwrap().unwrap()),
            "write"
        );
        assert_eq!(
            access_of(&calendar_rights("free_busy").unwrap().unwrap()),
            "free_busy"
        );
        assert!(calendar_rights("none").unwrap().is_none());
        assert_eq!(access_of(&book_rights("read").unwrap().unwrap()), "read");
        assert!(book_rights("free_busy").is_err());
    }
}
