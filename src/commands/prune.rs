use crate::cli::{Process, PruneOptions, PruneTuningOptions};
use crate::helpers::{human_bytes, run_blocking};
use crate::r2::{R2D2, Requirements};
use crate::restic::{self, PRUNE_KEEP_MARKED_HOURS, PruneRequest, PruneSummary};

impl PruneTuningOptions {
    pub fn into_request(
        self,
        dry_run: bool,
    ) -> PruneRequest {
        PruneRequest {
            dry_run,
            instant_delete: self.instant_delete,
            max_unused: self.max_unused,
            max_repack: self.max_repack,
        }
    }
}

/// The outcome of a prune (or of the plan, for a dry run) in a few lines.
pub fn describe_prune(summary: &PruneSummary) -> String {
    let would = if summary.dry_run { "would be " } else { "" };
    let mut lines = vec![format!(
        "Repository data: {}, of which {} is not used by any snapshot.",
        human_bytes(summary.total),
        human_bytes(summary.unused)
    )];

    if summary.dropped > 0 || summary.repacked > 0 {
        lines.push(format!(
            "  {} of unused data {would}dropped ({} still in use {would}rewritten into new packs, {} unused left in place)",
            human_bytes(summary.dropped),
            human_bytes(summary.repacked),
            human_bytes(summary.unused_after),
        ));
    }
    if summary.packs_deleted > 0 {
        lines.push(format!(
            "  {} pack file(s) {would}deleted ({})",
            summary.packs_deleted,
            human_bytes(summary.size_deleted)
        ));
    }
    if summary.packs_marked > 0 {
        lines.push(format!(
            "  {} pack file(s) ({}) {would}marked for removal: a prune that runs at least {PRUNE_KEEP_MARKED_HOURS} hours later deletes them (or use --instant-delete when no backup is running)",
            summary.packs_marked,
            human_bytes(summary.size_marked)
        ));
    }
    if summary.packs_deleted == 0 && summary.packs_marked == 0 {
        lines.push("  Nothing to remove.".to_string());
    }

    lines.join("\n")
}

impl Process for PruneOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let r2 = R2D2::guess_for(Requirements::REPOSITORY)?;
        let request = self.prune_options.into_request(self.dry_run);

        let summary = run_blocking(move || restic::prune(r2.into_rustic()?, &request)).await?;

        println!("{}", describe_prune(&summary));
        if summary.dry_run {
            println!("Dry run, nothing was removed.");
        } else {
            println!("Prune finished.");
        }

        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_tells_marked_from_deleted() {
        let marked = describe_prune(&PruneSummary {
            total: 3_000_000,
            unused: 1_000_000,
            dropped: 1_000_000,
            packs_marked: 2,
            size_marked: 1_000_100,
            ..Default::default()
        });
        assert!(marked.contains("Repository data: 3 MB"), "{marked}");
        assert!(
            marked.contains("2 pack file(s) (1 MB) marked for removal"),
            "{marked}"
        );
        assert!(marked.contains("23 hours"), "{marked}");
        assert!(!marked.contains("deleted"), "{marked}");

        let dry_run = describe_prune(&PruneSummary {
            dry_run: true,
            instant_delete: true,
            dropped: 5,
            packs_deleted: 1,
            size_deleted: 5,
            ..Default::default()
        });
        assert!(
            dry_run.contains("1 pack file(s) would be deleted"),
            "{dry_run}"
        );

        let nothing = describe_prune(&PruneSummary::default());
        assert!(nothing.contains("Nothing to remove."), "{nothing}");
    }
}
