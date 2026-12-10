use crate::commands::init::{CreateBucketBody, CreateBucketOptions};
use crate::commands::list::ListBucketOptions;
use crate::commands::wipe::DeleteBucketOptions;
use crate::config::{config_override, load_configfile};
use crate::helpers::IntoPythonError;
use crate::rustic_backends::r2_backend::R2Backend;
use crate::rustic_progress::ProgressBar;
use crate::s3_bucket::S3Bucket;
use anyhow::{Context, anyhow, bail};
use opendal::Operator;
use pyo3::PyResult;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder};
use resolve_path::PathResolveExt;
use rustic_core::{Repository, RepositoryOptions};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Formatter};
use std::io::BufReader;
use std::ops::{BitAnd, BitOr};
use std::path::{Path, PathBuf};
use url::Url;

const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4/";

#[cfg(test)]
thread_local! {
    /// Lets a test point the Cloudflare API calls of its own thread at a local stand-in server.
    static CLOUDFLARE_API_OVERRIDE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

fn cloudflare_api() -> String {
    #[cfg(test)]
    if let Some(url) = CLOUDFLARE_API_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return url;
    }

    CLOUDFLARE_API.to_string()
}

/// Empty values (`R2_BUCKET=`) count as missing.
fn get_from_config(
    config: &BTreeMap<String, String>,
    key: &str,
) -> Option<String> {
    config
        .get(key)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EmptyResponse {
    // different from () since this can still be loaded from a `map`
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApiResponse<T> {
    pub success: bool,
    pub errors: Option<Vec<ApiError>>,
    // pub messages: Option<Vec<String>>,
    pub messages: Option<Vec<Message>>,
    pub result: Option<T>,
}

impl<T> ApiResponse<T> {
    pub fn into_error(self) -> anyhow::Result<T> {
        if self.success {
            return self.result.map_or_else(
                || Err(anyhow!("Expected result data but got None!",)),
                |data| Ok(data),
            );
        }

        Err(self.errors.as_ref().map_or_else(
            || anyhow!("Something went wrong, but no specific information was provided."),
            |errors| {
                if errors.is_empty() {
                    anyhow!("Something went wrong, but no specific information was provided.")
                } else {
                    let mut msg = String::new();

                    for error in errors {
                        msg.push_str(&error.message);
                        msg.push('\n');
                    }

                    anyhow!("{}", msg.trim_end())
                }
            },
        ))
    }
}

impl<T> IntoPythonError<T> for ApiResponse<T> {
    fn to_python_error(
        self,
        hint: &str,
    ) -> PyResult<T> {
        if self.success {
            return self.result.map_or_else(
                || {
                    Err(PyRuntimeError::new_err(
                        "Expected result data but got None!",
                    ))
                },
                |data| Ok(data),
            );
        }

        Err(self.errors.as_ref().map_or_else(
            || {
                PyValueError::new_err(format!(
                    "Something went wrong for {hint}, but no specific information was provided."
                ))
            },
            |errors| {
                if errors.is_empty() {
                    PyValueError::new_err(format!(
                        "Something went wrong for {hint}, but no specific information was provided."
                    ))
                } else {
                    let mut msg = format!("[{hint}] ");

                    for error in errors {
                        msg.push_str(&error.message);
                        msg.push('\n');
                    }

                    PyValueError::new_err(msg)
                }
            },
        ))
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApiError {
    pub code: i32,
    pub message: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UsageResultData {
    pub end: Option<String>,

    #[serde(rename = "payloadSize")]
    pub payload_size: Option<String>,

    #[serde(rename = "metadataSize")]
    pub metadata_size: Option<String>,

    #[serde(rename = "objectCount")]
    pub object_count: Option<String>,

    #[serde(rename = "uploadCount")]
    pub upload_count: Option<String>,

    #[serde(rename = "infrequentAccessPayloadSize")]
    pub infrequent_access_payload_size: Option<String>,

    #[serde(rename = "infrequentAccessMetadataSize")]
    pub infrequent_access_metadata_size: Option<String>,

    #[serde(rename = "infrequentAccessObjectCount")]
    pub infrequent_access_object_count: Option<String>,

    #[serde(rename = "infrequentAccessUploadCount")]
    pub infrequent_access_upload_count: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BucketResultData {
    pub buckets: Vec<BucketData>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BucketData {
    pub name: String,
    pub creation_date: String,
    pub location: Option<String>,
    pub storage_class: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManagedBucketDomainData {
    #[serde(rename = "bucketId")]
    pub bucket_id: String,
    pub domain: String,
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CustomBucketDomainList {
    pub domains: Vec<CustomBucketDomainData>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CustomBucketDomainData {
    pub domain: String,
    pub enabled: bool,
    pub status: Option<CustomBucketDomainStatus>,
    // minDNS, zoneId, zoneName
}
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CustomBucketDomainStatus {
    ownership: String,
    ssl: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenVerifyData {
    pub id: String,
    pub status: String,
}

impl TokenVerifyData {
    pub fn ok(&self) -> bool {
        self.status == "active"
    }
}

/// Who an API token belongs to. Cloudflare keeps the two kinds apart, each with its own endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenOwner {
    /// Created in a user profile ("My Profile -> API Tokens").
    User,
    /// Created in an account ("Manage Account -> Account API Tokens").
    Account,
}

impl TokenOwner {
    /// Where the tokens of this kind live in the API (see [`R2D2::build_url`] for the two notations).
    const fn tokens_endpoint(self) -> &'static str {
        match self {
            Self::User => "/user/tokens",
            // relative to /accounts/<id>/r2/
            Self::Account => "../tokens",
        }
    }

    /// The permission a token of this kind needs before it may create other tokens.
    pub const fn permission_to_create_tokens(self) -> &'static str {
        match self {
            Self::User => {
                "`API Tokens: Edit` (user tokens: the \"Create additional tokens\" template)"
            },
            Self::Account => "`Account API Tokens: Edit`",
        }
    }
}

/// The permission group behind "Object Read & Write" in the dashboard: objects only, and it can be limited
/// to single buckets.
pub const BUCKET_ITEM_WRITE: &str = "Workers R2 Storage Bucket Item Write";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PermissionGroup {
    pub id: String,
    pub name: String,
}

/// A freshly created API token. The value is only ever shown in this one response.
#[derive(Deserialize, Clone)]
pub struct CreatedToken {
    pub id: String,
    pub value: String,
}

impl Debug for CreatedToken {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("CreatedToken")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// S3 credentials that only work for one bucket, and the API token they belong to.
#[derive(Clone, PartialEq, Eq)]
pub struct BucketAccessKeys {
    /// Also the id of the API token.
    pub access_key_id: String,
    pub secret_access_key: String,
    /// Name of the API token, as shown in the Cloudflare dashboard.
    pub token_name: String,
    pub owner: TokenOwner,
}

impl Debug for BucketAccessKeys {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("BucketAccessKeys")
            .field("access_key_id", &self.access_key_id)
            .field("token_name", &self.token_name)
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}

/// R2 takes the SHA-256 of an API token's value as the S3 secret that goes with it (and the token's id as
/// the access key id).
pub fn s3_secret_of_token(token_value: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;

    Sha256::digest(token_value.as_bytes()).iter().fold(
        String::with_capacity(64),
        |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        },
    )
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Message {
    #[serde(rename = "code")]
    pub code: u32,

    #[serde(rename = "message")]
    pub message: String,

    #[serde(rename = "type")]
    pub message_type: Option<String>,
}

trait SendAndHandle {
    async fn send_and_handle(self) -> anyhow::Result<String>;
    async fn send_and_parse<T: serde::de::DeserializeOwned>(self)
    -> anyhow::Result<ApiResponse<T>>;
}

impl SendAndHandle for RequestBuilder {
    async fn send_and_handle(self) -> anyhow::Result<String> {
        let resp = self.send().await;

        match resp {
            Ok(resp) => resp
                .text()
                .await
                .with_context(|| "Error reading response text"),
            Err(e) => Err(e).with_context(|| "Request error"),
        }
    }

    async fn send_and_parse<T: serde::de::DeserializeOwned>(
        self
    ) -> anyhow::Result<ApiResponse<T>> {
        let text = self.send_and_handle().await?;
        let buffer = BufReader::new(text.as_bytes());
        // normally, `serde_json::from_string` expects &str but that requires a lifetime
        // and `text` doesn't live that long.
        // So using `serde owned` with a buffer works better in this scenario.
        let result: ApiResponse<T> = serde_json::de::from_reader(buffer)?;

        Ok(result)
    }
}

#[derive(Debug)]
pub enum Direction {
    ASC,
    DESC,
}

impl Direction {
    pub const fn default() -> Self {
        Self::ASC
    }
}

impl Display for Direction {
    // instead of ToString
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        let str = match self {
            Self::ASC => String::from("asc"),
            Self::DESC => String::from("desc"),
        };
        write!(f, "{str}")
    }
}

impl From<Direction> for String {
    fn from(val: Direction) -> Self {
        val.to_string()
    }
}

pub trait QueryString {
    fn to_query(&self) -> String;
}

pub fn to_query_part<T: Into<String>>(
    key: &str,
    value: T,
) -> String {
    format!("{}={}", key, value.into())
}

pub type ResticRepository = Repository<ProgressBar, ()>;
// pub type ResticRepository = Repository<ProgressOptions, ()>;

#[derive(Debug, Clone, Hash, Eq, PartialEq, Ord, PartialOrd, Default)]
pub struct R2D2Builder {
    account_id: Option<String>,
    apikey: Option<String>,
    aws_access_key_id: Option<String>,
    aws_secret_access_key: Option<String>,
    bucket: Option<String>,
    repo_password: Option<String>,
    endpoint: Option<String>,
    s3_region: Option<String>,
}

/// Where configuration is read from, lowest priority first:
/// global files, then project files (or the `--config` file instead), then environment variables.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct ConfigSources {
    pub global: Vec<PathBuf>,
    pub project: Vec<PathBuf>,
    /// Set by `--config`; replaces the project files.
    pub explicit: Option<PathBuf>,
    /// Normally a `--config` file has to exist; `init` may still have to create it.
    pub allow_missing_explicit: bool,
    /// `R2_*` environment variables; these override every file.
    pub env: BTreeMap<String, String>,
}

impl ConfigSources {
    /// The default locations plus the `--config` override and the process environment.
    pub fn discover() -> Self {
        let resolve = |path: &str| -> PathBuf { Path::new(path).resolve().into() };

        let env = std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(key, _)| key.starts_with("R2_"))
            .collect();

        Self {
            global: vec![resolve("~/.config/.r2"), resolve("~/.r2")],
            project: vec![resolve(".r2"), resolve(".env")],
            explicit: config_override(),
            allow_missing_explicit: false,
            env,
        }
    }

    /// Add a value that beats everything else, for command line flags like `--bucket`.
    #[must_use]
    pub fn with_override(
        mut self,
        key: &str,
        value: Option<&str>,
    ) -> Self {
        if let Some(value) = value {
            self.env.insert(key.to_string(), value.to_string());
        }
        self
    }

    /// Human readable list of everything that was consulted, for error messages.
    fn describe(&self) -> String {
        let mut places: Vec<String> = self
            .global
            .iter()
            .map(|path| path.display().to_string())
            .collect();

        if let Some(explicit) = &self.explicit {
            places.push(format!("{} (--config)", explicit.display()));
        } else {
            places.extend(self.project.iter().map(|path| path.display().to_string()));
        }

        places.push("environment variables".to_string());
        places.iter().fold(String::new(), |mut list, place| {
            list.push_str("\n  - ");
            list.push_str(place);
            list
        })
    }
}

/// Which settings a command needs; anything else may be absent.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Requirements {
    /// `R2_ACCOUNT_ID`, for Cloudflare API calls about the account (buckets, usage)
    pub account_id: bool,
    /// `R2_API_TOKEN`, for any Cloudflare API call
    pub api_token: bool,
    /// S3 access (`R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY` and an endpoint)
    pub s3: bool,
    pub bucket: bool,
    pub repo_password: bool,
}

impl Requirements {
    pub const NONE: Self = Self {
        account_id: false,
        api_token: false,
        s3: false,
        bucket: false,
        repo_password: false,
    };

    pub const ALL: Self = Self {
        account_id: true,
        api_token: true,
        s3: true,
        bucket: true,
        repo_password: true,
    };

    /// The same, minus the repository password (`init` asks for that one last).
    #[must_use]
    pub const fn without_repo_password(mut self) -> Self {
        self.repo_password = false;
        self
    }

    /// Enough to talk to the restic repository in the bucket (backup, restore, snapshots, forget, prune).
    pub const REPOSITORY: Self = Self {
        s3: true,
        bucket: true,
        repo_password: true,
        ..Self::NONE
    };

    /// Enough to have the API token checked (`auth`). The account id is used when it is there.
    pub const API_TOKEN: Self = Self {
        api_token: true,
        ..Self::NONE
    };

    /// Enough for Cloudflare API calls about the account (`overview`).
    pub const API: Self = Self {
        account_id: true,
        api_token: true,
        ..Self::NONE
    };

    /// Enough for Cloudflare API calls about the configured bucket (its usage).
    pub const BUCKET_API: Self = Self {
        bucket: true,
        ..Self::API
    };

    /// Enough to read and write objects in the bucket, without a restic repository (`upload`).
    pub const OBJECTS: Self = Self {
        s3: true,
        bucket: true,
        ..Self::NONE
    };
}

#[derive(Serialize, Deserialize, Clone, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub struct R2D2 {
    account_id: Option<String>,
    apikey: Option<String>,
    aws_access_key_id: Option<String>,
    aws_secret_access_key: Option<String>,
    pub bucket: Option<String>,
    repo_password: Option<String>,
    endpoint_url: String,
    s3_region: Option<String>,
}

macro_rules! bucket_request {
    ($self:expr, $bucket:expr) => {{
        let bucket = $self.bucket_or(&$bucket)?;
        let path = format!("buckets/{}", bucket);

        let Some(request) = $self.request_get(&path) else {
            bail!("Request for '{}' could not be set up.", path);
        };

        request.send_and_parse().await
    }};
    ($self:expr, $bucket:expr, $($path:expr),+) => {{
        let bucket = $self.bucket_or(&$bucket)?;
        let path = format!("buckets/{}{}", bucket, concat!("/", $("/", $path),*));

        let Some(request) = $self.request_get(&path) else {
            bail!("Request for '{}' could not be set up.", path);
        };

        request.send_and_parse().await
    }};
}

macro_rules! api_to_python {
    ($self:expr, $endpoint:ident $(, $args:expr)*) => {
        $self
            .$endpoint($($args),*)
            .await
            .to_python_error(stringify!($endpoint))?
            .to_python_error(stringify!($endpoint))
    };
}

// Config1 & Config2 -> overwrite existing
impl BitAnd for R2D2Builder {
    type Output = Self;

    fn bitand(
        self,
        rhs: Self,
    ) -> Self::Output {
        Self {
            account_id: rhs.account_id.or(self.account_id),
            apikey: rhs.apikey.or(self.apikey),
            aws_access_key_id: rhs.aws_access_key_id.or(self.aws_access_key_id),
            aws_secret_access_key: rhs.aws_secret_access_key.or(self.aws_secret_access_key),
            bucket: rhs.bucket.or(self.bucket),
            repo_password: rhs.repo_password.or(self.repo_password),
            endpoint: rhs.endpoint.or(self.endpoint),
            s3_region: rhs.s3_region.or(self.s3_region),
        }
    }
}

// Config1 | Config2 -> fill missing
impl BitOr for R2D2Builder {
    type Output = Self;

    fn bitor(
        self,
        rhs: Self,
    ) -> Self::Output {
        Self {
            account_id: self.account_id.or(rhs.account_id),
            apikey: self.apikey.or(rhs.apikey),
            aws_access_key_id: self.aws_access_key_id.or(rhs.aws_access_key_id),
            aws_secret_access_key: self.aws_secret_access_key.or(rhs.aws_secret_access_key),
            bucket: self.bucket.or(rhs.bucket),
            repo_password: self.repo_password.or(rhs.repo_password),
            endpoint: self.endpoint.or(rhs.endpoint),
            s3_region: self.s3_region.or(rhs.s3_region),
        }
    }
}

impl R2D2Builder {
    pub fn from_map(config: &BTreeMap<String, String>) -> Self {
        Self {
            account_id: get_from_config(config, "R2_ACCOUNT_ID"),
            apikey: get_from_config(config, "R2_API_TOKEN"),
            bucket: get_from_config(config, "R2_BUCKET"),
            aws_access_key_id: get_from_config(config, "R2_ACCESS_KEY_ID"),
            aws_secret_access_key: get_from_config(config, "R2_SECRET_ACCESS_KEY"),
            repo_password: get_from_config(config, "R2_REPO_PASSWORD"),
            endpoint: get_from_config(config, "R2_ENDPOINT"),
            s3_region: get_from_config(config, "R2_REGION"),
        }
    }

    /// Read one config file; a file that does not exist yields an empty builder.
    pub fn from_path(path: &Path) -> anyhow::Result<Self> {
        Ok(load_configfile(path)?
            .as_ref()
            .map_or_default(Self::from_map))
    }

    /// Only the config files, without the environment: what is actually stored on disk.
    pub fn from_files(sources: &ConfigSources) -> anyhow::Result<Self> {
        let mut combined = Self::default();

        for path in &sources.global {
            combined = combined & Self::from_path(path)?;
        }

        if let Some(explicit) = &sources.explicit {
            if !explicit.is_file() && !sources.allow_missing_explicit {
                bail!(
                    "Config file `{}` (--config) does not exist.",
                    explicit.display()
                );
            }
            combined = combined & Self::from_path(explicit)?;
        } else {
            for path in &sources.project {
                let is_dotenv = path.file_name().is_some_and(|name| name == ".env");

                let settings = match Self::from_path(path) {
                    Ok(settings) => settings,
                    // a `.env` is shared with other tools and may use syntax we do not understand;
                    // that should not break r2-d2.
                    Err(err) if is_dotenv => {
                        eprintln!("Warning: ignoring {err:#}");
                        Self::default()
                    },
                    Err(err) => return Err(err),
                };
                combined = combined & settings;
            }
        }

        Ok(combined)
    }

    /// Combine all sources: later (more specific) sources overwrite earlier ones.
    pub fn from_sources(sources: &ConfigSources) -> anyhow::Result<Self> {
        // use & to overwrite
        // use | to fill
        Ok(Self::from_files(sources)? & Self::from_map(&sources.env))
    }

    pub const fn has_custom_endpoint(&self) -> bool {
        self.endpoint.is_some()
    }

    /// Whether these settings point at Cloudflare R2 (and not at another S3-compatible service),
    /// see [`R2D2::is_cloudflare`].
    pub fn is_cloudflare(&self) -> bool {
        self.endpoint
            .as_deref()
            .is_none_or(|endpoint| endpoint.ends_with(R2_BASE_URL))
    }

    pub const fn has_repo_password(&self) -> bool {
        self.repo_password.is_some()
    }

    pub const fn has_access_keys(&self) -> bool {
        self.aws_access_key_id.is_some() && self.aws_secret_access_key.is_some()
    }

    /// One of the two is enough to not create new keys: the other half is missing, not the pair.
    pub const fn has_any_access_key(&self) -> bool {
        self.aws_access_key_id.is_some() || self.aws_secret_access_key.is_some()
    }

    /// The non-secret, project-level settings of `self` that are not yet stored in `stored`,
    /// as lines for a config file. Credentials are deliberately left out.
    pub fn unsaved_project_settings(
        &self,
        stored: &Self,
    ) -> BTreeMap<String, String> {
        let candidates = [
            ("R2_BUCKET", &self.bucket, &stored.bucket),
            ("R2_ENDPOINT", &self.endpoint, &stored.endpoint),
            ("R2_REGION", &self.s3_region, &stored.s3_region),
        ];

        candidates
            .into_iter()
            .filter(|(_, wanted, saved)| wanted != saved)
            .filter_map(|(key, wanted, _)| Some((key.to_string(), wanted.clone()?)))
            .collect()
    }

    pub fn missing(
        &self,
        requirements: Requirements,
    ) -> Vec<&'static str> {
        let mut result = Vec::new();

        if requirements.account_id && self.account_id.is_none() {
            result.push("R2_ACCOUNT_ID");
        }
        if requirements.api_token && self.apikey.is_none() {
            result.push("R2_API_TOKEN");
        }
        if requirements.s3 {
            if self.account_id.is_none() && self.endpoint.is_none() && !requirements.account_id {
                result.push("R2_ACCOUNT_ID (or R2_ENDPOINT)");
            }
            if self.aws_access_key_id.is_none() {
                result.push("R2_ACCESS_KEY_ID");
            }
            if self.aws_secret_access_key.is_none() {
                result.push("R2_SECRET_ACCESS_KEY");
            }
        }
        if requirements.bucket && self.bucket.is_none() {
            result.push("R2_BUCKET");
        }
        if requirements.repo_password && self.repo_password.is_none() {
            result.push("R2_REPO_PASSWORD");
        }

        result
    }

    pub fn build(
        self,
        requirements: Requirements,
    ) -> anyhow::Result<R2D2> {
        let missing = self.missing(requirements);
        if !missing.is_empty() {
            bail!("Incomplete config, missing: {}", missing.join(", "));
        }

        let endpoint_url = match (self.endpoint, &self.account_id) {
            (Some(endpoint), _) => endpoint,
            (None, Some(account_id)) => format!("https://{account_id}.{R2_BASE_URL}"),
            // only reachable when S3 access is not required
            (None, None) => String::new(),
        };

        Ok(R2D2 {
            account_id: self.account_id,
            apikey: self.apikey,
            aws_access_key_id: self.aws_access_key_id,
            aws_secret_access_key: self.aws_secret_access_key,
            bucket: self.bucket,
            repo_password: self.repo_password,
            endpoint_url,
            s3_region: self.s3_region,
        })
    }
}

const R2_BASE_URL: &str = "r2.cloudflarestorage.com";

impl TryFrom<R2D2Builder> for R2D2 {
    type Error = anyhow::Error;

    fn try_from(value: R2D2Builder) -> Result<Self, Self::Error> {
        value.build(Requirements::ALL)
    }
}

const ERROCODE_BUCKET_NOT_EXIST: i32 = 10006;

impl R2D2 {
    // low-level: config, setup stuff:

    /// Load the config for a command that needs every setting.
    pub fn guess() -> anyhow::Result<Self> {
        Self::guess_for(Requirements::ALL)
    }

    /// Load the config from the default sources, requiring only what the command needs.
    pub fn guess_for(requirements: Requirements) -> anyhow::Result<Self> {
        Self::from_sources(&ConfigSources::discover(), requirements)
    }

    pub fn from_sources(
        sources: &ConfigSources,
        requirements: Requirements,
    ) -> anyhow::Result<Self> {
        let settings = R2D2Builder::from_sources(sources)?;
        let missing = settings.missing(requirements);

        if !missing.is_empty() {
            bail!(
                "No complete config could be found.\nMissing: {}\nLooked in:{}\nRun `r2-d2 init` to set things up, or provide the missing values as environment variables.",
                missing.join(", "),
                sources.describe()
            );
        }

        settings.build(requirements)
    }

    pub const fn has_account_id(&self) -> bool {
        self.account_id.is_some()
    }

    /// The Cloudflare API (bucket management, usage) needs an account id and API token.
    pub const fn has_api_access(&self) -> bool {
        self.account_id.is_some() && self.apikey.is_some()
    }

    pub fn bucket_or(
        &self,
        bucket: &Option<String>,
    ) -> anyhow::Result<String> {
        let Some(bucket) = bucket.as_ref().or(self.bucket.as_ref()) else {
            bail!("Bucket (`R2_BUCKET`) required for this operation.");
        };

        Ok(bucket.to_string())
    }

    pub fn bucket_or_default(&self) -> String {
        self.bucket.clone().unwrap_or_default()
    }

    // /// `SharedCredentialsProvider` eats self so it needs to be owned.
    // pub fn into_s3(self) -> anyhow::Result<S3Client> {
    //     let url = self.endpoint_url();
    //     let region = Region::from_static("auto");
    //     let provider = SharedCredentialsProvider::new(self);
    //
    //     let shared_config = SdkConfig::builder()
    //         .region(Some(region))
    //         .endpoint_url(url)
    //         .credentials_provider(provider)
    //         .stalled_stream_protection(
    //             // allow low throughput (otherwise you get DispatchFailure/ThroughputBelowMinimum)
    //             StalledStreamProtectionConfig::enabled()
    //                 .upload_enabled(false)
    //                 .build(),
    //         )
    //         .build();
    //
    //     Ok(S3Client::new(&shared_config))
    // }

    pub fn is_cloudflare(&self) -> bool {
        self.endpoint_url.ends_with(R2_BASE_URL)
    }

    pub fn into_opendal_backend(self) -> anyhow::Result<R2Backend> {
        R2Backend::try_new(
            self.aws_access_key_id.unwrap_or_default(),
            self.aws_secret_access_key.unwrap_or_default(),
            self.bucket.unwrap_or_default(),
            self.endpoint_url,
            self.s3_region.as_deref(),
        )
    }

    /// Bucket-level S3 calls (exists, create) with the same endpoint and keys as the opendal backend.
    pub fn s3_bucket(&self) -> anyhow::Result<S3Bucket> {
        S3Bucket::new(
            self.aws_access_key_id.clone().unwrap_or_default(),
            self.aws_secret_access_key.clone().unwrap_or_default(),
            self.bucket.clone().unwrap_or_default(),
            self.endpoint_url.clone(),
            self.s3_region.as_deref(),
        )
    }

    pub fn into_opendal_operator(self) -> anyhow::Result<Operator> {
        let backend = self.into_opendal_backend()?;

        Ok(backend.into_operator())
    }

    pub fn into_rustic(self) -> anyhow::Result<ResticRepository> {
        let Some(password) = self.repo_password.clone() else {
            bail!("Cannot start Rustic without a repo password.")
        };

        let repo_opts = RepositoryOptions::default().password(password);

        let backend = self.into_opendal_backend()?;
        let backends = backend.into_backends();

        let progress_bar = ProgressBar::default();
        let repo = Repository::new_with_progress(&repo_opts, &backends, progress_bar)?;

        Ok(repo)
    }

    // pub fn endpoint_url(&self) -> String {
    //     format!("https://{}.r2.cloudflarestorage.com", &self.account_id,)
    // }

    pub fn build_url(
        &self,
        endpoint: &str,
    ) -> Option<Url> {
        let mut endpoint = endpoint; // clone
        let api = cloudflare_api();
        let base = if endpoint.starts_with('/') {
            endpoint = endpoint.strip_prefix("/").unwrap_or(endpoint);
            Url::parse(&api).ok()?
        } else {
            let base_url = format!("{}/accounts/{}/r2/", api, self.account_id.as_ref()?);
            Url::parse(&base_url).ok()?
        };

        base.join(endpoint).ok()
    }

    /// See: [https://developers.cloudflare.com/api/resources/r2/](https://developers.cloudflare.com/api/resources/r2/)
    pub fn request_get(
        &self,
        endpoint: &str,
    ) -> Option<RequestBuilder> {
        let client = Client::new();
        let url = self.build_url(endpoint)?.to_string();
        let request = client.get(url);

        self.headers().map(|headers| request.headers(headers))
    }

    pub fn request_post<T: Serialize + ?Sized>(
        &self,
        endpoint: &str,
        json: Option<&T>,
    ) -> Option<RequestBuilder> {
        let client = Client::new();
        let url = self.build_url(endpoint)?.to_string();
        let mut request = client.post(url);

        if let Some(json_data) = json {
            request = request.json(json_data)
        }

        self.headers().map(|headers| request.headers(headers))
    }

    // todo: request POST/PUT/...

    pub fn request_delete(
        &self,
        endpoint: &str,
    ) -> Option<RequestBuilder> {
        let client = Client::new();
        let url = self.build_url(endpoint)?.to_string();
        let request = client.delete(url);

        self.headers().map(|headers| request.headers(headers))
    }

    /// The R2 jurisdiction this account endpoint belongs to (`https://<account>.eu.r2.cloudflarestorage.com`),
    /// if any. Buckets in a jurisdiction are invisible to API calls that do not name it.
    pub fn jurisdiction(&self) -> Option<&'static str> {
        let host = Url::parse(&self.endpoint_url)
            .ok()?
            .host_str()?
            .to_lowercase();
        let account_part = host.strip_suffix(R2_BASE_URL)?;

        if account_part.ends_with(".eu.") {
            Some("eu")
        } else if account_part.ends_with(".fedramp.") {
            Some("fedramp")
        } else {
            None
        }
    }

    pub fn headers(&self) -> Option<HeaderMap> {
        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", self.apikey.as_ref()?);
        headers.insert("Authorization", bearer.parse().ok()?);

        if let Some(jurisdiction) = self.jurisdiction() {
            headers.insert("cf-r2-jurisdiction", jurisdiction.parse().ok()?);
        }

        Some(headers)
    }

    // /// this function is async becuase `provider::future::ProvideCredentials` expects that
    // #[allow(clippy::unused_async)]
    // pub async fn aws_credentials(&self) -> Result<Credentials, CredentialsError> {
    //     let (Some(key_id), Some(secret)) = (&self.aws_access_key_id, &self.aws_secret_access_key)
    //     else {
    //         return Err(CredentialsError::invalid_configuration(
    //             "`R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY` are required for `upload`.",
    //         ));
    //     };
    //
    //     Ok(Credentials::new(key_id, secret, None, None, "r2-d2"))
    // }

    pub fn set_bucket(
        &mut self,
        bucket: Option<String>,
    ) {
        self.bucket = bucket;
    }

    pub fn set_repo_password(
        &mut self,
        password: String,
    ) {
        self.repo_password = Some(password);
    }

    pub fn set_access_keys(
        &mut self,
        access_key_id: String,
        secret_access_key: String,
    ) {
        self.aws_access_key_id = Some(access_key_id);
        self.aws_secret_access_key = Some(secret_access_key);
    }

    pub const fn has_access_keys(&self) -> bool {
        self.aws_access_key_id.is_some() && self.aws_secret_access_key.is_some()
    }

    // medium level (api endpoints):

    async fn verify_as(
        &self,
        owner: TokenOwner,
    ) -> anyhow::Result<ApiResponse<TokenVerifyData>> {
        let endpoint = format!("{}/verify", owner.tokens_endpoint());
        let Some(request) = self.request_get(&endpoint) else {
            bail!("Request for '{}' could not be set up.", "verify");
        };

        request.send_and_parse().await
    }

    /// Check the API token.
    ///
    /// Cloudflare has two kinds of tokens with each their own verify endpoint: user tokens (created in a
    /// profile) and account tokens (created in an account). The other kind is simply "invalid" to each
    /// endpoint, so both are tried.
    pub async fn verify(&self) -> anyhow::Result<ApiResponse<TokenVerifyData>> {
        let as_user_token = self.verify_as(TokenOwner::User).await?;
        if as_user_token.success {
            return Ok(as_user_token);
        }

        match self.verify_as(TokenOwner::Account).await {
            Ok(as_account_token) if as_account_token.success => Ok(as_account_token),
            // neither worked (or there is no account id to ask with): the answer for a user token is the one
            // people expect to see
            _ => Ok(as_user_token),
        }
    }

    /// Which kind of token `R2_API_TOKEN` is; an error when it is not a working token at all.
    pub async fn token_owner(&self) -> anyhow::Result<TokenOwner> {
        let as_user_token = self.verify_as(TokenOwner::User).await?;
        if as_user_token.success
            && as_user_token
                .result
                .as_ref()
                .is_some_and(TokenVerifyData::ok)
        {
            return Ok(TokenOwner::User);
        }

        match self.verify_as(TokenOwner::Account).await {
            Ok(as_account_token)
                if as_account_token.success
                    && as_account_token
                        .result
                        .as_ref()
                        .is_some_and(TokenVerifyData::ok) =>
            {
                Ok(TokenOwner::Account)
            },
            _ => Err(as_user_token
                .into_error()
                .err()
                .unwrap_or_else(|| anyhow!("the token is not active"))
                .context("`R2_API_TOKEN` is not a working API token")),
        }
    }

    /// Look up a permission group by its exact name, among the ones tokens of this kind can hand out.
    ///
    /// Listing the groups takes the same permission as creating tokens does, so a token that may not create
    /// tokens already fails here.
    pub async fn permission_group(
        &self,
        owner: TokenOwner,
        name: &str,
    ) -> anyhow::Result<PermissionGroup> {
        let query: String = url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
        let endpoint = format!("{}/permission_groups?name={query}", owner.tokens_endpoint());
        let Some(request) = self.request_get(&endpoint) else {
            bail!("Request for '{}' could not be set up.", "permission groups");
        };

        let groups: Vec<PermissionGroup> = request
            .send_and_parse()
            .await
            .and_then(ApiResponse::into_error)?;

        // not relying on the server to filter
        groups
            .into_iter()
            .find(|group| group.name == name)
            .ok_or_else(|| {
                anyhow!("Cloudflare does not offer the permission `{name}` to this token.")
            })
    }

    /// The name a bucket goes by in the policy of an API token.
    fn bucket_resource(
        &self,
        bucket: &str,
    ) -> anyhow::Result<String> {
        let Some(account_id) = &self.account_id else {
            bail!("`R2_ACCOUNT_ID` is needed to create access keys.");
        };
        let jurisdiction = self.jurisdiction().unwrap_or("default");

        Ok(format!(
            "com.cloudflare.edge.r2.bucket.{account_id}_{jurisdiction}_{bucket}"
        ))
    }

    /// Create an API token that may read and write the objects of one bucket and nothing else, and derive
    /// the S3 credentials from it.
    ///
    /// The token is created next to `R2_API_TOKEN`: as a user token when that is one, as an account token
    /// otherwise. `R2_API_TOKEN` has to be allowed to create tokens, which a token that only manages R2 is not.
    pub async fn create_bucket_access_keys(
        &self,
        bucket: &str,
    ) -> anyhow::Result<BucketAccessKeys> {
        let resource = self.bucket_resource(bucket)?;
        let owner = self.token_owner().await?;

        let not_allowed = || {
            format!(
                "`R2_API_TOKEN` is not allowed to create API tokens (that takes the permission {})",
                owner.permission_to_create_tokens()
            )
        };

        let group = self
            .permission_group(owner, BUCKET_ITEM_WRITE)
            .await
            .with_context(not_allowed)?;

        let token_name = format!("r2-d2: {bucket}");
        let body = serde_json::json!({
            "name": token_name,
            "policies": [{
                "effect": "allow",
                "resources": { resource: "*" },
                "permission_groups": [{ "id": group.id }],
            }],
        });

        let Some(request) = self.request_post(owner.tokens_endpoint(), Some(&body)) else {
            bail!("Request for '{}' could not be set up.", "create token");
        };

        let token: CreatedToken = request
            .send_and_parse()
            .await
            .and_then(ApiResponse::into_error)
            .with_context(not_allowed)?;

        Ok(BucketAccessKeys {
            secret_access_key: s3_secret_of_token(&token.value),
            access_key_id: token.id,
            token_name,
            owner,
        })
    }

    /// Delete an API token (and with it the S3 credentials derived from it).
    pub async fn delete_api_token(
        &self,
        owner: TokenOwner,
        token_id: &str,
    ) -> anyhow::Result<()> {
        let endpoint = format!("{}/{token_id}", owner.tokens_endpoint());
        let Some(request) = self.request_delete(&endpoint) else {
            bail!("Request for '{}' could not be set up.", "delete token");
        };

        let response: ApiResponse<serde_json::Value> = request.send_and_parse().await?;
        if response.success {
            Ok(())
        } else {
            response.into_error().map(|_| ())
        }
    }

    pub async fn verify_py(&self) -> PyResult<TokenVerifyData> {
        api_to_python!(self, verify)
    }

    pub async fn bucket(
        &self,
        bucket: Option<String>,
    ) -> anyhow::Result<ApiResponse<BucketData>> {
        bucket_request!(self, bucket)
    }

    /// Show info for current bucket
    pub async fn bucket_py(
        &self,
        bucket: Option<String>,
    ) -> PyResult<BucketData> {
        api_to_python!(self, bucket, bucket)
    }

    /// Ask the Cloudflare API whether the bucket exists.
    ///
    /// Only "this bucket does not exist" counts as no. Any other failure (a wrong or too limited API token,
    /// a wrong account id) says nothing about the bucket and is returned as an error.
    pub async fn bucket_exists(
        &self,
        bucket: Option<String>,
    ) -> anyhow::Result<bool> {
        let info = self.bucket(bucket).await?;

        let not_found = info.errors.as_ref().is_some_and(|errors| {
            errors
                .iter()
                .any(|error| error.code == ERROCODE_BUCKET_NOT_EXIST)
        });

        if not_found && !info.success {
            return Ok(false);
        }

        info.into_error().map(|_| true)
    }

    pub async fn bucket_domains(
        &self,
        bucket: Option<String>,
    ) -> anyhow::Result<Vec<String>> {
        let mut domains = self
            .bucket_custom_domains(bucket.clone())
            .await
            .unwrap_or_default();

        if let Ok(managed) = self.bucket_managed_domain(bucket).await {
            domains.push(managed);
        }

        Ok(domains)
    }

    pub async fn bucket_domain(
        &self,
        bucket: Option<String>,
    ) -> Option<Url> {
        let Ok(mut domains) = self.bucket_domains(bucket).await else {
            return None;
        };

        let domain = domains.pop()?;
        let domain_with_schema = format!("https://{domain}");

        Url::parse(&domain_with_schema).ok()
    }

    pub async fn bucket_custom_domains(
        &self,
        bucket: Option<String>,
    ) -> anyhow::Result<Vec<String>> {
        let resp: CustomBucketDomainList =
            bucket_request!(self, bucket, "domains/custom")?.into_error()?;

        Ok(resp
            .domains
            .into_iter()
            .filter_map(|item| item.enabled.then_some(item.domain))
            .collect())
    }

    pub async fn bucket_managed_domain(
        &self,
        bucket: Option<String>,
    ) -> anyhow::Result<String> {
        let resp: ManagedBucketDomainData =
            bucket_request!(self, bucket, "domains/managed")?.into_error()?;

        if !resp.enabled {
            bail!("Managed domain disabled!")
        }

        Ok(resp.domain)
    }

    pub async fn usage(
        &self,
        bucket: Option<String>,
    ) -> anyhow::Result<ApiResponse<UsageResultData>> {
        bucket_request!(self, bucket, "/usage?=null")
    }

    /// Show usage for current bucket
    pub async fn usage_py(
        &self,
        bucket: Option<String>,
    ) -> PyResult<UsageResultData> {
        api_to_python!(self, usage, bucket)
    }

    pub async fn list(
        &self,
        _options: Option<ListBucketOptions>,
    ) -> anyhow::Result<ApiResponse<BucketResultData>> {
        let Some(request) = self.request_get("buckets") else {
            bail!("Request for '{}' could not be set up.", "usage");
        };

        // let options = options.unwrap_or_default();
        // todo: use options for:
        //  cursor (for pagination), direction, name_contains, order, per_page, start_after

        request.send_and_parse().await
    }

    /// List buckets
    pub async fn list_py(
        &self,
        options: Option<ListBucketOptions>,
    ) -> PyResult<Vec<BucketData>> {
        // todo: cursor (for pagination), direction, name_contains, order, per_page, start_after
        let data = api_to_python!(self, list, options)?;

        Ok(data.buckets)
    }

    pub async fn create_bucket(
        &self,
        bucket: &str,
        options: Option<CreateBucketOptions>,
    ) -> anyhow::Result<ApiResponse<BucketData>> {
        let options = options.unwrap_or_default();

        let body = options.body.unwrap_or_else(|| CreateBucketBody {
            name: bucket.to_owned(),
        });

        let Some(mut request) = self.request_post("buckets", Some(&body)) else {
            bail!("Request for '{}' could not be set up.", "create bucket");
        };

        if let Some(headers) = options.headers {
            request = request.headers(headers.into())
        }

        request.send_and_parse().await
    }

    pub async fn create_bucket_py(
        &self,
        bucket: &str,
        options: Option<CreateBucketOptions>,
    ) -> PyResult<BucketData> {
        api_to_python!(self, create_bucket, bucket, options)
    }

    pub async fn delete_bucket(
        &self,
        bucket: &str,
        _options: Option<DeleteBucketOptions>,
    ) -> anyhow::Result<ApiResponse<EmptyResponse>> {
        let endpoint = format!("buckets/{bucket}");
        let Some(request) = self.request_delete(&endpoint) else {
            bail!("Request for '{}' could not be set up.", "usage");
        };

        request.send_and_parse().await
    }

    pub async fn delete_bucket_py(
        &self,
        bucket: &str,
        options: Option<DeleteBucketOptions>,
    ) -> PyResult<EmptyResponse> {
        api_to_python!(self, delete_bucket, bucket, options)
    }
}

/// Deliberately without credentials, so a stray `{:?}` can never print secrets.
impl Debug for R2D2 {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("R2D2")
            .field("bucket", &self.bucket)
            .field("endpoint_url", &self.endpoint_url)
            .finish_non_exhaustive()
    }
}

impl Display for R2D2 {
    fn fmt(
        &self,
        f: &mut Formatter<'_>,
    ) -> std::fmt::Result {
        // convert to toml:
        let toml = toml::to_string(&self).unwrap_or_default();
        write!(f, "{toml}")
    }
}

// impl ProvideCredentials for R2D2 {
//     fn provide_credentials<'a>(&'a self) -> provider::future::ProvideCredentials<'a>
//     where
//         Self: 'a,
//     {
//         provider::future::ProvideCredentials::new(self.aws_credentials())
//     }
// }

// public, so the tests of `init` can use the stand-in API as well; test helpers panic by design
#[cfg(test)]
#[allow(clippy::missing_panics_doc)]
pub mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn helper_commands_only_need_what_they_use() {
        let dir = tempfile::tempdir().expect("tempdir");
        let load = |pairs: &[(&str, &str)], requirements: Requirements| {
            let mut sources = sources(&dir);
            sources.env = env(pairs);
            R2D2::from_sources(&sources, requirements)
        };
        let missing = |pairs: &[(&str, &str)], requirements: Requirements| {
            R2D2Builder::from_map(&env(pairs)).missing(requirements)
        };

        // auth: the token alone
        let r2 = load(&[("R2_API_TOKEN", "token")], Requirements::API_TOKEN).expect("auth");
        assert!(r2.headers().is_some());
        assert!(r2.build_url("/user/tokens/verify").is_some());
        assert!(
            r2.build_url("../tokens/verify").is_none(),
            "account tokens can only be verified with an account id"
        );
        assert_eq!(missing(&[], Requirements::API_TOKEN), vec!["R2_API_TOKEN"]);

        // overview: account id and token, no S3 keys, bucket or repository password
        let api = [("R2_ACCOUNT_ID", "account"), ("R2_API_TOKEN", "token")];
        let r2 = load(&api, Requirements::API).expect("overview");
        assert!(r2.has_api_access());
        assert_eq!(
            missing(&[("R2_API_TOKEN", "token")], Requirements::API),
            vec!["R2_ACCOUNT_ID"]
        );
        assert_eq!(missing(&api, Requirements::BUCKET_API), vec!["R2_BUCKET"]);

        // upload: S3 keys, somewhere to connect to, and a bucket
        let objects = [
            ("R2_ENDPOINT", "http://localhost:9000"),
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
            ("R2_BUCKET", "bucket"),
        ];
        let r2 = load(&objects, Requirements::OBJECTS).expect("upload");
        assert!(!r2.has_api_access());
        assert_eq!(
            missing(&[("R2_BUCKET", "bucket")], Requirements::OBJECTS),
            vec![
                "R2_ACCOUNT_ID (or R2_ENDPOINT)",
                "R2_ACCESS_KEY_ID",
                "R2_SECRET_ACCESS_KEY"
            ]
        );

        // none of them wants the repository password, and the error only names what is really missing
        let err = load(&[], Requirements::API).expect_err("nothing configured");
        let message = err.to_string();
        assert!(
            message.contains("Missing: R2_ACCOUNT_ID, R2_API_TOKEN\n"),
            "{message}"
        );
        assert!(!message.contains("R2_REPO_PASSWORD"), "{message}");

        assert_eq!(missing(&[], Requirements::NONE), Vec::<&str>::new());
    }

    #[test]
    fn cloudflare_is_recognized_before_the_config_is_complete() {
        let settings = |pairs: &[(&str, &str)]| R2D2Builder::from_map(&env(pairs));

        assert!(settings(&[]).is_cloudflare());
        assert!(settings(&[("R2_ACCOUNT_ID", "account")]).is_cloudflare());
        assert!(
            settings(&[("R2_ENDPOINT", "https://account.eu.r2.cloudflarestorage.com")])
                .is_cloudflare()
        );
        assert!(!settings(&[("R2_ENDPOINT", "http://localhost:9000")]).is_cloudflare());
    }

    const FULL: &str = "R2_ACCOUNT_ID=account\nR2_API_TOKEN=token\nR2_ACCESS_KEY_ID=key\nR2_SECRET_ACCESS_KEY=secret\nR2_BUCKET=bucket\nR2_REPO_PASSWORD=password\n";

    /// Sources that only point into a temp dir, so the real `~/.r2` and environment never leak into tests.
    fn sources(dir: &TempDir) -> ConfigSources {
        ConfigSources {
            global: vec![
                dir.path().join("global-config.r2"),
                dir.path().join("global.r2"),
            ],
            project: vec![dir.path().join(".r2"), dir.path().join(".env")],
            explicit: None,
            allow_missing_explicit: false,
            env: BTreeMap::new(),
        }
    }

    fn env(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn complete_project_file_is_enough() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(".r2"), FULL).expect("write");

        let r2 = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect("complete");

        assert_eq!(r2.bucket.as_deref(), Some("bucket"));
        assert_eq!(r2.endpoint_url, "https://account.r2.cloudflarestorage.com");
        assert!(r2.is_cloudflare());
        assert!(r2.has_api_access());
    }

    #[test]
    fn export_prefix_and_quotes_are_understood() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join(".r2"),
            "# comment\nexport R2_BUCKET=\"quoted-bucket\"\nexport R2_REPO_PASSWORD='with space'\n",
        )
        .expect("write");

        let settings = R2D2Builder::from_sources(&sources(&dir)).expect("parses");

        assert_eq!(settings.bucket.as_deref(), Some("quoted-bucket"));
        assert_eq!(settings.repo_password.as_deref(), Some("with space"));
    }

    #[test]
    fn precedence_is_global_then_project_then_environment() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("global-config.r2"), FULL).expect("write");
        fs::write(dir.path().join("global.r2"), "R2_BUCKET=from-home\n").expect("write");

        let mut sources = sources(&dir);
        let bucket = |sources: &ConfigSources| {
            R2D2::from_sources(sources, Requirements::ALL)
                .expect("complete")
                .bucket
                .expect("bucket")
        };

        // ~/.r2 beats ~/.config/.r2
        assert_eq!(bucket(&sources), "from-home");

        // the project file beats the global ones, and still gets everything else from them
        fs::write(dir.path().join(".r2"), "R2_BUCKET=from-project\n").expect("write");
        assert_eq!(bucket(&sources), "from-project");

        fs::write(dir.path().join(".env"), "R2_BUCKET=from-dotenv\n").expect("write");
        assert_eq!(bucket(&sources), "from-dotenv");

        // environment variables beat every file
        sources.env = env(&[("R2_BUCKET", "from-env")]);
        assert_eq!(bucket(&sources), "from-env");

        // and a command line flag beats the environment
        let sources = sources.with_override("R2_BUCKET", Some("from-flag"));
        assert_eq!(bucket(&sources), "from-flag");
    }

    #[test]
    fn explicit_config_replaces_project_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("global.r2"), FULL).expect("write");
        fs::write(
            dir.path().join(".r2"),
            "R2_BUCKET=from-project\nR2_REGION=project-region\n",
        )
        .expect("write");
        fs::write(dir.path().join("other.r2"), "R2_BUCKET=from-explicit\n").expect("write");

        let mut sources = sources(&dir);
        sources.explicit = Some(dir.path().join("other.r2"));

        let r2 = R2D2::from_sources(&sources, Requirements::ALL).expect("complete");
        assert_eq!(r2.bucket.as_deref(), Some("from-explicit"));
        assert_eq!(
            r2.s3_region, None,
            "./.r2 is not read when --config is given"
        );

        // environment still wins
        sources.env = env(&[("R2_BUCKET", "from-env")]);
        let r2 = R2D2::from_sources(&sources, Requirements::ALL).expect("complete");
        assert_eq!(r2.bucket.as_deref(), Some("from-env"));
    }

    #[test]
    fn missing_explicit_config_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(".r2"), FULL).expect("write");

        let mut sources = sources(&dir);
        sources.explicit = Some(dir.path().join("nope.r2"));

        let err = R2D2::from_sources(&sources, Requirements::ALL).expect_err("missing file");
        assert!(err.to_string().contains("nope.r2"), "{err}");
        assert!(err.to_string().contains("does not exist"), "{err}");
    }

    #[test]
    fn init_may_point_at_a_config_file_that_does_not_exist_yet() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("global.r2"), FULL).expect("write");

        let mut sources = sources(&dir);
        sources.explicit = Some(dir.path().join("new.r2"));
        sources.allow_missing_explicit = true;

        let r2 = R2D2::from_sources(&sources, Requirements::ALL).expect("global config is enough");
        assert_eq!(r2.bucket.as_deref(), Some("bucket"));
    }

    #[test]
    fn repository_password_can_be_left_for_later() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join(".r2"),
            FULL.replace("R2_REPO_PASSWORD=password\n", ""),
        )
        .expect("write");

        let err = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect_err("no password");
        assert!(
            err.to_string().contains("Missing: R2_REPO_PASSWORD\n"),
            "{err}"
        );

        let mut r2 = R2D2::from_sources(&sources(&dir), Requirements::ALL.without_repo_password())
            .expect("fine without");
        assert!(
            r2.clone().into_rustic().is_err(),
            "no repository access without a password"
        );

        r2.set_repo_password("later".to_string());
        assert!(r2.into_rustic().is_ok());
    }

    #[test]
    fn debug_output_contains_no_credentials() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(".r2"), FULL).expect("write");

        let r2 = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect("complete");
        let debug = format!("{r2:?}");

        assert!(debug.contains("bucket"), "{debug}");
        for secret in ["token", "secret", "password"] {
            assert!(!debug.contains(secret), "{debug}");
        }
    }

    #[test]
    fn missing_keys_are_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join(".r2"),
            "R2_ACCOUNT_ID=account\nR2_BUCKET=bucket\n",
        )
        .expect("write");

        let err = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect_err("incomplete");
        let message = err.to_string();

        for key in [
            "R2_API_TOKEN",
            "R2_ACCESS_KEY_ID",
            "R2_SECRET_ACCESS_KEY",
            "R2_REPO_PASSWORD",
        ] {
            assert!(
                message.contains(key),
                "{key} should be reported in: {message}"
            );
        }
        assert!(!message.contains("R2_BUCKET"), "{message}");
        assert!(!message.contains("R2_ACCOUNT_ID"), "{message}");
        assert!(message.contains("r2-d2 init"), "{message}");
        assert!(message.contains("environment variables"), "{message}");
    }

    #[test]
    fn no_config_at_all_lists_everything() {
        let dir = tempfile::tempdir().expect("tempdir");

        let err = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect_err("empty");

        assert!(err.to_string().contains(
            "R2_ACCOUNT_ID, R2_API_TOKEN, R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY, R2_BUCKET, R2_REPO_PASSWORD"
        ));
    }

    #[test]
    fn empty_values_count_as_missing() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join(".r2"),
            FULL.replace("R2_BUCKET=bucket", "R2_BUCKET="),
        )
        .expect("write");

        let mut sources = sources(&dir);
        let err = R2D2::from_sources(&sources, Requirements::ALL).expect_err("empty bucket");
        assert!(err.to_string().contains("Missing: R2_BUCKET\n"), "{err}");

        // an empty environment variable does not wipe out a value from a file either
        fs::write(dir.path().join(".r2"), FULL).expect("write");
        sources.env = env(&[("R2_BUCKET", "")]);
        let r2 = R2D2::from_sources(&sources, Requirements::ALL).expect("complete");
        assert_eq!(r2.bucket.as_deref(), Some("bucket"));
    }

    #[test]
    fn repository_commands_do_not_need_the_api_token() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut sources = sources(&dir);
        sources.env = env(&[
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
            ("R2_BUCKET", "bucket"),
            ("R2_REPO_PASSWORD", "password"),
        ]);

        // neither an account id nor an endpoint: we would not know where to connect to
        let err = R2D2::from_sources(&sources, Requirements::REPOSITORY).expect_err("no endpoint");
        assert!(
            err.to_string().contains("R2_ACCOUNT_ID (or R2_ENDPOINT)"),
            "{err}"
        );

        // an account id is enough to derive the R2 endpoint
        sources
            .env
            .insert("R2_ACCOUNT_ID".to_string(), "account".to_string());
        let r2 = R2D2::from_sources(&sources, Requirements::REPOSITORY).expect("complete");
        assert_eq!(r2.endpoint_url, "https://account.r2.cloudflarestorage.com");
        assert!(!r2.has_api_access());
        assert!(R2D2::from_sources(&sources, Requirements::ALL).is_err());

        // or a custom endpoint, e.g. another S3-compatible service
        sources.env.remove("R2_ACCOUNT_ID");
        sources.env.insert(
            "R2_ENDPOINT".to_string(),
            "http://localhost:9000".to_string(),
        );
        let r2 = R2D2::from_sources(&sources, Requirements::REPOSITORY).expect("complete");
        assert_eq!(r2.endpoint_url, "http://localhost:9000");
        assert!(!r2.is_cloudflare());
        assert!(
            r2.build_url("buckets").is_none(),
            "no Cloudflare API without an account"
        );
        assert!(r2.headers().is_none());
    }

    #[test]
    fn invalid_config_file_is_reported_without_leaking_its_contents() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(
            dir.path().join(".r2"),
            "R2_BUCKET=bucket\nR2_REPO_PASSWORD=sup3r s3cret value\n",
        )
        .expect("write");

        let err = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect_err("invalid");
        let message = format!("{err:#}");

        assert!(message.contains(".r2"), "{message}");
        assert!(message.contains("line 2"), "{message}");
        assert!(!message.contains("sup3r"), "{message}");
        assert!(!message.contains("s3cret"), "{message}");
    }

    #[test]
    fn unparsable_dotenv_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(".r2"), FULL).expect("write");
        fs::write(
            dir.path().join(".env"),
            "SOME OTHER TOOL: syntax we do not know\n",
        )
        .expect("write");

        let r2 = R2D2::from_sources(&sources(&dir), Requirements::ALL).expect("still complete");
        assert_eq!(r2.bucket.as_deref(), Some("bucket"));
    }

    #[test]
    fn unsaved_project_settings_skip_secrets_and_stored_values() {
        let stored = R2D2Builder::from_map(&env(&[("R2_BUCKET", "bucket"), ("R2_REGION", "old")]));
        let wanted = R2D2Builder::from_map(&env(&[
            ("R2_BUCKET", "bucket"),
            ("R2_REGION", "new"),
            ("R2_ENDPOINT", "http://localhost:9000"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
            ("R2_REPO_PASSWORD", "password"),
        ]));

        assert_eq!(
            wanted.unsaved_project_settings(&stored),
            env(&[
                ("R2_REGION", "new"),
                ("R2_ENDPOINT", "http://localhost:9000")
            ])
        );
    }

    // --- Cloudflare API calls, against a stand-in server on localhost -------------------------------

    /// Serve canned HTTP responses (one per connection, in order) and hand back what was requested.
    pub async fn fake_api(
        responses: Vec<(u16, &'static str)>
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("http://{}/client/v4/", listener.local_addr().expect("addr"));

        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();

            for (status, body) in responses {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 4096];

                // read the headers, then as much body as content-length announces
                let request = loop {
                    let read = stream.read(&mut buffer).await.expect("read");
                    raw.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&raw).to_string();

                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let expected = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if body.len() >= expected {
                            break text;
                        }
                    }
                    assert!(
                        read > 0,
                        "connection closed before the request was complete"
                    );
                };
                requests.push(request);

                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.expect("write");
                stream.shutdown().await.ok();
            }

            requests
        });

        (url, handle)
    }

    pub fn cloudflare_client(api: &str) -> R2D2 {
        cloudflare_client_with(api, "")
    }

    pub fn cloudflare_client_with(
        api: &str,
        extra_config: &str,
    ) -> R2D2 {
        CLOUDFLARE_API_OVERRIDE.with(|cell| *cell.borrow_mut() = Some(api.to_string()));

        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(".r2"), format!("{FULL}{extra_config}")).expect("write");
        R2D2::from_sources(&sources(&dir), Requirements::ALL).expect("complete")
    }

    const BUCKET_FOUND: &str = r#"{"success":true,"errors":[],"messages":[],"result":{"name":"bucket","creation_date":"2026-01-01T00:00:00.000Z","location":"WEUR","storage_class":"Standard"}}"#;
    const BUCKET_NOT_FOUND: &str = r#"{"success":false,"errors":[{"code":10006,"message":"The specified bucket does not exist."}],"messages":[],"result":null}"#;
    const NOT_AUTHENTICATED: &str =
        r#"{"success":false,"errors":[{"code":10000,"message":"Authentication error"}]}"#;

    #[tokio::test]
    async fn bucket_exists_asks_the_cloudflare_api() {
        let (api, server) = fake_api(vec![(200, BUCKET_FOUND), (404, BUCKET_NOT_FOUND)]).await;
        let r2 = cloudflare_client(&api);

        assert!(r2.bucket_exists(None).await.expect("exists"));
        assert!(!r2.bucket_exists(None).await.expect("does not exist"));

        let requests = server.await.expect("server");
        let request = requests[0].to_lowercase();
        assert!(
            request.starts_with("get /client/v4//accounts/account/r2/buckets/bucket http/1.1"),
            "{request}"
        );
        assert!(request.contains("authorization: bearer token"), "{request}");
        assert!(!request.contains("cf-r2-jurisdiction"), "{request}");
    }

    #[tokio::test]
    async fn jurisdiction_endpoints_name_their_jurisdiction() {
        let (api, server) = fake_api(vec![(404, BUCKET_NOT_FOUND), (200, BUCKET_FOUND)]).await;
        let r2 = cloudflare_client_with(
            &api,
            "R2_ENDPOINT=https://account.eu.r2.cloudflarestorage.com\n",
        );
        assert!(r2.is_cloudflare());
        assert_eq!(r2.jurisdiction(), Some("eu"));

        assert!(!r2.bucket_exists(None).await.expect("does not exist"));
        r2.create_bucket("bucket", None)
            .await
            .and_then(ApiResponse::into_error)
            .expect("created");

        for request in server.await.expect("server") {
            let request = request.to_lowercase();
            assert!(request.contains("cf-r2-jurisdiction: eu"), "{request}");
        }
    }

    #[test]
    fn jurisdiction_is_read_from_the_endpoint() {
        let jurisdiction = |endpoint: &str| {
            R2D2Builder::from_map(&env(&[
                ("R2_ENDPOINT", endpoint),
                ("R2_BUCKET", "bucket"),
                ("R2_ACCESS_KEY_ID", "key"),
                ("R2_SECRET_ACCESS_KEY", "secret"),
            ]))
            .build(Requirements::REPOSITORY.without_repo_password())
            .expect("complete")
            .jurisdiction()
        };

        assert_eq!(
            jurisdiction("https://account.r2.cloudflarestorage.com"),
            None
        );
        assert_eq!(
            jurisdiction("https://account.eu.r2.cloudflarestorage.com"),
            Some("eu")
        );
        assert_eq!(
            jurisdiction("https://account.fedramp.r2.cloudflarestorage.com"),
            Some("fedramp")
        );
        assert_eq!(jurisdiction("http://127.0.0.1:9000"), None);
        assert_eq!(jurisdiction("https://eu.example.com"), None);
    }

    pub const TOKEN_INVALID: &str = r#"{"success":false,"errors":[{"code":1000,"message":"Invalid API Token"}],"messages":[],"result":null}"#;
    pub const TOKEN_ACTIVE: &str = r#"{"success":true,"errors":[],"messages":[],"result":{"id":"0123456789abcdef","status":"active"}}"#;

    #[tokio::test]
    async fn account_tokens_are_verified_too() {
        let (api, server) = fake_api(vec![(401, TOKEN_INVALID), (200, TOKEN_ACTIVE)]).await;
        let r2 = cloudflare_client(&api);

        let verified = r2
            .verify()
            .await
            .and_then(ApiResponse::into_error)
            .expect("verified");
        assert!(verified.ok());

        let requests = server.await.expect("server");
        assert!(
            requests[0].starts_with("GET /client/v4/user/tokens/verify HTTP/1.1"),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with("GET /client/v4//accounts/account/tokens/verify HTTP/1.1"),
            "{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn a_token_of_neither_kind_is_invalid() {
        let (api, server) = fake_api(vec![(401, TOKEN_INVALID), (401, TOKEN_INVALID)]).await;
        let r2 = cloudflare_client(&api);

        let err = r2
            .verify()
            .await
            .and_then(ApiResponse::into_error)
            .expect_err("invalid");
        assert!(err.to_string().contains("Invalid API Token"), "{err}");

        server.await.expect("server");
    }

    #[tokio::test]
    async fn a_refused_token_does_not_count_as_an_existing_bucket() {
        let (api, server) = fake_api(vec![(403, NOT_AUTHENTICATED)]).await;
        let r2 = cloudflare_client(&api);

        let err = r2.bucket_exists(None).await.expect_err("not a yes or no");
        assert!(err.to_string().contains("Authentication error"), "{err}");

        server.await.expect("server");
    }

    #[tokio::test]
    async fn create_bucket_posts_the_name_to_the_cloudflare_api() {
        let (api, server) = fake_api(vec![(200, BUCKET_FOUND), (403, NOT_AUTHENTICATED)]).await;
        let r2 = cloudflare_client(&api);

        let created = r2
            .create_bucket("bucket", None)
            .await
            .and_then(ApiResponse::into_error)
            .expect("created");
        assert_eq!(created.name, "bucket");

        let err = r2
            .create_bucket("bucket", None)
            .await
            .and_then(ApiResponse::into_error)
            .expect_err("refused");
        assert!(err.to_string().contains("Authentication error"), "{err}");

        let requests = server.await.expect("server");
        let request = requests[0].to_lowercase();
        assert!(
            request.starts_with("post /client/v4//accounts/account/r2/buckets http/1.1"),
            "{request}"
        );
        assert!(request.contains("authorization: bearer token"), "{request}");
        assert!(
            request.contains("content-type: application/json"),
            "{request}"
        );
        assert!(request.ends_with(r#"{"name":"bucket"}"#), "{request}");
    }

    // --- bucket-scoped access keys ----------------------------------------------------------------

    pub const PERMISSION_GROUPS: &str = r#"{"success":true,"errors":[],"messages":[],"result":[{"id":"read-group","name":"Workers R2 Storage Bucket Item Read","scopes":["com.cloudflare.edge.r2.bucket"]},{"id":"write-group","name":"Workers R2 Storage Bucket Item Write","scopes":["com.cloudflare.edge.r2.bucket"]}]}"#;
    pub const TOKEN_CREATED: &str = r#"{"success":true,"errors":[],"messages":[],"result":{"id":"new-token-id","name":"r2-d2: bucket","status":"active","value":"new-token-value"}}"#;
    pub const UNAUTHORIZED: &str = r#"{"success":false,"errors":[{"code":9109,"message":"Unauthorized to access requested resource"}],"messages":[],"result":null}"#;
    pub const TOKEN_DELETED: &str =
        r#"{"success":true,"errors":[],"messages":[],"result":{"id":"new-token-id"}}"#;

    /// The JSON body of a raw request as [`fake_api`] recorded it.
    fn json_body(request: &str) -> serde_json::Value {
        let (_, body) = request.split_once("\r\n\r\n").expect("has a body");
        serde_json::from_str(body).expect("json body")
    }

    #[test]
    fn s3_secret_is_the_sha256_of_the_token_value() {
        assert_eq!(
            s3_secret_of_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(s3_secret_of_token("new-token-value").len(), 64);
    }

    #[tokio::test]
    async fn access_keys_are_made_from_a_token_for_one_bucket() {
        let (api, server) = fake_api(vec![
            (200, TOKEN_ACTIVE),
            (200, PERMISSION_GROUPS),
            (200, TOKEN_CREATED),
        ])
        .await;
        let r2 = cloudflare_client(&api);

        let keys = r2
            .create_bucket_access_keys("bucket")
            .await
            .expect("created");

        assert_eq!(keys.access_key_id, "new-token-id");
        assert_eq!(
            keys.secret_access_key,
            s3_secret_of_token("new-token-value")
        );
        assert_eq!(keys.token_name, "r2-d2: bucket");
        assert_eq!(keys.owner, TokenOwner::User);
        let debug = format!("{keys:?}");
        assert!(!debug.contains(&keys.secret_access_key), "{debug}");

        let requests = server.await.expect("server");
        assert!(
            requests[0].starts_with("GET /client/v4/user/tokens/verify HTTP/1.1"),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].starts_with(
                "GET /client/v4/user/tokens/permission_groups?name=Workers+R2+Storage+Bucket+Item+Write HTTP/1.1"
            ),
            "{}",
            requests[1]
        );
        assert!(
            requests[2].starts_with("POST /client/v4/user/tokens HTTP/1.1"),
            "{}",
            requests[2]
        );
        assert!(
            requests[2]
                .to_lowercase()
                .contains("authorization: bearer token"),
            "the configured token creates the new one"
        );

        // object access to this one bucket, nothing else
        assert_eq!(
            json_body(&requests[2]),
            serde_json::json!({
                "name": "r2-d2: bucket",
                "policies": [{
                    "effect": "allow",
                    "resources": { "com.cloudflare.edge.r2.bucket.account_default_bucket": "*" },
                    "permission_groups": [{ "id": "write-group" }],
                }],
            })
        );
    }

    #[tokio::test]
    async fn account_tokens_create_account_tokens_in_their_jurisdiction() {
        let (api, server) = fake_api(vec![
            (401, TOKEN_INVALID),
            (200, TOKEN_ACTIVE),
            (200, PERMISSION_GROUPS),
            (200, TOKEN_CREATED),
            (200, TOKEN_DELETED),
        ])
        .await;
        let r2 = cloudflare_client_with(
            &api,
            "R2_ENDPOINT=https://account.eu.r2.cloudflarestorage.com\n",
        );

        let keys = r2
            .create_bucket_access_keys("other-bucket")
            .await
            .expect("created");
        assert_eq!(keys.owner, TokenOwner::Account);

        r2.delete_api_token(keys.owner, &keys.access_key_id)
            .await
            .expect("deleted");

        let requests = server.await.expect("server");
        let line = |index: usize| requests[index].lines().next().expect("request line");

        assert_eq!(line(0), "GET /client/v4/user/tokens/verify HTTP/1.1");
        assert_eq!(
            line(1),
            "GET /client/v4//accounts/account/tokens/verify HTTP/1.1"
        );
        assert_eq!(
            line(2),
            "GET /client/v4//accounts/account/tokens/permission_groups?name=Workers+R2+Storage+Bucket+Item+Write HTTP/1.1"
        );
        assert_eq!(line(3), "POST /client/v4//accounts/account/tokens HTTP/1.1");
        assert_eq!(
            line(4),
            "DELETE /client/v4//accounts/account/tokens/new-token-id HTTP/1.1"
        );

        let body = json_body(&requests[3]);
        assert_eq!(body["name"], "r2-d2: other-bucket");
        assert!(
            body["policies"][0]["resources"]
                .get("com.cloudflare.edge.r2.bucket.account_eu_other-bucket")
                .is_some(),
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_token_that_may_not_create_tokens_is_explained() {
        // the usual case: `R2_API_TOKEN` manages R2 and nothing else. Nothing is created (a third request
        // would find no answer waiting).
        let (api, server) = fake_api(vec![(200, TOKEN_ACTIVE), (403, UNAUTHORIZED)]).await;
        let r2 = cloudflare_client(&api);

        let error = r2
            .create_bucket_access_keys("bucket")
            .await
            .expect_err("not allowed");
        let message = format!("{error:#}");

        assert!(
            message.contains("`R2_API_TOKEN` is not allowed to create API tokens"),
            "{message}"
        );
        assert!(message.contains("`API Tokens: Edit`"), "{message}");
        assert!(
            message.contains("Unauthorized to access requested resource"),
            "Cloudflare's own words are passed on: {message}"
        );
        assert_eq!(server.await.expect("server").len(), 2);

        // the groups can be listed, but creating is refused
        let (api, server) = fake_api(vec![
            (200, TOKEN_ACTIVE),
            (200, PERMISSION_GROUPS),
            (403, UNAUTHORIZED),
        ])
        .await;
        let r2 = cloudflare_client(&api);
        let error = r2
            .create_bucket_access_keys("bucket")
            .await
            .expect_err("not allowed");
        assert!(
            format!("{error:#}").contains("not allowed to create API tokens"),
            "{error:#}"
        );
        assert_eq!(server.await.expect("server").len(), 3);
    }

    #[tokio::test]
    async fn a_broken_token_creates_nothing() {
        let (api, server) = fake_api(vec![(401, TOKEN_INVALID), (401, TOKEN_INVALID)]).await;
        let r2 = cloudflare_client(&api);

        let error = r2
            .create_bucket_access_keys("bucket")
            .await
            .expect_err("invalid token");
        let message = format!("{error:#}");

        assert!(
            message.contains("`R2_API_TOKEN` is not a working API token"),
            "{message}"
        );
        assert!(message.contains("Invalid API Token"), "{message}");
        assert_eq!(server.await.expect("server").len(), 2);
    }

    #[tokio::test]
    async fn an_unknown_permission_group_is_reported() {
        let (api, server) = fake_api(vec![(200, PERMISSION_GROUPS)]).await;
        let r2 = cloudflare_client(&api);

        let error = r2
            .permission_group(TokenOwner::User, "No Such Permission")
            .await
            .expect_err("unknown");
        assert!(
            error.to_string().contains("does not offer the permission"),
            "{error}"
        );
        server.await.expect("server");
    }
}
