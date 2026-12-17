//! Keeping attachments in an S3 bucket: `archive_attachment` copies one from
//! the mail server to the bucket, without it passing through the assistant.
//!
//! An attachment is kept under the SHA-256 of its bytes, so the same file is
//! the same object, and putting it again writes the same bytes. The key the
//! server holds therefore needs only to put: it cannot read, list or delete,
//! and no attachment can overwrite another.

use std::time::Duration;

use anyhow::{Context, bail, ensure};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

use crate::config::Global;

/// How long a signed URL is good for. The upload starts at once.
const SIGN_FOR: Duration = Duration::from_secs(5 * 60);

/// The largest attachment archived, in bytes.
pub const MAX_BYTES: u64 = 50 << 20;

/// A bucket that takes puts. rusty-s3 signs; reqwest carries the bytes.
pub struct Archive {
    bucket: Bucket,
    creds: Credentials,
    client: reqwest::Client,
}

impl Archive {
    /// The archive the `JMAP_MCP_S3_*` settings name: all of them or none.
    /// Empty counts as unset, and a group half set is refused rather than
    /// served without the tool nobody asked to turn off.
    pub fn from_global(g: &Global) -> anyhow::Result<Option<Self>> {
        Self::from_settings(
            g.s3_endpoint.as_deref(),
            g.s3_bucket.as_deref(),
            &g.s3_region,
            g.s3_access_key.as_deref(),
            g.s3_secret_key.as_deref(),
        )
    }

    /// [`from_global`](Self::from_global), from the values themselves.
    pub fn from_settings(
        endpoint: Option<&str>,
        bucket: Option<&str>,
        region: &str,
        access_key: Option<&str>,
        secret_key: Option<&str>,
    ) -> anyhow::Result<Option<Self>> {
        let set = |v: Option<&str>| {
            v.map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let (endpoint, bucket, access, secret) = match (
            set(endpoint),
            set(bucket),
            set(access_key),
            set(secret_key),
        ) {
            (None, None, None, None) => return Ok(None),
            (Some(e), Some(b), Some(a), Some(s)) => (e, b, a, s),
            _ => bail!(
                "the JMAP_MCP_S3_* settings are half set: the endpoint, the bucket and both keys go together"
            ),
        };
        // The store is the operator's, on loopback or a tailnet: plain HTTP,
        // and outside the guard that keeps mail servers off private addresses.
        ensure!(
            endpoint.starts_with("http://"),
            "JMAP_MCP_S3_ENDPOINT must be http://: the archive client has no TLS"
        );
        let url = endpoint
            .parse()
            .context("JMAP_MCP_S3_ENDPOINT is not a URL")?;
        let bucket = Bucket::new(url, UrlStyle::Path, bucket, region.to_string())
            .context("JMAP_MCP_S3_ENDPOINT needs a scheme and a host")?;
        Ok(Some(Self {
            bucket,
            creds: Credentials::new(access, secret),
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(120))
                .build()?,
        }))
    }

    /// The address of `key` as the ledger keeps it: `s3://<bucket>/<key>`.
    pub fn uri(&self, key: &str) -> String {
        format!("s3://{}/{key}", self.bucket.name())
    }

    /// Puts `body` at `key`.
    pub async fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> anyhow::Result<()> {
        let url = self
            .bucket
            .put_object(Some(&self.creds), key)
            .sign(SIGN_FOR);
        let mut request = self.client.put(url).body(body);
        if !content_type.is_empty() {
            request = request.header("content-type", content_type);
        }
        let response = request.send().await.context("reaching the archive")?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "the archive answered HTTP {status} to a put in bucket {}: {}",
            self.bucket.name(),
            response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>()
        );
        Ok(())
    }
}

/// The key a file is kept under: its SHA-256, and an extension from its name
/// or, failing that, its type.
pub fn key_for(sha256_hex: &str, name: &str, content_type: &str) -> String {
    let from_name = name
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| {
            (1..=8).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
    let ext = from_name
        .or_else(|| {
            mime_guess::get_mime_extensions_str(content_type)
                .and_then(|exts| exts.first())
                .map(|ext| ext.to_string())
        })
        .unwrap_or_else(|| "bin".into());
    format!("{sha256_hex}.{ext}")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Router, body::Bytes, extract::State, http::Uri, routing::put};

    use super::*;

    #[test]
    fn a_key_is_the_hash_and_an_extension() {
        let hash = "ab".repeat(32);
        assert_eq!(
            key_for(&hash, "Faktura 1187.PDF", "application/pdf"),
            format!("{hash}.pdf")
        );
        // Without one in the name, the extension is the type's.
        let jpeg = key_for(&hash, "scan", "image/jpeg");
        let ext = jpeg.strip_prefix(&format!("{hash}.")).unwrap();
        assert!(
            mime_guess::get_mime_extensions_str("image/jpeg")
                .unwrap()
                .contains(&ext),
            "{jpeg}"
        );
        assert_eq!(key_for(&hash, "x.../../etc", ""), format!("{hash}.bin"));
        assert_eq!(
            key_for(&hash, "", "application/x-unknown-thing"),
            format!("{hash}.bin")
        );
    }

    #[test]
    fn the_settings_are_all_or_none() {
        let some = Some("x");
        let endpoint = Some("http://127.0.0.1:9000");
        assert!(
            Archive::from_settings(None, None, "us-east-1", None, None)
                .unwrap()
                .is_none()
        );
        assert!(
            Archive::from_settings(Some(" "), None, "us-east-1", Some(""), None)
                .unwrap()
                .is_none()
        );
        let half = Archive::from_settings(endpoint, some, "us-east-1", some, None);
        assert!(half.is_err_and(|e| e.to_string().contains("half set")));
        let tls = Archive::from_settings(Some("https://s3.example"), some, "us-east-1", some, some);
        assert!(tls.is_err_and(|e| e.to_string().contains("http://")));
    }

    #[tokio::test]
    async fn an_original_is_put_signed_under_its_key() {
        type Put = (String, String, Vec<u8>);
        let puts: Arc<Mutex<Vec<Put>>> = Arc::default();
        let app = Router::new()
            .route(
                "/{*path}",
                put(
                    |State(puts): State<Arc<Mutex<Vec<Put>>>>, uri: Uri, body: Bytes| async move {
                        puts.lock().unwrap().push((
                            uri.path().to_string(),
                            uri.query().unwrap_or_default().to_string(),
                            body.to_vec(),
                        ));
                    },
                ),
            )
            .with_state(puts.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let archive = Archive::from_settings(
            Some(&endpoint),
            Some("household-originals"),
            "us-east-1",
            Some("mail-key"),
            Some("mail-secret"),
        )
        .unwrap()
        .unwrap();
        let key = key_for(&"cd".repeat(32), "faktura.pdf", "application/pdf");
        archive
            .put(&key, b"%PDF-1.7".to_vec(), "application/pdf")
            .await
            .unwrap();

        let puts = puts.lock().unwrap();
        assert_eq!(puts.len(), 1);
        let (path, query, body) = &puts[0];
        assert_eq!(path, &format!("/household-originals/{key}"));
        assert!(query.contains("X-Amz-Signature="), "{query}");
        assert!(query.contains("X-Amz-Credential=mail-key%2F"), "{query}");
        assert_eq!(body, b"%PDF-1.7");
        assert_eq!(archive.uri(&key), format!("s3://household-originals/{key}"));
    }
}
