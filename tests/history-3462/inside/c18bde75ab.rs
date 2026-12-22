//! Fix 18bde75ab (#625): a log line from a library names the library, not the bridge it came through.

use std::io::Write;
use std::sync::{Arc, Mutex};

use tracing_log::log::{Level, Record};

use super::*;

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("the output").write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_bridged_line_names_its_own_target() {
    for target in ["sqlx::query", "hyper::client", "rustls", "two_bot::jobs"] {
        let output = Output::default();
        let writer = output.clone();
        let json = subscriber(LogFormat::Json, filter(None, None), move || writer.clone());
        tracing::subscriber::with_default(json, || {
            let mut record = Record::builder();
            record
                .target(target)
                .level(Level::Error)
                .module_path(Some(target))
                .line(Some(7));
            tracing_log::format_trace(&record.args(format_args!("example")).build())
                .expect("a bridged line");
        });
        let bytes = output.0.lock().expect("the output").clone();
        let line: Value = serde_json::from_slice(&bytes).expect("one JSON line");
        assert_eq!(line["target"], target);
        let fields = line.as_object().expect("a JSON object");
        assert!(
            fields.keys().all(|key| !key.starts_with("log.")),
            "{fields:?}"
        );
    }
}
