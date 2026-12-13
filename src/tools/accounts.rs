//! Accounts, identities and the account a call applies to.

use std::sync::Arc;

use rmcp::model::{CallToolResult, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Account, MailServer, Stop, dialog::Dialog, json, read_only, tool};
use crate::{
    jmap::{self, Client, Request, types::*},
    mailview,
};

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ListAccountsInput {
    /// Email address of a connected account to make the default
    #[serde(default)]
    pub set_default: Option<String>,
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct AccountInput {
    /// Email address of the connected account to use; defaults to the default account
    #[serde(default)]
    pub account: Option<String>,
}

pub fn list_accounts_tool() -> Tool {
    tool::<ListAccountsInput>(
        "list_accounts",
        "List the connected mail accounts and the default one. Pass set_default to change the default account.".into(),
        ToolAnnotations::with_title("List accounts").idempotent(true),
    )
}

pub fn list_identities_tool() -> Tool {
    tool::<AccountInput>(
        "list_identities",
        "List the sender identities (From addresses) available for drafting and sending.".into(),
        read_only("List identities"),
    )
}

/// The account plus the JMAP mail account id a tool works on.
pub struct MailContext {
    pub acct: Account,
    pub id: String,
}

impl MailContext {
    pub fn c(&self) -> &Arc<Client> {
        &self.acct.client
    }

    pub async fn identities(&self) -> anyhow::Result<Vec<Identity>> {
        if !self.c().has_capability(jmap::CAP_SUBMISSION).await {
            return Ok(vec![]);
        }
        let mut r = Request::new();
        let id = r.invoke("Identity/get", json!({"accountId": self.id}));
        let resp = self.c().call(r).await?;
        Ok(resp.get::<GetResponse<Identity>>(&id)?.list)
    }
}

impl MailServer {
    pub(super) async fn list_accounts(
        &self,
        d: &mut Dialog<'_>,
        input: ListAccountsInput,
    ) -> Result<CallToolResult, Stop> {
        let backend = &self.inner.backend;
        if let Some(e) = input.set_default.as_deref().filter(|e| !e.is_empty()) {
            backend
                .set_default(&d.user, e)
                .await
                .map_err(|_| Stop::msg(format!("unknown account {e:?}")))?;
        }
        let accts = backend.accounts(&d.user).await?;
        #[derive(Serialize)]
        struct View {
            email: String,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            default: bool,
        }
        let n = accts.len();
        let mut out: Vec<View> = accts
            .into_iter()
            .map(|a| View {
                email: a.email,
                default: a.is_default || n == 1,
            })
            .collect();
        out.sort_by(|a, b| a.email.cmp(&b.email));
        json(&json!({ "accounts": out }))
    }

    /// Resolves the account a call applies to.
    pub(super) async fn account(
        &self,
        d: &mut Dialog<'_>,
        name: Option<&str>,
    ) -> Result<Account, Stop> {
        let accts = self.inner.backend.accounts(&d.user).await?;
        if accts.is_empty() {
            return Err(Stop::msg(
                "no mail account is connected: sign in again through your MCP client",
            ));
        }
        let mut emails: Vec<String> = accts.iter().map(|a| a.email.clone()).collect();
        emails.sort();
        if let Some(name) = name.filter(|n| !n.is_empty()) {
            return accts
                .into_iter()
                .find(|a| a.email.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    Stop::msg(format!(
                        "unknown account {name:?}; connected accounts: {}",
                        emails.join(", ")
                    ))
                });
        }
        if accts.len() == 1 {
            return Ok(accts.into_iter().next().unwrap());
        }
        if let Some(a) = accts.iter().find(|a| a.is_default) {
            return Ok(a.clone());
        }
        let choice = match d
            .choose("account", "Several mail accounts are connected. Which one should be used (it becomes the default)?", &emails)
            .await
        {
            Err(Stop::NoElicitation) => {
                return Err(Stop::msg(format!(
                    "several accounts are connected ({}) and none is the default: pass \"account\", or set a default with list_accounts",
                    emails.join(", ")
                )));
            }
            other => other?,
        };
        self.inner.backend.set_default(&d.user, &choice).await?;
        accts
            .into_iter()
            .find(|a| a.email == choice)
            .ok_or_else(|| Stop::msg(format!("unknown account {choice:?}")))
    }

    pub(super) async fn mail(
        &self,
        d: &mut Dialog<'_>,
        name: Option<&str>,
    ) -> Result<MailContext, Stop> {
        let acct = self.account(d, name).await?;
        let id = acct.client.mail_account().await?;
        Ok(MailContext { acct, id })
    }

    pub(super) async fn list_identities(
        &self,
        d: &mut Dialog<'_>,
        input: AccountInput,
    ) -> Result<CallToolResult, Stop> {
        let m = self.mail(d, input.account.as_deref()).await?;
        let ids = m.identities().await?;
        let out: Vec<_> = ids
            .iter()
            .map(|i| {
                let mut v = json!({"id": i.id, "email": i.email});
                if !i.name.is_empty() {
                    v["name"] = i.name.clone().into();
                }
                let rt = mailview::addresses(i.reply_to.as_ref());
                if !rt.is_empty() {
                    v["reply_to"] = rt.into();
                }
                v
            })
            .collect();
        json(&json!({"account": m.acct.email, "identities": out}))
    }
}
