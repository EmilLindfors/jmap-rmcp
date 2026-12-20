//! The database behind the store: SQLite in the data directory, or PostgreSQL.
//!
//! Queries are written once, with `$1`-style parameters and SQL that both accept (upserts with
//! `ON CONFLICT`, `RETURNING`); for SQLite the parameters become `?1`. Values are text, 64-bit
//! integers or bytes. On PostgreSQL the tables live in their own schema, `jmap_mcp`, unless the
//! connection URL sets a search path.

use std::{
    borrow::Cow,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use anyhow::{Context, anyhow, bail};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use tokio_postgres::{
    NoTls,
    config::SslMode,
    types::{ToSql, Type},
};

const SQLITE_MIGRATIONS: &[&str] = &[
    include_str!("../migrations/001_init.sql"),
    include_str!("../migrations/002_code_family.sql"),
    include_str!("../migrations/003_checkpoints.sql"),
    include_str!("../migrations/004_settings.sql"),
    include_str!("../migrations/005_agent_permissions.sql"),
];

const POSTGRES_MIGRATIONS: &[&str] = &[
    include_str!("../migrations/postgres/001_init.sql"),
    include_str!("../migrations/postgres/002_agent_permissions.sql"),
];

/// Schema of the tables on PostgreSQL.
const PG_SCHEMA: &str = "jmap_mcp";
/// Serializes migrations of instances starting together (pg_advisory_xact_lock key).
const PG_MIGRATION_LOCK: i64 = 0x006a_6d61_706d_6370;

/// Where the database is.
#[derive(Debug, Clone)]
pub enum Target {
    /// `jmap-mcp.db` in this directory.
    Sqlite(PathBuf),
    /// A PostgreSQL connection URL, and an optional extra CA certificate (PEM) for TLS.
    Postgres {
        url: String,
        ca_file: Option<PathBuf>,
    },
}

impl Target {
    pub fn describe(&self) -> String {
        match self {
            Self::Sqlite(dir) => format!("SQLite in {}", dir.display()),
            Self::Postgres { url, .. } => format!("PostgreSQL at {}", redact(url)),
        }
    }
}

/// The URL without its password.
fn redact(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) if u.password().is_some() => {
            let _ = u.set_password(Some("***"));
            u.to_string()
        }
        Ok(u) => u.to_string(),
        Err(_) => "(invalid URL)".into(),
    }
}

/// A parameter or column value.
#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Text(String),
    Int(i64),
    Blob(Vec<u8>),
    Null,
}

impl From<&str> for Val {
    fn from(v: &str) -> Self {
        Self::Text(v.to_owned())
    }
}
impl From<String> for Val {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}
impl From<&String> for Val {
    fn from(v: &String) -> Self {
        Self::Text(v.clone())
    }
}
impl From<i64> for Val {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}
impl From<Vec<u8>> for Val {
    fn from(v: Vec<u8>) -> Self {
        Self::Blob(v)
    }
}

/// Builds a parameter list: `params![a, b]`.
macro_rules! params {
    ($($v:expr),* $(,)?) => { &[$($crate::db::Val::from($v)),*][..] };
}
pub(crate) use params;

/// A result row.
#[derive(Debug)]
pub struct Row(Vec<Val>);

impl Row {
    fn get(&self, i: usize) -> anyhow::Result<&Val> {
        self.0.get(i).ok_or_else(|| anyhow!("db: no column {i}"))
    }

    pub fn text(&self, i: usize) -> anyhow::Result<String> {
        match self.get(i)? {
            Val::Text(s) => Ok(s.clone()),
            v => bail!("db: column {i} is not text: {v:?}"),
        }
    }

    pub fn int(&self, i: usize) -> anyhow::Result<i64> {
        match self.get(i)? {
            Val::Int(n) => Ok(*n),
            v => bail!("db: column {i} is not an integer: {v:?}"),
        }
    }

    pub fn blob(&self, i: usize) -> anyhow::Result<Vec<u8>> {
        match self.get(i)? {
            Val::Blob(b) => Ok(b.clone()),
            v => bail!("db: column {i} is not bytes: {v:?}"),
        }
    }
}

pub enum Db {
    Sqlite(Mutex<rusqlite::Connection>),
    Postgres(Pool),
}

impl Db {
    /// Opens (creating and migrating) the database.
    pub async fn open(target: &Target) -> anyhow::Result<Self> {
        match target {
            Target::Sqlite(dir) => Self::open_sqlite(dir),
            Target::Postgres { url, ca_file } => Self::open_postgres(url, ca_file.as_deref()).await,
        }
    }

    fn open_sqlite(dir: &Path) -> anyhow::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("jmap-mcp.db");
        let mut conn = rusqlite::Connection::open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        for (i, m) in SQLITE_MIGRATIONS.iter().enumerate() {
            if (i as i64) < version {
                continue;
            }
            let tx = conn.transaction()?;
            tx.execute_batch(m)
                .with_context(|| format!("migration {}", i + 1))?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
            tx.commit()?;
        }
        Ok(Self::Sqlite(Mutex::new(conn)))
    }

    async fn open_postgres(url: &str, ca_file: Option<&Path>) -> anyhow::Result<Self> {
        // libpq's verifying modes: certificates are always verified here.
        let url = url
            .replace("sslmode=verify-full", "sslmode=require")
            .replace("sslmode=verify-ca", "sslmode=require");
        let mut cfg: tokio_postgres::Config = url.parse().context("invalid database URL")?;
        let own_schema = cfg.get_options().is_none_or(|o| !o.contains("search_path"));
        if own_schema {
            let opts = match cfg.get_options() {
                Some(o) => format!("{o} -c search_path={PG_SCHEMA}"),
                None => format!("-c search_path={PG_SCHEMA}"),
            };
            cfg.options(opts);
        }
        if cfg.get_connect_timeout().is_none() {
            cfg.connect_timeout(Duration::from_secs(10));
        }
        let mc = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let mgr = if cfg.get_ssl_mode() == SslMode::Disable {
            Manager::from_config(cfg, NoTls, mc)
        } else {
            Manager::from_config(cfg, tls(ca_file)?, mc)
        };
        let pool = Pool::builder(mgr)
            .max_size(16)
            .build()
            .context("database pool")?;
        let mut client = pool
            .get()
            .await
            .map_err(|e| anyhow!("connecting to the database: {e}"))?;
        if own_schema {
            let exists = client
                .query_opt(
                    "SELECT 1 FROM pg_namespace WHERE nspname = $1",
                    &[&PG_SCHEMA],
                )
                .await?
                .is_some();
            if !exists
                && let Err(e) = client
                    .batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS {PG_SCHEMA}"))
                    .await
            {
                // Instances starting together race here: IF NOT EXISTS does not stop the loser
                // from failing on the catalog's unique index. The schema is there all the same.
                if e.code() != Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) {
                    return Err(anyhow::Error::from(e).context(format!(
                        "creating the schema {PG_SCHEMA} (or create it beforehand)"
                    )));
                }
            }
        }
        let tx = client.transaction().await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&PG_MIGRATION_LOCK])
            .await?;
        tx.batch_execute("CREATE TABLE IF NOT EXISTS schema_version (version BIGINT NOT NULL)")
            .await?;
        let version: i64 = match tx
            .query_opt("SELECT version FROM schema_version", &[])
            .await?
        {
            Some(r) => r.get(0),
            None => {
                tx.execute("INSERT INTO schema_version (version) VALUES (0)", &[])
                    .await?;
                0
            }
        };
        for (i, m) in POSTGRES_MIGRATIONS.iter().enumerate() {
            if (i as i64) < version {
                continue;
            }
            tx.batch_execute(m)
                .await
                .with_context(|| format!("migration {}", i + 1))?;
            tx.execute(
                "UPDATE schema_version SET version = $1",
                &[&((i + 1) as i64)],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(Self::Postgres(pool))
    }

    /// Runs a statement; returns the number of rows changed.
    pub async fn exec(&self, sql: &str, params: &[Val]) -> anyhow::Result<u64> {
        match self {
            Self::Sqlite(c) => {
                let c = c.lock().unwrap();
                let mut st = c.prepare_cached(&sqlite_sql(sql))?;
                Ok(st.execute(rusqlite::params_from_iter(params.iter().map(sqlite_val)))? as u64)
            }
            Self::Postgres(pool) => {
                let c = pool.get().await.map_err(|e| anyhow!("database: {e}"))?;
                let st = c.prepare_cached(sql).await?;
                Ok(c.execute(&st, &pg_params(params)).await?)
            }
        }
    }

    /// Runs a query and returns every row.
    pub async fn query(&self, sql: &str, params: &[Val]) -> anyhow::Result<Vec<Row>> {
        match self {
            Self::Sqlite(c) => {
                let c = c.lock().unwrap();
                let mut st = c.prepare_cached(&sqlite_sql(sql))?;
                let n = st.column_count();
                let mut rows =
                    st.query(rusqlite::params_from_iter(params.iter().map(sqlite_val)))?;
                let mut out = Vec::new();
                while let Some(r) = rows.next()? {
                    let mut vals = Vec::with_capacity(n);
                    for i in 0..n {
                        vals.push(match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => Val::Null,
                            rusqlite::types::ValueRef::Integer(n) => Val::Int(n),
                            rusqlite::types::ValueRef::Text(t) => {
                                Val::Text(String::from_utf8(t.to_vec())?)
                            }
                            rusqlite::types::ValueRef::Blob(b) => Val::Blob(b.to_vec()),
                            rusqlite::types::ValueRef::Real(_) => {
                                bail!("db: unexpected real value")
                            }
                        });
                    }
                    out.push(Row(vals));
                }
                Ok(out)
            }
            Self::Postgres(pool) => {
                let c = pool.get().await.map_err(|e| anyhow!("database: {e}"))?;
                let st = c.prepare_cached(sql).await?;
                c.query(&st, &pg_params(params))
                    .await?
                    .iter()
                    .map(pg_row)
                    .collect()
            }
        }
    }

    /// Runs a query and returns its first row.
    pub async fn opt(&self, sql: &str, params: &[Val]) -> anyhow::Result<Option<Row>> {
        Ok(self.query(sql, params).await?.into_iter().next())
    }
}

/// `$1` → `?1`: SQLite's numbered parameters.
fn sqlite_sql(sql: &str) -> Cow<'_, str> {
    if !sql.contains('$') {
        return Cow::Borrowed(sql);
    }
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' && chars.peek().is_some_and(char::is_ascii_digit) {
            out.push('?');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn sqlite_val(v: &Val) -> rusqlite::types::Value {
    use rusqlite::types::Value;
    match v {
        Val::Text(s) => Value::Text(s.clone()),
        Val::Int(n) => Value::Integer(*n),
        Val::Blob(b) => Value::Blob(b.clone()),
        Val::Null => Value::Null,
    }
}

fn pg_params(params: &[Val]) -> Vec<&(dyn ToSql + Sync)> {
    const NULL: Option<String> = None;
    params
        .iter()
        .map(|v| -> &(dyn ToSql + Sync) {
            match v {
                Val::Text(s) => s,
                Val::Int(n) => n,
                Val::Blob(b) => b,
                Val::Null => &NULL,
            }
        })
        .collect()
}

fn pg_row(r: &tokio_postgres::Row) -> anyhow::Result<Row> {
    let mut vals = Vec::with_capacity(r.len());
    for (i, col) in r.columns().iter().enumerate() {
        let t = col.type_();
        let v = if *t == Type::INT8 {
            r.try_get::<_, Option<i64>>(i)?.map(Val::Int)
        } else if *t == Type::INT4 {
            r.try_get::<_, Option<i32>>(i)?.map(|n| Val::Int(n.into()))
        } else if *t == Type::INT2 {
            r.try_get::<_, Option<i16>>(i)?.map(|n| Val::Int(n.into()))
        } else if *t == Type::BOOL {
            r.try_get::<_, Option<bool>>(i)?.map(|b| Val::Int(b.into()))
        } else if *t == Type::BYTEA {
            r.try_get::<_, Option<Vec<u8>>>(i)?.map(Val::Blob)
        } else if [Type::TEXT, Type::VARCHAR, Type::BPCHAR, Type::NAME].contains(t) {
            r.try_get::<_, Option<String>>(i)?.map(Val::Text)
        } else {
            bail!("db: unsupported column type {t} ({})", col.name());
        };
        vals.push(v.unwrap_or(Val::Null));
    }
    Ok(Row(vals))
}

/// TLS for PostgreSQL: the system's roots, plus an extra CA if given.
fn tls(ca_file: Option<&Path>) -> anyhow::Result<tokio_postgres_rustls::MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if let Some(path) = ca_file {
        let pem = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let mut n = 0;
        for cert in rustls::pki_types::pem::PemObject::pem_slice_iter(&pem) {
            let cert: rustls::pki_types::CertificateDer =
                cert.with_context(|| format!("parsing {}", path.display()))?;
            roots.add(cert)?;
            n += 1;
        }
        if n == 0 {
            bail!("no certificate in {}", path.display());
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_parameters() {
        assert_eq!(sqlite_sql("SELECT 1"), "SELECT 1");
        assert_eq!(
            sqlite_sql("UPDATE t SET a = $1 WHERE b = $2 AND c = $10"),
            "UPDATE t SET a = ?1 WHERE b = ?2 AND c = ?10"
        );
        assert_eq!(sqlite_sql("SELECT '$' || $1"), "SELECT '$' || ?1");
    }

    #[test]
    fn redacts_password() {
        assert_eq!(
            redact("postgres://mcp:s3cret@db:5432/mcp"),
            "postgres://mcp:***@db:5432/mcp"
        );
        assert_eq!(redact("postgres://db/mcp"), "postgres://db/mcp");
    }
}
