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
// still there at the next launch belongs to a dictation that never finished:
// `recover_at_launch` hands its text to history (with history off, to the
// clipboard, with a notification) and deletes it.
//
// The file holds dictated text in clear, the same exposure as `history.json`.
// With history off it lives only as long as the dictation does.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// A pending file older than this is deleted unread at launch. Recovery runs
/// at every launch, so a file only gets this old when it could not be
/// delivered launch after launch, or when the clock jumped.
pub const PENDING_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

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

impl PendingDictation {
    /// What recovery hands back: the finished text when the dictation got
    /// that far, Whisper's otherwise.
    pub fn text(&self) -> &str {
        self.final_text.as_deref().unwrap_or(&self.raw_text)
    }

    /// The unpolished text history keeps beside the finished one, as the
    /// pipeline does when polish ran. Only when the two differ.
    fn raw_for_history(&self) -> Option<&str> {
        match &self.final_text {
            Some(f) if f != &self.raw_text => Some(&self.raw_text),
            _ => None,
        }
    }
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
pub(super) fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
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

// ── Launch recovery ─────────────────────────────────────────────────────

/// What the launch scan found in one `.json` file.
#[derive(Debug)]
pub enum Found {
    Recoverable { path: PathBuf, record: PendingDictation, age_s: u64 },
    Expired { path: PathBuf, trace_id: String, age_s: u64 },
    Corrupt { path: PathBuf, error: String },
}

/// Read every `.json` in `dir`. A missing directory is an empty scan.
pub fn scan(dir: &Path, now_ms: i64, max_age: Duration) -> Vec<Found> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") || !path.is_file() {
            continue;
        }
        let parsed = std::fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                serde_json::from_str::<PendingDictation>(&raw).map_err(|e| e.to_string())
            })
            .and_then(|record| {
                // Only non-empty text is ever written, so an empty one is
                // not a dictation.
                if record.text().trim().is_empty() {
                    Err("no text".to_string())
                } else {
                    Ok(record)
                }
            });
        found.push(match parsed {
            Err(error) => Found::Corrupt { path, error },
            Ok(record) => {
                let age_s = (now_ms.saturating_sub(record.created_ms)).max(0) as u64 / 1000;
                if age_s > max_age.as_secs() {
                    Found::Expired { path, trace_id: record.trace_id, age_s }
                } else {
                    Found::Recoverable { path, record, age_s }
                }
            }
        });
    }
    found
}

/// Where a recovered text went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    History,
    Clipboard,
}

impl Destination {
    pub fn as_str(self) -> &'static str {
        match self {
            Destination::History => "history",
            Destination::Clipboard => "clipboard",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Recovered {
    pub trace_id: String,
    pub chars: usize,
    pub age_s: u64,
    pub to: Destination,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Failure {
    pub trace_id: String,
    /// `history`, `clipboard` or `delete`.
    pub step: &'static str,
    pub error: String,
}

#[derive(Debug, Default)]
pub struct RecoveryReport {
    pub recovered: Vec<Recovered>,
    /// Trace id and age in seconds of each file deleted unread.
    pub expired: Vec<(String, u64)>,
    /// File name and error of each file that could not be read. Kept on disk.
    pub corrupt: Vec<(String, String)>,
    pub failed: Vec<Failure>,
}

/// Hand every pending file in `dir` back to the user, then delete it.
///
/// With history on, each text becomes a history entry, oldest first so the
/// history keeps the order they were spoken in. With history off, or for any
/// text history refused, the texts go to the clipboard together, oldest first,
/// separated by a blank line: the clipboard holds one thing, and none may be
/// lost. A file is deleted only once its text has been delivered; a text that
/// could not be delivered stays on disk for the next launch.
///
/// Expired files are deleted unread. Corrupt ones are reported and kept, so a
/// person can still open them. Temp files left by a write the process died in
/// are removed: the complete version, if there is one, is the `.json`.
pub fn recover(
    dir: &Path,
    now_ms: i64,
    max_age: Duration,
    history_enabled: bool,
    mut to_history: impl FnMut(&PendingDictation) -> Result<(), String>,
    to_clipboard: impl FnOnce(&str) -> Result<(), String>,
) -> RecoveryReport {
    let mut report = RecoveryReport::default();
    remove_temp_files(dir);

    let mut recoverable = Vec::new();
    for found in scan(dir, now_ms, max_age) {
        match found {
            Found::Corrupt { path, error } => {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                report.corrupt.push((name, error));
            }
            Found::Expired { path, trace_id, age_s } => match std::fs::remove_file(&path) {
                Ok(()) => report.expired.push((trace_id, age_s)),
                Err(e) => report.failed.push(Failure {
                    trace_id,
                    step: "delete",
                    error: e.to_string(),
                }),
            },
            Found::Recoverable { path, record, age_s } => recoverable.push((path, record, age_s)),
        }
    }
    recoverable.sort_by_key(|(_, record, _)| record.created_ms);

    let mut for_clipboard = Vec::new();
    for (path, record, age_s) in recoverable {
        if history_enabled {
            match to_history(&record) {
                Ok(()) => {
                    let done = delivered(&path, &record, age_s, Destination::History, &mut report.failed);
                    report.recovered.push(done);
                    continue;
                }
                Err(error) => report.failed.push(Failure {
                    trace_id: record.trace_id.clone(),
                    step: "history",
                    error,
                }),
            }
        }
        for_clipboard.push((path, record, age_s));
    }

    if !for_clipboard.is_empty() {
        let joined = for_clipboard
            .iter()
            .map(|(_, record, _)| record.text())
            .collect::<Vec<_>>()
            .join("\n\n");
        match to_clipboard(&joined) {
            Ok(()) => {
                for (path, record, age_s) in &for_clipboard {
                    let done = delivered(path, record, *age_s, Destination::Clipboard, &mut report.failed);
                    report.recovered.push(done);
                }
            }
            Err(error) => {
                for (_, record, _) in &for_clipboard {
                    report.failed.push(Failure {
                        trace_id: record.trace_id.clone(),
                        step: "clipboard",
                        error: error.clone(),
                    });
                }
            }
        }
    }
    report
}

/// The text reached its destination: delete its file. A failed delete is
/// reported, and the next launch delivers the text a second time.
fn delivered(
    path: &Path,
    record: &PendingDictation,
    age_s: u64,
    to: Destination,
    failed: &mut Vec<Failure>,
) -> Recovered {
    if let Err(e) = std::fs::remove_file(path) {
        failed.push(Failure {
            trace_id: record.trace_id.clone(),
            step: "delete",
            error: e.to_string(),
        });
    }
    Recovered {
        trace_id: record.trace_id.clone(),
        chars: record.text().chars().count(),
        age_s,
        to,
    }
}

fn remove_temp_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_temp = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(&format!(".json{}", TMP_SUFFIX)));
        if is_temp && path.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// At launch, before any dictation can start: give back every dictation a
/// previous process did not finish, and trace what happened to each file.
///
/// Synchronous on purpose. It runs before the hotkey is armed, so no file it
/// reads can belong to a dictation of this process.
pub fn recover_at_launch(app: &AppHandle) {
    let dir = match pending_dir(app) {
        Ok(d) => d,
        Err(e) => {
            crate::trace::degraded("pending.recover", serde_json::json!({ "step": "dir", "error": e }));
            return;
        }
    };
    let history_enabled = crate::settings::get_settings().history_enabled;
    let report = recover(
        &dir,
        now_ms(),
        PENDING_MAX_AGE,
        history_enabled,
        |record| crate::history::add_history_entry(record.text(), record.raw_for_history()),
        |text| {
            use tauri_plugin_clipboard_manager::ClipboardExt;
            app.clipboard().write_text(text).map_err(|e| e.to_string())
        },
    );

    for r in &report.recovered {
        crate::trace::event(
            "dictation.recovered",
            serde_json::json!({
                "trace_id": r.trace_id,
                "chars": r.chars,
                "age_s": r.age_s,
                "to": r.to.as_str(),
            }),
        );
        // `ttp.log` is the file a user attaches to a bug report.
        crate::logging::log_warn(&format!(
            "[Dictation {}] did not finish before the app closed; its {} characters were recovered to {}",
            r.trace_id,
            r.chars,
            r.to.as_str()
        ));
    }
    for (trace_id, age_s) in &report.expired {
        crate::trace::event(
            "pending.expired",
            serde_json::json!({ "trace_id": trace_id, "age_s": age_s }),
        );
    }
    for (file, error) in &report.corrupt {
        crate::trace::degraded(
            "pending.corrupt",
            serde_json::json!({ "file": file, "error": error, "kept": true }),
        );
    }
    for f in &report.failed {
        crate::trace::degraded(
            "pending.recover",
            serde_json::json!({ "trace_id": f.trace_id, "step": f.step, "error": f.error }),
        );
    }

    // Say where the words went: the user saw the app vanish mid-dictation and
    // has no reason to look in History or paste.
    let body_key = if report.recovered.iter().any(|r| r.to == Destination::Clipboard) {
        Some("notification.dictationRecoveredClipboard")
    } else if !report.recovered.is_empty() {
        Some("notification.dictationRecoveredHistory")
    } else {
        None
    };
    if let Some(key) = body_key {
        use tauri_plugin_notification::NotificationExt;
        let _ = app
            .notification()
            .builder()
            .title(crate::i18n::tr("notification.appName"))
            .body(crate::i18n::tr(key))
            .show();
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

    /// Recovery with closures that never fail, keeping what each received.
    fn recover_into(
        dir: &Path,
        history_enabled: bool,
    ) -> (RecoveryReport, Vec<(String, Option<String>)>, Option<String>) {
        let mut history = Vec::new();
        let mut clipboard = None;
        let report = recover(
            dir,
            now_ms(),
            PENDING_MAX_AGE,
            history_enabled,
            |r| {
                history.push((r.text().to_string(), r.raw_for_history().map(str::to_string)));
                Ok(())
            },
            |text| {
                clipboard = Some(text.to_string());
                Ok(())
            },
        );
        (report, history, clipboard)
    }

    #[test]
    fn a_written_dictation_is_recovered_to_history_and_deleted() {
        let dir = test_dir("history");
        let r = record("0009-9b68", now_ms() - 6_000, "trois mille caractères");
        write_atomic(&dir, &r).unwrap();
        assert_eq!(names(&dir), vec!["0009-9b68.json"]);

        let (report, history, clipboard) = recover_into(&dir, true);
        assert_eq!(history, vec![("trois mille caractères".to_string(), None)]);
        assert_eq!(clipboard, None);
        assert_eq!(report.recovered.len(), 1);
        let got = &report.recovered[0];
        assert_eq!(got.trace_id, "0009-9b68");
        assert_eq!(got.chars, "trois mille caractères".chars().count());
        assert_eq!(got.to, Destination::History);
        assert!((5..=7).contains(&got.age_s), "age_s was {}", got.age_s);
        assert!(report.failed.is_empty() && report.corrupt.is_empty());
        assert!(names(&dir).is_empty(), "a recovered file is deleted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_finished_text_wins_and_history_keeps_the_raw_beside_it() {
        let dir = test_dir("final");
        let pending = PendingFile::new(dir.clone(), record("0001-aaaa", now_ms(), "euh bonjour"));
        let v = pending.set_final_text("Bonjour.");
        assert_eq!(pending.write_version(v).unwrap(), WriteOutcome::Written);

        let (_, history, _) = recover_into(&dir, true);
        assert_eq!(history, vec![("Bonjour.".to_string(), Some("euh bonjour".to_string()))]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_history_off_every_text_goes_to_the_clipboard_oldest_first() {
        let dir = test_dir("clipboard");
        write_atomic(&dir, &record("0002-bbbb", now_ms() - 1_000, "second")).unwrap();
        write_atomic(&dir, &record("0001-aaaa", now_ms() - 60_000, "first")).unwrap();

        let (report, history, clipboard) = recover_into(&dir, false);
        assert!(history.is_empty(), "history is off");
        assert_eq!(clipboard.as_deref(), Some("first\n\nsecond"));
        let ids: Vec<_> = report.recovered.iter().map(|r| (r.trace_id.as_str(), r.to)).collect();
        assert_eq!(
            ids,
            vec![("0001-aaaa", Destination::Clipboard), ("0002-bbbb", Destination::Clipboard)]
        );
        assert!(names(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_text_history_refuses_goes_to_the_clipboard_instead() {
        let dir = test_dir("history_fails");
        write_atomic(&dir, &record("0001-aaaa", now_ms(), "keep me")).unwrap();
        let mut clipboard = None;
        let report = recover(
            &dir,
            now_ms(),
            PENDING_MAX_AGE,
            true,
            |_| Err("disk full".to_string()),
            |text| {
                clipboard = Some(text.to_string());
                Ok(())
            },
        );
        assert_eq!(clipboard.as_deref(), Some("keep me"));
        assert_eq!(report.recovered[0].to, Destination::Clipboard);
        assert_eq!(report.failed[0].step, "history");
        assert!(names(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_text_nobody_took_stays_on_disk() {
        let dir = test_dir("undelivered");
        write_atomic(&dir, &record("0001-aaaa", now_ms(), "keep me")).unwrap();
        let report = recover(
            &dir,
            now_ms(),
            PENDING_MAX_AGE,
            false,
            |_| unreachable!("history is off"),
            |_| Err("pasteboard unavailable".to_string()),
        );
        assert!(report.recovered.is_empty());
        assert_eq!(report.failed[0].step, "clipboard");
        assert_eq!(names(&dir), vec!["0001-aaaa.json"], "kept for the next launch");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_file_is_skipped_and_kept() {
        let dir = test_dir("corrupt");
        std::fs::write(dir.join("0003-cccc.json"), b"{\"trace_id\":\"0003-cc").unwrap();
        std::fs::write(dir.join("0004-dddd.json"), br#"{"trace_id":"0004-dddd","created_ms":1,"raw_text":"  "}"#).unwrap();
        write_atomic(&dir, &record("0001-aaaa", now_ms(), "fine")).unwrap();

        let (report, history, _) = recover_into(&dir, true);
        assert_eq!(history.len(), 1, "the good file is still recovered");
        let mut corrupt: Vec<_> = report.corrupt.iter().map(|(n, _)| n.as_str()).collect();
        corrupt.sort();
        assert_eq!(corrupt, vec!["0003-cccc.json", "0004-dddd.json"]);
        assert_eq!(names(&dir), vec!["0003-cccc.json", "0004-dddd.json"], "corrupt files are kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_older_than_a_week_is_purged_unread() {
        let dir = test_dir("expired");
        let eight_days_ms = 8 * 24 * 60 * 60 * 1000;
        write_atomic(&dir, &record("0001-aaaa", now_ms() - eight_days_ms, "stale")).unwrap();

        let (report, history, clipboard) = recover_into(&dir, true);
        assert!(history.is_empty() && clipboard.is_none());
        assert_eq!(report.expired.len(), 1);
        assert_eq!(report.expired[0].0, "0001-aaaa");
        assert!(report.expired[0].1 >= 8 * 24 * 60 * 60);
        assert!(names(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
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
    fn a_temp_file_left_by_a_dead_write_is_removed_at_launch() {
        let dir = test_dir("leftover");
        std::fs::write(dir.join("0001-aaaa.json.tmp"), b"{\"trace_id\":").unwrap();
        std::fs::write(dir.join("notes.txt"), b"not ours").unwrap();
        let (report, _, _) = recover_into(&dir, true);
        assert!(report.corrupt.is_empty(), "a temp file is not a pending file");
        assert_eq!(names(&dir), vec!["notes.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_directory_recovers_nothing() {
        let missing = std::env::temp_dir().join("ttp_pending_does_not_exist_7c1e");
        let (report, history, clipboard) = recover_into(&missing, true);
        assert!(report.recovered.is_empty() && history.is_empty() && clipboard.is_none());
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
