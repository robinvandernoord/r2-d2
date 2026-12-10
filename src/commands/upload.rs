use crate::cli::{Process, UploadOptions};
use crate::helpers::{IntoPythonError, UnwrapIntoPythonError};
use crate::r2::{R2D2, Requirements};
use crate::r2_upload::upload_file;

impl Process for UploadOptions {
    async fn process(self) -> anyhow::Result<i32> {
        // the public URL is looked up through the Cloudflare API when that is configured, and left out otherwise
        let r2 = R2D2::guess_for(Requirements::OBJECTS).to_python_error("env")?;
        upload_file(&r2, self.file, None).await.unwrap_or_raise()?;

        Ok(0)
    }
}
