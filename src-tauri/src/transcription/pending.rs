// TTP - Talk To Paste
// The transcript's safety copy, from Whisper's answer to the finish line.
//
// On 2026-12-07 a 287-second dictation (`0009-9b68`) came back from Whisper
// as 3,148 characters, and the process died about six seconds later, during
// the polish call, with no panic and no crash report. Those characters had
// lived only in the dead process's memory; they survived in the trace only
// because diagnostics was on. Whisper is the slow, paid step that cannot be
// repeated without the audio: once it has answered, the words must outlive
// the process.
//
// So the pipeline writes `pending/<trace-id>.json` under the app data dir as
// soon as Whisper has answered, rewrites it once the text to paste is known,
// and deletes it when the dictation finishes or is dropped on purpose. A file
// still there at the next launch belongs to a dictation that never finished.
//
// The file holds dictated text in clear, the same exposure as `history.json`.
// With history off it lives only as long as the dictation does.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// Suffix of the temp file a write goes through before its rename.
const TMP_SUFFIX: &str = ".tmp";

/// One dictation's words, as written to `pending/<trace-id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingDictation {
    pub trace_id: String,
    /// Unix milliseconds when Whisper answered.
    pub created_ms: i64,
    /// What Whisper returned, before the filters, cleanup and polish.
    pub raw_text: String,
    /// The text the dictation was about to paste (polish and dictionary
    /// applied), once it is known.
    #[serde(default)]
    pub final_text: Option<String>,
    /// Bundle id of the frontmost app when Whisper answered, if known.
    #[serde(default)]
    pub app: Option<String>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `app_data_dir/pending/`, beside `audio_backups/`.
pub fn pending_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|p| p.join("pending"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))
}

/// `<trace-id>.json`. A trace id is digits, hex and a hyphen; anything else is
/// replaced, so a name can never point outside the directory.
fn file_name(trace_id: &str) -> String {
    let safe: String = trace_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    format!("{}.json", safe)
}

/// Which step of [`write_atomic`] failed, for the `degraded` line.
#[derive(Debug)]
pub struct WriteError {
    pub step: &'static str,
    pub error: String,
}

/// Write `record` to `dir/<trace-id>.json`: temp file, fsync, rename.
///
/// The sequence of `settings::store::write_settings_atomic`, for the same
/// reason: the next launch reads the previous complete file or the new
/// complete one, never half of either. The temp file is removed on every
/// failure after it was created.
pub fn write_atomic(dir: &Path, record: &PendingDictation) -> Result<PathBuf, WriteError> {
    let fail = |step: &'static str, e: &dyn std::fmt::Display| WriteError {
        step,
        error: e.to_string(),
    };
    std::fs::create_dir_all(dir).map_err(|e| fail("dir", &e))?;
    let json = serde_json::to_vec(record).map_err(|e| fail("serialize", &e))?;
    let name = file_name(&record.trace_id);
    let path = dir.join(&name);
    let tmp = dir.join(format!("{}{}", name, TMP_SUFFIX));
    {
        let mut f = create_private(&tmp).map_err(|e| fail("create", &e))?;
        if let Err(e) = f.write_all(&json) {
            let _ = std::fs::remove_file(&tmp);
            return Err(fail("write", &e));
        }
        // Not decoration: without it the rename can install a file whose
        // bytes are not on disk yet.
        if let Err(e) = f.sync_all() {
            let _ = std::fs::remove_file(&tmp);
            return Err(fail("fsync", &e));
        }
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(fail("rename", &e));
    }
    Ok(path)
}

/// Owner read and write only on Unix: the file holds dictated text.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Delete `dir/<trace-id>.json`. `Ok(false)` when there was none.
pub fn remove(dir: &Path, trace_id: &str) -> std::io::Result<bool> {
    match std::fs::remove_file(dir.join(file_name(trace_id))) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

// ── One dictation's file ────────────────────────────────────────────────

/// One dictation's pending file, from Whisper's answer to the finish line.
///
/// The writes run on the blocking pool, not on the dictation's path: on macOS
/// `sync_all` is `F_FULLFSYNC`, about 4 ms on an idle disk and unbounded under
/// load, and it would sit between Whisper's answer and the paste.
///
/// Off the path, writes can run late and out of order, so every write and the
/// close take one lock. A write that finds the file closed does nothing, and a
/// write whose version is already on disk does nothing. The close always wins
/// and the newest text always wins.
#[derive(Clone)]
pub struct PendingFile {
    dir: PathBuf,
    slot: Arc<Mutex<Slot>>,
}

struct Slot {
    record: PendingDictation,
    /// Version of `record`, bumped on every change.
    version: u64,
    /// Version on disk; 0 while nothing was written.
    written: u64,
    closed: bool,
}

/// What [`PendingFile::write_version`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum WriteOutcome {
    Written,
    /// This version or a newer one is already on disk.
    Superseded,
    /// The dictation is over; nothing may be written any more.
    Closed,
}

impl PendingFile {
    /// Track `record` in `dir` as version 1. Writes nothing yet.
    pub fn new(dir: PathBuf, record: PendingDictation) -> Self {
        Self {
            dir,
            slot: Arc::new(Mutex::new(Slot {
                record,
                version: 1,
                written: 0,
                closed: false,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Slot> {
        // A poisoned slot is still a usable slot. Release builds abort on
        // panic, so this is only reachable under `cargo test`.
        self.slot.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Record the text the dictation is about to paste; returns the version
    /// to write.
    pub fn set_final_text(&self, text: &str) -> u64 {
        let mut s = self.lock();
        s.record.final_text = Some(text.to_string());
        s.version += 1;
        s.version
    }

    /// Put the current record on disk, unless the file was closed or
    /// `version` is already there. Holds the lock across the write, so a
    /// close waits for a write in flight instead of racing it.
    pub fn write_version(&self, version: u64) -> Result<WriteOutcome, WriteError> {
        let mut s = self.lock();
        if s.closed {
            return Ok(WriteOutcome::Closed);
        }
        if version <= s.written {
            return Ok(WriteOutcome::Superseded);
        }
        write_atomic(&self.dir, &s.record)?;
        s.written = s.version;
        Ok(WriteOutcome::Written)
    }

    /// Close the file for good and delete it; a write still queued will do
    /// nothing. `Ok(false)` when nothing was on disk.
    pub fn close(&self) -> std::io::Result<bool> {
        let mut s = self.lock();
        s.closed = true;
        remove(&self.dir, &s.record.trace_id)
    }

    // ── Pipeline glue ───────────────────────────────────────────────────

    /// Whisper has answered with `raw_text`: start the file and queue its
    /// first write. `None` (traced) when the app data dir is unavailable.
    pub fn begin(app: &AppHandle, trace: &crate::trace::Trace, raw_text: &str) -> Option<Self> {
        let dir = match pending_dir(app) {
            Ok(d) => d,
            Err(e) => {
                trace.degraded("pending.write", serde_json::json!({ "step": "dir", "error": e }));
                return None;
            }
        };
        let pending = Self::new(
            dir,
            PendingDictation {
                trace_id: trace.id().to_string(),
                created_ms: now_ms(),
                raw_text: raw_text.to_string(),
                final_text: None,
                app: crate::paste::frontmost_bundle_id(),
            },
        );
        pending.spawn_write(trace, 1);
        Some(pending)
    }

    /// The text to paste is known: queue a rewrite carrying it.
    pub fn final_text_known(&self, trace: &crate::trace::Trace, text: &str) {
        let version = self.set_final_text(text);
        self.spawn_write(trace, version);
    }

    fn spawn_write(&self, trace: &crate::trace::Trace, version: u64) {
        let pending = self.clone();
        let trace = trace.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(e) = pending.write_version(version) {
                // The dictation carries on; only its safety net is gone.
                trace.degraded(
                    "pending.write",
                    serde_json::json!({ "step": e.step, "error": e.error }),
                );
            }
        });
    }

    /// The dictation is over, finished or dropped on purpose: delete the file.
    pub fn finish(&self, trace: &crate::trace::Trace) {
        if let Err(e) = self.close() {
            // The next launch will recover a dictation that did finish: a
            // duplicate in history, or on the clipboard.
            trace.degraded("pending.delete", serde_json::json!({ "error": e.to_string() }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty directory under the system temp dir, unique to `name`.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ttp_pending_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(trace_id: &str, created_ms: i64, raw: &str) -> PendingDictation {
        PendingDictation {
            trace_id: trace_id.to_string(),
            created_ms,
            raw_text: raw.to_string(),
            final_text: None,
            app: Some("com.example.editor".to_string()),
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn a_finished_dictation_deletes_its_file() {
        let dir = test_dir("finish");
        let pending = PendingFile::new(dir.clone(), record("0001-aaaa", now_ms(), "texte"));
        assert_eq!(pending.write_version(1).unwrap(), WriteOutcome::Written);
        assert_eq!(names(&dir), vec!["0001-aaaa.json"]);
        assert!(pending.close().unwrap());
        assert!(names(&dir).is_empty());
        assert!(!pending.close().unwrap(), "closing twice is harmless");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_write_that_runs_after_the_abort_writes_nothing() {
        // The race the lock exists for: the filters drop the dictation
        // microseconds after Whisper, before the blocking pool has run the
        // first write.
        let dir = test_dir("late_write");
        let pending = PendingFile::new(dir.clone(), record("0001-aaaa", now_ms(), "texte"));
        assert!(!pending.close().unwrap(), "nothing was on disk yet");
        assert_eq!(pending.write_version(1).unwrap(), WriteOutcome::Closed);
        let v = pending.set_final_text("Texte.");
        assert_eq!(pending.write_version(v).unwrap(), WriteOutcome::Closed);
        assert!(names(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_older_write_never_replaces_a_newer_one() {
        let dir = test_dir("order");
        let pending = PendingFile::new(dir.clone(), record("0001-aaaa", now_ms(), "raw"));
        let v2 = pending.set_final_text("Final.");
        assert_eq!(pending.write_version(v2).unwrap(), WriteOutcome::Written);
        assert_eq!(pending.write_version(1).unwrap(), WriteOutcome::Superseded);
        let on_disk: PendingDictation =
            serde_json::from_str(&std::fs::read_to_string(dir.join("0001-aaaa.json")).unwrap()).unwrap();
        assert_eq!(on_disk.final_text.as_deref(), Some("Final."));
        assert_eq!(on_disk.app.as_deref(), Some("com.example.editor"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_atomic_write_leaves_no_temp_file() {
        let dir = test_dir("atomic");
        let r = record("0001-aaaa", now_ms(), "texte");
        write_atomic(&dir, &r).unwrap();
        let mut again = r.clone();
        again.final_text = Some("Texte.".into());
        write_atomic(&dir, &again).unwrap();
        assert_eq!(names(&dir), vec!["0001-aaaa.json"], "only the final file, no .tmp");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_trace_id_cannot_name_a_file_outside_the_directory() {
        assert_eq!(file_name("../../etc/x"), "______etc_x.json");
        assert_eq!(file_name("0009-9b68"), "0009-9b68.json");
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_dir("mode");
        let path = write_atomic(&dir, &record("0001-aaaa", now_ms(), "texte")).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
