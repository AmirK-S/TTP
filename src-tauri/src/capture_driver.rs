// TTP - Talk To Paste
// Rust drives the microphone and the pipeline from the state machine.
//
// Until December 2026 the hidden main webview did this. `set_state` emitted
// `recording-state-changed`, `useRecordingControl.ts` heard it, invoked
// `start_recording`, later `stop_recording`, then `process_audio`. Every
// dictation crossed the webview three times, and a hidden window is exactly
// what macOS throttles (App Nap, the same reason the webview's update timer
// never fired, see `crate::activity`). Measured over 888 dictations:
//
//   * press → microphone open: 158 ms median, 1.9 s at p99, 12.3 s at worst;
//   * release → `stop_recording` reaching Rust: 92 ms median;
//   * `capture.stop` → `process_audio` reaching Rust: 68 ms median.
//
// On 2026-11-22 the webview answered a failed stop 3 min 50 s late, the app
// sat in Processing with the microphone live, and 228 s of audio were
// discarded. On 2026-12-02 the user relaunched TTP instead of waiting.
//
// Here the same three steps run from the one place that knows when they are
// due: `AppState::set_state`. It sends a command; one worker reads them in
// order.
//
// The start runs on a thread of its own, so a microphone that takes twelve
// seconds to open never holds up the stop. The worker registers it with the
// arbiter before handing it over, so the stop queued behind it always knows a
// start is in flight, waits up to `START_SETTLE_TIMEOUT_MS` for it, and the
// arbiter refuses a stream that opens after the user has been given up on.
// Stops run in the worker itself, one at a time: the capture slot holds one
// recording, and the next press's start must not run before the previous
// stop has taken its capture out of it. The transcription is spawned, so the
// worker is free for the next press while the previous dictation is still
// being transcribed.
//
// Every command carries its press (`AppState::press`). Returning to Idle is
// done only while the state machine still serves that press, here and in the
// pipeline (`dictation_press`), so a dictation that ends late cannot end the
// next one; and a stream error closes only the capture of its own press.

use std::time::Duration;
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

/// Recordings held for less than this are taken as accidental taps: the
/// microphone is closed and nothing is transcribed. Same threshold the
/// frontend applied, now measured from the state transition itself.
const TOO_SHORT: Duration = Duration::from_millis(300);

#[derive(Debug)]
pub enum Command {
    /// The state machine entered Recording for `press`.
    Start { press: u64 },
    /// The state machine went from Recording to Processing, after the key
    /// was held for `held`.
    Stop { press: u64, held: Option<Duration> },
    /// The capture stream of `press` died under the user (another app took
    /// the device).
    Abort { press: u64, reason: String },
}

static TX: OnceLock<mpsc::UnboundedSender<Command>> = OnceLock::new();

tokio::task_local! {
    /// The press a spawned transcription belongs to.
    static DICTATION_PRESS: u64;
}

/// The press the current task's dictation belongs to, when it was started by
/// this driver. `None` elsewhere.
pub fn dictation_press() -> Option<u64> {
    DICTATION_PRESS.try_with(|p| *p).ok()
}

/// Start the worker. Called once from `setup`, before any hotkey can fire.
pub fn init(app: AppHandle) {
    let (tx, rx) = mpsc::unbounded_channel();
    if TX.set(tx).is_err() {
        return;
    }
    tauri::async_runtime::spawn(worker(app, rx));
}

/// Queue a command. Never blocks: it is called from `set_state`, under the
/// AppState lock, on the hotkey thread.
pub fn request(cmd: Command) {
    match TX.get() {
        Some(tx) => {
            if let Err(e) = tx.send(cmd) {
                crate::trace::event(
                    "capture.driver_lost",
                    serde_json::json!({ "command": format!("{:?}", e.0) }),
                );
            }
        }
        // Unit tests construct AppState without an app; nothing to drive.
        None => {}
    }
}

fn too_short(held: Option<Duration>) -> Option<u64> {
    match held {
        Some(h) if h < TOO_SHORT => Some(h.as_millis() as u64),
        // No start timestamp means we cannot prove it was a tap; keep the words.
        _ => None,
    }
}

async fn worker(app: AppHandle, mut rx: mpsc::UnboundedReceiver<Command>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Command::Start { press } => {
                let pending = crate::audio_capture::register_start(press);
                let start = run_start(app.clone(), pending, press);
                // CoreAudio calls block: on macOS a thread of their own, not
                // the worker and not one of the runtime's. On Windows the
                // stream is built on a runtime thread as it always was: those
                // never exit, and WASAPI's per-thread COM state goes with a
                // blocking-pool thread that does.
                #[cfg(not(target_os = "windows"))]
                tauri::async_runtime::spawn_blocking(move || tauri::async_runtime::block_on(start));
                #[cfg(target_os = "windows")]
                tauri::async_runtime::spawn(start);
            }
            Command::Stop { press, held } => {
                let tap_ms = too_short(held);
                if let Some(ms) = tap_ms {
                    crate::trace::event("recording.too_short", serde_json::json!({ "ms": ms }));
                }
                match crate::audio_capture::stop_recording(press).await {
                    Ok(path) if tap_ms.is_some() => {
                        let _ = std::fs::remove_file(&path);
                        return_to_idle(&app, press);
                    }
                    Ok(path) => {
                        let app = app.clone();
                        tauri::async_runtime::spawn(DICTATION_PRESS.scope(press, async move {
                            let path = path.to_string_lossy().into_owned();
                            if let Err(e) = crate::transcription::process_recording(&app, path).await {
                                crate::trace::event(
                                    "recording.process_failed",
                                    serde_json::json!({ "error": e }),
                                );
                            }
                        }));
                    }
                    Err(_) => {
                        // Traced as `capture.stop_failed` by the wrapper. A
                        // start still in flight after the settle wait is a
                        // microphone too slow to open: the arbiter will close
                        // it when it lands, and the user should know why
                        // nothing was transcribed. A start that failed has
                        // already said so.
                        if tap_ms.is_none() && crate::capture_arbiter::ARBITER.start_in_flight_for(press) {
                            emit_error(&app, "error.microphone_slow", None);
                        }
                        // Rust returns the state machine to Idle itself:
                        // waiting for the webview to do it is how 2026-11-22
                        // sat in Processing for four minutes.
                        return_to_idle(&app, press);
                    }
                }
            }
            Command::Abort { press, reason } => {
                if !crate::audio_capture::abort_capture(press) {
                    // Already stopped, or an older stream's error arriving
                    // late: nothing of this press is live.
                    continue;
                }
                crate::trace::event(
                    "capture.aborted",
                    serde_json::json!({ "reason": reason, "press": press }),
                );
                return_to_idle(&app, press);
                emit_error(&app, "error.audio_stream_interrupted", None);
            }
        }
    }
}

async fn run_start(app: AppHandle, pending: crate::audio_capture::PendingStart, press: u64) {
    if let Err(e) = crate::audio_capture::start_recording(app.clone(), pending).await {
        // `start_recording` has traced `capture.start_failed`. The pill is
        // for this press only: a start that fails after a newer press began
        // must not show its error over that one.
        if serving(&app, press) {
            emit_error(&app, &start_error_key(&e), Some(&e));
        }
        return_to_idle(&app, press);
    }
}

/// Whether the state machine is still serving `press`.
fn serving(app: &AppHandle, press: u64) -> bool {
    let Some(state) = app.try_state::<std::sync::Mutex<crate::state::AppState>>() else {
        return false;
    };
    let guard = match state.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.press == press
}

/// Which message the pill shows for a failed start. `audio_capture` returns
/// `error.*` keys for the cases it knows (permissions); anything else is a
/// device error shown with its text.
fn start_error_key(e: &str) -> String {
    if e.starts_with("error.") {
        e.to_string()
    } else if e.to_lowercase().contains("permission") {
        "error.microphone_permission_denied".to_string()
    } else {
        "error.microphone_generic".to_string()
    }
}

fn emit_error(app: &AppHandle, key: &str, detail: Option<&str>) {
    let params = (key == "error.microphone_generic").then(|| {
        let text: String = detail.unwrap_or_default().chars().take(120).collect();
        serde_json::json!({ "error": text })
    });
    let _ = app.emit(
        "transcription-progress",
        serde_json::json!({ "stage": "error", "message": key, "params": params }),
    );
}

/// Whether a command for `press` may return the state machine to Idle: only
/// while it still serves that press and has not got there already.
fn may_return_to_idle(current_press: u64, idle: bool, press: u64) -> bool {
    current_press == press && !idle
}

/// Return to Idle if the state machine is still serving `press`.
fn return_to_idle(app: &AppHandle, press: u64) {
    let Some(state) = app.try_state::<std::sync::Mutex<crate::state::AppState>>() else {
        return;
    };
    {
        let mut guard = match state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !may_return_to_idle(guard.press, guard.is_idle(), press) {
            return;
        }
        guard.set_state(crate::state::RecordingState::Idle, app);
    }
    // Outside the AppState lock: the tray call waits for the main thread, and
    // hotkey presses arriving meanwhile would be dropped (see `tray.rs`). A
    // press that began since has set the recording icon: leave it.
    if !crate::state::recording_in_progress() {
        crate::tray::set_recording_icon(app, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tap_shorter_than_300_ms_is_discarded() {
        assert_eq!(too_short(Some(Duration::from_millis(120))), Some(120));
    }

    #[test]
    fn a_held_recording_is_transcribed() {
        assert_eq!(too_short(Some(Duration::from_millis(300))), None);
        assert_eq!(too_short(Some(Duration::from_secs(90))), None);
    }

    #[test]
    fn an_unknown_hold_is_transcribed_rather_than_dropped() {
        assert_eq!(too_short(None), None);
    }

    #[test]
    fn only_the_press_being_served_goes_back_to_idle() {
        // Its own press, still busy: yes.
        assert!(may_return_to_idle(7, false, 7));
        // Already Idle: nothing to do.
        assert!(!may_return_to_idle(7, true, 7));
        // A newer press is recording or processing: never end it.
        assert!(!may_return_to_idle(8, false, 7));
    }

    #[test]
    fn start_errors_map_to_keys_the_pill_can_translate() {
        assert_eq!(
            start_error_key("error.microphone_permission_denied"),
            "error.microphone_permission_denied"
        );
        assert_eq!(
            start_error_key("build_input_stream(f32): The requested stream configuration is not supported by the device."),
            "error.microphone_generic"
        );
        assert_eq!(start_error_key("Microphone permission missing"), "error.microphone_permission_denied");
    }
}
