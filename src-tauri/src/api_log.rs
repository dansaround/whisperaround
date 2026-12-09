//! Local OpenAI diagnostics (`api_errors.json` in the app data directory).

use std::error::Error;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

const MAX_ENTRIES: usize = 200;
static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static PATH: OnceLock<PathBuf> = OnceLock::new();
static LOCK: Mutex<()> = Mutex::new(());

/// One HTTP client for every OpenAI call, so its pooled connection (and TLS
/// session) is reused instead of opening a new one per dictation.
pub fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(reqwest::Client::new)
}

/// An OpenAI failure and the diagnostic detail shown in Models and exports.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiError {
    /// Unix time in ms.
    pub ts: u64,
    /// Transcription, cleanup, realtime, or the connection check.
    pub endpoint: String,
    /// Model sent with the request, or `models` for the connection check.
    pub model: String,
    /// Error category, including the connection check's classifications.
    pub kind: String,
    /// HTTP status, when available.
    pub status: Option<u16>,
    /// Full error chain or response body, capped at 2000 characters.
    pub detail: String,
}

/// Set the log's path during application setup.
pub fn init(app: &AppHandle) {
    match app.path().app_data_dir() {
        Ok(dir) => {
            let _ = PATH.set(dir.join("api_errors.json"));
        }
        Err(e) => report(e),
    }
}

fn report(e: impl std::fmt::Display) {
    eprintln!("[whisperaround] api log: {e}");
}

fn path() -> Result<&'static Path, String> {
    PATH.get().map(PathBuf::as_path).ok_or_else(|| "app data path unavailable".into())
}

fn load(path: &Path) -> Result<Vec<ApiError>, Box<dyn Error>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn push_capped(list: &mut Vec<ApiError>, entry: ApiError) {
    list.push(entry);
    let excess = list.len().saturating_sub(MAX_ENTRIES);
    list.drain(..excess);
}

/// Append an already redacted diagnostic. Disk failures never interrupt dictation.
pub fn record(endpoint: &str, model: &str, kind: &str, status: Option<u16>, detail: &str) {
    let result = (|| -> Result<(), Box<dyn Error>> {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = path()?;
        let mut errors = load(path)?;
        push_capped(&mut errors, ApiError {
            ts: crate::history::now_ms(),
            endpoint: endpoint.into(),
            model: model.into(),
            kind: kind.into(),
            status,
            detail: detail.chars().take(2000).collect(),
        });
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let bytes = serde_json::to_vec(&errors)?;
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = fs::write(&tmp, bytes).and_then(|_| fs::rename(&tmp, path)) {
            let _ = fs::remove_file(tmp);
            return Err(e.into());
        }
        Ok(())
    })();
    if let Err(e) = result {
        report(e);
    }
}

/// Read entries in the order they were recorded, with the newest last.
pub fn list() -> Vec<ApiError> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match path().map_err(Into::into).and_then(load) {
        Ok(errors) => errors,
        Err(e) => {
            report(e);
            Vec::new()
        }
    }
}

/// Delete the stored entries. A missing log is already clear.
pub fn clear() -> Result<(), String> {
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    match fs::remove_file(path()?) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Format an error and its sources, skipping text already present in the chain.
pub fn chain(e: &(dyn Error + 'static)) -> String {
    let mut detail = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !detail.contains(&text) {
            detail.push_str(": ");
            detail.push_str(&text);
        }
        source = cause.source();
    }
    detail
}

/// Remove sensitive values a server might echo, including JSON-escaped copies.
pub(crate) fn redact(mut detail: String, values: &[&str]) -> String {
    for value in values.iter().copied().filter(|v| !v.trim().is_empty()) {
        if let Ok(escaped) = serde_json::to_string(value) {
            detail = detail.replace(&escaped[1..escaped.len() - 1], "[redacted]");
        }
        detail = detail.replace(value, "[redacted]");
    }
    detail
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Failure(&'static str, Option<&'static Failure>);

    impl std::fmt::Display for Failure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl Error for Failure {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.1.map(|e| e as &dyn Error)
        }
    }

    #[test]
    fn chain_includes_sources_without_repeating_them() {
        static ROOT: Failure = Failure("host not found", None);
        static DNS: Failure = Failure("dns error", Some(&ROOT));
        let error = Failure("error sending request: dns error", Some(&DNS));
        assert_eq!(chain(&error), "error sending request: dns error: host not found");
    }

    #[test]
    fn log_keeps_only_the_newest_entries() {
        let mut list = Vec::new();
        for ts in 0..=MAX_ENTRIES as u64 {
            push_capped(&mut list, ApiError {
                ts,
                endpoint: "check".into(),
                model: "models".into(),
                kind: "network".into(),
                status: None,
                detail: "dns error".into(),
            });
        }
        assert_eq!(list.len(), MAX_ENTRIES);
        assert!(list.iter().map(|entry| entry.ts).eq(1..=MAX_ENTRIES as u64));
    }
}
