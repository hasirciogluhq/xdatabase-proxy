//! JSON logs, one flat object per line:
//! `{"time":…,"level":…,"msg":…,<connection fields>,<event fields>}`.

use std::fmt::Debug;
use std::io::Write;

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Subscriber};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::{FormatTime, SystemTime};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

/// Logs of this crate at INFO (or DEBUG), and only warnings of the libraries.
pub fn subscriber<W>(debug: bool, writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    use tracing::level_filters::LevelFilter;
    let own = if debug { LevelFilter::DEBUG } else { LevelFilter::INFO };
    let filter = Targets::new().with_default(LevelFilter::WARN).with_target(env!("CARGO_CRATE_NAME"), own);
    tracing_subscriber::registry().with(Json(writer).with_filter(filter))
}

struct Json<W>(W);

#[derive(Default)]
struct Fields(Map<String, Value>);

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.0.insert(field.name().into(), format!("{value:?}").into());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().into(), value.into());
    }
}

impl<S, W> Layer<S> for Json<W>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'a> MakeWriter<'a> + 'static,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        attrs.record(&mut fields);
        if let Some(span) = ctx.span(id) {
            span.extensions_mut().insert(fields);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(fields) = span.extensions_mut().get_mut::<Fields>()
        {
            values.record(fields);
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let mut own = Fields::default();
        event.record(&mut own);

        let mut time = String::new();
        let _ = SystemTime.format_time(&mut Writer::new(&mut time));
        let mut line = Map::new();
        line.insert("time".into(), time.into());
        line.insert("level".into(), event.metadata().level().as_str().into());
        line.insert("msg".into(), own.0.shift_remove("message").unwrap_or_default());
        for span in ctx.event_scope(event).into_iter().flat_map(|scope| scope.from_root()) {
            if let Some(fields) = span.extensions().get::<Fields>() {
                line.extend(fields.0.clone());
            }
        }
        line.extend(own.0);

        let mut text = Value::Object(line).to_string();
        text.push('\n');
        let _ = self.0.make_writer().write_all(text.as_bytes());
    }
}

/// Collects log lines in memory, for tests.
#[cfg(test)]
pub mod capture {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    pub struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Buffer {
        pub fn lines(&self) -> Vec<Value> {
            let text = String::from_utf8(self.0.lock().unwrap().clone()).unwrap();
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        }
    }

    impl Write for Buffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `f` and returns what it logged.
    pub fn logs(debug: bool, f: impl FnOnce()) -> Vec<Value> {
        let buffer = Buffer::default();
        let writer = buffer.clone();
        tracing::subscriber::with_default(subscriber(debug, move || writer.clone()), f);
        buffer.lines()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tracing::{debug, info, warn};

    use super::capture::logs;
    use crate::route::{Key, Strategy};
    use crate::stream::{connection_span, record_route};

    #[test]
    fn lines_are_flat_json_with_connection_fields() {
        let lines = logs(false, || {
            let span = connection_span("10.0.0.7:51234".parse().unwrap());
            record_route(&span, &Key { deployment: "or\"ders".into(), pooled: false }, Strategy::Username);
            span.in_scope(|| warn!(error = %"line\nbreak", delay = 5u64, "resolve failed"));
        });
        assert_eq!(lines.len(), 1);
        let mut line = lines[0].clone();
        let time = line.as_object_mut().unwrap().remove("time").unwrap();
        assert!(time.as_str().unwrap().ends_with('Z'));
        assert_eq!(
            line,
            json!({
                "level": "WARN", "msg": "resolve failed", "remote": "10.0.0.7:51234", "deployment": "or\"ders",
                "pooled": false, "via": "username", "error": "line\nbreak", "delay": 5
            })
        );
    }

    #[test]
    fn debug_is_opt_in() {
        let log = || {
            debug!("detail");
            info!("event");
        };
        assert_eq!(logs(false, log).len(), 1);
        assert_eq!(logs(true, log).len(), 2);
    }
}
