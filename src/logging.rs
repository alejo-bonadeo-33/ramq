//! A small `tracing` subscriber that writes one line per event to stderr,
//! where systemd's journal picks it up. Spans are not used.

use std::fmt::{self, Write as _};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Metadata, Subscriber, span};

struct Stderr {
    max: Level,
    /// Under systemd, prefix each line with its syslog priority.
    journal: bool,
}

/// Call once at daemon start. `RAMQ_LOG=debug` shows more.
pub fn init() {
    let max = match std::env::var("RAMQ_LOG").as_deref() {
        Ok("trace") => Level::TRACE,
        Ok("debug") => Level::DEBUG,
        Ok("warn") => Level::WARN,
        _ => Level::INFO,
    };
    let journal = std::env::var_os("JOURNAL_STREAM").is_some();
    let _ = tracing::subscriber::set_global_default(Stderr { max, journal });
}

impl Subscriber for Stderr {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.max
    }

    fn event(&self, event: &Event<'_>) {
        let level = *event.metadata().level();
        let mut line = String::new();
        if self.journal {
            let priority = match level {
                Level::ERROR => 3,
                Level::WARN => 4,
                Level::INFO => 6,
                _ => 7,
            };
            let _ = write!(line, "<{priority}>");
        } else {
            let _ = write!(line, "{level:>5} ");
        }
        event.record(&mut Line(&mut line));
        eprintln!("{line}");
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

struct Line<'a>(&'a mut String);

impl Visit for Line<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.0, "{value:?}"),
            name => write!(self.0, " {name}={value:?}"),
        };
    }
}
