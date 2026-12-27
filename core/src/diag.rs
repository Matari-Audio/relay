//! Local rotating JSONL diagnostic log for RELAY sessions.
//!
//! Strictly called from non-realtime threads (`relay-link` and `relay-signal`),
//! never from the audio thread. Records signaling disconnects, ICE state
//! transitions, peer drops, packet loss, playout underruns, and periodic link
//! snapshots without passwords, host keys, or raw IP addresses.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// Rotate `relay.jsonl` to `relay.1.jsonl` once it reaches 2 MiB (4 MiB max).
const MAX_BYTES: u64 = 2 * 1024 * 1024;
const ENV_LOG_PATH: &str = "RELAY_LOG_PATH";

static WRITE_LOCK: Mutex<()> = Mutex::new(());
static NEXT_INST: AtomicU64 = AtomicU64::new(1);

/// Allocate a unique per-process session ID for correlating log lines across
/// multiple plugin instances inside the same DAW process.
pub(crate) fn next_instance() -> u64 {
    NEXT_INST.fetch_add(1, Relaxed)
}

/// Resolve the active local JSONL log path, or `None` when disabled.
///
/// Respects `RELAY_LOG_PATH` (`"off"`, `"none"`, `"0"`, or empty disables).
/// In unit tests (`#[cfg(test)]`), disk logging is off unless `RELAY_LOG_PATH`
/// is explicitly set so tests never pollute the user's log directory.
pub fn log_path() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(ENV_LOG_PATH) {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("none")
            || trimmed == "0"
        {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    if cfg!(test) {
        return None;
    }
    default_log_path()
}

fn default_log_path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        return Some(
            PathBuf::from(home)
                .join("Library")
                .join("Logs")
                .join("Matari")
                .join("RELAY")
                .join("relay.jsonl"),
        );
    }
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("LOCALAPPDATA")?;
        return Some(
            PathBuf::from(base)
                .join("Matari")
                .join("RELAY")
                .join("relay.jsonl"),
        );
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            return Some(
                PathBuf::from(xdg)
                    .join("matari")
                    .join("relay")
                    .join("relay.jsonl"),
            );
        }
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("matari")
                .join("relay")
                .join("relay.jsonl"),
        )
    }
}

fn rotated_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("relay");
    let ext = path.extension().and_then(|e| e.to_str());
    let name = match ext {
        Some(e) if !e.is_empty() => format!("{stem}.1.{e}"),
        _ => format!("{stem}.1"),
    };
    path.with_file_name(name)
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Append one JSONL diagnostic event if local logging is enabled.
///
/// Errors are ignored so logging can never disrupt audio or networking.
pub(crate) fn log(inst: u64, ev: &str, payload: Value) {
    let Some(path) = log_path() else {
        return;
    };
    write_line(&path, inst, ev, payload, MAX_BYTES);
}

fn write_line(path: &Path, inst: u64, ev: &str, payload: Value, max_bytes: u64) {
    let mut map = Map::new();
    map.insert("ts".into(), Value::from(epoch_ms()));
    map.insert("pid".into(), Value::from(std::process::id()));
    map.insert("inst".into(), Value::from(inst));
    map.insert("ev".into(), Value::from(ev));
    if let Value::Object(extra) = payload {
        for (k, v) in extra {
            if matches!(k.as_str(), "ts" | "pid" | "inst" | "ev" | "t") {
                continue;
            }
            map.insert(k, v);
        }
    }
    let Ok(mut line) = serde_json::to_string(&Value::Object(map)) else {
        return;
    };
    line.push('\n');

    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len().saturating_add(line.len() as u64) > max_bytes
    {
        let _ = fs::rename(path, rotated_path(path));
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn write_line_formats_jsonl_and_rotates_at_limit() {
        let dir = std::env::temp_dir().join(format!(
            "relay-diag-test-{}-{}",
            std::process::id(),
            next_instance()
        ));
        let path = dir.join("relay.jsonl");
        let inst = next_instance();

        write_line(
            &path,
            inst,
            "signal_down",
            json!({"reason": "pong_timeout", "ev": "spoof"}),
            180,
        );
        let first = fs::read_to_string(&path).unwrap();
        let parsed: Value = serde_json::from_str(first.trim()).unwrap();
        assert_eq!(parsed["ev"], "signal_down");
        assert_eq!(parsed["inst"], inst);
        assert_eq!(parsed["reason"], "pong_timeout");
        assert!(parsed["ts"].as_u64().unwrap() > 0);

        // Second write exceeds 180-byte test limit and rotates previous file to relay.1.jsonl.
        write_line(
            &path,
            inst,
            "peer_drop",
            json!({"reason": "reconnect_timeout", "id": "42"}),
            180,
        );
        let backup = rotated_path(&path);
        assert!(backup.exists(), "rotated backup must be created");
        let backup_text = fs::read_to_string(&backup).unwrap();
        let current_text = fs::read_to_string(&path).unwrap();
        assert!(backup_text.contains("\"signal_down\""));
        assert!(current_text.contains("\"peer_drop\""));

        let _ = fs::remove_dir_all(&dir);
    }
}
