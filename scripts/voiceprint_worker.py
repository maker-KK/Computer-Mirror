#!/usr/bin/env python3
"""Persistent CPU ONNX worker for 3D-Speaker CAM++ (`3dspeaker_campplus.onnx`, 192-dim).

Protocol (UTF-8 JSON lines over stdin/stdout):
  Boot -> {"ready":true,"model":"...","dim":192,"provider":"CPUExecutionProvider"}
  Req  -> {"op":"ping"} | {"op":"embed","pcm16_b64":"..."} | {"op":"quit"}
  Resp -> {"ok":true,"dim":192,"ms":18.4,"embedding":[...]} | {"ok":false,"error":"..."}

Pure numpy + onnxruntime (Kaldi-compatible 80-dim log-Mel FBank + CMN). Zero PyTorch/torchaudio/GPU.
"""
from __future__ import annotations

import base64
import json
import sys
import time
from pathlib import Path

import numpy as np
import onnxruntime as ort


SAMPLE_RATE = 16000
FRAME_LEN = 400    # 25 ms
FRAME_STEP = 160   # 10 ms
N_FFT = 512
N_MELS = 80
F_LOW = 20.0
F_HIGH = 7600.0
PREEMPH = 0.97
EPS = 1e-10


def _hz_to_mel(hz: np.ndarray | float) -> np.ndarray | float:
    return 1127.0 * np.log(1.0 + np.asarray(hz, dtype=np.float64) / 700.0)


def _mel_to_hz(mel: np.ndarray) -> np.ndarray:
    return 700.0 * (np.exp(mel / 1127.0) - 1.0)


def _build_mel_filterbank() -> np.ndarray:
    num_bins = N_FFT // 2 + 1
    fft_freqs = np.linspace(0.0, SAMPLE_RATE / 2.0, num_bins, dtype=np.float64)
    mel_low = _hz_to_mel(F_LOW)
    mel_high = _hz_to_mel(F_HIGH)
    mel_points = np.linspace(mel_low, mel_high, N_MELS + 2, dtype=np.float64)
    hz_points = _mel_to_hz(mel_points)

    fb = np.zeros((N_MELS, num_bins), dtype=np.float64)
    for m in range(N_MELS):
        left, center, right = hz_points[m], hz_points[m + 1], hz_points[m + 2]
        up = (fft_freqs - left) / max(center - left, EPS)
        down = (right - fft_freqs) / max(right - center, EPS)
        fb[m] = np.maximum(0.0, np.minimum(up, down))
    return fb.astype(np.float32)


def _build_povey_window() -> np.ndarray:
    # Kaldi Povey window = Hann(N)^0.85
    n = np.arange(FRAME_LEN, dtype=np.float64)
    hann = 0.5 - 0.5 * np.cos(2.0 * np.pi * n / max(FRAME_LEN - 1, 1))
    return np.power(np.maximum(hann, 0.0), 0.85).astype(np.float32)


_MEL_FB = _build_mel_filterbank()
_POVEY = _build_povey_window()


def compute_kaldi_fbank80(pcm16_bytes: bytes) -> np.ndarray:
    usable = len(pcm16_bytes) & ~1
    if usable < FRAME_LEN * 2:
        raise ValueError("audio too short for fbank")
    wav = np.frombuffer(pcm16_bytes[:usable], dtype="<i2").astype(np.float32)
    # Remove DC offset across utterance while keeping Kaldi int16-scale magnitude
    if wav.size < FRAME_LEN:
        raise ValueError("audio too short for fbank")

    num_frames = 1 + (wav.size - FRAME_LEN) // FRAME_STEP
    strides = (FRAME_STEP * wav.strides[0], wav.strides[0])
    frames = np.lib.stride_tricks.as_strided(wav, shape=(num_frames, FRAME_LEN), strides=strides).copy()
    frames -= frames.mean(axis=1, keepdims=True)
    # Pre-emphasis per frame matching Kaldi remove_dc_offset + preemph
    frames[:, 1:] -= PREEMPH * frames[:, :-1]
    frames[:, 0] *= (1.0 - PREEMPH)
    frames *= _POVEY[None, :]

    spec = np.fft.rfft(frames, n=N_FFT, axis=1)
    power = (spec.real * spec.real + spec.imag * spec.imag).astype(np.float32)
    mel_energy = np.matmul(power, _MEL_FB.T)
    fbank = np.log(np.maximum(mel_energy, 1e-6))
    # Utterance-level CMN (matches 3D-Speaker CAM++ inference!)
    fbank -= fbank.mean(axis=0, keepdims=True)
    return fbank.astype(np.float32)[None, :, :]  # (1, T, 80)


def main() -> int:
    model_path = Path(sys.argv[1]) if len(sys.argv) > 1 else (
        Path.home() / "AppData/Roaming/ComputerMirror/models/3dspeaker_campplus.onnx"
    )
    if not model_path.is_file():
        sys.stdout.write(json.dumps({"ready": False, "error": f"model not found: {model_path}"}) + "\n")
        sys.stdout.flush()
        return 2

    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 2
    opts.inter_op_num_threads = 1
    opts.log_severity_level = 3
    sess = ort.InferenceSession(str(model_path), sess_options=opts, providers=["CPUExecutionProvider"])
    in_name = sess.get_inputs()[0].name
    out_name = sess.get_outputs()[0].name
    out_shape = sess.get_outputs()[0].shape
    dim = int(out_shape[-1]) if out_shape and isinstance(out_shape[-1], int) else 192

    # One tiny warm-up pass so first live utterance is instant
    dummy = np.zeros((1, 40, N_MELS), dtype=np.float32)
    _ = sess.run([out_name], {in_name: dummy})

    sys.stdout.write(json.dumps({
        "ready": True,
        "model": str(model_path),
        "dim": dim,
        "provider": "CPUExecutionProvider",
    }) + "\n")
    sys.stdout.flush()

    for line in sys.stdin:
        raw = line.strip()
        if not raw:
            continue
        try:
            req = json.loads(raw)
            op = str(req.get("op", "")).lower()
            if op == "quit":
                sys.stdout.write('{"ok":true,"op":"quit"}\n')
                sys.stdout.flush()
                return 0
            if op == "ping":
                sys.stdout.write(json.dumps({"ok": True, "op": "ping", "dim": dim}) + "\n")
                sys.stdout.flush()
                continue
            if op == "embed":
                t0 = time.perf_counter()
                pcm_b64 = req.get("pcm16_b64", "")
                pcm = base64.b64decode(pcm_b64)
                feat = compute_kaldi_fbank80(pcm)
                vec = sess.run([out_name], {in_name: feat})[0][0].astype(np.float32)
                norm = float(np.linalg.norm(vec))
                if norm > 1e-8:
                    vec = vec / norm
                ms = (time.perf_counter() - t0) * 1000.0
                sys.stdout.write(json.dumps({
                    "ok": True,
                    "dim": int(vec.shape[0]),
                    "ms": round(ms, 2),
                    "embedding": [round(float(x), 6) for x in vec],
                }) + "\n")
                sys.stdout.flush()
                continue
            sys.stdout.write(json.dumps({"ok": False, "error": f"unknown op: {op}"}) + "\n")
            sys.stdout.flush()
        except Exception as exc:
            sys.stdout.write(json.dumps({"ok": False, "error": str(exc)}) + "\n")
            sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
