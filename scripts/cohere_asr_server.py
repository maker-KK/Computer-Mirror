#!/usr/bin/env python3
"""Loopback-only OpenAI-compatible STT server for CohereLabs/cohere-transcribe-2.0.

Drop-in local ASR backend for Computer Mirror Dive (`asr_endpoint`, e.g.
`http://127.0.0.1:17496/v1/audio/transcriptions`).

Requirements (CUDA GPU recommended, ~4.1 GiB VRAM in BF16):
    pip install "transformers>=5.27.0" torch soundfile numpy fastapi uvicorn python-multipart

Usage:
    python scripts/cohere_asr_server.py --host 127.0.0.1 --port 17496
"""

from __future__ import annotations

import argparse
import asyncio
import gc
import io
import ipaddress
import logging
import math
import os
import subprocess
import time
from contextlib import asynccontextmanager
from urllib.parse import urlsplit

import numpy as np
import soundfile as sf
import torch
import uvicorn
from fastapi import FastAPI, File, Form, HTTPException, Request, UploadFile
from fastapi.responses import JSONResponse, PlainTextResponse
from transformers import AutoModelForSpeechSeq2Seq, AutoProcessor

TARGET_SR = 16000
MAX_UPLOAD_BYTES = 25 * 1024 * 1024
ALLOWED_HOSTS = frozenset({"127.0.0.1", "localhost", "[::1]"})
LOOPBACK_NETS = (
    ipaddress.ip_network("127.0.0.0/8"),
    ipaddress.ip_network("::1/128"),
)

LANG_ALIASES = {
    "ko": "ko",
    "ko-kr": "ko",
    "kor": "ko",
    "korean": "ko",
    "en": "en",
    "en-us": "en",
    "en-gb": "en",
    "eng": "en",
    "english": "en",
    "ja": "ja",
    "ja-jp": "ja",
    "japanese": "ja",
    "zh": "zh",
    "zh-cn": "zh",
    "zh-tw": "zh",
    "chinese": "zh",
    "es": "es",
    "fr": "fr",
    "de": "de",
    "pt": "pt",
    "it": "it",
    "nl": "nl",
    "pl": "pl",
    "ar": "ar",
    "vi": "vi",
    "ru": "ru",
    "tr": "tr",
    "id": "id",
    "th": "th",
    "hi": "hi",
}

logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
LOGGER = logging.getLogger("cohere-asr")


def _normalize_language(raw: str | None) -> str | None:
    if not raw:
        return None
    s = raw.strip().lower().replace("_", "-")
    if not s or s in ("auto", "detect", "none", "null"):
        return None
    if s in LANG_ALIASES:
        return LANG_ALIASES[s]
    base = s.split("-", 1)[0]
    if base in LANG_ALIASES:
        return LANG_ALIASES[base]
    return base if len(base) == 2 and base.isalpha() else None


def _is_loopback_ip(remote: str | None) -> bool:
    if not remote:
        return False
    try:
        addr = ipaddress.ip_address(remote)
    except ValueError:
        return False
    if isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped:
        addr = addr.ipv4_mapped
    return any(addr in net for net in LOOPBACK_NETS)


def _normalize_host(host_header: str) -> str:
    h = host_header.strip().lower()
    if h.startswith("["):
        end = h.find("]")
        return h[: end + 1] if end != -1 else h
    if h.count(":") == 1:
        return h.split(":", 1)[0]
    return h


def _origin_allowed(origin: str | None) -> bool:
    if origin is None:
        return True
    parsed = urlsplit(origin.strip())
    if parsed.scheme not in ("http", "https"):
        return False
    if parsed.username or parsed.password or parsed.path not in ("", "/"):
        return False
    return (parsed.hostname or "").lower() in ("127.0.0.1", "localhost", "::1")


def _resample_to_16k(audio: np.ndarray, sr: int) -> np.ndarray:
    if sr == TARGET_SR or len(audio) == 0:
        return audio.astype(np.float32, copy=False)
    try:
        from scipy.signal import resample_poly

        g = math.gcd(sr, TARGET_SR)
        return np.asarray(resample_poly(audio, TARGET_SR // g, sr // g), dtype=np.float32)
    except Exception:
        new_len = max(1, int(round(len(audio) * TARGET_SR / sr)))
        x_old = np.linspace(0.0, 1.0, num=len(audio), endpoint=False)
        x_new = np.linspace(0.0, 1.0, num=new_len, endpoint=False)
        return np.interp(x_new, x_old, audio).astype(np.float32)


def _decode_audio_to_16k_mono(raw: bytes) -> np.ndarray:
    try:
        audio, sr = sf.read(io.BytesIO(raw), dtype="float32", always_2d=False)
        if audio.ndim > 1:
            audio = np.mean(audio, axis=1, dtype=np.float32)
        return _resample_to_16k(audio, int(sr))
    except Exception:
        proc = subprocess.run(
            [
                "ffmpeg",
                "-nostdin",
                "-loglevel",
                "error",
                "-i",
                "pipe:0",
                "-f",
                "f32le",
                "-ac",
                "1",
                "-ar",
                str(TARGET_SR),
                "pipe:1",
            ],
            input=raw,
            capture_output=True,
            timeout=15,
            check=False,
        )
        if proc.returncode != 0 or not proc.stdout:
            err = proc.stderr.decode("utf-8", errors="replace").strip()[:200]
            raise ValueError(f"Unable to decode audio payload: {err or 'unsupported format'}")
        return np.frombuffer(proc.stdout, dtype=np.float32).copy()


def build_app(model_id: str, max_new_tokens: int = 256, offline: bool = False) -> FastAPI:
    state: dict = {
        "ready": False,
        "processor": None,
        "model": None,
        "load_seconds": None,
        "started_at": time.monotonic(),
    }
    gpu_lock = asyncio.Lock()

    def _load() -> None:
        t0 = time.perf_counter()
        device = "cuda:0" if torch.cuda.is_available() else "cpu"
        dtype = torch.bfloat16 if device.startswith("cuda") else torch.float32
        kwargs = {"local_files_only": offline}
        processor = AutoProcessor.from_pretrained(model_id, **kwargs)
        model = AutoModelForSpeechSeq2Seq.from_pretrained(
            model_id, dtype=dtype, device_map=device, **kwargs
        ).eval()
        if getattr(model, "generation_config", None) is not None:
            model.generation_config.max_length = None

        warmup = np.zeros(int(TARGET_SR * 0.2), dtype=np.float32)
        inputs = processor.apply_transcription_request(warmup, language="en").to(
            model.device, dtype=model.dtype
        )
        with torch.inference_mode():
            _ = model.generate(**inputs, max_new_tokens=8)
        if device.startswith("cuda"):
            torch.cuda.synchronize()

        state["processor"] = processor
        state["model"] = model
        state["load_seconds"] = round(time.perf_counter() - t0, 2)
        state["ready"] = True
        LOGGER.info("Loaded %s on %s in %.2fs", model_id, device, state["load_seconds"])

    def _transcribe(audio: np.ndarray, lang: str | None) -> tuple[str, float]:
        processor = state["processor"]
        model = state["model"]
        t0 = time.perf_counter()
        try:
            inputs = processor.apply_transcription_request(audio, language=lang).to(
                model.device, dtype=model.dtype
            )
        except Exception:
            inputs = processor.apply_transcription_request(audio, language=None).to(
                model.device, dtype=model.dtype
            )
        with torch.inference_mode():
            outputs = model.generate(**inputs, max_new_tokens=max_new_tokens)
        decoded = processor.decode(
            outputs,
            skip_special_tokens=True,
            audio_chunk_index=inputs["audio_chunk_index"],
        )
        if model.device.type == "cuda":
            torch.cuda.synchronize()
        text = (decoded[0] if decoded else "").strip()
        return text, round((time.perf_counter() - t0) * 1000.0, 1)

    @asynccontextmanager
    async def lifespan(_app: FastAPI):
        await asyncio.to_thread(_load)
        try:
            yield
        finally:
            state["ready"] = False
            state["model"] = None
            state["processor"] = None
            gc.collect()
            if torch.cuda.is_available():
                torch.cuda.empty_cache()

    app = FastAPI(title="Computer Mirror Local Cohere Transcribe 2.0 STT", lifespan=lifespan)

    @app.middleware("http")
    async def loopback_security(request: Request, call_next):
        client_host = request.client.host if request.client else None
        if not _is_loopback_ip(client_host):
            return JSONResponse({"error": "Forbidden: loopback only"}, status_code=403)
        if _normalize_host(request.headers.get("host", "")) not in ALLOWED_HOSTS:
            return JSONResponse({"error": "Forbidden: invalid Host header"}, status_code=403)
        origin = request.headers.get("origin")
        if not _origin_allowed(origin):
            return JSONResponse({"error": "Forbidden: cross-origin blocked"}, status_code=403)
        resp = await call_next(request)
        resp.headers["X-Content-Type-Options"] = "nosniff"
        resp.headers["Referrer-Policy"] = "no-referrer"
        return resp

    @app.get("/health")
    async def health():
        vram_mib = (
            round(torch.cuda.memory_allocated() / (1024 * 1024))
            if torch.cuda.is_available() and state["ready"]
            else 0
        )
        return {
            "status": "ok" if state["ready"] else "loading",
            "ready": state["ready"],
            "model": model_id,
            "vram_mib": vram_mib,
            "load_seconds": state["load_seconds"],
        }

    @app.get("/v1/models")
    async def list_models():
        now = int(time.time())
        return {
            "object": "list",
            "data": [
                {"id": "cohere-transcribe-2.0", "object": "model", "created": now, "owned_by": "CohereLabs"},
                {"id": model_id, "object": "model", "created": now, "owned_by": "CohereLabs"},
            ],
        }

    @app.post("/v1/audio/transcriptions")
    async def transcriptions(
        file: UploadFile = File(...),
        model: str = Form("cohere-transcribe-2.0"),
        language: str | None = Form(None),
        response_format: str = Form("json"),
    ):
        if not state["ready"]:
            raise HTTPException(status_code=503, detail="Model is loading")
        raw = await file.read(MAX_UPLOAD_BYTES + 1)
        if not raw:
            raise HTTPException(status_code=400, detail="Empty audio upload")
        if len(raw) > MAX_UPLOAD_BYTES:
            raise HTTPException(status_code=413, detail="Audio exceeds 25 MB limit")
        try:
            audio = await asyncio.to_thread(_decode_audio_to_16k_mono, raw)
        except ValueError as exc:
            raise HTTPException(status_code=400, detail=str(exc)) from exc

        if len(audio) < int(TARGET_SR * 0.05) or float(np.max(np.abs(audio))) < 1e-6:
            text, infer_ms = "", 0.0
        else:
            lang = _normalize_language(language)
            async with gpu_lock:
                text, infer_ms = await asyncio.to_thread(_transcribe, audio, lang)

        fmt = (response_format or "json").strip().lower()
        if fmt == "text":
            return PlainTextResponse(text)
        if fmt == "verbose_json":
            return JSONResponse(
                {
                    "task": "transcribe",
                    "language": _normalize_language(language) or "auto",
                    "duration": round(len(audio) / float(TARGET_SR), 3),
                    "text": text,
                    "model": model_id,
                    "inference_ms": infer_ms,
                }
            )
        return JSONResponse({"text": text})

    return app


def main() -> None:
    parser = argparse.ArgumentParser(description="Loopback OpenAI-compatible Cohere Transcribe 2.0 STT server")
    parser.add_argument("--host", default="127.0.0.1", help="Bind address (default: 127.0.0.1)")
    parser.add_argument("--port", type=int, default=17496, help="Bind port (default: 17496)")
    parser.add_argument(
        "--model",
        default=os.environ.get("COHERE_ASR_MODEL_ID", "CohereLabs/cohere-transcribe-2.0"),
        help="Hugging Face model ID",
    )
    parser.add_argument("--offline", action="store_true", help="Load from local Hugging Face cache only")
    args = parser.parse_args()

    if args.host not in ("127.0.0.1", "::1", "localhost"):
        raise SystemExit("Refusing non-loopback bind address for security.")

    app = build_app(args.model, offline=args.offline)
    uvicorn.run(app, host=args.host, port=args.port, log_level="warning")


if __name__ == "__main__":
    main()
