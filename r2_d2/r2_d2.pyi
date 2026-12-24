"""
Type stubs for the compiled extension module (`src/lib.rs`).

The Python API is deliberately small: `main_rs` runs the complete command line interface (every command,
including `backup`, `restore`, `snapshots`, `forget` and `prune`), and `usage` is the one thing that is
exposed as a function of its own. New commands are added to the CLI, not to this module.
"""

from typing import NoReturn, final

@final
class R2Usage:
    """Usage of the configured bucket, as the Cloudflare API reports it. Sizes are in bytes."""

    @property
    def end(self) -> str: ...
    @property
    def payload_size(self) -> int: ...
    @property
    def metadata_size(self) -> int: ...
    @property
    def object_count(self) -> int: ...
    @property
    def upload_count(self) -> int: ...
    @property
    def infrequent_access_payload_size(self) -> int: ...
    @property
    def infrequent_access_metadata_size(self) -> int: ...
    @property
    def infrequent_access_object_count(self) -> int: ...
    @property
    def infrequent_access_upload_count(self) -> int: ...
    def __str__(self) -> str: ...
    def __repr__(self) -> str: ...

async def usage() -> R2Usage:
    """
    Usage of the configured bucket.

    Needs `R2_ACCOUNT_ID`, `R2_API_TOKEN` and `R2_BUCKET` (config files or environment);
    raises `RuntimeError` when the config is incomplete and `ValueError` when Cloudflare refuses.
    """

async def error() -> NoReturn:
    """Always raises `ValueError`; exists to try out how errors travel from Rust to Python."""

async def main_rs() -> NoReturn:
    """
    Run the command line interface with the arguments of the current process (`sys.argv[1:]`).

    Does not return: the process exits with the exit code of the command.
    """
