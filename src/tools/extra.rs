//! Out-of-office reply (RFC 8621 VacationResponse) and filtering rules (RFC 9661 Sieve scripts).

use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    MailServer, Stop,
    accounts::MailContext,
    dialog::Dialog,
    json,
    read::{parse_date, utc_date},
    tool,
};
use crate::jmap::{self, Request, set_errors, types::*};

pub fn vacation_tool() -> Tool {
    tool::<VacationInput>(
        "vacation_response",
        "Read the automatic out-of-office reply, or change it when any of enabled, subject, text_body, from_date or to_date is given. Changes are confirmed by the user, since the reply is sent to everyone who writes.".into(),
        ToolAnnotations::with_title("Out-of-office reply").idempotent(true).destructive(false),
    )
}

pub fn sieve_tool() -> Tool {
    tool::<SieveInput>(
        "sieve_scripts",
        "Manage server-side filtering rules (Sieve scripts, RFC 9661): action list, get (id), put (name, content, optional id to replace, activate), activate (id), deactivate or delete (id). Changes require the user's explicit confirmation, since a rule can redirect or discard mail.".into(),
        ToolAnnotations::with_title("Filtering rules").destructive(true),
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VacationInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// Turn the automatic reply on or off
    #[serde(default)]
    pub enabled: Option<bool>,
    /// Subject of the reply
    #[serde(default)]
    pub subject: Option<String>,
    /// Plain-text body of the reply
    #[serde(default)]
    pub text_body: Option<String>,
    /// Start (YYYY-MM-DD or RFC 3339); empty string to clear
    #[serde(default)]
    pub from_date: Option<String>,
    /// End (YYYY-MM-DD or RFC 3339); empty string to clear
    #[serde(default)]
    pub to_date: Option<String>,
    /// Only when the client cannot ask the user itself: set it after the user explicitly approved the change
    #[serde(default)]
    pub confirm: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SieveInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
    /// list, get, put, activate, deactivate or delete
    pub action: String,
    /// Script id, for get, put (replace), activate and delete
    #[serde(default)]
    pub id: Option<String>,
    /// Script name, for put
    #[serde(default)]
    pub name: Option<String>,
    /// Sieve source, for put
    #[serde(default)]
    pub content: Option<String>,
    /// With put, make the script the active one
    #[serde(default)]
    pub activate: bool,
    /// Only when the client cannot ask the user itself: set it after the user explicitly approved the change
    #[serde(default)]
    pub confirm: bool,
}

impl MailContext {
    pub(super) async fn sieve_scripts(&self) -> anyhow::Result<Vec<SieveScript>> {
        let mut r = Request::new();
        let gid = r.invoke("SieveScript/get", json!({"accountId": self.id}));
        Ok(self
            .c()
            .call(r)
            .await?
            .get::<GetResponse<SieveScript>>(&gid)?
            .list)
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "<cleared>".into(),
        other => other.to_string(),
    }
}

impl MailServer {
    pub(super) async fn vacation(
        &self,
        d: &mut Dialog<'_>,
        input: VacationInput,
    ) -> Result<CallToolResult, Stop> {
        let m = self.mail(d, input.account.as_deref()).await?;
        if !m.c().has_capability(jmap::CAP_VACATION).await {
            return Err(Stop::msg("this account does not support automatic replies"));
        }
        let mut patch = Map::new();
        if let Some(e) = input.enabled {
            patch.insert("isEnabled".into(), e.into());
        }
        if let Some(s) = &input.subject {
            patch.insert("subject".into(), s.clone().into());
        }
        if let Some(t) = &input.text_body {
            patch.insert("textBody".into(), t.clone().into());
        }
        for (name, v) in [("fromDate", &input.from_date), ("toDate", &input.to_date)] {
            match v.as_deref() {
                None => {}
                Some("") => {
                    patch.insert(name.into(), Value::Null);
                }
                Some(s) => {
                    patch.insert(name.into(), utc_date(&parse_date(s)?).into());
                }
            }
        }
        if !patch.is_empty() {
            let mut keys: Vec<&String> = patch.keys().collect();
            keys.sort();
            let lines: Vec<String> = keys
                .iter()
                .map(|k| format!("{k}: {}", display(&patch[*k])))
                .collect();
            let msg = format!(
                "Change the automatic reply of {}? It is sent to everyone who writes to you.\n{}",
                m.acct.email,
                lines.join("\n")
            );
            d.confirm_or_arg(
                "confirm_vacation",
                &msg,
                input.confirm,
                "Changing the automatic reply",
            )
            .await?;
        }
        let mut r = Request::new();
        let sid = (!patch.is_empty()).then(|| {
            r.invoke(
                "VacationResponse/set",
                json!({"accountId": m.id, "update": {"singleton": patch}}),
            )
        });
        let gid = r.invoke(
            "VacationResponse/get",
            json!({"accountId": m.id, "ids": ["singleton"]}),
        );
        let resp = m.c().call(r).await?;
        if let Some(sid) = sid {
            let set: SetResponse = resp.get(&sid)?;
            if let Some(e) = set_errors([&set.not_updated]) {
                return Err(Stop::msg(e));
            }
        }
        let g: GetResponse<VacationResponse> = resp.get(&gid)?;
        let v = g
            .list
            .first()
            .ok_or_else(|| Stop::msg("the server returned no vacation response"))?;
        let mut out = json!({"account": m.acct.email, "enabled": v.is_enabled});
        if let Some(s) = &v.subject {
            out["subject"] = s.clone().into();
        }
        if let Some(t) = &v.text_body {
            out["text_body"] = t.clone().into();
        }
        if let Some(t) = &v.from_date {
            out["from_date"] = utc_date(t).into();
        }
        if let Some(t) = &v.to_date {
            out["to_date"] = utc_date(t).into();
        }
        json(&out)
    }

    pub(super) async fn sieve(
        &self,
        d: &mut Dialog<'_>,
        input: SieveInput,
    ) -> Result<CallToolResult, Stop> {
        let m = self.mail(d, input.account.as_deref()).await?;
        if !m.c().has_capability(jmap::CAP_SIEVE).await {
            return Err(Stop::msg("this account does not support Sieve scripts"));
        }
        let scripts = m.sieve_scripts().await?;
        let want_id = input.id.clone().unwrap_or_default();
        let find = || -> Result<&SieveScript, Stop> {
            scripts
                .iter()
                .find(|s| s.id == want_id)
                .ok_or_else(|| Stop::msg(format!("unknown script {want_id:?}")))
        };
        let name_of = |s: &SieveScript| s.name.clone().unwrap_or_default();
        let action = input.action.to_ascii_lowercase();
        match action.as_str() {
            "list" => {
                let out: Vec<Value> = scripts
                    .iter()
                    .map(|s| json!({"id": s.id, "name": name_of(s), "active": s.is_active}))
                    .collect();
                return json(&json!({"account": m.acct.email, "scripts": out}));
            }
            "get" => {
                let s = find()?;
                let content = m.sieve_content(s).await?;
                return json(
                    &json!({"id": s.id, "name": name_of(s), "active": s.is_active, "content": content}),
                );
            }
            "put" | "activate" | "deactivate" | "delete" => {}
            _ => return Err(Stop::msg(format!("unknown action {:?}", input.action))),
        }

        let mut set = Map::new();
        set.insert("accountId".into(), m.id.clone().into());
        let content = input.content.clone().unwrap_or_default();
        let name = input.name.clone().unwrap_or_default();
        let msg = match action.as_str() {
            "put" => {
                if content.is_empty() || (name.is_empty() && want_id.is_empty()) {
                    return Err(Stop::msg(
                        "put needs content and a name (or the id of the script to replace)",
                    ));
                }
                if !want_id.is_empty() {
                    find()?;
                }
                format!(
                    "Save the Sieve script {name:?} on {}{}?\n\n{content}",
                    m.acct.email,
                    if input.activate {
                        " and make it active"
                    } else {
                        ""
                    }
                )
            }
            "activate" => {
                let s = find()?;
                set.insert("onSuccessActivateScript".into(), s.id.clone().into());
                format!(
                    "Activate the Sieve script {:?} on {}?",
                    name_of(s),
                    m.acct.email
                )
            }
            "deactivate" => {
                set.insert("onSuccessDeactivateScript".into(), true.into());
                format!("Deactivate the active Sieve script on {}?", m.acct.email)
            }
            _ => {
                let s = find()?;
                set.insert("destroy".into(), json!([s.id]));
                format!(
                    "Delete the Sieve script {:?} from {}? This cannot be undone.",
                    name_of(s),
                    m.acct.email
                )
            }
        };
        d.confirm_or_arg(
            "confirm_sieve",
            &msg,
            input.confirm,
            "Changing filtering rules",
        )
        .await?;

        if action == "put" {
            let id = m
                .save_sieve(
                    (!want_id.is_empty()).then_some(want_id.as_str()),
                    &name,
                    content,
                    input.activate,
                )
                .await?;
            return json(&json!({"done": action, "id": id}));
        }
        let mut r = Request::new();
        let sid = r.invoke("SieveScript/set", Value::Object(set));
        let out: SetResponse = m.c().call(r).await?.get(&sid)?;
        if let Some(e) = set_errors([&out.not_created, &out.not_updated, &out.not_destroyed]) {
            return Err(Stop::msg(e));
        }
        json(&json!({"done": action}))
    }
}

impl MailContext {
    /// Validates a Sieve script, then saves it: a new script, or the script `id` replaced (its
    /// name kept when `name` is empty). Optionally makes it the active one. Returns its id.
    pub(super) async fn save_sieve(
        &self,
        id: Option<&str>,
        name: &str,
        content: String,
        activate: bool,
    ) -> Result<String, Stop> {
        let blob = self
            .c()
            .upload(&self.id, "application/sieve", content.into_bytes())
            .await?;
        let mut r = Request::new();
        let vid = r.invoke(
            "SieveScript/validate",
            json!({"accountId": self.id, "blobId": blob}),
        );
        let v: SieveValidateResponse = self.c().call(r).await?.get(&vid)?;
        if let Some(e) = v.error {
            return Err(Stop::msg(format!(
                "invalid Sieve script: {}",
                e.description.unwrap_or(e.kind)
            )));
        }
        let mut set = Map::new();
        set.insert("accountId".into(), self.id.clone().into());
        let target = match id {
            None => {
                set.insert(
                    "create".into(),
                    json!({"new": {"name": name, "blobId": blob}}),
                );
                "#new".to_string()
            }
            Some(id) => {
                let mut p = json!({"blobId": blob});
                if !name.is_empty() {
                    p["name"] = name.into();
                }
                set.insert("update".into(), json!({id: p}));
                id.to_string()
            }
        };
        if activate {
            set.insert("onSuccessActivateScript".into(), target.clone().into());
        }
        let mut r = Request::new();
        let sid = r.invoke("SieveScript/set", Value::Object(set));
        let out: SetResponse = self.c().call(r).await?.get(&sid)?;
        if let Some(e) = set_errors([&out.not_created, &out.not_updated]) {
            return Err(Stop::msg(e));
        }
        Ok(match out.created("new") {
            Some(c) => c.id.clone(),
            None => target,
        })
    }

    /// The text of a Sieve script.
    pub(super) async fn sieve_content(&self, s: &SieveScript) -> anyhow::Result<String> {
        let bytes = self
            .c()
            .download_bytes(
                &self.id,
                &s.blob_id,
                &format!("{}.sieve", s.name.clone().unwrap_or_default()),
                "application/sieve",
                1 << 20,
            )
            .await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}
