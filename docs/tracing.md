# Reading a dictation trace

`ttp-trace.log` records what happened to every dictation, stage by stage. It
exists to answer one question that the ordinary log cannot: **"I pressed, I
spoke, and nothing was written — where did my words go?"**

That failure is silent by construction. Seven different stages can legitimately
end a dictation with no text, and from the user's seat all seven look identical:
an empty target app. The trace makes each one leave a line.

## Where it lives

```
~/Library/Application Support/com.ttp.desktop/ttp-trace.log     # macOS
%APPDATA%\com.ttp.desktop\ttp-trace.log                         # Windows
```

Settings → Advanced → Diagnostics → **Show log folder** opens it. Rotates at
2.5 MB, keeping `ttp-trace.log.1` … `.3`.

It is also readable from inside the app: `docs/trace-api.md` is the command
surface a viewer UI consumes, and it returns the same records this file
describes.

Unlike `ttp.log`, the trace is **not** filtered by log level. Release builds
default to `warn`, which is precisely why every silent-drop path used to be
invisible; gating the trace behind that threshold would reproduce the blind
spot it was written to remove.

## Line format

```
[2026-08-26 08:48:57.412] [0007-3f2a] +    0ms dictation.start  {"proc":"a3f9","kind":"recording","verbose":false,"dur_ms":0}
[2026-08-26 08:48:57.418] [0007-3f2a] +    6ms audio.duration   {"proc":"a3f9","secs":7.52,"wav_bytes":481324,"dur_ms":6}
[2026-08-26 08:48:58.902] [0007-3f2a] + 1490ms whisper.response {"proc":"a3f9","chars":87,"sha8":"9f2c1ab0","empty_body_retry":false,"ms":1484,"dur_ms":1484}
[2026-08-26 08:48:59.118] [0007-3f2a] + 1706ms paste.verify     {"proc":"a3f9","verdict":"observed","evidence":"text","ax_before":"value","ax_after":"value","delta_chars":87,"expected_chars":87,"settled_ms":48}
[2026-08-26 08:48:59.121] [0007-3f2a] + 1709ms dictation.finish {"proc":"a3f9","outcome":"pasted","ms":1709,"chars":87,"words":16,"dur_ms":3}
```

- `[0007-3f2a]` — the trace id. `grep 0007-3f2a ttp-trace.log` gives you that
  one dictation and nothing else. The `0007` is a per-session sequence number,
  so ids sort in the order the dictations happened.
- `proc` — **which process wrote this line.** Always first in the payload, on
  every record. Four hex digits, minted once per process at startup and
  stable for that process's lifetime. See "Who wrote this line" below; it is
  the difference between reading this file and guessing at it.
- `+1490ms` — elapsed since the dictation began, so slow stages are obvious.
- `dur_ms` — on **every** stage of a dictation: milliseconds since the previous
  stage. The elapsed column tells you when a stage ended; `dur_ms` tells you
  what it cost, without subtracting by hand. `ms`, where a stage also carries
  it, times one specific call inside that stage — `dur_ms` includes whatever
  happened before the call started, `ms` does not.
- `[········]` in the id column marks a standalone event (a hotkey press, an
  event-tap recovery) rather than a dictation stage.

### Fields that can appear on any line

Three fields are not part of any one stage — `proc` above is a fourth, but it
is on *every* line rather than on whichever one happens to be passing. These
three are attached to whatever record is passing when there is something to
report, because the thing they report is the trace itself being damaged, and a
report that needs its own line would be lost by the same failure.

- `trace_dropped_lines` — the writer's bounded queue overflowed and this many
  records were never handed to it. Carried by the next record that fits.
- `trace_write_failures` — this many records were handed to the writer and the
  *file* rejected them. `append_line` cannot report its own failure by
  logging, so it counts and the next record that lands carries the tally. If
  that record is also lost the tally is put back, so the number is a true
  total rather than a most-recent one. **A trace that goes quiet has to say
  that it did**; these two are how it says so.
- `lock_wait_ms` — on `keychain.slow`. How long this caller blocked behind
  *another* caller's in-flight keychain read. Zero means it did the read
  itself. This is the single-flight proof: a burst of concurrent callers
  should produce one read with `lock_wait_ms:0` and the rest either cached
  (no line at all) or waiting, and never N callers each paying the full
  securityd cost. See "When a dictation takes minutes".

## Who wrote this line

One log directory is shared by everything on this machine that links this
crate: the installed app, a `tauri dev` build, and every `cargo test` run.
They all append to the same `ttp-trace.log`, so their records interleave.

That has already cost real credibility, twice in this programme:

- Fourteen `keychain` errors claiming reads had blocked dictations for up to
  **397 seconds** — reported to the maintainer, then retracted. They carried
  no dictation id, and no dictation in the corpus lasts more than 3.5 s. They
  were a test binary.
- Fifty-four rate-limit warnings read as a live production incident — also
  retracted. They were the golden test suite exhausting the API tier.

Neither could be told apart from the app by reading the file. A "session" was
the span between two `app.launched` lines, `app.launched` was the only
process-scoped record in the format, and a test binary writes none — so a
co-tenant's lines folded silently into whatever session was open around them.

`proc` closes that. It is four hex digits, minted once per process and put on
every record, and it says exactly one thing: **these lines came from the same
process.** To read a file that may hold more than one:

```sh
# Which processes wrote this file, and how much each of them wrote
grep -o '"proc":"[0-9a-f]*"' ttp-trace.log | sort | uniq -c | sort -rn

# Everything one process wrote
grep '"proc":"a3f9"' ttp-trace.log

# Which of them was the app: the launch line names its binary
grep app.launched ttp-trace.log
```

The discriminator is the last one. **A process that emitted an `app.launched`
is the real app; a process that never did is a test binary or a dev build.**
`app.launched` also carries `build` — `"3.1.7+9dbb2ff"`, the version and the
7-character commit `build.rs` embedded — so a log can say not merely that the
app was running but *which* app was. A build that reads `unknown` after the
`+` was compiled outside a git checkout.

Three things `proc` deliberately is not:

- **Not the pid.** A pid is a weak cross-log correlator, and it leaks launch
  ordering, in a file users are invited to send to the maintainer. `proc` is
  16 random bits from the OS CSPRNG and carries no identity at all — not a
  pid, not a username, not a path.
- **Not unique forever.** 16 bits collide. The question it has to answer is
  only whether the handful of processes writing to one retained window are
  distinguishable, and at four co-tenants the chance of any pair colliding is
  about 0.009%.
- **Not a session id.** A process that is restarted gets a new one, which is
  the point; a process that runs for a week keeps one. Sessions are still the
  spans between `app.launched` lines — `proc` is what tells you those spans
  belong to the same process.

Two limits worth knowing before leaning on it. Every line written before
September 2026 has no `proc` at all, and an absent `proc` means "written
before the field existed", never "written by the app". And rotation can age
out an `app.launched` while later lines from the same process survive, which
makes a genuine app process look like a co-tenant; check whether the group's
earliest line sits near the top of the oldest retained file before concluding
anything from a missing launch line.

## The stages

| Stage | What it tells you |
|---|---|
| `app.launched` | Session boundary, with version and platform. Everything below it belongs to one run of the app. Also carries `build` — version plus the 7-character commit — and it is **the only stage that does**, because it is the only one whose answer is fixed for the process. Its `proc` is therefore the id of a process that really is the app; see "Who wrote this line". |
| `app.panic` | **The process died of a panic**, and this is the last thing it managed to say. `msg` (capped at 300 characters, with the truncation announced), `location`, and the `thread` that died — the paste injection runs on a `spawn_blocking` worker, the Fn timer on the macOS main thread, and which one it was is half the diagnosis. Written straight to the file by the panic hook rather than through the writer thread, because a queued line does not survive `panic = "abort"`. |
| `app.exit` | **The process is ending cleanly.** Written once, from `RunEvent::Exit`, and flushed to disk before the process goes. `reason`: `tray_quit`, `update_relaunch`, `uninstall`, `restart` (a restart asked by the frontend, Tauri's restart code) or `exit` (anything else that ends the event loop). `code` is the exit code Tauri was given, `null` when the exit did not come through `AppHandle::exit`. **A process that wrote `app.launched` and no `app.exit` did not end cleanly**: with an `app.panic` it panicked, without one it was killed (SIGKILL, a crash that ran no panic hook, the OS taking it down). Match the two by `proc`, not by order: on an update relaunch the new process's `app.launched` can land before the old one's `app.exit`. Builds before 2026-12-19 never write it, and on Windows a staged update hands over to the installer, which ends the process without the run events: there `update.apply` is the last line. |
| `hotkey.press` / `hotkey.release` | The Fn/Globe key was seen. **No line here means the input layer never fired** — the recording never started. |
| `hotkey.trigger_set` | A trigger the tap now listens for: `slot` is `main` or `second` (the optional second trigger, for an external keyboard whose Fn never reaches the Mac), `trigger` a slug — `fn`, `modifier:54`, `key:49+0x80000`, `mouse:3` — or `null` when the second one is removed. Written at launch and on every change. `hotkey.press` carries the same slug. |
| `hotkey.capture_started` / `hotkey.capture` | Settings asked for a new trigger, and what came of it: `captured` (with the trigger), `rejected` (a bare letter, Caps Lock), `cancelled` (Esc), `timed_out` (15 s — a capture swallows every key, so it cannot be left running), `abandoned` (Settings cancelled). |
| `hotkey.interrupted` | A key was typed while a modifier-only trigger was held, so the modifier was treated as part of a shortcut and released. |
| `hotkey.swallow_tap_armed` / `hotkey.swallow_tap_unavailable` / `hotkey.swallow_tap_rearmed` | The second, active tap that keeps a key or mouse-button trigger from also reaching the focused app. `unavailable` carries `accessibility`: without it the trigger still works but is not swallowed. |
| `paste.deferred` | **This dictation's text waited for the next one's key to come up.** The user started a new dictation while this one was still on its way and was holding a modifier (Fn, ⌘, ⌥) to talk; typing then would have put the text in with that key physically down. `waited_ms` is how long it held back. A `paste.modifiers` line after it means the key was still down when the wait ended. |
| `hotkey.ignored` | A press that did nothing, with the `state` it arrived in — normally `Processing`, the ~0.4 s between release and the pipeline taking the audio. |
| `state.idle_skipped` | **A finishing dictation declined to end a newer recording.** The pipeline hands the hotkey back as soon as it has the audio; its closing `Idle` used to turn the next dictation's `Recording` into `Idle`, reclaiming that capture (`capture.orphan_reclaimed`) while the key was held, and the press after that beeped and recorded nothing (`capture.stop_failed`). `reason`: `newer_recording_in_progress`, or since 2026-12 `newer_press_processing` (the next press was already released and is being stopped; the dictation knows its press from `capture_driver`). |
| `state.transition_dropped` | A pipeline state change lost to a contended lock. A dropped `Idle` parks the app in `Processing`, so this line is the explanation for presses that stop working. |
| `hotkey.double_tap` / `hotkey.hands_free_stop` | The two hands-free edges: the double tap that latched recording on, and the press that ended it. |
| `hotkey.tap_armed` / `hotkey.tap_create_failed` / `hotkey.tap_abandoned` | The tap's lifecycle at its ends. `tap_abandoned` is terminal: after three rebuilds the Fn key does nothing until relaunch. |
| `hotkey.event_dropped` | A hotkey event arrived while the state lock was held and was discarded. The press happened; nothing came of it. |
| `state.transition` | Every move between Idle / Recording / Processing. A session parked in Processing makes all later presses silent no-ops. |
| `capture.start_failed` / `capture.stop_failed` | Recording never started, or the finished recording could not be retrieved. Covers all nine early exits in the capture layer. |
| `dictation.rejected` | Audio was captured and then thrown away before transcription — rate limit, or a path that failed validation. |
| `hotkey.tap_rearmed` | macOS had disabled our event tap and we re-armed it. Every Fn press between the disable and this line was lost. A climbing `streak` means re-arming is not working. |
| `hotkey.tap_rebuilt` | Re-arming stopped helping, so the tap was torn down and recreated. `CGEventTapEnable` on a tap the window server has written off is a no-op — only a fresh tap restores the Fn key. |
| `hotkey.stale_fn_cleared` | The Globe key was latched "held" and we forced it down. Keystrokes injected before this were being routed to the Globe shortcut layer. |
| `hotkey.timer_stall` | The 20 ms poll timer skipped `gap_ms`. The process was descheduled — nothing advanced during that window: no hotkey, no state machine, no in-flight dictation. TTP now holds an activity assertion for the whole Recording → Idle window (see `crate::activity`), so a stall spanning a dictation should no longer be possible; one that still appears is worth investigating. |
| `capture.start` | Which microphone actually served the recording, its rate/channels/format, whether it is the OS default, and what the user had asked for. `route` says why that device: `pinned` (picked in Settings), `pinned_missing` (the pick is not connected, the default stood in), `system_default`, `builtin_over_bluetooth` (the default is a Bluetooth headset, so the Mac's own microphone recorded and the headset stayed out of its call profile), `bluetooth_lid_closed` / `bluetooth_no_builtin` (the headset stayed because the built-in microphone is disconnected or absent). `sample_limit` is the callback's backstop for this capture: past that many samples it stops writing, whoever does or does not own the stream. |
| `capture.start_slow` | **The microphone took a second or more to open** (`total_ms`, `device`). Words spoken before it opened are not in the recording. `capture.start.resolve_ms` says how much of that was the permission check, device lookup and default config; the rest is building and starting the stream. Added after the 12 s start of 2026-11-22 and the 5 s one of 2026-12-02 went unexplained. |
| `capture.config_refused` | **The device refused the configuration it reported as its default** (`error`, `tried` as rate/channels/format, `supported`: every range the device lists, `candidates`: up to two it will try next). The dead-input watch is disarmed at this point, so the next press is not timed from a stream that never ran. Added after 2026-12-05, when the Mac's own microphone refused `f32` four times in two hours. |
| `capture.config_fallback` | One of the candidates worked (`using`). The recording carries that configuration. No `capture.config_fallback` after a `capture.config_refused` means every candidate failed too, the empty WAV was removed and the start failed with the first error. |
| `recording.too_short` | The key was held under 300 ms (`ms`): taken as an accidental tap, the microphone is closed, its WAV deleted and nothing is transcribed. Written by `capture_driver` since 2026-12; before that the webview wrote it as `ui.recording.too_short`. |
| `recording.process_failed` | The pipeline returned an error for a stopped capture (`error`). The pipeline's own stages say where; this line says the driver saw it. Written by `capture_driver` since 2026-12; before that the webview wrote it as `ui.recording.process_failed`. |
| `capture.aborted` | **The capture stream died under the user** (`reason`, cpal's message: another app took the device exclusively, the device vanished; `press`). The recording is closed, its WAV deleted, and the pill says another app took the microphone. Only the live capture of the same press is closed: an error from an older stream that arrives late does nothing and writes nothing. Before 2026-12 the webview handled this and wrote nothing. |
| `capture.driver_lost` | A start or stop could not be handed to `capture_driver`'s worker because it is gone. Should never appear; if it does, nothing opens or closes the microphone until relaunch. |
| `capture.stop` | Samples the callback delivered, and whether the OS default input changed while the user was talking (`default_at_start` vs `default_now`; before 2026-09-27 it compared the device opened with the default, so every pinned dictation read `device_changed:true`). `sample_cap_hit:true` means the callback hit `sample_limit` and threw away everything after it. |
| `capture.duration_cap` | **The recording reached `limit_secs` (five minutes) and was stopped.** `stopped:false` means there was no recording left to stop; `hands_free` says which mode it was in, `null` when nothing was stopped. Before this line existed the cap sent a fake key release, which hands-free mode ignores, so an unattended hands-free session had no ceiling at all. What was captured is still transcribed. |
| `capture.stop_waited_for_start` | The stop path found a start still in flight and waited for it, so the recording is collected rather than orphaned. `ms` is how long it waited; **`timed_out:true` is the interesting one** — it means the 3-second settle window elapsed with the start still unfinished, which the constant's own comment says cannot happen. When it does, `capture_arbiter` is the only thing between the user and a live microphone. |
| `capture.orphan_prevented` | **The arbiter refused a start.** A stream had been built, and by the time it asked to go live the state machine no longer wanted one — `reason:"user_idle"` (the press already concluded; this is the 2026-08-30 shape) or `reason:"superseded_by_newer_press"`. The stream is torn down before this line is written, so the line means the microphone is off. `build_ms` is how long the start took to build; the incident's was 544 ms. |
| `capture.orphan_reclaimed` | **The Idle backstop closed a live capture nobody was coming to collect.** The reverse ordering: the start published in the gap between a stop that found nothing and the transition to Idle. Carries `samples`, the `device`, `wav_finalised`, `wav_deleted` and `sample_cap_hit`. The unusable WAV is deleted. As with `orphan_prevented`, the stream is dropped before the line is written. |
| `capture.stale_dropped` | A new `start_recording` found a capture still in `STATE` from a previous cycle and closed it. `samples` says how much it had written. One of these means an earlier cycle ended with the microphone open and neither the stop nor the backstop caught it. Carries the same `wav_finalised` / `wav_deleted` / `sample_cap_hit` as `orphan_reclaimed`, and the WAV is now deleted. It used to stay in `recordings/`, which is how the 2026-08-30 capture sat there as a 7.2 GB file for eleven days. |
| `capture.mic_released` | **CoreAudio's own answer to "did the microphone go off?"**, written 0.3 s after every stream drop (2 s if the first look still saw input). `site` names the path that dropped it: `stop`, `orphan_prevented`, `orphan_reclaimed`, `stale_dropped`. `released:true` is the normal line. `released:null` means no answer: `reason:"newer_capture"` (a dictation started in between, so input running would be about it), or the OS cannot say (before macOS 14, or not a Mac). Every other capture line reads TTP's bookkeeping; this one reads the HAL. |
| `capture.mic_still_live` | **TTP dropped the stream and CoreAudio still runs its input 2 s later**, with no newer capture to explain it: the orange dot staying on after the user let go. The 2026-09-27 cause was cpal 0.15.3 keeping streams on a mic picked by name alive through a reference cycle, eight clean start/stop pairs over one open microphone. Carries `site`, `device`, `after_ms`. Checked as `capture-mic-still-live`. |
| `capture.dead_input_detected` | The microphone has delivered nothing but zeros for `ms` past the grace period, **while the user is still talking**. Emitted once per capture. This is `dead_capture` said at second two instead of at the end: told early, the user loses one sentence and goes to fix their headphones. |
| `audio.duration` / `audio.signal` | How much audio, how loud. The silence gate drops a recording only when `rms_after_silence` is below `floor` **and** `speech_ms` (50 ms windows above `speech_window_floor`, itself `max(0.004, 4 × noise_floor)`) is under 300. `window_p50` / `window_p90` give the spread of 50 ms window levels, for calibrating those thresholds on real voices. `rescued_by_speech:true` marks a dictation the old average-only gate would have dropped. `peak` and `nonzero_ratio` distinguish a quiet room from a dead device. |
| `audio.convert` | Stereo 48 kHz → mono 16 kHz, and the size change. |
| `whisper.request` / `whisper.response` | Bytes sent, language pinned, latency, and how many characters came back. `empty_body_retry:true` marks the second of the two `whisper.response` lines a dictation can emit — the resubmit after a 200-with-empty-body. This field replaces `attempt`, which was hardcoded to `1` (and `2` on that resubmit) and therefore read `1` on all 552 responses in the corpus, including the dictation whose internal loop burned three attempts. The real per-attempt count is on `whisper.attempt`. |
| `whisper.retry` | The first call came back with nothing and we are asking once more before surfacing `no_speech`. Carries `reason:"empty_body"`. |
| `whisper.attempt` | **One HTTP attempt**, written by `whisper.rs` itself — `n`, `status`, `ms`, and `waited_ms` (what we slept before firing it). A failure adds `error`, `timed_out` and `timeout_ms`, the per-request timeout that attempt ran under; the timeout scales with payload size, so `ms` near `timeout_ms` is a hung upload rather than a refused one. On a retry decision it also carries `decision`, `reason`, `delay_ms`, `source` and `blind`. `whisper.request`/`whisper.response` are written by the caller and cannot tell one slow call from a failure plus a retry; these lines can. |
| `screen_context` | What was read from the screen for polish (see `src-tauri/src/screen_context/`). `outcome`: `captured` (with `capture_ms`, `field` = `value` / `range` / `none`, character counts for `before_chars` / `after_chars` / `selected_chars`, `terms`, `window_nodes`, `window_truncated`, `app`), `skipped` with a `reason` (`secure_field`, `excluded_app`, `no_accessibility`…), `pending` (the capture was still running after `waited_ms`) or `missing` (none was started — the setting was off at recording start, or polish is off). Counts only; the block itself is `screen_context.block`, text written only with diagnostics on. `polish.screen_context` says whether the block was sent; `guard_reason: "context_leak"` means the model added words from the screen that were not spoken. |
| `screen_context.relevance` | What of the capture was worth sending: `dictionary_terms` (spellings from the user dictionary, placed first), `screen_captured`, `terms_available`, `terms_sent` (only terms that sound like a dictated word), `continues_sentence` (the text before the cursor ends mid-sentence), `sent`. `sent:false` is the normal case and costs polish nothing. |
| `screen_context.join` | A space was put in front of the pasted text because the cursor sat right after a word. History keeps the text without it. |
| `polish.decision` | Whether polish was going to be attempted at all, and why: `setting_enabled`, `quota_ok`. Emitted before the attempt, so a dictation with no `polish.attempt` says here whether it was skipped or never eligible. |
| `polish.attempt` | One call to the polish model, with its `model`, `status` and `ms`. A non-200 here is the shape `polish-call-failed` keys off — 403, 429 and 404 look identical to the user and are three different bugs. `reason:"budget_exhausted"` with `decision:"retry"` is a 400 `json_validate_failed` where the model spent its completion budget reasoning before writing the JSON; the next attempt goes out at once with twice the budget (`max_completion_tokens`). |
| `polish` | Now also carries `ms`, and the *reason*: `guard_reason` when the guard rejected the model's answer, `error_category` (`rate_limited` / `invalid_api_key` / `polish_failed`) when the call failed. Both used to exist only as a Sentry breadcrumb, which is off by default and is not in the file a user attaches to a bug report. |
| `cleanup`, `polish`, `dictionary` | Each text transformation, with `changed` and before/after character counts. A `to.chars` of 0 names the stage that emptied the transcription. `polish.outcome` is `applied` / `failed` / `guard_rejected` / `skipped` — what actually happened, not whether it was allowed to try. |
| `polish.outage` | Polish has failed `consecutive_failures` times in a row against `model`. Emitted on every failure; the user is notified once per session at three. |
| `paste.accessibility` | `tcc_trusted` vs `ax_probe_ok`. Trusted-but-not-working is the stale-TCC state left behind by in-place app updates. |
| `paste.decision` | `type` (direct keystrokes) or `clipboard` (Cmd+V), how many characters, and `app` — the bundle id of the frontmost application, i.e. where the text was aimed. Bundle id only; a window title is user content. Without it, a blind `paste.verify` names no suspect. |
| `paste.skipped` | Injection was not attempted at all. `reason:"no_accessibility"` — the text went to the clipboard and System Settings was opened for the user. Distinct from `paste.result {"ok":false}`, which means we tried and failed. |
| `paste.modifiers` | A modifier key was still held at injection time. Only emitted when one was. |
| `paste.result` | Whether the events were posted. On the typing path (macOS) also: `chunks`, the events posted (16 UTF-16 units each at most); `inject_ms`, from the first event to the last, pauses included (`ms` also counts the 25 ms focus settle and any `paste.deferred` wait); `pauses` and `pause_ms`, the drain pauses taken, one after every 16 chunks. A text of 256 units or less goes out in one burst with `pauses:0`; a longer one waits `pause_ms` between batches so the target can take each in (the Claude composer lost the end of 9 of 75 long unpaced bursts, Oct–Dec 2026). |
| `paste.verify` | Whether they **landed**. See below. |
| `clipboard.restore` | The user's pre-record clipboard was put back. |
| `correction_window.started` | The dictionary correction watcher was armed. |
| `history.saved`, `usage.recorded`, `files.cleaned` | Post-paste bookkeeping. All trivial and synchronous — a large jump between any two of these means the process stalled, not that the step is slow. |
| `usage.polish_recorded` | The polish usage record was written, **and it was written off the critical path**. That is what the line is for: it is emitted from a `spawn_blocking`, so its timestamp lands *after* `paste.result` on the same dictation. A timestamp that lands before it means the move back onto the path has been undone. `ms` is what the write cost, keychain included. |
| `files.swept` | **Stale audio was deleted from disk.** One line per directory (`dir`: `audio_backups` or `recordings`), removing every `.wav` last modified more than 24 hours ago: `count`, `bytes`, and `oldest_age_h`. `trigger:"launch"` always writes both lines, `count:0` included, so a session shows that the sweep ran. `trigger:"hourly"` writes only when something was removed. Before this, the only sweep ran at launch and never looked in `recordings/`, where every exit before `files.cleaned` leaves its working WAV. |
| `dictation.recovered` | **A dictation the previous process never finished was handed back at launch.** Its text had been on disk since Whisper answered; see "When the process dies mid-dictation". `trace_id` is the dead dictation's id, so `grep <id>` joins its own lines and this one. `chars` is the length of what was handed back (the text about to be pasted when the dictation got that far, Whisper's otherwise), `age_s` the seconds since Whisper answered, `to` is `history`, or `clipboard` when history is off or refused the entry. Never the text. A WARN in `ttp.log` says the same. |
| `pending.expired` | A pending file older than seven days was deleted unread at launch: `trace_id`, `age_s`. Recovery runs at every launch, so a file this old could not be delivered launch after launch, or the clock jumped. |
| `refused.kept` | **A dictation whose transcription failed was kept, to be sent again.** A stage of that dictation, just before its `dictation.finish`: `bytes` of audio copied to `refused/`, `error_category`, `status_code`. See "When Groq refuses a dictation". |
| `refused.retry` | A run that sends kept dictations again started: `trigger` (`refused` a minute after a refusal, `groq_ok` when Groq has just accepted another dictation, `hourly`, `launch`), `to_send` (audio still waiting for Groq), `to_deliver` (texts Groq already gave back that a previous run could not deliver). |
| `refused.retry_failed` | Groq refused a kept dictation again: `trace_id`, `attempts` (retries so far), `error_category`, `status_code`, `ms`. The run stops at the first refusal: the others would meet the same key and the same network. `error_category:"empty"` means Groq answered twice with no text; the run goes on, and a second run like it drops the dictation. |
| `dictation.retried` | **A dictation Groq had refused came back.** `trace_id` is the refused dictation's id, so `grep <id>` joins its `whisper_error` abort and this line. `chars`, `age_s` since the refusal, `attempts`, and `to`: `history`, or `clipboard` when history is off or refused the entry. Never the text. A WARN in `ttp.log` says the same. |
| `refused.dropped` | A kept dictation was deleted without a text: `reason` is `no_speech` (Groq answered with no text in two runs), `too_long` (the endpoint will never take it) or `audio_missing` (its audio was gone and no text had been stored). |
| `refused.expired` | A kept dictation was deleted for its age, audio and all: `trace_id`, `age_s`. Seven days without a text; fourteen when Groq had answered and only the delivery was left. A record that could not be read expires by its file's age, and its `trace_id` is then the file name. |
| `refused.deferred` | Texts came back, but TTP was not quiet for ten seconds in five minutes, so they stay on disk, text included, for the next run: `count`. |
| `cosmetics.state` | **Once per launch: is the Companion (sound packs, the pill's face) unlocked here, and why.** `unlocked`, and `via`: `licence`, `env` (the `TTP_COSMETICS` override maintainer builds carry) or `none`. `licence_status` is the cached licence's raw status (`active`, `expired`, …) or `null` when none was ever activated, so a lapsed licence and "never bought one" do not look alike. `legacy_trial:true` means this install once started the 4-day trial that was removed on 2026-09-11; with `unlocked:false` it explains a supporter-less user whose sounds and face went away. Written off the main thread, because both files it reads are signed and verifying them reads the keychain. |
| `tray.copy_last` | The user picked **Copy last transcription** from the menu-bar icon. `ok:true` carries `chars` and `age_s`, the age of the copied entry in seconds; never the text. `ok:false` carries `reason`: `history_empty` (nothing to copy, which includes history being turned off) or `clipboard_write_failed` with `error`. The entry is the newest one in history, so a dictation that was dropped before `history.saved` cannot be what gets copied. |
| `settings.snapshot` | The configuration this dictation ran under: polish, transcription language, VAD, hands-free, history, diagnostics, companion face. A dictation is a function of its settings and now says which ones. |
| `keychain.api_key` | The Groq key read, **timed**. It is a keychain round-trip sitting between the user's last word and the Whisper call, and it is unbounded — see "When a dictation takes minutes". |
| `keychain.warmed` | The startup pre-warm, per account, with its cost. A large number here is *good news*: the bill was paid on a thread nobody was waiting on. Three accounts warm at launch; `account:"groq_api_key"` is the one that matters, because it is the only one whose read sits between the user's last word and the Whisper call. It also carries `found` — whether a key exists, never the key and never its length. |
| `keychain.slow` | Any keychain call that took more than 50 ms. Emitted only when it did, because a warm read is sub-millisecond and a line per usage record would be noise. |
| `filter.hallucination` | `matched` — **including `false`**. Whisper returned real characters and the filter let them through. `rule` names the arm that fired when `matched:true` (`empty`, `exact`, `substring`, `repetition_loop`). The pair `repetition_loop:true, corroborated:false` on a `matched:false` line is the **near miss**: a tight 3-gram loop was detected, no known hallucination contains that 3-gram, so the text was kept and pasted. The detector's own words never appear here — an uncorroborated loop is three of the user's. |
| `filter.glossary_ghost` | `matched`, plus `considered`: whether the filter was eligible at all (a dictionary exists, the take is short). |
| `filter.prompt_introducer` | Same shape. `considered:false` means the recording was too long or too wordy for the filter to apply. |
| `clipboard.write` | The transcription going onto the clipboard, timed. `ok:false` is followed by an abort — the text is gone from everywhere. |
| `history.saved` | Now also emitted when history is **off**, as `{"skipped":"history_disabled"}`. |
| `correction_window.started` | Carries `armed`. It used to be written unconditionally, including on the path that skipped arming. |
| `vad.armed` / `vad.fired` / `vad.disarmed` | The auto-stop watchdog: when it started, whether it cut the recording, and whether the stop that ended it was its own or the user's. |
| `hotkey.tap_deaf` | **The tap is enabled and hears nothing.** The hardware's own last-keyboard-event clock (`CGEventSourceSecondsSinceLastEventType`, HID state) is `missed_ms` ahead of the last key event the tap delivered, on two watchdog passes in a row. `rebuilt:true` means a fresh tap was installed (at most every 30 s, never abandoned). Every other health line calls such a tap healthy: on 2026-09-27 no key reached TTP from 16:22 to 16:37 under `tap_health {"enabled":true}`, and only the relaunch of an update brought it back. Not raised while secure input is on, nor within 2 s of TTP's own injected keystrokes. |
| `hotkey.secure_input` | Secure input turned `on` or off, and `owner`, the bundle id holding it. While it is on no tap receives keystrokes — a password field, or an app that forgot to release it — so presses going nowhere have a cause outside TTP. |
| `hotkey.tap_health` | **The event tap is alive.** Every five minutes while healthy, and immediately after a recovery. The absence of `hotkey.tap_*` lines used to be ambiguous between "fine" and "not running"; this settles it and bounds any outage to five minutes. |
| `permission.helper_shown` / `permission.helper_granted` / `permission.helper_closed` | The drag-to-authorize panel: which permission, whether TTP is running from a bundle at all (`bundle:false` is a dev binary — nothing to drag), whether that bundle is translocated or on a DMG (a grant there does not follow the app), how long the grant took, and why the panel went away. |
| `permission.tcc_reset` | **We are about to destroy the user's granted Accessibility permission.** `tccutil reset` is run when a stale-TCC state is detected, and until Polaris it left one `log_warn` and no trace line at all — so a user who was suddenly re-prompted had nothing explaining why. Emitted *before* the command runs, from the one function that runs it, carrying the two probe values that justified the decision (`api_trusted`, `ax_probe_ok`) plus the `bundle_id` and `version`. |
| `permission.tcc_reset_result` | What `tccutil` said. `ok:true`, or `ok:false` with `stderr` / `error`. The grant is gone either way; this separates "reset and re-prompted" from "asked to reset and was refused". |
| `permission.notify` / `permission.notify_failed` | The UI was told a permission is missing. Both fire during Tauri `setup()`, when the webview may not have mounted, so the banner can be emitted to nobody. `notify` with `emitted:true` is not proof a window received it — that limit is real, which is why the line carries the `event` name rather than only an outcome. |
| `degraded` | Any place a failure was swallowed and a polite default returned. See below. |
| `dictation.finish` | `outcome` plus `reason` when nothing was produced, and `verification` — see below. `outcome:"pasted"` now means **observed**, not merely posted. |

## `paste.verify` is the important one

Where the field reads back as text, the verifier also compares *what* arrived
with what was typed (`paste/landing.rs`). `text_complete` says whether any read
held the whole text. When scraps sit unchanged for 80 ms, a `paste.repair` line
follows. When the scraps are the *start* of the text and the caret reads back
right after them, only the missing end is typed there (`repaired_suffix`,
`suffix_chars` = how many characters that was): the shape of the long
dictations into the Claude composer in Oct–Dec 2026, where whole 16-character
chunks arrived and the rest did not. Otherwise the verifier selects the scraps
(AX range, read back to confirm) and retypes the text over them; when the
scraps were a start and this fallback was used, `suffix_skipped` says why
(`caret_elsewhere`, with the `caret` read as `[start, length]`, or
`caret_unreadable`). Its `outcome` is `repaired`, `repaired_suffix`,
`late_complete` (a slow field finished on its own), `repair_failed` or
`skipped_<why>` (`recording`, `app_changed`, `field_changed`: the user edited
or sent it, `user_return`: the user pressed Return since the injection began
and a busy app may still send on it, `selection_no_focus` / `selection_refused` / `selection_unconfirmed`:
the AX selection could not be placed or confirmed); `landed` carries the scraps when diagnostics are
on. `repaired`, `repaired_suffix` and `late_complete` give `observed` with that `reason`; any
other outcome gives `verdict:"partial"`, puts the full text on the clipboard
(`clipboard.recovery`) and the pill says ⌘V. Seen 2026-09-26 (`0024-8368`): 156
characters typed into the Claude composer, 21 arrived, the last character of
each 16-character chunk and then the whole last chunk. Before this, that read
as `observed`.

`user_keys`, `foreign_keys` and `user_return_ms` count the key-downs that
reached the HID tap between injection and the verdict: from the hardware
(Karabiner's virtual keyboard counts as hardware), from another process, and
how long after injection began the user pressed Return. Counts only, never
which key. They are there to test whether something interleaved with the
injection.

`verdict: "observed"` with `reason: "cleared_after_landing"` means the field grew (`peak_delta_chars` > 0) and then went back to how it started — a chat app that sent or queued the message as soon as it arrived. Before 2026-09-14 that read as `swallowed` and the pill claimed nothing had been pasted.

`paste.result {"ok":true}` only means the events were handed to the window
server. `CGEventPost` returns `void`: it reports success even when every event
is dropped. `paste.verify` reads the focused text field back and compares it to
a snapshot taken before injection.

```json
{"verdict":"observed","evidence":"text","reason":"",
 "ax_before":"value","ax_after":"value","ax_before_err":0,"ax_after_err":0,
 "ax_readable":true,"before_chars":0,"after_chars":87,
 "delta_chars":87,"expected_chars":87,
 "first_change_ms":24,"settled_ms":48,"reads":3,"retries":0}
```

`verdict` is the answer. There are three, and the third one is the point:

| `verdict` | Meaning |
| --- | --- |
| `observed` | The field was read on both sides and it changed. The characters landed. This is the **only** verdict that licenses `outcome:"pasted"`. |
| `swallowed` | The field was readable and did not change. The keystrokes went nowhere. Look for a `paste.modifiers` line in the same dictation — it names the modifier that was held (`Fn/Globe`, `Command`, …) when we injected. |
| `unverified` | We could not tell. **Not evidence of failure, and not evidence of success.** `reason` says why. |

`reason`, when the verdict is `unverified`:

| `reason` | Meaning |
| --- | --- |
| `no_baseline` | The read taken *before* injection failed, so there was nothing to compare against. This is the whole of the historical blind spot: all 219 blind verifications in the 26 Aug – 5 Sep corpus have this shape and not one is a lost read-back. |
| `read_back_failed` | The baseline was readable and the read after injection was not, even after retries. |
| `length_unchanged` | Neither side gave text, and the character count did not move. Consistent with a swallow *and* with typing over a selection of the same length. Not enough to accuse. |
| `shape_changed` | One side answered with text and the other with a bare length. Which strategy answers is a property of the element, so this means focus moved between the two reads and the numbers describe different fields. |

`evidence` is what the verdict rests on: `text` (contents compared), `length`
(only the character count was available), `none`. A `length` comparison can
promote to `observed` but never to `swallowed`, because typing over an
equal-length selection leaves the count identical.

`ax_before` / `ax_after` name the read strategy that answered, on each side.
This replaces the old single `ax_readable` boolean, which collapsed four
different failures with four different fixes into one word:

| Value | Meaning |
| --- | --- |
| `value` | `AXValue` — a native text field. |
| `range` | `AXStringForRange` — Chrome and other web contenteditable. |
| `length_only` | The element reported `AXNumberOfCharacters` and refused its contents. Coarser, and still a real observation. |
| `no_focus` | `AXFocusedUIElement` succeeded and returned nothing: nothing has keyboard focus. |
| `focus_error` | `AXFocusedUIElement` itself failed; `ax_before_err` / `ax_after_err` carry the raw `AXError` (`-25204` `kAXErrorCannotComplete` — the app does not serve AX at all). |
| `unreadable` | An element was found and exposes neither text nor a length. |
| `unsupported` | Not macOS. There is no equivalent read on Windows. |

`ax_readable` is kept, with exactly the meaning it always had (the read-back
produced something), so a year of corpus stays greppable. `changed` is **gone**:
it was computed by comparing two `Option<String>`s, so an unreadable *before*
plus a readable *after* rendered as `changed:true` — a self-report wearing an
observation's clothes. Use `verdict` instead.

`reads` and `retries` are what the observation cost: total Accessibility
round-trips, and how many of those were made against a target that had just
declined to answer. A high `retries` against one `paste.decision.app` names an
application worth a further read strategy.

The check re-reads for up to 600 ms rather than once, because the events sit
in the HID queue and the target consumes them on its own run loop. It runs in
a spawned task and **nothing waits for it** — measured over the corpus, it
lands a median of 44 ms after `dictation.finish` and later than it in 78% of
dictations. It still carries the dictation's id, so the join is one grep.

When the baseline was unreadable it does no AX round-trips at all and settles
immediately: with no *before*, no amount of patience produces a comparison.

## `verification`: what the finish line is allowed to claim

`ui.completed` and `dictation.finish` both carry `verification`, which is the
verifier's answer *at the instant that line was written* — not a promise about
the final one. Because verification runs off the critical path, the usual value
on `dictation.finish` is `pending`, and the settled answer arrives moments
later on the `paste.verify` line with the same trace id.

| `verification` | Meaning |
| --- | --- |
| `observed` | Someone read the target and it changed. |
| `swallowed` | Someone read the target and it did not. |
| `partial` | Someone read the target and only scraps of the text were there, and the repair could not fix it. |
| `ax_unreadable` | There was no baseline, so no evidence was ever going to arrive. |
| `pending` | The verifier has not concluded yet. Grep the trace id for `paste.verify`. |
| `inconclusive` | The verifier looked at both sides and still could not tell. |
| `not_pasted` | The injection failed or was skipped. Nothing to verify. |

`dictation.finish` maps those onto `outcome`:

| `outcome` | Meaning |
| --- | --- |
| `pasted` | **Observed.** Changed meaning in Polaris: it used to mean only that the events were posted, which is what let 219 blind pastes across the corpus — including `0112-bf80`, the one dictation where `Fn/Globe` was demonstrably held at injection — report themselves as successes. |
| `pasted_unverified` | Posted, nobody saw it land. `verification` says whether the evidence is still in flight (`pending`) or was never coming (`ax_unreadable`). Not a failure: the text very probably went in. |
| `paste_swallowed` | Observed *not* to have landed. |
| `paste_partial` | Observed to have landed incomplete or garbled. The full text is on the clipboard. Usually only on the `paste-verified` event, since `dictation.finish` is written before the verdict. |
| `clipboard_fallback` | The injection did not happen. The text is on the clipboard. |
| `aborted` | No text was produced at all. See below. |

`pasted_unverified` and `paste_swallowed` also write a WARN into `ttp.log`,
which is the file a user attaches to a bug report — except when `verification`
is `pending`, because a warning that fires on the majority of dictations is
wallpaper, and the answer is one grep away under the same id.

## Aborted dictations

Every path that ends without text writes `dictation.finish` with an
`outcome:"aborted"` and a stable `reason` slug:

| `reason` | Meaning |
|---|---|
| `recording_empty` | Valid WAV, no samples. The audio callback never fired. |
| `dead_capture` | Samples were written, and **every one of them is zero**. See below. |
| `silent_audio` | Below the RMS floor and under 300 ms of speech windows — Whisper was skipped deliberately, to avoid it hallucinating on silence. Since 2026-09-23 the WAV is kept in `audio_backups/` (`backup_kept`) for 24 h: on that date a 46.7 s dictation with long pauses averaged 0.00489 and was deleted. |
| `whisper_error` | The API failed. `error_category` and `status_code` say how; `kept:true` means the audio is in `refused/` and will be sent again. A 401 is `invalid_api_key`; a 403 is `forbidden` (a network block, a VPN, the account), and was `invalid_api_key` before 2026-12-24. |
| `no_speech` | Whisper returned nothing, twice. |
| `hallucination` | Whisper returned real characters and the filter dropped all of them. |
| `glossary_ghost` | A short recording that transcribed to nothing but dictionary words. |
| `prompt_introducer_leak` | A short recording starting with "Glossary"/"Glossaire"/… |
| `audio_too_large`, `wav_invalid`, `no_api_key` | Self-explanatory. |

Each of these also writes one WARN line to `ttp.log` naming the trace id, so a
user who only attaches `ttp.log` to a bug report still shows that a dictation
was dropped and why.

## When the process dies mid-dictation

On 2026-12-07 a 287-second dictation (`0009-9b68`) came back from Whisper as
3,148 characters, and the process died about six seconds later, during the
polish call: no `app.panic`, no crash report, relaunched six seconds after.
The text existed nowhere but the trace, and only because diagnostics was on.

Since then, as soon as Whisper has answered with text, the pipeline writes
`pending/<trace-id>.json` in the app data directory: Whisper's text, the trace
id, the time, and the bundle id of the frontmost app. Once polish and the
dictionary have run, the file is rewritten with the text about to be pasted.
Each write goes through a temp file, an fsync and a rename, on the blocking
pool, so the fsync never sits between Whisper and the paste. A write that
fails says so on `degraded {"site":"pending.write"}`; nothing is traced when
it works.

The file is deleted when the dictation reaches `files.cleaned` (the text is in
the app or on the clipboard, and in history when that is on), and on the three
drops after Whisper: `glossary_ghost`, `prompt_introducer_leak` and
`hallucination`. It is **kept on purpose** in one exit only,
`clipboard_write_failed`, where the text reached neither the app, the
clipboard nor history: the file is then its only copy. A dictation that ends
in `no_speech` or earlier never had text, so never had a file.

At launch, before the hotkey is armed, every file left in `pending/` belongs
to a process that is gone. With history on, each text becomes a history entry,
oldest first. With history off, or for a text history refused, the texts go to
the clipboard together, oldest first, separated by a blank line. Either way a
notification says where the words went, the file is deleted once they got
there, and `dictation.recovered` is written. A file that cannot be read is
reported (`degraded {"site":"pending.corrupt"}`) and kept; a file older than
seven days is deleted unread (`pending.expired`). Leftover `.tmp` files, from
a write the process died in, are removed. The entry's history timestamp is the
time of recovery, so it sits at the top of History and is what the menu bar's
**Copy last transcription** copies.

So a dictation with a `whisper.response` and no `dictation.finish`, in a
process that died, should be followed, after the next `app.launched`, by a
`dictation.recovered` carrying its id. If not, look for `pending.write`.

**Privacy.** The pending file holds the dictated text in clear, the same
exposure as `history.json`, and on macOS it is readable by its owner only. It
respects the history setting by living only until the dictation finishes:
with history off, nothing stays on disk after a dictation that ended normally.

## When Groq refuses a dictation

On 2026-12-22 Groq answered two dictations with 403 "Forbidden" (`0009-6de8`,
23 seconds, and `0010-90e0`), with a key that worked before and after. The pill
said the key looked invalid, and the audio sat in `audio_backups/` until the
24-hour sweep deleted it. Nothing could send it again.

Now a dictation whose transcription fails, for any reason but a recording too
long for the endpoint, leaves a copy of the audio it sent in
`refused/<trace-id>_<ms>.wav` with a record beside it, `<trace-id>_<ms>.json`,
where `<ms>` is when it was refused, so two processes' trace ids cannot
overwrite each other (`refused.kept`, and `kept:true` on the abort). The pill
and the notification say it is kept. TTP sends it again on its own: a minute
after the refusal, as soon as Groq accepts another dictation, every hour, and
30 seconds after launch. One run at a time, fewest retries first and then
oldest, so a dictation Groq keeps refusing does not stand in front of the
others; the run stops at the first refusal. An empty answer is sent once more
straight away, as the live pipeline does.

When Groq answers, the text (Whisper's, with the dictionary applied, not
polished) is written into the record and the audio is deleted. The text is
delivered after ten seconds of quiet, so it never lands while a dictation is
writing History or the clipboard: with history on it becomes a history entry,
with history off it goes to the clipboard, and a notification says where.
It is never pasted, because the field the user was typing in has moved on.
Then the record is deleted and `dictation.retried` is written.

So a `whisper_error` abort with `kept:true` should be followed by a
`dictation.retried` carrying its id. If not, look for `refused.retry_failed`
(Groq still refuses: its `error_category` says why), `refused.deferred`, or a
`degraded` line whose site starts with `refused.`. After seven days the
dictation is deleted (`refused.expired`); a text that came back but could not
be delivered yet gets seven more.

**Privacy.** `refused/` holds the user's voice, owner-readable only on macOS,
until its text is delivered or for seven days at most; once Groq has answered,
the audio is deleted and only the text stays, until it is delivered or for
seven more days. A record that cannot be read is kept for a person to open,
and deleted with its audio once its file is seven days old. Audio or temp
files a dead process left without a record are removed after an hour. The
24-hour sweep of `audio_backups/` and `recordings/` does not look in
`refused/`.

## `degraded` — the failures that were swallowed

Seven defects in this app stayed invisible for weeks because every layer
degraded politely: `unwrap_or_default`, `.ok()`, `if let Ok(..)` with no
`else`. The behaviour is often right — a dictation should not die because the
audio backup failed — but until Polaris the fallback was taken in silence.

Every such site on the dictation path now writes one line first. The
behaviour is unchanged; only the silence is.

```sh
grep ' degraded ' ttp-trace.log
```

| `site` | What was swallowed |
|---|---|
| `audio.convert` | Stereo→mono conversion failed; the original WAV was uploaded instead. Six times the bytes, and much closer to the 25 MB ceiling. |
| `audio.size` | The converted file's size could not be read; every size check below it ran against the pre-conversion number. |
| `backup.audio` | The pre-API audio backup failed. A later API failure now loses the recording the user would have retried. |
| `input_mode` | The `AppState` lock was busy — the same contention that makes hotkey presses vanish. |
| `clipboard.restore` | The user's pre-record clipboard was not put back. Their transcription is sitting in it instead. |
| `history.save` | The transcription was pasted but not recorded. |
| `keychain.secret` | The keychain was unavailable and the **shared legacy constant** was used to sign local records. The per-machine tamper resistance is off for this session. |
| `keychain.secret_write` | A freshly generated secret could not be persisted, so the next launch generates another one and every record signed with this one stops verifying. |
| `keychain.migration_flag` | The migration flag could not be read; we assumed "not migrated", which keeps the legacy verification path alive. |
| `keychain.csprng` | The OS CSPRNG failed. Exotic, and worth knowing about. |
| `settings.fsync` | `sync_all` on the temp settings file failed, so the atomic-rename write installed a file whose bytes are not on disk. `architecture.md` advertises "a crash mid-write can never corrupt the live settings file"; this line is that guarantee reporting its own absence. `installed:false` — the temp file was removed and the error was returned as well as recorded. |
| `capture.reclaim` | The Idle backstop could not close an orphaned capture: either `STATE`'s lock was poisoned, or the arbiter and `STATE` disagreed about whether a capture was live. **This one is not benign.** The whole 11-hour-microphone guarantee rests on those two agreeing, so a line here means the guarantee is unverified for that cycle. `check_trace.py` reports it as `capture-arbiter-left-live`. |
| `pending.write` | The safety copy of a dictation's text could not be written; `step` is `dir`, `create`, `write`, `fsync`, `rename` or `serialize`. The dictation carries on. If the process then dies before it finishes, its words are lost, as every dictation's were before 2026-12. |
| `pending.delete` | The safety copy of a finished or dropped dictation could not be deleted. The next launch will hand that text back although the dictation did finish. |
| `pending.corrupt` | At launch, a pending file could not be read or parsed (`file`, `error`). **It is kept** (`kept:true`) so a person can open it, and reported again at every launch until someone does. |
| `refused.keep` | A refused dictation could not be kept: `step` is `dir` (no app data directory) or `write` (`error` says whether the copy or the record failed). Its audio is then only in `audio_backups/`, as before 2026-12-24, and the pill says the transcription failed without promising a retry. |
| `refused.write` | A kept dictation's record could not be updated after a retry: `trace_id`, `error`. A text Groq gave back is still delivered from memory in this run; if it is not, the audio is sent again next run. |
| `refused.corrupt` | A record in `refused/` could not be read or parsed (`file`, `error`). It is kept (`kept:true`) and reported at every run, until its file is seven days old (`refused.expired`). |
| `refused.deliver` | A text that came back did not reach its destination: `trace_id`, `step`, `error`. `step:"history"` falls back to the clipboard, `step:"clipboard"` keeps the record, text included, for the next run, `step:"delete"` means the text was delivered and will be delivered again. |
| `pending.recover` | At launch, a recovered text did not reach its destination: `trace_id`, `step`, `error`. `step:"history"` falls back to the clipboard, `step:"clipboard"` keeps the file for the next launch, `step:"delete"` means the text was delivered and will be delivered again, `step:"dir"` means the app data directory was unavailable and nothing was scanned. |

A `degraded` line is not an error. It is the sentence "we carried on without
this", written down.

## Seeing the text itself

By default the trace records only a character count and an 8-hex-digit digest
(`sha8`) for each text payload. That is enough to tell "the filter dropped it"
from "the filter rewrote it" — matching digests across two stages mean the text
passed through untouched — without writing anyone's transcriptions to disk.

To see the text, turn on **Settings → Advanced → Diagnostics → Record
transcription text in the trace**, or launch with `TTP_DIAGNOSTICS=1` for a
single session. `dictation.start` records which mode was active via `verbose`.

## Useful greps

```sh
cd ~/Library/Application\ Support/com.ttp.desktop

# Every dictation that produced no text, with the reason
grep '"outcome":"aborted"' ttp-trace.log

# Every dictation whose keystrokes were verifiably swallowed
grep 'paste.verify' ttp-trace.log | grep '"verdict":"swallowed"'

# Every dictation that landed as scraps, and what the repair did
grep -E 'paste.repair|"verdict":"partial"' ttp-trace.log

# Every dictation we could not verify at all, and why
grep 'paste.verify' ttp-trace.log | grep '"verdict":"unverified"'

# Which applications the unverifiable pastes were aimed at
grep -B4 '"verdict":"unverified"' ttp-trace.log | grep paste.decision

# Pastes claimed as landed without anybody seeing them land
grep '"outcome":"pasted_unverified"' ttp-trace.log

# The input layer breaking and recovering
grep -E 'hotkey\.(tap_rearmed|stale_fn_cleared|tap_create_failed)' ttp-trace.log

# The app being suspended out from under a dictation
grep 'hotkey.timer_stall' ttp-trace.log

# One dictation, end to end
grep '0007-3f2a' ttp-trace.log

# Slowest stage of each dictation
grep 'dictation.finish' ttp-trace.log

# Which processes wrote this file, and which of them was the app
grep -o '"proc":"[0-9a-f]*"' ttp-trace.log | sort | uniq -c | sort -rn
grep app.launched ttp-trace.log

# The app dying of a panic, with the thread that took it down
grep app.panic ttp-trace.log

# Sessions and how they ended: a proc with app.launched and no app.exit died
grep -E 'app\.(launched|exit)' ttp-trace.log

# Dictations handed back at launch after the app died mid-dictation
grep dictation.recovered ttp-trace.log

# Dictations Groq refused, and what became of them
grep -E 'refused\.|dictation\.retried' ttp-trace.log
```

## When a dictation takes minutes

`dictation.finish` carries the total `ms`. If that number is wildly larger
than the sum of the stages, read the elapsed column down the dictation and
find the jump.

Everything after `paste.result` is trivial synchronous bookkeeping — a
clipboard write, a JSON append, a few `remove_file` calls. None of it can
take seconds, let alone minutes. So a large gap in that region does not mean
"that step is slow"; it means the process stopped running. Cross-reference
against `hotkey.timer_stall`: if a stall covers the same window, the app was
suspended. This is not hypothetical — a dictation on 27 August showed a
4.2-second hole between `ui.completed` and `usage.recorded` (one JSON write
apart) with `timer_stall {"gap_ms":4178}` covering it, on a completely
separate scheduling context, followed immediately by
`tap_rearmed {"reason":"timeout"}`. Two independent contexts do not stall for
the same 4.2 seconds because one function was slow.

That is why `crate::activity` now holds an `NSProcessInfo` activity
assertion from the moment recording starts until the state machine returns to
Idle. App Nap targets `LSUIElement` agents like TTP, and a napped process
does not slow down — it stops, which is also how the event tap gets disabled
for timeout and the Fn key dies.

`re_arm_tap` writes at most one line per 30 s to `ttp.log` while the tap is
flapping, carrying a `streak` count. The trace keeps every occurrence.

### The keychain, and how to tell it is single-flighted

`keychain.slow` fires above 50 ms and names the `op` and the `account`.
Historically that account read for tens of seconds *between the user's last
word and their text appearing*, and the reason was a check-then-act: the cache
was consulted, the lock released, and only then the unbounded read performed —
so every caller that arrived before the first one finished missed the cache
and made its own securityd call. One process, one lifetime cache, and eight
`secret_read` lines for `usage_hmac_secret`:

    62,304 / 13,612 / 397,600 / 97,407 / 157 / 56,037 / 106 / 86 ms

`keychain::read_once` now performs at most one call however many callers
arrive together, and `lock_wait_ms` is how you check that from the log:

- **one** line with `lock_wait_ms:0`, and any others carrying a non-zero
  `lock_wait_ms`, is coalescing working — those callers waited for someone
  else's read rather than paying again;
- **several** lines with `lock_wait_ms:0` for the same account in one session
  is the old shape back. `check_trace.py` reports it as
  `keychain-not-single-flighted`.

A slow read is still worth reading even when it coalesced: single-flighting
removes the multiplier, not the securityd cost. That is what `warm_caches`
and `keychain.warmed` are for — paying it at launch, on a thread nobody is
waiting on.

One caveat when counting, and it is the one that produced the retracted
397-second report: sessions in the log are the spans between `app.launched`
lines, and a dev or test binary appending to the same `ttp-trace.log`
contributes reads to whichever span it lands in without a launch line of its
own. Filter by `proc` before counting anything — see "Who wrote this line" —
and only compare reads that came from the process that also wrote an
`app.launched`. On lines old enough to predate `proc`, the timestamps against
what was actually running are all there is.

## When the microphone was left on

On 2026-08-30 a 60 ms tap left a capture live for **ten hours and fifty-seven
minutes**. The trace of it is five lines long and reads perfectly ordinary:

```
23:18:21.386  hotkey.press                          → Recording
23:18:21.446  hotkey.release                        → Processing
23:18:21.852  capture.stop_failed "No recording in progress"
23:18:21.854  state.transition Processing → Idle
23:18:21.930  capture.start   {"device":"AirPods Pro"}
```

The stop ran, found nothing, and went home 78 ms before the start published a
stream that only the stop could have closed. Nothing said the microphone was
on, so nothing was noticed until `hotkey.timer_stall {"gap_ms":963122}` the
next morning.

`src-tauri/src/capture_arbiter.rs` now enforces the property that was being
assumed: **a live capture exists only while the state machine wants one.** It
is driven from `AppState::set_state` and uses no clock anywhere, so it cannot
be defeated by a slow Bluetooth device or a future polled late.

What that means for reading the log:

- The **old** failure is a `capture.start` with no `capture.stop` after it.
  That is what the five lines above are.
- The **fix engaging** is `capture.orphan_prevented` or
  `capture.orphan_reclaimed`. Both are written *after* the cpal stream has
  been dropped, so either line is the microphone reporting that it went off.
- A refused start still writes its `capture.start` first — the refusal
  happens after the stream is built. So `capture.start` followed by
  `capture.orphan_prevented` and no `capture.stop` is the healthy shape, not
  a leak. Anything reading only for `capture.stop` will get this exactly
  backwards and report the fix as the bug.
- The shapes that would mean the guarantee has failed: a second close with no
  `capture.start` between (the stream the arbiter said it dropped was still
  there), `degraded {"site":"capture.reclaim"}` (the arbiter and `STATE`
  disagree), and `capture.stop_waited_for_start {"timed_out":true}` (the
  settle window elapsed, so the arbiter is now the only guard). All three are
  checked as `capture-arbiter-left-live` — see `docs/trace-invariants.md`.

```sh
# The fix engaging, and what it refused
grep -E 'capture\.(orphan_prevented|orphan_reclaimed|stale_dropped)' ttp-trace.log

# The guarantee failing
grep 'capture.mic_still_live' ttp-trace.log
grep 'capture.reclaim' ttp-trace.log
grep 'capture.stop_waited_for_start' ttp-trace.log | grep '"timed_out":true'
```

## Telling a dead microphone from a quiet room

`silent_audio` and `dead_capture` both end a dictation with no text, and used
to be the same code path with the same message — "no speech detected". That
message is wrong and actively misleading in one of the two cases: it tells
someone who just dictated for eight seconds that they had not spoken, when
what actually happened is that their microphone handed us nothing.

A live microphone always has a noise floor. In a silent room the RMS lands
somewhere around 0.0005–0.003 and individual samples are never all zero. So:

- `nonzero_ratio > 0` with `avg_rms` below `floor` → **a quiet room**. Reason
  `silent_audio`, message "no speech detected". Correct.
- `nonzero_ratio == 0` → **the device delivered digital silence**. Reason
  `dead_capture`, message about an empty recording (check permissions, check
  whether another app has the mic).

The predicate is deliberately strict: a single non-zero sample anywhere in
the recording disqualifies `dead_capture`. Telling a user their microphone is
broken is a strong claim and must not fire on a merely very quiet take.

### Which device was it

Both reasons carry `device`, and `capture.start` / `capture.stop` bracket the
recording:

```sh
# Every dead capture, with the microphone responsible
grep '"reason":"dead_capture"' ttp-trace.log

# Did the default input move while the user was talking?
grep 'capture.stop' ttp-trace.log | grep '"device_changed":true'
```

This is what separates the two failure modes that look identical from the
outside:

- `dead_capture` on a **Bluetooth device** (AirPods and friends) — the
  headset was connected but never actually streaming. Intermittent by nature:
  the same headset works on the next attempt. Look for `capture.stop` with
  `samples` well above zero — the stream was running and delivering buffers,
  they were just full of silence.
- `dead_capture` on the **built-in microphone** — permission revoked, or
  another process holding the device exclusively. Usually `samples` is zero
  too, because the callback never fired at all.
- `device_changed: true` on `capture.stop` — the OS default moved mid
  recording. An already-open cpal stream does not follow it, so it keeps
  reading from a device that has stopped producing audio.

## Self-update

An update is **downloaded and staged, not installed**, the moment it is found.
The bundle on disk is only replaced when it is applied, and the app relaunches
in the same step, so the running version is never left running over a
replaced bundle.

| Event | Meaning |
|---|---|
| `update.available` | A check found `version` on the stable or `beta` channel. |
| `update.downloaded` | The bytes are staged in memory (`bytes`, `ms`). Nothing on disk has changed. |
| `update.download_failed` | The download failed; the next hourly check retries. |
| `update.checked` | An hourly background check from Rust (first one 5 min after launch): `staged` (the version now waiting for a quiet moment), `up_to_date`, or `error`. It replaced a 4 h timer in the hidden webview that App Nap froze, so TTP only ever checked at launch. |
| `update.apply` | Install and relaunch, now. `trigger`: `idle` (2 min with no dictation, decided in Rust by `start_idle_applier` — the hidden webview's timers stop under App Nap), `button` (Settings) or `tray`. `staged:false` is a plain relaunch. |
| `update.idle_tick_late` | The idle applier's 10 s tick woke more than 5 s late (`late_ms`); that tick is skipped so a wake caused by a key press never relaunches. TTP holds an App Nap assertion while an update is staged, so this should be rare. |
| `update.install_failed` | The bundle was not replaced; the staged bytes are kept for the next quiet moment. |
| `update.completed` | First thing after `app.launched` in a process started by an update: `from`, `expected`, `now`, and `landed` (did the new version actually start). After an `idle` update the What's New window is replaced by a notification. |

The next `app.launched` line should carry the new `build`. An `update.apply`
with no `app.launched` after it is the app failing to come back.

## Retention

~10 MB across four files at 2.5 MB each. The number that matters is not the
total but the **three rotated files**: the live one can be nearly empty right
after a rotation, so the guaranteed floor is 7.5 MB.

Measured over the 477-dictation corpus of 26 August – 2 September 2026, the
observed cost is **4.9 KB per dictation** (2.9 KB of it in the dictation's own
staged lines, the rest its share of the standalone stream) at a rate of **~73
dictations a day** over the elapsed window, peaking at 131 on 30 August. That
floor therefore holds about **1,530 dictations, or roughly three weeks** —
the projection stands.

**It stands for the binary that produced the corpus, and that binary is not
the current one.** No line in those 477 dictations carries `dur_ms`, and none
of `settings.snapshot`, `filter.*`, `keychain.api_key`, `clipboard.write`,
`vad.*` or `hotkey.tap_health` appears anywhere in it. Every one of those is
in the code and none has ever run on the machine being harvested, so 4.9 KB is
a measurement of the *previous* verbosity, and the 5.1 KB this section used to
claim was an estimate that was never observed either.

Adding up what the current code writes per dictation and is missing from that
measurement — `dur_ms` on every staged line (~11 B × ~24), `settings.snapshot`
(~280 B), the three `filter.*` verdicts (~450 B), `keychain.api_key`,
`clipboard.write` and `usage.polish_recorded` (~340 B), and the five-minute
`hotkey.tap_health` heartbeat amortised across a day's dictations (~360 B) —
puts it near **6.6 KB**, and nearer 7 KB with VAD armed. At that cost the
floor holds ~1,140 dictations: **about 15–16 days at 73 a day, and 8 or 9 at
the observed peak rate.**

`proc` costs `"proc":"a3f9",` — **14 bytes on every line**, which is the price
of the field being on every line rather than on some of them. Re-measured on
2026-09-06 against the two trace files then on disk (600 dictations, 22,081
lines, 2.97 MB): the real rate is **36.8 lines per dictation**, so `proc` adds
**~0.50 KB** at the verbosity that actually produced those files, taking
4.95 KB to **5.45 KB**. Against the current build's projected ~45 lines it
adds **~0.62 KB**, taking the 6.6 KB projection to **~7.2 KB**. The floor then
holds ~1,015 dictations rather than ~1,140: **about 14 days at 73 a day**,
down from 15–16. That is a real day and a half of history, spent on being able
to say which process wrote a line — which is what two retracted incident
reports cost more than a day and a half of.

The lever if that becomes tight is still `KEEP_TRACE_ROTATIONS`: a fourth
retained file buys back 2.5 MB, roughly 345 dictations at the new rate, for
2.5 MB of disk. It is a better trade than shortening `proc` (three hex digits
would save 47 bytes a dictation and start colliding at a handful of
co-tenants) and a much better one than dropping stages.

So: the three-week window is **projected to fail** the moment the current
build is installed, and to fail hardest in exactly the weeks a heavy user
generates the most evidence. It has not failed yet, and the number above is
arithmetic on stage sizes rather than a measurement — the honest form of the
claim is that the next harvest should re-measure this from the log rather
than trust either figure. If it needs fixing, the cheap lever is
`KEEP_TRACE_ROTATIONS` (three files today), not deleting stages.

The standalone stream costs on top of that: the event-tap heartbeat is the
only periodic writer, at five-minute intervals and ~90 bytes, so ~26 KB a day.

If you add a stage that fires per dictation, add ~165 bytes — the observed
average line length in the real log (148 bytes measured on 2026-09-06, plus
`proc`), not the ~100 this section used to assume — and redo this arithmetic.
Losing history to verbosity would defeat the point.

## What is not covered

Honest limits, so nobody reads silence as proof of health. Several items that
used to be on this list have moved off it — `vad.*`, `settings.snapshot`,
`hotkey.tap_health` and the `degraded` family exist now.

**Two more have moved off it, and it is worth saying what replaced them.**

- *"You cannot tell which process wrote a line."* You can now. Every record
  carries `proc`, and a `proc` group containing an `app.launched` is the app
  while one that does not is a test binary or a dev build. See "Who wrote this
  line" for how to run the check and for the two cases where it still cannot
  answer: lines written before September 2026, which carry no `proc` at all,
  and a group whose `app.launched` has been rotated away.
- *"A process death is not reported at all."* A **panic** is, on `app.panic`,
  written straight to the file by the hook rather than queued. The hook is
  installed before `tauri::Builder`, so it covers a panic during Tauri
  `setup()` too. What is still unreported is a death that runs no Rust code
  on the way out: SIGKILL, a segfault, an OOM kill, the window server tearing
  the process down. Since 2026-12-19 such a death is at least visible by
  absence: every clean exit writes `app.exit`, so a process with an
  `app.launched` and no `app.exit` died. Why it died is still not recorded.

What remains:

- **The frontend, partly.** Since 2026-09-15 the JS side writes `ui.*`
  records through `trace_api::trace_ui`: `ui.error` and
  `ui.unhandled_rejection` for anything uncaught in any window, and
  `ui.recording.start_failed` / `stop_failed` / `process_failed` /
  `too_short` around the handoff to Rust. Since 2026-12 that handoff is
  gone: `capture_driver` opens, stops and transcribes from Rust, so those
  four `ui.recording.*` lines only appear in older traces. What is still dark is a frontend
  that fails silently — a handler that never runs, rather than one that
  throws.
- **Setting changes are now covered.** `settings.changed` lists the keys each
  write changed (values for booleans, numbers and short slugs; `"changed"`
  for the rest).
- **Anything before the panic hook is installed.** That is now the boundary,
  not `app.launched`: the hook goes in ahead of `tauri::Builder`, so a panic
  during Tauri `setup()` leaves an `app.panic` line even though no
  `app.launched` was ever written. Anything that fails before Sentry init and
  the hook — dynamic linking, a missing framework — still leaves nothing.
- **Anything after the last line.** The writer is a background thread with a
  bounded queue. A hard kill (`panic = "abort"`, SIGKILL) can lose whatever was
  queued and not yet written — at most a few lines, and precisely the last few,
  which is the worst place to lose them. A queue overflow is reported as
  `trace_dropped_lines` on the next line through, and a rejected write as
  `trace_write_failures`. A panic reports itself on `app.panic`, synchronously
  and ahead of the stderr print and the Sentry flush; every other kind of
  process death is still unreported, because there is nobody left to report
  it.
- **The audio callback.** `capture.start` and `capture.stop` bracket the
  recording and `audio.signal` measures the result, but the cpal callback
  itself is untraced by design — it is a real-time audio thread and a channel
  push is not free enough to put in it. A stream that delivers buffers late
  rather than not at all is still invisible.
- **Whether the paste landed, on Windows and in apps that do not serve AX.**
  `paste.verify` needs Accessibility to read the target back; where it cannot,
  `verdict:"unverified"` is an honest "unknown", not evidence, and
  `dictation.finish` says `pasted_unverified` rather than claiming a success it
  did not witness. `ax_before` names which read failed and `paste.decision.app`
  names the application, so the residual blind spot is now attributable even
  though it is not yet closed.
- **Cause, everywhere.** The trace records what the app decided and how long it
  took. It does not record why macOS disabled the tap, why the keychain took
  seven seconds, or why the Bluetooth headset sent silence. It narrows those
  to one component and one moment, which is the whole job, and then stops.
