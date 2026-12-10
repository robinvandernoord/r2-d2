use crate::cli::{InitOptions, Process};
use crate::commands::wipe::do_confirm_with_initial;
use crate::config::{
    ACCESS_KEYS_HINT, MissingKeys, generate_repo_password, prompt_access_keys,
    prompt_account_config, prompt_bucket_config, prompt_bucket_config_location, write_env_file,
};
use crate::helpers::run_blocking;
use crate::r2::{ApiResponse, BucketAccessKeys, ConfigSources, R2D2, R2D2Builder, Requirements};
use crate::restic::{init_repository, is_initialized, open_repository};
use crate::s3_bucket::BucketState;
use anyhow::{Context, anyhow, bail};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// A missing bucket is created when the user agrees: `--no` always wins, `--yes` and `--no-interaction`
/// mean yes (creating things is what init is for), otherwise ask.
fn may_create_bucket(
    bucket: &str,
    options: &InitOptions,
) -> bool {
    !options.no
        && (options.no_interaction
            || do_confirm_with_initial(
                format!("Bucket `{bucket}` not found. Create it now?"),
                options.yes,
                false,
                true,
            ))
}

/// Cloudflare R2: buckets are looked up and created through the Cloudflare API. The API token is made for
/// that, while the S3 keys are usually limited to the objects in a bucket and may not create one.
///
/// Returns whether the bucket had to be created.
async fn ensure_cloudflare_bucket(
    r2: &R2D2,
    bucket: &str,
    options: &InitOptions,
) -> anyhow::Result<bool> {
    validate_bucket_name(&bucket.to_string())
        .map_err(|msg| anyhow!("Invalid bucket name `{bucket}`: {msg}"))?;

    if !r2.has_api_access() {
        bail!(
            "`R2_ACCOUNT_ID` and `R2_API_TOKEN` are needed to check and create buckets on Cloudflare."
        );
    }

    if r2
        .bucket_exists(None)
        .await
        .with_context(|| format!("Could not check whether bucket `{bucket}` exists (is `R2_API_TOKEN` valid, and allowed to manage R2 buckets of this account?)"))?
    {
        return Ok(false);
    }

    if !may_create_bucket(bucket, options) {
        bail!("Bucket `{bucket}` does not exist, so there is nothing to initialize.");
    }

    r2.create_bucket(bucket, None)
        .await
        .and_then(ApiResponse::into_error)
        .with_context(|| format!("Could not create bucket `{bucket}` (the `R2_API_TOKEN` needs the `Workers R2 Storage: Edit` permission)"))?;

    Ok(true)
}

/// Any other S3-compatible service: look the bucket up and create it through the S3 API itself,
/// with the S3 keys.
///
/// Returns whether the bucket had to be created.
async fn ensure_s3_bucket(
    r2: &R2D2,
    bucket: &str,
    options: &InitOptions,
) -> anyhow::Result<bool> {
    let s3 = r2.s3_bucket()?;

    let created = match s3.state().await? {
        BucketState::Exists => false,
        BucketState::Forbidden => bail!(
            "Access to bucket `{bucket}` was denied. Check `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY`; if those are right, the keys have no access to this bucket or the name belongs to someone else."
        ),
        BucketState::Missing => {
            if !may_create_bucket(bucket, options) {
                bail!("Bucket `{bucket}` does not exist, so there is nothing to initialize.");
            }

            s3.create()
                .await
                .with_context(|| format!("Could not create bucket `{bucket}`"))?;
            true
        },
    };

    // the bucket is there; make sure these keys can also work in it before a repository is set up
    r2.clone()
        .into_opendal_operator()?
        .check()
        .await
        .with_context(|| format!("Bucket `{bucket}` exists, but could not be accessed"))?;

    Ok(created)
}

/// Make sure the bucket is there, creating it when it is missing (and that is allowed).
async fn ensure_bucket_ready(
    r2: &R2D2,
    options: &InitOptions,
) -> anyhow::Result<()> {
    let bucket = r2.bucket_or(&None)?;

    let created = if r2.is_cloudflare() {
        ensure_cloudflare_bucket(r2, &bucket, options).await?
    } else {
        ensure_s3_bucket(r2, &bucket, options).await?
    };

    if created {
        println!("Bucket `{bucket}` created.");
    }

    Ok(())
}

fn config_sources(options: &InitOptions) -> ConfigSources {
    let mut sources =
        ConfigSources::discover().with_override("R2_BUCKET", options.bucket.as_deref());
    // `r2-d2 --config new.r2 init` should be able to create that file
    sources.allow_missing_explicit = true;
    sources
}

/// What `init` needs up front: the Cloudflare API is only involved when no custom endpoint is configured.
/// The repository password is normally asked for at the very end; without prompts it has to be there already,
/// and it is better to find that out before anything is created.
const fn requirements(
    settings: &R2D2Builder,
    options: &InitOptions,
) -> Requirements {
    let requirements = if settings.has_custom_endpoint() {
        Requirements::REPOSITORY
    } else {
        Requirements::ALL
    };

    if options.no_interaction {
        requirements
    } else {
        requirements.without_repo_password()
    }
}

/// Whether `init` may create the S3 access keys itself when there are none.
///
/// Only on Cloudflare (the keys are made from a Cloudflare API token). With prompts the question is asked;
/// without prompts it has to be asked for with `--create-access-keys`, since it creates a credential and
/// writes it to disk.
fn may_create_access_keys(
    settings: &R2D2Builder,
    options: &InitOptions,
) -> bool {
    settings.is_cloudflare()
        && !settings.has_any_access_key()
        && !options.no
        && (options.create_access_keys || !options.no_interaction)
}

/// Interactive setup: ask for whatever is needed and store it in the `--config` file,
/// or else in the config files the user picks. Returns where the bucket settings went, and whether the user
/// wants the access keys to be created.
async fn prompt_config(
    options: &InitOptions,
    sources: &ConfigSources,
    settings: &R2D2Builder,
) -> anyhow::Result<(PathBuf, bool)> {
    let target = sources.explicit.as_deref();

    // Account section (collect + save); not relevant for other S3-compatible services
    if !settings.has_custom_endpoint() {
        prompt_account_config(target).await?;
    }

    // Settings like a custom endpoint may so far only exist in the environment; store those next to the
    // bucket, otherwise the result of this setup would only work in the current shell.
    let mut extra = settings.unsaved_project_settings(&R2D2Builder::from_files(sources)?);
    extra.remove("R2_BUCKET"); // asked for below

    let missing_keys = if settings.is_cloudflare() {
        MissingKeys::OfferToCreate {
            yes: options.yes || options.create_access_keys,
            no: options.no,
        }
    } else {
        MissingKeys::Ask
    };

    // Bucket section (collect + save)
    prompt_bucket_config(options.bucket.clone(), extra, target, missing_keys).await
}

/// What the configuration step of `init` came up with.
struct InitConfig {
    r2: R2D2,
    /// The file that the prompts stored the bucket settings in, if they ran.
    bucket_file: Option<PathBuf>,
    /// S3 access keys are still missing and are to be created once the bucket exists.
    create_access_keys: bool,
}

/// Load everything but the repository password; when that is incomplete,
/// either ask for the rest or (with `--no-interaction`) give up.
async fn get_or_init_r2_config(options: &InitOptions) -> anyhow::Result<InitConfig> {
    let sources = config_sources(options);
    let settings = R2D2Builder::from_sources(&sources)?;
    let needs_setup = !settings
        .missing(requirements(&settings, options))
        .is_empty();

    let (bucket_file, mut create_access_keys) = if needs_setup && !options.no_interaction {
        let (bucket_file, create_access_keys) = prompt_config(options, &sources, &settings).await?;
        (Some(bucket_file), create_access_keys)
    } else {
        (None, false)
    };

    // (re)load: this also produces the error listing what is still missing
    let sources = config_sources(options);
    let settings = R2D2Builder::from_sources(&sources)?;
    let mut requirements = requirements(&settings, options);

    // without prompts, missing keys are created when that was asked for
    create_access_keys |= options.no_interaction && may_create_access_keys(&settings, options);
    if create_access_keys && !settings.has_any_access_key() {
        requirements.s3 = false;
    } else {
        create_access_keys = false;
    }

    let r2 = R2D2::from_sources(&sources, requirements).map_err(|err| {
        let could_create = options.no_interaction
            && !options.create_access_keys
            && settings.is_cloudflare()
            && !settings.has_any_access_key();

        if could_create {
            anyhow!(
                "{err}\nHint: with --create-access-keys, init creates S3 access keys for just this bucket."
            )
        } else {
            err
        }
    })?;

    Ok(InitConfig {
        r2,
        bucket_file,
        create_access_keys,
    })
}

/// Create S3 keys that only work for this bucket and store them in `target`.
///
/// When the keys can not be stored the token is deleted again, so no unused credential stays behind.
async fn create_and_store_access_keys(
    r2: &R2D2,
    bucket: &str,
    target: &Path,
) -> anyhow::Result<BucketAccessKeys> {
    let keys = r2
        .create_bucket_access_keys(bucket)
        .await
        .with_context(|| format!("Could not create access keys for bucket `{bucket}`"))?;

    let stored = write_env_file(
        target,
        &BTreeMap::from([
            ("R2_ACCESS_KEY_ID".to_string(), keys.access_key_id.clone()),
            (
                "R2_SECRET_ACCESS_KEY".to_string(),
                keys.secret_access_key.clone(),
            ),
        ]),
    )
    .await;

    if let Err(err) = stored {
        let cleanup = r2.delete_api_token(keys.owner, &keys.access_key_id).await;

        return Err(match cleanup {
            Ok(()) => err.context("The new access keys could not be saved, so they were deleted again"),
            Err(_) => err.context(format!(
                "The new access keys could not be saved. Delete the API token `{}` in the Cloudflare dashboard",
                keys.token_name
            )),
        });
    }

    Ok(keys)
}

/// How long new access keys get to start working, and how often that is checked.
const ACCESS_KEYS_WAIT: Duration = Duration::from_secs(60);
const ACCESS_KEYS_RETRY: Duration = Duration::from_secs(3);

/// Make sure the S3 keys can work in the bucket before a repository is set up with them.
///
/// New keys need a moment before R2 accepts them, so those are retried for a while (`wait`).
async fn check_bucket_access(
    r2: &R2D2,
    bucket: &str,
    wait: Duration,
) -> anyhow::Result<()> {
    let operator = r2.clone().into_opendal_operator()?;
    let started = std::time::Instant::now();

    loop {
        match operator.check().await {
            Ok(()) => return Ok(()),
            Err(_) if started.elapsed() < wait => tokio::time::sleep(ACCESS_KEYS_RETRY).await,
            Err(err) => {
                return Err(anyhow::Error::from(err).context(format!(
                    "Bucket `{bucket}` exists, but could not be accessed with `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY`"
                )));
            },
        }
    }
}

/// The access keys step of `init` on Cloudflare: create keys for the bucket when that was asked for, falling
/// back to entering them by hand (or, without prompts, to an explanation), then check that the keys work.
///
/// Returns the configuration with the keys in it.
async fn ensure_access_keys(
    config: InitConfig,
    options: &InitOptions,
) -> anyhow::Result<R2D2> {
    let bucket = config.r2.bucket_or(&None)?;

    if !config.create_access_keys {
        if config.r2.is_cloudflare() {
            check_bucket_access(&config.r2, &bucket, Duration::ZERO).await?;
        }
        return Ok(config.r2);
    }

    let sources = config_sources(options);
    let target = config
        .bucket_file
        .clone()
        .or_else(|| sources.explicit.clone())
        .unwrap_or_else(|| PathBuf::from(".r2"));

    let wait = match create_and_store_access_keys(&config.r2, &bucket, &target).await {
        Ok(keys) => {
            println!(
                "Access keys for bucket `{bucket}` created and saved to {}. They belong to the new API token `{}` (Object Read & Write, this bucket only); delete that token in the Cloudflare dashboard to revoke them.",
                target.display(),
                keys.token_name
            );
            ACCESS_KEYS_WAIT
        },
        Err(err) if options.no_interaction => bail!("{err:#}\n{ACCESS_KEYS_HINT}"),
        Err(err) => {
            cliclack::log::warning(format!("{err:#}"))?;
            cliclack::log::info(ACCESS_KEYS_HINT)?;
            prompt_access_keys(&target).await?;
            Duration::ZERO
        },
    };

    // reload: the keys are in the config now
    let sources = config_sources(options);
    let settings = R2D2Builder::from_sources(&sources)?;
    let r2 = R2D2::from_sources(&sources, requirements(&settings, options))?;

    if !wait.is_zero() {
        println!("Waiting for the new access keys to become active ...");
    }
    check_bucket_access(&r2, &bucket, wait).await.with_context(|| {
        if wait.is_zero() {
            "Check the access keys and run `r2-d2 init` again"
        } else {
            "The new access keys are saved, but R2 does not accept them yet. Wait a minute and run `r2-d2 init` again"
        }
    })?;

    Ok(r2)
}

/// Store project-level settings that were given on the command line or in the environment:
/// - without prompts there is no moment to pick a config location, so the default project file
///   (`./.r2`, or the `--config` file) is created when it does not exist yet;
/// - a `--bucket` that differs from the stored one is saved, otherwise `backup` would use another bucket
///   than the one that was just initialized.
///
/// Only non-secret settings end up here; credentials from the environment are never written to disk.
async fn save_project_settings(
    options: &InitOptions,
    bucket_file: Option<&Path>,
) -> anyhow::Result<()> {
    let sources = config_sources(options);
    let project_file = sources
        .explicit
        .clone()
        .unwrap_or_else(|| PathBuf::from(".r2"));

    let stored = R2D2Builder::from_files(&sources)?;
    let wanted = R2D2Builder::from_sources(&sources)?;
    let mut unsaved = wanted.unsaved_project_settings(&stored);

    let create_project_file = options.no_interaction && !project_file.exists();
    if !create_project_file {
        unsaved.retain(|key, _| key == "R2_BUCKET" && options.bucket.is_some());
    }

    if unsaved.is_empty() {
        return Ok(());
    }

    let target = bucket_file.unwrap_or(&project_file);
    write_env_file(target, &unsaved).await?;
    println!(
        "Saved {} to {}.",
        unsaved.keys().cloned().collect::<Vec<_>>().join(", "),
        target.display()
    );

    Ok(())
}

/// Ask for the repository password and store it.
///
/// For a bucket that already holds a repository the password has to match, so it is verified before it is
/// saved. Only for a new repository a password may be generated.
async fn prompt_repo_password(
    r2: &R2D2,
    sources: &ConfigSources,
    bucket_file: Option<PathBuf>,
) -> anyhow::Result<String> {
    let mut probe = r2.clone();
    probe.set_repo_password("-".to_string()); // not used for the existence check
    let repo_exists = run_blocking(move || is_initialized(&probe.into_rustic()?)).await?;

    let password = if repo_exists {
        let mut verified = None;

        for _attempt in 0..3 {
            let entered = cliclack::password(
                "This bucket already contains a restic repository. Enter its password:",
            )
            .mask('*')
            .interact()?;

            let mut candidate = r2.clone();
            candidate.set_repo_password(entered.clone());

            match run_blocking(move || open_repository(candidate.into_rustic()?).map(|_| ())).await
            {
                Ok(()) => {
                    verified = Some(entered);
                    break;
                },
                Err(err) => cliclack::log::error(format!("{err}"))?,
            }
        }

        verified.ok_or_else(|| anyhow!("Could not open the existing repository, giving up."))?
    } else {
        let entered = cliclack::password(
            "Repository password, used to encrypt your backups (leave empty to generate one):",
        )
        .mask('*')
        .allow_empty()
        .interact()?;

        if entered.is_empty() {
            generate_repo_password()
        } else {
            entered
        }
    };

    // next to the other bucket settings when we know where those are
    let target = match bucket_file.or_else(|| sources.explicit.clone()) {
        Some(path) => path,
        None => prompt_bucket_config_location()?,
    };

    write_env_file(
        &target,
        &BTreeMap::from([("R2_REPO_PASSWORD".to_string(), password.clone())]),
    )
    .await?;

    cliclack::log::warning(format!(
        "The repository password is stored as R2_REPO_PASSWORD in {}. Keep a copy somewhere safe: without it your backups can not be restored.",
        target.display()
    ))?;

    Ok(password)
}

impl Process for InitOptions {
    async fn process(self) -> anyhow::Result<i32> {
        // 1. configuration (interactive unless everything is there already)
        let config = get_or_init_r2_config(&self).await?;
        let bucket_file = config.bucket_file.clone();

        // 2. bucket
        ensure_bucket_ready(&config.r2, &self).await?;
        save_project_settings(&self, bucket_file.as_deref()).await?;

        // 2b. access keys; created only now, since they are tied to the bucket
        let mut r2 = ensure_access_keys(config, &self).await?;

        // 3. repository password; asked last, because the question depends on what is in the bucket
        let sources = config_sources(&self);
        if !R2D2Builder::from_sources(&sources)?.has_repo_password() {
            if self.no_interaction {
                bail!(
                    "No repository password configured. Set `R2_REPO_PASSWORD` (in a config file or the environment) or run without --no-interaction."
                );
            }

            let password = prompt_repo_password(&r2, &sources, bucket_file).await?;
            r2.set_repo_password(password);
        }

        // 4. restic repository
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::s3_bucket::tests::TestServer;

    // Against a throwaway S3 server: ignored by default, `scripts/s3-bucket-creation.sh` runs them.

    fn client(
        server: &TestServer,
        key_id: &str,
        secret: &str,
        bucket: &str,
    ) -> R2D2 {
        let config = BTreeMap::from(
            [
                ("R2_ENDPOINT", server.endpoint.as_str()),
                ("R2_REGION", server.region.as_str()),
                ("R2_ACCESS_KEY_ID", key_id),
                ("R2_SECRET_ACCESS_KEY", secret),
                ("R2_BUCKET", bucket),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string())),
        );

        R2D2Builder::from_map(&config)
            .build(Requirements::REPOSITORY.without_repo_password())
            .expect("complete")
    }

    fn admin(
        server: &TestServer,
        bucket: &str,
    ) -> R2D2 {
        client(server, &server.key_id, &server.secret, bucket)
    }

    const fn unattended() -> InitOptions {
        InitOptions {
            yes: false,
            no: false,
            bucket: None,
            no_interaction: true,
            create_access_keys: false,
        }
    }

    async fn state(r2: &R2D2) -> BucketState {
        r2.s3_bucket()
            .expect("bucket")
            .state()
            .await
            .expect("state")
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn missing_bucket_is_created_and_an_existing_one_is_left_alone() {
        let server = TestServer::from_env();
        let name = TestServer::unique_name("r2d2-init");
        let r2 = admin(&server, &name);
        assert_eq!(state(&r2).await, BucketState::Missing);

        // missing: created
        assert!(
            ensure_s3_bucket(&r2, &name, &unattended())
                .await
                .expect("created")
        );
        assert_eq!(state(&r2).await, BucketState::Exists);

        // something in the bucket, to see that a second run does not touch it
        let operator = r2.clone().into_opendal_operator().expect("operator");
        operator.write("keep.txt", "keep me").await.expect("write");

        // exists: nothing to do, also when creating is not allowed
        assert!(
            !ensure_s3_bucket(&r2, &name, &unattended())
                .await
                .expect("no-op")
        );
        let refuse = InitOptions {
            no: true,
            ..unattended()
        };
        assert!(!ensure_s3_bucket(&r2, &name, &refuse).await.expect("no-op"));

        let kept = operator.read("keep.txt").await.expect("read").to_vec();
        assert_eq!(kept, b"keep me");
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn missing_bucket_is_not_created_after_a_no() {
        let server = TestServer::from_env();
        let name = TestServer::unique_name("r2d2-init-no");
        let r2 = admin(&server, &name);

        let refuse = InitOptions {
            no: true,
            ..unattended()
        };
        let error = ensure_s3_bucket(&r2, &name, &refuse)
            .await
            .expect_err("refused");

        assert!(error.to_string().contains("does not exist"), "{error}");
        assert_eq!(state(&r2).await, BucketState::Missing);
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn keys_that_may_not_create_buckets_get_a_clear_error() {
        let server = TestServer::from_env();
        let name = TestServer::unique_name("r2d2-init-denied");
        let limited = client(
            &server,
            &server.limited_key_id,
            &server.limited_secret,
            &name,
        );

        let error = ensure_s3_bucket(&limited, &name, &unattended())
            .await
            .expect_err("not allowed");
        let error = format!("{error:#}");

        assert!(
            error.contains(&format!("Could not create bucket `{name}`")),
            "{error}"
        );
        assert!(error.contains("not allowed to create buckets"), "{error}");
        assert_eq!(state(&admin(&server, &name)).await, BucketState::Missing);

        // once somebody with more rights made the bucket, the same keys are fine
        admin(&server, &name)
            .s3_bucket()
            .expect("bucket")
            .create()
            .await
            .expect("create");
        assert!(
            !ensure_s3_bucket(&limited, &name, &unattended())
                .await
                .expect("no-op")
        );
    }

    #[tokio::test]
    #[ignore = "needs a local S3 server, see scripts/s3-bucket-creation.sh"]
    async fn wrong_keys_are_reported_as_denied_access() {
        let server = TestServer::from_env();
        let name = TestServer::unique_name("r2d2-init-keys");
        let stranger = client(&server, "nobody", "nothing-nothing", &name);

        let error = ensure_s3_bucket(&stranger, &name, &unattended())
            .await
            .expect_err("wrong keys");

        assert!(error.to_string().contains("was denied"), "{error}");
    }

    // --- access keys, against a stand-in Cloudflare API on localhost -------------------------------

    use crate::r2::s3_secret_of_token;
    use crate::r2::tests::{
        PERMISSION_GROUPS, TOKEN_ACTIVE, TOKEN_CREATED, TOKEN_DELETED, UNAUTHORIZED,
        cloudflare_client, fake_api,
    };

    #[tokio::test]
    async fn created_access_keys_are_stored_next_to_the_bucket_settings() {
        let (api, server) = fake_api(vec![
            (200, TOKEN_ACTIVE),
            (200, PERMISSION_GROUPS),
            (200, TOKEN_CREATED),
        ])
        .await;
        let r2 = cloudflare_client(&api);
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join(".r2");
        std::fs::write(&target, "# mine\nexport R2_BUCKET=bucket\n").expect("write");

        let keys = create_and_store_access_keys(&r2, "bucket", &target)
            .await
            .expect("created");
        assert_eq!(keys.token_name, "r2-d2: bucket");

        let stored = crate::config::load_configfile(&target)
            .expect("parses")
            .expect("exists");
        assert_eq!(stored["R2_BUCKET"], "bucket");
        assert_eq!(stored["R2_ACCESS_KEY_ID"], "new-token-id");
        assert_eq!(
            stored["R2_SECRET_ACCESS_KEY"],
            s3_secret_of_token("new-token-value")
        );
        assert!(
            !std::fs::read_to_string(&target)
                .expect("read")
                .contains("new-token-value"),
            "the token itself is not kept, only the S3 secret derived from it"
        );
        assert_eq!(server.await.expect("server").len(), 3);
    }

    #[tokio::test]
    async fn keys_that_can_not_be_stored_are_deleted_again() {
        let (api, server) = fake_api(vec![
            (200, TOKEN_ACTIVE),
            (200, PERMISSION_GROUPS),
            (200, TOKEN_CREATED),
            (200, TOKEN_DELETED),
        ])
        .await;
        let r2 = cloudflare_client(&api);
        let dir = tempfile::tempdir().expect("tempdir");
        // a directory where the config file should be: writing it fails
        let target = dir.path().join("in-the-way");
        std::fs::create_dir(&target).expect("mkdir");

        let error = create_and_store_access_keys(&r2, "bucket", &target)
            .await
            .expect_err("can not be stored");
        assert!(format!("{error:#}").contains("deleted again"), "{error:#}");

        let requests = server.await.expect("server");
        assert!(
            requests[3].starts_with("DELETE /client/v4/user/tokens/new-token-id HTTP/1.1"),
            "{}",
            requests[3]
        );
    }

    #[tokio::test]
    async fn a_token_without_permission_leaves_the_config_alone() {
        let (api, server) = fake_api(vec![(200, TOKEN_ACTIVE), (403, UNAUTHORIZED)]).await;
        let r2 = cloudflare_client(&api);
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join(".r2");

        let error = create_and_store_access_keys(&r2, "bucket", &target)
            .await
            .expect_err("not allowed");
        let message = format!("{error:#}");

        assert!(
            message.contains("Could not create access keys for bucket `bucket`"),
            "{message}"
        );
        assert!(
            message.contains("not allowed to create API tokens"),
            "{message}"
        );
        assert!(!target.exists());
        server.await.expect("server");
    }

    #[test]
    fn access_keys_are_only_created_when_asked_for() {
        let settings = |pairs: &[(&str, &str)]| {
            R2D2Builder::from_map(
                &pairs
                    .iter()
                    .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                    .collect(),
            )
        };
        let cloudflare = settings(&[("R2_ACCOUNT_ID", "account"), ("R2_API_TOKEN", "token")]);
        let with_keys = settings(&[
            ("R2_ACCOUNT_ID", "account"),
            ("R2_ACCESS_KEY_ID", "key"),
            ("R2_SECRET_ACCESS_KEY", "secret"),
        ]);
        let elsewhere = settings(&[("R2_ENDPOINT", "http://localhost:9000")]);

        let interactive = InitOptions::default();
        let flag = InitOptions {
            create_access_keys: true,
            ..unattended()
        };

        // with prompts the question is asked; without, only on request
        assert!(may_create_access_keys(&cloudflare, &interactive));
        assert!(!may_create_access_keys(&cloudflare, &unattended()));
        assert!(may_create_access_keys(&cloudflare, &flag));

        // --no answers the question
        let refused = InitOptions {
            no: true,
            ..InitOptions::default()
        };
        assert!(!may_create_access_keys(&cloudflare, &refused));

        // existing keys are never replaced, and other S3 services have no Cloudflare tokens
        assert!(!may_create_access_keys(&with_keys, &flag));
        assert!(!may_create_access_keys(&with_keys, &interactive));
        assert!(!may_create_access_keys(&elsewhere, &flag));
    }
}
