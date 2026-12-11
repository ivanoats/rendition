//! Capture JSON events from all tasks and worker threads in this test binary.
use serde_json::Value;
use tempfile::NamedTempFile;

pub struct RequestLogs {
    file: NamedTempFile,
}

impl RequestLogs {
    pub fn capture() -> Self {
        let file = NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_current_span(false)
            .with_env_filter("rendition=debug,tower_http=debug")
            .with_writer(file.reopen().unwrap())
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        Self { file }
    }

    pub fn events(&self) -> Vec<Value> {
        std::fs::read_to_string(self.file.path())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}
