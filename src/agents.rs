//! Agents that sign in as themselves, with an access token from an OpenID Connect provider.
//!
//! The operator names the provider, the audience its tokens must carry and the subjects that are
//! agents. Which mailbox an agent may work in is for its owner to say ([`crate::http`] has the
//! page); it is looked up in [`crate::backend::OAuthBackend`].

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, bail, ensure};
use jsonwebtoken::{
    Algorithm, AlgorithmFamily, DecodingKey, Validation,
    jwk::{Jwk, PublicKeyUse},
};
use serde::Deserialize;
use serde_json::Value;

use crate::mailauth::Env;

/// How long the provider's keys are used before they are read again, so that one it withdrew
/// stops counting.
const KEYS_MAX_AGE: Duration = Duration::from_secs(3600);
/// The least time between two reads of the keys: a token naming an unknown key makes the bridge
/// look for it, and anyone can send one.
const KEYS_RETRY: Duration = Duration::from_secs(10);
/// Clock difference with the provider that is tolerated, in seconds.
const LEEWAY: u64 = 30;

/// An agent the operator listed.
#[derive(Debug, Clone, PartialEq)]
pub struct Agent {
    /// What people see when they decide whether to allow it.
    pub name: String,
    /// The `sub` of its tokens.
    pub subject: String,
}

/// The operator's settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The provider, as it names itself in `iss`.
    pub issuer: String,
    pub audience: String,
    pub agents: Vec<Agent>,
    /// The mail servers whose word on who has which address is taken.
    pub mail_issuers: Vec<String>,
}

pub struct Agents {
    config: Config,
    env: Env,
    keys: Mutex<Keys>,
    /// Held while the keys are read, so that they are read once.
    reading: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Keys {
    by_id: HashMap<String, DecodingKey>,
    read: Option<Instant>,
    tried: Option<Instant>,
}

#[derive(Deserialize)]
struct Claims {
    sub: String,
    #[serde(default)]
    typ: Option<Value>,
    #[serde(default)]
    cnf: Option<Value>,
}

/// An issuer without the trailing slash some write and others do not.
pub fn mail_issuer(s: &str) -> &str {
    s.trim_end_matches('/')
}

impl Agents {
    pub fn new(config: Config, env: Env) -> anyhow::Result<Self> {
        env.net
            .check_url(&config.issuer)
            .context("the agents' issuer")?;
        Ok(Self {
            config,
            env,
            keys: Mutex::default(),
            reading: tokio::sync::Mutex::new(()),
        })
    }

    pub fn issuer(&self) -> &str {
        &self.config.issuer
    }

    pub fn list(&self) -> &[Agent] {
        &self.config.agents
    }

    pub fn find(&self, subject: &str) -> Option<&Agent> {
        self.config.agents.iter().find(|a| a.subject == subject)
    }

    /// Whether agents may be used with the mailboxes of a mail server. An address comes from the
    /// mail server's own session, and anyone can connect a server that gives any address.
    pub fn trusts_mail_issuer(&self, issuer: &str) -> bool {
        self.config
            .mail_issuers
            .iter()
            .any(|i| i == mail_issuer(issuer))
    }

    /// Checks an access token and returns the agent it was issued to.
    pub async fn verify(&self, token: &str) -> anyhow::Result<&Agent> {
        let header = jsonwebtoken::decode_header(token).context("not a signed token")?;
        let kid = header.kid.as_deref().context("the token names no key")?;
        let key = self.key(kid).await?;
        ensure!(
            key.family() != AlgorithmFamily::Hmac
                && key.family().algorithms().contains(&header.alg),
            "the key {kid:?} is not for {:?}",
            header.alg
        );
        let claims =
            jsonwebtoken::decode::<Claims>(token, &key, &self.validation(header.alg))?.claims;
        ensure!(
            is_access_token(header.typ.as_deref(), claims.typ.as_ref()),
            "not marked as an access token (header typ {:?}, claim typ {:?})",
            header.typ,
            claims.typ
        );
        // Bound to a key its holder must prove to have, which a bearer token does not.
        ensure!(claims.cnf.is_none(), "the token is bound to a key (cnf)");
        self.find(&claims.sub)
            .with_context(|| format!("subject {:?} is not a listed agent", claims.sub))
    }

    fn validation(&self, alg: Algorithm) -> Validation {
        let mut v = Validation::new(alg);
        v.leeway = LEEWAY;
        v.validate_nbf = true;
        v.set_issuer(&[&self.config.issuer]);
        v.set_audience(&[&self.config.audience]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v
    }

    /// The provider's key with this id, read from the provider when it is not known or old.
    async fn key(&self, kid: &str) -> anyhow::Result<DecodingKey> {
        if let Some(k) = self.known(kid, KEYS_MAX_AGE) {
            return Ok(k);
        }
        let _one = self.reading.lock().await;
        if let Some(k) = self.known(kid, KEYS_MAX_AGE) {
            return Ok(k);
        }
        let tried = self.keys.lock().unwrap().tried;
        if tried.is_none_or(|t| t.elapsed() >= KEYS_RETRY) {
            self.load_keys().await;
        }
        // While the provider cannot be reached, the keys it gave last still count.
        self.known(kid, Duration::MAX)
            .with_context(|| format!("the issuer has no signing key {kid:?}"))
    }

    fn known(&self, kid: &str, max_age: Duration) -> Option<DecodingKey> {
        let keys = self.keys.lock().unwrap();
        keys.read.filter(|r| r.elapsed() <= max_age)?;
        keys.by_id.get(kid).cloned()
    }

    /// Reads the provider's keys at start-up. A token that arrives meanwhile waits for them.
    pub async fn prepare(&self) {
        let _one = self.reading.lock().await;
        self.load_keys().await;
    }

    /// Reads the provider's keys, keeping the ones it gave last if that fails. The caller holds
    /// `reading`.
    async fn load_keys(&self) {
        self.keys.lock().unwrap().tried = Some(Instant::now());
        match self.read_keys().await {
            Ok(by_id) => {
                let mut keys = self.keys.lock().unwrap();
                keys.by_id = by_id;
                keys.read = Some(Instant::now());
            }
            Err(e) => {
                tracing::warn!(issuer = %self.config.issuer, "cannot read the agents' signing keys: {e:#}");
            }
        }
    }

    /// The provider's signing keys (OpenID Connect Discovery, then its JWK set).
    async fn read_keys(&self) -> anyhow::Result<HashMap<String, DecodingKey>> {
        #[derive(Deserialize)]
        struct Provider {
            issuer: String,
            jwks_uri: String,
        }
        #[derive(Deserialize)]
        struct Set {
            keys: Vec<Value>,
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.config.issuer.trim_end_matches('/')
        );
        let p: Provider = self.env.get_json(&url).await?;
        if p.issuer != self.config.issuer {
            bail!(
                "{url} names the issuer {:?}, not {:?}: give it exactly as the provider does",
                p.issuer,
                self.config.issuer
            );
        }
        let set: Set = self.env.get_json(&p.jwks_uri).await?;
        let keys = signing_keys(set.keys);
        ensure!(!keys.is_empty(), "{} has no usable signing key", p.jwks_uri);
        Ok(keys)
    }
}

/// The public signing keys of a JWK set by key id, without those this program cannot use.
fn signing_keys(set: Vec<Value>) -> HashMap<String, DecodingKey> {
    set.into_iter()
        .filter_map(|v| {
            let jwk: Jwk = serde_json::from_value(v).ok()?;
            if matches!(jwk.common.public_key_use, Some(ref u) if *u != PublicKeyUse::Signature) {
                return None;
            }
            let key = DecodingKey::from_jwk(&jwk).ok()?;
            (key.family() != AlgorithmFamily::Hmac).then_some((jwk.common.key_id?, key))
        })
        .collect()
}

/// Whether a token is marked as an access token: by its header (RFC 9068), or by the claim
/// Keycloak adds, which is "ID" in an ID token. A provider signs ID tokens with the same keys and
/// often for the same subject, so a token without a mark is refused, not guessed at.
fn is_access_token(header: Option<&str>, claim: Option<&Value>) -> bool {
    let by_header = header.is_some_and(|t| {
        t.eq_ignore_ascii_case("at+jwt") || t.eq_ignore_ascii_case("application/at+jwt")
    });
    by_header || claim.and_then(Value::as_str) == Some("Bearer")
}

#[cfg(test)]
pub mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;

    use super::*;
    use crate::netguard;

    // P-256 keys made for these tests with openssl.
    const KEY: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg7y5vVPOnefsZn4MC/+sl/jzIXNl2epKy2xT/FR5LvlKhRANCAATH4Z41CPqMFJmOV9083so3H272hHmUVeKs3YbgffzKXYSa4Ryh1Ho2fjZAeApkWeGVYA8m5U7SPIJUbOJhDn8C";
    const OTHER_KEY: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgRlD2MVKTFJnG460QINzGE7tvYftKOBM692kKoX0MDyKhRANCAASR8/kQWwDVoyQbi4pf2w/z9SbYDeXfPTGjHObSxD5UWRypH5S6jPYVUzl3lFKImZqBcFGdOHs/dFpj5+xzGFc2";
    pub const ISSUER: &str = "https://id.example.com/realms/home";
    pub const AUDIENCE: &str = "https://mcp.example.com/mcp";

    fn key(b64: &str) -> EncodingKey {
        EncodingKey::from_ec_der(&STANDARD.decode(b64).unwrap())
    }

    /// Agents whose provider's key is known, so that nothing is fetched.
    pub fn agents() -> Agents {
        let config = Config {
            issuer: ISSUER.into(),
            audience: AUDIENCE.into(),
            agents: vec![Agent {
                name: "Household".into(),
                subject: "agent-1".into(),
            }],
            mail_issuers: vec!["https://mail.example.com".into()],
        };
        let a = Agents::new(config, Env::new(netguard::Options::default())).unwrap();
        let mut jwk = Jwk::from_encoding_key(&key(KEY), Algorithm::ES256).unwrap();
        jwk.common.key_id = Some("k1".into());
        let set = vec![
            json!({"kty": "oct", "kid": "shared", "k": "c2VjcmV0"}),
            json!({"kty": "future", "kid": "k9"}),
            serde_json::to_value(&jwk).unwrap(),
        ];
        *a.keys.lock().unwrap() = Keys {
            by_id: signing_keys(set),
            read: Some(Instant::now()),
            tried: Some(Instant::now()),
        };
        a
    }

    pub fn claims() -> Value {
        let now = chrono::Utc::now().timestamp();
        json!({"iss": ISSUER, "aud": AUDIENCE, "sub": "agent-1", "iat": now, "exp": now + 300})
    }

    fn header(typ: &str) -> Header {
        let mut h = Header::new(Algorithm::ES256);
        h.typ = Some(typ.into());
        h.kid = Some("k1".into());
        h
    }

    pub fn token(claims: &Value) -> String {
        jsonwebtoken::encode(&header("at+jwt"), claims, &key(KEY)).unwrap()
    }

    fn with(k: &str, v: Value) -> Value {
        let mut c = claims();
        c[k] = v;
        c
    }

    #[tokio::test]
    async fn access_tokens() {
        let a = agents();
        assert_eq!(a.verify(&token(&claims())).await.unwrap().name, "Household");
        let several = with("aud", json!(["account", AUDIENCE]));
        assert!(a.verify(&token(&several)).await.is_ok());
        // Keycloak's default: marked by a claim, not by the header.
        let keycloak = with("typ", json!("Bearer"));
        let t = jsonwebtoken::encode(&header("JWT"), &keycloak, &key(KEY)).unwrap();
        assert!(a.verify(&t).await.is_ok());
    }

    #[tokio::test]
    async fn refused_claims() {
        let a = agents();
        let now = chrono::Utc::now().timestamp();
        for (k, v) in [
            ("iss", json!("https://id.example.com/realms/other")),
            ("iss", json!(format!("{ISSUER}/"))),
            ("iss", Value::Null),
            ("aud", json!("https://other.example.com")),
            ("aud", json!([])),
            ("aud", Value::Null),
            ("sub", json!("agent-2")),
            ("sub", json!("")),
            ("exp", json!(now - 60)),
            ("exp", Value::Null),
            ("nbf", json!(now + 600)),
            ("cnf", json!({"jkt": "x"})),
        ] {
            let t = token(&with(k, v.clone()));
            assert!(a.verify(&t).await.is_err(), "{k} = {v}");
        }
        for k in ["iss", "aud", "sub", "exp"] {
            let mut c = claims();
            c.as_object_mut().unwrap().remove(k);
            assert!(a.verify(&token(&c)).await.is_err(), "without {k}");
        }
    }

    #[tokio::test]
    async fn refused_signatures() {
        let a = agents();
        let sign = |h: &Header, k: &EncodingKey| jsonwebtoken::encode(h, &claims(), k).unwrap();
        assert!(
            a.verify(&sign(&header("at+jwt"), &key(OTHER_KEY)))
                .await
                .is_err()
        );
        let mut h = header("at+jwt");
        h.kid = Some("unknown".into());
        assert!(a.verify(&sign(&h, &key(KEY))).await.is_err());
        h.kid = None;
        assert!(a.verify(&sign(&h, &key(KEY))).await.is_err());
        // A shared secret never counts, whether it is in the key set or is the public key.
        for kid in ["shared", "k1"] {
            let mut h = Header::new(Algorithm::HS256);
            h.typ = Some("at+jwt".into());
            h.kid = Some(kid.into());
            let secret = EncodingKey::from_secret(b"secret").unwrap();
            assert!(a.verify(&sign(&h, &secret)).await.is_err(), "{kid}");
        }
        let t = token(&claims());
        let (body, _) = t.rsplit_once('.').unwrap();
        assert!(a.verify(&format!("{body}.")).await.is_err());
        for t in ["", "a.b", "a.b.c", "a.b.c.d.e"] {
            assert!(a.verify(t).await.is_err(), "{t:?}");
        }
    }

    #[tokio::test]
    async fn id_tokens() {
        let a = agents();
        for c in [
            claims(),
            with("typ", json!("ID")),
            with("nonce", json!("n")),
        ] {
            let t = jsonwebtoken::encode(&header("JWT"), &c, &key(KEY)).unwrap();
            assert!(a.verify(&t).await.is_err(), "{c}");
        }
    }

    #[test]
    fn mail_issuers() {
        let a = agents();
        assert!(a.trusts_mail_issuer("https://mail.example.com"));
        assert!(a.trusts_mail_issuer("https://mail.example.com/"));
        assert!(!a.trusts_mail_issuer("https://mail.example.com.evil.test"));
        assert!(!a.trusts_mail_issuer(""));
    }
}
