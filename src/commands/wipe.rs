use crate::cli::{Process, WipeOptions};
use crate::r2::{ConfigSources, R2D2, R2D2Builder, Requirements};
use crate::r2_purge::empty_repo;
use anyhow::bail;
use cliclack;
use std::fmt::Display;

#[derive(Debug, Default)]
pub struct DeleteBucketOptions {}

pub fn confirm<S: Display>(
    prompt: S,
    initial: bool,
) -> bool {
    let mut input_confirmation = cliclack::confirm(prompt).initial_value(initial);

    input_confirmation.interact().unwrap_or_default()
}

pub fn do_confirm<S: Display>(
    prompt: S,
    yes: bool,
    no: bool,
) -> bool {
    !no && (yes || confirm(prompt, false))
}

pub fn do_confirm_with_initial<S: Display>(
    prompt: S,
    yes: bool,
    no: bool,
    initial: bool,
) -> bool {
    !no && (yes || confirm(prompt, initial))
}

/// What `wipe` needs depends on what it is asked to do.
///
/// S3 keys to remove the contents, and (on Cloudflare, where buckets are managed through the API) the account
/// id and API token to remove the bucket itself. Other S3-compatible services only get their bucket emptied.
pub const fn requirements(
    include_contents: bool,
    include_bucket: bool,
    is_cloudflare: bool,
) -> Requirements {
    let needs_api = include_bucket && is_cloudflare;

    Requirements {
        account_id: needs_api,
        api_token: needs_api,
        s3: include_contents,
        bucket: true,
        repo_password: false,
    }
}

impl Process for WipeOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let sources = ConfigSources::discover().with_override("R2_BUCKET", self.bucket.as_deref());
        let is_cloudflare = R2D2Builder::from_sources(&sources)?.is_cloudflare();

        let r2 = R2D2::from_sources(
            &sources,
            requirements(self.include_contents, self.include_bucket, is_cloudflare),
        )?;

        let Some(bucket) = &r2.bucket else {
            bail!("No bucket configured to wipe!")
        };

        let removes_bucket = self.include_bucket && r2.is_cloudflare();
        let question = match (self.include_contents, removes_bucket) {
            (true, true) => format!("Are you sure you want to remove bucket '{bucket}'? [yN]"),
            (true, false) => format!(
                "Are you sure you want to remove everything in bucket '{bucket}'? The bucket itself stays. [yN]"
            ),
            (false, true) => format!(
                "Are you sure you want to remove bucket '{bucket}'? (it has to be empty already) [yN]"
            ),
            (false, false) => {
                eprintln!("Nothing to do: neither the contents nor the bucket are to be removed.");
                return Ok(0);
            },
        };

        if do_confirm(question, self.yes, false) {
            if self.include_contents {
                empty_repo(&r2).await?;
            }

            if removes_bucket {
                r2.delete_bucket_py(bucket, None).await?;
                eprintln!("Bucket `{bucket}` deleted.");
            }
        }

        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_requires_what_it_is_asked_to_do() {
        // the default on Cloudflare: empty the bucket over S3, remove it through the API
        let everything = requirements(true, true, true);
        assert!(
            everything.s3 && everything.api_token && everything.account_id && everything.bucket
        );

        // another S3 service: the bucket is only emptied, the Cloudflare API is not involved
        let elsewhere = requirements(true, true, false);
        assert!(elsewhere.s3 && !elsewhere.api_token && !elsewhere.account_id);

        // only the contents, or only the (already empty) bucket
        let contents = requirements(true, false, true);
        assert!(contents.s3 && !contents.api_token);
        let bucket = requirements(false, true, true);
        assert!(!bucket.s3 && bucket.api_token && bucket.account_id);

        for requirements in [everything, elsewhere, contents, bucket] {
            assert!(
                !requirements.repo_password,
                "wipe never opens the repository"
            );
        }
    }
}
