#![expect(
    clippy::literal_string_with_formatting_args,
    reason = "Rustic Errors expect formatting like that and may include extra variables not known at this point."
)]

use bytes::Bytes;
use opendal::Operator;
use opendal::services::S3 as S3Builder;
use rustic_core::{
    ErrorKind, FileType, Id, ReadBackend, RepositoryBackends, RusticError, RusticResult,
    WriteBackend,
};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use tokio::runtime::Handle;
use tokio::runtime::Runtime;
use tokio::task;
use typed_path::UnixPathBuf;

/// Uses opendal async instead of blocking
#[derive(Clone, Debug)]
pub struct R2Backend {
    // account_id: String,
    // key_id: String,
    // secret: String,
    // bucket: String,
    operator: Operator,
    endpoint_url: String,
    /// Runtime that drives the async opendal calls.
    /// Rustic calls the backend from its own (non-tokio) worker threads, so the handle is captured up front.
    runtime: Handle,
}

/// Shared runtime for when the backend is created outside of tokio (e.g. plain unit tests).
fn fallback_runtime() -> anyhow::Result<Handle> {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();

    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime.handle().clone());
    }

    let runtime = Runtime::new()?;
    Ok(RUNTIME.get_or_init(|| runtime).handle().clone())
}

impl R2Backend {
    fn s3_builder(
        key_id: &str,
        secret: &str,
        bucket: &str,
        endpoint_url: &str,
        s3_region: Option<&str>,
    ) -> S3Builder {
        let region = s3_region.unwrap_or("auto");

        S3Builder::default()
            // set the storage bucket for OpenDAL
            .root("/")
            .region(region)
            .endpoint(endpoint_url)
            .access_key_id(key_id)
            .secret_access_key(secret)
            .bucket(bucket)
    }
    // fn as_s3_builder(&self) -> S3Builder {
    //     Self::s3_builder(&self.account_id, &self.key_id, &self.secret, &self.bucket)
    // }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "We have to consume the R2D2 object anyway (for account id) so it's fine."
    )]
    pub fn try_new(
        key_id: String,
        secret: String,
        bucket: String,
        endpoint_url: String,
        s3_region: Option<&str>,
    ) -> anyhow::Result<Self> {
        let builder = Self::s3_builder(&key_id, &secret, &bucket, &endpoint_url, s3_region);

        let async_op: Operator = Operator::new(builder)?.finish();

        Self::from_operator(async_op, endpoint_url)
    }

    /// Wrap any opendal operator (S3, but also e.g. a local filesystem) as a restic backend.
    pub fn from_operator(
        operator: Operator,
        location: String,
    ) -> anyhow::Result<Self> {
        let runtime = Handle::try_current().or_else(|_| fallback_runtime())?;

        Ok(Self {
            operator,
            endpoint_url: location,
            runtime,
        })
    }

    /// Run a future to completion from sync code, whether or not the current thread belongs to tokio.
    fn block_on<F: Future>(
        &self,
        future: F,
    ) -> F::Output {
        match Handle::try_current() {
            Ok(handle) => task::block_in_place(|| handle.block_on(future)),
            Err(_) => self.runtime.block_on(future),
        }
    }

    pub fn into_operator(self) -> Operator {
        self.operator
    }

    pub fn into_backends(self) -> RepositoryBackends {
        RepositoryBackends::new(Arc::new(self), None)
    }

    // code from `https://github.com/rustic-rs/rustic_core/blob/13587a2d5fe3b708544b76c3a9539a6906356ecb/crates/backend/src/opendal.rs`
    // but using non-blocking operator (since we're already in tokio)

    async fn list_with_size_async(
        &self,
        tpe: FileType,
    ) -> RusticResult<Vec<(Id, u32)>> {
        if tpe == FileType::Config {
            return match self.operator.stat("config").await {
                Ok(entry) => Ok(vec![(
                    Id::default(),
                    entry.content_length().try_into().map_err(|err| {
                        RusticError::with_source(
                            ErrorKind::Internal,
                            "Parsing content length `{length}` failed",
                            err,
                        )
                            .attach_context("length", entry.content_length().to_string())
                    })?,
                )]),
                Err(err) if err.kind() == opendal::ErrorKind::NotFound => Ok(Vec::new()),
                Err(err) => Err(err).map_err(|err|
                    RusticError::with_source(
                        ErrorKind::Backend,
                        "Getting Metadata of type `{type}` failed in the backend. Please check if `{type}` exists.",
                        err,
                    )
                        .attach_context("type", tpe.to_string())
                ),
            };
        }

        let path = tpe.dirname().to_string() + "/";
        let entries = self
            .operator
            .list_with(&path)
            .recursive(true)
            .await
            .map_err(|err|
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Listing all files of `{type}` in directory `{path}` and their sizes failed in the backend. Please check if the given path is correct.",
                    err,
                )
                    .attach_context("path", path)
                    .attach_context("type", tpe.to_string())
            )?;

        let mut files = Vec::new();

        for entry in entries {
            if !entry.metadata().is_file() {
                continue;
            }

            let Ok(id) = entry.name().parse::<Id>().inspect_err(|err| {
                eprintln!("Error while listing files: {}", err.display_log());
            }) else {
                continue;
            };

            // S3 reports sizes in its listings. Services that do not (the local filesystem, in the tests) say
            // 0 there, which no file of a repository ever is; ask for the size of those one by one, since
            // `prune` compares it with the index.
            let mut length = entry.metadata().content_length();
            if length == 0 {
                length = self
                    .operator
                    .stat(entry.path())
                    .await
                    .map_err(|err| {
                        RusticError::with_source(
                            ErrorKind::Backend,
                            "Getting the size of `{path}` failed in the backend.",
                            err,
                        )
                        .attach_context("path", entry.path().to_string())
                    })?
                    .content_length();
            }

            let size = length.try_into().map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Internal,
                    "Parsing content length `{length}` failed",
                    err,
                )
                .attach_context("length", length.to_string())
            })?;

            files.push((id, size));
        }

        Ok(files)
    }

    fn path(
        &self,
        tpe: FileType,
        id: &Id,
    ) -> String {
        let hex_id = id.to_hex();
        match tpe {
            FileType::Config => UnixPathBuf::from("config"),
            FileType::Pack => UnixPathBuf::from("data")
                .join(&hex_id[0..2])
                .join(&hex_id[..]),
            _ => UnixPathBuf::from(tpe.dirname()).join(&hex_id[..]),
        }
        .to_string()
    }

    async fn read_full_async(
        &self,
        tpe: FileType,
        id: &Id,
    ) -> RusticResult<Bytes> {
        let path = self.path(tpe, id);
        Ok(self
            .operator
            .read(&path)
            .await
            .map_err(|err|
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Reading file `{path}` failed in the backend. Please check if the given path is correct.",
                    err,
                )
                    .attach_context("path", path)
                    .attach_context("type", tpe.to_string())
                    .attach_context("id", id.to_string())
            )?
            .to_bytes())
    }

    async fn read_partial_async(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        let range = u64::from(offset)..u64::from(offset + length);
        let path = self.path(tpe, id);

        Ok(self
            .operator
            .read_with(&path)
            .range(range)
            .await
            .map_err(|err|
                RusticError::with_source(
                    ErrorKind::Backend,
                    "Partially reading file `{path}` failed in the backend. Please check if the given path is correct.",
                    err,
                )
                    .attach_context("path", path)
                    .attach_context("type", tpe.to_string())
                    .attach_context("id", id.to_string())
                    .attach_context("offset", offset.to_string())
                    .attach_context("length", length.to_string())
            )?
            .to_bytes())
    }

    async fn write_bytes_async(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        buf: Bytes,
    ) -> RusticResult<()> {
        let filename = self.path(tpe, id);
        self.operator.write(&filename, buf).await.map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Writing file `{path}` failed in the backend. Please check if the given path is correct.",
                err,
            )
                .attach_context("path", filename)
                .attach_context("type", tpe.to_string())
                .attach_context("id", id.to_string())
        })?;

        Ok(())
    }

    async fn remove_async(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
    ) -> RusticResult<()> {
        let filename = self.path(tpe, id);
        self.operator.delete(&filename).await.map_err(|err| {
            RusticError::with_source(
                ErrorKind::Backend,
                "Deleting file `{path}` failed in the backend. Please check if the given path is correct.",
                err,
            )
                .attach_context("path", filename)
                .attach_context("type", tpe.to_string())
                .attach_context("id", id.to_string())
        })?;
        Ok(())
    }
}

impl ReadBackend for R2Backend {
    fn location(&self) -> String {
        self.endpoint_url.to_owned()
    }

    // Forward to async functions using existing runtime

    fn list_with_size(
        &self,
        tpe: FileType,
    ) -> RusticResult<Vec<(Id, u32)>> {
        self.block_on(self.list_with_size_async(tpe))
    }

    fn read_full(
        &self,
        tpe: FileType,
        id: &Id,
    ) -> RusticResult<Bytes> {
        self.block_on(self.read_full_async(tpe, id))
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.block_on(self.read_partial_async(tpe, id, cacheable, offset, length))
    }
}

impl WriteBackend for R2Backend {
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        buf: Bytes,
    ) -> RusticResult<()> {
        self.block_on(self.write_bytes_async(tpe, id, cacheable, buf))
    }

    fn remove(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
    ) -> RusticResult<()> {
        self.block_on(self.remove_async(tpe, id, cacheable))
    }
}
