// TTP - Talk To Paste
// In-house cpal-based microphone capture.
//
// Replaces `tauri-plugin-mic-recorder` v2, which had three structural defects
// that caused 11/12 recordings on the user's machine to produce 68-byte WAV
// files (header only, zero audio samples):
//
//   1. Audio callback used `try_lock()` and silently dropped any sample
//      batch that hit lock contention (commands.rs:277).
//   2. `write_sample(...).ok()` swallowed every hound write error
//      (commands.rs:281).
//   3. `err_fn = |e| eprintln!()` — fatal cpal stream errors were logged to
//      stderr and never surfaced to the user (commands.rs:145).
//
// Plus the plugin built every cpal stream WITHOUT first checking macOS
// microphone permission, so on the very common "permission silently revoked
// after an unsigned-app update" path, the user got a successful start, an
// empty WAV at stop, and a generic "Transcription failed" pill downstream.
//
// This module:
//   - Pre-flights AVCaptureDevice authorization status before building the
//     stream (returns the existing `error.microphone_permission_denied` pill
//     instead of a silent failure).
//   - Uses blocking `lock()` in the audio callback — contention is bounded
//     to one short `take()` in stop_recording, so blocking briefly is
//     correct and never loses samples.
//   - Propagates cpal stream errors to the frontend via the existing
//     `audio-stream-error` event (already wired in useRecordingControl.ts).
//   - Counts samples written via an `AtomicU64` so the pipeline can short-
//     circuit on truly-empty recordings without re-reading the WAV.

use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, LazyLock, Mutex,
};

use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, Sample, Stream,
};
use hound::{SampleFormat, WavSpec, WavWriter};
use tauri::{command, AppHandle, Emitter, Manager};

use crate::logging::{log_error, log_info, log_warn};

/// cpal::Stream isn't Send on macOS (CoreAudio limitation). We only ever
/// touch the stream from the Tauri command thread — building it in start
/// and dropping it in stop — and the underlying CoreAudio callback runs on
/// its own thread regardless. Mirrors the upstream plugin's wrapper.
struct SafeStream(Stream);
unsafe impl Send for SafeStream {}
unsafe impl Sync for SafeStream {}

/// Public payload type for `list_audio_input_devices`. Field order is
/// preserved for JSON serialisation so the renderer can render a dropdown
/// directly from the response.
#[derive(serde::Serialize)]
pub struct AudioInputDeviceInfo {
    /// Device name as cpal reports it. Used as the key the user persists in
    /// Settings.audio_device_name. Stable enough across reboots for our
    /// purposes (CoreAudio renames are rare and the fallback handles them).
    pub name: String,
    /// Whether this device is the OS-level default input. The UI shows a
    /// "(default)" suffix so a user who picked "default" intentionally
    /// can see which physical device that resolves to.
    pub is_default: bool,
}

/// Enumerate every cpal input device on the system. Skips devices whose
/// `name()` call errors (rare; usually means the device was unplugged
/// between enumeration and the name() lookup).
///
/// Async, and so off the main thread. A synchronous command runs on the main
/// thread, and on a Mac that has not granted the microphone the CoreAudio
/// query raises the system prompt and blocks until it is answered: on the
/// 2026-09-15 fresh install the hidden Settings window asked at launch and
/// froze every TTP window for 22 s — the onboarding showed blank with a
/// spinning cursor. Settings also no longer asks before the grant.
#[command]
pub async fn list_audio_input_devices() -> Result<Vec<AudioInputDeviceInfo>, String> {
    tauri::async_runtime::spawn_blocking(enumerate_input_devices)
        .await
        .map_err(|e| format!("Failed to list input devices: {}", e))?
}

fn enumerate_input_devices() -> Result<Vec<AudioInputDeviceInfo>, String> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| device_name(&d));

    let mut out = Vec::new();
    let devices = host
        .input_devices()
        .map_err(|e| format!("Failed to list input devices: {}", e))?;
    for device in devices {
        if let Some(name) = device_name(&device) {
            let is_default = default_name.as_deref() == Some(name.as_str());
            out.push(AudioInputDeviceInfo { name, is_default });
        }
    }
    Ok(out)
}

/// Resolve the cpal input device to record from, and say why.
///
/// A device the user picked in Settings wins, matched by name; when it is not
/// connected (AirPods put away since) the default stands in. With no pick,
/// `input_route` decides: the OS default, unless that is a Bluetooth headset
/// and the Mac has a microphone of its own — see that module for why.
fn resolve_input_device(
    host: &cpal::Host,
    preferred_name: &Option<String>,
) -> Result<(cpal::Device, crate::input_route::Route), String> {
    use crate::input_route::Route;
    let pinned = preferred_name.as_deref().filter(|s| !s.is_empty());
    let route = if let Some(name) = pinned {
        if let Some(device) = input_device_named(host, name) {
            return Ok((device, Route::Pinned));
        }
        log_info(&format!(
            "[AudioCapture] preferred input device '{}' not found, falling back to default",
            name
        ));
        Route::PinnedMissing
    } else {
        let scene = crate::input_route::scene();
        match crate::input_route::choose(&scene) {
            (route, Some(name)) => match input_device_named(host, name) {
                Some(device) => return Ok((device, route)),
                None => {
                    // CoreAudio named a built-in microphone cpal cannot find.
                    // Recording from the headset is the old behaviour, so say
                    // so and carry on.
                    crate::trace::degraded(
                        "capture.input_route",
                        serde_json::json!({ "wanted": name, "error": "not in cpal's device list" }),
                    );
                    Route::SystemDefault
                }
            },
            (route, None) => route,
        }
    };
    host.default_input_device()
        .map(|d| (d, route))
        .ok_or_else(|| "No default input device available".to_string())
}

/// The device's name as CoreAudio reports it — the key Settings persists.
///
/// cpal 0.17 deprecated `name()` for `description()`; the name inside is the
/// same string, so a device saved under 0.15 still matches.
fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
}

fn input_device_named(host: &cpal::Host, name: &str) -> Option<cpal::Device> {
    host.input_devices()
        .ok()?
        .find(|device| device_name(device).as_deref() == Some(name))
}

/// Name of the input device that served the most recent recording.
///
/// The transcription pipeline reads this when a capture comes back as
/// digital silence. "Every sample was zero" has at least two very different
/// causes — a Bluetooth headset that connected but never streamed, versus a
/// revoked microphone permission or another process holding the device — and
/// the device name is what separates them. Without it, both land in the trace
/// as an identical `dead_capture` line and the user is back to guessing.
static LAST_CAPTURE_DEVICE: Mutex<Option<String>> = Mutex::new(None);

/// The OS-default input when the most recent recording started, so the stop
/// can tell whether it moved while the user was talking.
static DEFAULT_AT_START: Mutex<Option<String>> = Mutex::new(None);

/// The input device used for the most recent recording, if one has run.
pub fn last_capture_device() -> Option<String> {
    LAST_CAPTURE_DEVICE.lock().ok().and_then(|g| g.clone())
}

/// Name of the current OS-default input device, or `None` if there isn't one.
///
/// Read again at stop so a device that changed mid-recording is visible:
/// AirPods connecting (or going to sleep) while the user is talking moves the
/// default out from under an already-open stream.
fn current_default_input_name() -> Option<String> {
    cpal::default_host()
        .default_input_device()
        .and_then(|d| device_name(&d))
}

type WavWriterHandle = Arc<Mutex<Option<WavWriter<std::io::BufWriter<std::fs::File>>>>>;

struct RecordingState {
    stream: Option<SafeStream>,
    writer: WavWriterHandle,
    save_path: PathBuf,
    samples_written: Arc<AtomicU64>,
    /// When the stream started playing, and how many samples per second it
    /// delivers (rate × channels): enough to know when the audio up to the
    /// key release has all arrived. See `drain_complete`.
    started_at: std::time::Instant,
    samples_per_sec: u64,
    /// The press (`AppState::press`) this capture serves. A stream error is
    /// matched against it, so it can only ever close its own capture.
    press: u64,
}

/// Longest the stop waits for late audio — the old fixed drain.
const DRAIN_MAX_MS: u64 = 400;
/// Audio past the release that is still kept, for a last syllable that
/// trails the key.
const DRAIN_MARGIN_MS: u64 = 30;
const DRAIN_POLL_MS: u64 = 5;

/// Whether the capture already holds every sample up to `captured_for` (from
/// stream start to key release) plus the margin.
///
/// The stop used to sleep a fixed 400 ms on every platform — a Windows fix
/// (WASAPI held ~150 ms of input) that cost each Mac dictation 0.42 s of
/// nothing: 23 of 23 dictations on 2026-09-15 spent 414–442 ms there, a
/// fifth of the whole wait between releasing the key and seeing text. Now
/// the stop waits only until the audio that was spoken has arrived, never
/// longer than the old drain.
pub(crate) fn drain_complete(samples: u64, captured_for: std::time::Duration, samples_per_sec: u64) -> bool {
    let needed = (captured_for + std::time::Duration::from_millis(DRAIN_MARGIN_MS)).as_secs_f64()
        * samples_per_sec as f64;
    samples as f64 >= needed
}

static STATE: LazyLock<Mutex<Option<RecordingState>>> = LazyLock::new(|| Mutex::new(None));

/// Starting a capture is not instant: it checks microphone authorisation,
/// resolves the device, queries its config and creates a WAV writer, and on
/// Bluetooth that can take most of a second. `stop_recording` waits 400 ms for
/// the driver to drain and then takes STATE, so a short enough tap has the two
/// crossing in mid-air.
///
/// Observed 2026-08-30, a 60 ms tap:
///
/// ```text
/// .386 press    → Recording
/// .446 release  → Processing
/// .852 capture.stop_failed "No recording in progress"
/// .930 capture.start                     ← start finishes after the stop
/// ```
///
/// The recording was lost, which is bad, and the stream was left running with
/// nobody holding a handle to stop it, which is worse: the microphone stayed
/// live for 10 h 57 m, until the next launch. For an app whose pitch is that
/// your voice does not leave your machine, a hot mic nobody asked for is the
/// one bug that must not exist.
///
/// Two halves close it, and both are needed:
///
///   * **This one.** `stop_recording` waits for an in-flight start before
///     concluding it has nothing to stop, so the recording survives rather
///     than merely not leaking. It is the good outcome, and it is a timing
///     guess: it only helps when the start had already begun.
///   * **`crate::capture_arbiter`.** A start that has built a stream asks
///     permission before publishing it, and the `Idle` transition reclaims
///     anything still live. That half has no clock in it and cannot be
///     defeated by a late poll, a slow device, or a second press — see the
///     three holes named in that module's header.
///
/// Whether a start is in flight now lives in the arbiter, so one fact has one
/// home and the two halves cannot disagree about it.

/// How long `stop_recording` will wait for an in-flight start to publish.
///
/// Generous, because the alternative to waiting is the orphaned stream above.
/// It only ever elapses in full when a start genuinely failed, and the
/// existing "No recording in progress" path then handles it as before.
const START_SETTLE_TIMEOUT_MS: u64 = 3_000;
const START_SETTLE_POLL_MS: u64 = 20;

/// Most recent RMS level computed inside the audio callback, stored as the
/// bit-pattern of an `f32` in [0.0, 1.0].
///
/// Why this exists: before v3.1 the pill waveform was driven by a SECOND cpal
/// input stream owned by `audio_monitor`, opened in parallel with the WAV-
/// writing stream. CoreAudio (and several WASAPI drivers) silently downgrade
/// or fail the second `default_input_device()` open when the same device is
/// already in use by the same process — the symptom was an intermittent
/// "recording silently captured nothing" failure that the audit flagged as
/// high.
///
/// The fix: compute RMS inside the existing WAV-writing callback (one float
/// loop per buffer, negligible vs the WAV write itself), publish via this
/// atomic, and have `audio_monitor` poll the bucket on a 30fps tick instead
/// of owning its own cpal stream.
static RMS_BUCKET: AtomicU32 = AtomicU32::new(0u32);

/// Read the current RMS level (in [0.0, 1.0]) for the pill visualisation.
/// Returns 0.0 when no capture is in progress (the bucket is reset on every
/// start_recording, so a stale level can't leak across sessions).
pub fn current_rms() -> f32 {
    f32::from_bits(RMS_BUCKET.load(Ordering::Relaxed))
}

/// Whether any non-zero audio has arrived since the current capture began.
static SIGNAL_SEEN: AtomicBool = AtomicBool::new(false);

/// Wall-clock ms at which the current capture began. Zero when idle.
static CAPTURE_STARTED_MS: AtomicU64 = AtomicU64::new(0);

/// Samples a single capture may write before the callback stops writing.
///
/// A backstop, not the limit. `audio_monitor::MAX_RECORDING_SECS` is the
/// limit, and it works through the state machine: it stops a recording the
/// app knows about. The 2026-08-30 capture was one it did not know about —
/// published after the app had already gone Idle — so nothing watching
/// Recording ever saw it, and it wrote 7.2 GB to `recordings/` over eleven
/// hours. This check lives in the callback, which every sample passes through
/// whoever does or does not own the stream.
///
/// Set per capture from the device's rate and channel count. Zero means no
/// capture has set one, and nothing is capped.
static SAMPLE_LIMIT: AtomicU64 = AtomicU64::new(0);

/// Latched by the callback when it refuses a buffer for [`SAMPLE_LIMIT`].
/// The callback cannot write a trace line, so whichever path closes the
/// capture reports it as `sample_cap_hit`.
static SAMPLE_CAP_HIT: AtomicBool = AtomicBool::new(false);

/// How far above the monitor's cap the backstop sits, as a multiple of it.
///
/// Three, not one, so the backstop can never cut a recording the monitor was
/// about to end cleanly. The margin is not decorative: the 2026-08-30 file
/// holds 20.9 hours of audio at its header's rate for 10.95 hours of wall
/// time, so a device can deliver samples at twice its nominal rate, and a
/// factor of two would have raced the monitor on exactly that device.
const SAMPLE_CAP_FACTOR: u64 = 3;

fn sample_limit_for(rate: u32, channels: u16) -> u64 {
    rate as u64 * channels as u64 * crate::audio_monitor::MAX_RECORDING_SECS * SAMPLE_CAP_FACTOR
}

/// How long a capture may deliver nothing but zeros before we say so.
///
/// A Bluetooth device that is still handing itself over from a phone needs
/// about a second, and interrupting that would be worse than useless. But
/// there is no honest reading of two seconds of pure digital silence other
/// than "this microphone is not going to produce anything", and on
/// 2026-08-30 that state lasted **twenty-one seconds** while the user talked:
/// 503520 samples at 24 kHz, every one of them zero, discovered only after
/// they let go of the key.
///
/// Telling them at second two costs one interrupted sentence. Not telling
/// them costs the whole thing, and the trust that the app was listening.
const DEAD_INPUT_GRACE_MS: u64 = 2_000;

/// How long the current capture has been delivering pure silence, if it has
/// passed the grace period and nothing has arrived at all.
///
/// `None` while idle, inside the grace window, or once any signal has been
/// seen — so a recording that starts slowly and then works never reports.
pub fn dead_input_elapsed_ms() -> Option<u64> {
    if SIGNAL_SEEN.load(Ordering::Relaxed) {
        return None;
    }
    let started = CAPTURE_STARTED_MS.load(Ordering::Relaxed);
    if started == 0 {
        return None;
    }
    let elapsed = now_ms().saturating_sub(started);
    (elapsed >= DEAD_INPUT_GRACE_MS).then_some(elapsed)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn store_rms(value: f32) {
    if value > 0.0 {
        SIGNAL_SEEN.store(true, Ordering::Relaxed);
    }
    // Clamp to a sane range so a freakishly loud sample can't break the
    // pill's transform-based animation.
    let clamped = value.clamp(0.0, 4.0);
    RMS_BUCKET.store(clamped.to_bits(), Ordering::Relaxed);
}

fn reset_rms() {
    RMS_BUCKET.store(0u32, Ordering::Relaxed);
}

/// Arm dead-input detection for a capture that is about to begin.
fn arm_dead_input_watch() {
    SIGNAL_SEEN.store(false, Ordering::Relaxed);
    CAPTURE_STARTED_MS.store(now_ms(), Ordering::Relaxed);
}

/// Disarm it. Called on stop so an idle app never reports a dead input.
fn disarm_dead_input_watch() {
    CAPTURE_STARTED_MS.store(0, Ordering::Relaxed);
    SIGNAL_SEEN.store(false, Ordering::Relaxed);
}

fn rms_from_i8(data: &[i8]) -> f32 {
    if data.is_empty() { return 0.0; }
    let sum: f32 = data.iter().map(|&s| {
        let f = s as f32 / 128.0;
        f * f
    }).sum();
    (sum / data.len() as f32).sqrt()
}

fn rms_from_i16(data: &[i16]) -> f32 {
    if data.is_empty() { return 0.0; }
    let sum: f32 = data.iter().map(|&s| {
        let f = s as f32 / 32_768.0;
        f * f
    }).sum();
    (sum / data.len() as f32).sqrt()
}

fn rms_from_i32(data: &[i32]) -> f32 {
    if data.is_empty() { return 0.0; }
    let sum: f32 = data.iter().map(|&s| {
        let f = s as f32 / 2_147_483_648.0;
        f * f
    }).sum();
    (sum / data.len() as f32).sqrt()
}

fn rms_from_f32(data: &[f32]) -> f32 {
    if data.is_empty() { return 0.0; }
    let sum: f32 = data.iter().map(|s| s * s).sum();
    (sum / data.len() as f32).sqrt()
}

#[cfg(test)]
mod rms_tests {
    use super::*;

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 0.001
    }

    /// Serialises the two tests that mutate the process-global RMS bucket.
    ///
    /// `store_rms` / `current_rms` / `reset_rms` operate on one `AtomicU32`
    /// shared by the whole process. Two tests writing it concurrently under
    /// the default parallel runner clobber each other: measured failing about
    /// one run in three with just those two tests selected. It was latent
    /// before — the suite happened not to schedule them together — which is
    /// exactly the shape of flake that gets re-run until it passes and then
    /// believed.
    static BUCKET: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn empty_buffers_return_zero() {
        assert_eq!(rms_from_f32(&[]), 0.0);
        assert_eq!(rms_from_i16(&[]), 0.0);
        assert_eq!(rms_from_i32(&[]), 0.0);
        assert_eq!(rms_from_i8(&[]), 0.0);
    }

    #[test]
    fn silence_returns_zero() {
        let zeros = vec![0.0f32; 1024];
        assert_eq!(rms_from_f32(&zeros), 0.0);
    }

    #[test]
    fn dc_offset_returns_magnitude() {
        // RMS of a constant signal is just its absolute value.
        let const_half = vec![0.5f32; 100];
        assert!(approx(rms_from_f32(&const_half), 0.5));
    }

    #[test]
    fn f32_full_scale_alternating_sample_returns_one() {
        // Square wave at full-scale: every sample is ±1. RMS = 1.0.
        let mut wave = Vec::with_capacity(100);
        for i in 0..100 { wave.push(if i % 2 == 0 { 1.0 } else { -1.0 }); }
        assert!(approx(rms_from_f32(&wave), 1.0));
    }

    #[test]
    fn i16_full_scale_alternating_sample_returns_near_one() {
        let mut wave: Vec<i16> = Vec::with_capacity(100);
        for i in 0..100 {
            wave.push(if i % 2 == 0 { 32_767 } else { -32_768 });
        }
        // Normalization divides by 32 768 — full scale lands at ~1.0.
        assert!(rms_from_i16(&wave) > 0.999);
        assert!(rms_from_i16(&wave) <= 1.001);
    }

    #[test]
    fn i8_normalization_uses_128() {
        // Constant +64 should normalize to 64/128 = 0.5.
        let buf = vec![64i8; 32];
        assert!(approx(rms_from_i8(&buf), 0.5));
    }

    #[test]
    fn store_and_read_rms_round_trip() {
        let _guard = BUCKET.lock().unwrap_or_else(|e| e.into_inner());
        store_rms(0.42);
        assert!(approx(current_rms(), 0.42));
        reset_rms();
        assert_eq!(current_rms(), 0.0);
    }

    #[test]
    fn store_rms_clamps_obnoxious_values() {
        let _guard = BUCKET.lock().unwrap_or_else(|e| e.into_inner());
        store_rms(99.0);
        // Clamp ceiling is 4.0 — anything higher gets pinned.
        assert!(current_rms() <= 4.0);
        store_rms(-1.0);
        // Negative inputs clamp to 0.0 (the floor).
        assert_eq!(current_rms(), 0.0);
        reset_rms();
    }
}

/// Start capturing microphone input to a fresh WAV file in the app data dir.
///
/// Pre-flights microphone permission and rejects with a stable error string
/// (containing "permission") so the frontend's existing handler maps it to
/// the `error.microphone_permission_denied` pill.
/// Begin capturing audio.
///
/// A thin wrapper around [`start_recording_inner`] whose only job is to make
/// failure observable. The inner function has nine early exits — a poisoned
/// lock, two microphone-permission states, device config, WAV writer, stream
/// build — and every one of them means the user pressed the hotkey, spoke,
/// and got nothing. Tracing them individually would leave the next one added
/// untraced by default; tracing the boundary cannot miss any.
pub async fn start_recording<R: tauri::Runtime>(
    app: AppHandle<R>,
    pending: PendingStart,
) -> Result<(), String> {
    let result = start_recording_inner(app, pending).await;
    if let Err(ref e) = result {
        log_error(&format!("[AudioCapture] start_recording failed: {}", e));
        crate::trace::event("capture.start_failed", serde_json::json!({ "error": e }));
    }
    result
}

/// A start registered with the arbiter, not yet run.
///
/// `capture_driver` registers it when it reads the Start command, in queue
/// order, and only then hands it to a thread. So the Stop queued behind it
/// always sees a start in flight, however late that thread gets to run: the
/// arbiter's first hole (a start dispatched but not yet polled) is closed by
/// construction. Dropping it releases the arbiter, however the start ends,
/// including when it never runs at all.
pub(crate) struct PendingStart {
    ticket: crate::capture_arbiter::StartTicket,
    press: u64,
    // Released by the publish decision itself (`publish_and_end`), or here.
    _guard: StartingGuard,
}

pub(crate) fn register_start(press: u64) -> PendingStart {
    let ticket = crate::capture_arbiter::ARBITER.begin_start_for(press);
    PendingStart { ticket, press, _guard: StartingGuard { ticket, armed: true } }
}

async fn start_recording_inner<R: tauri::Runtime>(
    app: AppHandle<R>,
    mut pending: PendingStart,
) -> Result<(), String> {
    // Released on every exit path below — including the nine `?` ones — when
    // `pending` drops, so a failed start can never wedge a subsequent stop.
    // The ticket carries the generation of the press this start belongs to.
    let ticket = pending.ticket;
    let press = pending.press;
    // How long this start takes to get from "dispatched" to "stream built".
    // The whole race is a function of that number, and it was never recorded.
    let start_span = crate::trace::Span::start();
    // 1. Self-heal a stale STATE.
    //
    // Spam clicks on the tray button used to leave a "phantom" cpal stream
    // parked in STATE after a race between an in-flight start_recording
    // IPC and an early stop_recording / reset_to_idle from the JS side. The
    // next start would then return "recording_already_in_progress" forever
    // until the user restarted the app. Instead of failing, we close the
    // stale capture, delete its WAV, and proceed with a fresh start.
    //
    // The WAV used to be left behind, under a comment promising that the
    // backup cleanup pass would sweep it. That pass only looked in
    // `audio_backups/`, so this is how the eleven-hour capture of 2026-08-30
    // came to sit in `recordings/` as a 7.2 GB file until 2026-09-11.
    let stale = {
        let mut state = STATE.lock().map_err(|e| format!("state lock poisoned: {}", e))?;
        let stale = state.take();
        if stale.is_some() {
            // The arbiter believed a capture was live. It was, and we are
            // closing it — so say so while STATE is still held, or the Idle
            // backstop could find nothing where it expected something and
            // report a disagreement that is really this line.
            crate::capture_arbiter::ARBITER.mark_reclaimed();
        }
        stale
    };
    if let Some(stale) = stale {
        log_warn(&format!(
            "[AudioCapture] start_recording: dropping stale STATE for {} (samples written: {})",
            stale.save_path.display(),
            stale.samples_written.load(Ordering::Relaxed)
        ));
        // Read before this start re-arms it for the new capture.
        let sample_cap_hit = SAMPLE_CAP_HIT.load(Ordering::SeqCst);
        let discarded = close_and_discard(stale, "stale_dropped");
        // A stale capture reaching here means a previous cycle ended with
        // the microphone still open. It used to leave a `log_warn` in a
        // file that is filtered to Warn in release and read by nobody.
        crate::trace::event(
            "capture.stale_dropped",
            serde_json::json!({
                "samples": discarded.samples,
                "wav_finalised": discarded.finalised,
                "wav_deleted": discarded.deleted,
                "sample_cap_hit": sample_cap_hit,
            }),
        );
    }
    reset_rms();

    // 2. Pre-flight mic permission. On macOS an unsigned-app update can
    //    silently flip the user from Authorized → NotDetermined; cpal will
    //    still build a stream but the callback never fires. We catch that
    //    here so the user gets a clear pill instead of an empty WAV.
    #[cfg(target_os = "macos")]
    {
        use crate::permissions::{check_microphone_permission_impl, PermissionStatus};
        match check_microphone_permission_impl() {
            PermissionStatus::Granted => { /* good */ }
            PermissionStatus::Denied => {
                log_error("Mic permission denied - cannot start recording");
                return Err("error.microphone_permission_denied".to_string());
            }
            PermissionStatus::Undetermined => {
                log_error("Mic permission undetermined - start blocked until user grants");
                return Err("error.microphone_permission_undetermined".to_string());
            }
        }
    }

    // 3. Resolve device + config. If the user picked an explicit input
    //    device in Settings, look it up by name and fall back to the system
    //    default if it isn't present (e.g. AirPods got disconnected since
    //    the user set the preference). Without the fallback, a missing
    //    device would surface as a generic "no device available" error
    //    that the user wouldn't know how to fix.
    let host = cpal::default_host();
    let (device, route) = resolve_input_device(&host, &crate::settings::get_settings().audio_device_name)?;
    let supported_config = device
        .default_input_config()
        .map_err(|e| format!("No default input config: {}", e))?;
    let config = supported_config.clone();

    // 4. Build the output WAV path and open the writer.
    let save_path = build_save_path(&app)?;
    let spec = wav_spec_from_config(&supported_config);
    let writer_handle: WavWriterHandle = Arc::new(Mutex::new(Some(
        WavWriter::create(&save_path, spec)
            .map_err(|e| format!("Failed to create WAV writer: {}", e))?,
    )));

    let device_name = device_name(&device).unwrap_or_else(|| "<unknown>".into());
    let preferred = crate::settings::get_settings().audio_device_name;
    let default_name = current_default_input_name();

    log_info(&format!(
        "[AudioCapture] starting: device={:?} rate={} ch={} fmt={:?} → {}",
        device_name,
        config.sample_rate(),
        config.channels(),
        config.sample_format(),
        save_path.display()
    ));

    if let Ok(mut slot) = LAST_CAPTURE_DEVICE.lock() {
        *slot = Some(device_name.clone());
    }
    if let Ok(mut slot) = DEFAULT_AT_START.lock() {
        *slot = default_name.clone();
    }

    let sample_limit = sample_limit_for(config.sample_rate(), config.channels());

    crate::trace::event(
        "capture.start",
        serde_json::json!({
            "device": device_name,
            "is_os_default": default_name.as_deref() == Some(device_name.as_str()),
            "preferred": preferred,
            // Why this device: pinned, the OS default, or the Mac's own
            // microphone standing in for a Bluetooth headset.
            "route": route.slug(),
            "rate": config.sample_rate(),
            "channels": config.channels(),
            "format": format!("{:?}", config.sample_format()),
            "sample_limit": sample_limit,
            // Permission check, device lookup and default config, from the
            // start of this function. Most of a slow start, or none of it.
            "resolve_ms": start_span.ms(),
        }),
    );

    // 5. Build the cpal input stream. Cloned handles go into the callback;
    //    err_fn forwards to the frontend (and Sentry breadcrumbs).
    let samples_written = Arc::new(AtomicU64::new(0));
    // Reset the RMS bucket so the pill doesn't briefly mirror the previous
    // session's last sample on session start.
    reset_rms();
    arm_dead_input_watch();
    // Armed before the stream exists, so the callback never runs uncapped.
    SAMPLE_LIMIT.store(sample_limit, Ordering::SeqCst);
    SAMPLE_CAP_HIT.store(false, Ordering::SeqCst);
    crate::mic_release::note_stream_built();
    let first_try = build_and_play(&device, &supported_config, &writer_handle, &samples_written, &app, press);
    // The device refused the configuration it reported as its default. On
    // 2026-12-05 the Mac's own microphone did that four times in two hours,
    // across a relaunch: `build_input_stream(f32): The requested stream
    // configuration is not supported by the device.` Nothing was retried and
    // nothing said what the device would have accepted. Now the refusal names
    // the device's supported configurations, and up to two of them are tried.
    let (stream, config) = match first_try {
        Ok(stream) => (stream, config),
        Err(refused) => {
            // Armed above for a stream that never ran: left armed, it fired
            // `capture.dead_input_detected` at the next press, timed from
            // this failure (2026-12-05: 2.4 s, then 101 minutes).
            disarm_dead_input_watch();
            let ranges: Vec<ConfigRange> = device
                .supported_input_configs()
                .map(|it| it.map(|r| ConfigRange::from_cpal(&r)).collect())
                .unwrap_or_default();
            let tried = ConfigChoice::of(&supported_config);
            let candidates = fallback_configs(&tried, &ranges);
            crate::trace::event(
                "capture.config_refused",
                serde_json::json!({
                    "device": device_name,
                    "error": refused,
                    "tried": tried.slug(),
                    "supported": ranges.iter().map(ConfigRange::slug).collect::<Vec<_>>(),
                    "candidates": candidates.iter().map(ConfigChoice::slug).collect::<Vec<_>>(),
                }),
            );
            let mut rescued = None;
            for choice in candidates {
                let Some(alt) = choice.to_cpal(&device) else { continue };
                // The refused attempt's writer still holds the file; replace
                // it with one whose header matches the new configuration.
                let Ok(writer) = WavWriter::create(&save_path, wav_spec_from_config(&alt)) else {
                    continue;
                };
                if let Ok(mut slot) = writer_handle.lock() {
                    *slot = Some(writer);
                }
                SAMPLE_LIMIT.store(sample_limit_for(alt.sample_rate(), alt.channels()), Ordering::SeqCst);
                arm_dead_input_watch();
                crate::mic_release::note_stream_built();
                match build_and_play(&device, &alt, &writer_handle, &samples_written, &app, press) {
                    Ok(stream) => {
                        crate::trace::event(
                            "capture.config_fallback",
                            serde_json::json!({ "device": device_name, "using": choice.slug() }),
                        );
                        rescued = Some((stream, alt));
                        break;
                    }
                    Err(e) => {
                        disarm_dead_input_watch();
                        log_warn(&format!("[AudioCapture] fallback {} refused too: {}", choice.slug(), e));
                    }
                }
            }
            match rescued {
                Some(found) => found,
                None => {
                    // The writer made an empty file before the first build.
                    if let Ok(mut slot) = writer_handle.lock() {
                        if let Some(w) = slot.take() {
                            let _ = w.finalize();
                        }
                    }
                    let _ = std::fs::remove_file(&save_path);
                    return Err(refused);
                }
            }
        }
    };
    let started_at = std::time::Instant::now();
    let samples_per_sec = config.sample_rate() as u64 * config.channels() as u64;
    // Words spoken before this instant are not in the recording. A start of
    // 12 s (2026-11-22) and 5 s (2026-12-02) went unexplained because nothing
    // said which call took the time; `capture.start.resolve_ms` covers the
    // lookup, this covers building and starting the stream.
    let total_ms = start_span.ms();
    if total_ms >= 1_000 {
        crate::trace::event(
            "capture.start_slow",
            serde_json::json!({ "total_ms": total_ms, "device": device_name }),
        );
    }

    // 6. Ask permission, then stash everything in shared state for
    //    stop_recording to pick up.
    //
    //    The question and the publish share one critical section, so the
    //    answer cannot be overtaken by the `take()` in `stop_recording_inner`
    //    between deciding and acting.
    let mut state = STATE.lock().map_err(|e| format!("state lock poisoned: {}", e))?;
    let decision = crate::capture_arbiter::ARBITER.publish_and_end(ticket);
    pending._guard.armed = false;
    if let crate::capture_arbiter::Publish::Refuse(reason) = decision {
        drop(state);
        // The stream is already playing. Dropping it closes the callback —
        // this is the microphone going off, and it must happen before we
        // return.
        drop(stream);
        crate::mic_release::verify_after_drop("orphan_prevented");
        // Superseded: a newer press's capture may be live by now, and the
        // level meter and dead-input watch are its.
        if reason != crate::capture_arbiter::Refusal::Superseded {
            reset_rms();
            disarm_dead_input_watch();
        }
        if let Ok(mut w) = writer_handle.lock() {
            if let Some(writer) = w.take() {
                let _ = writer.finalize();
            }
        }
        let _ = std::fs::remove_file(&save_path);
        log_warn(&format!(
            "[AudioCapture] refusing to publish a capture nobody is waiting for ({})",
            reason.slug()
        ));
        crate::trace::event(
            "capture.orphan_prevented",
            serde_json::json!({
                "reason": reason.slug(),
                "device": device_name,
                // How long this start took to build a stream. The 2026-08-30
                // incident took 544 ms; a number much larger than that is the
                // next question to ask.
                "build_ms": start_span.ms(),
            }),
        );
        // `Ok`, not `Err`, and the distinction is the point.
        //
        // Returning an error here would route through the frontend's
        // `handleStartRecording` catch, which renders a red pill. But nothing
        // has gone wrong from the user's seat: they tapped, they let go, the
        // app went Idle, and the only thing that happened is that a stream
        // arriving too late was thrown away instead of being left on. A pill
        // would be the app apologising for having done the right thing.
        //
        // The failure is not being swallowed — `capture.orphan_prevented`
        // above is the record, and it names the reason, the device and how
        // long the start took. What is deliberately unchanged is the user's
        // experience of an abandoned press.
        return Ok(());
    }
    // Read the screen now, while the app the user is dictating into still has
    // focus. Its own thread: the key press never waits on a slow app.
    let settings = crate::settings::get_settings();
    if settings.ai_polish_enabled && settings.screen_context_enabled {
        crate::screen_context::spawn_capture(save_path.clone());
    }
    *state = Some(RecordingState {
        stream: Some(SafeStream(stream)),
        writer: writer_handle,
        save_path,
        samples_written,
        started_at,
        samples_per_sec,
        press,
    });
    Ok(())
}

/// Tells the arbiter the start has returned, however it returned.
///
/// A plain call at the end of the function would be skipped by every `?` in
/// it, and there are nine — leaving `stop_recording` waiting three seconds for
/// a start that already failed.
struct StartingGuard {
    ticket: crate::capture_arbiter::StartTicket,
    armed: bool,
}

impl Drop for StartingGuard {
    fn drop(&mut self) {
        if self.armed {
            crate::capture_arbiter::ARBITER.end_start_of(self.ticket);
        }
    }
}

/// Tells the arbiter the stop has returned, and whether it found anything.
///
/// `found` starts `false` — the "No recording in progress" arm — and is set
/// the moment the stop takes ownership of a capture, so every early return in
/// between still reports the truth.
struct StoppingGuard {
    found: std::cell::Cell<bool>,
}

impl StoppingGuard {
    fn begin() -> Self {
        crate::capture_arbiter::ARBITER.begin_stop();
        Self { found: std::cell::Cell::new(false) }
    }

    fn took_capture(&self) {
        self.found.set(true);
    }
}

impl Drop for StoppingGuard {
    fn drop(&mut self) {
        crate::capture_arbiter::ARBITER.end_stop(self.found.get());
    }
}

/// Tear down a capture that is live with nobody coming to collect it.
///
/// Called from `AppState::set_state` on the transition to `Idle` — the moment
/// the app has finished with the user's press. In the healthy case the stop
/// has already taken the capture, `should_reclaim()` is false, and this costs
/// one uncontended mutex. It fires only in the reverse-ordered race, where a
/// start published its stream in the gap between a stop that found nothing and
/// the Idle transition.
///
/// Synchronous and blocking, on the caller's thread, while `AppState` is
/// locked. That is deliberate: the alternative is spawning, and a microphone
/// that is closed "soon" is not closed. Dropping a cpal stream and finalising
/// a WAV is the same work `stop_recording` does, and it only happens on a path
/// that is already broken.
pub fn reclaim_orphaned_capture() {
    use crate::capture_arbiter::ARBITER;
    if !ARBITER.should_reclaim() {
        return;
    }
    let Ok(mut guard) = STATE.lock() else {
        // A poisoned STATE lock means a panic while holding it. Say so — the
        // microphone may well still be live and this is the only place that
        // would have noticed.
        crate::trace::degraded(
            "capture.reclaim",
            serde_json::json!({ "error": "state lock poisoned" }),
        );
        return;
    };
    let Some(orphan) = guard.take() else {
        // The arbiter thought something was live and STATE disagrees. Not
        // fatal, but the two are supposed to move together, so record it
        // rather than resyncing in silence.
        ARBITER.mark_reclaimed();
        drop(guard);
        crate::trace::degraded(
            "capture.reclaim",
            serde_json::json!({ "error": "arbiter and STATE disagree", "live": true }),
        );
        return;
    };
    drop(guard);

    let discarded = close_and_discard(orphan, "orphan_reclaimed");
    ARBITER.mark_reclaimed();

    log_warn(&format!(
        "[AudioCapture] reclaimed an orphaned capture ({} samples) — the microphone was live with no owner",
        discarded.samples
    ));
    // The defect was invisible for a day because nothing said the microphone
    // was on. It now announces itself the moment it happens.
    crate::trace::event(
        "capture.orphan_reclaimed",
        serde_json::json!({
            "samples": discarded.samples,
            "device": last_capture_device(),
            "wav_finalised": discarded.finalised,
            "wav_deleted": discarded.deleted,
            "sample_cap_hit": SAMPLE_CAP_HIT.load(Ordering::SeqCst),
        }),
    );
}

/// What closing an unwanted capture did, for the line that reports it.
struct Discarded {
    samples: u64,
    finalised: bool,
    deleted: bool,
}

/// Close a capture nobody will transcribe, and delete its file.
///
/// Shared by the two paths that find one — the Idle backstop and a start that
/// finds a stale capture still in STATE — so they cannot drift apart again.
/// They had: this one deleted its WAV, the stale path left its WAV on disk.
fn close_and_discard(capture: RecordingState, site: &'static str) -> Discarded {
    let samples = capture.samples_written.load(Ordering::SeqCst);
    // Dropping the stream closes the cpal callback. This is the line that
    // turns the microphone off.
    drop(capture.stream);
    crate::mic_release::verify_after_drop(site);
    reset_rms();
    disarm_dead_input_watch();
    let finalised = match capture.writer.lock() {
        Ok(mut w) => match w.take() {
            Some(writer) => writer.finalize().is_ok(),
            None => true,
        },
        Err(poisoned) => match poisoned.into_inner().take() {
            Some(writer) => writer.finalize().is_ok(),
            None => true,
        },
    };
    // Nobody will ever transcribe this file: the dictation it belonged to
    // finished without it. Leaving it would grow the recordings directory
    // one orphan at a time.
    let deleted = std::fs::remove_file(&capture.save_path).is_ok();
    Discarded { samples, finalised, deleted }
}

/// Close the live capture if it belongs to `press`, and discard its audio.
///
/// For a stream that died under the user. The check and the take share one
/// critical section, so an error from an older stream can never close a
/// newer press's capture. Returns whether there was anything to close.
pub(crate) fn abort_capture(press: u64) -> bool {
    let stopping = StoppingGuard::begin();
    let capture = {
        let Ok(mut state) = STATE.lock() else { return false };
        match state.as_ref() {
            Some(live) if live.press == press => state.take(),
            _ => None,
        }
    };
    let Some(capture) = capture else { return false };
    stopping.took_capture();
    close_and_discard(capture, "aborted");
    true
}

/// Stop the active recording, finalise the WAV file, and return its path.
///
/// Returns `Err("Empty recording: ...")` if zero audio samples were captured
/// (the WAV file is still finalised + path returned so callers can inspect /
/// log it). The pipeline already has a second defense via `wav_duration_secs`
/// — both layers stay so a bug in either still surfaces the right error.
/// Stop the active recording and return the finalised WAV path.
///
/// Wrapper for the same reason as [`start_recording`]: an error here means a
/// recording the user believes they made is gone, and "No recording in
/// progress" in particular means the state machine and the input layer had
/// already diverged.
///
/// `press` is the press being stopped: the stop waits for that press's start
/// only, never for an older one that hung.
pub async fn stop_recording(press: u64) -> Result<PathBuf, String> {
    let result = stop_recording_inner(press).await;
    if let Err(ref e) = result {
        log_error(&format!("[AudioCapture] stop_recording failed: {}", e));
        crate::trace::event("capture.stop_failed", serde_json::json!({ "error": e }));
    }
    result
}

async fn stop_recording_inner(press: u64) -> Result<PathBuf, String> {
    // Registered before any wait, so a capture published meanwhile is
    // already visible to the arbiter as "a stop is coming for you" rather
    // than looking like an orphan.
    let stopping = StoppingGuard::begin();
    let released_at = std::time::Instant::now();

    // Let this press's start finish publishing before we look for it.
    //
    // Before the drain since 2026-12: the start now runs on its own thread
    // and can publish after the release, and the drain below needs the
    // capture's clock to know how much audio is still due. Read before the
    // start published, there was no clock and a tap always paid the full
    // 400 ms.
    //
    // Without this a short tap races: stop takes STATE while start is still
    // building the stream, finds nothing, reports "No recording in progress",
    // and start then publishes a stream with nobody left to stop it. Waiting
    // costs nothing in the normal case, where no start is in flight by the
    // time the drain above has elapsed.
    //
    // This wait SAVES the recording. It does not close the leak on its own —
    // it cannot see a start that has not begun, and it gives up after
    // START_SETTLE_TIMEOUT_MS. `capture_arbiter::try_publish` is what makes
    // the leak impossible; this is what makes the good outcome likely.
    if crate::capture_arbiter::ARBITER.start_in_flight_for(press) {
        let waited_from = std::time::Instant::now();
        let mut timed_out = false;
        while crate::capture_arbiter::ARBITER.start_in_flight_for(press) {
            if waited_from.elapsed() >= std::time::Duration::from_millis(START_SETTLE_TIMEOUT_MS) {
                timed_out = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(START_SETTLE_POLL_MS)).await;
        }
        let waited_ms = waited_from.elapsed().as_millis() as u64;
        log_info(&format!(
            "[AudioCapture] stop waited {}ms for an in-flight start (timed_out={})",
            waited_ms, timed_out
        ));
        crate::trace::event(
            "capture.stop_waited_for_start",
            // `timed_out:true` is the hole the settle constant's comment says
            // cannot happen. If it ever appears, the arbiter is the only thing
            // standing between the user and a hot microphone, and the number
            // next to it says how long the start really took.
            serde_json::json!({ "ms": waited_ms, "timed_out": timed_out }),
        );
    }

    // Drain delay BEFORE taking the capture out of STATE.
    //
    // WASAPI (Windows) and several CoreAudio drivers hold up to ~150 ms of
    // captured input in an internal buffer between the hardware and the
    // cpal callback. If we drop the stream immediately on key release that
    // trailing buffer is discarded — surfaces as the user's last syllable
    // being chopped off (reported by a v3.1.3-1 Windows user).
    //
    // We sleep here, BEFORE we acquire STATE or take ownership of the
    // RecordingState, so the cpal callback continues running against the
    // still-live stream during the drain — every late sample gets written
    // to the shared WavWriterHandle. After 200 ms we tear down. Putting
    // the .await at the top also keeps the future Send (a Stream / Mutex
    // guard / RecordingState held across an .await is not Send-safe and
    // makes the Tauri command macro fail to compile).
    //
    // Adaptive since 2026-09-15: wait until the samples cover the moment of
    // release, capped at the old 400 ms (see `drain_complete`). Only a clone
    // of the counter is taken from STATE, and the guard is gone before the
    // first `.await`. With no capture published by now (its start failed,
    // was refused or is still hung) there is nothing to drain.
    let clock = STATE.lock().ok().and_then(|s| {
        s.as_ref().map(|r| (r.samples_written.clone(), released_at.saturating_duration_since(r.started_at), r.samples_per_sec))
    });
    let drain_max = std::time::Duration::from_millis(DRAIN_MAX_MS);
    loop {
        let done = clock.as_ref().map_or(true, |(samples, captured_for, per_sec)| {
            drain_complete(samples.load(Ordering::Relaxed), *captured_for, *per_sec)
        });
        if done || released_at.elapsed() >= drain_max {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(DRAIN_POLL_MS)).await;
    }
    let drain_ms = released_at.elapsed().as_millis() as u64;

    let mut state_guard = STATE.lock().map_err(|e| format!("state lock poisoned: {}", e))?;
    let state = state_guard
        .take()
        .ok_or_else(|| "No recording in progress".to_string())?;
    // We own a capture: the arbiter can stop considering one live, and the
    // Idle backstop has nothing to do.
    stopping.took_capture();
    // Release the outer STATE lock before any blocking work so concurrent
    // status reads from other commands don't pile up behind us.
    drop(state_guard);

    // Dropping the stream stops the cpal callback. Any in-flight callback
    // will finish writing its current buffer (it holds the writer lock
    // briefly) before this drop completes; that's the correct behaviour —
    // we want every sample the device gave us.
    drop(state.stream);
    crate::mic_release::verify_after_drop("stop");
    // The pill subscribes to RMS via current_rms(); reset it now so it
    // doesn't briefly render the last captured frame after the stream ends.
    reset_rms();
    disarm_dead_input_watch();

    // Finalise the WAV — flushes BufWriter and patches the RIFF/data chunk
    // sizes. Errors here mean the file on disk is unusable, so we surface
    // them rather than swallowing.
    if let Some(writer) = state
        .writer
        .lock()
        .map_err(|e| format!("writer lock poisoned: {}", e))?
        .take()
    {
        writer
            .finalize()
            .map_err(|e| format!("Failed to finalise WAV: {}", e))?;
    }

    let written = state.samples_written.load(Ordering::SeqCst);
    log_info(&format!(
        "[AudioCapture] stopped: {} samples → {}",
        written,
        state.save_path.display()
    ));

    // Re-read the OS default now. If it no longer matches the default at
    // start, something moved it while the user was talking — a Bluetooth
    // headset connecting, or going to sleep and handing input back to the
    // built-in mic. That switch is invisible to an already-open cpal stream,
    // which keeps happily delivering buffers from a device that has stopped
    // producing audio.
    //
    // Compared with the default at start, not with the device opened: those
    // differ on purpose whenever the user pinned a device or the Mac's own
    // microphone stood in for a headset, and comparing them reported
    // `device_changed:true` on every such dictation.
    let opened = last_capture_device();
    let default_at_start = DEFAULT_AT_START.lock().ok().and_then(|g| g.clone());
    let default_now = current_default_input_name();
    let device_changed = match (&default_at_start, &default_now) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };

    crate::trace::event(
        "capture.stop",
        serde_json::json!({
            "device": opened,
            "default_at_start": default_at_start,
            "default_now": default_now,
            "device_changed": device_changed,
            // Samples the callback actually delivered. Zero means the stream
            // never fired at all; a healthy count here alongside an all-zero
            // WAV means the device was streaming silence, which is the
            // Bluetooth-not-really-connected signature.
            "samples": written,
            // The callback reached SAMPLE_LIMIT and refused everything after
            // it. With the monitor's cap in front of it this should never be
            // true on a stop; when it is, the monitor did not stop this
            // recording and the backstop did.
            "sample_cap_hit": SAMPLE_CAP_HIT.load(Ordering::SeqCst),
            // How long the stop waited for late audio. 400 means the cap was
            // hit — the device lags more than the margin, or started late.
            "drain_ms": drain_ms,
        }),
    );

    if written == 0 {
        log_error(
            "[AudioCapture] zero samples captured — cpal stream produced no data. \
             Likely cause: mic permission silently revoked, or mic held exclusive \
             by another process.",
        );
        // We still return the path so the pipeline's downstream
        // wav_duration_secs check produces the same recording_empty pill —
        // single source of truth for the user-facing message.
    }

    Ok(state.save_path)
}

/// Build the input stream and start it: the two calls a device can refuse.
fn build_and_play(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    writer: &WavWriterHandle,
    samples_written: &Arc<AtomicU64>,
    app: &AppHandle<impl tauri::Runtime>,
    press: u64,
) -> Result<Stream, String> {
    let stream = build_stream(device, config, writer, samples_written, app, press)?;
    stream
        .play()
        .map_err(|e| format!("Failed to start audio stream: {}", e))?;
    Ok(stream)
}

/// One input configuration a device says it can do, reduced to what the
/// fallback compares. Plain data, so `fallback_configs` is testable without
/// a device.
#[derive(Clone, Debug, PartialEq)]
struct ConfigRange {
    min_rate: u32,
    max_rate: u32,
    channels: u16,
    format: cpal::SampleFormat,
}

impl ConfigRange {
    fn from_cpal(r: &cpal::SupportedStreamConfigRange) -> Self {
        Self {
            min_rate: r.min_sample_rate(),
            max_rate: r.max_sample_rate(),
            channels: r.channels(),
            format: r.sample_format(),
        }
    }

    fn slug(&self) -> String {
        format!("{}-{}/{}/{:?}", self.min_rate, self.max_rate, self.channels, self.format)
    }
}

/// A concrete configuration to try.
#[derive(Clone, Debug, PartialEq)]
struct ConfigChoice {
    rate: u32,
    channels: u16,
    format: cpal::SampleFormat,
}

impl ConfigChoice {
    fn of(c: &cpal::SupportedStreamConfig) -> Self {
        Self { rate: c.sample_rate(), channels: c.channels(), format: c.sample_format() }
    }

    fn slug(&self) -> String {
        format!("{}/{}/{:?}", self.rate, self.channels, self.format)
    }

    /// Find this choice again among the device's ranges, as a cpal config.
    fn to_cpal(&self, device: &cpal::Device) -> Option<cpal::SupportedStreamConfig> {
        device.supported_input_configs().ok()?.find_map(|r| {
            (r.channels() == self.channels
                && r.sample_format() == self.format
                && r.min_sample_rate() <= self.rate
                && self.rate <= r.max_sample_rate())
            .then(|| r.with_sample_rate(self.rate))
        })
    }
}

/// Up to two configurations to try after `refused`, best first: the same
/// channel count before another, then the same sample format before another;
/// within a range, the refused rate, else 48 kHz, else 44.1 kHz, else its
/// highest. Only formats `build_stream` can write are offered.
fn fallback_configs(refused: &ConfigChoice, ranges: &[ConfigRange]) -> Vec<ConfigChoice> {
    use cpal::SampleFormat as F;
    let mut scored: Vec<(u8, ConfigChoice)> = Vec::new();
    for r in ranges {
        if !matches!(r.format, F::I8 | F::I16 | F::I32 | F::F32) {
            continue;
        }
        let rate = [refused.rate, 48_000, 44_100]
            .into_iter()
            .find(|&rate| r.min_rate <= rate && rate <= r.max_rate)
            .unwrap_or(r.max_rate);
        let choice = ConfigChoice { rate, channels: r.channels, format: r.format };
        if choice == *refused || scored.iter().any(|(_, c)| *c == choice) {
            continue;
        }
        let score = 2 * u8::from(r.channels == refused.channels) + u8::from(r.format == refused.format);
        scored.push((score, choice));
    }
    // Stable sort: among equals, the device's own order is kept.
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().map(|(_, c)| c).take(2).collect()
}

fn build_stream(
    device: &cpal::Device,
    supported: &cpal::SupportedStreamConfig,
    writer: &WavWriterHandle,
    samples_written: &Arc<AtomicU64>,
    app: &AppHandle<impl tauri::Runtime>,
    press: u64,
) -> Result<Stream, String> {
    let config: cpal::StreamConfig = supported.config();
    let err_app = app.clone();
    let err_fn = move |e: cpal::StreamError| handle_stream_error(&err_app, press, e);
    // Read once and moved into the callback: the limit belongs to this
    // stream, and a later start re-arming the static cannot change it.
    let limit = SAMPLE_LIMIT.load(Ordering::SeqCst);

    let stream = match supported.sample_format() {
        cpal::SampleFormat::I8 => {
            let w = writer.clone();
            let counter = samples_written.clone();
            device
                .build_input_stream(
                    &config,
                    move |data: &[i8], _: &_| {
                        store_rms(rms_from_i8(data));
                        write_samples::<i8, i8>(data, &w, &counter, limit);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build_input_stream(i8): {}", e))?
        }
        cpal::SampleFormat::I16 => {
            let w = writer.clone();
            let counter = samples_written.clone();
            device
                .build_input_stream(
                    &config,
                    move |data: &[i16], _: &_| {
                        store_rms(rms_from_i16(data));
                        write_samples::<i16, i16>(data, &w, &counter, limit);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build_input_stream(i16): {}", e))?
        }
        cpal::SampleFormat::I32 => {
            let w = writer.clone();
            let counter = samples_written.clone();
            device
                .build_input_stream(
                    &config,
                    move |data: &[i32], _: &_| {
                        store_rms(rms_from_i32(data));
                        write_samples::<i32, i32>(data, &w, &counter, limit);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build_input_stream(i32): {}", e))?
        }
        cpal::SampleFormat::F32 => {
            let w = writer.clone();
            let counter = samples_written.clone();
            device
                .build_input_stream(
                    &config,
                    move |data: &[f32], _: &_| {
                        store_rms(rms_from_f32(data));
                        write_samples::<f32, f32>(data, &w, &counter, limit);
                    },
                    err_fn,
                    None,
                )
                .map_err(|e| format!("build_input_stream(f32): {}", e))?
        }
        fmt => return Err(format!("Unsupported sample format: {:?}", fmt)),
    };
    Ok(stream)
}

/// Write a callback's worth of samples to the WAV file.
///
/// Critical difference vs upstream plugin: uses blocking `lock()`. The only
/// other writer-mutex holder is `stop_recording`, which calls `take()` once
/// and releases — contention is bounded to a single buffer's worth of
/// time, well under any audio deadline. Dropping samples silently (the
/// plugin's bug) is far worse than a single 10 ms hiccup on stop.
///
/// `limit` is the stream's [`SAMPLE_LIMIT`]; zero writes without one. The
/// check is per buffer, before the lock, so a capped stream costs one atomic
/// read per callback, and the file can pass `limit` by at most one buffer.
fn write_samples<T, U>(input: &[T], writer: &WavWriterHandle, counter: &Arc<AtomicU64>, limit: u64)
where
    T: Sample,
    U: Sample + hound::Sample + FromSample<T>,
{
    if limit != 0 && counter.load(Ordering::Relaxed) >= limit {
        SAMPLE_CAP_HIT.store(true, Ordering::Relaxed);
        return;
    }
    let mut guard = match writer.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            // Lock poisoned means a previous panic in stop_recording or
            // start_recording while holding it. Recover the inner value
            // and keep writing — losing samples here is the exact bug we
            // were sent to fix.
            poisoned.into_inner()
        }
    };
    if let Some(writer) = guard.as_mut() {
        let mut written = 0u64;
        for &sample in input.iter() {
            let s: U = U::from_sample(sample);
            if writer.write_sample(s).is_ok() {
                written += 1;
            }
        }
        counter.fetch_add(written, Ordering::Relaxed);
    }
}

/// A fatal cpal stream error on the capture stream: the recording is lost.
/// `crate::capture_driver` closes it and shows the error pill, if it is
/// still the live capture of `press`.
fn handle_stream_error<R: tauri::Runtime>(app: &AppHandle<R>, press: u64, e: cpal::StreamError) {
    let msg = e.to_string();
    log_error(&format!("[AudioCapture] cpal stream error: {}", msg));
    sentry::add_breadcrumb(sentry::Breadcrumb {
        category: Some("audio_capture".into()),
        level: sentry::Level::Warning,
        message: Some(format!("cpal capture stream error: {}", msg)),
        ..Default::default()
    });
    // Source-tagged payload (mirrors audio_monitor::handle_stream_error). The
    // capture stream is the one whose failure means data loss — the frontend
    // routes this branch to "abort recording + toast" instead of the silent
    // monitor degradation path.
    let payload = serde_json::json!({ "source": "capture", "message": msg });
    app.emit("audio-stream-error", payload).ok();
    // The recording is lost from here on: close it and tell the user.
    crate::capture_driver::request(crate::capture_driver::Command::Abort { press, reason: msg });
}

fn build_save_path<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app_data_dir: {}", e))?
        .join("recordings");
    std::fs::create_dir_all(&dir).map_err(|e| format!("create recordings dir: {}", e))?;
    // Milliseconds since 2026-12: without the hop through the webview, a
    // short dictation and the next press can start in the same second, and a
    // shared name would let the second capture truncate the first's WAV
    // before the pipeline read it.
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
    Ok(dir.join(format!("recording_{}.wav", timestamp)))
}

fn wav_spec_from_config(config: &cpal::SupportedStreamConfig) -> WavSpec {
    let sample_format = if config.sample_format().is_float() {
        SampleFormat::Float
    } else {
        SampleFormat::Int
    };
    WavSpec {
        channels: config.channels(),
        sample_rate: config.sample_rate(),
        bits_per_sample: (config.sample_format().sample_size() * 8) as u16,
        sample_format,
    }
}

#[cfg(test)]
mod fallback_config_tests {
    use super::*;
    use cpal::SampleFormat as F;

    fn range(min: u32, max: u32, ch: u16, f: F) -> ConfigRange {
        ConfigRange { min_rate: min, max_rate: max, channels: ch, format: f }
    }

    #[test]
    fn the_refused_configuration_is_never_offered_back() {
        let refused = ConfigChoice { rate: 48_000, channels: 1, format: F::F32 };
        assert!(fallback_configs(&refused, &[range(48_000, 48_000, 1, F::F32)]).is_empty());
    }

    #[test]
    fn same_channels_and_format_come_first() {
        let refused = ConfigChoice { rate: 48_000, channels: 1, format: F::F32 };
        let got = fallback_configs(
            &refused,
            &[
                range(8_000, 48_000, 2, F::I16),
                range(48_000, 48_000, 1, F::F32),
                range(44_100, 44_100, 1, F::F32),
                range(16_000, 96_000, 1, F::I16),
            ],
        );
        assert_eq!(
            got,
            vec![
                ConfigChoice { rate: 44_100, channels: 1, format: F::F32 },
                ConfigChoice { rate: 48_000, channels: 1, format: F::I16 },
            ]
        );
    }

    #[test]
    fn formats_the_writer_cannot_take_are_skipped_and_rates_fall_back_to_the_range() {
        let refused = ConfigChoice { rate: 48_000, channels: 1, format: F::F32 };
        let got = fallback_configs(&refused, &[range(48_000, 48_000, 1, F::U16), range(8_000, 24_000, 1, F::I16)]);
        assert_eq!(got, vec![ConfigChoice { rate: 24_000, channels: 1, format: F::I16 }]);
    }
}

#[cfg(test)]
mod sample_cap_tests {
    use super::*;

    fn writer_at(name: &str) -> (PathBuf, WavWriterHandle) {
        let path = std::env::temp_dir().join(name);
        let spec = WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let writer = WavWriter::create(&path, spec).unwrap();
        (path, Arc::new(Mutex::new(Some(writer))))
    }

    #[test]
    fn the_callback_stops_writing_at_the_sample_limit() {
        let (path, writer) = writer_at("ttp_test_sample_cap.wav");
        let counter = Arc::new(AtomicU64::new(0));
        SAMPLE_CAP_HIT.store(false, Ordering::SeqCst);

        for _ in 0..5 {
            write_samples::<i16, i16>(&[1i16; 100], &writer, &counter, 150);
        }

        // 0 and 100 are under the limit, so two buffers land; at 200 the
        // callback refuses every buffer after.
        assert_eq!(counter.load(Ordering::SeqCst), 200);
        assert!(SAMPLE_CAP_HIT.load(Ordering::SeqCst), "the refusal must be latched for the close to report");
        writer.lock().unwrap().take().unwrap().finalize().unwrap();
        assert_eq!(hound::WavReader::open(&path).unwrap().duration(), 200);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_zero_limit_writes_everything() {
        let (path, writer) = writer_at("ttp_test_sample_nocap.wav");
        let counter = Arc::new(AtomicU64::new(0));
        for _ in 0..5 {
            write_samples::<i16, i16>(&[1i16; 100], &writer, &counter, 0);
        }
        assert_eq!(counter.load(Ordering::SeqCst), 500);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_backstop_never_cuts_what_the_monitor_would_have_stopped() {
        let cap = crate::audio_monitor::MAX_RECORDING_SECS;
        // A full-length recording, even from a device delivering at twice its
        // nominal rate as the 2026-08-30 AirPods did, stays under the limit.
        assert!(sample_limit_for(48_000, 2) > 2 * 48_000 * 2 * cap);
        assert!(sample_limit_for(24_000, 1) > 2 * 24_000 * cap);
    }

    #[test]
    fn the_backstop_would_have_ended_the_eleven_hour_capture_within_minutes() {
        // 24 kHz mono, as the header of the 7.2 GB file says. Eleven hours of
        // it is far past the limit; the limit is under half an hour of audio.
        let limit = sample_limit_for(24_000, 1);
        assert!(limit < 24_000 * 30 * 60);
        assert!(limit < 24_000 * 11 * 3600);
    }
}

#[cfg(test)]
mod drain_tests {
    use super::drain_complete;
    use std::time::Duration;

    #[test]
    fn the_stop_waits_until_audio_up_to_the_release_has_arrived() {
        // 48 kHz mono, key released 2 s after the stream started.
        let per_sec = 48_000;
        let spoken = Duration::from_secs(2);
        // Samples up to the release but not the margin: keep waiting.
        assert!(!drain_complete(96_000, spoken, per_sec));
        // Release plus 30 ms is 97 440 samples.
        assert!(drain_complete(97_440, spoken, per_sec));
    }

    #[test]
    fn channels_count_in_the_rate() {
        // Stereo delivers twice the samples for the same time.
        assert!(!drain_complete(97_440, Duration::from_secs(2), 96_000));
        assert!(drain_complete(194_880, Duration::from_secs(2), 96_000));
    }
}
