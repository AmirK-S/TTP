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
// due: `AppState::set_state`. It sends a command; one worker task runs them in
// order. Order is the point: a stop is handled only after the start it
// belongs to has returned, so it can never look for a capture that is still
// being built, which is the race `START_SETTLE_TIMEOUT_MS` used to guess at.
// The transcription itself is spawned, so the worker is free for the next
// press while the previous dictation is still being transcribed.

use std::sync::OnceLock;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

/// Recordings held for less than this are taken as accidental taps: the
/// microphone is closed and nothing is transcribed. Same threshold the
/// frontend applied, now measured from the state transition itself.
const TOO_SHORT: Duration = Duration::from_millis(300);

#[derive(Debug)]
pub enum Command {
    /// The state machine entered Recording.
    Start,
    /// The state machine went from Recording to Processing, after the key
    /// was held for `held`.
    Stop { held: Option<Duration> },
    /// The capture stream died under the user (another app took the device).
    Abort { reason: String },
}

static TX: OnceLock<mpsc::UnboundedSender<Command>> = OnceLock::new();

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

/// What a stop should do, decided from what the start left behind and how
/// long the key was held. Pure, so the rules are tested without a device.
#[derive(Debug, PartialEq)]
enum StopPlan {
    /// The start failed or never ran: there is no capture. Put the state
    /// machine back to Idle if it is still waiting on this one.
    NothingToStop,
    /// An accidental tap: close the microphone, transcribe nothing.
    DiscardTooShort { ms: u64 },
    /// Close the microphone and transcribe what it heard.
    Transcribe,
}

fn plan_stop(started: bool, held: Option<Duration>) -> StopPlan {
    if !started {
        return StopPlan::NothingToStop;
    }
    match held {
        Some(h) if h < TOO_SHORT => StopPlan::DiscardTooShort { ms: h.as_millis() as u64 },
        _ => StopPlan::Transcribe,
    }
}

async fn worker(app: AppHandle, mut rx: mpsc::UnboundedReceiver<Command>) {
    // Whether the last start produced a capture this worker still owes a
    // stop to. Reset by every start, so a press can never inherit it.
    let mut started = false;
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Command::Start => {
                started = match crate::audio_capture::start_recording(app.clone()).await {
                    Ok(()) => true,
                    Err(e) => {
                        // `start_recording` has traced `capture.start_failed`.
                        emit_error(&app, &start_error_key(&e), Some(&e));
                        set_idle_unless(&app, |s| s.is_idle());
                        false
                    }
                };
            }
            Command::Stop { held } => match plan_stop(started, held) {
                StopPlan::NothingToStop => {
                    set_idle_unless(&app, |s| !s.is_processing());
                }
                StopPlan::DiscardTooShort { ms } => {
                    started = false;
                    crate::trace::event("recording.too_short", serde_json::json!({ "ms": ms }));
                    let _ = crate::audio_capture::stop_recording().await;
                    set_idle_unless(&app, |s| !s.is_processing());
                }
                StopPlan::Transcribe => {
                    started = false;
                    match crate::audio_capture::stop_recording().await {
                        Ok(path) => {
                            let app = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let path = path.to_string_lossy().into_owned();
                                let _ = crate::transcription::process_recording(&app, path).await;
                            });
                        }
                        Err(_) => {
                            // Traced as `capture.stop_failed` by the wrapper.
                            // Rust returns the state machine to Idle itself:
                            // waiting for the webview to do it is how
                            // 2026-11-22 sat in Processing for four minutes.
                            set_idle_unless(&app, |s| !s.is_processing());
                        }
                    }
                }
            },
            Command::Abort { reason } => {
                if !started {
                    continue;
                }
                started = false;
                crate::trace::event("capture.aborted", serde_json::json!({ "reason": reason }));
                let _ = crate::audio_capture::stop_recording().await;
                set_idle_unless(&app, |s| s.is_idle());
                emit_error(&app, "error.audio_stream_interrupted", None);
            }
        }
    }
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

/// Return to Idle unless `keep` says the state machine has already moved on
/// (to Idle, or to a newer recording the user started since).
fn set_idle_unless(app: &AppHandle, keep: impl Fn(&crate::state::AppState) -> bool) {
    let Some(state) = app.try_state::<std::sync::Mutex<crate::state::AppState>>() else {
        return;
    };
    let mut guard = match state.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if keep(&guard) {
        return;
    }
    guard.set_state(crate::state::RecordingState::Idle, app);
    crate::tray::set_recording_icon(app, false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_after_a_failed_start_has_nothing_to_stop() {
        assert_eq!(plan_stop(false, Some(Duration::from_secs(5))), StopPlan::NothingToStop);
    }

    #[test]
    fn a_tap_shorter_than_300_ms_is_discarded() {
        assert_eq!(
            plan_stop(true, Some(Duration::from_millis(120))),
            StopPlan::DiscardTooShort { ms: 120 }
        );
    }

    #[test]
    fn a_held_recording_is_transcribed() {
        assert_eq!(plan_stop(true, Some(Duration::from_millis(300))), StopPlan::Transcribe);
        assert_eq!(plan_stop(true, Some(Duration::from_secs(90))), StopPlan::Transcribe);
    }

    #[test]
    fn an_unknown_hold_is_transcribed_rather_than_dropped() {
        // No start timestamp means we cannot prove it was a tap; keep the words.
        assert_eq!(plan_stop(true, None), StopPlan::Transcribe);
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
