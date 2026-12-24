use crate::commands::init::prompt_bucket_name;
use crate::commands::wipe::do_confirm_with_initial;
use crate::helpers::mask_secret;
use anyhow::{Context, bail};
use dotenvy::from_path_iter;
use resolve_path::PathResolveExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use tokio::fs;

/// Config file given with `--config`, used instead of the project-level `./.r2` and `./.env`.
static CONFIG_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn set_config_override(path: Option<PathBuf>) {
    *CONFIG_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = path;
}

pub fn config_override() -> Option<PathBuf> {
    CONFIG_OVERRIDE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Parse a dotenv-style config file.
///
/// Returns `None` when the file does not exist and an error when it exists but can not be read or parsed.
/// The error never contains file contents, since those are usually secrets.
pub fn load_configfile(path: &Path) -> anyhow::Result<Option<BTreeMap<String, String>>> {
    if !path.is_file() {
        return Ok(None);
    }

    let iter = from_path_iter(path)
        .map_err(|err| describe_dotenv_error(path, &err))
        .with_context(|| format!("Could not read config file `{}`", path.display()))?;

    let mut config: BTreeMap<String, String> = BTreeMap::new();

    for item in iter {
        match item {
            Ok((key, value)) => {
                config.insert(key, value);
            },
            Err(err) => bail!(
                "Invalid config file `{}`: {}",
                path.display(),
                describe_dotenv_error(path, &err)
            ),
        }
    }

    Ok(Some(config))
}

/// Like `dotenvy`'s own message, but pointing at the line number instead of echoing the line itself.
fn describe_dotenv_error(
    path: &Path,
    err: &dotenvy::Error,
) -> anyhow::Error {
    match err {
        dotenvy::Error::LineParse(line, _) => {
            // dotenvy hands back (part of) the offending line; look up where that is in the file
            let needle = line.lines().next().unwrap_or_default().trim();
            let line_number = std::fs::read_to_string(path)
                .ok()
                .filter(|_| !needle.is_empty())
                .and_then(|text| {
                    text.lines()
                        .position(|candidate| candidate.contains(needle))
                        .map(|idx| idx + 1)
                });

            line_number.map_or_else(
                || anyhow::anyhow!("a line could not be parsed (expected `KEY=value`)"),
                |number| {
                    anyhow::anyhow!("line {number} could not be parsed (expected `KEY=value`)")
                },
            )
        },
        dotenvy::Error::Io(io_err) => anyhow::anyhow!("{io_err}"),
        _ => anyhow::anyhow!("unsupported value"),
    }
}

/// Lenient variant of [`load_configfile`]: anything unreadable counts as "no config".
pub fn read_configfile(path: &Path) -> Option<BTreeMap<String, String>> {
    load_configfile(path).ok().flatten()
}

fn should_use_export(path: &Path) -> bool {
    path.file_name().unwrap_or_default() == ".r2"
}

// Config destinations for account/bucket files
#[derive(Clone, Copy)]
enum ConfigLocation {
    HomeConfigR2, // ~/.config/.r2
    HomeR2,       // ~/.r2
    CwdR2,        // ./.r2
    CwdEnv,       // ./.env
}

impl ConfigLocation {
    const fn value(self) -> &'static str {
        match self {
            Self::HomeConfigR2 => "home_config_r2",
            Self::HomeR2 => "home_r2",
            Self::CwdR2 => "cwd_r2",
            Self::CwdEnv => "cwd_env",
        }
    }
    const fn label(self) -> &'static str {
        match self {
            Self::HomeConfigR2 => "~/.config/.r2",
            Self::HomeR2 => "~/.r2",
            Self::CwdR2 => "./.r2",
            Self::CwdEnv => "./.env",
        }
    }
    const fn hint(self) -> &'static str {
        match self {
            Self::HomeConfigR2 => "config for all projects, recommended for account info",
            Self::HomeR2 => "user-level config",
            Self::CwdR2 => "project-level config, recommended for bucket info",
            Self::CwdEnv => ".env format (no export)",
        }
    }
    fn to_pathbuf(self) -> PathBuf {
        // without the leading `./`, so the path reads nicely in messages
        Path::new(self.label().trim_start_matches("./"))
            .resolve()
            .into()
    }

    const fn as_clicklack(&self) -> (&str, &str, &str) {
        (self.value(), self.label(), self.hint())
    }

    fn from_value(val: &str) -> Self {
        match val {
            "home_config_r2" => Self::HomeConfigR2,
            "home_r2" => Self::HomeR2,
            "cwd_r2" => Self::CwdR2,
            "cwd_env" => Self::CwdEnv,
            _ => {
                eprintln!("Unexpected value '{val}', returning default (~/.config/.r2) instead.");
                Self::HomeConfigR2
            },
        }
    }
}

// Helper: quote only when needed; prefer double quotes; escape backslash, double quote, dollar
fn format_line(
    key: &str,
    value: &str,
    line_use_export: bool,
) -> String {
    let needs_quotes =
        value.chars().any(char::is_whitespace) || value.contains(['#', '"', '\'', '$', '\\', '=']);
    let val = if needs_quotes {
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$");
        format!("\"{escaped}\"")
    } else {
        value.to_string()
    };
    if line_use_export {
        format!("export {key}={val}")
    } else {
        format!("{key}={val}")
    }
}

pub async fn write_env_file(
    path: &Path,
    vars: &BTreeMap<String, String>,
) -> anyhow::Result<()> {
    let is_new_file = !path.exists();

    // Read existing file (preserve comments and unknown lines)
    let existing_text = fs::read_to_string(path).await.unwrap_or_default();
    let mut lines: Vec<String> = if existing_text.is_empty() {
        Vec::new()
    } else {
        existing_text.lines().map(ToString::to_string).collect()
    };

    // Decide export style:
    // - If file already contains any `export KEY=...`, keep using export
    // - Otherwise, fall back to filename heuristic
    let file_uses_export = lines.iter().any(|l| {
        let t = l.trim();
        !t.starts_with('#') && t.starts_with("export ") && t.contains('=')
    });
    let use_export = if lines.is_empty() {
        should_use_export(path)
    } else {
        file_uses_export
    };

    // Build index of existing keys -> (line_idx, had_export_on_that_line)
    let mut key_location: std::collections::HashMap<String, (usize, bool)> =
        std::collections::HashMap::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed_line = line.trim_start();
        if trimmed_line.is_empty() || trimmed_line.starts_with('#') {
            continue;
        }

        let (had_export, rest) = trimmed_line
            .strip_prefix("export ")
            .map_or((false, trimmed_line), |rest| (true, rest));

        if let Some(eq) = rest.find('=') {
            let key = rest[..eq].trim().to_string();
            if !key.is_empty() {
                key_location.insert(key, (idx, had_export));
            }
        }
    }

    // Header management: ensure the "Generated by" comment appears at most once.
    // - If file is empty, start with the header.
    // - If file is non-empty and header missing, append it at the end to avoid disturbing existing comments.
    let header = "# Generated by r2-d2 init";
    // files written by earlier versions carry a slightly different header
    let old_header = "# Generated by R2-D2 interactive init";
    let has_header = lines
        .iter()
        .any(|l| l.trim() == header || l.trim() == old_header);
    if lines.is_empty() {
        lines.push(header.to_string());
    } else if !has_header {
        // Ensure previous content ends with a newline visually when re-joined
        if let Some(last) = lines.last()
            && !last.is_empty()
        {
            lines.push(String::new());
        }
        lines.push(header.to_string());
    }

    // Apply updates: replace in place when key exists; otherwise append
    for (key, value) in vars {
        if let Some((idx, had_export)) = key_location.get(key).copied() {
            // Respect the original line's export usage
            lines[idx] = format_line(key, value, had_export);
        } else {
            // Append using the file's export style
            lines.push(format_line(key, value, use_export));
        }
    }

    // Join and write back
    let mut out = String::new();
    for line in &lines {
        out.push_str(line);
        out.push('\n');
    }

    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).await?;
    }

    write_private(path, out.as_bytes(), is_new_file)
        .await
        .with_context(|| format!("Could not write config file `{}`", path.display()))?;

    let has_secrets = vars.keys().any(|key| {
        ["SECRET", "PASSWORD", "TOKEN"]
            .iter()
            .any(|word| key.contains(word))
    });
    if has_secrets && !is_new_file && is_readable_by_others(path) {
        eprintln!(
            "Warning: `{}` now contains credentials but can be read by other users on this machine (consider `chmod 600`).",
            path.display()
        );
    }

    Ok(())
}

/// Write a config file; a new file is created readable by its owner only, since it holds secrets.
/// The permissions of an existing file are left as they are.
async fn write_private(
    path: &Path,
    content: &[u8],
    is_new_file: bool,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);

    #[cfg(unix)]
    if is_new_file {
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = is_new_file;

    let mut file = options.open(path).await?;
    file.write_all(content).await?;
    file.flush().await
}

#[cfg(unix)]
fn is_readable_by_others(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o044 != 0)
}

#[cfg(not(unix))]
fn is_readable_by_others(_path: &Path) -> bool {
    false
}

/// Ask in which config file something should be stored.
fn prompt_config_location(
    question: &str,
    choices: &[ConfigLocation],
) -> anyhow::Result<PathBuf> {
    let items: Vec<_> = choices.iter().map(ConfigLocation::as_clicklack).collect();

    let selected = cliclack::select(question)
        .items(&items)
        .initial_value(choices[0].value())
        .interact()?;

    Ok(ConfigLocation::from_value(selected).to_pathbuf())
}

/// Ask where the bucket-level settings (bucket, access keys, repository password) should live.
pub fn prompt_bucket_config_location() -> anyhow::Result<PathBuf> {
    prompt_config_location(
        "Where would you like to store your BUCKET config?",
        &[
            ConfigLocation::CwdR2,
            ConfigLocation::HomeR2,
            ConfigLocation::HomeConfigR2,
            ConfigLocation::CwdEnv,
        ],
    )
}

/// Ask for the account-level settings and store them in `target`, or in a location the user picks.
pub async fn prompt_account_config(target: Option<&Path>) -> anyhow::Result<()> {
    let account_path = match target {
        Some(path) => path.to_path_buf(),
        None => prompt_config_location(
            "Where would you like to store your ACCOUNT config?",
            &[
                ConfigLocation::HomeConfigR2,
                ConfigLocation::HomeR2,
                ConfigLocation::CwdR2,
                ConfigLocation::CwdEnv,
            ],
        )?,
    };

    // Load existing for defaults
    let existing = read_configfile(&account_path).unwrap_or_default();

    // Collect fields
    let mut account_vars = BTreeMap::new();

    {
        let mut input = cliclack::Input::new(
            "Cloudflare R2 Account ID (Dashboard: R2 -> Overview -> Account ID):",
        );
        if let Some(v) = existing.get("R2_ACCOUNT_ID") {
            input = input.default_input(v);
        } else {
            input = input.placeholder("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
        }
        let val: String = input.interact()?;
        account_vars.insert("R2_ACCOUNT_ID".to_string(), val);
    }

    {
        let masked_default = existing
            .get("R2_API_TOKEN")
            .map(mask_secret)
            .unwrap_or_default();

        let mut input = cliclack::input(
            "Cloudflare API Token (Profile -> API Tokens; leave as masked or empty to keep existing):",
        );
        if masked_default.is_empty() {
            input = input.placeholder("your-api-token");
        } else {
            input = input.default_input(&masked_default);
        }
        let entered: String = input.interact()?;

        let val: String =
            if !masked_default.is_empty() && (entered.is_empty() || entered == masked_default) {
                existing.get("R2_API_TOKEN").cloned().unwrap_or_default()
            } else {
                entered
            };
        account_vars.insert("R2_API_TOKEN".to_string(), val);
    }

    // Save once
    write_env_file(&account_path, &account_vars).await?;
    Ok(())
}

/// Random password for a new repository (256 bits, hex encoded).
pub fn generate_repo_password() -> String {
    rustic_core::Id::random().to_hex().as_str().to_owned()
}

/// What to do about S3 access keys that are not configured yet.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MissingKeys {
    /// Ask for them.
    Ask,
    /// Offer to create keys for just this bucket first (`yes`/`no`: the answer, when it was given up front).
    OfferToCreate { yes: bool, no: bool },
}

/// Where to get S3 credentials by hand, for when r2-d2 can not create them.
pub const ACCESS_KEYS_HINT: &str = "Create an R2 API token yourself (Dashboard: R2 -> Manage API tokens -> Create API token; permission `Object Read & Write`, applied to this bucket only) and use its S3 credentials as `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY`.";

/// Ask for the bucket-level settings and store them in `target`, or in a location the user picks.
///
/// `extra` holds settings to store alongside, e.g. a custom endpoint that so far only lives in the environment.
/// Returns the file the settings were written to, and whether access keys still have to be created (the user
/// took the offer; that has to wait until the bucket exists).
pub async fn prompt_bucket_config(
    cli_bucket: Option<String>,
    extra: BTreeMap<String, String>,
    target: Option<&Path>,
    missing_keys: MissingKeys,
) -> anyhow::Result<(PathBuf, bool)> {
    let bucket_path = match target {
        Some(path) => path.to_path_buf(),
        None => prompt_bucket_config_location()?,
    };

    // Load existing for defaults
    let existing = read_configfile(&bucket_path).unwrap_or_default();

    // Ask BUCKET NAME exactly once (CLI overrides)
    let chosen_bucket = if let Some(bucket) = cli_bucket {
        bucket
    } else {
        prompt_bucket_name(existing.get("R2_BUCKET").map(String::as_str))?
    };

    // Keys missing?
    let keys_missing = existing
        .get("R2_ACCESS_KEY_ID")
        .is_none_or(String::is_empty)
        || existing
            .get("R2_SECRET_ACCESS_KEY")
            .is_none_or(String::is_empty);

    // half a pair is completed by hand, not replaced by a new pair
    let no_keys = ["R2_ACCESS_KEY_ID", "R2_SECRET_ACCESS_KEY"]
        .iter()
        .all(|key| existing.get(*key).is_none_or(String::is_empty));

    let create_keys = match missing_keys {
        MissingKeys::OfferToCreate { yes, no } if no_keys => do_confirm_with_initial(
            format!(
                "No R2 access keys found. Create keys that only work for bucket `{chosen_bucket}` now? (uses your API token, which has to be allowed to create API tokens)"
            ),
            yes,
            no,
            true,
        ),
        _ => false,
    };

    // Bucket and whatever came along first; the keys follow
    let mut bucket_vars = extra;
    bucket_vars.insert("R2_BUCKET".to_string(), chosen_bucket);
    write_env_file(&bucket_path, &bucket_vars).await?;

    if !create_keys {
        if keys_missing {
            cliclack::log::info(format!("No R2 access keys found. {ACCESS_KEYS_HINT}"))?;
        }
        prompt_access_keys(&bucket_path).await?;
    }

    Ok((bucket_path, create_keys))
}

/// Ask for the S3 access keys and store them in `path`; what is already there is offered as the default.
pub async fn prompt_access_keys(path: &Path) -> anyhow::Result<()> {
    let existing = read_configfile(path).unwrap_or_default();
    let mut key_vars = BTreeMap::new();

    {
        let mut input = cliclack::Input::new(
            "R2 Access Key ID (Dashboard: R2 -> S3 API -> Create API Token -> Access Key ID):",
        );
        if let Some(v) = existing.get("R2_ACCESS_KEY_ID") {
            input = input.default_input(v);
        } else {
            input = input.placeholder("your-access-key-id");
        }
        let val: String = input.interact()?;
        key_vars.insert("R2_ACCESS_KEY_ID".to_string(), val);
    }

    {
        let masked_default = existing
            .get("R2_SECRET_ACCESS_KEY")
            .map(mask_secret)
            .unwrap_or_default();

        let mut input =
            cliclack::Input::new("R2 Secret Access Key (shown once when creating the API token):");

        if masked_default.is_empty() {
            input = input.placeholder("your-secret-access-key");
        } else {
            input = input.default_input(&masked_default);
        }
        let entered: String = input.interact()?;

        let val: String =
            if !masked_default.is_empty() && (entered.is_empty() || entered == masked_default) {
                existing
                    .get("R2_SECRET_ACCESS_KEY")
                    .cloned()
                    .unwrap_or_default()
            } else {
                entered
            };
        key_vars.insert("R2_SECRET_ACCESS_KEY".to_string(), val);
    }

    // Save once (writer preserves comments and appends new keys)
    write_env_file(path, &key_vars).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn missing_file_is_not_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");

        assert_eq!(load_configfile(&dir.path().join(".r2")).expect("ok"), None);
        assert_eq!(read_configfile(&dir.path().join(".r2")), None);
    }

    #[tokio::test]
    async fn written_config_can_be_read_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join(".r2");
        let values = vars(&[
            ("R2_BUCKET", "my-bucket"),
            (
                "R2_REPO_PASSWORD",
                "pass word with $pecial \"chars\" # and = signs",
            ),
        ]);

        write_env_file(&path, &values).await.expect("write");

        assert_eq!(load_configfile(&path).expect("parses"), Some(values));

        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("export R2_BUCKET=my-bucket"), "{text}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "new config files are private");
        }
    }

    #[tokio::test]
    async fn updating_keeps_comments_and_other_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".env");
        std::fs::write(&path, "# mine\nOTHER=1\nR2_BUCKET=old\n").expect("write");

        write_env_file(&path, &vars(&[("R2_BUCKET", "new"), ("R2_REGION", "auto")]))
            .await
            .expect("update");

        let text = std::fs::read_to_string(&path).expect("read");
        assert!(
            text.starts_with("# mine\nOTHER=1\nR2_BUCKET=new\n"),
            "{text}"
        );
        assert!(text.contains("\nR2_REGION=auto\n"), "{text}");
        assert!(
            !text.contains("export "),
            "a .env file gets no export prefix: {text}"
        );

        // an existing file keeps its permissions; only new files are made private
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("chmod");
            write_env_file(&path, &vars(&[("R2_BUCKET", "newer")]))
                .await
                .expect("update");
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o640);
        }
    }

    #[test]
    fn generated_passwords_are_long_and_unique() {
        let first = generate_repo_password();

        assert_eq!(first.len(), 64);
        assert_ne!(first, generate_repo_password());
    }
}
