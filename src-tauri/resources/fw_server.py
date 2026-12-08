# -*- coding: utf-8 -*-
"""Local transcription worker for WhisperAround.

Spawned by the Rust backend (`src-tauri/src/local.rs`) and kept alive so the
model stays loaded between dictations; the backend stops it when it sits idle. Speaks JSON lines over stdin/stdout:

    -> {"cmd": "load", "model": "small", "device": "cpu"}
    -> {"cmd": "transcribe", "model": "medium", "device": "cuda", "path": "C:/.../audio.wav"}
    -> {"cmd": "load", "model": "turbo", "mlx": "/.../whisper-large-v3-turbo"}
    -> {"cmd": "load", "model": "cohere-nano", "hf": "/.../cohere-transcribe-2.0-nano", "device": "cuda"}
    -> {"cmd": "cuda"}
    <- {"ok": true, "text": "..."} | {"ok": false, "error": "..."}

`device` is `cpu` (int8) or `cuda` (float16, needs the NVIDIA wheels in this
venv); the last model used stays loaded, keyed by (name, device). `cuda` replies with the number of
CUDA devices CTranslate2 sees.

Models are fetched from (or reused in) the Hugging Face cache, so the
`Systran/faster-whisper-*` checkpoints already downloaded are not fetched again.
Requests with an `mlx` folder run that (already downloaded) checkpoint with
mlx-whisper on the Apple Silicon GPU instead (`device` is ignored there).
Requests with an `hf` folder run the Cohere checkpoint with Transformers.
"""
import json
import os
import site
import sys
import sysconfig
import wave

# Libraries may print to stdout; keep that channel for the protocol only.
PROTO = sys.stdout
sys.stdout = sys.stderr

COMPUTE = {"cpu": "int8", "cuda": "float16"}
SR = 16000  # what Whisper expects
_models = {}


def register_nvidia_dlls():
    """Make the pip-installed cuBLAS / cuDNN DLLs loadable on Windows (Linux
    gets LD_LIBRARY_PATH from the parent process). Must run before
    ctranslate2 is imported."""
    if sys.platform != "win32":
        return
    roots = set(site.getsitepackages()) | {sysconfig.get_paths()["purelib"]}
    for root in roots:
        nvidia = os.path.join(root, "nvidia")
        if not os.path.isdir(nvidia):
            continue
        for pkg in os.listdir(nvidia):
            bin_dir = os.path.join(nvidia, pkg, "bin")
            if os.path.isdir(bin_dir):
                os.add_dll_directory(bin_dir)
                os.environ["PATH"] = bin_dir + os.pathsep + os.environ.get("PATH", "")


register_nvidia_dlls()


def reply(obj):
    PROTO.write(json.dumps(obj) + "\n")
    PROTO.flush()


def get_model(name, device="cpu"):
    key = (name, device)
    if key not in _models:
        from faster_whisper import WhisperModel

        # One model at a time: switching models frees the previous one.
        drop_models()
        _models[key] = WhisperModel(name, device=device, compute_type=COMPUTE[device])
    return _models[key]


def drop_models():
    """Free models held by this worker (RAM and VRAM)."""
    if _models:
        _models.clear()
        import gc

        gc.collect()
        torch = sys.modules.get("torch")
        if torch is not None and torch.cuda.is_available():
            torch.cuda.empty_cache()


def get_cohere(folder, device):
    key = ("hf", folder, device)
    if key not in _models:
        drop_models()

        import torch
        from transformers import AutoModelForSpeechSeq2Seq, AutoProcessor

        if device == "cuda" and not torch.cuda.is_available():
            raise RuntimeError("torch can't see a CUDA GPU")
        dtype = torch.bfloat16 if device == "cuda" else torch.float32
        processor = AutoProcessor.from_pretrained(folder)
        model = AutoModelForSpeechSeq2Seq.from_pretrained(folder, dtype=dtype).to(device)
        model.eval()
        _models[key] = (processor, model)
    return _models[key]


def transcribe_cohere(folder, audio, language, device):
    import torch

    processor, model = get_cohere(folder, device)
    with torch.inference_mode():
        inputs = processor.apply_transcription_request(
            audio, language=language or None, transcript_mode="clean"
        ).to(model.device, dtype=model.dtype)
        outputs = model.generate(**inputs)
        return processor.decode(
            outputs, skip_special_tokens=True, audio_chunk_index=inputs["audio_chunk_index"]
        )[0].strip()


def load_wav(path):
    """16-bit mono WAV -> float32 @ 16 kHz, without PyAV (whose newer releases
    break faster-whisper's own decoder)."""
    import numpy as np

    with wave.open(path, "rb") as w:
        rate, channels = w.getframerate(), w.getnchannels()
        pcm = np.frombuffer(w.readframes(w.getnframes()), dtype=np.int16)
    audio = pcm.astype(np.float32) / 32768.0
    if channels > 1:
        audio = audio.reshape(-1, channels).mean(axis=1)
    if rate != SR and audio.size:
        n = int(round(audio.size * SR / rate))
        audio = np.interp(
            np.linspace(0, audio.size - 1, n), np.arange(audio.size), audio
        ).astype(np.float32)
    return audio


def speech_only(audio):
    """Drop the silences with faster-whisper's VAD (mlx-whisper has none and
    makes up text over silence). Empty when nobody spoke."""
    import numpy as np
    from faster_whisper.vad import VadOptions, get_speech_timestamps

    spans = get_speech_timestamps(audio, VadOptions(min_silence_duration_ms=500))
    if not spans:
        return audio[:0]
    return np.concatenate([audio[s["start"]:s["end"]] for s in spans])


def transcribe_mlx(folder, audio, language=None):
    import mlx_whisper

    drop_models()  # mlx-whisper keeps its own (single) model

    result = mlx_whisper.transcribe(
        audio,
        path_or_hf_repo=folder,
        verbose=None,  # no progress bar
        condition_on_previous_text=False,
        language=language or None,
    )
    return " ".join(s["text"].strip() for s in result["segments"] if s["text"].strip())


def warm_mlx(folder):
    """Load the weights and compile the GPU kernels on a second of silence."""
    import numpy as np

    transcribe_mlx(folder, np.zeros(SR, dtype=np.float32))


def transcribe(name, path, language=None, mlx=None, device="cpu", hf=None):
    if hf:
        audio = speech_only(load_wav(path))
        return transcribe_cohere(hf, audio, language, device) if audio.size else ""
    if mlx:
        audio = speech_only(load_wav(path))
        return transcribe_mlx(mlx, audio, language) if audio.size else ""
    segments, _info = get_model(name, device).transcribe(
        load_wav(path),
        beam_size=5,
        vad_filter=True,
        condition_on_previous_text=False,
        language=language or None,
    )
    return " ".join(s.text.strip() for s in segments if s.text.strip())


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            cmd = req.get("cmd")
            if cmd == "load" and req.get("mlx"):
                warm_mlx(req["mlx"])
                reply({"ok": True, "text": ""})
            elif cmd == "load" and req.get("hf"):
                get_cohere(req["hf"], req.get("device", "cpu"))
                reply({"ok": True, "text": ""})
            elif cmd == "load":
                get_model(req["model"], req.get("device", "cpu"))
                reply({"ok": True, "text": ""})
            elif cmd == "transcribe":
                reply({
                    "ok": True,
                    "text": transcribe(
                        req["model"],
                        req["path"],
                        req.get("language"),
                        req.get("mlx"),
                        req.get("device", "cpu"),
                        req.get("hf"),
                    ),
                })
            elif cmd == "cuda":
                import ctranslate2

                reply({"ok": True, "text": str(ctranslate2.get_cuda_device_count())})
            else:
                reply({"ok": False, "error": "comando desconocido: %s" % cmd})
        except Exception as e:  # report every failure back instead of dying
            reply({"ok": False, "error": "%s: %s" % (type(e).__name__, e)})


if __name__ == "__main__":
    main()
