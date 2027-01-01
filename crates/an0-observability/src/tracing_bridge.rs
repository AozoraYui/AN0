use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

use crate::file_sink::{LogLevel, PluginFileLogger};

struct EventFormatter {
    message: String,
    fields: Vec<(String, String)>,
}

impl EventFormatter {
    fn new() -> Self {
        Self { message: String::new(), fields: Vec::new() }
    }

    fn finish(self, target: &str) -> String {
        let mut out = String::new();
        let is_structured_cn = self.message.starts_with('▶')
            || self.message.starts_with('•')
            || self.message.starts_with('✔')
            || self.message.starts_with('✖')
            || self.message.starts_with('⚠')
            || self.message.starts_with('⚙')
            || self.message.starts_with("网络请求")
            || self.message.starts_with("[AN0]");
        if !is_structured_cn && !target.is_empty() && target.starts_with("an0_") {
            let _ = write!(out, "[{target}] ");
        }
        if !self.message.is_empty() {
            out.push_str(&self.message);
        }
        for (k, v) in self.fields {
            if !out.is_empty() {
                out.push_str(" · ");
            }
            let _ = write!(out, "{k}={v}");
        }
        out
    }
}

impl Visit for EventFormatter {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields.push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields.push((field.name().to_string(), value.to_string()));
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.fields.push((field.name().to_string(), value.to_string()));
    }
}

/// Zero-dependency `tracing::Subscriber` routing all `tracing::{info,warn,error,debug}` events
/// directly into `PluginFileLogger` (with Beijing timestamps, task-local context, and full redaction).
pub struct PluginTracingSubscriber {
    logger: Arc<PluginFileLogger>,
    next_span_id: AtomicU64,
}

impl PluginTracingSubscriber {
    pub fn new(logger: Arc<PluginFileLogger>) -> Self {
        Self { logger, next_span_id: AtomicU64::new(1) }
    }
}

fn map_level(level: &Level) -> LogLevel {
    match *level {
        Level::ERROR => LogLevel::Error,
        Level::WARN => LogLevel::Warn,
        Level::INFO => LogLevel::Info,
        Level::DEBUG => LogLevel::Debug,
        Level::TRACE => LogLevel::Trace,
    }
}

impl Subscriber for PluginTracingSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        let target = metadata.target();
        if target.starts_with("an0_") {
            return true;
        }
        *metadata.level() <= Level::WARN
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        let id = self.next_span_id.fetch_add(1, Ordering::Relaxed);
        Id::from_u64(id.max(1))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        let mut visitor = EventFormatter::new();
        event.record(&mut visitor);
        let msg = visitor.finish(event.metadata().target());
        let _ = self.logger.log(map_level(event.metadata().level()), &msg);
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

pub fn install_plugin_tracing(logger: Arc<PluginFileLogger>) -> Result<(), tracing::subscriber::SetGlobalDefaultError> {
    tracing::subscriber::set_global_default(PluginTracingSubscriber::new(logger))
}
