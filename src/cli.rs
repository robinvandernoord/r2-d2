use clap::Parser;
use clap_complete::Shell;

pub const fn get_styles() -> clap::builder::Styles {
    clap::builder::Styles::styled()
        .usage(
            anstyle::Style::new()
                .bold()
                .underline()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Yellow))),
        )
        .header(
            anstyle::Style::new()
                .bold()
                .underline()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Yellow))),
        )
        .literal(
            anstyle::Style::new().fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Green))),
        )
        .invalid(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Red))),
        )
        .error(
            anstyle::Style::new()
                .bold()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Red))),
        )
        .valid(
            anstyle::Style::new()
                .bold()
                .underline()
                .fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::Green))),
        )
        .placeholder(
            anstyle::Style::new().fg_color(Some(anstyle::Color::Ansi(anstyle::AnsiColor::White))),
        )
}

pub trait Process {
    fn process(self) -> impl Future<Output = anyhow::Result<i32>> + Send;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Parser)]
#[clap(version, styles=get_styles())]
pub struct Args {
    #[arg(long = "generate", value_enum)]
    pub generator: Option<Shell>,

    #[arg(
        long,
        global = true,
        value_name = "FILE",
        help = "Config file to use instead of ./.r2 and ./.env (environment variables still win)"
    )]
    pub config: Option<String>,

    #[arg(
        short,
        long,
        global = true,
        help = "Show more details about what is going on"
    )]
    pub verbose: bool,

    #[clap(subcommand)]
    pub cmd: Commands,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct AuthOptions {
    // add a boolean option to show full key:
    #[clap(short, long, help = "Show full key")]
    pub show: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct OverviewOptions {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct UploadOptions {
    #[arg(help = "File to upload to the configured R2 bucket")]
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(about = "Set up the config, the R2 bucket and the restic repository")]
pub struct InitOptions {
    #[clap(
        short,
        long,
        conflicts_with = "no",
        help = "Automatically answer 'yes' to prompts"
    )]
    pub yes: bool,

    #[clap(
        short,
        long,
        conflicts_with = "yes",
        help = "Automatically answer 'no' to prompts"
    )]
    pub no: bool,

    #[clap(short, long, help = "R2 Bucket to use")]
    pub bucket: Option<String>,

    #[clap(
        long,
        help = "Never prompt: take everything from config files, environment variables and flags, and fail if something is missing"
    )]
    pub no_interaction: bool,

    #[clap(
        long,
        conflicts_with = "no",
        help = "When no S3 access keys are configured, create keys that only work for this bucket (Cloudflare only; R2_API_TOKEN must be allowed to create API tokens)"
    )]
    pub create_access_keys: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(about = "Back up files to the restic repository in your R2 bucket")]
pub struct BackupOptions {
    #[arg(
        help = "Files or directories to back up",
        default_value = ".",
        value_name = "PATH"
    )]
    pub paths: Vec<String>,

    #[clap(
        short,
        long = "exclude",
        value_name = "PATTERN",
        help = "Exclude files matching this pattern, e.g. '*.log' or 'node_modules' (can be used multiple times)"
    )]
    pub excludes: Vec<String>,

    #[clap(
        long = "exclude-file",
        value_name = "FILE",
        help = "Read exclude patterns from a file, one per line (can be used multiple times)"
    )]
    pub exclude_files: Vec<String>,

    #[clap(
        short,
        long = "tag",
        value_name = "TAG",
        help = "Tag to add to the snapshot (can be used multiple times)"
    )]
    pub tags: Vec<String>,

    #[clap(
        long,
        help = "Hostname to store in the snapshot instead of the real one"
    )]
    pub host: Option<String>,

    #[clap(
        long,
        value_name = "TIME",
        help = "Time to store in the snapshot instead of now, e.g. 2026-01-31T12:00:00+01:00"
    )]
    pub time: Option<String>,

    #[clap(long, help = "Show what would be backed up without uploading anything")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(about = "Restore a snapshot, by default to the original paths")]
pub struct RestoreOptions {
    #[arg(
        help = "Snapshot to restore: (the start of) a snapshot ID, or 'latest'. Add ':PATH' to restore only that file or directory of it",
        default_value = "latest",
        value_name = "SNAPSHOT[:PATH]"
    )]
    pub snapshot: String,

    #[clap(
        short,
        long = "include",
        value_name = "PATH",
        help = "Restore only this file or directory of the snapshot (can be used multiple times)"
    )]
    pub includes: Vec<String>,

    #[clap(flatten)]
    pub filter: SnapshotFilterOptions,

    #[clap(
        short,
        long,
        value_name = "DIR",
        help = "Restore into this directory instead of to the original paths"
    )]
    pub target: Option<String>,

    #[clap(
        long,
        help = "Also remove files from the destination that are not in the snapshot"
    )]
    pub delete: bool,

    #[clap(
        long,
        help = "Compare existing files by content instead of by size and modification time"
    )]
    pub verify_existing: bool,

    #[clap(long, help = "Show what would be restored without writing anything")]
    pub dry_run: bool,

    #[clap(short, long, help = "Don't ask before overwriting or removing files")]
    pub yes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(about = "List the snapshots in the restic repository")]
pub struct SnapshotsOptions {
    #[clap(long, help = "Print the snapshots as JSON instead of a table")]
    pub json: bool,

    #[clap(flatten)]
    pub filter: SnapshotFilterOptions,
}

/// Options that pick the snapshots a command looks at.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct SnapshotFilterOptions {
    #[clap(
        long = "host",
        value_name = "HOST",
        help = "Only consider snapshots made on this host (can be used multiple times)"
    )]
    pub hosts: Vec<String>,

    #[clap(
        long = "path",
        value_name = "PATH",
        help = "Only consider snapshots that were made of this path (can be used multiple times, all have to match)"
    )]
    pub paths: Vec<String>,

    #[clap(
        long = "tag",
        value_name = "TAG[,TAG]",
        help = "Only consider snapshots with all of these tags (can be used multiple times, one has to match)"
    )]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct PruneTuningOptions {
    #[clap(
        long,
        help = "Delete unused pack files right away instead of marking them for a later prune. Only use this when no backup is running"
    )]
    pub instant_delete: bool,

    #[clap(
        long,
        value_name = "LIMIT",
        help = "Unused data that may stay behind in partly used packs: a percentage of the repository size, a size like 500MB, or 'unlimited' [default: 5%]"
    )]
    pub max_unused: Option<String>,

    #[clap(
        long,
        value_name = "LIMIT",
        help = "Data that may be rewritten to get rid of unused data: a percentage, a size, or 'unlimited' [default: 10%]"
    )]
    pub max_repack: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(
    about = "Remove snapshots, by id or by a retention policy (--keep-*)",
    after_help = "Removing a snapshot does not free storage by itself; add --prune or run `r2-d2 prune` afterwards."
)]
pub struct ForgetOptions {
    #[arg(
        value_name = "SNAPSHOT",
        help = "(The start of) the ids of the snapshots to remove; without ids the --keep-* options decide"
    )]
    pub snapshots: Vec<String>,

    #[clap(
        short = 'l',
        long,
        value_name = "N",
        allow_negative_numbers = true,
        help = "Keep the last N snapshots (-1 for all)"
    )]
    pub keep_last: Option<i32>,

    #[clap(
        short = 'H',
        long,
        value_name = "N",
        allow_negative_numbers = true,
        help = "Keep the last snapshot of each of the last N hours that have one"
    )]
    pub keep_hourly: Option<i32>,

    #[clap(
        short = 'd',
        long,
        value_name = "N",
        allow_negative_numbers = true,
        help = "Keep the last snapshot of each of the last N days that have one"
    )]
    pub keep_daily: Option<i32>,

    #[clap(
        short = 'w',
        long,
        value_name = "N",
        allow_negative_numbers = true,
        help = "Keep the last snapshot of each of the last N weeks that have one"
    )]
    pub keep_weekly: Option<i32>,

    #[clap(
        short = 'm',
        long,
        value_name = "N",
        allow_negative_numbers = true,
        help = "Keep the last snapshot of each of the last N months that have one"
    )]
    pub keep_monthly: Option<i32>,

    #[clap(
        long,
        value_name = "N",
        allow_negative_numbers = true,
        help = "Keep the last snapshot of each of the last N years that have one"
    )]
    pub keep_yearly: Option<i32>,

    #[clap(
        long,
        value_name = "DURATION",
        help = "Keep snapshots newer than this, counted back from the latest snapshot: e.g. 1y5m7d2h, 30d"
    )]
    pub keep_within: Option<String>,

    #[clap(
        long,
        value_name = "DURATION",
        help = "Keep hourly snapshots newer than this"
    )]
    pub keep_within_hourly: Option<String>,

    #[clap(
        long,
        value_name = "DURATION",
        help = "Keep daily snapshots newer than this"
    )]
    pub keep_within_daily: Option<String>,

    #[clap(
        long,
        value_name = "DURATION",
        help = "Keep weekly snapshots newer than this"
    )]
    pub keep_within_weekly: Option<String>,

    #[clap(
        long,
        value_name = "DURATION",
        help = "Keep monthly snapshots newer than this"
    )]
    pub keep_within_monthly: Option<String>,

    #[clap(
        long,
        value_name = "DURATION",
        help = "Keep yearly snapshots newer than this"
    )]
    pub keep_within_yearly: Option<String>,

    #[clap(
        long = "keep-tag",
        value_name = "TAG[,TAG]",
        help = "Keep snapshots with all of these tags (can be used multiple times)"
    )]
    pub keep_tags: Vec<String>,

    #[clap(flatten)]
    pub filter: SnapshotFilterOptions,

    #[clap(
        short,
        long,
        value_name = "GROUP",
        help = "Apply the policy to each group of snapshots with the same host, paths and/or tags; '' for one group [default: host,paths]"
    )]
    pub group_by: Option<String>,

    #[clap(
        long,
        help = "Also prune the repository afterwards, to give the storage back"
    )]
    pub prune: bool,

    #[clap(flatten)]
    pub prune_options: PruneTuningOptions,

    #[clap(long, help = "Show what would be removed without removing anything")]
    pub dry_run: bool,

    #[clap(short, long, help = "Don't ask before removing snapshots")]
    pub yes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(about = "Remove data from the repository that no snapshot uses anymore")]
pub struct PruneOptions {
    #[clap(flatten)]
    pub prune_options: PruneTuningOptions,

    #[clap(long, help = "Show what would be removed without removing anything")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct WipeOptions {
    #[clap(short, long, help = "Don't ask for confirmation")]
    pub yes: bool,
    pub bucket: Option<String>,

    // `--include-bucket=false` switches a part off; as plain flags these two could only ever be true
    #[clap(
        long,
        help = "Also remove bucket contents (bucket must be empty before removing)",
        value_name = "BOOL",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = true,
        default_missing_value = "true"
    )]
    pub include_contents: bool,

    #[clap(
        long,
        help = "Also remove bucket itself",
        value_name = "BOOL",
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        require_equals = true,
        default_value_t = true,
        default_missing_value = "true"
    )]
    pub include_bucket: bool,
}

macro_rules! register_cli {
    ($name:ident { $($variant:ident($opts:ty)),* $(,)? }) => {
        // one value per run, so the size of the largest set of options does not matter
        #[allow(clippy::large_enum_variant)]
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Parser)]
        pub enum $name {
            $($variant($opts)),*
        }

        impl Process for $name {
            async fn process(self) -> anyhow::Result<i32> {
                match self {
                    $(Self::$variant(opts) => opts.process().await,)*
                }
            }
        }
    };
}

// Usage
register_cli!(Commands {
    // main commands
    Backup(BackupOptions),
    Restore(RestoreOptions),
    Snapshots(SnapshotsOptions),
    Forget(ForgetOptions),
    Prune(PruneOptions),

    // helper commands
    Auth(AuthOptions),
    Init(InitOptions),
    Overview(OverviewOptions),
    Upload(UploadOptions),
    Wipe(WipeOptions)
});

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Args {
        Args::try_parse_from(std::iter::once("r2-d2").chain(args.iter().copied())).expect("valid")
    }

    #[test]
    fn backup_defaults_to_the_current_directory() {
        let Commands::Backup(options) = parse(&["backup"]).cmd else {
            panic!("expected backup");
        };

        assert_eq!(options.paths, vec!["."]);
        assert_eq!(options.excludes, Vec::<String>::new());
        assert!(!options.dry_run);
    }

    #[test]
    fn backup_accepts_paths_excludes_and_tags() {
        let args = parse(&[
            "backup",
            "src",
            "docs",
            "--exclude",
            "*.log",
            "-e",
            "node_modules",
            "--exclude-file",
            "excludes.txt",
            "--tag",
            "nightly",
            "--dry-run",
        ]);
        let Commands::Backup(options) = args.cmd else {
            panic!("expected backup");
        };

        assert_eq!(options.paths, vec!["src", "docs"]);
        assert_eq!(options.excludes, vec!["*.log", "node_modules"]);
        assert_eq!(options.exclude_files, vec!["excludes.txt"]);
        assert_eq!(options.tags, vec!["nightly"]);
        assert!(options.dry_run);
    }

    #[test]
    fn restore_defaults_to_latest_at_the_original_paths() {
        let Commands::Restore(options) = parse(&["restore"]).cmd else {
            panic!("expected restore");
        };
        assert_eq!(options.snapshot, "latest");
        assert_eq!(options.target, None);
        assert!(!options.yes && !options.delete && !options.dry_run);

        let Commands::Restore(options) =
            parse(&["restore", "abc123", "--target", "/tmp/x", "-y"]).cmd
        else {
            panic!("expected restore");
        };
        assert_eq!(options.snapshot, "abc123");
        assert_eq!(options.target.as_deref(), Some("/tmp/x"));
        assert!(options.yes);
    }

    #[test]
    fn snapshots_has_a_json_flag() {
        assert_eq!(
            parse(&["snapshots"]).cmd,
            Commands::Snapshots(SnapshotsOptions::default())
        );
        assert_eq!(
            parse(&["snapshots", "--json"]).cmd,
            Commands::Snapshots(SnapshotsOptions {
                json: true,
                ..Default::default()
            })
        );
    }

    #[test]
    fn snapshots_and_restore_take_filters() {
        let Commands::Snapshots(options) = parse(&[
            "snapshots",
            "--host",
            "laptop",
            "--host",
            "server",
            "--path",
            ".",
            "--tag",
            "a,b",
        ])
        .cmd
        else {
            panic!("expected snapshots");
        };
        assert_eq!(options.filter.hosts, vec!["laptop", "server"]);
        assert_eq!(options.filter.paths, vec!["."]);
        assert_eq!(options.filter.tags, vec!["a,b"]);

        let Commands::Restore(options) = parse(&[
            "restore",
            "latest:src/main.rs",
            "--host",
            "laptop",
            "--path",
            "/srv/app",
        ])
        .cmd
        else {
            panic!("expected restore");
        };
        assert_eq!(options.snapshot, "latest:src/main.rs");
        assert_eq!(options.filter.hosts, vec!["laptop"]);
        assert_eq!(options.filter.paths, vec!["/srv/app"]);

        let Commands::Restore(options) =
            parse(&["restore", "--include", "a.txt", "-i", "/etc/app"]).cmd
        else {
            panic!("expected restore");
        };
        assert_eq!(options.snapshot, "latest");
        assert_eq!(options.includes, vec!["a.txt", "/etc/app"]);
    }

    #[test]
    fn forget_takes_a_policy_filters_and_prune_options() {
        let Commands::Forget(options) = parse(&[
            "forget",
            "--keep-last",
            "7",
            "-d",
            "14",
            "--keep-weekly=-1",
            "--keep-within",
            "30d",
            "--keep-tag",
            "important",
            "--host",
            "laptop",
            "--path",
            "/srv",
            "--tag",
            "nightly",
            "--group-by",
            "host",
            "--prune",
            "--max-unused",
            "0%",
            "--dry-run",
        ])
        .cmd
        else {
            panic!("expected forget");
        };

        assert_eq!(options.keep_last, Some(7));
        assert_eq!(options.keep_daily, Some(14));
        assert_eq!(options.keep_weekly, Some(-1));
        assert_eq!(options.keep_within.as_deref(), Some("30d"));
        assert_eq!(options.keep_tags, vec!["important"]);
        assert_eq!(options.filter.hosts, vec!["laptop"]);
        assert_eq!(options.filter.paths, vec!["/srv"]);
        assert_eq!(options.filter.tags, vec!["nightly"]);
        assert_eq!(options.group_by.as_deref(), Some("host"));
        assert!(options.prune && options.dry_run && !options.yes);
        assert_eq!(options.prune_options.max_unused.as_deref(), Some("0%"));
        assert_eq!(options.snapshots, Vec::<String>::new());

        let Commands::Forget(options) = parse(&["forget", "abc123", "def456", "--yes"]).cmd else {
            panic!("expected forget");
        };
        assert_eq!(options.snapshots, vec!["abc123", "def456"]);
        assert!(options.yes);
        assert_eq!(options.keep_last, None);
    }

    #[test]
    fn prune_flags() {
        let Commands::Prune(options) = parse(&["prune"]).cmd else {
            panic!("expected prune");
        };
        assert!(!options.dry_run && !options.prune_options.instant_delete);

        let Commands::Prune(options) = parse(&[
            "prune",
            "--dry-run",
            "--instant-delete",
            "--max-repack",
            "1GB",
        ])
        .cmd
        else {
            panic!("expected prune");
        };
        assert!(options.dry_run && options.prune_options.instant_delete);
        assert_eq!(options.prune_options.max_repack.as_deref(), Some("1GB"));
    }

    #[test]
    fn wipe_parts_can_be_switched_off() {
        let wipe = |args: &[&str]| {
            let Commands::Wipe(options) = parse(args).cmd else {
                panic!("expected wipe");
            };
            options
        };

        let options = wipe(&["wipe"]);
        assert!(options.include_contents && options.include_bucket && !options.yes);
        assert_eq!(options.bucket, None);

        // the old spelling, as a flag, still means yes; the bucket name is not taken for a value
        let options = wipe(&[
            "wipe",
            "--include-bucket",
            "--include-contents",
            "my-bucket",
        ]);
        assert!(options.include_contents && options.include_bucket);
        assert_eq!(options.bucket.as_deref(), Some("my-bucket"));

        let options = wipe(&["wipe", "my-bucket", "--include-bucket=false", "-y"]);
        assert!(options.include_contents && !options.include_bucket && options.yes);

        let options = wipe(&["wipe", "--include-contents=false"]);
        assert!(!options.include_contents && options.include_bucket);
    }

    #[test]
    fn config_flag_works_before_and_after_the_subcommand() {
        assert_eq!(
            parse(&["--config", "a.r2", "snapshots"]).config.as_deref(),
            Some("a.r2")
        );
        assert_eq!(
            parse(&["snapshots", "--config", "b.r2"]).config.as_deref(),
            Some("b.r2")
        );
        assert_eq!(parse(&["snapshots"]).config, None);
    }

    #[test]
    fn init_flags() {
        let Commands::Init(options) = parse(&["init", "--no-interaction", "--bucket", "b"]).cmd
        else {
            panic!("expected init");
        };
        assert!(options.no_interaction);
        assert_eq!(options.bucket.as_deref(), Some("b"));

        assert!(Args::try_parse_from(["r2-d2", "init", "--yes", "--no"]).is_err());

        let Commands::Init(options) = parse(&["init", "--create-access-keys"]).cmd else {
            panic!("expected init");
        };
        assert!(options.create_access_keys && !options.no_interaction);
        assert!(Args::try_parse_from(["r2-d2", "init", "--create-access-keys", "--no"]).is_err());
    }
}
