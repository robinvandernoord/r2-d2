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

    #[clap(long, help = "Show what would be backed up without uploading anything")]
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
#[clap(about = "Restore a snapshot, by default to the original paths")]
pub struct RestoreOptions {
    #[arg(
        help = "Snapshot to restore: (the start of) a snapshot ID, or 'latest'",
        default_value = "latest"
    )]
    pub snapshot: String,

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
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Parser)]
pub struct WipeOptions {
    #[clap(short, long, help = "Don't ask for confirmation")]
    pub yes: bool,
    pub bucket: Option<String>,

    #[clap(
        long,
        help = "Also remove bucket contents (bucket must be empty before removing)",
        default_value = "true"
    )]
    pub include_contents: bool,

    #[clap(long, help = "Also remove bucket itself", default_value = "true")]
    pub include_bucket: bool,
}

macro_rules! register_cli {
    ($name:ident { $($variant:ident($opts:ty)),* $(,)? }) => {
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
            Commands::Snapshots(SnapshotsOptions { json: false })
        );
        assert_eq!(
            parse(&["snapshots", "--json"]).cmd,
            Commands::Snapshots(SnapshotsOptions { json: true })
        );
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
    }
}
