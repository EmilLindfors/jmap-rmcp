//! Bridge state in SQLite, with secrets encrypted by AES-256-GCM.
//!
//! A 32-byte master key (in the data directory) derives every other key with HKDF-SHA256:
//! the database encryption key, the token hashing key, the attachment URL key and so on.
//! Issued tokens and codes are stored only as keyed hashes.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use anyhow::{Context, anyhow, bail};
use base64::{Engine, engine::general_purpose::STANDARD, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use rand::RngCore;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::Sha256;

use crate::mailauth::{MailToken, Meta, Registration};

const MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_code_family.sql"),
    include_str!("../migrations/003_checkpoints.sql"),
];

/// Errors callers act upon.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("not found")]
    NotFound,
    #[error("refresh token or code reuse")]
    TokenReuse,
}

pub fn is_not_found(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<StoreError>(), Some(StoreError::NotFound))
}

/// Derives purpose-specific keys from the master key.
#[derive(Clone)]
pub struct Keys {
    master: [u8; 32],
}

impl Keys {
    pub fn new(master: [u8; 32]) -> Self {
        Self { master }
    }

    /// Derives a 32-byte key for a purpose.
    pub fn key(&self, purpose: &str) -> [u8; 32] {
        let hk = hkdf::Hkdf::<Sha256>::new(None, &self.master);
        let mut out = [0u8; 32];
        hk.expand(format!("jmap-mcp {purpose}").as_bytes(), &mut out)
            .expect("32 bytes is a valid HKDF length");
        out
    }

    /// HMAC-SHA256 of data with a derived key, base64url.
    pub fn sign(&self, purpose: &str, data: &[u8]) -> String {
        let mut m =
            <Hmac<Sha256> as Mac>::new_from_slice(&self.key(purpose)).expect("any key length");
        m.update(data);
        URL_SAFE_NO_PAD.encode(m.finalize().into_bytes())
    }

    /// Verifies a signature produced by [`Keys::sign`] in constant time.
    pub fn verify(&self, purpose: &str, data: &[u8], sig: &str) -> bool {
        use subtle::ConstantTimeEq;
        self.sign(purpose, data)
            .as_bytes()
            .ct_eq(sig.as_bytes())
            .into()
    }
}

/// Loads the master key of dir, or generates it (mode 0600) on first start.
pub fn master_key(dir: &Path) -> anyhow::Result<([u8; 32], PathBuf)> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    let path = dir.join("master.key");
    match fs::read_to_string(&path) {
        Ok(s) => {
            let k = STANDARD.decode(s.trim()).ok().filter(|k| k.len() == 32);
            let k = k.ok_or_else(|| anyhow!("invalid master key in {}", path.display()))?;
            Ok((k.try_into().unwrap(), path))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut k = [0u8; 32];
            rand::rngs::OsRng.fill_bytes(&mut k);
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts
                .open(&path)
                .with_context(|| format!("creating {}", path.display()))?;
            writeln!(f, "{}", STANDARD.encode(k))?;
            Ok((k, path))
        }
        Err(e) => Err(e.into()),
    }
}

/// A URL-safe random string with a prefix.
pub fn random_token(prefix: &str) -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(b))
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn norm_email(e: &str) -> String {
    e.trim().to_lowercase()
}

/// The bridge database.
pub struct Store {
    db: Mutex<Connection>,
    aead: Aes256Gcm,
    pub keys: Keys,
}

/// A discovered authorization server and this bridge's registration there.
#[derive(Debug, Clone)]
pub struct Host {
    pub meta: Meta,
    pub registration: Registration,
}

/// A connected mail account with its mail-server token.
#[derive(Debug, Clone)]
pub struct Account {
    pub id: String,
    pub user_id: String,
    pub email: String,
    pub issuer: String,
    pub session_url: String,
    pub token: MailToken,
    pub is_default: bool,
}

/// An MCP client registered at the bridge (RFC 7591).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Client {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    #[serde(rename = "token_endpoint_auth_method")]
    pub auth_method: String,
    #[serde(skip)]
    pub secret_hash: String,
}

/// What an authorization code or token stands for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[allow(dead_code)] // deserialized for completeness
pub struct Grant {
    pub user_id: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub redirect_uri: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code_challenge: String,
    pub resource: String,
    pub scope: String,
    #[serde(skip)]
    pub expires_at: i64,
    #[serde(skip)]
    pub family: String,
}

pub const ACCESS_TOKEN: &str = "access";
pub const REFRESH_TOKEN: &str = "refresh";
const USED_REFRESH: &str = "refresh_used";

/// The user of static-credential mode.
pub const LOCAL_USER: &str = "local";

impl Store {
    /// Opens (creating and migrating) the database in dir.
    pub fn open(dir: &Path, master: [u8; 32]) -> anyhow::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("jmap-mcp.db");
        let conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let keys = Keys::new(master);
        let aead = Aes256Gcm::new_from_slice(&keys.key("db-encryption")).expect("32-byte key");
        let s = Self {
            db: Mutex::new(conn),
            aead,
            keys,
        };
        s.migrate()?;
        Ok(s)
    }

    fn migrate(&self) -> anyhow::Result<()> {
        let mut db = self.db.lock().unwrap();
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        for (i, m) in MIGRATIONS.iter().enumerate() {
            if (i as i64) < version {
                continue;
            }
            let tx = db.transaction()?;
            tx.execute_batch(m)
                .with_context(|| format!("migration {}", i + 1))?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Keyed hash of a secret, used to store issued tokens and codes.
    pub fn hash(&self, secret: &str) -> String {
        let mut m = <Hmac<Sha256> as Mac>::new_from_slice(&self.keys.key("token-hash"))
            .expect("any key length");
        m.update(secret.as_bytes());
        hex::encode(m.finalize().into_bytes())
    }

    /// Encrypts v as JSON, bound to aad.
    pub fn seal<T: Serialize>(&self, aad: &str, v: &T) -> anyhow::Result<Vec<u8>> {
        let plain = serde_json::to_vec(v)?;
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let ct = self
            .aead
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &plain,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("store: encryption failed"))?;
        let mut out = nonce.to_vec();
        out.extend(ct);
        Ok(out)
    }

    /// Decrypts what [`Store::seal`] produced with the same aad.
    pub fn unseal<T: DeserializeOwned>(&self, aad: &str, data: &[u8]) -> anyhow::Result<T> {
        if data.len() < 12 {
            bail!("store: ciphertext too short");
        }
        let plain = self
            .aead
            .decrypt(
                Nonce::from_slice(&data[..12]),
                Payload {
                    msg: &data[12..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow!("store: cannot decrypt (was the master key replaced?)"))?;
        Ok(serde_json::from_slice(&plain)?)
    }

    /// The saved state (JSON) of a whats_new checkpoint.
    pub fn checkpoint(
        &self,
        user_id: &str,
        account: &str,
        name: &str,
    ) -> anyhow::Result<Option<String>> {
        let db = self.db.lock().unwrap();
        Ok(db
            .query_row(
                "SELECT data FROM checkpoints WHERE user_id = ?1 AND account = ?2 AND name = ?3",
                params![user_id, norm_email(account), name],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Saves the state of a whats_new checkpoint.
    pub fn save_checkpoint(
        &self,
        user_id: &str,
        account: &str,
        name: &str,
        data: &str,
    ) -> anyhow::Result<()> {
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO checkpoints (user_id, account, name, data, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (user_id, account, name) DO UPDATE SET data = excluded.data, updated_at = excluded.updated_at",
            params![user_id, norm_email(account), name, data, now()],
        )?;
        Ok(())
    }

    /// Deletes expired codes, requests and tokens.
    pub fn purge(&self) -> anyhow::Result<()> {
        let db = self.db.lock().unwrap();
        let t = now();
        for q in [
            "DELETE FROM auth_requests WHERE expires_at < ?1",
            "DELETE FROM auth_codes WHERE expires_at < ?1",
            "DELETE FROM tokens WHERE expires_at < ?1",
        ] {
            db.execute(q, [t])?;
        }
        Ok(())
    }

    // ----- users -----

    /// Returns the id of the user identified by (issuer, subject), creating it if needed.
    pub fn upsert_user(&self, issuer: &str, subject: &str) -> anyhow::Result<String> {
        let id = if issuer.is_empty() && subject == LOCAL_USER {
            LOCAL_USER.to_string()
        } else {
            random_token("u_")
        };
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO users (id, issuer, subject, created_at) VALUES (?1, ?2, ?3, ?4) ON CONFLICT (issuer, subject) DO NOTHING",
            params![id, issuer, subject, now()],
        )?;
        Ok(db.query_row(
            "SELECT id FROM users WHERE issuer = ?1 AND subject = ?2",
            params![issuer, subject],
            |r| r.get(0),
        )?)
    }

    pub fn user_exists(&self, id: &str) -> bool {
        let db = self.db.lock().unwrap();
        db.query_row("SELECT 1 FROM users WHERE id = ?1", [id], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    // ----- hosts -----

    /// Returns the stored registration at an authorization server; kind separates redirect URI sets.
    pub fn host(&self, issuer: &str, kind: &str) -> anyhow::Result<Host> {
        let row: Option<(String, Vec<u8>)> = {
            let db = self.db.lock().unwrap();
            db.query_row(
                "SELECT metadata, registration FROM hosts WHERE issuer = ?1 AND kind = ?2",
                params![issuer, kind],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        };
        let (meta, reg) = row.ok_or(StoreError::NotFound)?;
        Ok(Host {
            meta: serde_json::from_str(&meta)?,
            registration: self.unseal(&format!("host:{issuer}:{kind}"), &reg)?,
        })
    }

    pub fn save_host(&self, issuer: &str, kind: &str, h: &Host) -> anyhow::Result<()> {
        let meta = serde_json::to_string(&h.meta)?;
        let reg = self.seal(&format!("host:{issuer}:{kind}"), &h.registration)?;
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO hosts (issuer, kind, metadata, registration, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (issuer, kind) DO UPDATE SET metadata = excluded.metadata, registration = excluded.registration, updated_at = excluded.updated_at",
            params![issuer, kind, meta, reg, now()],
        )?;
        Ok(())
    }

    /// Lists the issuers whose registration was entered by the operator.
    pub fn static_hosts(&self, kind: &str) -> anyhow::Result<Vec<String>> {
        let issuers: Vec<String> = {
            let db = self.db.lock().unwrap();
            let mut st = db.prepare("SELECT issuer FROM hosts WHERE kind = ?1 ORDER BY issuer")?;
            st.query_map([kind], |r| r.get(0))?
                .collect::<Result<_, _>>()?
        };
        Ok(issuers
            .into_iter()
            .filter(|i| self.host(i, kind).is_ok_and(|h| h.registration.is_static))
            .collect())
    }

    // ----- accounts -----

    /// Lists the accounts of a user; accounts whose token cannot be decrypted are skipped.
    pub fn accounts(&self, user_id: &str) -> anyhow::Result<Vec<Account>> {
        let rows: Vec<(String, String, String, String, Vec<u8>, bool)> = {
            let db = self.db.lock().unwrap();
            let mut st = db.prepare(
                "SELECT id, email, issuer, session_url, token, is_default FROM accounts WHERE user_id = ?1 ORDER BY created_at",
            )?;
            st.query_map([user_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?
            .collect::<Result<_, _>>()?
        };
        Ok(rows
            .into_iter()
            .filter_map(|(id, email, issuer, session_url, tok, is_default)| {
                let token = self.unseal(&format!("account:{id}"), &tok).ok()?;
                Some(Account {
                    id,
                    user_id: user_id.to_string(),
                    email,
                    issuer,
                    session_url,
                    token,
                    is_default,
                })
            })
            .collect())
    }

    /// Creates or replaces the account (user, email) and returns its id.
    pub fn save_account(&self, a: &Account) -> anyhow::Result<String> {
        let email = norm_email(&a.email);
        let existing: Option<String> = {
            let db = self.db.lock().unwrap();
            db.query_row(
                "SELECT id FROM accounts WHERE user_id = ?1 AND email = ?2",
                params![a.user_id, email],
                |r| r.get(0),
            )
            .optional()?
        };
        let id = existing.unwrap_or_else(|| random_token("a_"));
        let tok = self.seal(&format!("account:{id}"), &a.token)?;
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO accounts (id, user_id, email, issuer, session_url, token, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT (id) DO UPDATE SET issuer = excluded.issuer, session_url = excluded.session_url, token = excluded.token, updated_at = excluded.updated_at",
            params![id, a.user_id, email, a.issuer, a.session_url, tok, now()],
        )?;
        Ok(id)
    }

    /// Replaces the stored token of an account after a refresh.
    pub fn update_token(&self, account_id: &str, t: &MailToken) -> anyhow::Result<()> {
        let tok = self.seal(&format!("account:{account_id}"), t)?;
        let db = self.db.lock().unwrap();
        db.execute(
            "UPDATE accounts SET token = ?1, updated_at = ?2 WHERE id = ?3",
            params![tok, now(), account_id],
        )?;
        Ok(())
    }

    /// Marks one account of the user as the default.
    pub fn set_default(&self, user_id: &str, email: &str) -> anyhow::Result<()> {
        let email = norm_email(email);
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let n = tx.execute(
            "UPDATE accounts SET is_default = 1 WHERE user_id = ?1 AND email = ?2",
            params![user_id, email],
        )?;
        if n == 0 {
            return Err(StoreError::NotFound.into());
        }
        tx.execute(
            "UPDATE accounts SET is_default = 0 WHERE user_id = ?1 AND email != ?2",
            params![user_id, email],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ----- MCP clients -----

    pub fn save_client(&self, c: &Client) -> anyhow::Result<()> {
        let meta = serde_json::to_string(c)?;
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO mcp_clients (client_id, secret_hash, metadata, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![c.client_id, c.secret_hash, meta, now()],
        )?;
        Ok(())
    }

    pub fn client(&self, id: &str) -> anyhow::Result<Client> {
        let row: Option<(String, String)> = {
            let db = self.db.lock().unwrap();
            db.query_row(
                "SELECT secret_hash, metadata FROM mcp_clients WHERE client_id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        };
        let (hash, meta) = row.ok_or(StoreError::NotFound)?;
        let mut c: Client = serde_json::from_str(&meta)?;
        c.secret_hash = hash;
        Ok(c)
    }

    // ----- pending authorization requests -----

    /// Stores (or replaces) an encrypted pending authorization request.
    pub fn save_auth_request<T: Serialize>(
        &self,
        id: &str,
        v: &T,
        ttl: Duration,
    ) -> anyhow::Result<()> {
        let data = self.seal(&format!("authreq:{id}"), v)?;
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO auth_requests (id, data, expires_at) VALUES (?1, ?2, ?3) ON CONFLICT (id) DO UPDATE SET data = excluded.data",
            params![id, data, now() + ttl.as_secs() as i64],
        )?;
        Ok(())
    }

    /// Loads a pending authorization request; with consume it is deleted.
    pub fn auth_request<T: DeserializeOwned>(&self, id: &str, consume: bool) -> anyhow::Result<T> {
        let data: Vec<u8> = {
            let db = self.db.lock().unwrap();
            let data: Option<Vec<u8>> = db
                .query_row(
                    "SELECT data FROM auth_requests WHERE id = ?1 AND expires_at >= ?2",
                    params![id, now()],
                    |r| r.get(0),
                )
                .optional()?;
            let data = data.ok_or(StoreError::NotFound)?;
            if consume && db.execute("DELETE FROM auth_requests WHERE id = ?1", [id])? == 0 {
                return Err(StoreError::NotFound.into());
            }
            data
        };
        self.unseal(&format!("authreq:{id}"), &data)
    }

    // ----- codes and tokens -----

    pub fn save_code(&self, code: &str, g: &Grant, ttl: Duration) -> anyhow::Result<()> {
        let data = serde_json::to_string(g)?;
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO auth_codes (code_hash, user_id, data, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                self.hash(code),
                g.user_id,
                data,
                now() + ttl.as_secs() as i64
            ],
        )?;
        Ok(())
    }

    /// Redeems an authorization code once. The code is kept until it expires: presenting it again
    /// revokes the tokens issued from it (RFC 9700 §4.5) and returns [`StoreError::TokenReuse`].
    pub fn consume_code(&self, code: &str) -> anyhow::Result<Grant> {
        let h = self.hash(code);
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let row: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT data, expires_at, family FROM auth_codes WHERE code_hash = ?1",
                [&h],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((data, exp, family)) = row.filter(|(_, exp, _)| *exp >= now()) else {
            return Err(StoreError::NotFound.into());
        };
        let _ = exp;
        if !family.is_empty() {
            tx.execute("DELETE FROM tokens WHERE family = ?1", [&family])?;
            tx.commit()?;
            return Err(StoreError::TokenReuse.into());
        }
        let mut g: Grant = serde_json::from_str(&data)?;
        g.family = random_token("");
        tx.execute(
            "UPDATE auth_codes SET family = ?1 WHERE code_hash = ?2",
            params![g.family, h],
        )?;
        tx.commit()?;
        Ok(g)
    }

    pub fn save_token(
        &self,
        token: &str,
        kind: &str,
        g: &Grant,
        ttl: Duration,
    ) -> anyhow::Result<()> {
        let db = self.db.lock().unwrap();
        db.execute(
            "INSERT INTO tokens (token_hash, kind, user_id, client_id, resource, scope, family, expires_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![self.hash(token), kind, g.user_id, g.client_id, g.resource, g.scope, g.family, now() + ttl.as_secs() as i64],
        )?;
        Ok(())
    }

    /// Returns a valid token of the given kind.
    pub fn token(&self, token: &str, kind: &str) -> anyhow::Result<Grant> {
        let db = self.db.lock().unwrap();
        db.query_row(
            "SELECT user_id, client_id, resource, scope, family, expires_at FROM tokens WHERE token_hash = ?1 AND kind = ?2 AND expires_at >= ?3",
            params![self.hash(token), kind, now()],
            |r| {
                Ok(Grant {
                    user_id: r.get(0)?,
                    client_id: r.get(1)?,
                    resource: r.get(2)?,
                    scope: r.get(3)?,
                    family: r.get(4)?,
                    expires_at: r.get(5)?,
                    ..Default::default()
                })
            },
        )
        .optional()?
        .ok_or_else(|| StoreError::NotFound.into())
    }

    /// Marks a refresh token of client_id as used and returns its grant. Presenting an already
    /// rotated token revokes every token of its family (RFC 9700 §4.14.2).
    pub fn rotate_refresh(&self, token: &str, client_id: &str) -> anyhow::Result<Grant> {
        let h = self.hash(token);
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        let row: Option<(String, Grant)> = tx
            .query_row(
                "SELECT kind, user_id, client_id, resource, scope, family, expires_at FROM tokens WHERE token_hash = ?1 AND kind IN (?2, ?3) AND expires_at >= ?4",
                params![h, REFRESH_TOKEN, USED_REFRESH, now()],
                |r| {
                    Ok((
                        r.get(0)?,
                        Grant {
                            user_id: r.get(1)?,
                            client_id: r.get(2)?,
                            resource: r.get(3)?,
                            scope: r.get(4)?,
                            family: r.get(5)?,
                            expires_at: r.get(6)?,
                            ..Default::default()
                        },
                    ))
                },
            )
            .optional()?;
        let Some((kind, g)) = row.filter(|(_, g)| g.client_id == client_id) else {
            return Err(StoreError::NotFound.into());
        };
        if kind == USED_REFRESH {
            tx.execute("DELETE FROM tokens WHERE family = ?1", [&g.family])?;
            tx.commit()?;
            return Err(StoreError::TokenReuse.into());
        }
        tx.execute(
            "UPDATE tokens SET kind = ?1 WHERE token_hash = ?2",
            params![USED_REFRESH, h],
        )?;
        tx.commit()?;
        Ok(g)
    }

    /// Deletes a token of client_id; revoking a refresh token revokes its whole family.
    pub fn revoke_token(&self, token: &str, client_id: &str) -> anyhow::Result<()> {
        let h = self.hash(token);
        let db = self.db.lock().unwrap();
        let row: Option<(String, String)> = db
            .query_row(
                "SELECT family, kind FROM tokens WHERE token_hash = ?1 AND client_id = ?2",
                params![h, client_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            None => {}
            Some((_, kind)) if kind == ACCESS_TOKEN => {
                db.execute("DELETE FROM tokens WHERE token_hash = ?1", [&h])?;
            }
            Some((family, _)) => {
                db.execute("DELETE FROM tokens WHERE family = ?1", [&family])?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let (k, _) = master_key(dir.path()).unwrap();
        let s = Store::open(dir.path(), k).unwrap();
        (dir, s)
    }

    #[test]
    fn master_key_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let (a, _) = master_key(dir.path()).unwrap();
        let (b, _) = master_key(dir.path()).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn seal_roundtrip_and_aad() {
        let (_d, s) = open();
        let ct = s.seal("a", &"secret").unwrap();
        assert_eq!(s.unseal::<String>("a", &ct).unwrap(), "secret");
        assert!(s.unseal::<String>("b", &ct).is_err());
    }

    #[test]
    fn accounts_and_default() {
        let (_d, s) = open();
        let u = s.upsert_user("https://auth.example.com", "sub1").unwrap();
        assert_eq!(
            s.upsert_user("https://auth.example.com", "sub1").unwrap(),
            u
        );
        assert!(s.user_exists(&u));
        let tok = MailToken {
            access_token: "at".into(),
            ..Default::default()
        };
        for e in ["A@example.com", "b@example.com"] {
            s.save_account(&Account {
                id: String::new(),
                user_id: u.clone(),
                email: e.into(),
                issuer: "https://auth.example.com".into(),
                session_url: "https://mail.example.com/jmap/session".into(),
                token: tok.clone(),
                is_default: false,
            })
            .unwrap();
        }
        s.set_default(&u, "B@example.com").unwrap();
        let accts = s.accounts(&u).unwrap();
        assert_eq!(accts.len(), 2);
        assert_eq!(accts[0].email, "a@example.com");
        assert!(accts[1].is_default && !accts[0].is_default);
        assert!(s.set_default(&u, "nobody@example.com").is_err());
    }

    #[test]
    fn code_replay_revokes_tokens() {
        let (_d, s) = open();
        let u = s.upsert_user("iss", "sub").unwrap();
        let g = Grant {
            user_id: u,
            client_id: "c".into(),
            resource: "r".into(),
            scope: "mail".into(),
            ..Default::default()
        };
        s.save_code("code1", &g, Duration::from_secs(60)).unwrap();
        let g = s.consume_code("code1").unwrap();
        s.save_token("at1", ACCESS_TOKEN, &g, Duration::from_secs(60))
            .unwrap();
        assert!(s.token("at1", ACCESS_TOKEN).is_ok());
        let err = s.consume_code("code1").unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(StoreError::TokenReuse)));
        assert!(s.token("at1", ACCESS_TOKEN).is_err());
    }

    #[test]
    fn refresh_rotation_and_reuse() {
        let (_d, s) = open();
        let u = s.upsert_user("iss", "sub").unwrap();
        let g = Grant {
            user_id: u,
            client_id: "c".into(),
            family: "f".into(),
            ..Default::default()
        };
        s.save_token("rt1", REFRESH_TOKEN, &g, Duration::from_secs(60))
            .unwrap();
        s.save_token("at1", ACCESS_TOKEN, &g, Duration::from_secs(60))
            .unwrap();
        assert!(s.rotate_refresh("rt1", "other").is_err());
        let g2 = s.rotate_refresh("rt1", "c").unwrap();
        assert_eq!(g2.family, "f");
        assert!(matches!(
            s.rotate_refresh("rt1", "c").unwrap_err().downcast_ref(),
            Some(StoreError::TokenReuse)
        ));
        assert!(s.token("at1", ACCESS_TOKEN).is_err());
    }

    #[test]
    fn auth_requests_consume_once() {
        let (_d, s) = open();
        s.save_auth_request("r1", &"pending", Duration::from_secs(60))
            .unwrap();
        assert_eq!(s.auth_request::<String>("r1", false).unwrap(), "pending");
        assert_eq!(s.auth_request::<String>("r1", true).unwrap(), "pending");
        assert!(s.auth_request::<String>("r1", true).is_err());
    }
}
