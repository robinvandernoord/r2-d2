use crate::cli::{BackupOptions, Process};
use crate::helpers::{human_bytes, run_blocking};
use crate::r2::{R2D2, Requirements};
use crate::restic::{self, BackupRequest, short_id};
use std::path::PathBuf;

impl Process for BackupOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let r2 = R2D2::guess_for(Requirements::REPOSITORY)?;

        let request = BackupRequest {
            paths: self.paths.iter().map(PathBuf::from).collect(),
            excludes: self.excludes,
            exclude_files: self.exclude_files.iter().map(PathBuf::from).collect(),
            tags: self.tags,
            host: self.host,
            time: self.time,
            dry_run: self.dry_run,
        };
        let dry_run = request.dry_run;

        let snapshot = run_blocking(move || restic::backup(r2.into_rustic()?, &request)).await?;

        if dry_run {
            println!("Dry run, nothing was uploaded.");
        } else {
            println!("Snapshot {} saved.", short_id(&snapshot));
        }
        println!("  paths: {}", snapshot.paths);

        if let Some(summary) = &snapshot.summary {
            println!(
                "  files: {} new, {} changed, {} unmodified",
                summary.files_new, summary.files_changed, summary.files_unmodified
            );
            println!(
                "  size:  {} processed, {} added to the repository ({} stored)",
                human_bytes(summary.total_bytes_processed),
                human_bytes(summary.data_added),
                human_bytes(summary.data_added_packed)
            );
        }

        Ok(0)
    }
}
