/**
 * Shared types mirroring the Rust backend payloads.
 * Keep these in sync with `src-tauri/src/state.rs`, `settings.rs`, `history.rs` and `downloads.rs`.
 */

/** Lifecycle states of the dictation pipeline. Serialized lowercase from Rust. */
export type AppStatus = "idle" | "recording" | "processing" | "error";

/** Payload emitted by the backend on the `status` event. */
export interface StatusEvent {
  status: AppStatus;
  /** Present only when `status === "error"`. */
  message?: string | null;
}

/** A locally recorded OpenAI failure. */
export interface ApiError {
  ts: number;
  endpoint: string;
  model: string;
  kind: string;
  status: number | null;
  detail: string;
}

/** Result of the authenticated OpenAI connection check. */
export interface ApiCheck {
  result: "ok" | "noKey" | "network" | "timeout" | "badKey" | "forbidden" | "quota" | "rateLimit" | "outage" | "other";
  status: number | null;
  latencyMs: number;
  detail: string;
}

export type Theme = "auto" | "light" | "dark";
export type PillStyle = "classic" | "mini" | "none";
export type PillPosition = "top" | "bottom";
/** Pill look: the themed translucent one, or the solid black "Onyx". */
export type PillSkin = "standard" | "onyx";
export type SoundName = "start" | "stop" | "error";
/** Start cue played when the pill starts listening. */
export type StartSound = "orus" | "loto" | "okaso";

/** Where local faster-whisper models run. */
export type LocalDevice = "auto" | "cpu" | "cuda";

/** NVIDIA GPU state (`gpu_info` command). */
export interface GpuInfo {
  /** False where CUDA is never offered (macOS). */
  supported: boolean;
  /** First NVIDIA GPU found, or null. */
  name: string | null;
  /** The CUDA libraries are already installed. */
  cudaReady: boolean;
}

/** A transcription preset. */
export interface Mode {
  id: string;
  name: string;
  icon: string;
  model: string;
  /** ISO-639-1 code, or "" for auto-detect. */
  language: string;
}

/**
 * Settings as exposed to the frontend. The OpenAI API key is NEVER sent back in
 * clear text — the backend only reports whether one is configured via
 * `apiKeyConfigured`.
 *
 * Shortcut bindings: an accelerator (`"Super+Shift+KeyX"`), a lone modifier
 * (`"mod:MetaRight"`, macOS), a mouse button (`"mouse:3"`, macOS) or `""`.
 */
export interface SettingsView {
  apiKeyConfigured: boolean;
  /** Effective model (the active mode's). */
  model: string;
  language: string;
  shortcut: string;
  cancelShortcut: string;
  modeShortcut: string;
  pttShortcut: string;
  mouseShortcut: string;
  meetingShortcut: string;
  /** The recording-consent notice was acknowledged. */
  meetingConsent: boolean;
  /** What a meeting records; the microphone is the dictation one. */
  meetingSource: MeetingSource;
  /** This computer can capture the system audio (Windows, macOS 14.2+). */
  systemAudio: boolean;
  /** Folder for the transcripts; empty = `<Documents>/WhisperAround`. */
  meetingFolder: string;
  /** Save the transcript there as Markdown when a meeting ends. */
  meetingAutosave: boolean;
  /** Date order in the meeting file names. */
  meetingDateFormat: MeetingDateFormat;
  /** Name in the meeting file names; empty = the translated 'Meeting'. */
  meetingName: string;
  /** Keep the speakers' sound out of the microphone track of a meeting. */
  echoCancel: boolean;
  /** Save the raw and processed meeting audio as WAV next to the transcript. */
  meetingAudioDump: boolean;
  autoPaste: boolean;
  /** Type the live transcript into the focused app while speaking (gpt-live-transcribe). */
  liveTyping: boolean;
  /** Clean each dictation with an OpenAI language model (needs the API key). */
  dictationCleanup: boolean;
  theme: Theme;
  pillStyle: PillStyle;
  pillAlwaysShow: boolean;
  pillPosition: PillPosition;
  pillSkin: PillSkin;
  soundsEnabled: boolean;
  soundVolume: number;
  startSound: StartSound;
  vocabulary: string[];
  modes: Mode[];
  activeMode: string;
  inputDevice: string;
  saveHistory: boolean;
  /** Interface language (see `Locale` in `i18n/index.svelte.ts`). */
  uiLanguage: string;
  localDevice: LocalDevice;
  /** Minutes without dictating before the local model is unloaded (`0` = never). */
  localUnloadMinutes: number;
}

/** `mix` = microphone + system audio (Windows only, like `system`). */
export type MeetingSource = "mix" | "system" | "mic";
/** Date order in meeting file names: `ymd`, `dmy` or `mdy`. */
export type MeetingDateFormat = "ymd" | "dmy" | "mdy";

/** Partial update; `openaiApiKey` blank = keep the stored key. */
export type SettingsPatch = Partial<Omit<SettingsView, "apiKeyConfigured" | "model" | "language">> & {
  openaiApiKey?: string;
};

export interface HistoryEntry {
  id: number;
  ts: number;
  text: string;
  words: number;
  durationMs: number;
  model: string;
  mode: string;
  app: string | null;
  /** A meeting transcript: multi-line text with `[hh:mm:ss] Me: …` lines. */
  meeting: boolean;
  /** Transcription time of a dictation, in ms. */
  transcribeMs?: number | null;
  /** AI cleanup time, in ms, when it ran and succeeded. */
  cleanupMs?: number | null;
}

/** One transcribed stretch of a meeting. `speaker` is only set when mic and system audio were recorded separately. */
export interface MeetingSegment {
  startMs: number;
  endMs: number;
  speaker: "mic" | "system" | null;
  text: string;
}

/** The meeting being recorded, or the last finished one (`meeting_state`, `meeting` event). */
export interface MeetingView {
  active: boolean;
  /** Recording is over; the last chunks are being transcribed. */
  finishing: boolean;
  /** Unix time in ms. */
  startedTs: number;
  model: string;
  segments: MeetingSegment[];
}

/** Estimated OpenAI spend, in millionths of a USD. */
export interface CostStats {
  usdMicros: number;
  transcribeUsdMicros: number;
  cleanupUsdMicros: number;
  day: string;
  dayUsdMicros: number;
  month: string;
  monthUsdMicros: number;
}

export const EMPTY_COST: CostStats = {
  usdMicros: 0,
  transcribeUsdMicros: 0,
  cleanupUsdMicros: 0,
  day: "",
  dayUsdMicros: 0,
  month: "",
  monthUsdMicros: 0,
};

export interface HistoryStats {
  words: number;
  audioMs: number;
  sessions: number;
  apps: string[];
  cost: CostStats;
}

export interface History {
  /** Oldest first. */
  entries: HistoryEntry[];
  stats: HistoryStats;
}

export interface InputDevice {
  name: string;
  isDefault: boolean;
}

/** macOS privacy permissions (`check_permissions`); null on other platforms. */
export interface Permissions {
  microphone: "undetermined" | "denied" | "granted";
  accessibility: boolean;
}

/** A local model downloaded on request (`local_models`). */
export interface LocalModel {
  id: string;
  /** Download size in bytes. */
  size: number;
  downloaded: boolean;
  downloading: boolean;
}

/** `model-download` progress: installing the engine, then the weights. */
export interface ModelDownload {
  id: string;
  phase: "engine" | "model";
  received: number;
  total: number;
}

/** Native backdrop behind the settings window (`window_material`). */
export type WindowMaterial = "vibrancy" | "mica" | "none";
