use crate::cli::{Process, RestoreOptions};
use crate::commands::wipe::do_confirm;
use crate::helpers::{human_bytes, run_blocking};
use crate::r2::{R2D2, Requirements};
use crate::restic::{self, RestoreRequest, RestoreSummary, absolute_path, short_id, snapshot_path};
use anyhow::bail;
use rustic_core::repofile::SnapshotFile;
use std::path::Path;

fn describe_plan(
    snapshot: &SnapshotFile,
    summary: &RestoreSummary,
    delete: bool,
) {
    println!(
        "Snapshot {} from {} (host {})",
        short_id(snapshot),
        snapshot.time.format("%Y-%m-%d %H:%M:%S"),
        snapshot.hostname
    );
    for (source, destination) in summary.sources.iter().zip(&summary.destinations) {
        if summary.is_partial {
            println!("  only: {source}\n    to: {}", destination.display());
        } else {
            println!("  to: {}", destination.display());
        }
    }
    println!(
        "  files: {} new, {} to overwrite, {} already up to date",
        summary.files_new, summary.files_overwritten, summary.files_unchanged
    );
    if summary.additional > 0 && delete {
        println!(
            "  {} file(s)/dir(s) in the destination are not in the snapshot and will be REMOVED.",
            summary.additional
        );
        println!(
            "  That includes everything that was excluded from the backup. List them with --dry-run --verbose."
        );
    } else if summary.additional > 0 {
        println!(
            "  {} file(s)/dir(s) in the destination are not in the snapshot; these are left alone",
            summary.additional
        );
    }
    if let Some(host) = &summary.foreign_host {
        println!("  NOTE: this snapshot was made on another machine ({host}), not on this one.");
    }
    println!("  download: {}", human_bytes(summary.restore_size));
}

impl Process for RestoreOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let r2 = R2D2::guess_for(Requirements::REPOSITORY)?;

        // restic's `snapshot:path`; a relative path is taken from the current directory, since snapshots hold
        // absolute paths
        let (snapshot, subpath) = match self.snapshot.split_once(':') {
            Some((_, "")) => bail!(
                "`{}` names no path after the `:`; leave the `:` out to restore everything.",
                self.snapshot
            ),
            Some((snapshot, path)) => (snapshot.to_string(), Some(snapshot_path(Path::new(path))?)),
            None => (self.snapshot, None),
        };

        let request = RestoreRequest {
            snapshot,
            filter: self.filter.into_filter()?,
            subpath,
            includes: self
                .includes
                .iter()
                .map(|path| snapshot_path(Path::new(path)))
                .collect::<anyhow::Result<_>>()?,
            target: self
                .target
                .as_deref()
                .map(|target| absolute_path(Path::new(target)))
                .transpose()?,
            delete: self.delete,
            verify_existing: self.verify_existing,
            dry_run: self.dry_run,
        };

        let (delete, dry_run, yes) = (self.delete, self.dry_run, self.yes);

        let outcome = run_blocking(move || {
            restic::restore(r2.into_rustic()?, &request, |snapshot, summary| {
                describe_plan(snapshot, summary, delete);

                // only bother the user when something on disk is about to change or disappear
                !summary.is_destructive(delete)
                    || do_confirm(
                        "This changes files on this machine (see above). Continue?",
                        yes,
                        false,
                    )
            })
        })
        .await?;

        if dry_run {
            describe_plan(&outcome.snapshot, &outcome.summary, delete);
            println!("Dry run, nothing was restored.");
        } else if outcome.restored {
            println!("Restore finished.");
        } else {
            bail!("Restore cancelled, nothing was changed. (use --yes to skip the confirmation)");
        }

        Ok(0)
    }
}
