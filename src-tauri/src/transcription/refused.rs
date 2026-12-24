// TTP - Talk To Paste
// The audio of a dictation Groq refused, kept until Groq takes it.
//
// On 2026-12-22 Groq answered two dictations in a row with 403 "Forbidden"
// (`0009-6de8`, 23 seconds of speech, then `0010-90e0`), with the key that
// had worked an hour before and worked again an hour later. The pill said the
// key looked invalid, the audio sat in `audio_backups/` where nothing reads
// it, and the hourly sweep deleted it the next afternoon. The 23 seconds were
// gone, and the user had no button to press to get them back.
//
// So a dictation whose transcription fails leaves a copy of the audio it sent
// in `refused/<trace-id>_<ms>.wav`, beside a record, `<trace-id>_<ms>.json`
// (`<ms>` is when it was refused, so two processes' ids cannot clash). TTP sends it
// again on its own: a minute after the refusal, as soon as Groq accepts any
// other dictation, every hour, and at launch. The text Groq gives back goes to
// History (with history off, to the clipboard) with a notification. It is
// never pasted: the field the user was typing in has moved on.
//
// The one failure not kept is a recording too long for the endpoint: sending
// the same file again would be refused the same way.
//
// The audio is the user's voice and lives here until its text is delivered,
// or for seven days at most. Once Groq has answered, the text is written into
// the record and the audio is deleted; a text nobody could take yet gets seven
// more days.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use super::pending::Destination;

/// A kept dictation older than this is deleted, audio and all.
pub const REFUSED_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long after a refusal the first retry goes out. Long enough for a
/// network that just dropped to come back, short enough that the user is
/// still at the desk when the words come back.
pub const FIRST_RETRY_DELAY: Duration = Duration::from_secs(60);

/// A recovered text is delivered only after this much quiet, so it does not
/// land in the middle of a dictation's own History write or paste (the
/// history file is read, changed and written back with no lock). Quiet is
/// what `state::quiet_for` measures: dictation stages and state changes. A
/// polish call that runs longer than this with no stage can still overlap a
/// delivery; the history write it would race is milliseconds long.
const QUIET_BEFORE_DELIVERY: Duration = Duration::from_secs(10);

/// How long one run waits for that quiet before leaving the texts on disk
/// for the next run.
const QUIET_WAIT_MAX: Duration = Duration::from_secs(5 * 60);

/// An audio file with no record beside it is left by a process that died
/// between the copy and the record. It is removed once it is this old, so a
/// copy still being written is never taken for one.
const ORPHAN_MIN_AGE: Duration = Duration::from_secs(60 * 60);

/// A temp file younger than this may be a record being written right now.
const TMP_MIN_AGE: Duration = Duration::from_secs(60);

/// A record that already holds its text, waiting for a quiet moment or a
/// destination that works, gets this much longer than the audio before it
/// is deleted: Groq has answered, and only the delivery is left.
const TEXT_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const TMP_SUFFIX: &str = ".tmp";

/// One refused dictation, as written to `refused/<trace-id>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RefusedDictation {
    pub trace_id: String,
    /// Unix milliseconds when Groq refused it.
    pub created_ms: i64,
    /// The language Whisper was pinned to (`en`, `fr`), `None` for auto.
    #[serde(default)]
    pub lang: Option<String>,
    /// Why the last attempt failed, in `classify_transcription_error`'s words.
    pub category: String,
    #[serde(default)]
    pub status_code: Option<u16>,
    /// Retries sent so far. The original request is not counted.
    #[serde(default)]
    pub attempts: u32,
    /// The text, once a retry got it, until it is delivered.
    #[serde(default)]
    pub text: Option<String>,
}

/// Whether a failure of this category is worth sending again.
pub fn retryable(category: &str) -> bool {
    category != "too_long"
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `app_data_dir/refused/`, beside `pending/` and `audio_backups/`. The
/// 24-hour audio sweep does not look here.
pub fn refused_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map(|p| p.join("refused"))
        .map_err(|e| format!("Failed to get app data dir: {}", e))
}

/// `<trace-id>_<created_ms>`. A trace id is a per-process counter and a few
/// bits of the clock, so two processes can hand out the same one; the time
/// keeps a refusal from today off yesterday's. Anything but digits, hex, a
/// hyphen and the underscore is replaced, so a name can never point outside
/// the directory.
fn stem(record: &RefusedDictation) -> String {
    let id: String = record
        .trace_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    format!("{}_{}", id, record.created_ms)
}

fn json_path(dir: &Path, record: &RefusedDictation) -> PathBuf {
    dir.join(format!("{}.json", stem(record)))
}

fn wav_path(dir: &Path, record: &RefusedDictation) -> PathBuf {
    dir.join(format!("{}.wav", stem(record)))
}

/// How long ago `path` was last modified, if the filesystem says.
fn file_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    SystemTime::now().duration_since(modified).ok()
}

/// Write `record` through a temp file, fsync and a rename, so a reader finds
/// the previous complete record or the new one, never half of either.
fn write_record(dir: &Path, record: &RefusedDictation) -> Result<(), String> {
    let json = serde_json::to_vec(record).map_err(|e| format!("serialize: {}", e))?;
    let path = json_path(dir, record);
    let tmp = dir.join(format!("{}.json{}", stem(record), TMP_SUFFIX));
    let written = (|| -> std::io::Result<()> {
        let mut f = super::pending::create_private(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &path)
    })();
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("write: {}", e)
    })
}

/// Copy `audio` into `dir` and write its record. The audio goes first, so a
/// record on disk always has its audio beside it. Returns the bytes copied.
pub fn keep_in(dir: &Path, audio: &Path, record: &RefusedDictation) -> Result<u64, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("dir: {}", e))?;
    let wav = wav_path(dir, record);
    let bytes = std::fs::copy(audio, &wav).map_err(|e| {
        // A copy that failed part-way (a full disk) leaves half a file.
        let _ = std::fs::remove_file(&wav);
        format!("copy: {}", e)
    })?;
    // `copy` carries the source's permissions over; this is someone's voice.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&wav, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(e) = write_record(dir, record) {
        let _ = std::fs::remove_file(&wav);
        return Err(e);
    }
    Ok(bytes)
}

/// Delete a kept dictation's record and audio. Either may already be gone.
fn remove(dir: &Path, record: &RefusedDictation) -> Result<(), String> {
    for path in [json_path(dir, record), wav_path(dir, record)] {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// A kept dictation found by [`scan`].
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub record: RefusedDictation,
    pub age_s: u64,
}

#[derive(Debug, Default)]
pub struct Scan {
    /// Fewest retries first, then oldest: a dictation Groq keeps refusing
    /// must not stand in front of the others forever.
    pub due: Vec<Entry>,
    /// Trace id and age in seconds of each dictation deleted for its age.
    pub expired: Vec<(String, u64)>,
    /// File name and error of each record that could not be read. Kept,
    /// until it is as old as an expired record.
    pub corrupt: Vec<(String, String)>,
    /// Trace ids of records whose audio was missing and that had no text.
    pub audio_missing: Vec<String>,
}

/// Read `dir`: what is due for a retry or a delivery, what expired (deleted
/// here), what is corrupt (kept, so a person can open it, until it is as old
/// as an expired record). Temp files over a minute old, and audio files with
/// no record that are over an hour old, are removed.
pub fn scan(dir: &Path, now_ms: i64, max_age: Duration) -> Scan {
    let mut out = Scan::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if name.ends_with(TMP_SUFFIX) {
            if file_age(&path).is_some_and(|age| age > TMP_MIN_AGE) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if let Some(stem) = name.strip_suffix(".wav") {
            let orphan = !dir.join(format!("{}.json", stem)).exists();
            if orphan && file_age(&path).is_some_and(|age| age > ORPHAN_MIN_AGE) {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if !name.ends_with(".json") {
            continue;
        }
        let parsed = std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|b| serde_json::from_slice::<RefusedDictation>(&b).map_err(|e| e.to_string()));
        let record = match parsed {
            Ok(r) => r,
            Err(error) => {
                // Unreadable, so its own date is unknown: the file's says how
                // long it has been here. Its audio goes with it.
                let age = file_age(&path);
                if let Some(age) = age.filter(|a| *a > max_age) {
                    let _ = std::fs::remove_file(&path);
                    if let Some(stem) = name.strip_suffix(".json") {
                        let _ = std::fs::remove_file(dir.join(format!("{}.wav", stem)));
                    }
                    out.expired.push((name, age.as_secs()));
                } else {
                    out.corrupt.push((name, error));
                }
                continue;
            }
        };
        let age_s = (now_ms.saturating_sub(record.created_ms).max(0) / 1000) as u64;
        let limit = if record.text.is_some() { max_age + TEXT_GRACE } else { max_age };
        if age_s > limit.as_secs() {
            let _ = remove(dir, &record);
            out.expired.push((record.trace_id, age_s));
            continue;
        }
        if record.text.is_none() && !wav_path(dir, &record).exists() {
            let _ = remove(dir, &record);
            out.audio_missing.push(record.trace_id);
            continue;
        }
        out.due.push(Entry { record, age_s });
    }
    out.due.sort_by_key(|e| (e.record.attempts, e.record.created_ms));
    out
}

/// Groq answered: keep the text in the record and drop the audio, which is
/// no longer needed. If the record cannot be written the audio stays, and the
/// text is still delivered from memory this run.
fn store_text(dir: &Path, entry: &mut Entry, text: String) -> Result<(), String> {
    entry.record.attempts += 1;
    entry.record.text = Some(text);
    write_record(dir, &entry.record)?;
    let _ = std::fs::remove_file(wav_path(dir, &entry.record));
    Ok(())
}

/// Groq refused again: count it, and keep why.
fn store_failure(dir: &Path, entry: &mut Entry, category: &str, status_code: Option<u16>) -> Result<(), String> {
    entry.record.attempts += 1;
    entry.record.category = category.to_string();
    entry.record.status_code = status_code;
    write_record(dir, &entry.record)
}

#[derive(Debug, PartialEq, Eq)]
pub struct Delivered {
    pub trace_id: String,
    pub chars: usize,
    pub age_s: u64,
    pub attempts: u32,
    pub to: Destination,
}

#[derive(Debug, PartialEq, Eq)]
pub struct DeliveryFailure {
    pub trace_id: String,
    /// `history`, `clipboard` or `delete`.
    pub step: &'static str,
    pub error: String,
}

/// Hand every entry that has its text to the user, then delete it.
///
/// The rules of `pending::recover`: with history on, each text becomes a
/// history entry, oldest first. With history off, or for a text history
/// refused, the texts go to the clipboard together, oldest first, separated
/// by a blank line. An entry is deleted only once its text got somewhere; one
/// that did not stays on disk, with its text, for the next run.
pub fn deliver(
    dir: &Path,
    ready: Vec<Entry>,
    history_enabled: bool,
    mut to_history: impl FnMut(&str) -> Result<(), String>,
    to_clipboard: impl FnOnce(&str) -> Result<(), String>,
) -> (Vec<Delivered>, Vec<DeliveryFailure>) {
    let mut delivered = Vec::new();
    let mut failed = Vec::new();
    let mut done = |entry: &Entry, to: Destination, failed: &mut Vec<DeliveryFailure>| {
        if let Err(error) = remove(dir, &entry.record) {
            failed.push(DeliveryFailure {
                trace_id: entry.record.trace_id.clone(),
                step: "delete",
                error,
            });
        }
        delivered.push(Delivered {
            trace_id: entry.record.trace_id.clone(),
            chars: entry.record.text.as_deref().unwrap_or("").chars().count(),
            age_s: entry.age_s,
            attempts: entry.record.attempts,
            to,
        });
    };

    let mut for_clipboard = Vec::new();
    for entry in ready {
        let Some(text) = entry.record.text.as_deref() else {
            continue;
        };
        if history_enabled {
            match to_history(text) {
                Ok(()) => {
                    done(&entry, Destination::History, &mut failed);
                    continue;
                }
                Err(error) => failed.push(DeliveryFailure {
                    trace_id: entry.record.trace_id.clone(),
                    step: "history",
                    error,
                }),
            }
        }
        for_clipboard.push(entry);
    }

    if !for_clipboard.is_empty() {
        let joined = for_clipboard
            .iter()
            .filter_map(|e| e.record.text.as_deref())
            .collect::<Vec<_>>()
            .join("\n\n");
        match to_clipboard(&joined) {
            Ok(()) => {
                for entry in &for_clipboard {
                    done(entry, Destination::Clipboard, &mut failed);
                }
            }
            Err(error) => {
                for entry in &for_clipboard {
                    failed.push(DeliveryFailure {
                        trace_id: entry.record.trace_id.clone(),
                        step: "clipboard",
                        error: error.clone(),
                    });
                }
            }
        }
    }
    (delivered, failed)
}

/// Keep a dictation Groq refused, from the pipeline's failure branch.
/// Returns whether it was kept, so the pill can say so truthfully.
pub fn keep(
    app: &AppHandle,
    trace: &crate::trace::Trace,
    audio_path: &str,
    lang: Option<&str>,
    category: &str,
    status_code: Option<u16>,
) -> bool {
    let dir = match refused_dir(app) {
        Ok(d) => d,
        Err(error) => {
            trace.degraded("refused.keep", serde_json::json!({ "step": "dir", "error": error }));
            return false;
        }
    };
    let record = RefusedDictation {
        trace_id: trace.id().to_string(),
        created_ms: now_ms(),
        lang: lang.map(str::to_string),
        category: category.to_string(),
        status_code,
        attempts: 0,
        text: None,
    };
    match keep_in(&dir, Path::new(audio_path), &record) {
        Ok(bytes) => {
            trace.stage(
                "refused.kept",
                serde_json::json!({ "bytes": bytes, "error_category": category, "status_code": status_code }),
            );
            true
        }
        Err(error) => {
            trace.degraded("refused.keep", serde_json::json!({ "step": "write", "error": error }));
            false
        }
    }
}

/// True while a run is going: one at a time, whatever triggered it.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Whether `dir` holds anything a run should look at, without reading it: a
/// record, or the audio or temp file a dead process left without one, which
/// only a run's scan removes.
fn has_records(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.any(|e| {
            e.ok()
                .and_then(|e| {
                    e.file_name()
                        .to_str()
                        .map(|n| n.ends_with(".json") || n.ends_with(".wav") || n.ends_with(TMP_SUFFIX))
                })
                .unwrap_or(false)
        })
    })
}

/// Send every kept dictation again after `delay`, in the background. Does
/// nothing when there is none. `trigger` says why, for the trace: `refused`,
/// `groq_ok`, `hourly` or `launch`.
pub fn retry_later(app: &AppHandle, trigger: &'static str, delay: Duration) {
    let Ok(dir) = refused_dir(app) else {
        return;
    };
    if !has_records(&dir) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        run(&app, &dir, trigger).await;
    });
}

/// Wait until TTP has been quiet for [`QUIET_BEFORE_DELIVERY`], for
/// [`QUIET_WAIT_MAX`] at most. `quiet_for` is zero outside Idle and counts
/// from the last dictation stage otherwise.
async fn wait_for_quiet() -> bool {
    let started = Instant::now();
    loop {
        if crate::state::quiet_for().is_none_or(|q| q >= QUIET_BEFORE_DELIVERY) {
            return true;
        }
        if started.elapsed() >= QUIET_WAIT_MAX {
            return false;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn run(app: &AppHandle, dir: &Path, trigger: &'static str) {
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Release);
        }
    }
    let _done = Done;

    let found = scan(dir, now_ms(), REFUSED_MAX_AGE);
    for (trace_id, age_s) in &found.expired {
        crate::trace::event("refused.expired", serde_json::json!({ "trace_id": trace_id, "age_s": age_s }));
    }
    for trace_id in &found.audio_missing {
        crate::trace::event(
            "refused.dropped",
            serde_json::json!({ "trace_id": trace_id, "reason": "audio_missing" }),
        );
    }
    for (file, error) in &found.corrupt {
        crate::trace::degraded("refused.corrupt", serde_json::json!({ "file": file, "error": error, "kept": true }));
    }
    if found.due.is_empty() {
        return;
    }

    let (mut ready, waiting): (Vec<Entry>, Vec<Entry>) =
        found.due.into_iter().partition(|e| e.record.text.is_some());
    crate::trace::event(
        "refused.retry",
        serde_json::json!({ "trigger": trigger, "to_send": waiting.len(), "to_deliver": ready.len() }),
    );

    if !waiting.is_empty() {
        let api_key = crate::credentials::get_groq_api_key_internal(app)
            .ok()
            .flatten()
            .filter(|k| !k.is_empty());
        if let Some(api_key) = api_key {
            for mut entry in waiting {
                let id = entry.record.trace_id.clone();
                let wav = wav_path(dir, &entry.record).to_string_lossy().into_owned();
                let lang = entry.record.lang.clone();
                let started = Instant::now();
                let mut answer =
                    super::whisper::transcribe_audio_detailed(&api_key, &wav, None, lang.as_deref()).await;
                // Groq sometimes answers 200 with an empty body on a long
                // monologue; the live pipeline sends once more, and so does
                // this. This audio already passed the silence gate.
                if matches!(&answer, Ok(t) if t.text.trim().is_empty()) {
                    answer = super::whisper::transcribe_audio_detailed(&api_key, &wav, None, lang.as_deref()).await;
                }
                let ms = started.elapsed().as_millis() as u64;
                // Two empty answers in one run are a refusal of their own
                // kind, `empty`; two runs of them mean there was nothing to
                // hear after all.
                let outcome = match answer {
                    Ok(t) if !t.text.trim().is_empty() => Ok(t.text),
                    Ok(_) => Err(("empty", None)),
                    Err(e) => Err(super::pipeline::classify_transcription_error(&e)),
                };
                match outcome {
                    Ok(raw) => {
                        let text = crate::dictionary::apply_dictionary(raw.trim());
                        if let Err(error) = store_text(dir, &mut entry, text) {
                            crate::trace::degraded(
                                "refused.write",
                                serde_json::json!({ "trace_id": id, "error": error }),
                            );
                        }
                        ready.push(entry);
                    }
                    Err(("empty", _)) if entry.record.category == "empty" => {
                        let _ = remove(dir, &entry.record);
                        crate::trace::event(
                            "refused.dropped",
                            serde_json::json!({ "trace_id": id, "reason": "no_speech", "ms": ms }),
                        );
                    }
                    Err((category, status_code)) if !retryable(category) => {
                        let _ = remove(dir, &entry.record);
                        crate::trace::event(
                            "refused.dropped",
                            serde_json::json!({ "trace_id": id, "reason": category, "status_code": status_code }),
                        );
                    }
                    Err((category, status_code)) => {
                        if let Err(error) = store_failure(dir, &mut entry, category, status_code) {
                            crate::trace::degraded(
                                "refused.write",
                                serde_json::json!({ "trace_id": id, "error": error }),
                            );
                        }
                        crate::trace::event(
                            "refused.retry_failed",
                            serde_json::json!({
                                "trace_id": id,
                                "attempts": entry.record.attempts,
                                "error_category": category,
                                "status_code": status_code,
                                "ms": ms,
                            }),
                        );
                        // Same key, same network: the others would be refused
                        // the same way. An empty answer says nothing about the
                        // others, so the run goes on.
                        if category != "empty" {
                            break;
                        }
                    }
                }
            }
        }
    }

    if ready.is_empty() {
        return;
    }
    if !wait_for_quiet().await {
        crate::trace::event("refused.deferred", serde_json::json!({ "count": ready.len() }));
        return;
    }
    ready.sort_by_key(|e| e.record.created_ms);
    let history_enabled = crate::settings::get_settings().history_enabled;
    let (delivered, failed) = deliver(
        dir,
        ready,
        history_enabled,
        |text| crate::history::add_history_entry(text, None),
        |text| {
            use tauri_plugin_clipboard_manager::ClipboardExt;
            app.clipboard().write_text(text).map_err(|e| e.to_string())
        },
    );

    for d in &delivered {
        crate::trace::event(
            "dictation.retried",
            serde_json::json!({
                "trace_id": d.trace_id,
                "chars": d.chars,
                "age_s": d.age_s,
                "attempts": d.attempts,
                "to": d.to.as_str(),
            }),
        );
        crate::logging::log_warn(&format!(
            "[Dictation {}] refused by Groq earlier; sent again, its {} characters went to {}",
            d.trace_id,
            d.chars,
            d.to.as_str()
        ));
    }
    for f in &failed {
        crate::trace::degraded(
            "refused.deliver",
            serde_json::json!({ "trace_id": f.trace_id, "step": f.step, "error": f.error }),
        );
    }

    let body_key = if delivered.iter().any(|d| d.to == Destination::Clipboard) {
        Some("notification.dictationRetriedClipboard")
    } else if !delivered.is_empty() {
        Some("notification.dictationRetriedHistory")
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
        let dir = std::env::temp_dir().join(format!("ttp_refused_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(trace_id: &str, created_ms: i64) -> RefusedDictation {
        RefusedDictation {
            trace_id: trace_id.to_string(),
            created_ms,
            lang: None,
            category: "forbidden".to_string(),
            status_code: Some(403),
            attempts: 0,
            text: None,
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

    /// A source WAV outside the kept directory, like `recordings/`.
    fn source_audio(dir: &Path, name: &str) -> PathBuf {
        let src = dir.join(format!("source_{}.wav", name));
        std::fs::write(&src, b"RIFF....WAVE").unwrap();
        src
    }

    #[test]
    fn a_too_long_recording_is_not_kept() {
        assert!(!retryable("too_long"));
        for c in ["forbidden", "invalid_api_key", "rate_limited", "network", "api_error"] {
            assert!(retryable(c), "{c}");
        }
    }

    #[test]
    fn keep_copies_the_audio_and_writes_its_record() {
        let root = test_dir("keep");
        let src = source_audio(&root, "a");
        let dir = root.join("refused");
        let bytes = keep_in(&dir, &src, &record("0009-6de8", 1_000)).unwrap();
        assert_eq!(bytes, 12);
        assert_eq!(names(&dir), vec!["0009-6de8_1000.json", "0009-6de8_1000.wav"]);
        // The source stays where it was: the pipeline's own cleanup owns it.
        assert!(src.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["0009-6de8_1000.json", "0009-6de8_1000.wav"] {
                let mode = std::fs::metadata(dir.join(name)).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{name}");
            }
        }
    }

    #[test]
    fn keep_without_its_audio_leaves_nothing() {
        let root = test_dir("keep_missing");
        let dir = root.join("refused");
        let err = keep_in(&dir, &root.join("gone.wav"), &record("0001-aaaa", 1_000)).unwrap_err();
        assert!(err.starts_with("copy:"), "{err}");
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn a_trace_id_cannot_leave_the_directory() {
        let root = test_dir("stem");
        let src = source_audio(&root, "a");
        let dir = root.join("refused");
        keep_in(&dir, &src, &record("../../evil", 1_000)).unwrap();
        assert_eq!(names(&dir), vec!["______evil_1000.json", "______evil_1000.wav"]);
    }

    #[test]
    fn scan_lists_due_entries_oldest_first() {
        let root = test_dir("scan_order");
        let dir = root.join("refused");
        let src = source_audio(&root, "a");
        keep_in(&dir, &src, &record("0002-bbbb", 2_000)).unwrap();
        keep_in(&dir, &src, &record("0001-aaaa", 1_000)).unwrap();
        let found = scan(&dir, 5_000, REFUSED_MAX_AGE);
        let ids: Vec<_> = found.due.iter().map(|e| e.record.trace_id.as_str()).collect();
        assert_eq!(ids, vec!["0001-aaaa", "0002-bbbb"]);
        assert_eq!(found.due[0].age_s, 4);
    }

    #[test]
    fn scan_deletes_what_is_older_than_seven_days() {
        let root = test_dir("scan_expired");
        let dir = root.join("refused");
        let src = source_audio(&root, "a");
        keep_in(&dir, &src, &record("0001-aaaa", 0)).unwrap();
        let eight_days_ms = 8 * 24 * 60 * 60 * 1000;
        let found = scan(&dir, eight_days_ms, REFUSED_MAX_AGE);
        assert!(found.due.is_empty());
        assert_eq!(found.expired, vec![("0001-aaaa".to_string(), 8 * 24 * 60 * 60)]);
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn scan_keeps_a_corrupt_record_and_reports_it() {
        let dir = test_dir("scan_corrupt");
        std::fs::write(dir.join("0001-aaaa_1.json"), b"{ not json").unwrap();
        let found = scan(&dir, 5_000, REFUSED_MAX_AGE);
        assert_eq!(found.corrupt.len(), 1);
        assert_eq!(found.corrupt[0].0, "0001-aaaa_1.json");
        assert_eq!(names(&dir), vec!["0001-aaaa_1.json"]);
    }

    #[test]
    fn scan_drops_a_record_whose_audio_is_gone_unless_it_has_its_text() {
        let dir = test_dir("scan_audio_missing");
        write_record(&dir, &record("0001-aaaa", 1_000)).unwrap();
        let mut with_text = record("0002-bbbb", 2_000);
        with_text.text = Some("Bonjour.".to_string());
        write_record(&dir, &with_text).unwrap();
        let found = scan(&dir, 5_000, REFUSED_MAX_AGE);
        assert_eq!(found.audio_missing, vec!["0001-aaaa".to_string()]);
        assert_eq!(found.due.len(), 1);
        assert_eq!(found.due[0].record.trace_id, "0002-bbbb");
        assert_eq!(names(&dir), vec!["0002-bbbb_2000.json"]);
    }

    /// Set `path`'s modification time `secs` seconds in the past.
    fn age_file(path: &Path, secs: u64) {
        let past = SystemTime::now() - Duration::from_secs(secs);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(past).unwrap();
    }

    #[test]
    fn scan_removes_old_leftovers_and_leaves_fresh_ones() {
        let dir = test_dir("scan_leftovers");
        // Being written or copied right now: no record yet, and not touched.
        std::fs::write(dir.join("0001-aaaa_1.json.tmp"), b"{").unwrap();
        std::fs::write(dir.join("0002-bbbb_2.wav"), b"RIFF").unwrap();
        // Left by a process that died: removed.
        std::fs::write(dir.join("0003-cccc_3.json.tmp"), b"{").unwrap();
        age_file(&dir.join("0003-cccc_3.json.tmp"), 120);
        std::fs::write(dir.join("0004-dddd_4.wav"), b"RIFF").unwrap();
        age_file(&dir.join("0004-dddd_4.wav"), 2 * 60 * 60);
        let found = scan(&dir, 5_000, REFUSED_MAX_AGE);
        assert!(found.due.is_empty());
        assert_eq!(names(&dir), vec!["0001-aaaa_1.json.tmp", "0002-bbbb_2.wav"]);
    }

    #[test]
    fn an_old_corrupt_record_goes_with_its_audio() {
        let dir = test_dir("scan_corrupt_old");
        std::fs::write(dir.join("0001-aaaa_1.json"), b"{ not json").unwrap();
        std::fs::write(dir.join("0001-aaaa_1.wav"), b"RIFF").unwrap();
        age_file(&dir.join("0001-aaaa_1.json"), 8 * 24 * 60 * 60);
        let found = scan(&dir, 5_000, REFUSED_MAX_AGE);
        assert!(found.corrupt.is_empty());
        assert_eq!(found.expired.len(), 1);
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn a_text_that_came_back_outlives_the_audio_limit() {
        let dir = test_dir("scan_text_grace");
        let mut r = record("0001-aaaa", 0);
        r.text = Some("Bonjour.".to_string());
        write_record(&dir, &r).unwrap();
        let day_ms = 24 * 60 * 60 * 1000;
        assert_eq!(scan(&dir, 8 * day_ms, REFUSED_MAX_AGE).due.len(), 1);
        let found = scan(&dir, 15 * day_ms, REFUSED_MAX_AGE);
        assert!(found.due.is_empty());
        assert_eq!(found.expired.len(), 1);
    }

    #[test]
    fn a_dictation_groq_keeps_refusing_goes_last() {
        let root = test_dir("scan_attempts");
        let dir = root.join("refused");
        let src = source_audio(&root, "a");
        keep_in(&dir, &src, &record("0001-aaaa", 1_000)).unwrap();
        keep_in(&dir, &src, &record("0002-bbbb", 2_000)).unwrap();
        let mut found = scan(&dir, 5_000, REFUSED_MAX_AGE).due;
        store_failure(&dir, &mut found[0], "api_error", Some(400)).unwrap();
        let ids: Vec<_> = scan(&dir, 5_000, REFUSED_MAX_AGE)
            .due
            .into_iter()
            .map(|e| e.record.trace_id)
            .collect();
        assert_eq!(ids, vec!["0002-bbbb", "0001-aaaa"]);
    }

    #[test]
    fn the_same_trace_id_twice_keeps_both() {
        let root = test_dir("same_id");
        let dir = root.join("refused");
        let src = source_audio(&root, "a");
        keep_in(&dir, &src, &record("0003-abcd", 1_000)).unwrap();
        keep_in(&dir, &src, &record("0003-abcd", 9_000)).unwrap();
        assert_eq!(scan(&dir, 10_000, REFUSED_MAX_AGE).due.len(), 2);
    }

    #[test]
    fn a_text_replaces_the_audio_and_a_failure_is_counted() {
        let root = test_dir("store");
        let dir = root.join("refused");
        let src = source_audio(&root, "a");
        keep_in(&dir, &src, &record("0001-aaaa", 1_000)).unwrap();
        keep_in(&dir, &src, &record("0002-bbbb", 2_000)).unwrap();
        let mut found = scan(&dir, 5_000, REFUSED_MAX_AGE).due;

        store_failure(&dir, &mut found[1], "network", None).unwrap();
        store_text(&dir, &mut found[0], "Bonjour.".to_string()).unwrap();

        assert_eq!(names(&dir), vec!["0001-aaaa_1000.json", "0002-bbbb_2000.json", "0002-bbbb_2000.wav"]);
        let again = scan(&dir, 5_000, REFUSED_MAX_AGE).due;
        assert_eq!(again[0].record.text.as_deref(), Some("Bonjour."));
        assert_eq!(again[0].record.attempts, 1);
        assert_eq!(again[1].record.category, "network");
        assert_eq!(again[1].record.status_code, None);
        assert_eq!(again[1].record.attempts, 1);
    }

    fn ready(dir: &Path, id: &str, created_ms: i64, text: &str) -> Entry {
        let mut r = record(id, created_ms);
        r.text = Some(text.to_string());
        r.attempts = 2;
        write_record(dir, &r).unwrap();
        Entry { record: r, age_s: 60 }
    }

    #[test]
    fn delivery_goes_to_history_oldest_first_and_deletes_the_record() {
        let dir = test_dir("deliver_history");
        let entries = vec![ready(&dir, "0001-aaaa", 1, "Un."), ready(&dir, "0002-bbbb", 2, "Deux.")];
        let mut history = Vec::new();
        let (delivered, failed) = deliver(
            &dir,
            entries,
            true,
            |t| {
                history.push(t.to_string());
                Ok(())
            },
            |_| panic!("the clipboard is not used when history takes the text"),
        );
        assert_eq!(history, vec!["Un.", "Deux."]);
        assert!(failed.is_empty());
        assert_eq!(delivered.len(), 2);
        assert_eq!(
            delivered[0],
            Delivered {
                trace_id: "0001-aaaa".to_string(),
                chars: 3,
                age_s: 60,
                attempts: 2,
                to: Destination::History,
            }
        );
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn with_history_off_the_texts_go_to_the_clipboard_together() {
        let dir = test_dir("deliver_clipboard");
        let entries = vec![ready(&dir, "0001-aaaa", 1, "Un."), ready(&dir, "0002-bbbb", 2, "Deux.")];
        let mut clipboard = None;
        let (delivered, failed) = deliver(
            &dir,
            entries,
            false,
            |_| panic!("history is off"),
            |t| {
                clipboard = Some(t.to_string());
                Ok(())
            },
        );
        assert_eq!(clipboard.as_deref(), Some("Un.\n\nDeux."));
        assert!(failed.is_empty());
        assert!(delivered.iter().all(|d| d.to == Destination::Clipboard));
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn a_text_nobody_took_stays_on_disk_with_its_text() {
        let dir = test_dir("deliver_refused");
        let entries = vec![ready(&dir, "0001-aaaa", 1, "Un.")];
        let (delivered, failed) = deliver(
            &dir,
            entries,
            true,
            |_| Err("disk full".to_string()),
            |_| Err("no pasteboard".to_string()),
        );
        assert!(delivered.is_empty());
        let steps: Vec<_> = failed.iter().map(|f| f.step).collect();
        assert_eq!(steps, vec!["history", "clipboard"]);
        let kept = scan(&dir, 5_000, REFUSED_MAX_AGE).due;
        assert_eq!(kept[0].record.text.as_deref(), Some("Un."));
    }

    #[test]
    fn a_record_from_before_any_retry_reads_with_its_defaults() {
        let dir = test_dir("defaults");
        std::fs::write(
            dir.join("0001-aaaa_1000.json"),
            br#"{"trace_id":"0001-aaaa","created_ms":1000,"category":"forbidden"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("0001-aaaa_1000.wav"), b"RIFF").unwrap();
        let found = scan(&dir, 5_000, REFUSED_MAX_AGE);
        let r = &found.due[0].record;
        assert_eq!((r.attempts, r.status_code, r.lang.as_deref(), r.text.as_deref()), (0, None, None, None));
    }

    #[test]
    fn has_records_sees_records_and_leftovers() {
        let dir = test_dir("has_records");
        assert!(!has_records(&dir));
        assert!(!has_records(&dir.join("missing")));
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        assert!(!has_records(&dir));
        // A lone audio file is only removed by a run, so it must start one.
        std::fs::write(dir.join("0002-bbbb_2.wav"), b"RIFF").unwrap();
        assert!(has_records(&dir));
        std::fs::remove_file(dir.join("0002-bbbb_2.wav")).unwrap();
        write_record(&dir, &record("0001-aaaa", 1_000)).unwrap();
        assert!(has_records(&dir));
    }
}
