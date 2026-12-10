//! Minimal logger: rustic reports skipped files and similar problems through the `log` crate,
//! without this those messages would silently disappear.

use log::{Level, LevelFilter, Log, Metadata, Record};

struct StderrLogger;

impl Log for StderrLogger {
    fn enabled(
        &self,
        metadata: &Metadata,
    ) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(
        &self,
        record: &Record,
    ) {
        if !self.enabled(record.metadata()) {
            return;
        }

        match record.level() {
            Level::Error => eprintln!("\rError: {}", record.args()),
            Level::Warn => eprintln!("\rWarning: {}", record.args()),
            _ => eprintln!("\r{}", record.args()),
        }
    }

    fn flush(&self) {}
}

/// Show warnings and errors by default, and informational messages as well when `verbose`.
pub fn init(verbose: bool) {
    // fails if a logger was installed before; in that case just keep it and only adjust the level
    let _ = log::set_logger(&StderrLogger);

    log::set_max_level(if verbose {
        LevelFilter::Info
    } else {
        LevelFilter::Warn
    });
}
