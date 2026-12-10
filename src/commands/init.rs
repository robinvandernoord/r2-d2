use crate::cli::{InitOptions, Process};
use crate::commands::wipe::do_confirm_with_initial;
use crate::config::{prompt_account_config, prompt_bucket_config, write_env_file};
use crate::helpers::run_blocking;
use crate::r2::{ConfigSources, R2D2, R2D2Builder, Requirements};
use crate::restic::init_repository;
use anyhow::{Context, anyhow, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

/// Convert any `Serialize` struct into a `HeaderMap`
/// using Serde's default serialization rules.
pub fn to_headermap<T: Serialize>(value: &T) -> Result<HeaderMap, Box<dyn std::error::Error>> {
    let mut headers = HeaderMap::new();

    if let Ok(Value::Object(obj)) = serde_json::to_value(value) {
        for (key, raw_value) in obj {
            // Convert values into strings (strings stay as-is, others use `to_string`)
            let string_value = match raw_value {
                Value::String(s) => s,
                other => other.to_string(),
            };

            let name = HeaderName::from_bytes(key.as_bytes())?;
            let value = HeaderValue::from_str(&string_value)?;
            headers.insert(name, value);
        }
    }

    Ok(headers)
}

#[derive(Debug, Default, Serialize)]
pub enum BucketJurisdiction {
    #[default]
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "eu")]
    Europe,
    #[serde(rename = "fedramp")]
    Fedramp,
}

#[derive(Debug, Default, Serialize)]
pub struct CreateBucketHeaders {
    #[serde(rename = "cf-r2-jurisdiction")]
    pub cf_r2_jurisdiction: BucketJurisdiction,
}

#[derive(Debug, Default, Serialize)]
pub struct CreateBucketBody {
    pub name: String, // locationHint
                      // storageClass
}

#[derive(Debug, Default, Serialize)]
pub struct CreateBucketOptions {
    pub headers: Option<CreateBucketHeaders>,
    pub body: Option<CreateBucketBody>,
}

impl Into<HeaderMap> for CreateBucketHeaders {
    fn into(self) -> HeaderMap {
        to_headermap(&self).unwrap_or_default()
    }
}

#[expect(
    clippy::ptr_arg,
    reason = "compatibility with clicklack validate_interactively"
)]
fn validate_bucket_name(name: &String) -> Result<(), &'static str> {
    let error_msg = "Cloudflare R2 bucket names must be 3-63 characters long, can only contain lowercase letters, numbers (0-9), and hyphens (-), and cannot start or end with a hyphen.";

    if name.len() < 3 || name.len() > 63 {
        return Err(error_msg);
    }

    // Safe because length >= 3
    let first = name.chars().next().expect("Safe because length >= 3");
    let last = name.chars().last().expect("Safe because length >= 3");

    if !(first.is_ascii_lowercase() || first.is_ascii_digit())
        || !(last.is_ascii_lowercase() || last.is_ascii_digit())
    {
        return Err(error_msg);
    }

    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(error_msg);
    }

    Ok(())
}

pub fn prompt_bucket_name(default: Option<&str>) -> anyhow::Result<String> {
    let mut input = cliclack::Input::new(
        "Bucket name (Cloudflare R2 -> Buckets -> Name; it doesn't have to exist yet):",
    )
    .validate_interactively(validate_bucket_name);
    if let Some(d) = default {
        input = input.default_input(d);
    } else {
        input = input.placeholder("my-bucket");
    }
    let value: String = input.interact()?;
    Ok(value)
}

/// Make sure the bucket is there: create it on Cloudflare if needed (and allowed),
/// for other S3-compatible services just verify that it can be reached.
async fn ensure_bucket_ready(
    r2: &R2D2,
    options: &InitOptions,
) -> anyhow::Result<()> {
    let bucket = r2.bucket_or(&None)?;

    if !r2.is_cloudflare() {
        // creating buckets goes through the Cloudflare API, which other providers do not have
        return r2
            .clone()
            .into_opendal_operator()?
            .check()
            .await
            .with_context(|| {
                format!(
                    "Bucket `{bucket}` could not be accessed. On a custom `R2_ENDPOINT` the bucket has to exist already."
                )
            });
    }

    validate_bucket_name(&bucket)
        .map_err(|msg| anyhow!("Invalid bucket name `{bucket}`: {msg}"))?;

    if !r2.has_api_access() {
        bail!(
            "`R2_ACCOUNT_ID` and `R2_API_TOKEN` are needed to check and create buckets on Cloudflare."
        );
    }

    if r2
        .bucket_exists(None)
        .await
        .context("Could not check whether the bucket exists")?
    {
        return Ok(());
    }

    let create = options.no_interaction
        || do_confirm_with_initial(
            format!("Bucket `{bucket}` not found. Create it now?"),
            options.yes,
            options.no,
            true,
        );

    if !create {
        bail!("Bucket `{bucket}` does not exist, so there is nothing to initialize.");
    }

    r2.create_bucket_py(&bucket, None)
        .await
        .with_context(|| format!("Could not create bucket `{bucket}`"))?;
    println!("Bucket `{bucket}` created.");

    Ok(())
}

fn config_sources(options: &InitOptions) -> ConfigSources {
    ConfigSources::discover().with_override("R2_BUCKET", options.bucket.as_deref())
}

/// What `init` needs: the Cloudflare API is only involved when no custom endpoint is configured.
const fn requirements(settings: &R2D2Builder) -> Requirements {
    if settings.has_custom_endpoint() {
        Requirements::REPOSITORY
    } else {
        Requirements::ALL
    }
}

/// Interactive setup: ask for whatever is needed and store it in the config files the user picks.
async fn prompt_config(
    options: &InitOptions,
    sources: &ConfigSources,
    settings: &R2D2Builder,
) -> anyhow::Result<()> {
    // Account section (collect + save); not relevant for other S3-compatible services
    if !settings.has_custom_endpoint() {
        prompt_account_config().await?;
    }

    // Settings like a custom endpoint may so far only exist in the environment; store those next to the
    // bucket, otherwise the result of this setup would only work in the current shell.
    let mut extra = settings.unsaved_project_settings(&R2D2Builder::from_files(sources)?);
    extra.remove("R2_BUCKET"); // asked for below

    // Bucket section (collect + save)
    prompt_bucket_config(options.bucket.clone(), settings.has_repo_password(), extra).await?;

    Ok(())
}

/// Load the config; when it is incomplete, either ask for the rest or (with `--no-interaction`) give up.
async fn get_or_init_r2_config(options: &InitOptions) -> anyhow::Result<R2D2> {
    let sources = config_sources(options);
    let settings = R2D2Builder::from_sources(&sources)?;

    if !settings.missing(requirements(&settings)).is_empty() && !options.no_interaction {
        cliclack::intro("r2-d2 init")?;
        prompt_config(options, &sources, &settings).await?;
        cliclack::outro("Configuration saved.")?;
    }

    // (re)load: this also produces the error listing what is still missing
    let sources = config_sources(options);
    let settings = R2D2Builder::from_sources(&sources)?;

    R2D2::from_sources(&sources, requirements(&settings))
}

/// Without prompts there is no moment to pick a config location, so use the default project file:
/// create `./.r2` when the project has none yet. Only non-secret settings that are not stored in
/// another config file end up in it; credentials from the environment are never written to disk.
async fn create_project_config(options: &InitOptions) -> anyhow::Result<()> {
    let project_file = Path::new(".r2");
    let sources = config_sources(options);

    if sources.explicit.is_some() || project_file.exists() {
        return Ok(());
    }

    let stored = R2D2Builder::from_files(&sources)?;
    let wanted = R2D2Builder::from_sources(&sources)?;
    let unsaved = wanted.unsaved_project_settings(&stored);

    if !unsaved.is_empty() {
        write_env_file(project_file, &unsaved).await?;
        println!(
            "Created ./.r2 ({}).",
            unsaved.keys().cloned().collect::<Vec<_>>().join(", ")
        );
    }

    Ok(())
}

impl Process for InitOptions {
    async fn process(self) -> anyhow::Result<i32> {
        // 1. configuration (interactive unless everything is there already)
        let r2 = get_or_init_r2_config(&self).await?;

        // 2. bucket
        ensure_bucket_ready(&r2, &self).await?;

        if self.no_interaction {
            create_project_config(&self).await?;
        }

        // 3. restic repository
        let bucket = r2.bucket_or_default();
        let created = run_blocking(move || init_repository(r2.into_rustic()?)).await?;

        if created {
            println!("Restic repository initialized in bucket `{bucket}`.");
        } else {
            println!("Bucket `{bucket}` already contains a restic repository, nothing to do.");
        }

        Ok(0)
    }
}
