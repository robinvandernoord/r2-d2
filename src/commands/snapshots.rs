use crate::cli::{Process, SnapshotsOptions};
use crate::helpers::{human_bytes, run_blocking};
use crate::r2::{R2D2, Requirements};
use crate::restic::{self, short_id};
use rustic_core::repofile::SnapshotFile;
use tabled::settings as table;
use tabled::{Table, Tabled};

#[derive(Tabled)]
struct SnapshotRow {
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
    #[tabled(rename = "Files")]
    files: String,
    #[tabled(rename = "Size")]
    size: String,
}

impl From<&SnapshotFile> for SnapshotRow {
    fn from(snapshot: &SnapshotFile) -> Self {
        let (files, size) = snapshot.summary.as_ref().map_or_else(
            // snapshots made by older restic versions have no summary
            || (String::new(), String::new()),
            |summary| {
                (
                    summary.total_files_processed.to_string(),
                    human_bytes(summary.total_bytes_processed),
                )
            },
        );

        Self {
            id: short_id(snapshot),
            time: snapshot.time.format("%Y-%m-%d %H:%M:%S").to_string(),
            host: snapshot.hostname.clone(),
            tags: snapshot.tags.to_string(),
            paths: snapshot.paths.formatln(),
            files,
            size,
        }
    }
}

pub fn snapshots_table(snapshots: &[SnapshotFile]) -> String {
    let rows: Vec<SnapshotRow> = snapshots.iter().map(SnapshotRow::from).collect();

    let mut table = Table::new(rows);
    table.with(table::Style::rounded());

    table.to_string()
}

pub fn snapshots_json(snapshots: &[SnapshotFile]) -> anyhow::Result<String> {
    Ok(serde_json::to_string_pretty(snapshots)?)
}

impl Process for SnapshotsOptions {
    async fn process(self) -> anyhow::Result<i32> {
        let r2 = R2D2::guess_for(Requirements::REPOSITORY)?;

        let filter = self.filter.into_filter()?;
        let filter_description = filter.describe();

        let snapshots = run_blocking(move || restic::snapshots(r2.into_rustic()?, &filter)).await?;

        if self.json {
            println!("{}", snapshots_json(&snapshots)?);
        } else if snapshots.is_empty() && !filter_description.is_empty() {
            println!("No snapshots found for {filter_description}.");
        } else if snapshots.is_empty() {
            println!("No snapshots yet. Create one with `r2-d2 backup`.");
        } else {
            println!("{}", snapshots_table(&snapshots));
            println!("{} snapshot(s)", snapshots.len());
        }

        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> SnapshotFile {
        serde_json::from_str(
            r#"{
                "time": "2026-12-10T03:04:05+00:00",
                "tree": "1111111111111111111111111111111111111111111111111111111111111111",
                "paths": ["/home/user/project", "/etc/app"],
                "hostname": "laptop",
                "tags": ["nightly"],
                "id": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
            }"#,
        )
        .expect("valid snapshot")
    }

    #[test]
    fn table_shows_id_time_host_and_paths() {
        let table = snapshots_table(&[snapshot()]);

        for expected in [
            "ID",
            "Time",
            "abcdef01",
            "2026-12-10",
            "laptop",
            "nightly",
            "/home/user/project",
            "/etc/app",
        ] {
            assert!(
                table.contains(expected),
                "`{expected}` missing in:\n{table}"
            );
        }
        assert!(!table.contains("abcdef012"), "ids are shortened:\n{table}");
    }

    #[test]
    fn json_is_an_array_with_full_ids() {
        let json: serde_json::Value =
            serde_json::from_str(&snapshots_json(&[snapshot()]).expect("json")).expect("parses");

        let first = &json.as_array().expect("array")[0];
        assert_eq!(
            first["id"],
            "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
        );
        assert_eq!(first["hostname"], "laptop");
        assert_eq!(first["paths"][1], "/home/user/project");

        assert_eq!(snapshots_json(&[]).expect("json"), "[]");
    }
}
