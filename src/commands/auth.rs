use crate::cli::{AuthOptions, Process};
use crate::helpers::IntoPythonError;
use crate::r2::{R2D2, Requirements};
use anyhow::bail;

impl Process for AuthOptions {
    async fn process(self) -> anyhow::Result<i32> {
        // only the token is checked; the account id is used when it is there (for tokens owned by an account)
        let r2d2 = R2D2::guess_for(Requirements::API_TOKEN).to_python_error("env")?;

        if self.show {
            eprintln!("{:}", &r2d2);
        }

        let verification = r2d2.verify_py().await.inspect_err(|_| {
            if !r2d2.has_account_id() {
                eprintln!(
                    "Hint: a token that belongs to an account (not to a user) can only be checked together with `R2_ACCOUNT_ID`."
                );
            }
        })?;

        // Obfuscate the verification ID
        let id = &verification.id;
        let obfuscated_id = if !self.show && id.len() > 8 {
            format!("{}...{}", &id[..4], &id[id.len() - 4..])
        } else {
            id.clone()
        };

        if verification.ok() {
            println!("Authorization ok: {obfuscated_id}");
            Ok(0)
        } else {
            println!(
                "Authorization failed: {} (status: {})",
                obfuscated_id, verification.status
            );
            bail!("Authorization failed.")
        }
    }
}
