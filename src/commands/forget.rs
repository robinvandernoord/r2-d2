use crate::cli::{ForgetOptions, Process, SnapshotFilterOptions};
use crate::commands::prune::describe_prune;
use crate::commands::wipe::do_confirm;
use crate::helpers::run_blocking;
use crate::r2::{R2D2, Requirements};
use crate::restic::{
    self, ForgetPlan, ForgetRequest, KeepPolicy, SnapshotFilter, absolute_path, short_id,
};
use anyhow::bail;
use std::path::Path;
use tabled::settings as table;
use tabled::{Table, Tabled};

impl SnapshotFilterOptions {
    /// Snapshots store absolute paths, so `--path .` has to become one as well.
    pub fn into_filter(self) -> anyhow::Result<SnapshotFilter> {
        let paths = self
            .paths
            .iter()
            .map(|path| Ok(absolute_path(Path::new(path))?.display().to_string()))
            .collect::<anyhow::Result<_>>()?;

        Ok(SnapshotFilter {
            hosts: self.hosts,
            paths,
            tags: self.tags,
        })
    }
}

#[derive(Tabled)]
struct ForgetRow {
    #[tabled(rename = "ID")]
    id: String,
    #[tabled(rename = "Time")]
    time: String,
    #[tabled(rename = "Host")]
    host: String,
    #[tabled(rename = "Tags")]
    tags: String,
    #[tabled(rename = "Paths")]
    paths: String,
    #[tabled(rename = "Action")]
    action: String,
    #[tabled(rename = "Reason")]
    reason: String,
}

/// One table per group of snapshots, with what happens to every snapshot and why.
pub fn forget_tables(plan: &ForgetPlan) -> String {
    let mut out = Vec::new();

    for group in &plan.groups {
        if group.snapshots.is_empty() {
            continue;
        }

        let rows: Vec<ForgetRow> = group
            .snapshots
            .iter()
            .map(|decision| ForgetRow {
                id: short_id(&decision.snapshot),
                time: decision
                    .snapshot
                    .time
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string(),
                host: decision.snapshot.hostname.clone(),
                tags: decision.snapshot.tags.to_string(),
                paths: decision.snapshot.paths.formatln(),
                action: if decision.keep { "keep" } else { "remove" }.to_string(),
                reason: decision.reasons.join(", "),
            })
            .collect();

        let mut table = Table::new(rows);
        table.with(table::Style::rounded());

        if !group.title.is_empty() {
            out.push(format!("Snapshots for {}:", group.title));
        }
        out.push(table.to_string());
    }

    out.join("\n")
}

impl Process for ForgetOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let r2 = R2D2::guess_for(Requirements::REPOSITORY)?;

        let (dry_run, yes, wants_prune) = (self.dry_run, self.yes, self.prune);

        let request = ForgetRequest {
            ids: self.snapshots,
            keep: KeepPolicy {
                last: self.keep_last,
                hourly: self.keep_hourly,
                daily: self.keep_daily,
                weekly: self.keep_weekly,
                monthly: self.keep_monthly,
                yearly: self.keep_yearly,
                within: self.keep_within,
                within_hourly: self.keep_within_hourly,
                within_daily: self.keep_within_daily,
                within_weekly: self.keep_within_weekly,
                within_monthly: self.keep_within_monthly,
                within_yearly: self.keep_within_yearly,
                tags: self.keep_tags,
            },
            filter: self.filter.into_filter()?,
            group_by: self.group_by,
            dry_run,
            prune: wants_prune.then(|| self.prune_options.into_request(dry_run)),
        };

        let outcome = run_blocking(move || {
            restic::forget(r2.into_rustic()?, &request, |plan| {
                println!("{}", forget_tables(plan));

                do_confirm(
                    format!(
                        "Remove {} snapshot(s) and keep {}? This can not be undone.",
                        plan.remove_count(),
                        plan.keep_count()
                    ),
                    yes,
                    false,
                )
            })
        })
        .await?;

        let (remove, keep) = (outcome.plan.remove_count(), outcome.plan.keep_count());

        if remove == 0 && keep == 0 {
            println!("No snapshots found, nothing to remove.");
        } else if remove == 0 {
            println!("{}", forget_tables(&outcome.plan));
            println!("Nothing to remove, all {keep} snapshot(s) are kept.");
        } else if dry_run {
            println!("{}", forget_tables(&outcome.plan));
            println!("Dry run: {remove} snapshot(s) would be removed, {keep} kept.");
        } else if outcome.removed {
            println!("{remove} snapshot(s) removed, {keep} kept.");
        } else {
            bail!("Forget cancelled, nothing was removed. (use --yes to skip the confirmation)");
        }

        if let Some(summary) = &outcome.prune {
            println!("{}", describe_prune(summary));
        } else if outcome.removed {
            println!(
                "The data of removed snapshots is still in the bucket; `r2-d2 prune` (or `forget --prune`) gives the storage back."
            );
        }

        Ok(0)
    }
}
