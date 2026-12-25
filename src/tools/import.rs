//! Adding the calendar (.ics) and contact (.vcf) attachments of an email.
//!
//! The mail server parses the files itself (CalendarEvent/parse, ContactCard/parse). Imported
//! events become private copies: participants and scheduling properties are dropped, so nothing
//! is ever sent to the organizer. An event already in the calendar (same UID) is updated, which
//! is how airlines and booking sites deliver schedule changes and cancellations.

use std::collections::HashMap;

use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    MailServer, Stop,
    calendar::{CalContext, event_view},
    contacts::{BookInfo, ContactsContext, NO_NAME, card_name, card_view},
    dialog::Dialog,
    json, tool,
};
use crate::jmap::{self, Request, types::GetResponse};

pub fn import_tool() -> Tool {
    tool::<ImportInput>(
        "import_from_email",
        "Add the calendar (.ics, e.g. a flight, hotel or meeting invitation) and contact (.vcf) attachments of an email to the calendar and address book. Events already in the calendar (same UID) are updated, so a schedule change or cancellation from the same sender replaces the old version. Imported events are private copies: no reply or invitation is sent. A contact the address book has already is left alone, so a whole address book can be imported, and imported again. When the email has no such attachment, read it with get_email and use create_event or create_contact instead.".into(),
        ToolAnnotations::with_title("Import from email").destructive(false).idempotent(true).open_world(true),
    )
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ImportInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Email id
    pub email_id: String,
    /// Only this attachment (id from get_email); default every calendar and contact attachment
    #[serde(default)]
    pub attachment_id: Option<String>,
    /// Calendar name or id; default the default calendar
    #[serde(default)]
    pub calendar: Option<String>,
    /// Address book name or id; default the default address book
    #[serde(default)]
    pub address_book: Option<String>,
    /// Reminders for imported events, in minutes before the start (replaces those in the file)
    #[serde(default)]
    pub reminders_minutes: Option<Vec<u32>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Calendar,
    Contact,
}

#[derive(Debug, Clone)]
struct Part {
    blob_id: String,
    name: String,
    kind: Kind,
    size: u64,
}

fn kind_of(content_type: &str, name: &str) -> Option<Kind> {
    let t = content_type.to_ascii_lowercase();
    let n = name.to_ascii_lowercase();
    if matches!(
        t.as_str(),
        "text/calendar" | "application/ics" | "text/x-vcalendar" | "application/calendar"
    ) || n.ends_with(".ics")
        || n.ends_with(".vcs")
    {
        return Some(Kind::Calendar);
    }
    if matches!(
        t.as_str(),
        "text/vcard" | "text/x-vcard" | "text/directory" | "application/vcard"
    ) || n.ends_with(".vcf")
    {
        return Some(Kind::Contact);
    }
    None
}

/// The kinds of importable parts ("calendar", "contact") in a body structure.
pub(super) fn importable(structure: &Value, out: &mut Vec<&'static str>) {
    let mut parts = Vec::new();
    find_parts(structure, &mut parts);
    for p in parts {
        let k = match p.kind {
            Kind::Calendar => "calendar",
            Kind::Contact => "contact",
        };
        if !out.contains(&k) {
            out.push(k);
        }
    }
}

/// Calendar and contact parts of a body structure, in order, without duplicates.
fn find_parts(structure: &Value, out: &mut Vec<Part>) {
    if let Some(subs) = structure["subParts"].as_array() {
        for s in subs {
            find_parts(s, out);
        }
        return;
    }
    let (Some(blob), t) = (
        structure["blobId"].as_str(),
        structure["type"].as_str().unwrap_or_default(),
    ) else {
        return;
    };
    let name = structure["name"].as_str().unwrap_or_default();
    if let Some(kind) = kind_of(t, name)
        && !out.iter().any(|p| p.blob_id == blob)
    {
        out.push(Part {
            blob_id: blob.to_string(),
            name: name.to_string(),
            kind,
            size: structure["size"].as_u64().unwrap_or_default(),
        });
    }
}

/// Properties of a parsed event that make it a scheduling message rather than a private event,
/// or that the server sets.
const DROPPED: &[&str] = &[
    "id",
    "baseEventId",
    "calendarIds",
    "isDraft",
    "isOrigin",
    "method",
    "participants",
    "organizerCalendarAddress",
    "replyTo",
    "sentBy",
    "requestStatus",
    "iCalendar",
    "created",
    "updated",
    "mayInviteSelf",
    "mayInviteOthers",
    "hideAttendees",
    "utcStart",
    "utcEnd",
    "blobId",
];

/// Properties cleared on an update when the new version no longer has them.
const RESET: &[&str] = &[
    "description",
    "locations",
    "virtualLocations",
    "recurrenceRules",
    "excludedRecurrenceRules",
    "recurrenceOverrides",
    "links",
    "status",
    "showWithoutTime",
    "timeZone",
    "endTimeZone",
];

/// Makes a parsed event a private event: drops scheduling and server-set properties and nulls.
pub fn private_event(mut ev: Value) -> (Value, Option<String>) {
    let method = ev["method"].as_str().map(str::to_ascii_lowercase);
    if let Some(m) = ev.as_object_mut() {
        m.retain(|k, v| !v.is_null() && !DROPPED.contains(&k.as_str()));
        if let Some(Value::Object(ov)) = m.get_mut("recurrenceOverrides") {
            for o in ov.values_mut() {
                if let Some(o) = o.as_object_mut() {
                    o.retain(|k, _| !DROPPED.contains(&k.as_str()));
                }
            }
        }
    }
    (ev, method)
}

/// The changes turning `old` into `new` (top-level properties).
fn diff(old: &Value, new: &Value) -> Map<String, Value> {
    let mut patch = Map::new();
    if let Some(n) = new.as_object() {
        for (k, v) in n {
            if k == "uid" || k == "@type" {
                continue;
            }
            if old.get(k) != Some(v) {
                patch.insert(k.clone(), v.clone());
            }
        }
    }
    for k in RESET {
        if new.get(*k).is_none() && old.get(*k).is_some_and(|v| !v.is_null()) {
            patch.insert((*k).to_string(), Value::Null);
        }
    }
    patch
}

fn is_cancelled(ev: &Value, method: Option<&str>) -> bool {
    method == Some("cancel") || ev["status"].as_str() == Some("cancelled")
}

impl MailServer {
    pub(super) async fn import_from_email(
        &self,
        d: &mut Dialog<'_>,
        input: ImportInput,
    ) -> Result<CallToolResult, Stop> {
        let m = self.mail(d, input.account.as_deref()).await?;
        let mut r = Request::new();
        let g = r.invoke(
            "Email/get",
            json!({"accountId": m.id, "ids": [input.email_id], "properties": ["id", "subject", "bodyStructure"],
                   "bodyProperties": ["partId", "blobId", "size", "name", "type", "subParts"]}),
        );
        let email = m
            .c()
            .call(r)
            .await?
            .get::<GetResponse<Value>>(&g)?
            .list
            .into_iter()
            .next()
            .ok_or_else(|| Stop::msg(format!("email {} not found", input.email_id)))?;
        let mut parts = Vec::new();
        find_parts(&email["bodyStructure"], &mut parts);
        if let Some(a) = input.attachment_id.as_deref().filter(|a| !a.is_empty()) {
            parts.retain(|p| p.blob_id == a);
            if parts.is_empty() {
                return Err(Stop::msg(format!(
                    "attachment {a} is not a calendar (.ics) or contact (.vcf) file of this email"
                )));
            }
        }
        if parts.is_empty() {
            return Err(Stop::msg(
                "this email has no calendar (.ics) or contact (.vcf) attachment: read it with get_email and use create_event or create_contact",
            ));
        }

        let mut results = Vec::new();
        let cal_parts: Vec<&Part> = parts.iter().filter(|p| p.kind == Kind::Calendar).collect();
        if !cal_parts.is_empty() {
            let cal = self.cal(d, Some(&m.acct.email)).await?;
            if !cal.c().has_capability(jmap::CAP_CALENDARS_PARSE).await {
                return Err(Stop::msg(
                    "the mail server cannot read calendar files (JMAP calendar parsing is not offered)",
                ));
            }
            let calendar = cal.calendar(input.calendar.as_deref()).await?;
            let names: HashMap<String, String> = cal
                .calendars()
                .await?
                .into_iter()
                .map(|c| (c.id, c.name))
                .collect();
            let blobs = copy_blobs(&cal.acct.client, &m.id, &cal.id, &cal_parts).await?;
            let mut r = Request::new();
            let p = r.invoke(
                "CalendarEvent/parse",
                json!({"accountId": cal.id, "blobIds": blobs}),
            );
            let parsed = cal.c().call(r).await?.get::<Value>(&p)?;
            for (part, blob) in cal_parts.iter().zip(&blobs) {
                let events = parsed["parsed"][blob]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if events.is_empty() {
                    results.push(json!({"file": part.name, "action": "skipped", "reason": "no event could be read from this file"}));
                    continue;
                }
                for ev in events {
                    let out = import_event(
                        &cal,
                        &calendar.id,
                        ev,
                        input.reminders_minutes.as_deref(),
                        &names,
                    )
                    .await?;
                    results.push(out);
                }
            }
        }

        let card_parts: Vec<&Part> = parts.iter().filter(|p| p.kind == Kind::Contact).collect();
        if !card_parts.is_empty() {
            let con = self.contacts(d, Some(&m.acct.email)).await?;
            if !con.c().has_capability(jmap::CAP_CONTACTS_PARSE).await {
                return Err(Stop::msg(
                    "the mail server cannot read contact files (JMAP contact parsing is not offered)",
                ));
            }
            let book = con.book(input.address_book.as_deref()).await?;
            let blobs = copy_blobs(&con.acct.client, &m.id, &con.id, &card_parts).await?;
            let mut r = Request::new();
            let p = r.invoke(
                "ContactCard/parse",
                json!({"accountId": con.id, "blobIds": blobs}),
            );
            let parsed = con.c().call(r).await?.get::<Value>(&p)?;
            let mut cards = Vec::new();
            for (part, blob) in card_parts.iter().zip(&blobs) {
                let found = parsed["parsed"][blob]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if found.is_empty() {
                    let mut why = "no contact could be read from this file".to_string();
                    if part.size > LARGE_FILE {
                        let mb = part.size as f64 / 1e6;
                        why += &format!(
                            " of {mb:.1} MB: a mail server reads files up to a limit (10 MB at Stalwart), so it has to come in parts, or without the photos"
                        );
                    }
                    results.push(json!({"file": part.name, "action": "skipped", "reason": why}));
                }
                cards.extend(found.into_iter().map(own_card));
            }
            if !cards.is_empty() {
                results.extend(import_cards(&con, &book, cards).await?);
            }
        }
        json(&json!({"account": m.acct.email, "email": email["subject"], "results": results}))
    }
}

/// Contacts created in one call, and about how large that call may be: a photo is part of its
/// card, and a server refuses a request over its limit (10 MB at Stalwart).
const BATCH: usize = 100;
const BATCH_BYTES: usize = 4 << 20;
/// A file this large may be more than the server reads.
const LARGE_FILE: u64 = 5_000_000;
/// An import of more contacts than this names them, instead of showing each.
const SHOWN: usize = 25;

/// A parsed card without what belongs to the file or is for the server to set.
fn own_card(mut card: Value) -> Value {
    if let Some(o) = card.as_object_mut() {
        o.retain(|k, v| {
            !v.is_null() && !matches!(k.as_str(), "id" | "addressBookIds" | "vCard" | "blobId")
        });
    }
    if card.get("@type").is_none() {
        card["@type"] = "Card".into();
    }
    card
}

/// Where a card is already: in the address book, or earlier in the same import.
#[derive(Default)]
struct Known {
    uids: HashMap<String, usize>,
    emails: HashMap<String, usize>,
    phones: HashMap<(String, String), usize>,
}

impl Known {
    /// A card is a known one when it has its UID or one of its email addresses. A card without
    /// an address, as many on a phone are, is known by its name and a phone number.
    fn find(&self, card: &Value) -> Option<usize> {
        if let Some(i) = card["uid"].as_str().and_then(|u| self.uids.get(u)) {
            return Some(*i);
        }
        let emails = email_keys(card);
        if emails.is_empty() {
            return phone_keys(card)
                .iter()
                .find_map(|k| self.phones.get(k).copied());
        }
        emails.iter().find_map(|e| self.emails.get(e).copied())
    }

    fn add(&mut self, card: &Value, at: usize) {
        if let Some(u) = card["uid"].as_str() {
            self.uids.entry(u.to_string()).or_insert(at);
        }
        for e in email_keys(card) {
            self.emails.entry(e).or_insert(at);
        }
        for k in phone_keys(card) {
            self.phones.entry(k).or_insert(at);
        }
    }
}

fn email_keys(card: &Value) -> Vec<String> {
    let all = card["emails"].as_object().into_iter();
    all.flat_map(|m| m.values())
        .filter_map(|e| Some(e["address"].as_str()?.trim().to_lowercase()))
        .filter(|a| !a.is_empty())
        .collect()
}

/// The name with each phone number, or the name alone when the card has no address either.
fn phone_keys(card: &Value) -> Vec<(String, String)> {
    let name = card_name(card);
    let named = name != NO_NAME;
    let name = name.to_lowercase();
    let all = card["phones"].as_object().into_iter();
    let mut out: Vec<(String, String)> = all
        .flat_map(|m| m.values())
        .filter_map(|p| p["number"].as_str())
        .map(|n| n.chars().filter(char::is_ascii_digit).collect::<String>())
        .filter(|n| !n.is_empty())
        .map(|n| (name.clone(), n))
        .collect();
    if out.is_empty() && named && email_keys(card).is_empty() {
        out.push((name, String::new()));
    }
    out
}

/// Splits what is to be created into calls of at most BATCH cards and about BATCH_BYTES.
fn batches(cards: Vec<(usize, Value)>) -> Vec<Vec<(usize, Value)>> {
    let mut out: Vec<Vec<(usize, Value)>> = Vec::new();
    let mut size = 0;
    for (at, card) in cards {
        let n = card.to_string().len();
        match out.last_mut() {
            Some(b) if b.len() < BATCH && size + n <= BATCH_BYTES => {
                size += n;
                b.push((at, card));
            }
            _ => {
                size = n;
                out.push(vec![(at, card)]);
            }
        }
    }
    out
}

/// Adds cards to an address book and says what became of each. The server is not asked about
/// one card at a time: an address book is hundreds of them, and servers limit the requests.
/// When it stops answering on the way, the result says which contacts were added.
async fn import_cards(
    con: &ContactsContext,
    book: &BookInfo,
    cards: Vec<Value>,
) -> Result<Vec<Value>, Stop> {
    let view = |c: &Value| card_view(c, &HashMap::new(), false);
    // What the address book has, and then what this import adds to it.
    let mut there: Vec<Value> = Vec::new();
    let mut known = Known::default();
    for c in con.list_in(&book.account).await? {
        known.add(&c, there.len());
        there.push(view(&c));
    }
    let had = there.len();
    let mut places = Vec::new();
    let mut new = Vec::new();
    for card in cards {
        let at = known.find(&card).unwrap_or(there.len());
        // A card met twice is new only once.
        places.push((at, at == there.len()));
        if at == there.len() {
            known.add(&card, at);
            there.push(view(&card));
            new.push((at, card));
        }
    }

    let mut problems: HashMap<usize, (&str, String)> = HashMap::new();
    let mut stopped: Option<String> = None;
    for batch in batches(new) {
        let (at, cards): (Vec<usize>, Vec<Value>) = batch.into_iter().unzip();
        if stopped.is_none() {
            match con.create_all(book, cards).await {
                Ok(made) => {
                    for (at, made) in at.into_iter().zip(made) {
                        match made {
                            Ok(id) => there[at]["id"] = id.into(),
                            Err(e) => {
                                problems.insert(at, ("refused", e));
                            }
                        }
                    }
                    continue;
                }
                // Nothing is added yet, so there is nothing to tell but this.
                Err(e) if at.first() == Some(&had) => return Err(e.into()),
                Err(e) => {
                    let e = format!("{e:#}");
                    let e = e.trim_end_matches('.');
                    stopped = Some(format!("{e}; import again later to add the rest"));
                }
            }
        }
        for at in at {
            let why = stopped.clone().unwrap_or_default();
            problems.insert(at, ("not_added", why));
        }
    }
    let outcomes = places
        .into_iter()
        .map(|(at, new)| {
            let (action, reason) = match problems.get(&at) {
                Some((action, why)) => (*action, Some(why.clone())),
                None if new => ("created", None),
                None => (
                    "exists",
                    Some(
                        "the address book has this contact; use update_contact to add details"
                            .into(),
                    ),
                ),
            };
            (action, reason, there[at].clone())
        })
        .collect();
    Ok(told(outcomes))
}

/// The results of an import: each contact, or for a whole address book how many and who.
fn told(outcomes: Vec<(&str, Option<String>, Value)>) -> Vec<Value> {
    if outcomes.len() <= SHOWN {
        return outcomes
            .into_iter()
            .map(|(action, reason, contact)| {
                let mut v = json!({"kind": "contact", "action": action, "contact": contact});
                if let Some(r) = reason {
                    v["reason"] = r.into();
                }
                v
            })
            .collect();
    }
    let mut groups: Vec<(&str, Option<String>, Vec<Value>)> = Vec::new();
    for (action, reason, contact) in outcomes {
        let name = contact["name"].clone();
        match groups
            .iter_mut()
            .find(|(a, r, _)| *a == action && *r == reason)
        {
            Some((_, _, names)) => names.push(name),
            None => groups.push((action, reason, vec![name])),
        }
    }
    groups
        .into_iter()
        .map(|(action, reason, names)| {
            let mut v =
                json!({"kind": "contacts", "action": action, "count": names.len(), "names": names});
            if let Some(r) = reason {
                v["reason"] = r.into();
            }
            v
        })
        .collect()
}

/// Makes blobs of the mail account readable in another account (Blob/copy), when they differ.
async fn copy_blobs(
    c: &jmap::Client,
    from: &str,
    to: &str,
    parts: &[&Part],
) -> anyhow::Result<Vec<String>> {
    let ids: Vec<String> = parts.iter().map(|p| p.blob_id.clone()).collect();
    if from == to {
        return Ok(ids);
    }
    let mut r = Request::new();
    let cp = r.invoke(
        "Blob/copy",
        json!({"fromAccountId": from, "accountId": to, "blobIds": ids}),
    );
    let resp = c.call(r).await?.get::<Value>(&cp)?;
    ids.iter()
        .map(|id| {
            resp["copied"][id]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "could not copy the attachment to the calendar or contacts account"
                    )
                })
        })
        .collect()
}

async fn import_event(
    cal: &CalContext,
    calendar_id: &str,
    parsed: Value,
    reminders: Option<&[u32]>,
    names: &HashMap<String, String>,
) -> Result<Value, Stop> {
    let (mut ev, method) = private_event(parsed);
    if let Some(m) = reminders {
        ev["alerts"] = super::calendar::alerts_value(m);
        ev["useDefaultAlerts"] = false.into();
    }
    let cancelled = is_cancelled(&ev, method.as_deref());
    let uid = ev["uid"].as_str().map(str::to_owned);
    let existing = match &uid {
        Some(u) => {
            let (ids, _) = cal.query(json!({"uid": u}), 5).await?;
            cal.events(&ids)
                .await?
                .into_iter()
                .find(|e| e["uid"].as_str() == Some(u.as_str()))
        }
        None => None,
    };
    let Some(old) = existing else {
        if cancelled {
            return Ok(
                json!({"kind": "event", "action": "skipped", "reason": "this is a cancellation of an event that is not in the calendar",
                "title": ev["title"]}),
            );
        }
        if method.as_deref() == Some("reply") {
            return Ok(
                json!({"kind": "event", "action": "skipped", "reason": "this is a reply to an invitation, not an event", "title": ev["title"]}),
            );
        }
        ev["calendarIds"] = json!({calendar_id: true});
        if ev.get("@type").is_none() {
            ev["@type"] = "Event".into();
        }
        let id = cal.create(ev).await?;
        return Ok(
            json!({"kind": "event", "action": "created", "event": event_view(&cal.event(&id).await?, names, false)}),
        );
    };
    let id = old["id"].as_str().unwrap_or_default().to_string();
    let (old_seq, new_seq) = (
        old["sequence"].as_u64().unwrap_or(0),
        ev["sequence"].as_u64().unwrap_or(0),
    );
    if new_seq < old_seq {
        return Ok(
            json!({"kind": "event", "action": "unchanged", "reason": "the calendar has a newer version of this event",
            "event": event_view(&old, names, false)}),
        );
    }
    if cancelled {
        if old["status"].as_str() == Some("cancelled") {
            return Ok(
                json!({"kind": "event", "action": "unchanged", "reason": "already cancelled", "event": event_view(&old, names, false)}),
            );
        }
        let mut patch = Map::new();
        patch.insert("status".into(), "cancelled".into());
        if new_seq > old_seq {
            patch.insert("sequence".into(), new_seq.into());
        }
        cal.update(&id, patch).await?;
        return Ok(json!({"kind": "event", "action": "cancelled",
            "note": "the event is kept, marked cancelled; delete it with delete_event if the user wants",
            "event": event_view(&cal.event(&id).await?, names, false)}));
    }
    let mut patch = diff(&old, &ev);
    // Keep the user's own reminders unless the new version or the call brings some.
    if reminders.is_none() && ev.get("alerts").is_none() {
        patch.remove("alerts");
        patch.remove("useDefaultAlerts");
    }
    if patch.is_empty() {
        return Ok(
            json!({"kind": "event", "action": "unchanged", "event": event_view(&old, names, false)}),
        );
    }
    let changed: Vec<String> = patch.keys().cloned().collect();
    cal.update(&id, patch).await?;
    Ok(
        json!({"kind": "event", "action": "updated", "changed": changed, "event": event_view(&cal.event(&id).await?, names, false)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        assert_eq!(kind_of("text/calendar", ""), Some(Kind::Calendar));
        assert_eq!(
            kind_of("application/octet-stream", "Booking.ICS"),
            Some(Kind::Calendar)
        );
        assert_eq!(kind_of("text/vcard", ""), Some(Kind::Contact));
        assert_eq!(kind_of("text/plain", "notes.txt"), None);
    }

    #[test]
    fn parts_in_structure() {
        let s = json!({"type": "multipart/mixed", "subParts": [
            {"type": "multipart/alternative", "subParts": [
                {"type": "text/plain", "blobId": "b1"},
                {"type": "text/calendar", "blobId": "b2"}]},
            {"type": "application/ics", "name": "invite.ics", "blobId": "b2"},
            {"type": "text/x-vcard", "name": "carol.vcf", "blobId": "b3"}]});
        let mut out = Vec::new();
        find_parts(&s, &mut out);
        assert_eq!(
            out.iter()
                .map(|p| (p.blob_id.as_str(), p.kind))
                .collect::<Vec<_>>(),
            vec![("b2", Kind::Calendar), ("b3", Kind::Contact)]
        );
    }

    #[test]
    fn private_copies() {
        let parsed = json!({"@type": "Event", "uid": "u1", "title": "Flight", "method": "request", "id": null,
            "participants": {"p": {}}, "organizerCalendarAddress": "mailto:x@y", "start": "2026-12-22T10:15:00", "isDraft": null});
        let (ev, method) = private_event(parsed);
        assert_eq!(method.as_deref(), Some("request"));
        assert!(
            ev.get("participants").is_none()
                && ev.get("id").is_none()
                && ev.get("method").is_none()
        );
        assert_eq!(ev["uid"], "u1");
        let old = json!({"id": "e", "uid": "u1", "title": "Flight", "start": "2026-12-22T09:00:00", "description": "old", "alerts": {"a": {}}});
        let p = diff(&old, &ev);
        assert_eq!(p.get("start"), Some(&json!("2026-12-22T10:15:00")));
        assert_eq!(p.get("description"), Some(&Value::Null));
        assert!(!p.contains_key("title") && !p.contains_key("uid") && !p.contains_key("alerts"));
        assert!(is_cancelled(&json!({"status": "cancelled"}), None));
        assert!(is_cancelled(&json!({}), Some("cancel")));
    }

    fn card(name: &str, emails: &[&str], numbers: &[&str]) -> Value {
        let entries = |field: &str, all: &[&str]| -> Map<String, Value> {
            let all = all.iter().enumerate();
            all.map(|(i, v)| (format!("k{i}"), json!({ field: v })))
                .collect()
        };
        let mut c = json!({"@type": "Card", "name": {"full": name}});
        if !emails.is_empty() {
            c["emails"] = entries("address", emails).into();
        }
        if !numbers.is_empty() {
            c["phones"] = entries("number", numbers).into();
        }
        c
    }

    #[test]
    fn known_contacts() {
        let mut known = Known::default();
        let mut frank = card("Frank Example", &["Frank@Example.org"], &["+47 911 22 333"]);
        frank["uid"] = "u1".into();
        known.add(&frank, 0);
        known.add(&card("Kari Nordmann", &[], &["+47 900 00 001"]), 1);
        known.add(&card("Granny", &[], &[]), 2);

        // By the UID, whatever else has changed.
        let mut moved = card("F. Example", &["frank@new.example"], &[]);
        moved["uid"] = "u1".into();
        assert_eq!(known.find(&moved), Some(0));
        // By an address, in any case.
        let again = card("Frank E", &["x@example.org", " frank@example.ORG"], &[]);
        assert_eq!(known.find(&again), Some(0));
        // A new address is news about somebody, not a contact to leave out.
        let other = card(
            "Frank Example",
            &["frank@home.example"],
            &["+47 911 22 333"],
        );
        assert_eq!(known.find(&other), None);
        // Without an address: by the name and a number, however it is written.
        let phone = card("kari nordmann", &[], &["22 33 44 55", "tel:+4790000001"]);
        assert_eq!(known.find(&phone), Some(1));
        let namesake = card("Kari Nordmann", &[], &["+47 900 00 002"]);
        assert_eq!(known.find(&namesake), None);
        assert_eq!(known.find(&card("Granny", &[], &[])), Some(2));
        // Two cards that name nobody may be two people.
        known.add(&card("", &[], &[]), 3);
        assert_eq!(known.find(&card("", &[], &[])), None);
    }

    #[test]
    fn batches_by_count_and_size() {
        let small = |n: usize| (0..n).map(|i| (i, json!({"n": i}))).collect::<Vec<_>>();
        let sizes = |b: Vec<Vec<(usize, Value)>>| b.iter().map(Vec::len).collect::<Vec<_>>();
        assert!(batches(vec![]).is_empty());
        assert_eq!(sizes(batches(small(BATCH))), [BATCH]);
        assert_eq!(sizes(batches(small(2 * BATCH + 1))), [BATCH, BATCH, 1]);
        // Photos: two of these fit in one call, and one over the limit goes alone.
        let photo = |n: usize| json!({"media": {"p": {"uri": "x".repeat(n)}}});
        let (half, whole) = (photo(BATCH_BYTES / 2 - 100), photo(BATCH_BYTES + 1));
        let cards = [&half, &half, &half, &whole, &half].into_iter().cloned();
        assert_eq!(sizes(batches(cards.enumerate().collect())), [2, 1, 1, 1]);
    }

    #[test]
    fn telling_what_became_of_them() {
        let who = |i: usize| json!({"id": format!("c{i}"), "name": format!("N{i}")});
        let few = told(vec![
            ("created", None, who(0)),
            ("exists", Some("there".into()), who(1)),
        ]);
        assert_eq!(
            few[0],
            json!({"kind": "contact", "action": "created", "contact": who(0)})
        );
        assert_eq!(few[1]["reason"], "there");
        let many = told(
            (0..SHOWN + 1)
                .map(|i| match i {
                    0 => ("exists", Some("there".into()), who(i)),
                    _ => ("created", None, who(i)),
                })
                .collect(),
        );
        assert_eq!(many.len(), 2);
        assert_eq!(
            many[0],
            json!({"kind": "contacts", "action": "exists", "count": 1, "names": ["N0"], "reason": "there"})
        );
        assert_eq!(many[1]["count"], SHOWN);
        assert_eq!(many[1]["names"][0], "N1");
    }
}
