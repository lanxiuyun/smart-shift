use crate::platform::windows::WatcherEvent;
use serde_json::Value;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{OffsetDateTime, UtcOffset};

const DATE_FORMAT: &[time::format_description::FormatItem<'static>] =
    format_description!("[year]-[month]-[day]");

pub struct EventLogger {
    log_dir: PathBuf,
}

impl EventLogger {
    pub fn new(log_dir: PathBuf) -> Self {
        Self { log_dir }
    }

    pub fn default_log_dir() -> Result<PathBuf, String> {
        let base_dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| "LOCALAPPDATA is not available".to_string())?;
        Ok(base_dir.join("smart-shift").join("logs"))
    }

    pub fn current_log_path(&self) -> Result<PathBuf, String> {
        let now = local_now();
        let file_name = now
            .format(DATE_FORMAT)
            .map_err(|e| format!("failed to format log date: {e}"))?;
        Ok(self.log_dir.join(format!("{file_name}.log")))
    }

    pub fn append_event(&self, event: &WatcherEvent) -> Result<PathBuf, String> {
        let payload = serde_json::json!({
            "timestamp": self.timestamp()?,
            "kind": "event",
            "event": watcher_event_value(event),
        });
        self.append_payload(&payload)
    }

    /// Append a per-poll watcher trace record (debug mode only). Trace records
    /// carry the previous/current snapshots and the transition decision, so a
    /// poll that was ignored is still explainable afterwards. They are written
    /// only when something changed or the transition was not a plain Ignore,
    /// which keeps the daily file readable.
    pub fn append_trace(&self, trace: &Value) -> Result<PathBuf, String> {
        let payload = serde_json::json!({
            "timestamp": self.timestamp()?,
            "kind": "trace",
            "trace": trace,
        });
        self.append_payload(&payload)
    }

    /// Append a debug line coming from the VS Code extension. These used to be
    /// shown in the UI; keeping them in the log file means extension problems
    /// are still diagnosable from the file users send.
    pub fn append_extension_event(&self, message: &str) -> Result<PathBuf, String> {
        let payload = serde_json::json!({
            "timestamp": self.timestamp()?,
            "kind": "extension",
            "message": message,
        });
        self.append_payload(&payload)
    }

    fn timestamp(&self) -> Result<String, String> {
        local_now()
            .format(&Rfc3339)
            .map_err(|e| format!("failed to format log timestamp: {e}"))
    }

    fn append_payload(&self, payload: &Value) -> Result<PathBuf, String> {
        let path = self.current_log_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create log directory {}: {e}", parent.display()))?;
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open log file {}: {e}", path.display()))?;
        writeln!(file, "{payload}")
            .map_err(|e| format!("failed to write log file {}: {e}", path.display()))?;

        Ok(path)
    }

    pub fn read_recent_lines(&self, limit: usize) -> Result<Vec<String>, String> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let path = self.current_log_path()?;
        if !path.exists() {
            return Ok(Vec::new());
        }

        let file = OpenOptions::new()
            .read(true)
            .open(&path)
            .map_err(|e| format!("failed to open log file {}: {e}", path.display()))?;
        let mut lines = BufReader::new(file)
            .lines()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("failed to read log file {}: {e}", path.display()))?;
        if lines.len() > limit {
            lines = lines.split_off(lines.len() - limit);
        }
        Ok(lines)
    }

    pub fn append_error(&self, message: &str) -> Result<(), String> {
        let path = self.log_dir.join("error.log");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create log directory {}: {e}", parent.display()))?;
        }
        let timestamp = local_now()
            .format(&Rfc3339)
            .map_err(|e| format!("failed to format log timestamp: {e}"))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| format!("failed to open error log {}: {e}", path.display()))?;
        writeln!(file, "{} {}", timestamp, message)
            .map_err(|e| format!("failed to write error log: {e}"))?;
        Ok(())
    }

    pub fn cleanup_old_logs(&self, retain_days: u64) -> Result<usize, String> {
        let cutoff = SystemTime::now() - Duration::from_secs(retain_days * 86400);
        let mut removed = 0usize;
        if let Ok(entries) = fs::read_dir(&self.log_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|s| s.to_str()) != Some("log") {
                    continue;
                }
                if let Ok(meta) = entry.metadata() {
                    if let Ok(modified) = meta.modified() {
                        if modified < cutoff {
                            let _ = fs::remove_file(&path);
                            removed += 1;
                        }
                    }
                }
            }
        }
        Ok(removed)
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }
}

fn watcher_event_value(event: &WatcherEvent) -> Value {
    serde_json::json!({
        "line_text": event.line_text,
        "source": event.source,
        "current_mode": event.current_mode,
        "target_mode": event.target_mode,
        "switched": event.switched,
        "preserved": event.preserved,
        "reason": event.reason,
        "error": event.error,
        "window_title": event.window_title,
        "process_name": event.process_name,
        "focus_class": event.focus_class,
        "ime_error": event.ime_error,
        "caret": event.caret,
        "doc_len": event.doc_len,
        "selection_start": event.selection_start,
        "selection_end": event.selection_end,
        "line_number": event.line_number,
        "cursor_utf16": event.cursor_utf16,
        "cursor_chars": event.cursor_chars,
    })
}

fn local_now() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    match UtcOffset::current_local_offset() {
        Ok(offset) => now.to_offset(offset),
        Err(_) => now,
    }
}

#[cfg(test)]
mod tests {
    use super::EventLogger;
    use crate::platform::windows::WatcherEvent;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir() -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("smart-shift-logger-test-{suffix}"))
    }

    fn test_event(line_text: &str) -> WatcherEvent {
        WatcherEvent {
            line_text: line_text.to_string(),
            source: "win32_edit".to_string(),
            current_mode: Some("english".to_string()),
            target_mode: Some("chinese".to_string()),
            switched: true,
            preserved: false,
            reason: "neighbor_cjk".to_string(),
            error: None,
            window_title: None,
            process_name: None,
            focus_class: None,
            ime_error: None,
            caret: None,
            doc_len: None,
            selection_start: None,
            selection_end: None,
            line_number: None,
            cursor_utf16: None,
            cursor_chars: None,
        }
    }

    fn remove_dir_if_exists(path: &Path) {
        if path.exists() {
            fs::remove_dir_all(path).expect("failed to clean temporary log directory");
        }
    }

    #[test]
    fn appends_json_log_lines() {
        let temp_dir = unique_temp_dir();
        remove_dir_if_exists(&temp_dir);

        let logger = EventLogger::new(temp_dir.clone());
        let path = logger
            .append_event(&test_event("hello"))
            .expect("append event");
        let content = fs::read_to_string(&path).expect("read log file");

        assert!(content.contains("\"line_text\":\"hello\""));
        assert!(content.contains("\"reason\":\"neighbor_cjk\""));

        remove_dir_if_exists(&temp_dir);
    }

    #[test]
    fn appends_trace_records_with_kind() {
        let temp_dir = unique_temp_dir();
        remove_dir_if_exists(&temp_dir);

        let logger = EventLogger::new(temp_dir.clone());
        let path = logger
            .append_trace(&serde_json::json!({ "transition": "Ignore", "line": "中中" }))
            .expect("append trace");
        let content = fs::read_to_string(&path).expect("read log file");
        let value: serde_json::Value = serde_json::from_str(content.trim()).expect("parse trace");

        assert_eq!(value["kind"], "trace");
        assert!(value["timestamp"].is_string());
        assert_eq!(value["trace"]["transition"], "Ignore");

        logger
            .append_event(&test_event("hello"))
            .expect("append event");
        let content = fs::read_to_string(&path).expect("read log file");
        let last: serde_json::Value =
            serde_json::from_str(content.lines().last().expect("last line")).expect("parse event");
        assert_eq!(last["kind"], "event");

        remove_dir_if_exists(&temp_dir);
    }

    #[test]
    fn reads_only_requested_tail_lines() {
        let temp_dir = unique_temp_dir();
        remove_dir_if_exists(&temp_dir);

        let logger = EventLogger::new(temp_dir.clone());
        logger
            .append_event(&test_event("first"))
            .expect("append first line");
        logger
            .append_event(&test_event("second"))
            .expect("append second line");
        logger
            .append_event(&test_event("third"))
            .expect("append third line");

        let lines = logger.read_recent_lines(2).expect("read recent lines");

        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"line_text\":\"second\""));
        assert!(lines[1].contains("\"line_text\":\"third\""));

        remove_dir_if_exists(&temp_dir);
    }
}
