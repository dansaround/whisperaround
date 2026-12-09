//! The core toggle pipeline: Idle → Recording → Processing → Idle.
//!
//! Driven both by the global shortcut handler and the manual `toggle_recording`
//! command, so the logic lives here in one place.

use tauri::{AppHandle, Emitter, Manager};

use crate::history::{self, Entry};
use crate::i18n::{t, tf};
use crate::sounds::{self, Sound};
use crate::state::{set_status, AppState, AppStatus};
use crate::{cleanup, inject, live, local, recorder, whisper};

/// Translation key for "the microphone picked up nothing".
#[cfg(target_os = "macos")]
const SILENT_MIC: &str = "error.mic.silent";
#[cfg(not(target_os = "macos"))]
const SILENT_MIC: &str = "error.mic.silentMuted";

/// Advance the state machine based on the current status.
pub fn toggle(app: &AppHandle) {
    let current = {
        let state = app.state::<AppState>();
        let status = *state.status.lock().unwrap();
        status
    };

    match current {
        AppStatus::Idle | AppStatus::Error => start(app),
        AppStatus::Recording => stop_and_transcribe(app),
        // Busy transcribing — ignore further toggles until done.
        AppStatus::Processing => {}
    }
}

fn start(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    if let Err(msg) = check_mic_permission() {
        set_status(app, AppStatus::Error, Some(msg));
        return;
    }

    let state = app.state::<AppState>();
    #[cfg(target_os = "macos")]
    {
        *state.recording_app.lock().unwrap() = crate::macos::frontmost_app_name();
    }
    #[cfg(windows)]
    {
        *state.recording_app.lock().unwrap() = crate::win::frontmost_app_name();
    }
    // Plays while the mic opens; short enough not to matter to Whisper.
    sounds::play(app, Sound::Start);
    let (device, model, api_key, opts, live_typing) = {
        let settings = state.settings.lock().unwrap();
        (
            settings.input_device.clone(),
            settings.effective_model().to_string(),
            settings.openai_api_key.clone(),
            whisper::Options {
                language: settings.effective_language().to_string(),
                keywords: settings.vocabulary_keywords(),
            },
            settings.live_typing,
        )
    };
    // Live input level for the pill's waveform (`level` event, 0.0..=1.0).
    let level_app = app.clone();
    let on_level = move |level: f32| {
        let _ = level_app.emit("level", level);
    };
    let source = recorder::Source::parse(&device);
    match recorder::Recorder::start(&device, on_level) {
        Ok(rec) => {
            *state.recorder.lock().unwrap() = Some(rec);
            set_status(app, AppStatus::Recording, None);
            // Reload a local model unloaded for being idle while the user speaks.
            local::prewarm(app, &model);
            // Without a key the file path reports the missing key, so don't stream.
            if model == whisper::LIVE_MODEL && !api_key.trim().is_empty() {
                live::start(app, api_key, opts, live_typing);
            }
        }
        Err(e) => {
            let key = if matches!(source, recorder::Source::Mic(_)) {
                "error.mic.open"
            } else {
                "error.recording.failed"
            };
            set_status(app, AppStatus::Error, Some(tf(key, &[("error", &e)])));
        }
    }
}

/// Discard the current recording without transcribing it.
pub fn cancel(app: &AppHandle) {
    live::cancel(app);
    let state = app.state::<AppState>();
    let Some(rec) = state.recorder.lock().unwrap().take() else {
        return;
    };
    let _ = rec.stop();
    // Cancelling is deliberately silent.
    set_status(app, AppStatus::Idle, None);
}

fn stop_and_transcribe(app: &AppHandle) {
    let state = app.state::<AppState>();

    let Some(rec) = state.recorder.lock().unwrap().take() else {
        set_status(app, AppStatus::Idle, None);
        return;
    };
    sounds::play(app, Sound::Stop);
    set_status(app, AppStatus::Processing, None);

    let source = rec.source().clone();
    let recording = match rec.stop() {
        Ok(r) => r,
        Err(e) => {
            live::cancel(app);
            set_status(app, AppStatus::Error, Some(tf("error.recording.failed", &[("error", &e)])));
            return;
        }
    };

    // Exact digital silence means the OS handed us a muted stream (on macOS:
    // microphone permission denied), not a quiet room. With a mix, a muted mic
    // is fine as long as the system audio had something.
    let (silent, message) = match source {
        recorder::Source::Mic(_) => (recording.mic_is_digital_silence(), SILENT_MIC),
        recorder::Source::System => (recording.is_digital_silence(), "error.systemAudio.silent"),
        recorder::Source::Mix(_) => (recording.is_digital_silence(), SILENT_MIC),
    };
    if silent {
        live::cancel(app);
        set_status(app, AppStatus::Error, Some(t(message)));
        return;
    }

    let mixed = recording.mixed();
    let wav = match recorder::encode_wav(&mixed) {
        Ok(w) => w,
        Err(e) => {
            live::cancel(app);
            set_status(app, AppStatus::Error, Some(tf("error.recording.encode", &[("error", &e)])));
            return;
        }
    };

    let duration_ms = recording.duration_ms();
    let focused_app = state.recording_app.lock().unwrap().take();
    let settings = state.settings.lock().unwrap().clone();
    let model = settings.effective_model().to_string();
    let opts = whisper::Options {
        language: settings.effective_language().to_string(),
        keywords: settings.vocabulary_keywords(),
    };
    let app = app.clone();

    // Off-load the network call / local inference so the UI stays responsive.
    tauri::async_runtime::spawn(async move {
        // What the live session typed into the app, and whether the text comes from it.
        let mut typed = String::new();
        let mut from_live = false;
        let started = std::time::Instant::now();
        let result = match local::model_name(&model) {
            Some(name) => {
                let (app2, name, opts) = (app.clone(), name.to_string(), opts.clone());
                tauri::async_runtime::spawn_blocking(move || {
                    local::transcribe(&app2, &name, &wav, &opts)
                })
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!(tf("error.local.failed", &[("error", &e)]))))
            }
            None => {
                // The live session already has the audio; the WAV is only the fallback.
                let live = if model == whisper::LIVE_MODEL {
                    live::finish(&mixed).await
                } else {
                    None
                };
                // A failed session may still have typed something; remember it.
                if let Some(live) = &live {
                    typed = live.typed.clone();
                }
                match live.and_then(|l| l.text) {
                    Some(text) => {
                        from_live = true;
                        history::add_cost(&app, crate::cost::live(duration_ms));
                        Ok(text)
                    }
                    None => {
                        let result = whisper::transcribe(&settings.openai_api_key, &model, wav, &opts).await;
                        if result.is_ok() {
                            history::add_cost(&app, crate::cost::transcribe(duration_ms));
                        }
                        result
                    }
                }
            }
        };
        let transcribe_ms = started.elapsed().as_millis() as u64;
        let mut cleanup_ms = None;
        match result {
            Ok(text) => {
                let text = text.trim().to_string();
                if text.is_empty() {
                    set_status(&app, AppStatus::Idle, None);
                    return;
                }
                // Optional cleanup (status stays Processing). Text already typed while
                // speaking can't be replaced, and without a key the option is off.
                let text = if settings.dictation_cleanup
                    && typed.trim().is_empty()
                    && !settings.openai_api_key.trim().is_empty()
                    && cleanup::worth_cleaning(&text)
                {
                    let cleaning = std::time::Instant::now();
                    let cleaned = cleanup::clean(&settings.openai_api_key, &text, &[]).await;
                    match cleaned {
                        Ok(cleaned) => {
                            cleanup_ms = Some(cleaning.elapsed().as_millis() as u64);
                            history::add_cost(
                                &app,
                                crate::cost::luna(cleaned.usage.input, cleaned.usage.cached, cleaned.usage.output),
                            );
                            cleaned.text
                        }
                        Err(e) => {
                            // Never lose the dictation: paste it as transcribed.
                            let _ = app.emit("notice", tf("notice.cleanupFailed", &[("error", &e)]));
                            text
                        }
                    }
                } else {
                    text
                };
                if let Err(e) = inject::copy_to_clipboard(&app, &text) {
                    set_status(&app, AppStatus::Error, Some(e.to_string()));
                    return;
                }
                if !typed.trim().is_empty() {
                    // Already typed while speaking: the clipboard has the full text for
                    // a second paste. Only finish what the live typing left out, and
                    // only with the live text (a fallback text may word it differently).
                    if from_live && inject::same_app(&focused_app) {
                        if let Some(rest) = live::remaining(&text, &typed).filter(|r| !r.is_empty()) {
                            if let Err(e) = inject::type_text(&app, rest) {
                                eprintln!("[whisperaround] typing the end of the text failed: {e:#}");
                            }
                        }
                    }
                } else if settings.auto_paste {
                    // Let the clipboard write settle before the paste keystroke.
                    std::thread::sleep(std::time::Duration::from_millis(120));
                    if let Err(e) = inject::paste(&app) {
                        set_status(&app, AppStatus::Error, Some(tf("error.autoPaste", &[("error", &e)])));
                        return;
                    }
                }
                set_status(&app, AppStatus::Idle, None);
                let entry = Entry {
                    id: history::now_ms(),
                    ts: history::now_ms(),
                    words: text.split_whitespace().count() as u32,
                    text,
                    duration_ms,
                    model,
                    mode: settings.active().name.clone(),
                    app: focused_app,
                    meeting: false,
                    transcribe_ms: Some(transcribe_ms),
                    cleanup_ms,
                };
                history::record(&app, entry, settings.save_history);
            }
            Err(e) => set_status(&app, AppStatus::Error, Some(e.to_string())),
        }
    });
}

/// Fail fast when macOS will not give us the microphone: recording anyway
/// would only capture silence.
#[cfg(target_os = "macos")]
fn check_mic_permission() -> Result<(), String> {
    use crate::macos::{self, MicPermission};
    match macos::microphone() {
        MicPermission::Granted => Ok(()),
        MicPermission::Undetermined => {
            macos::request_microphone();
            Err(t("error.mic.allowAccess"))
        }
        MicPermission::Denied => {
            macos::open_privacy_settings("Privacy_Microphone");
            Err(t("error.mic.blocked"))
        }
    }
}
