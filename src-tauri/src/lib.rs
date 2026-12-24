// TTP - Talk To Paste
// Main Tauri application entry point

mod activity;
mod audio_capture;
mod audio_monitor;
// Decides whether a capture that has just been built may go live, and
// whether one that is live still has an owner. See the module header for the
// 10 h 57 m hot microphone it exists to prevent.
mod capture_arbiter;
mod capture_driver;
mod cosmetics;
mod credentials;
mod dictionary;
#[cfg(target_os = "macos")]
mod dock;
#[cfg(target_os = "macos")]
mod fnkey;
// The pure-function FSM lives in its own module so it can be unit-tested on
// any platform — `fnkey` itself is macOS-only and pulls in objc + cocoa.
mod fnkey_fsm;
mod history;
mod http_client;
mod i18n;
mod input_route;
mod keychain;
mod licensing;
mod mic_release;
// crate-type = ["staticlib", "cdylib", "rlib"] means anything `pub` is
// visible to downstream linkers. `logging` and `transcription` are internal
// implementation details; `pub(crate)` makes their visibility match their
// actual usage (only inside this lib).
pub(crate) mod logging;
mod onboarding;
mod paste;
#[cfg(target_os = "macos")]
mod permission_helper;
mod permissions;
mod problem_report;
mod recording;
mod screen_context;
mod settings;
mod shortcuts;
mod sounds;
mod state;
mod telemetry;
mod trace;
mod trace_api;
mod trigger;
// `pub`, not `pub(crate)`: `tests/polish_golden.rs` is an integration test and
// therefore an external crate. It was `pub(crate)` for a long time, which meant
// that file did not compile — and because `cargo test --lib` never builds
// `tests/`, every gate stayed green while an entire test file was not running.
// Only `transcription::polish` is re-exported publicly; the rest stays internal.
pub mod transcription;
mod tray;
mod uninstall;
mod usage;
mod vad;
mod whatsnew;

use credentials::{
    delete_groq_api_key, has_groq_api_key, set_groq_api_key,
    validate_groq_api_key,
};
use dictionary::{add_dictionary_entry, clear_dictionary, delete_dictionary_entry, get_dictionary};
use history::{clear_history, get_history, replay_history_entry};
use licensing::{
    activate_license, deactivate_license, get_license_info, is_pro, validate_license,
};
use onboarding::{close_onboarding, show_onboarding};
use permissions::{
    check_microphone_permission, is_first_launch_cmd,
    check_accessibility_permission, request_accessibility_permission,
    reset_accessibility_permission, PermissionStatus,
};
use recording::RecordingContext;
use settings::{get_settings, reset_settings, set_settings, open_settings_window};
use state::AppState;
use usage::{get_analytics_summary, get_usage_stats};
use whatsnew::{check_whats_new, dismiss_whats_new};
use std::sync::Mutex;
#[cfg(target_os = "macos")]
use tauri::ActivationPolicy;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_updater::UpdaterExt;

/// Tauri command to update the global shortcut at runtime
#[tauri::command]
fn update_shortcut_cmd(app: AppHandle, shortcut: String) -> Result<(), String> {
    shortcuts::update_shortcut(&app, &shortcut)
}

/// Tauri command to unregister all global shortcuts (used when switching to Fn mode)
#[tauri::command]
fn unregister_shortcuts_cmd(app: AppHandle) -> Result<(), String> {
    app.global_shortcut()
        .unregister_all()
        .map_err(|e| format!("Failed to unregister shortcuts: {}", e))?;
    Ok(())
}

/// The dictation trigger: what Settings shows, and on macOS what the tap
/// listens for.
#[tauri::command]
fn get_trigger() -> trigger::Trigger {
    settings::store::effective_trigger(&settings::get_settings())
}

#[tauri::command]
fn get_secondary_trigger() -> Option<trigger::Trigger> {
    settings::get_settings().trigger_secondary
}

fn trigger_error(trigger: &trigger::Trigger) -> Result<(), String> {
    trigger::validate(trigger).map_err(|reason| {
        let slug = serde_json::to_value(reason)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        format!("error.trigger_{}", slug)
    })
}

/// Make `trigger` the dictation trigger and persist it. Refuses a trigger that
/// would take a character away from the user (a bare letter) with a
/// translation key the Settings window resolves.
#[tauri::command]
fn set_trigger(app: AppHandle, trigger: trigger::Trigger) -> Result<(), String> {
    trigger_error(&trigger)?;
    let secondary = settings::get_settings().trigger_secondary;
    // The same trigger in both slots is one trigger: drop the second.
    let clear_secondary = secondary == Some(trigger);
    let payload = if clear_secondary {
        serde_json::json!({ "trigger": trigger, "trigger_secondary": null })
    } else {
        serde_json::json!({ "trigger": trigger })
    };
    settings::set_settings(payload, app)?;
    #[cfg(target_os = "macos")]
    {
        fnkey::set_trigger(0, Some(trigger));
        if clear_secondary {
            fnkey::set_trigger(1, None);
        }
    }
    Ok(())
}

/// Set or clear (`None`) the second trigger.
#[tauri::command]
fn set_secondary_trigger(app: AppHandle, trigger: Option<trigger::Trigger>) -> Result<(), String> {
    if let Some(t) = &trigger {
        trigger_error(t)?;
        if *t == settings::store::effective_trigger(&settings::get_settings()) {
            return Err("error.trigger_same_as_main".into());
        }
    }
    settings::set_settings(serde_json::json!({ "trigger_secondary": trigger }), app)?;
    #[cfg(target_os = "macos")]
    fnkey::set_trigger(1, trigger);
    Ok(())
}

/// Listen for the user's next key, modifier or mouse button. The result
/// arrives as a `trigger-captured` event.
#[tauri::command]
fn start_trigger_capture() {
    #[cfg(target_os = "macos")]
    fnkey::start_trigger_capture();
}

#[tauri::command]
fn cancel_trigger_capture() {
    #[cfg(target_os = "macos")]
    fnkey::cancel_trigger_capture();
}

/// What `code` types on the current keyboard layout, for labelling a key
/// trigger ("Q" on AZERTY where QWERTY has "A").
#[tauri::command]
fn trigger_key_chars(code: u16) -> String {
    #[cfg(target_os = "macos")]
    return fnkey::key_chars(code);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = code;
        String::new()
    }
}

/// Tauri command to toggle Fn key monitoring
#[tauri::command]
fn set_fn_key_enabled(enabled: bool) {
    #[cfg(target_os = "macos")]
    fnkey::set_fn_key_enabled(enabled);
    #[cfg(not(target_os = "macos"))]
    { let _ = enabled; }
}

/// Check and request Input Monitoring permission (needed for Fn key detection)
#[tauri::command]
fn check_input_monitoring() -> bool {
    #[cfg(target_os = "macos")]
    {
        if fnkey::has_input_monitoring() {
            return true;
        }
        fnkey::request_input_monitoring()
    }
    #[cfg(not(target_os = "macos"))]
    { true }
}

/// Check Input Monitoring permission status WITHOUT triggering the system prompt.
/// Used by onboarding to display the current state of the checklist item.
/// On non-macOS, always returns true (no equivalent permission concept).
#[tauri::command]
fn check_input_monitoring_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        fnkey::has_input_monitoring()
    }
    #[cfg(not(target_os = "macos"))]
    { true }
}

/// Request Input Monitoring permission. On first call, this triggers the macOS
/// system prompt; if already denied, macOS silently returns false and the user
/// must toggle it in System Settings → Privacy & Security → Input Monitoring.
/// On non-macOS, always returns true (no-op).
#[tauri::command]
fn request_input_monitoring_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        if fnkey::has_input_monitoring() {
            return true;
        }
        fnkey::request_input_monitoring()
    }
    #[cfg(not(target_os = "macos"))]
    { true }
}

/// Build metadata returned to the frontend. Lets the Settings UI display
/// the exact build the user is running — useful for distinguishing beta
/// builds that share a marketing version string (e.g. v3.0.0-beta.1 vs
/// v3.0.0-beta.3 both reporting `version: "3.0.0"` because the manifest
/// doesn't carry the pre-release suffix).
#[derive(Debug, Clone, serde::Serialize)]
struct BuildInfo {
    /// Marketing version from `Cargo.toml` (e.g. "3.0.0").
    version: String,
    /// 7-char git commit SHA embedded at build time. "unknown" if neither
    /// `GIT_COMMIT_SHA` env var nor a local `.git` were available at build.
    commit_sha: String,
    /// "beta" if the user has the beta channel toggle on, else "stable".
    /// Reflects the user's current preference, not the channel that
    /// produced the binary (a stable user running a beta build would see
    /// "stable" here — that's intentional, the SHA is the source of truth).
    channel: String,
}

#[tauri::command]
fn get_build_info() -> BuildInfo {
    let settings = settings::get_settings();
    BuildInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        commit_sha: env!("TTP_BUILD_SHA").to_string(),
        channel: if settings.use_beta_channel {
            "beta".to_string()
        } else {
            "stable".to_string()
        },
    }
}

/// Pick the right manifest URL based on the user's channel preference.
fn channel_manifest_url(use_beta: bool) -> &'static str {
    if use_beta {
        "https://github.com/AmirK-S/TTP/releases/latest/download/latest-beta.json"
    } else {
        "https://github.com/AmirK-S/TTP/releases/latest/download/latest.json"
    }
}

/// Build a channel-aware Updater that targets either the stable or beta manifest.
///
/// The saved setting wins over the caller's flag. The background checker
/// runs in the main window, which never loads settings, so it always passed
/// `false`: a beta subscriber's automatic checks read the stable manifest
/// and never saw a beta (found 2026-09-24 while testing v3.2.3-1). Reading
/// the setting here makes the channel a property of the install, not of
/// whichever window happened to ask.
fn build_channel_updater(
    app: &AppHandle,
    use_beta: bool,
) -> Result<tauri_plugin_updater::Updater, String> {
    let use_beta = use_beta || settings::get_settings().use_beta_channel;
    let endpoint = channel_manifest_url(use_beta)
        .parse::<url::Url>()
        .map_err(|e| format!("Failed to parse update endpoint: {}", e))?;

    app.updater_builder()
        .endpoints(vec![endpoint])
        .map_err(|e| format!("Failed to set update endpoints: {}", e))?
        .build()
        .map_err(|e| format!("Failed to build updater: {}", e))
}

/// Result of a channel-aware update check.
/// Tagged enum so the frontend can pattern-match cleanly.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum UpdateCheckResult {
    /// An update is available on the chosen channel. Frontend should prompt
    /// the user, then call `download_update_with_channel` to stage it.
    Available { version: String, body: Option<String> },
    /// No update available — current build is up-to-date on this channel.
    NoUpdate,
}

/// Channel-aware update *check only*. Swaps the manifest URL based on the
/// user's `use_beta_channel` setting (stable: `latest.json`, beta:
/// `latest-beta.json`) and reports whether an update is available, without
/// downloading anything.
///
/// Splitting check vs install lets the frontend keep its existing two-step
/// UX (preview the version, then user clicks "Download and Install").
#[tauri::command]
async fn check_for_updates_with_channel(
    app: AppHandle,
    use_beta: bool,
) -> Result<UpdateCheckResult, String> {
    let updater = build_channel_updater(&app, use_beta)?;

    match updater.check().await {
        Ok(Some(update)) => {
            trace::event(
                "update.available",
                serde_json::json!({
                    "version": update.version,
                    "beta": use_beta || settings::get_settings().use_beta_channel,
                }),
            );
            Ok(UpdateCheckResult::Available {
                version: update.version.clone(),
                body: update.body.clone(),
            })
        }
        Ok(None) => Ok(UpdateCheckResult::NoUpdate),
        Err(e) => {
            trace::event("update.check_failed", serde_json::json!({ "error": e.to_string() }));
            Err(format!("Update check failed: {}", e))
        }
    }
}

/// A downloaded update, waiting for a quiet moment to be applied.
///
/// Download and install used to be one step, run the moment an update was
/// found. On macOS that swapped the .app bundle under the running process:
/// old code in RAM, new signature on disk. macOS could then refuse the mic
/// or accessibility to the process, and TTP stopped working until the user
/// quit it — and the auto-restart that was meant to end that state was
/// disabled for anyone who had dictated once in the session, i.e. everyone.
///
/// Now the bytes wait here and the bundle is only touched by
/// [`apply_staged_update`], which relaunches in the same breath. Until then
/// the running version is intact and keeps working.
static STAGED_UPDATE: Mutex<Option<(tauri_plugin_updater::Update, Vec<u8>)>> = Mutex::new(None);

/// Channel-aware download, **without installing**. Re-runs the manifest
/// check (so we always fetch the latest announced version on the chosen
/// channel), streams progress to the frontend via `update-progress` /
/// `update-progress-finished`, and stages the bytes in [`STAGED_UPDATE`].
///
/// Returns the downloaded version on success.
#[tauri::command]
async fn download_update_with_channel(
    app: AppHandle,
    use_beta: bool,
) -> Result<String, String> {
    stage_latest_update(&app, use_beta)
        .await?
        .ok_or_else(|| "No update available on this channel".to_string())
}

/// Check the channel and, when there is something newer, download and stage
/// it for [`start_idle_applier`]. `Ok(None)` means up to date.
///
/// Shared by the Settings button, the webview's launch check and
/// [`start_background_update_checks`]. A version already staged is not
/// downloaded again: before this, each path fetched its own copy.
async fn stage_latest_update(app: &AppHandle, use_beta: bool) -> Result<Option<String>, String> {
    let updater = build_channel_updater(app, use_beta)?;

    let update = match updater
        .check()
        .await
        .map_err(|e| format!("Update check failed: {}", e))?
    {
        Some(update) => update,
        None => return Ok(None),
    };

    let version = update.version.clone();
    let already_staged = STAGED_UPDATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|(u, _)| u.version == version))
        .unwrap_or(false);
    if already_staged {
        start_idle_applier(app.clone());
        return Ok(Some(version));
    }
    let started = std::time::Instant::now();

    let progress_app = app.clone();
    let mut downloaded: u64 = 0;
    let on_chunk = move |chunk_len: usize, content_length: Option<u64>| {
        downloaded = downloaded.saturating_add(chunk_len as u64);
        let _ = progress_app.emit(
            "update-progress",
            serde_json::json!({
                "downloaded": downloaded,
                "total": content_length,
            }),
        );
    };
    let finish_app = app.clone();
    let on_finish = move || {
        let _ = finish_app.emit("update-progress-finished", ());
    };

    let bytes = match update.download(on_chunk, on_finish).await {
        Ok(bytes) => bytes,
        Err(e) => {
            trace::event(
                "update.download_failed",
                serde_json::json!({ "version": version, "error": e.to_string() }),
            );
            return Err(format!("Download failed: {}", e));
        }
    };
    trace::event(
        "update.downloaded",
        serde_json::json!({
            "version": version,
            "bytes": bytes.len(),
            "ms": started.elapsed().as_millis() as u64,
        }),
    );
    if let Ok(mut staged) = STAGED_UPDATE.lock() {
        *staged = Some((update, bytes));
    }
    start_idle_applier(app.clone());
    Ok(Some(version))
}

/// How often TTP looks for an update on its own.
const BACKGROUND_CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// The first background check, a little after launch: the webview checks at
/// launch too, and the staged-version guard makes the overlap free.
const BACKGROUND_FIRST_CHECK_AFTER: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Look for updates every hour, from Rust, and stage whatever is found.
///
/// The periodic check used to be a 4-hour `setInterval` in the hidden main
/// window. macOS App Naps that window and its timers stop (the idle applier
/// learnt this on 2026-09-24), so in practice TTP checked once, at launch.
/// On 2026-09-27 3.2.4 was out all afternoon and the session running since
/// 10:17 never heard of it; Amir found it only by pressing "Check" at 16:37.
///
/// Wall-clock based: a thread's sleep does not advance while the Mac sleeps,
/// so it wakes every minute and compares real time. Staging hands over to
/// [`start_idle_applier`], which installs after two quiet minutes — the user
/// is never asked and never interrupted mid-dictation.
fn start_background_update_checks(app: AppHandle) {
    std::thread::Builder::new()
        .name("ttp-update-checks".into())
        .spawn(move || {
            let mut next = std::time::SystemTime::now() + BACKGROUND_FIRST_CHECK_AFTER;
            loop {
                std::thread::sleep(std::time::Duration::from_secs(60));
                if std::time::SystemTime::now() < next {
                    continue;
                }
                next = std::time::SystemTime::now() + BACKGROUND_CHECK_EVERY;
                let staged = STAGED_UPDATE.lock().map(|g| g.is_some()).unwrap_or(false);
                if staged {
                    continue;
                }
                let outcome = tauri::async_runtime::block_on(stage_latest_update(&app, false));
                trace::event(
                    "update.checked",
                    match outcome {
                        Ok(Some(version)) => serde_json::json!({ "trigger": "background", "staged": version }),
                        Ok(None) => serde_json::json!({ "trigger": "background", "up_to_date": true }),
                        Err(e) => serde_json::json!({ "trigger": "background", "error": e }),
                    },
                );
            }
        })
        .map_err(|e| trace::degraded("update.background_checks", serde_json::json!({ "error": e.to_string() })))
        .ok();
}

fn self_update_marker_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_data_dir().ok().map(|d| d.join("self-update.json"))
}

/// Set at launch when this process was started by an idle self-update.
static QUIET_SELF_UPDATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Read and consume the marker `apply_staged_update` left. Traces
/// `update.completed` (the proof an update came back), and after an *idle*
/// update — one the user did not ask for — replaces the What's New window
/// with a notification: on 2026-09-24 the first idle update popped that
/// window "from nowhere" in the middle of Amir's work.
fn consume_self_update_marker(app: &AppHandle) {
    let Some(path) = self_update_marker_path(app) else { return };
    let Ok(raw) = std::fs::read_to_string(&path) else { return };
    let _ = std::fs::remove_file(&path);
    let marker: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
    let trigger = marker["trigger"].as_str().unwrap_or("unknown").to_string();
    let now = env!("CARGO_PKG_VERSION");
    trace::event(
        "update.completed",
        serde_json::json!({
            "trigger": trigger,
            "from": marker["from"],
            "expected": marker["to"],
            "now": now,
            "landed": marker["to"].as_str() == Some(now),
        }),
    );
    if trigger == "idle" {
        QUIET_SELF_UPDATE.store(true, std::sync::atomic::Ordering::SeqCst);
        use tauri_plugin_notification::NotificationExt;
        let _ = app
            .notification()
            .builder()
            .title(crate::i18n::tr("notification.appName"))
            .body(crate::i18n::tr_with("notification.selfUpdated", &[("version", now)]))
            .show();
    }
}

/// Why this process is about to exit, named by the path that asked for it.
/// Read when `RunEvent::Exit` arrives; see [`trace_app_exit`].
static EXIT_REASON: Mutex<Option<&'static str>> = Mutex::new(None);
static EXIT_TRACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Name the reason for the exit the caller is about to request.
pub(crate) fn note_exit_reason(reason: &'static str) {
    if let Ok(mut slot) = EXIT_REASON.lock() {
        *slot = Some(reason);
    }
}

/// Write `app.exit` once, and wait for it to reach the disk.
///
/// The clean ending of a session. On 2026-12-07 the process died during a
/// dictation's polish call and was relaunched six seconds later, and the
/// trace could not say whether it had quit or been killed. With this line,
/// a process that wrote `app.launched` and no `app.exit` died: with no
/// `app.panic` either, it was killed (SIGKILL, a crash that ran no panic
/// hook, the OS taking it down).
pub(crate) fn trace_app_exit(reason: &str, code: Option<i32>) {
    if EXIT_TRACED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    trace::event("app.exit", serde_json::json!({ "reason": reason, "code": code }));
    trace::flush();
}

/// True when this launch came from an idle self-update: the frontend then
/// leaves What's New for the next time Settings is opened.
#[tauri::command]
fn launched_by_quiet_update() -> bool {
    QUIET_SELF_UPDATE.load(std::sync::atomic::Ordering::SeqCst)
}

/// How long TTP must be quiet, with an update staged, before it installs it
/// and relaunches itself. Every dictation restarts the count.
const APPLY_AFTER_QUIET: std::time::Duration = std::time::Duration::from_secs(120);
static IDLE_APPLIER_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Apply the staged update once TTP has been quiet for [`APPLY_AFTER_QUIET`].
///
/// This lives in Rust, not in the webview. The first version ran the timer
/// in the hidden main window; TTP is an `LSUIElement` agent, macOS App Naps
/// it, and a hidden webview's timers simply stopped — on 2026-09-24 the beta
/// was staged at 07:20:50 and nothing applied it (see `crate::activity`).
///
/// A napped thread can also wake late, and what wakes a napped process is
/// usually the user doing something. So a tick that overslept is skipped:
/// the next one, ten seconds later, sees whatever activity woke us.
fn start_idle_applier(app: AppHandle) {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    if IDLE_APPLIER_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::activity::begin_update_pending();
    std::thread::spawn(move || {
        let staged_at = Instant::now();
        let tick = Duration::from_secs(10);
        loop {
            let before = Instant::now();
            std::thread::sleep(tick);
            if before.elapsed() > tick + Duration::from_secs(5) {
                trace::event(
                    "update.idle_tick_late",
                    serde_json::json!({ "late_ms": (before.elapsed() - tick).as_millis() as u64 }),
                );
                continue;
            }
            let staged = STAGED_UPDATE.lock().map(|g| g.is_some()).unwrap_or(false);
            if !staged {
                break;
            }
            let quiet = state::quiet_for()
                .map_or(staged_at.elapsed(), |q| q.min(staged_at.elapsed()));
            if quiet >= APPLY_AFTER_QUIET {
                if apply_staged_update(app.clone(), "idle").is_err() {
                    // The bytes were put back; wait before trying again.
                    std::thread::sleep(Duration::from_secs(600));
                }
            }
        }
        crate::activity::end_update_pending();
        IDLE_APPLIER_RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Install the staged update and relaunch into it, in one step.
///
/// `trigger` says who asked: `"idle"` ([`start_idle_applier`], two quiet minutes),
/// `"button"` (Settings), or `"tray"`. With nothing staged — a build whose
/// bundle was already replaced some other way — this is a plain relaunch.
///
/// On Windows `install` hands over to the NSIS installer, which exits this
/// process and relaunches the app itself; the relaunch below is not reached.
pub fn apply_staged_update(app: AppHandle, trigger: &str) -> Result<(), String> {
    let staged = STAGED_UPDATE.lock().ok().and_then(|mut g| g.take());
    let Some((update, bytes)) = staged else {
        trace::event("update.apply", serde_json::json!({ "trigger": trigger, "staged": false }));
        trace::flush();
        return relaunch_app_via_launchservices(app);
    };
    trace::event(
        "update.apply",
        serde_json::json!({ "trigger": trigger, "staged": true, "version": update.version }),
    );
    trace::flush();

    // Leave a note for the process that comes back, so it knows it was
    // relaunched by an update and by what. Written before install because
    // on Windows install() ends this process.
    let marker = self_update_marker_path(&app);
    if let Some(path) = &marker {
        let _ = std::fs::write(
            path,
            serde_json::json!({
                "trigger": trigger,
                "from": env!("CARGO_PKG_VERSION"),
                "to": update.version,
            })
            .to_string(),
        );
    }

    if let Err(e) = update.install(&bytes) {
        if let Some(path) = &marker {
            let _ = std::fs::remove_file(path);
        }
        // The bundle was not replaced, so the running version still works.
        // Put the bytes back so the next quiet moment can try again.
        trace::event(
            "update.install_failed",
            serde_json::json!({ "version": update.version, "error": e.to_string() }),
        );
        if let Ok(mut g) = STAGED_UPDATE.lock() {
            *g = Some((update, bytes));
        }
        return Err(format!("Install failed: {}", e));
    }

    // The new bundle carries com.apple.quarantine; without stripping it the
    // relaunch spawns a binary Gatekeeper silently blocks.
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(bundle) = exe
                .ancestors()
                .find(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
            {
                if bundle.starts_with("/Applications/") {
                    let _ = std::process::Command::new("xattr")
                        .args(["-dr", "com.apple.quarantine"])
                        .arg(bundle)
                        .output();
                }
            }
        }
    }

    relaunch_app_via_launchservices(app)
}

/// Called by the JS side after a silent background download completes. The
/// update is staged, not installed; this records the version that's waiting
/// so the tray can surface a blue dot + "Install update (vX.Y.Z)" menu item
/// for a user who wants it before the next quiet moment applies it.
#[tauri::command]
fn mark_update_ready(app: AppHandle, version: String) -> Result<(), String> {
    crate::tray::set_pending_update(Some(version));
    crate::tray::refresh_tray(&app);
    Ok(())
}

/// Restart the app after a self-update completes. On macOS we use
/// `open -n -a <bundle>` instead of `app.restart()` because the standard
/// Tauri restart relies on an exec/spawn chain that has been silently
/// failing on freshly-installed beta builds — the old process dies but
/// the new one never appears (Sentry shows no error; users just see the
/// app vanish). LaunchServices via `open` handles signature/quarantine/
/// cache hand-off correctly.
///
/// `-n` forces a brand-new instance (without it, LaunchServices sees the
/// still-running current process and refuses to start a second copy).
/// We sleep briefly to let LaunchServices register the new app before
/// the current process exits.
///
/// Kept as a plain `pub fn` (not a `#[tauri::command]`) so other in-process
/// modules — e.g. the tray menu's "Install update" handler — can call it
/// directly without going through IPC. The `#[tauri::command]` wrapper
/// below just forwards to this so both call paths share the same code.
pub fn relaunch_app_via_launchservices(app: AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let exe = std::env::current_exe()
            .map_err(|e| format!("current_exe failed: {}", e))?;
        let bundle = exe
            .ancestors()
            .find(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
            .ok_or_else(|| "Not running from a .app bundle".to_string())?
            .to_path_buf();

        let status = std::process::Command::new("open")
            .arg("-n")
            .arg("-a")
            .arg(&bundle)
            .status()
            .map_err(|e| format!("`open` command failed to spawn: {}", e))?;

        if !status.success() {
            return Err(format!(
                "`open -n -a {}` exited with status {}",
                bundle.display(),
                status
            ));
        }

        // Give LaunchServices time to register the new process before we die.
        std::thread::sleep(std::time::Duration::from_millis(300));
        note_exit_reason("update_relaunch");
        app.exit(0);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Written here rather than on `RunEvent::Exit`: called from the main
        // thread, `restart()` skips the run events and restarts directly.
        trace_app_exit("update_relaunch", None);
        // app.restart() triggers a process exit + respawn; on Windows it
        // works reliably because there's no Gatekeeper to negotiate.
        app.restart();
        // Unreachable in practice (restart() ends the process), but keeps
        // the type checker happy if Tauri's signature changes in future.
        #[allow(unreachable_code)]
        Ok(())
    }
}

#[tauri::command]
fn restart_app_post_update(app: AppHandle, trigger: Option<String>) -> Result<(), String> {
    apply_staged_update(app, trigger.as_deref().unwrap_or("button"))
}

/// Tell the UI a permission is missing, and say so if nobody was listening.
///
/// Both call sites fire during Tauri `setup()`, having just discovered either
/// that the app is not trusted for Accessibility at all or — the interesting
/// case — that macOS reports it as trusted while the AX probe fails. During
/// `setup()` the webview may well not have mounted yet, which is precisely
/// when this runs, so the emit can find no listener, the banner never appears,
/// and the user is left with a permission problem and no sign of it.
///
/// The behaviour is unchanged: this is still best-effort and still does not
/// retry. What changes is that the failure now has a line. `emit` returning
/// `Ok` is not proof a window received it either — that limit is real and is
/// why the event carries the reason rather than only the outcome.
#[cfg(target_os = "macos")]
fn notify_accessibility_missing(app: &AppHandle) {
    match app.emit("accessibility-missing", ()) {
        Ok(()) => {
            trace::event(
                "permission.notify",
                serde_json::json!({ "event": "accessibility-missing", "emitted": true }),
            );
        }
        Err(e) => {
            logging::log_warn(&format!(
                "[TTP] could not tell the UI accessibility is missing: {}",
                e
            ));
            trace::event(
                "permission.notify_failed",
                serde_json::json!({
                    "event": "accessibility-missing",
                    "error": e.to_string(),
                }),
            );
        }
    }
}

/// Tauri command to reset state to Idle (used when skipping short recordings)
#[tauri::command]
fn reset_to_idle(app: AppHandle) {
    if let Some(state) = app.try_state::<Mutex<AppState>>() {
        if let Ok(mut guard) = state.try_lock() {
            guard.set_state(state::RecordingState::Idle, &app);
            tray::set_recording_icon(&app, false);
        }
    }
}

/// Open macOS System Settings directly on the Input Monitoring page so the
/// user can grant the permission without hunting through nested panes.
///
/// Hardcoded URL — we deliberately don't expose a generic `open_url` IPC
/// (would let any compromised JS open arbitrary system schemes). The
/// `x-apple.systempreferences:` scheme is the official macOS deep-link
/// protocol for jumping to a specific Privacy & Security pane.
#[tauri::command]
async fn open_input_monitoring_settings(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
            None::<&str>,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_microphone_settings(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone",
            None::<&str>,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn open_accessibility_settings(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            None::<&str>,
        )
        .map_err(|e| e.to_string())
}

/// Open macOS System Settings on the Keyboard pane, where the user sets
/// "Press 🌐 key to → Do Nothing" to stop the emoji picker firing on Fn.
/// We can't flip that setting programmatically with live effect (a raw
/// preference write persists but the running session keeps the cached value
/// until System Settings posts an internal signal), so we guide the user here
/// — the UI change applies instantly.
#[tauri::command]
async fn open_keyboard_settings(app: AppHandle) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(
            "x-apple.systempreferences:com.apple.Keyboard-Settings.extension",
            None::<&str>,
        )
        .map_err(|e| e.to_string())
}

/// Whether the macOS Globe/🌐 (Fn) key does something on a standalone press
/// (emoji picker, dictation, input-source switch) and will therefore interfere
/// with using Fn as a push-to-talk hotkey. True unless it's set to "Do Nothing"
/// (`AppleFnUsageType == 0` in `com.apple.HIToolbox`). The frontend uses this to
/// show a one-time nudge guiding the user to disable it, and to auto-dismiss the
/// nudge once they have. Read via a fresh `defaults` process so we see external
/// changes immediately (our own process's CFPreferences cache would be stale).
#[tauri::command]
async fn fn_globe_key_intercepts() -> bool {
    // `async`: the Settings window polls this every 2 s, and spawning
    // `defaults` from a synchronous command stalls the main thread each time.
    #[cfg(target_os = "macos")]
    {
        match std::process::Command::new("defaults")
            .args(["read", "com.apple.HIToolbox", "AppleFnUsageType"])
            .output()
        {
            // "0" = Do Nothing → no interference.
            Ok(o) if o.status.success() => {
                String::from_utf8_lossy(&o.stdout).trim() != "0"
            }
            // Key unset (read fails) → macOS default pops the emoji picker.
            _ => true,
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

// ── Panic observability ─────────────────────────────────────────────────
//
// A panic in this app is not survivable. `[profile.release]` sets
// `panic = "abort"`, and `tests/abort_observability.rs` establishes that by
// compiling a real `-C panic=abort` binary rather than by citing the setting:
// the panicking closure never returns control to its `catch_unwind`. So the
// only thing a panic can leave behind is whatever the hook writes in the
// moment before the process dies.
//
// Until now it left NOTHING. The only `set_hook` call in the app sat inside
// `if telemetry_active`, and `telemetry_enabled` defaults to false
// (`settings/store.rs`). For a default user — which is every user who has not
// opted in — a panic produced no Sentry event, no trace line, and not even
// the `[Panic]` stderr print. The abort was invisible because there was no
// hook at all, which has nothing to do with the panic strategy and would have
// stayed true under `unwind`.
//
// Two rules, and they are the whole design:
//
//   1. The hook is installed UNCONDITIONALLY. What it writes unconditionally
//      is a line in a file on the user's own machine — the same
//      `ttp-trace.log` the app already writes on every dictation, that never
//      leaves the machine on its own, and that the user is asked to send only
//      when they choose to report a bug. Local diagnostics are not telemetry
//      and do not need consent.
//
//   2. Only the SENTRY half stays behind consent, exactly as before. Nothing
//      on the unconditional path opens a socket, and `install_panic_hook`
//      takes `telemetry_active` for the sole purpose of gating that half.
//
// The record has to reach disk in one synchronous `write(2)`.
// `logging::log_trace_line` opens `O_APPEND`, writes `line + "\n"` in a
// single `write_all`, and drops; `tests/abort_observability.rs` proves that
// shape survives the abort with no `fsync`, and proves that the obvious
// alternative does not — `trace::event` pushes onto a bounded channel drained
// by the `ttp-trace-writer` thread, which the abort never schedules again.
// So this hook calls `logging::log_trace_line` DIRECTLY and must never call
// `trace::*`. It also holds no lock: `append_line` is lock-free, so the hook
// cannot deadlock on a mutex the panicking thread was already holding.

/// Longest panic message, in characters, written to the trace record.
///
/// Panic messages are developer-authored strings, so this is not normally a
/// redaction question. But `expect(&format!(…))` can fold a runtime value into
/// one, and the trace is a file users are invited to send to the maintainer,
/// so the cap bounds the blast radius of the one case nobody audited. The
/// truncation is announced in the record — a silently shortened diagnostic is
/// the failure this whole subsystem exists to stop.
const PANIC_MSG_MAX: usize = 300;

/// Truncate to at most `max` CHARACTERS, on a char boundary, saying how much
/// was dropped. `&s[..max]` would panic here, inside a panic hook, which is an
/// abort during an abort and the least debuggable outcome available.
fn truncate_for_trace(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((idx, _)) => format!("{}… [+{} bytes truncated]", &s[..idx], s.len() - idx),
    }
}

/// Render one `app.panic` record in the on-disk trace line format.
///
/// Pure and separate from the hook so the format can be tested without a test
/// process having to panic to produce one — see the tests at the end of this
/// file, which round-trip it back through `trace_api::parse_line` so the
/// viewer and the analyser are known to be able to read what a dying process
/// wrote.
///
/// The timestamp format is spelled out here rather than borrowed from
/// `trace::now_ts`, which is private. If that format ever changes, this string
/// changes with it; `panic_record_round_trips_through_the_parser` is what
/// notices.
fn panic_trace_line(msg: &str, location: &str, thread: &str) -> String {
    trace::format_line(&trace::TraceEvent {
        ts: chrono::Local::now()
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string(),
        // Standalone: a panic is not part of one dictation, and pretending it
        // belonged to one would put a fabricated id in front of the reader.
        id: None,
        elapsed_ms: None,
        stage: "app.panic".to_string(),
        fields: serde_json::json!({
            "msg": truncate_for_trace(msg, PANIC_MSG_MAX),
            "location": location,
            "thread": thread,
        }),
    })
}

/// Install the process-wide panic hook. Called once, early, for every user.
///
/// `telemetry_active` gates ONLY the Sentry report. The local trace record and
/// the stderr print happen either way.
pub fn install_panic_hook(telemetry_active: bool) {
    install_panic_hook_with(telemetry_active, logging::log_trace_line);
}

/// The hook, with its disk sink injected.
///
/// The sink is a parameter for exactly one reason: it lets a test observe what
/// the hook writes without the test process needing to survive its own death.
/// `tests/panic_hook.rs` uses it to prove the hook is installed and fires with
/// telemetry OFF — the default, and the case that was broken.
///
/// What that test deliberately does NOT claim is that the write survives an
/// abort: a test binary unwinds, and asserting survival there would be the
/// hazard `docs/engineering-standards.md` §1.8 names — a test that passes
/// while proving nothing about the product. That half is
/// `tests/abort_observability.rs`, which runs a real aborting process against
/// the exact `open` + single `write_all` shape `logging::log_trace_line` uses.
/// Two tests, one property each, neither borrowing the other's evidence.
pub fn install_panic_hook_with(telemetry_active: bool, sink: fn(&str) -> bool) {
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let msg = payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic with non-string payload".to_string());
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        // Which thread died is half the diagnosis: the paste injection runs on
        // a `spawn_blocking` worker, the Fn timer on the macOS main thread.
        // Bound to a local first — `thread::current()` returns a value and
        // `name()` borrows from it.
        let current = std::thread::current();
        let thread = current.name().unwrap_or("<unnamed>").to_string();

        // FIRST, and for everyone: the local record. Ahead of the stderr print
        // (a packaged .app has no terminal attached) and well ahead of the
        // Sentry flush (which blocks up to two seconds and can fail), so the
        // cheapest and most reliable evidence is already on disk even if
        // nothing below this line ever runs.
        let wrote = sink(&panic_trace_line(&msg, &location, &thread));

        eprintln!("[Panic] {} at {} (thread {})", msg, location, thread);
        if !wrote {
            eprintln!("[Panic] the app.panic record did not reach ttp-trace.log");
        }

        if !telemetry_active {
            return;
        }

        // Capture the panic into Sentry BEFORE the abort kicks in. The default
        // sentry-rust panic integration cannot ship it: the OS terminates the
        // process before the SDK's drop-based flush runs.
        //
        // The event is constructed manually (instead of depending on a
        // specific internal helper in sentry::integrations::panic) so the
        // contract stays stable across sentry crate minor versions.
        //
        // Resolve the client via the current Hub rather than capturing the
        // ClientInitGuard (which is not Clone in sentry 0.42). The Hub is
        // process-global; flush() blocks up to the given timeout to ship the
        // event over HTTPS before abort.
        let hub = sentry::Hub::current();
        let event = sentry::protocol::Event {
            message: Some(format!("Rust panic: {} at {}", msg, location)),
            level: sentry::Level::Fatal,
            ..Default::default()
        };
        hub.capture_event(event);
        if let Some(client) = hub.client() {
            let _ = client.flush(Some(std::time::Duration::from_secs(2)));
        }
    }));
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use std::sync::Arc;

    // --- Sentry init (MUST be before tauri::Builder) ---
    // When telemetry is disabled (default), DSN is None and Sentry makes zero network requests.
    let dsn = telemetry::consent::get_sentry_dsn();
    let telemetry_active = dsn.is_some();

    let client = sentry::init(sentry::ClientOptions {
        dsn,
        release: sentry::release_name!(),
        environment: Some(
            if cfg!(debug_assertions) { "development" } else { "production" }.into(),
        ),
        auto_session_tracking: telemetry_active,
        send_default_pii: false,
        before_send: Some(Arc::new(|mut event| {
            telemetry::sentry::scrub_event_pii(&mut event);
            Some(event)
        })),
        before_breadcrumb: Some(Arc::new(|mut breadcrumb| {
            telemetry::sentry::scrub_breadcrumb_pii(&mut breadcrumb);
            Some(breadcrumb)
        })),
        ..Default::default()
    });

    // Panic observability, for EVERY user. See `install_panic_hook` above for
    // why this is not inside `if telemetry_active` any more, and for what the
    // hook is allowed to do before the abort takes the process.
    install_panic_hook(telemetry_active);

    // Minidump handler for native crashes (segfaults, stack overflows)
    // Only init when telemetry is active — minidump re-executes the binary
    // as a crash reporter process, which causes a duplicate app in dev mode
    let _minidump_guard = if telemetry_active {
        Some(tauri_plugin_sentry::minidump::init(&client))
    } else {
        None
    };

    // --- Tauri app (runs only in main process after minidump init) ---
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_sentry::init(&client))
        .plugin(tauri_plugin_opener::init())
        // Dragging TTP's own bundle into the System Settings privacy list —
        // see `permission_helper`.
        .plugin(tauri_plugin_drag::init())
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(move |app, _shortcut, event| {
                    shortcuts::handle_shortcut_event_public(app, event.state());
                })
                .build(),
        )
        .plugin(tauri_plugin_positioner::init())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // Restores Settings window position + size across launches.
        //
        // Tightly scoped on purpose: the default Builder saves+restores ALL
        // flags (visible, decorations, fullscreen, maximized…) for every
        // window in tauri.conf.json. On a Retina mac it stored physical
        // pixels and re-applied them as logical, growing windows 2× per
        // launch, and any drift in the persisted visibility could re-show
        // the invisible `main` shell as an empty "TTP" window after an
        // update. Filter to `settings` only, and only restore POSITION+SIZE.
        // Filename bumped to `.window-state-v2.json` so legacy stale entries
        // from v2.1.1–v2.1.5 are ignored, not migrated.
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_filter(|label| label == "settings")
                .with_state_flags(
                    tauri_plugin_window_state::StateFlags::POSITION
                        | tauri_plugin_window_state::StateFlags::SIZE,
                )
                .with_filename(".window-state-v2.json")
                .build(),
        );

    // The code of the last `ExitRequested`, for the `app.exit` line.
    let mut exit_code: Option<i32> = None;

    builder
        .manage(Mutex::new(AppState::default()))
        .manage(Mutex::new(RecordingContext::default()))
        .setup(move |app| {
            // Hand the trace writer an app handle before the first line is
            // emitted, so a viewer opened later can subscribe without the
            // writer having to learn about it mid-stream.
            trace::set_app_handle(app.handle().clone());

            // First line of every run. Without a session boundary the trace is
            // one undifferentiated stream across restarts, and "did the app
            // restart between these two dictations?" — the question you ask
            // when something recovered on its own — is unanswerable.
            trace::event(
                "app.launched",
                serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "os": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                }),
            );
            consume_self_update_marker(app.handle());
            start_background_update_checks(app.handle().clone());
            // Before anything can press the hotkey: the state machine hands
            // every start and stop to this worker.
            capture_driver::init(app.handle().clone());

            // Pay the keychain's one-time ACL evaluation now, on a blocking
            // thread nobody waits on, rather than during the first dictation
            // with the user watching an empty text field. See
            // `keychain::warm_caches`.
            tauri::async_runtime::spawn_blocking(|| {
                usage::warm_keychain_cache();
                licensing::warm_keychain_cache();
                // The third keychain account, and the only one whose read sits
                // between the user's last word and the Whisper call. It was
                // the one left uncached and unwarmed.
                credentials::warm_key_cache();
                // After the warm-up, so its two signed reads hit a warm keychain.
                cosmetics::trace_state();
            });

            // Initialize license state (loads cached license + kicks off background refresh)
            licensing::init(app.handle());

            // Sweep audio nobody will read again (>24 hours old) from both
            // audio_backups/ and recordings/: now, and then every hour, because
            // a tray app that runs for weeks never reaches its next launch.
            transcription::backup::sweep_stale_audio(app.handle(), "launch");
            // Give back the words of any dictation the previous process did
            // not finish. Before the hotkey is armed below, so every file it
            // finds belongs to a process that is gone.
            transcription::pending::recover_at_launch(app.handle());
            // Send again what Groq refused before the app closed. Delayed, so
            // the network has a moment to come up after a login.
            transcription::refused::retry_later(app.handle(), "launch", std::time::Duration::from_secs(30));
            {
                let handle = app.handle().clone();
                let spawned = std::thread::Builder::new()
                    .name("ttp-audio-sweep".into())
                    .spawn(move || loop {
                        std::thread::sleep(std::time::Duration::from_secs(60 * 60));
                        transcription::backup::sweep_stale_audio(&handle, "hourly");
                        transcription::refused::retry_later(&handle, "hourly", std::time::Duration::ZERO);
                    });
                if let Err(e) = spawned {
                    logging::log_warn(&format!("hourly audio sweep not started: {}", e));
                }
            }

            // Hide from dock — TTP is a tray-only app
            #[cfg(target_os = "macos")]
            app.set_activation_policy(ActivationPolicy::Accessory);

            // Defensive: the `main` window is a hidden shell that hosts
            // App.tsx (update checks + WhatsNew bootstrap, returns null).
            // It's marked visible=false in tauri.conf.json, but on update
            // some users have reported it briefly appearing as an empty
            // "TTP" window. Force-hide it here so no path — plugin state,
            // race, or future regression — can leave it on screen.
            if let Some(main_window) = app.get_webview_window("main") {
                let _ = main_window.hide();
            }

            // Set up system tray
            tray::setup_tray(app.handle())?;

            // Set up settings change listener for pill visibility updates
            tray::setup_settings_listener(app.handle());

            // On first launch the onboarding asks for every permission, one at
            // a time and with the drag panel. Firing the system prompts here as
            // well put macOS's own "TTP would like to control this computer"
            // dialog on top of the onboarding before it had said a word
            // (seen 2026-09-14 on the first signed build of the new flow).
            #[cfg(target_os = "macos")]
            let onboarding_pending = permissions::is_first_launch();

            // Check accessibility permission (needed for paste simulation on macOS)
            #[cfg(target_os = "macos")]
            if !onboarding_pending {
                let api_trusted = paste::check_accessibility();
                let actually_works = paste::probe_accessibility();

                if !api_trusted {
                    // Not trusted at all — prompt via the system dialog
                    paste::check_accessibility_with_prompt(true);
                    notify_accessibility_missing(app.handle());
                } else if !actually_works {
                    // Stale trust entry (common after app update) — reset and re-prompt
                    logging::log_warn(
                        "[TTP] Accessibility trust is stale after update. Resetting TCC entry.",
                    );
                    if let Err(e) = paste::reset_accessibility_tcc() {
                        logging::log_error(&format!("[TTP] Failed to reset TCC: {}", e));
                    }
                    // Small delay then re-prompt
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    paste::check_accessibility_with_prompt(true);
                    notify_accessibility_missing(app.handle());
                    use tauri_plugin_notification::NotificationExt;
                    let _ = app.notification()
                        .builder()
                        .title(crate::i18n::tr("notification.accessibilityRegrantTitle"))
                        .body(crate::i18n::tr("notification.accessibilityRegrantBody"))
                        .show();
                }
            }

            // Windows/Linux: global shortcuts through the plugin.
            #[cfg(not(target_os = "macos"))]
            shortcuts::setup_shortcuts(app.handle())?;

            // macOS: every trigger — Fn, a key, a modifier, a mouse button —
            // goes through the event tap. The plugin's Carbon hotkeys can do
            // none of the last three, so it is not used here.
            #[cfg(target_os = "macos")]
            {
                if !onboarding_pending && !fnkey::has_input_monitoring() {
                    fnkey::request_input_monitoring();
                }
                fnkey::start_fn_key_monitor(app.handle());
                let s = settings::get_settings();
                fnkey::set_trigger(0, Some(settings::store::effective_trigger(&s)));
                if s.trigger_secondary.is_some() {
                    fnkey::set_trigger(1, s.trigger_secondary);
                }
            }

            // Best-effort: clear the macOS quarantine xattr after a self-update so
            // Gatekeeper doesn't re-prompt the user. Only runs when installed in
            // /Applications (i.e. real users, never dev mode), and silently no-ops
            // if `xattr` isn't on PATH.
            //
            // We walk up from the current executable to find the actual .app
            // bundle path — previously this hardcoded "/Applications/TTP.app"
            // but the product name is "TTP by AmirKS", so the hardcoded path
            // never matched and the xattr clear was silently a no-op.
            #[cfg(target_os = "macos")]
            {
                if let Ok(exe) = std::env::current_exe() {
                    if let Some(bundle) = exe
                        .ancestors()
                        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("app"))
                    {
                        if bundle.starts_with("/Applications/") {
                            let bundle = bundle.to_path_buf();
                            // Use Tauri's runtime-attached worker pool rather
                            // than bare std::thread::spawn. The xattr call
                            // itself is sync, but spawning on Tauri's runtime
                            // means any panic/instrumentation lands inside the
                            // runtime context (sentry breadcrumbs, panic hooks)
                            // rather than on a detached thread that can't
                            // unwind cleanly when the app exits.
                            tauri::async_runtime::spawn_blocking(move || {
                                let _ = std::process::Command::new("xattr")
                                    .args(["-dr", "com.apple.quarantine"])
                                    .arg(&bundle)
                                    .output();
                            });
                        }
                    }
                }
            }

            // Pre-warm the Groq TLS connection so the first push-to-talk after
            // launch doesn't pay the full TCP+TLS handshake (~300-600ms on the
            // user's RTT). Fire-and-forget HEAD into the shared HTTP client's
            // pool — when the user records, the first real upload reuses this
            // warm connection. Placed near the end of setup so it can't block
            // any user-facing work (keychain probes, AX, tray, onboarding).
            tauri::async_runtime::spawn(async {
                let _ = http_client::shared()
                    .head("https://api.groq.com")
                    .send()
                    .await;
            });

            // Check if this is the first launch
            let is_first = permissions::is_first_launch();
            if is_first {
                // No pill at rest here any more. It used to carry a "press Fn"
                // hint during onboarding; on the 2026-09-15 fresh install it
                // sat over every window as a white rectangle, and the
                // onboarding's last step teaches the key anyway.
                // Show onboarding window (permission check flow)
                let _ = onboarding::show_onboarding(app.handle().clone());
            } else {
                // Not first launch but no Groq key (cleared, or a new
                // keychain): open Settings, which shows the key form.
                let has_groq = credentials::get_groq_api_key_internal(app.handle())
                    .map(|k| k.is_some())
                    .unwrap_or(false);

                if !has_groq {
                    let _ = settings::open_settings_window(app.handle().clone());
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Prevent app from quitting when settings/onboarding windows close
            // TTP is a tray app — it should keep running in background
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
            // A Dock tile and a ⌘-Tab entry while Settings or onboarding is
            // open, none once they are hidden (see `dock`).
            #[cfg(target_os = "macos")]
            if dock::APP_WINDOWS.contains(&window.label()) {
                match event {
                    tauri::WindowEvent::Focused(_)
                    | tauri::WindowEvent::CloseRequested { .. }
                    | tauri::WindowEvent::Destroyed => dock::sync(window.app_handle()),
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            set_groq_api_key,
            has_groq_api_key,
            delete_groq_api_key,
            validate_groq_api_key,
            recording::reveal_recordings_folder,
            cosmetics::list_sound_packs,
            cosmetics::cosmetics_unlocked,
            sounds::preview_sound_pack,
            audio_capture::list_audio_input_devices,
            get_settings,
            set_settings,
            reset_settings,
            open_settings_window,
            get_dictionary,
            add_dictionary_entry,
            delete_dictionary_entry,
            clear_dictionary,
            get_history,
            clear_history,
            replay_history_entry,
            update_shortcut_cmd,
            unregister_shortcuts_cmd,
            set_fn_key_enabled,
            get_trigger,
            set_trigger,
            get_secondary_trigger,
            set_secondary_trigger,
            start_trigger_capture,
            cancel_trigger_capture,
            trigger_key_chars,
            check_input_monitoring,
            check_input_monitoring_permission,
            request_input_monitoring_permission,
            open_input_monitoring_settings,
            open_microphone_settings,
            open_accessibility_settings,
            open_keyboard_settings,
            fn_globe_key_intercepts,
            reset_to_idle,
            restart_app_post_update,
            check_for_updates_with_channel,
            download_update_with_channel,
            mark_update_ready,
            get_build_info,
            check_microphone_permission,
            is_first_launch_cmd,
            launched_by_quiet_update,
            permissions::request_microphone_permission,
            check_accessibility_permission,
            request_accessibility_permission,
            reset_accessibility_permission,
            #[cfg(target_os = "macos")]
            permission_helper::show_permission_helper,
            #[cfg(target_os = "macos")]
            permission_helper::close_permission_helper,
            #[cfg(target_os = "macos")]
            permission_helper::permission_helper_kind,
            #[cfg(target_os = "macos")]
            permission_helper::app_bundle_path,
            show_onboarding,
            close_onboarding,
            check_whats_new,
            dismiss_whats_new,
            activate_license,
            deactivate_license,
            validate_license,
            is_pro,
            get_license_info,
            get_usage_stats,
            get_analytics_summary,
            uninstall::uninstall_app,
            logging::reveal_log_folder,
            trace_api::trace_recent_dictations,
            trace_api::trace_get_dictation,
            trace_api::trace_recent_events,
            trace_api::trace_set_live,
            trace_api::trace_status,
            problem_report::report_problem,
            trace_api::trace_ui,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(move |_, event| match event {
            tauri::RunEvent::ExitRequested { code, .. } => exit_code = code,
            // Every clean way out arrives here: tray Quit, the update
            // relaunch, uninstall, a restart from the frontend. A path that
            // names no reason is `restart` (Tauri's restart code) or `exit`
            // (anything else that ends the event loop).
            tauri::RunEvent::Exit => {
                let named = EXIT_REASON.lock().ok().and_then(|slot| *slot);
                let reason = named.unwrap_or(if exit_code == Some(tauri::RESTART_EXIT_CODE) {
                    "restart"
                } else {
                    "exit"
                });
                trace_app_exit(reason, exit_code);
            }
            _ => {}
        });
}


#[cfg(test)]
mod panic_hook_tests {
    use super::*;

    /// The record a dying process writes has to be readable by the things that
    /// read the trace. This closes the loop through the real parser rather than
    /// eyeballing the string: `trace_api::parse_line` is what the viewer and
    /// `scripts/trace_analyser` both go through, so a format that fails here is
    /// a panic record that lands on disk and is then skipped as unparseable —
    /// which would be a diagnostic that exists and cannot be read, the same
    /// silence in a different costume.
    #[test]
    fn panic_record_round_trips_through_the_parser() {
        let line = panic_trace_line("boom", "src/paste/simulate.rs:412:9", "blocking-worker");
        let ev = trace_api::parse_line(&line).expect("the panic record must parse back");

        assert_eq!(ev.stage, "app.panic");
        assert!(ev.id.is_none(), "a panic belongs to no dictation");
        assert!(ev.elapsed_ms.is_none());
        assert_eq!(ev.fields["msg"], "boom");
        assert_eq!(ev.fields["location"], "src/paste/simulate.rs:412:9");
        assert_eq!(ev.fields["thread"], "blocking-worker");
    }

    /// One record, one physical line. `logging::append_line` frames the line
    /// and its newline as a single `write_all` precisely so a record cannot
    /// share a line with another writer's; an embedded newline in the payload
    /// would defeat that from the inside, and a panic message is the one
    /// payload in this app that an author writes by hand and can easily give a
    /// newline to.
    #[test]
    fn the_record_is_a_single_line_even_when_the_message_is_not() {
        let line = panic_trace_line("first\nsecond\r\nthird", "a.rs:1:1", "main");
        assert!(
            !line.contains('\n') && !line.contains('\r'),
            "the panic record spans more than one line: {:?}",
            line
        );
        // Not lost, just escaped — serde_json renders the breaks as \n inside
        // the string, so the message survives in full and readably.
        assert!(line.contains("second"), "the message was cut at the newline: {:?}", line);
    }

    /// Truncation is bounded AND announced. A quietly shortened panic message
    /// is worse than a long one: the reader cannot tell a message that ended
    /// from a message that was cut.
    #[test]
    fn a_long_message_is_capped_and_says_so() {
        let long = "x".repeat(PANIC_MSG_MAX * 3);
        let line = panic_trace_line(&long, "a.rs:1:1", "main");
        let ev = trace_api::parse_line(&line).expect("still a valid record");
        let msg = ev.fields["msg"].as_str().expect("msg is a string");
        assert!(msg.starts_with(&"x".repeat(PANIC_MSG_MAX)));
        assert!(
            msg.contains("truncated"),
            "the cap must be visible in the record: {:?}",
            msg
        );
        assert!(msg.len() < long.len());
    }

    /// The cap counts characters, and `&s[..n]` on a multi-byte boundary
    /// panics. Panicking inside the panic hook is an abort during an abort,
    /// and the app's whole corpus is French.
    #[test]
    fn truncation_never_splits_a_multibyte_character() {
        let accented = "é".repeat(PANIC_MSG_MAX * 2);
        let out = truncate_for_trace(&accented, PANIC_MSG_MAX);
        assert!(out.starts_with(&"é".repeat(PANIC_MSG_MAX)));
        // And a string exactly at the cap is left completely alone.
        let exact = "é".repeat(PANIC_MSG_MAX);
        assert_eq!(truncate_for_trace(&exact, PANIC_MSG_MAX), exact);
    }
}
