use crate::commands::init::prompt_bucket_name;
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
        Path::new(self.label()).resolve().into()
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

    fs::write(path, out)
        .await
        .with_context(|| format!("Could not write config file `{}`", path.display()))?;

    // the file holds secrets, so a freshly created one is only readable by its owner
    #[cfg(unix)]
    if is_new_file {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    }

    Ok(())
}

pub async fn prompt_account_config() -> anyhow::Result<()> {
    // Choose where to store account config
    let account_choices = [
        ConfigLocation::HomeConfigR2,
        ConfigLocation::HomeR2,
        ConfigLocation::CwdR2,
        ConfigLocation::CwdEnv,
    ];
    let account_items: Vec<_> = account_choices
        .iter()
        .map(ConfigLocation::as_clicklack)
        .collect();

    let selected_account_value =
        cliclack::Select::new("Where would you like to store your ACCOUNT config?")
            .items(&account_items)
            .initial_value(ConfigLocation::HomeConfigR2.value())
            .interact()?;

    let account_loc = ConfigLocation::from_value(selected_account_value);
    let account_path = account_loc.to_pathbuf();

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

/// Ask for the bucket-level settings and store them.
///
/// `has_repo_password` tells whether a repository password is already configured somewhere
/// (another file or the environment), in which case it is not asked for again.
/// `extra` holds settings to store alongside, e.g. a custom endpoint that so far only lives in the environment.
pub async fn prompt_bucket_config(
    cli_bucket: Option<String>,
    has_repo_password: bool,
    extra: BTreeMap<String, String>,
) -> anyhow::Result<String> {
    // Choose where to store bucket config
    let bucket_choices = [
        ConfigLocation::CwdR2,
        ConfigLocation::HomeR2,
        ConfigLocation::HomeConfigR2,
        ConfigLocation::CwdEnv,
    ];

    let bucket_items: Vec<_> = bucket_choices
        .iter()
        .map(ConfigLocation::as_clicklack)
        .collect();

    let selected_bucket_value =
        cliclack::select("Where would you like to store your BUCKET config?")
            .items(&bucket_items)
            .initial_value(ConfigLocation::CwdR2.value())
            .interact()?;

    let bucket_loc = ConfigLocation::from_value(selected_bucket_value);
    let bucket_path = bucket_loc.to_pathbuf();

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

    if keys_missing {
        // todo: automatically create bucket-scoped access keys using the provided API token
        //  (in progress in `rs-cloudflare-api`); first check permissions at `/user/tokens/permission_groups`
        // fixme: using only bucket-level access should also work (allow ACCOUNT none) albeit with less automatic functionality
        cliclack::log::info(
            "No R2 access keys found. Create an R2 API token (Dashboard: R2 -> Manage API tokens) and enter its S3 credentials below.",
        )?;
    }

    // Collect keys (with defaults)
    let mut bucket_vars = extra;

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
        bucket_vars.insert("R2_ACCESS_KEY_ID".to_string(), val);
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
        bucket_vars.insert("R2_SECRET_ACCESS_KEY".to_string(), val);
    }

    // Repository password: keep what is there, otherwise ask (or generate)
    let stored_password = existing
        .get("R2_REPO_PASSWORD")
        .is_some_and(|password| !password.is_empty());

    if !stored_password && !has_repo_password {
        let entered = cliclack::password(
            "Repository password, used to encrypt your backups (leave empty to generate one):",
        )
        .mask('*')
        .allow_empty()
        .interact()?;

        let password = if entered.is_empty() {
            cliclack::log::warning(format!(
                "Generated a repository password, stored as R2_REPO_PASSWORD in {}. Keep a copy somewhere safe: without it your backups can not be restored.",
                bucket_loc.label()
            ))?;
            generate_repo_password()
        } else {
            entered
        };

        bucket_vars.insert("R2_REPO_PASSWORD".to_string(), password);
    }

    // Bucket last
    bucket_vars.insert("R2_BUCKET".to_string(), chosen_bucket.clone());

    // Save once (writer preserves comments and appends new keys; order is enforced by its logic)
    write_env_file(&bucket_path, &bucket_vars).await?;

    Ok(chosen_bucket)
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
    }

    #[test]
    fn generated_passwords_are_long_and_unique() {
        let first = generate_repo_password();

        assert_eq!(first.len(), 64);
        assert_ne!(first, generate_repo_password());
    }
}
