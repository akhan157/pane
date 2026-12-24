//! Sends log messages to logcat under the tag "Pane".

use std::ffi::{CString, c_char, c_int};
use std::fmt::Write;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(priority: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

struct Logcat;

impl<S: Subscriber> Layer<S> for Logcat {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let meta = event.metadata();
        let level = *meta.level();
        let ours = meta.target().starts_with("pane");
        if level > if ours { Level::INFO } else { Level::WARN } {
            return;
        }
        let mut line = Line(String::new());
        event.record(&mut line);
        let priority = match level {
            Level::ERROR => 6,
            Level::WARN => 5,
            _ => 4,
        };
        if let Ok(text) = CString::new(line.0) {
            unsafe { __android_log_write(priority, c"Pane".as_ptr(), text.as_ptr()) };
        }
    }
}

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let _ = match field.name() {
            "message" => write!(self.0, "{value:?} "),
            name => write!(self.0, "{name}={value:?} "),
        };
    }
}

pub fn init() {
    let _ = tracing::subscriber::set_global_default(tracing_subscriber::registry().with(Logcat));
}
