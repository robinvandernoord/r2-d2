use crate::cli::{Process, UploadOptions};
use crate::helpers::{IntoPythonError, UnwrapIntoPythonError};
use crate::r2::R2D2;
use crate::r2_upload::upload_file;

impl Process for UploadOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let r2 = R2D2::guess().to_python_error("env")?;
        upload_file(&r2, self.file, None).await.unwrap_or_raise()?;

        Ok(0)
    }
}
