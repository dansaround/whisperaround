//! Local transcription with faster-whisper (CTranslate2, CPU int8 or NVIDIA
//! CUDA float16).
//!
//! faster-whisper is a Python library, so the app keeps a private virtualenv in
//! its local data dir and runs a long-lived worker (`resources/fw_server.py`)
//! that holds the loaded models in memory. The venv is created and the package
//! installed on first use; models come from the shared Hugging Face cache.
//! Downloaded MLX models (`crate::downloads`) run through the same worker with
//! mlx-whisper on the Apple Silicon GPU. Cohere Transcribe runs with
//! Transformers and PyTorch on CPU or NVIDIA CUDA. GPU failures fall back
//! to the CPU.
//!
//! The worker is not kept forever: it is stopped when the active model is not
//! local, or after `local_unload_minutes` without a transcription, which frees
//! its RAM and VRAM. Starting a recording loads it again while the user speaks.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};

use crate::downloads::Engine;
use crate::i18n::{t, tf};

/// Model ids in the settings / dropdown use this prefix (e.g. `local:medium`).
pub const PREFIX: &str = "local:";

const SERVER_SRC: &str = include_str!("../resources/fw_server.py");
const COHERE_LANGUAGES: &[&str] = &[
    "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
];

/// The running worker, shared by every transcription (one request at a time).
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

/// Held while pip changes the venv (worker start-up and model downloads).
static INSTALL: Mutex<()> = Mutex::new(());

/// Set when CUDA failed this session: later requests go straight to the CPU.
static CUDA_FAILED: AtomicBool = AtomicBool::new(false);

/// Unsupported languages already reported in this session.
static WARNED_LANGUAGE: Mutex<String> = Mutex::new(String::new());

struct Worker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// End of the last request, for the idle unload.
    last_used: Instant,
}

#[derive(Deserialize)]
struct Reply {
    ok: bool,
    #[serde(default)]
    text: String,
    #[serde(default)]
    error: String,
}

/// NVIDIA GPU state for the Models page.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GpuInfo {
    /// Whether CUDA can be offered at all (never on macOS).
    pub supported: bool,
    /// First NVIDIA GPU reported by `nvidia-smi`.
    pub name: Option<String>,
    /// The CUDA libraries are already installed in the venv.
    pub cuda_ready: bool,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// `local:medium` → `Some("medium")`.
pub fn model_name(id: &str) -> Option<&str> {
    id.strip_prefix(PREFIX)
}

/// Whether the private venv still has to be created / populated.
pub fn needs_setup(app: &AppHandle) -> bool {
    venv_dir(app).map(|d| !d.join(".ready").exists()).unwrap_or(true)
}

/// Whether this model still needs the CTranslate2 CUDA libraries installed.
pub fn needs_cuda_setup(app: &AppHandle, model: &str) -> bool {
    if crate::downloads::find(model).is_some_and(|d| matches!(d.engine, Engine::Transformers)) {
        return false;
    }
    resolve_device(app) == "cuda" && !cuda_ready(app)
}

/// Forget a CUDA failure so the GPU is tried again (the setting changed).
pub fn reset_cuda_failure() {
    CUDA_FAILED.store(false, Ordering::Relaxed);
}

/// NVIDIA GPU and CUDA-library state, for the settings UI (blocking).
pub fn gpu_info(app: &AppHandle) -> GpuInfo {
    if cfg!(target_os = "macos") {
        return GpuInfo { supported: false, name: None, cuda_ready: false };
    }
    GpuInfo { supported: true, name: nvidia_gpu().map(str::to_string), cuda_ready: cuda_ready(app) }
}

/// Name of the first NVIDIA GPU, asked to `nvidia-smi` once per session.
fn nvidia_gpu() -> Option<&'static str> {
    static GPU: OnceLock<Option<String>> = OnceLock::new();
    GPU.get_or_init(|| {
        let out = command(Path::new("nvidia-smi"))
            .args(["--query-gpu=name", "--format=csv,noheader"])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let name = text.lines().next()?.trim();
        (out.status.success() && !name.is_empty()).then(|| name.to_string())
    })
    .as_deref()
}

fn cuda_ready(app: &AppHandle) -> bool {
    venv_dir(app).map(|d| d.join(".ready-cuda").exists()).unwrap_or(false)
}

/// `"cuda"` or `"cpu"`: where the next request should run. `auto` only picks
/// the GPU when its libraries are already installed, so it never starts the
/// big download by itself.
fn resolve_device(app: &AppHandle) -> &'static str {
    if cfg!(target_os = "macos") || CUDA_FAILED.load(Ordering::Relaxed) {
        return "cpu";
    }
    let setting = app.state::<crate::state::AppState>().settings.lock().unwrap().local_device.clone();
    match setting.as_str() {
        "cuda" => "cuda",
        "auto" if nvidia_gpu().is_some() && cuda_ready(app) => "cuda",
        _ => "cpu",
    }
}

fn resolve_hf_device(app: &AppHandle) -> &'static str {
    if cfg!(target_os = "macos") || CUDA_FAILED.load(Ordering::Relaxed) {
        return "cpu";
    }
    let setting = app.state::<crate::state::AppState>().settings.lock().unwrap().local_device.clone();
    match setting.as_str() {
        "cuda" => "cuda",
        "auto"
            if nvidia_gpu().is_some()
                && venv_dir(app)
                    .ok()
                    .and_then(|dir| std::fs::read_to_string(dir.join(".ready-cohere")).ok())
                    .is_some_and(|variant| variant == "cuda") =>
        {
            "cuda"
        }
        _ => "cpu",
    }
}

/// Load a model ahead of time so the first dictation doesn't pay for it.
/// A model still to be downloaded is skipped.
pub fn warm(app: &AppHandle, model: &str) -> Result<()> {
    if crate::downloads::find(model).is_some_and(|d| !crate::downloads::is_downloaded(app, d)) {
        return Ok(());
    }
    let mut req = json!({ "cmd": "load", "model": model });
    add_engine(app, model, &mut req)?;
    request_with_fallback(app, req).map(|_| ())
}

/// Point the worker at a complete downloaded model and ensure its engine is installed.
fn add_engine(app: &AppHandle, model: &str, req: &mut serde_json::Value) -> Result<()> {
    let Some(d) = crate::downloads::find(model) else {
        return Ok(());
    };
    if !crate::downloads::is_downloaded(app, d) {
        return Err(anyhow!(t("error.local.notDownloaded")));
    }
    let key = match d.engine {
        Engine::Mlx => {
            ensure_mlx(app)?;
            "mlx"
        }
        Engine::Transformers => {
            ensure_cohere(app)?;
            "hf"
        }
    };
    req[key] = json!(crate::downloads::dir(app, d)?.to_string_lossy());
    Ok(())
}

/// Load `model` in the background as a recording starts, so a worker stopped
/// for being idle is ready again by the time the user finishes speaking.
/// Skipped while the venv or CUDA libraries still need installing (the
/// transcription does that) and when the worker is already busy.
pub fn prewarm(app: &AppHandle, model: &str) {
    let Some(name) = model_name(model) else {
        return;
    };
    if needs_setup(app) || needs_cuda_setup(app, name) || WORKER.try_lock().is_err() {
        return;
    }
    let (app, name) = (app.clone(), name.to_string());
    tauri::async_runtime::spawn_blocking(move || {
        // A failure here shows up again, with its message, when transcribing.
        let _ = warm(&app, &name);
    });
}

/// Stop the worker and free its memory; the next request starts it again.
/// Left alone while a meeting may still send it chunks.
pub fn unload(app: &AppHandle) {
    if crate::meeting::is_active(app) {
        return;
    }
    *WORKER.lock().unwrap() = None;
}

/// Stop the worker once it has gone `local_unload_minutes` without a request.
/// Never while recording, transcribing or in a meeting: a long dictation would
/// otherwise lose the model it is about to use.
pub fn start_idle_unloader(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(15));
        let minutes = app.state::<crate::state::AppState>().settings.lock().unwrap().local_unload_minutes;
        if minutes == 0 || busy(&app) {
            continue;
        }
        // Locked means a request is running: in use, not idle.
        let Ok(mut guard) = WORKER.try_lock() else {
            continue;
        };
        let limit = Duration::from_secs(u64::from(minutes) * 60);
        if guard.as_ref().is_some_and(|w| w.last_used.elapsed() >= limit) {
            *guard = None;
        }
    });
}

fn busy(app: &AppHandle) -> bool {
    use crate::state::{AppState, AppStatus};
    let status = *app.state::<AppState>().status.lock().unwrap();
    matches!(status, AppStatus::Recording | AppStatus::Processing) || crate::meeting::is_active(app)
}

fn cohere_language(lang: &str) -> Option<&str> {
    COHERE_LANGUAGES.contains(&lang).then_some(lang)
}

/// Transcribe a WAV buffer with the given local model (blocking).
pub fn transcribe(
    app: &AppHandle,
    model: &str,
    wav: &[u8],
    opts: &crate::whisper::Options,
) -> Result<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = std::env::temp_dir().join(format!("whisperaround-{stamp}.wav"));
    let mut req = json!({
        "cmd": "transcribe",
        "model": model,
        "path": path.to_string_lossy(),
        "language": opts.language,
    });
    add_engine(app, model, &mut req)?;
    let lang = opts.language.as_str();
    if req.get("hf").is_some() && !lang.is_empty() && cohere_language(lang).is_none() {
        req["language"] = json!("");
        let mut warned = WARNED_LANGUAGE.lock().unwrap();
        if !warned.split('\0').any(|code| code == lang) {
            warned.push_str(lang);
            warned.push('\0');
            drop(warned);
            let _ = app.emit("notice", tf("notice.cohereLanguage", &[("language", &lang)]));
        }
    }
    std::fs::write(&path, wav).map_err(|e| anyhow!(tf("error.local.writeAudio", &[("error", &e)])))?;
    let result = request_with_fallback(app, req);
    let _ = std::fs::remove_file(&path);
    result
}

/// Run `req` on the resolved device. If the GPU fails (libraries missing, no
/// usable driver, worker crash...) retry once on the CPU, stay there for the
/// rest of the session and tell the user.
fn request_with_fallback(app: &AppHandle, req: serde_json::Value) -> Result<String> {
    let hf = req.get("hf").is_some();
    let device = if hf { resolve_hf_device(app) } else { resolve_device(app) };
    if device == "cuda" {
        let mut gpu = req.clone();
        gpu["device"] = json!("cuda");
        let result = if hf {
            request(app, gpu)
        } else {
            ensure_cuda(app).and_then(|()| request(app, gpu))
        };
        match result {
            Ok(text) => return Ok(text),
            Err(e) => {
                CUDA_FAILED.store(true, Ordering::Relaxed);
                let _ = app.emit("notice", tf("notice.cudaFallback", &[("error", &e)]));
            }
        }
    }
    let mut cpu = req;
    cpu["device"] = json!("cpu");
    request(app, cpu)
}

/// Send one request to the worker, (re)starting it if needed.
fn request(app: &AppHandle, req: serde_json::Value) -> Result<String> {
    let mut guard = WORKER.lock().unwrap();
    if guard.is_none() {
        *guard = Some(spawn_worker(app)?);
    }
    let worker = guard.as_mut().unwrap();

    let io = (|| -> Result<Reply> {
        writeln!(worker.stdin, "{req}")?;
        worker.stdin.flush()?;
        let mut line = String::new();
        if worker.stdout.read_line(&mut line)? == 0 {
            return Err(anyhow!(t("error.local.workerExited")));
        }
        Ok(serde_json::from_str(&line)?)
    })();

    worker.last_used = Instant::now();
    match io {
        Ok(r) if r.ok => Ok(r.text),
        Ok(r) => Err(anyhow!(tf("error.local.failed", &[("error", &r.error)]))),
        Err(e) => {
            // Broken pipe / crash: drop it so the next request starts fresh.
            *guard = None;
            Err(e)
        }
    }
}

fn spawn_worker(app: &AppHandle) -> Result<Worker> {
    let python = ensure_venv(app)?;
    let script = venv_dir(app)?.join("fw_server.py");
    std::fs::write(&script, SERVER_SRC)
        .map_err(|e| anyhow!(tf("error.local.writeScript", &[("error", &e)])))?;

    let mut cmd = command(&python);
    #[cfg(target_os = "linux")]
    set_library_path(&mut cmd, &venv_dir(app)?);
    let mut child = cmd
        .arg("-u")
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow!(tf("error.local.start", &[("error", &e)])))?;
    let stdin = child.stdin.take().ok_or_else(|| anyhow!(t("error.local.noPipe")))?;
    let stdout = BufReader::new(child.stdout.take().ok_or_else(|| anyhow!(t("error.local.noPipe")))?);
    Ok(Worker { child, stdin, stdout, last_used: Instant::now() })
}

/// Let the dynamic loader find the pip-installed NVIDIA libraries. It reads
/// `LD_LIBRARY_PATH` at process start, so the worker can't set it itself.
#[cfg(target_os = "linux")]
fn set_library_path(cmd: &mut Command, venv: &Path) {
    let mut dirs = Vec::new();
    let pythons = std::fs::read_dir(venv.join("lib")).into_iter().flatten().flatten();
    for python in pythons {
        let nvidia = python.path().join("site-packages").join("nvidia");
        for pkg in std::fs::read_dir(nvidia).into_iter().flatten().flatten() {
            dirs.push(pkg.path().join("lib"));
        }
    }
    dirs.extend(std::env::var_os("LD_LIBRARY_PATH").iter().flat_map(std::env::split_paths));
    if let Ok(joined) = std::env::join_paths(dirs) {
        cmd.env("LD_LIBRARY_PATH", joined);
    }
}

fn venv_dir(app: &AppHandle) -> Result<PathBuf> {
    let dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| anyhow!(tf("error.dataDir", &[("error", &e)])))?;
    Ok(dir.join("fw-venv"))
}

fn venv_python(venv: &Path) -> PathBuf {
    if cfg!(windows) {
        venv.join("Scripts").join("python.exe")
    } else {
        venv.join("bin").join("python")
    }
}

/// Make sure the private venv exists with faster-whisper installed and return
/// its interpreter. Slow only the first time (creates venv + pip install).
fn ensure_venv(app: &AppHandle) -> Result<PathBuf> {
    let _install = INSTALL.lock().unwrap();
    venv_with_faster_whisper(app)
}

fn venv_with_faster_whisper(app: &AppHandle) -> Result<PathBuf> {
    let venv = venv_dir(app)?;
    let python = venv_python(&venv);
    let ready = venv.join(".ready");
    if ready.exists() && python.exists() {
        return Ok(python);
    }

    if !python.exists() {
        std::fs::create_dir_all(&venv)?;
        create_venv(&venv)?;
    }
    run(
        command(&python).args(["-m", "pip", "install", "--disable-pip-version-check", "faster-whisper"]),
        "pip install faster-whisper",
    )?;
    std::fs::write(&ready, "")?;
    Ok(python)
}

/// Add mlx-whisper to the venv for the downloaded MLX models. It is installed
/// without its declared dependencies, which pull in torch just for
/// its checkpoint converter; the ones transcription needs are listed here.
pub fn ensure_mlx(app: &AppHandle) -> Result<()> {
    let _install = INSTALL.lock().unwrap();
    let ready = venv_dir(app)?.join(".ready-mlx");
    if ready.exists() {
        return Ok(());
    }
    let python = venv_with_faster_whisper(app)?;
    run(
        command(&python).args(["-m", "pip", "install", "--disable-pip-version-check"]).args([
            "mlx",
            "numba",
            "numpy",
            "scipy",
            "tqdm",
            "more-itertools",
            "tiktoken",
            "huggingface_hub",
        ]),
        "pip install mlx",
    )?;
    run(
        command(&python).args(["-m", "pip", "install", "--disable-pip-version-check", "--no-deps", "mlx-whisper"]),
        "pip install mlx-whisper",
    )?;
    std::fs::write(&ready, "")?;
    Ok(())
}

/// Install the Cohere engine in the shared venv. The cu128 wheels support
/// Blackwell GPUs such as the RTX 5060 and bundle the CUDA libraries PyTorch needs.
/// A running worker is dropped afterwards so it doesn't keep packages pip replaced.
pub fn ensure_cohere(app: &AppHandle) -> Result<()> {
    if install_cohere(app)? {
        // Not under INSTALL: `request` takes WORKER first, then INSTALL.
        *WORKER.lock().unwrap() = None;
    }
    Ok(())
}

/// Returns whether something was installed.
fn install_cohere(app: &AppHandle) -> Result<bool> {
    let _install = INSTALL.lock().unwrap();
    let venv = venv_dir(app)?;
    let ready = venv.join(".ready-cohere");
    if ready.exists() {
        return Ok(false);
    }
    let python = venv_with_faster_whisper(app)?;
    let v = output(
        command(&python).args(["-c", "import sys; print('%d.%d' % sys.version_info[:2])"]),
        "python version",
    )?;
    let version = v
        .split_once('.')
        .and_then(|(major, minor)| Some((major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?)));
    if !matches!(version, Some(version) if version >= (3, 11)) {
        return Err(anyhow!(tf("error.local.pythonTooOld", &[("version", &v), ("path", &venv.display())])));
    }
    let cuda = !cfg!(target_os = "macos") && nvidia_gpu().is_some();
    let mut pip = command(&python);
    pip.args(["-m", "pip", "install", "--disable-pip-version-check", "torch", "torchaudio"]);
    if cuda {
        pip.args(["--index-url", "https://download.pytorch.org/whl/cu128"]);
    } else if !cfg!(target_os = "macos") {
        pip.args(["--index-url", "https://download.pytorch.org/whl/cpu"]);
    }
    run(&mut pip, "pip install torch torchaudio")?;
    run(
        command(&python).args(["-m", "pip", "install", "--disable-pip-version-check", "transformers[audio]==5.27.0"]),
        "pip install transformers[audio]",
    )?;
    std::fs::write(&ready, if cuda { "cuda" } else { "cpu" })?;
    Ok(true)
}

/// Add the NVIDIA CUDA libraries (cuBLAS and cuDNN 9, which CTranslate2 4.x
/// expects) to the venv for running models on the GPU. A running worker is
/// dropped afterwards so the next one starts with the library paths set.
pub fn ensure_cuda(app: &AppHandle) -> Result<()> {
    if install_cuda(app)? {
        // Not under INSTALL: `request` takes WORKER first, then INSTALL.
        *WORKER.lock().unwrap() = None;
    }
    Ok(())
}

/// Returns whether something was installed.
fn install_cuda(app: &AppHandle) -> Result<bool> {
    let _install = INSTALL.lock().unwrap();
    let ready = venv_dir(app)?.join(".ready-cuda");
    if ready.exists() {
        return Ok(false);
    }
    let python = venv_with_faster_whisper(app)?;
    run(
        command(&python)
            .args(["-m", "pip", "install", "--disable-pip-version-check"])
            .args(["nvidia-cublas-cu12", "nvidia-cudnn-cu12>=9,<10"]),
        "pip install nvidia-cublas-cu12 nvidia-cudnn-cu12",
    )?;
    std::fs::write(&ready, "")?;
    Ok(true)
}

/// Translation key for where to get Python.
#[cfg(windows)]
const PYTHON_HINT: &str = "error.python.hintWindows";
#[cfg(not(windows))]
const PYTHON_HINT: &str = "error.python.hintMac";

/// Where Python usually lives on macOS (Homebrew on Apple Silicon / Intel,
/// the python.org installer). Apps opened from Finder get a bare
/// `/usr/bin:/bin:/usr/sbin:/sbin` PATH that misses all of them, leaving only
/// the old Command Line Tools Python (or a prompt to install them).
#[cfg(target_os = "macos")]
const MACOS_PYTHON_DIRS: &[&str] = &[
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/Library/Frameworks/Python.framework/Versions/Current/bin",
];

/// System Python launchers to try, in order of preference.
fn python_candidates() -> &'static [(&'static str, &'static [&'static str])] {
    if cfg!(windows) {
        &[("py", &["-3"]), ("python", &[]), ("python3", &[])]
    } else {
        &[("python3", &[]), ("python", &[])]
    }
}

/// Version string (e.g. `"Python 3.12.7"`) of the first working system
/// Python 3, or `None`. On Windows the Microsoft Store `python.exe` alias that
/// exists before Python is installed exits with an error, so it counts as
/// missing.
pub fn detect_python() -> Option<String> {
    python_candidates().iter().find_map(|(exe, pre)| {
        let out = command(Path::new(exe))
            .args(*pre)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        // Python 2 printed its version on stderr; 3.x uses stdout.
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (out.status.success() && text.starts_with("Python 3")).then_some(text)
    })
}

/// Create the venv with the first system Python that works.
fn create_venv(venv: &Path) -> Result<()> {
    let mut last_err = anyhow!(t("error.python.notFound"));
    for (exe, pre) in python_candidates() {
        let mut cmd = command(Path::new(exe));
        cmd.args(*pre).arg("-m").arg("venv").arg(venv);
        match run(&mut cmd, "python -m venv") {
            Ok(()) => return Ok(()),
            Err(e) => last_err = e,
        }
    }
    Err(anyhow!(tf("error.python.missing", &[("hint", &t(PYTHON_HINT)), ("error", &last_err)])))
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    output(cmd, what).map(|_| ())
}

fn output(cmd: &mut Command, what: &str) -> Result<String> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| anyhow!(tf("error.command.spawn", &[("command", &what), ("error", &e)])))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail: String = stderr.lines().rev().take(3).collect::<Vec<_>>().join(" | ");
    Err(anyhow!(tf("error.command.failed", &[("command", &what), ("output", &tail)])))
}

/// A `Command` with UTF-8 stdio and, on Windows, no flashing console window.
fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
    // A changed child PATH is also the one used to look up `program`.
    #[cfg(target_os = "macos")]
    cmd.env("PATH", macos_path(std::env::var_os("PATH")));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `PATH` with the usual Python install dirs first, then the inherited one.
#[cfg(target_os = "macos")]
fn macos_path(inherited: Option<std::ffi::OsString>) -> std::ffi::OsString {
    let extra = MACOS_PYTHON_DIRS.iter().map(PathBuf::from);
    let rest = inherited
        .as_deref()
        .map(|p| std::env::split_paths(p).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let dirs: Vec<PathBuf> = extra.chain(rest).filter(|d| seen.insert(d.clone())).collect();
    std::env::join_paths(dirs).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cohere_language_accepts_only_supported_codes() {
        for &lang in COHERE_LANGUAGES {
            assert_eq!(cohere_language(lang), Some(lang));
        }
        assert_eq!(cohere_language(""), None);
        assert_eq!(cohere_language("ca"), None);
        assert_eq!(cohere_language("en-US"), None);
    }

    #[test]
    fn only_prefixed_ids_are_local() {
        assert_eq!(model_name("local:medium"), Some("medium"));
        assert_eq!(model_name("gpt-transcribe"), None);
        assert_eq!(model_name("gpt-live-transcribe"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_path_puts_python_dirs_first_without_duplicates() {
        let path = macos_path(Some("/usr/bin:/opt/homebrew/bin:/bin".into()));
        assert_eq!(
            path,
            "/opt/homebrew/bin:/usr/local/bin:/Library/Frameworks/Python.framework/Versions/Current/bin:/usr/bin:/bin"
        );
    }
}
