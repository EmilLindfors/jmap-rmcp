//! Calendars and events (JMAP Calendars, JSCalendar RFC 8984).
//!
//! Events are created with `sendSchedulingMessages: false` and without participants: nothing
//! this server does on a calendar sends a message to anyone.

use std::{collections::HashMap, sync::Arc};

use chrono::Utc;
use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Account, MailServer, Stop, dialog::Dialog, json, read_only, tool};
use crate::{
    jmap::{self, Client, Request, set_errors, types::GetResponse},
    jscal::{self, Dur, Start},
    mailview::truncate,
};

pub fn tools() -> Vec<Tool> {
    vec![
        tool::<ListCalendarsInput>(
            "list_calendars",
            "List the calendars of the account, with the default one.".into(),
            read_only("List calendars"),
        ),
        tool::<SearchEventsInput>(
            "search_events",
            format!(
                "Find calendar events in a time range (default: the next 30 days) and/or by text. Recurring events are listed once, with their recurrence. Text search can miss events changed in the last few seconds; time-range search does not.{}",
                super::UNTRUSTED_CAL
            ),
            read_only("Search events"),
        ),
        tool::<GetEventInput>(
            "get_event",
            format!("Get one calendar event in full.{}", super::UNTRUSTED_CAL),
            read_only("Get event"),
        ),
        tool::<CreateEventInput>(
            "create_event",
            "Add an event to a calendar, for example a flight, hotel stay or appointment found in an email. Give start as YYYY-MM-DD for an all-day event, or a local time YYYY-MM-DDTHH:MM with time_zone (IANA, e.g. Europe/Oslo); for a flight, give end in the arrival's local time with end_time_zone. Without time_zone a local time is floating (same clock time in every zone). An event with the same title and start is not created twice. No invitations are sent.".into(),
            ToolAnnotations::with_title("Create event").destructive(false).open_world(true),
        ),
        tool::<UpdateEventInput>(
            "update_event",
            "Change an event: only the fields given change. Changing start keeps the duration unless end or duration is given. Use an empty string to clear location, end_location or description, an empty list to clear reminders, and recurrence \"none\" to stop repeating.".into(),
            ToolAnnotations::with_title("Update event").destructive(false).idempotent(true).open_world(true),
        ),
        tool::<DeleteEventInput>(
            "delete_event",
            "Delete calendar events. Requires the user's explicit confirmation.".into(),
            ToolAnnotations::with_title("Delete events").destructive(true).open_world(true),
        ),
    ]
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ListCalendarsInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct SearchEventsInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Text in the title, description, location or participants
    #[serde(default)]
    pub text: Option<String>,
    /// Range start (YYYY-MM-DD or YYYY-MM-DDTHH:MM, in time_zone); default now, unless only text is given
    #[serde(default)]
    pub after: Option<String>,
    /// Range end (exclusive); default 30 days after the range start
    #[serde(default)]
    pub before: Option<String>,
    /// IANA time zone for after and before (default UTC)
    #[serde(default)]
    pub time_zone: Option<String>,
    /// Calendar name or id; default all calendars
    #[serde(default)]
    pub calendar: Option<String>,
    /// Maximum number of events (default 50, at most 200)
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetEventInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Event id (from search_events)
    pub id: String,
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct CreateEventInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Calendar name or id; default the default calendar
    #[serde(default)]
    pub calendar: Option<String>,
    /// Title, e.g. "Flight SK4035 Oslo → Bergen"
    pub title: String,
    /// YYYY-MM-DD (all-day), YYYY-MM-DDTHH:MM (local, in time_zone) or RFC 3339 with offset
    pub start: String,
    /// End, in the same forms; in end_time_zone when given. For all-day events, the last day (inclusive)
    #[serde(default)]
    pub end: Option<String>,
    /// Duration instead of end, ISO 8601 (PT1H30M, P2D); default 1 hour, or 1 day for all-day events
    #[serde(default)]
    pub duration: Option<String>,
    /// IANA time zone of the start, e.g. Europe/Oslo
    #[serde(default)]
    pub time_zone: Option<String>,
    /// IANA time zone of the end when it differs (arrival of a flight)
    #[serde(default)]
    pub end_time_zone: Option<String>,
    /// Location, e.g. "Oslo Airport (OSL)"
    #[serde(default)]
    pub location: Option<String>,
    /// Location at the end, e.g. the arrival airport
    #[serde(default)]
    pub end_location: Option<String>,
    /// Notes: booking reference, seat, terminal, links
    #[serde(default)]
    pub description: Option<String>,
    /// Reminders, in minutes before the start, e.g. [180, 30]
    #[serde(default)]
    pub reminders_minutes: Option<Vec<u32>>,
    /// Repeat: daily, weekly, monthly or yearly
    #[serde(default)]
    pub recurrence: Option<String>,
    /// busy (default) or free
    #[serde(default)]
    pub show_as: Option<String>,
    /// Create even when an event with the same title and start exists
    #[serde(default)]
    pub allow_duplicate: bool,
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct UpdateEventInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Event id
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// New start (same forms as create_event)
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub duration: Option<String>,
    /// IANA time zone of the start; alone, it moves the event to the same clock time in that zone
    #[serde(default)]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub end_time_zone: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub end_location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Replaces the reminders (minutes before the start); [] removes them
    #[serde(default)]
    pub reminders_minutes: Option<Vec<u32>>,
    /// daily, weekly, monthly, yearly or none
    #[serde(default)]
    pub recurrence: Option<String>,
    /// busy or free
    #[serde(default)]
    pub show_as: Option<String>,
    /// Move to this calendar (name or id)
    #[serde(default)]
    pub calendar: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteEventInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Event ids
    pub ids: Vec<String>,
    /// Only when the client cannot ask the user itself: set it after the user explicitly approved the deletion
    #[serde(default)]
    pub confirm: bool,
}

/// A calendar account of a connected login.
pub struct CalContext {
    pub acct: Account,
    pub id: String,
}

#[derive(Debug, Clone)]
pub struct CalendarInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub time_zone: Option<String>,
    pub may_write: bool,
    pub color: Option<String>,
    pub description: Option<String>,
}

impl CalContext {
    pub fn c(&self) -> &Arc<Client> {
        &self.acct.client
    }

    pub async fn calendars(&self) -> anyhow::Result<Vec<CalendarInfo>> {
        let mut r = Request::new();
        let g = r.invoke("Calendar/get", json!({"accountId": self.id}));
        let list = self.c().call(r).await?.get::<GetResponse<Value>>(&g)?.list;
        Ok(list
            .iter()
            .map(|c| {
                let rights = &c["myRights"];
                CalendarInfo {
                    id: str_of(c, "id"),
                    name: str_of(c, "name"),
                    is_default: c["isDefault"].as_bool().unwrap_or(false),
                    time_zone: c["timeZone"].as_str().map(str::to_owned),
                    may_write: rights.is_null()
                        || rights["mayWriteAll"].as_bool().unwrap_or(false)
                        || rights["mayWriteOwn"].as_bool().unwrap_or(false),
                    color: c["color"].as_str().map(str::to_owned),
                    description: c["description"]
                        .as_str()
                        .filter(|d| !d.is_empty())
                        .map(str::to_owned),
                }
            })
            .collect())
    }

    /// Finds a calendar by id or name; without one, the default (or only writable) calendar.
    pub async fn calendar(&self, name: Option<&str>) -> Result<CalendarInfo, Stop> {
        let cals = self.calendars().await?;
        let names = || {
            cals.iter()
                .map(|c| c.name.clone())
                .collect::<Vec<_>>()
                .join(", ")
        };
        if let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) {
            return cals
                .iter()
                .find(|c| c.id == n)
                .or_else(|| cals.iter().find(|c| c.name.eq_ignore_ascii_case(n)))
                .cloned()
                .ok_or_else(|| {
                    Stop::msg(format!("unknown calendar {n:?}; calendars: {}", names()))
                });
        }
        cals.iter()
            .find(|c| c.is_default && c.may_write)
            .or_else(|| cals.iter().find(|c| c.may_write))
            .cloned()
            .ok_or_else(|| Stop::msg("this account has no writable calendar"))
    }

    pub async fn events(&self, ids: &[String]) -> anyhow::Result<Vec<Value>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let mut r = Request::new();
        let g = r.invoke(
            "CalendarEvent/get",
            json!({"accountId": self.id, "ids": ids}),
        );
        Ok(self.c().call(r).await?.get::<GetResponse<Value>>(&g)?.list)
    }

    pub async fn event(&self, id: &str) -> Result<Value, Stop> {
        self.events(&[id.to_string()])
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| Stop::msg(format!("event {id} not found")))
    }

    pub async fn query(
        &self,
        filter: Value,
        limit: usize,
    ) -> anyhow::Result<(Vec<String>, Option<u64>)> {
        let mut r = Request::new();
        let q = r.invoke(
            "CalendarEvent/query",
            json!({"accountId": self.id, "filter": filter, "sort": [{"property": "start"}], "limit": limit, "calculateTotal": true}),
        );
        let resp = self.c().call(r).await?.get::<Value>(&q)?;
        let ids = resp["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i.as_str().map(str::to_owned))
            .collect();
        Ok((ids, resp["total"].as_u64()))
    }

    /// Creates an event and returns its id.
    pub async fn create(&self, ev: Value) -> Result<String, Stop> {
        let mut r = Request::new();
        let s = r.invoke(
            "CalendarEvent/set",
            json!({"accountId": self.id, "create": {"e": ev}, "sendSchedulingMessages": false}),
        );
        let resp = self.c().call(r).await?.get::<Value>(&s)?;
        if let Some(id) = resp["created"]["e"]["id"].as_str() {
            return Ok(id.to_string());
        }
        Err(Stop::msg(format!(
            "the server refused the event: {}",
            set_error_text(&resp["notCreated"]["e"])
        )))
    }

    pub async fn update(&self, id: &str, patch: Map<String, Value>) -> Result<(), Stop> {
        let mut r = Request::new();
        let s = r.invoke(
            "CalendarEvent/set",
            json!({"accountId": self.id, "update": {id: patch}, "sendSchedulingMessages": false}),
        );
        let resp = self.c().call(r).await?.get::<Value>(&s)?;
        if resp["updated"].get(id).is_some() {
            return Ok(());
        }
        Err(Stop::msg(format!(
            "the server refused the change: {}",
            set_error_text(&resp["notUpdated"][id])
        )))
    }
}

fn str_of(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_string()
}

pub fn set_error_text(e: &Value) -> String {
    let t = e["type"].as_str().unwrap_or("error");
    match (e["description"].as_str(), e["properties"].as_array()) {
        (Some(d), _) => format!("{t}: {d}"),
        (None, Some(p)) => format!(
            "{t}: {}",
            p.iter()
                .filter_map(|x| x.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => t.to_string(),
    }
}

/// The start of an event, as stored.
pub fn event_start(ev: &Value) -> Option<Start> {
    let local =
        chrono::NaiveDateTime::parse_from_str(ev["start"].as_str()?, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some(Start {
        local,
        time_zone: ev["timeZone"].as_str().map(str::to_owned),
        all_day: ev["showWithoutTime"].as_bool().unwrap_or(false),
    })
}

/// The time zone of the end: `endTimeZone` (JSCalendar bis, set by Stalwart when parsing an
/// iCalendar DTEND in another zone), or a location relative to the end with a time zone (RFC 8984).
fn end_zone(ev: &Value) -> Option<String> {
    if let Some(z) = ev["endTimeZone"].as_str() {
        return Some(z.to_owned());
    }
    ev["locations"].as_object()?.values().find_map(|l| {
        (l["relativeTo"].as_str() == Some("end"))
            .then(|| l["timeZone"].as_str().map(str::to_owned))
            .flatten()
    })
}

fn recurrence_text(ev: &Value) -> Option<String> {
    let rules = ev["recurrenceRules"].as_array()?;
    let parts: Vec<String> = rules
        .iter()
        .map(|r| {
            let mut s = r["frequency"].as_str().unwrap_or("custom").to_string();
            if let Some(i) = r["interval"].as_u64().filter(|i| *i > 1) {
                s = format!("every {i} ({s})");
            }
            if let Some(c) = r["count"].as_u64() {
                s.push_str(&format!(", {c} times"));
            }
            if let Some(u) = r["until"].as_str() {
                s.push_str(&format!(", until {}", jscal::display_local(u, false)));
            }
            s
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("; "))
}

fn reminders(ev: &Value) -> Vec<i64> {
    let mut out: Vec<i64> = ev["alerts"]
        .as_object()
        .into_iter()
        .flat_map(|a| a.values())
        .filter_map(|a| {
            let t = &a["trigger"];
            if t["@type"].as_str() == Some("OffsetTrigger")
                && t["relativeTo"].as_str().unwrap_or("start") == "start"
            {
                let d = jscal::parse_duration(t["offset"].as_str()?)?;
                Some(-(d.days * 1440 + d.seconds / 60))
            } else {
                None
            }
        })
        .collect();
    out.sort_unstable_by(|a, b| b.cmp(a));
    out
}

/// A compact view of an event for the assistant.
pub fn event_view(ev: &Value, cals: &HashMap<String, String>, full: bool) -> Value {
    let mut v = json!({"id": ev["id"], "title": ev["title"].as_str().unwrap_or("(no title)")});
    let start = event_start(ev);
    if let Some(s) = &start {
        v["start"] = jscal::display_local(&s.local_string(), s.all_day).into();
        if s.all_day {
            v["all_day"] = true.into();
        }
        match &s.time_zone {
            Some(z) => v["time_zone"] = z.clone().into(),
            None if !s.all_day => v["time_zone"] = "floating".into(),
            None => {}
        }
        let d = ev["duration"]
            .as_str()
            .and_then(jscal::parse_duration)
            .unwrap_or_default();
        if s.all_day {
            let days = d.days.max(1);
            if days > 1 {
                v["end"] = (s.local.date() + chrono::Duration::days(days - 1))
                    .format("%Y-%m-%d")
                    .to_string()
                    .into();
            }
        } else {
            let ez = end_zone(ev);
            let end = jscal::end_local(s, d, ez.as_deref());
            v["end"] = jscal::display_local(&jscal::local_string(&end), false).into();
            if let Some(z) = ez.filter(|z| Some(z) != s.time_zone.as_ref()) {
                v["end_time_zone"] = z.into();
            }
            if let Some(u) = s.utc() {
                v["start_utc"] = jscal::utc_string(&u).into();
            }
        }
        if let Some(d) = ev["duration"].as_str() {
            v["duration"] = d.into();
        }
    }
    let mut places: Vec<&Value> = ev["locations"]
        .as_object()
        .into_iter()
        .flat_map(|l| l.values())
        .collect();
    places.sort_by_key(|l| l["relativeTo"].as_str() == Some("end"));
    let locs: Vec<String> = places
        .into_iter()
        .filter_map(|l| {
            let name = l["name"].as_str().filter(|n| !n.is_empty())?;
            Some(match l["relativeTo"].as_str() {
                Some("end") => format!("{name} (end)"),
                _ => name.to_string(),
            })
        })
        .collect();
    if !locs.is_empty() {
        v["location"] = locs.join("; ").into();
    }
    let virt: Vec<&str> = ev["virtualLocations"]
        .as_object()
        .into_iter()
        .flat_map(|l| l.values())
        .filter_map(|l| l["uri"].as_str())
        .collect();
    if !virt.is_empty() {
        v["online"] = json!(virt);
    }
    if let Some(desc) = ev["description"].as_str().filter(|d| !d.trim().is_empty()) {
        let (d, cut) = truncate(desc.trim(), if full { 20_000 } else { 300 });
        v["description"] = d.into();
        if cut {
            v["description_truncated"] = true.into();
        }
    }
    let names: Vec<String> = ev["calendarIds"]
        .as_object()
        .into_iter()
        .flat_map(|c| c.keys())
        .map(|id| cals.get(id).cloned().unwrap_or_else(|| id.clone()))
        .collect();
    if !names.is_empty() {
        v["calendars"] = json!(names);
    }
    if let Some(r) = recurrence_text(ev) {
        v["recurrence"] = r.into();
    }
    let rem = reminders(ev);
    if !rem.is_empty() {
        v["reminders_minutes"] = json!(rem);
    }
    if let Some(st) = ev["status"].as_str().filter(|s| *s != "confirmed") {
        v["status"] = st.into();
    }
    if ev["freeBusyStatus"].as_str() == Some("free") {
        v["show_as"] = "free".into();
    }
    if full {
        let parts: Vec<String> = ev["participants"]
            .as_object()
            .into_iter()
            .flat_map(|p| p.values())
            .map(|p| {
                let name = p["name"].as_str().unwrap_or_default();
                let addr = p["email"]
                    .as_str()
                    .or_else(|| {
                        p["calendarAddress"]
                            .as_str()
                            .map(|a| a.trim_start_matches("mailto:"))
                    })
                    .unwrap_or_default();
                match (name.is_empty(), addr.is_empty()) {
                    (false, false) => format!("{name} <{addr}>"),
                    (true, _) => addr.to_string(),
                    (_, true) => name.to_string(),
                }
            })
            .collect();
        if !parts.is_empty() {
            v["participants"] = json!(parts);
        }
        if let Some(u) = ev["uid"].as_str() {
            v["uid"] = u.into();
        }
        let links: Vec<&str> = ev["links"]
            .as_object()
            .into_iter()
            .flat_map(|l| l.values())
            .filter_map(|l| l["href"].as_str())
            .collect();
        if !links.is_empty() {
            v["links"] = json!(links);
        }
    }
    v
}

pub fn alerts_value(minutes: &[u32]) -> Value {
    let mut m = Map::new();
    for (i, n) in minutes.iter().enumerate() {
        let offset = if *n == 0 {
            "PT0S".to_string()
        } else {
            format!(
                "-{}",
                jscal::format_duration(Dur {
                    days: 0,
                    seconds: *n as i64 * 60
                })
            )
        };
        m.insert(
            format!("a{}", i + 1),
            json!({"@type": "Alert", "action": "display", "trigger": {"@type": "OffsetTrigger", "offset": offset, "relativeTo": "start"}}),
        );
    }
    Value::Object(m)
}

fn recurrence(r: &str) -> Result<Value, Stop> {
    match r.trim().to_ascii_lowercase().as_str() {
        "" | "none" => Ok(Value::Null),
        f @ ("daily" | "weekly" | "monthly" | "yearly") => {
            Ok(json!([{"@type": "RecurrenceRule", "frequency": f}]))
        }
        other => Err(Stop::msg(format!(
            "unknown recurrence {other:?}: use daily, weekly, monthly, yearly or none"
        ))),
    }
}

fn show_as(s: &str) -> Result<&'static str, Stop> {
    match s.trim().to_ascii_lowercase().as_str() {
        "busy" | "" => Ok("busy"),
        "free" => Ok("free"),
        other => Err(Stop::msg(format!(
            "show_as must be busy or free, not {other:?}"
        ))),
    }
}

fn when(s: &str, field: &str) -> Result<jscal::When, Stop> {
    jscal::parse_when(s).ok_or_else(|| {
        Stop::msg(format!("invalid {field} {s:?}: use YYYY-MM-DD, YYYY-MM-DDTHH:MM or an RFC 3339 time with offset"))
    })
}

/// The duration from an end input (in `end_zone`, else the start's zone) or a duration input.
fn duration_of(
    start: &Start,
    end: Option<&str>,
    duration: Option<&str>,
    end_zone: Option<&str>,
) -> Result<Option<Dur>, Stop> {
    if let Some(e) = end.filter(|e| !e.trim().is_empty()) {
        let w = when(e, "end")?;
        let zone = end_zone.or(start.time_zone.as_deref());
        let mut end = jscal::resolve(&w, zone)?;
        if start.all_day && !end.all_day {
            return Err(Stop::msg(
                "an all-day event needs end as a date (YYYY-MM-DD)",
            ));
        }
        if !start.all_day && end.all_day {
            end = Start {
                local: end.local,
                time_zone: end.time_zone,
                all_day: false,
            };
        }
        // A floating end next to a zoned start is read in the start's zone.
        if end.time_zone.is_none() && !start.all_day {
            end.time_zone = start.time_zone.clone();
        }
        return Ok(Some(jscal::between(start, &end)?));
    }
    if let Some(d) = duration.filter(|d| !d.trim().is_empty()) {
        let d = jscal::parse_duration(d)
            .filter(|d| d.days >= 0 && d.seconds >= 0)
            .ok_or_else(|| {
                Stop::msg(format!(
                    "invalid duration {d:?}: use ISO 8601 such as PT1H30M or P1D"
                ))
            })?;
        return Ok(Some(d));
    }
    Ok(None)
}

/// Builds the locations map: one place at the start, and the end's place and time zone.
fn locations(location: Option<&str>, end_location: Option<&str>, end_zone: Option<&str>) -> Value {
    let mut m = Map::new();
    if let Some(l) = location.map(str::trim).filter(|l| !l.is_empty()) {
        m.insert(
            "start".into(),
            json!({"@type": "Location", "name": l, "relativeTo": "start"}),
        );
    }
    let end_name = end_location.map(str::trim).filter(|l| !l.is_empty());
    if end_name.is_some() || end_zone.is_some() {
        let mut l = json!({"@type": "Location", "relativeTo": "end"});
        if let Some(n) = end_name {
            l["name"] = n.into();
        }
        if let Some(z) = end_zone {
            l["timeZone"] = z.into();
        }
        m.insert("end".into(), l);
    }
    Value::Object(m)
}

impl MailServer {
    pub(super) async fn cal(
        &self,
        d: &mut Dialog<'_>,
        account: Option<&str>,
    ) -> Result<CalContext, Stop> {
        let acct = self.account(d, account).await?;
        if !acct.client.has_capability(jmap::CAP_CALENDARS).await {
            return Err(Stop::msg(format!(
                "the account {} has no calendar (JMAP Calendars is not offered)",
                acct.email
            )));
        }
        let id = acct.client.primary_account(jmap::CAP_CALENDARS).await?;
        Ok(CalContext { acct, id })
    }

    pub(super) async fn list_calendars(
        &self,
        d: &mut Dialog<'_>,
        input: ListCalendarsInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let cals = c.calendars().await?;
        let out: Vec<Value> = cals
            .iter()
            .map(|c| {
                let mut v = json!({"id": c.id, "name": c.name});
                if c.is_default {
                    v["default"] = true.into();
                }
                if !c.may_write {
                    v["read_only"] = true.into();
                }
                if let Some(z) = &c.time_zone {
                    v["time_zone"] = z.clone().into();
                }
                if let Some(col) = &c.color {
                    v["color"] = col.clone().into();
                }
                if let Some(desc) = &c.description {
                    v["description"] = desc.clone().into();
                }
                v
            })
            .collect();
        json(&json!({"account": c.acct.email, "calendars": out}))
    }

    pub(super) async fn search_events(
        &self,
        d: &mut Dialog<'_>,
        input: SearchEventsInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let zone = input
            .time_zone
            .as_deref()
            .map(str::trim)
            .filter(|z| !z.is_empty());
        if let Some(z) = zone {
            jscal::tz(z)?;
        }
        let limit = input.limit.unwrap_or(50).clamp(1, 200);
        let text = input
            .text
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let mut filter = Map::new();
        let after = match input.after.as_deref().filter(|a| !a.trim().is_empty()) {
            Some(a) => Some(jscal::bound(a, zone)?),
            None if text.is_none() || input.before.is_some() => Some(Utc::now()),
            None => None,
        };
        let before = match input.before.as_deref().filter(|b| !b.trim().is_empty()) {
            Some(b) => Some(jscal::bound(b, zone)?),
            None => after.map(|a| a + chrono::Duration::days(30)),
        };
        if let (Some(a), Some(b)) = (after, before)
            && b <= a
        {
            return Err(Stop::msg("before must be later than after"));
        }
        if let Some(a) = after {
            filter.insert("after".into(), jscal::utc_string(&a).into());
        }
        if let Some(b) = before {
            filter.insert("before".into(), jscal::utc_string(&b).into());
        }
        if let Some(t) = text {
            filter.insert("text".into(), t.into());
        }
        let cals = c.calendars().await?;
        if let Some(name) = input.calendar.as_deref().filter(|n| !n.trim().is_empty()) {
            let cal = c.calendar(Some(name)).await?;
            filter.insert("inCalendars".into(), json!([cal.id]));
        }
        let (ids, total) = c.query(Value::Object(filter.clone()), limit).await?;
        let names: HashMap<String, String> = cals
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();
        let events = c.events(&ids).await?;
        let by_id: HashMap<&str, &Value> = events
            .iter()
            .filter_map(|e| Some((e["id"].as_str()?, e)))
            .collect();
        let out: Vec<Value> = ids
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .map(|e| event_view(e, &names, false))
            .collect();
        let mut res = json!({"account": c.acct.email, "events": out});
        if let Some(a) = filter.get("after") {
            res["after"] = a.clone();
        }
        if let Some(b) = filter.get("before") {
            res["before"] = b.clone();
        }
        if let Some(t) = total.filter(|t| *t as usize > out.len()) {
            res["total"] = t.into();
        }
        json(&res)
    }

    pub(super) async fn get_event(
        &self,
        d: &mut Dialog<'_>,
        input: GetEventInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let ev = c.event(&input.id).await?;
        let names: HashMap<String, String> = c
            .calendars()
            .await?
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        json(&event_view(&ev, &names, true))
    }

    pub(super) async fn create_event(
        &self,
        d: &mut Dialog<'_>,
        input: CreateEventInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let title = input.title.trim();
        if title.is_empty() {
            return Err(Stop::msg("title is required"));
        }
        let cal = c.calendar(input.calendar.as_deref()).await?;
        let zone = input
            .time_zone
            .as_deref()
            .map(str::trim)
            .filter(|z| !z.is_empty())
            .map(str::to_owned)
            .or(cal.time_zone.clone());
        let start = jscal::resolve(&when(&input.start, "start")?, zone.as_deref())?;
        let end_zone = input
            .end_time_zone
            .as_deref()
            .map(str::trim)
            .filter(|z| !z.is_empty());
        if let Some(z) = end_zone {
            jscal::tz(z)?;
            if start.time_zone.is_none() {
                return Err(Stop::msg(
                    "end_time_zone needs time_zone (or an absolute start) too",
                ));
            }
        }
        let dur = duration_of(
            &start,
            input.end.as_deref(),
            input.duration.as_deref(),
            end_zone,
        )?
        .unwrap_or(if start.all_day {
            Dur {
                days: 1,
                seconds: 0,
            }
        } else {
            Dur {
                days: 0,
                seconds: 3600,
            }
        });

        if !input.allow_duplicate
            && let Some(dup) = find_duplicate(&c, title, &start).await?
        {
            let names: HashMap<String, String> = c
                .calendars()
                .await?
                .into_iter()
                .map(|c| (c.id, c.name))
                .collect();
            return json(&json!({
                "created": false,
                "reason": "an event with the same title and start already exists; pass allow_duplicate to create another",
                "event": event_view(&dup, &names, false),
            }));
        }

        let mut ev = json!({
            "@type": "Event",
            "calendarIds": {cal.id.clone(): true},
            "title": title,
            "start": start.local_string(),
            "duration": jscal::format_duration(dur),
        });
        if let Some(z) = &start.time_zone {
            ev["timeZone"] = z.clone().into();
        }
        if start.all_day {
            ev["showWithoutTime"] = true.into();
        }
        let locs = locations(
            input.location.as_deref(),
            input.end_location.as_deref(),
            end_zone,
        );
        if locs.as_object().is_some_and(|m| !m.is_empty()) {
            ev["locations"] = locs;
        }
        if let Some(desc) = input
            .description
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            ev["description"] = desc.into();
        }
        if let Some(m) = input.reminders_minutes.as_deref().filter(|m| !m.is_empty()) {
            ev["alerts"] = alerts_value(m);
            ev["useDefaultAlerts"] = false.into();
        }
        if let Some(r) = input.recurrence.as_deref() {
            let rules = recurrence(r)?;
            if !rules.is_null() {
                ev["recurrenceRules"] = rules;
            }
        }
        if let Some(s) = input.show_as.as_deref() {
            ev["freeBusyStatus"] = show_as(s)?.into();
        }
        let id = c.create(ev).await?;
        let created = c.event(&id).await?;
        let names: HashMap<String, String> = [(cal.id.clone(), cal.name.clone())].into();
        let mut out = json!({"created": true, "account": c.acct.email, "event": event_view(&created, &names, false)});
        if start.time_zone.is_none() && !start.all_day {
            out["note"] =
                "no time zone was given: the event is floating (same clock time in every zone)"
                    .into();
        }
        json(&out)
    }

    pub(super) async fn update_event(
        &self,
        d: &mut Dialog<'_>,
        input: UpdateEventInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        let ev = c.event(&input.id).await?;
        let mut patch = Map::new();
        if let Some(t) = &input.title {
            if t.trim().is_empty() {
                return Err(Stop::msg("the title cannot be empty"));
            }
            patch.insert("title".into(), t.trim().into());
        }
        let old_start = event_start(&ev)
            .ok_or_else(|| Stop::msg("this event has no start that can be changed"))?;
        let zone = input
            .time_zone
            .as_deref()
            .map(str::trim)
            .filter(|z| !z.is_empty());
        let mut start = old_start.clone();
        if let Some(s) = input.start.as_deref().filter(|s| !s.trim().is_empty()) {
            start = jscal::resolve(&when(s, "start")?, zone.or(old_start.time_zone.as_deref()))?;
        } else if let Some(z) = zone {
            jscal::tz(z)?;
            if !start.all_day {
                start.time_zone = Some(z.to_owned());
            }
        }
        if start != old_start {
            patch.insert("start".into(), start.local_string().into());
            patch.insert(
                "timeZone".into(),
                start
                    .time_zone
                    .clone()
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
            patch.insert("showWithoutTime".into(), start.all_day.into());
        }
        let old_end_zone = end_zone(&ev);
        let new_end_zone = match input.end_time_zone.as_deref().map(str::trim) {
            Some("") => None,
            Some(z) => {
                jscal::tz(z)?;
                Some(z.to_owned())
            }
            None => old_end_zone.clone(),
        };
        match duration_of(
            &start,
            input.end.as_deref(),
            input.duration.as_deref(),
            new_end_zone.as_deref(),
        )? {
            Some(dur) => {
                patch.insert("duration".into(), jscal::format_duration(dur).into());
            }
            None if start.all_day != old_start.all_day => {
                let dur = if start.all_day {
                    Dur {
                        days: 1,
                        seconds: 0,
                    }
                } else {
                    Dur {
                        days: 0,
                        seconds: 3600,
                    }
                };
                patch.insert("duration".into(), jscal::format_duration(dur).into());
            }
            None => {}
        }
        if new_end_zone != old_end_zone && ev["endTimeZone"].is_string() {
            patch.insert(
                "endTimeZone".into(),
                new_end_zone.clone().map(Value::from).unwrap_or(Value::Null),
            );
        }
        if input.location.is_some() || input.end_location.is_some() || new_end_zone != old_end_zone
        {
            let old = ev["locations"].as_object().cloned().unwrap_or_default();
            let old_name = |end: bool| {
                old.values()
                    .find(|l| (l["relativeTo"].as_str() == Some("end")) == end)
                    .and_then(|l| l["name"].as_str().map(str::to_owned))
            };
            let start_name = input.location.clone().or_else(|| old_name(false));
            let end_name = input.end_location.clone().or_else(|| old_name(true));
            let mut locs = locations(
                start_name.as_deref(),
                end_name.as_deref(),
                new_end_zone.as_deref(),
            );
            // Keep extra places (imported events can have several) unless the start place changed.
            if input.location.is_none() {
                let m = locs.as_object_mut().unwrap();
                let mut kept_first = false;
                for (k, l) in &old {
                    if l["relativeTo"].as_str() == Some("end") {
                        continue;
                    }
                    if !kept_first {
                        kept_first = true;
                        if m.contains_key("start") {
                            continue;
                        }
                    }
                    m.insert(k.clone(), l.clone());
                }
            }
            patch.insert(
                "locations".into(),
                if locs.as_object().unwrap().is_empty() {
                    Value::Null
                } else {
                    locs
                },
            );
        }
        if let Some(desc) = &input.description {
            patch.insert("description".into(), desc.trim().into());
        }
        if let Some(m) = &input.reminders_minutes {
            patch.insert(
                "alerts".into(),
                if m.is_empty() {
                    Value::Null
                } else {
                    alerts_value(m)
                },
            );
            patch.insert("useDefaultAlerts".into(), false.into());
        }
        if let Some(r) = &input.recurrence {
            patch.insert("recurrenceRules".into(), recurrence(r)?);
        }
        if let Some(s) = &input.show_as {
            patch.insert("freeBusyStatus".into(), show_as(s)?.into());
        }
        if let Some(name) = input.calendar.as_deref().filter(|n| !n.trim().is_empty()) {
            let cal = c.calendar(Some(name)).await?;
            patch.insert("calendarIds".into(), json!({cal.id: true}));
        }
        if patch.is_empty() {
            return Err(Stop::msg("nothing to change: give at least one field"));
        }
        c.update(&input.id, patch).await?;
        let names: HashMap<String, String> = c
            .calendars()
            .await?
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        json(
            &json!({"updated": true, "event": event_view(&c.event(&input.id).await?, &names, false)}),
        )
    }

    pub(super) async fn delete_event(
        &self,
        d: &mut Dialog<'_>,
        input: DeleteEventInput,
    ) -> Result<CallToolResult, Stop> {
        let c = self.cal(d, input.account.as_deref()).await?;
        if input.ids.is_empty() {
            return Err(Stop::msg("ids is required"));
        }
        let events = c.events(&input.ids).await?;
        if events.is_empty() {
            return Err(Stop::msg("none of these events exist"));
        }
        let names: HashMap<String, String> = c
            .calendars()
            .await?
            .into_iter()
            .map(|c| (c.id, c.name))
            .collect();
        let lines: Vec<String> = events
            .iter()
            .map(|e| {
                let v = event_view(e, &names, false);
                format!(
                    "- \"{}\" {}",
                    v["title"].as_str().unwrap_or_default(),
                    v["start"].as_str().unwrap_or_default()
                )
            })
            .collect();
        let msg = format!(
            "Delete {} event(s) from the calendar of {}?\n{}",
            events.len(),
            c.acct.email,
            lines.join("\n")
        );
        d.confirm_or_arg(
            "confirm_delete_event",
            &msg,
            input.confirm,
            "Deleting events",
        )
        .await?;
        let ids: Vec<&str> = events.iter().filter_map(|e| e["id"].as_str()).collect();
        let mut r = Request::new();
        let s = r.invoke(
            "CalendarEvent/set",
            json!({"accountId": c.id, "destroy": ids, "sendSchedulingMessages": false}),
        );
        let resp = c.c().call(r).await?;
        let raw = resp.get::<Value>(&s)?;
        let destroyed = raw["destroyed"].as_array().map_or(0, |a| a.len());
        let failed: Option<HashMap<String, jmap::types::SetError>> =
            serde_json::from_value(raw["notDestroyed"].clone()).unwrap_or_default();
        if let Some(e) = set_errors([&failed]) {
            return Err(Stop::msg(format!("{destroyed} deleted; failed: {e}")));
        }
        json(&json!({"destroyed": destroyed}))
    }
}

/// An existing event with the same title starting at the same time.
async fn find_duplicate(
    c: &CalContext,
    title: &str,
    start: &Start,
) -> anyhow::Result<Option<Value>> {
    let center = start
        .utc()
        .unwrap_or_else(|| chrono::TimeZone::from_utc_datetime(&Utc, &start.local));
    // Floating and all-day times can sit anywhere within a day of UTC.
    let margin = if start.time_zone.is_some() {
        chrono::Duration::minutes(1)
    } else {
        chrono::Duration::hours(15)
    };
    let filter = json!({
        "after": jscal::utc_string(&(center - margin)),
        "before": jscal::utc_string(&(center + margin + chrono::Duration::seconds(1))),
    });
    let (ids, _) = c.query(filter, 50).await?;
    let want = start.local_string();
    Ok(c.events(&ids).await?.into_iter().find(|e| {
        e["title"]
            .as_str()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case(title))
            && event_start(e).is_some_and(|s| {
                s.local_string() == want || (s.utc().is_some() && s.utc() == start.utc())
            })
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views() {
        let ev = json!({
            "id": "b", "title": "Flight", "start": "2026-12-22T10:15:00", "timeZone": "Europe/Oslo", "duration": "PT2H40M",
            "calendarIds": {"c1": true},
            "locations": {"start": {"name": "OSL", "relativeTo": "start"}, "end": {"name": "LHR", "relativeTo": "end", "timeZone": "Europe/London"}},
            "alerts": {"a1": {"trigger": {"@type": "OffsetTrigger", "offset": "-PT3H"}}, "a2": {"trigger": {"@type": "OffsetTrigger", "offset": "-PT30M"}}},
            "recurrenceRules": null,
        });
        let names: HashMap<String, String> = [("c1".to_string(), "Personal".to_string())].into();
        let v = event_view(&ev, &names, false);
        assert_eq!(v["start"], "2026-12-22T10:15");
        assert_eq!(v["end"], "2026-12-22T11:55");
        assert_eq!(v["end_time_zone"], "Europe/London");
        assert_eq!(v["start_utc"], "2026-12-22T09:15:00Z");
        assert_eq!(v["location"], "OSL; LHR (end)");
        assert_eq!(v["reminders_minutes"], json!([180, 30]));
        assert_eq!(v["calendars"], json!(["Personal"]));

        let bday = json!({"id": "x", "title": "Carol", "start": "2027-05-03T00:00:00", "showWithoutTime": true, "duration": "P1D",
            "recurrenceRules": [{"@type": "RecurrenceRule", "frequency": "yearly"}]});
        let v = event_view(&bday, &HashMap::new(), false);
        assert_eq!(
            (
                v["start"].as_str(),
                v["all_day"].as_bool(),
                v["recurrence"].as_str()
            ),
            (Some("2027-05-03"), Some(true), Some("yearly"))
        );
        assert!(v.get("end").is_none());
    }

    #[test]
    fn building() {
        assert_eq!(alerts_value(&[180])["a1"]["trigger"]["offset"], "-PT3H");
        assert_eq!(alerts_value(&[0])["a1"]["trigger"]["offset"], "PT0S");
        assert!(recurrence("none").ok().unwrap().is_null());
        assert!(recurrence("fortnightly").is_err());
        let l = locations(Some("OSL"), None, Some("Europe/London"));
        assert_eq!(l["end"]["timeZone"], "Europe/London");
        assert!(l["end"].get("name").is_none());
        let s = jscal::resolve(
            &jscal::parse_when("2026-12-22T10:15").unwrap(),
            Some("Europe/Oslo"),
        )
        .unwrap();
        assert_eq!(
            duration_of(&s, Some("2026-12-22T11:55"), None, Some("Europe/London"))
                .ok()
                .unwrap(),
            Some(Dur {
                days: 0,
                seconds: 9600
            })
        );
        assert!(duration_of(&s, Some("2026-12-22T09:00"), None, None).is_err());
        assert!(duration_of(&s, None, Some("-PT1H"), None).is_err());
    }
}
