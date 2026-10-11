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

    // helper commands
    Auth(AuthOptions),
    Init(InitOptions),
    Overview(OverviewOptions),
    Upload(UploadOptions),
    Wipe(WipeOptions)
});
