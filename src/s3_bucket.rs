//! Bucket-level S3 calls: does the bucket exist (`HeadBucket`), and create it (`CreateBucket`).
//!
//! opendal only works inside a bucket that is already there, it has no call to create one. So these
//! two requests are sent directly, signed with `reqsign` (the signer opendal uses for everything else),
//! with the same endpoint, region and keys as the opendal operator.

use anyhow::{Context, anyhow, bail};
use reqsign::{AwsCredential, AwsV4Signer};
use reqwest::{Client, Method, Request, Response, StatusCode};
use std::time::Duration;
use url::Url;

/// Regions that are not a real location, a `CreateBucket` request for those has no body.
const REGIONS_WITHOUT_LOCATION: [&str; 2] = ["auto", "us-east-1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BucketState {
    /// The bucket is there and these keys may see it.
    Exists,
    /// There is no bucket with this name.
    Missing,
    /// The server refused to tell: wrong keys, keys without access to this bucket,
    /// or a bucket that belongs to someone else.
    Forbidden,
}

pub struct S3Bucket {
    client: Client,
    endpoint_url: String,
    region: String,
    bucket: String,
    credential: AwsCredential,
}

impl S3Bucket {
    pub fn new(
        key_id: String,
        secret: String,
        bucket: String,
        endpoint_url: String,
        s3_region: Option<&str>,
    ) -> anyhow::Result<Self> {
        if bucket.is_empty() {
            bail!("Bucket (`R2_BUCKET`) required for this operation.");
        }

        let client = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            // a redirected request would carry a signature for the wrong host; report the redirect instead
            .redirect(reqwest::redirect::Policy::none())
            .build()?;

        Ok(Self {
            client,
            endpoint_url,
            region: s3_region.unwrap_or("auto").to_string(),
            bucket,
            credential: AwsCredential {
                access_key_id: key_id,
                secret_access_key: secret,
                ..Default::default()
            },
        })
    }

    /// Path-style address of the bucket (`https://endpoint/bucket`), which every S3 server understands.
    fn url(&self) -> anyhow::Result<Url> {
        let endpoint = if self.endpoint_url.contains("://") {
            self.endpoint_url.clone()
        } else {
            format!("https://{}", self.endpoint_url)
        };

        let mut url = Url::parse(&endpoint)
            .with_context(|| format!("Invalid S3 endpoint `{}`", self.endpoint_url))?;
        url.path_segments_mut()
            .map_err(|()| anyhow!("Invalid S3 endpoint `{}`", self.endpoint_url))?
            .pop_if_empty()
            .push(&self.bucket);

        Ok(url)
    }

    async fn send(
        &self,
        method: Method,
        body: Option<String>,
    ) -> anyhow::Result<Response> {
        let mut request = Request::new(method, self.url()?);
        if let Some(body) = body {
            *request.body_mut() = Some(body.into());
        }

        AwsV4Signer::new("s3", &self.region)
            .sign(&mut request, &self.credential)
            .context("Could not sign the S3 request")?;

        self.client
            .execute(request)
            .await
            .with_context(|| format!("Could not reach the S3 endpoint `{}`", self.endpoint_url))
    }

    /// Ask the server whether the bucket exists.
    pub async fn state(&self) -> anyhow::Result<BucketState> {
        let response = self.send(Method::HEAD, None).await?;

        match response.status() {
            status if status.is_success() => Ok(BucketState::Exists),
            StatusCode::NOT_FOUND => Ok(BucketState::Missing),
            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => Ok(BucketState::Forbidden),
            // a HEAD response has no body, so the status is all there is
            status => bail!(
                "Unexpected answer from `{}` while looking for bucket `{}`: {status}{}",
                self.endpoint_url,
                self.bucket,
                if status.is_redirection() {
                    " (the bucket may live in another region, check `R2_REGION`)"
                } else {
                    ""
                }
            ),
        }
    }

    fn create_body(&self) -> Option<String> {
        if REGIONS_WITHOUT_LOCATION.contains(&self.region.as_str()) {
            return None;
        }

        // the region comes from the config; it is a plain identifier, but escape it anyway
        let region = self
            .region
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");

        Some(format!(
            r#"<CreateBucketConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LocationConstraint>{region}</LocationConstraint></CreateBucketConfiguration>"#
        ))
    }

    /// Create the bucket. A bucket that already exists and belongs to these keys is fine.
    pub async fn create(&self) -> anyhow::Result<()> {
        let response = self.send(Method::PUT, self.create_body()).await?;
        let status = response.status();

        if status.is_success() {
            return Ok(());
        }

        let body = response.text().await.unwrap_or_default();
        let error = S3Error::parse(status, &body);

        match error.code.as_str() {
            "BucketAlreadyOwnedByYou" => Ok(()),
            "BucketAlreadyExists" => bail!(
                "The name `{}` is already taken by a bucket of someone else, pick another name.",
                self.bucket
            ),
            _ if status == StatusCode::FORBIDDEN => bail!(
                "These S3 keys (`R2_ACCESS_KEY_ID`) are not allowed to create buckets ({error}). Create bucket `{}` yourself or use keys that may create buckets, then run `r2-d2 init` again.",
                self.bucket
            ),
            _ => bail!("The server refused to create the bucket: {error}"),
        }
    }
}

/// The interesting part of an S3 error document (`<Error><Code>..</Code><Message>..</Message></Error>`).
#[derive(Debug, PartialEq, Eq)]
struct S3Error {
    status: StatusCode,
    code: String,
    message: String,
}

impl S3Error {
    fn parse(
        status: StatusCode,
        body: &str,
    ) -> Self {
        Self {
            status,
            code: xml_text(body, "Code").unwrap_or_default(),
            message: xml_text(body, "Message").unwrap_or_default(),
        }
    }
}

impl std::fmt::Display for S3Error {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        match (self.code.is_empty(), self.message.is_empty()) {
            (false, false) => write!(f, "{}: {}", self.code, self.message),
            (false, true) => write!(f, "{}", self.code),
            (true, false) => write!(f, "{}: {}", self.status, self.message),
            (true, true) => write!(f, "{}", self.status),
        }
    }
}

/// Text of the first `<tag>...</tag>` in a small XML document. Enough for S3 error documents,
/// which are flat and never repeat these tags.
fn xml_text(
    xml: &str,
    tag: &str,
) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");

    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;

    let text = xml[start..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&");

    Some(text.trim().to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn bucket(
        endpoint: &str,
        region: Option<&str>,
    ) -> S3Bucket {
        S3Bucket::new(
            "key".to_string(),
            "secret".to_string(),
            "my-bucket".to_string(),
            endpoint.to_string(),
            region,
        )
        .expect("valid")
    }

    #[test]
    fn url_is_path_style() {
        for endpoint in ["http://127.0.0.1:9000", "http://127.0.0.1:9000/"] {
            assert_eq!(
                bucket(endpoint, None).url().expect("url").as_str(),
                "http://127.0.0.1:9000/my-bucket"
            );
        }

        assert_eq!(
            bucket("abc.r2.cloudflarestorage.com", None)
                .url()
                .expect("url")
                .as_str(),
            "https://abc.r2.cloudflarestorage.com/my-bucket"
        );
        assert_eq!(
            bucket("https://example.com/s3/", None)
                .url()
                .expect("url")
                .as_str(),
            "https://example.com/s3/my-bucket"
        );
    }

    #[test]
    fn empty_bucket_name_is_refused() {
        let result = S3Bucket::new(
            "key".to_string(),
            "secret".to_string(),
            String::new(),
            "http://127.0.0.1:9000".to_string(),
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn location_is_only_sent_for_real_regions() {
        assert_eq!(bucket("http://s3", None).create_body(), None);
        assert_eq!(bucket("http://s3", Some("auto")).create_body(), None);
        assert_eq!(bucket("http://s3", Some("us-east-1")).create_body(), None);

        let body = bucket("http://s3", Some("eu-west-1"))
            .create_body()
            .expect("body");
        assert!(body.contains("<LocationConstraint>eu-west-1</LocationConstraint>"));
    }

    #[test]
    fn s3_error_documents_are_understood() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<Error><Code>AccessDenied</Code><Message>Access &amp; things Denied</Message><RequestId>1</RequestId></Error>"#;
        let error = S3Error::parse(StatusCode::FORBIDDEN, body);

        assert_eq!(error.code, "AccessDenied");
        assert_eq!(error.to_string(), "AccessDenied: Access & things Denied");

        // not XML at all (a proxy in between, for example)
        let error = S3Error::parse(StatusCode::BAD_GATEWAY, "<html>oops</html>");
        assert_eq!(error.to_string(), "502 Bad Gateway");
    }

    // --- against a real S3 server -----------------------------------------------------------------------
    //
    // These are ignored by default. `scripts/s3-bucket-creation.sh` starts a throwaway S3 server, sets the
    // `R2D2_TEST_S3_*` variables and runs them with `cargo test -- --include-ignored`.

    /// Settings of the test server: endpoint, admin keys, and keys that may not create buckets.
    pub struct TestServer {
        pub endpoint: String,
        pub region: String,
        pub key_id: String,
        pub secret: String,
        pub limited_key_id: String,
        pub limited_secret: String,
    }

    impl TestServer {
        pub fn from_env() -> Self {
            let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());

            let endpoint = var("R2D2_TEST_S3_ENDPOINT").expect(
                "R2D2_TEST_S3_ENDPOINT (run these tests through scripts/s3-bucket-creation.sh)",
            );

            // a safety net: these tests create buckets, so they only ever talk to a server on this machine
            let host = Url::parse(&endpoint)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
                .unwrap_or_default();
            assert!(
                ["127.0.0.1", "localhost", "[::1]"].contains(&host.as_str()),
                "R2D2_TEST_S3_ENDPOINT has to be a local server, not `{endpoint}`"
            );

            Self {
                endpoint,
                region: var("R2D2_TEST_S3_REGION").unwrap_or_else(|| "us-east-1".to_string()),
                key_id: var("R2D2_TEST_S3_ACCESS_KEY_ID").expect("R2D2_TEST_S3_ACCESS_KEY_ID"),
                secret: var("R2D2_TEST_S3_SECRET_ACCESS_KEY")
                    .expect("R2D2_TEST_S3_SECRET_ACCESS_KEY"),
                limited_key_id: var("R2D2_TEST_S3_LIMITED_ACCESS_KEY_ID")
                    .expect("R2D2_TEST_S3_LIMITED_ACCESS_KEY_ID"),
                limited_secret: var("R2D2_TEST_S3_LIMITED_SECRET_ACCESS_KEY")
                    .expect("R2D2_TEST_S3_LIMITED_SECRET_ACCESS_KEY"),
            }
        }

        /// A bucket name that no earlier test (or test run) used.
        pub fn unique_name(prefix: &str) -> String {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            format!("{prefix}-{nanos}")
        }

        pub fn admin(
            &self,
            bucket: &str,
        ) -> S3Bucket {
            S3Bucket::new(
                self.key_id.clone(),
                self.secret.clone(),
                bucket.to_string(),
                self.endpoint.clone(),
                Some(&self.region),
            )
            .expect("valid")
        }

        pub fn limited(
            &self,
            bucket: &str,
        ) -> S3Bucket {
            S3Bucket::new(
                self.limited_key_id.clone(),
                self.limited_secret.clone(),
                bucket.to_string(),
                self.endpoint.clone(),
                Some(&self.region),
            )
            .expect("valid")
        }
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn missing_bucket_is_created() {
        let server = TestServer::from_env();
        let bucket = server.admin(&TestServer::unique_name("r2d2-created"));

        assert_eq!(bucket.state().await.expect("state"), BucketState::Missing);
        bucket.create().await.expect("create");
        assert_eq!(bucket.state().await.expect("state"), BucketState::Exists);
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn creating_an_existing_bucket_is_fine() {
        let server = TestServer::from_env();
        let bucket = server.admin(&TestServer::unique_name("r2d2-twice"));

        bucket.create().await.expect("create");
        bucket.create().await.expect("create again");
        assert_eq!(bucket.state().await.expect("state"), BucketState::Exists);
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn keys_without_permission_get_a_clear_error() {
        let server = TestServer::from_env();
        let name = TestServer::unique_name("r2d2-denied");
        let bucket = server.limited(&name);

        assert_eq!(bucket.state().await.expect("state"), BucketState::Missing);

        let error = bucket.create().await.expect_err("not allowed").to_string();
        assert!(error.contains("not allowed to create buckets"), "{error}");
        assert!(error.contains("AccessDenied"), "{error}");
        assert!(error.contains(&name), "{error}");

        // and nothing was created
        assert_eq!(
            server.admin(&name).state().await.expect("state"),
            BucketState::Missing
        );
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn wrong_keys_are_forbidden() {
        let server = TestServer::from_env();
        let name = TestServer::unique_name("r2d2-wrong-keys");
        server.admin(&name).create().await.expect("create");

        let stranger = S3Bucket::new(
            "nobody".to_string(),
            "nothing-nothing".to_string(),
            name,
            server.endpoint.clone(),
            Some(&server.region),
        )
        .expect("valid");

        assert_eq!(
            stranger.state().await.expect("state"),
            BucketState::Forbidden
        );
    }

    #[tokio::test]
    async fn unreachable_server_is_an_error() {
        // port 9 (discard) on localhost: nothing listens there
        let error = bucket("http://127.0.0.1:9", None)
            .state()
            .await
            .expect_err("nothing there")
            .to_string();
        assert!(error.contains("Could not reach the S3 endpoint"), "{error}");
    }
}
