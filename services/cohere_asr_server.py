#!/usr/bin/env python3
# SPDX-License-Identifier: MIT
"""Zero-VRAM CPU speech-to-text server for Open Skydive using Cohere Transcribe 2 Nano (INT8 ONNX).

Serves the exact OpenAI-style local HTTP contract expected by `rt-voice`:
  - GET  /health
  - GET  /v1/models
  - POST /v1/audio/transcriptions
      JSON body: {"model":"cohere-transcribe-2-nano","language":"auto","mode":"clean","audio_wav_base64":"..."}
      or raw audio/wav bytes

Runs 100% on CPU via ONNX Runtime (`CPUExecutionProvider`), keeping 100% of GPU
VRAM free for Qwen4-35B-A3B. Auto-downloads the Apache-2.0 INT8 ONNX weights
(~641 MB) on first launch if absent.
"""

from __future__ import annotations

import argparse
import base64
import io
import json
import os
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

import numpy as np
import onnxruntime as ort
import soundfile as sf
from tokenizers import Tokenizer
from transformers import CohereAsrFeatureExtractor

DEFAULT_MODEL_REPO = "Masterx/cohere-transcribe-2.0-nano-ONNX"
DEFAULT_MODEL_DIR = r"D:\models\cohere-transcribe-2.0-nano-onnx"
SUPPORTED_LANGS = {
    "ar", "de", "el", "en", "es", "fr", "it",
    "ja", "ko", "nl", "pl", "pt", "vi", "zh",
}
REQUIRED_FILES = [
    "onnx/encoder_model_int8.onnx",
    "onnx/encoder_model_int8.onnx_data",
    "onnx/decoder_model_merged_int8.onnx",
    "onnx/decoder_model_merged_int8.onnx_data",
    "tokenizer.json",
    "tokenizer_config.json",
    "processor_config.json",
    "config.json",
    "generation_config.json",
]
LANG_TAG_RE = re.compile(r"<\|([a-z]{2})\|>")


def ensure_model_downloaded(model_dir: Path, repo_id: str = DEFAULT_MODEL_REPO) -> Path:
    enc = model_dir / "onnx" / "encoder_model_int8.onnx"
    dec = model_dir / "onnx" / "decoder_model_merged_int8.onnx"
    tok = model_dir / "tokenizer.json"
    if enc.exists() and dec.exists() and tok.exists():
        return model_dir

    from huggingface_hub import snapshot_download

    model_dir.mkdir(parents=True, exist_ok=True)
    print(f"[cohere-asr] downloading INT8 ONNX model from {repo_id} -> {model_dir}", flush=True)
    snapshot_download(
        repo_id=repo_id,
        local_dir=str(model_dir),
        allow_patterns=REQUIRED_FILES,
    )
    return model_dir


def resample_to_16k_mono(audio: np.ndarray, sr: int) -> np.ndarray:
    if audio.ndim > 1:
        audio = audio.mean(axis=1)
    audio = np.asarray(audio, dtype=np.float32)
    if sr == 16000 or len(audio) == 0:
        return audio
    # Fast linear/polyphase resample without slow startup overhead
    try:
        from math import gcd
        from scipy.signal import resample_poly

        g = gcd(16000, sr)
        return resample_poly(audio, 16000 // g, sr // g).astype(np.float32)
    except Exception:
        new_len = max(1, int(round(len(audio) * 16000.0 / sr)))
        x_old = np.linspace(0.0, 1.0, len(audio), endpoint=False)
        x_new = np.linspace(0.0, 1.0, new_len, endpoint=False)
        return np.interp(x_new, x_old, audio).astype(np.float32)


class CohereTranscribeNanoCpu:
    def __init__(self, model_dir: Path, threads: int = 8) -> None:
        self.model_dir = ensure_model_downloaded(model_dir)
        self.lock = threading.Lock()

        t0 = time.perf_counter()
        self.tokenizer = Tokenizer.from_file(str(self.model_dir / "tokenizer.json"))
        self.vocab: dict[str, int] = self.tokenizer.get_vocab()
        self.id_to_tok: dict[int, str] = {v: k for k, v in self.vocab.items()}
        self.eos_id = self.vocab["<|endoftext|>"]

        self.feature_extractor = CohereAsrFeatureExtractor(
            feature_size=128,
            sampling_rate=16000,
            n_fft=512,
            win_length=400,
            hop_length=160,
            preemphasis=0.97,
            padding_value=0.0,
            dither=1e-5,
        )

        so = ort.SessionOptions()
        so.intra_op_num_threads = max(1, min(threads, os.cpu_count() or 4))
        so.inter_op_num_threads = 1
        so.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL

        enc_path = self.model_dir / "onnx" / "encoder_model_int8.onnx"
        dec_path = self.model_dir / "onnx" / "decoder_model_merged_int8.onnx"
        self.enc = ort.InferenceSession(str(enc_path), so, providers=["CPUExecutionProvider"])
        self.dec = ort.InferenceSession(str(dec_path), so, providers=["CPUExecutionProvider"])

        self.enc_out_names = [o.name for o in self.enc.get_outputs()]
        self.dec_in_map = {i.name: i for i in self.dec.get_inputs()}
        self.dec_out_names = [o.name for o in self.dec.get_outputs()]
        self.past_names = [n for n in self.dec_in_map if n.startswith("past_key_values.")]
        first_past = self.dec_in_map[self.past_names[0]]
        self.kv_dtype = np.float16 if "float16" in first_past.type else np.float32
        self.kv_heads = int(first_past.shape[1])
        self.kv_dim = int(first_past.shape[3])

        load_ms = (time.perf_counter() - t0) * 1000.0
        print(
            f"[cohere-asr] loaded Cohere Transcribe 2 Nano INT8 on CPU "
            f"({so.intra_op_num_threads} threads, 0 MB VRAM) in {load_ms:.0f} ms",
            flush=True,
        )
        # Warm up ONNX kernels once so the first live spoken utterance has zero JIT lag.
        self._warmup()

    def _warmup(self) -> None:
        t0 = time.perf_counter()
        # Non-zero synthetic noise warms BOTH CohereAsrFeatureExtractor (STFT/mel)
        # AND ONNX Runtime CPU kernels so the first real spoken utterance hits ~160ms.
        rng = np.random.default_rng(0)
        dummy = rng.normal(0.0, 0.01, 8000).astype(np.float32)
        self.transcribe_array(dummy, sr=16000, language="en", mode="clean", max_new=4)
        print(f"[cohere-asr] CPU kernel + mel warmup complete in {(time.perf_counter() - t0)*1000:.0f} ms", flush=True)

    def _build_prompt_ids(self, language: str | None, mode: str) -> list[int]:
        mode_tok = "<|clean|>" if (mode or "clean").lower() == "clean" else "<|verbatim|>"
        if mode_tok not in self.vocab:
            mode_tok = "<|verbatim|>"

        lang_norm = (language or "auto").strip().lower()
        if lang_norm in ("", "auto", "none", "unk"):
            lang_tok = "<|unklang|>"
        elif lang_norm in SUPPORTED_LANGS and f"<|{lang_norm}|>" in self.vocab:
            lang_tok = f"<|{lang_norm}|>"
        else:
            lang_tok = "<|unklang|>"

        tokens = [
            "▁",
            "<|startofcontext|>",
            "<|startoftranscript|>",
            "<|pnc|>",
            mode_tok,
            lang_tok,
        ]
        return [self.vocab[t] for t in tokens if t in self.vocab]

    def transcribe_array(
        self,
        audio: np.ndarray,
        sr: int = 16000,
        language: str = "auto",
        mode: str = "clean",
        max_new: int = 160,
    ) -> dict[str, Any]:
        t0 = time.perf_counter()
        mono = resample_to_16k_mono(audio, sr)
        if len(mono) < 1600:  # < 100 ms
            return {"text": "", "language": None, "words": [], "elapsed_ms": 0.0}

        # Guard against near-digital silence hallucination
        rms = float(np.sqrt(np.mean(np.square(mono))))
        if rms < 1e-4:
            return {"text": "", "language": None, "words": [], "elapsed_ms": 0.0}

        extracted = self.feature_extractor(
            [mono],
            sampling_rate=16000,
            return_tensors="np",
        )
        feats = extracted["input_features"].astype(np.float32)
        # Ensure time-first shape (1, T, 128) expected by Masterx ONNX encoder
        if feats.ndim == 3 and feats.shape[1] == 128 and feats.shape[2] != 128:
            feats = np.transpose(feats, (0, 2, 1))
        feats = np.ascontiguousarray(feats, dtype=np.float32)
        real = int(feats.shape[1])

        with self.lock:
            t_enc0 = time.perf_counter()
            enc_out = self.enc.run(
                None,
                {
                    "input_features": feats,
                    "input_lengths": np.array([real], dtype=np.int64),
                },
            )
            enc_ms = (time.perf_counter() - t_enc0) * 1000.0

            cross = {
                n: v.astype(self.kv_dtype)
                for n, v in zip(self.enc_out_names, enc_out)
                if n.startswith("cross_attn.")
            }
            s_enc = int(enc_out[0].shape[1])
            past = {
                n: np.zeros((1, self.kv_heads, 0, self.kv_dim), dtype=self.kv_dtype)
                for n in self.past_names
            }
            bias = np.zeros((1, 1, 1, s_enc), dtype=self.kv_dtype)
            valid = real
            for _ in range(3):
                valid = (valid - 1) // 2 + 1
            if valid < s_enc:
                bias[..., valid:] = -1.0e4

            feed_ids = self._build_prompt_ids(language, mode)
            generated: list[int] = []
            pos = 0
            t_dec0 = time.perf_counter()
            for _ in range(max_new):
                feed = {
                    "input_ids": np.array([feed_ids], dtype=np.int64),
                    "position_ids": np.arange(pos, pos + len(feed_ids), dtype=np.int64)[None],
                    "cross_bias": bias,
                    **cross,
                    **past,
                }
                outs = dict(zip(self.dec_out_names, self.dec.run(None, feed)))
                pos += len(feed_ids)
                nxt = int(outs["logits"][0, -1].astype(np.float32).argmax())
                past = {
                    n.replace("present.", "past_key_values."): v
                    for n, v in outs.items()
                    if n.startswith("present.")
                }
                if nxt == self.eos_id:
                    break
                generated.append(nxt)
                feed_ids = [nxt]
            dec_ms = (time.perf_counter() - t_dec0) * 1000.0

        detected_lang: str | None = None
        for tid in generated[:4]:
            tok_str = self.id_to_tok.get(tid, "")
            m = LANG_TAG_RE.fullmatch(tok_str)
            if m and m.group(1) in SUPPORTED_LANGS:
                detected_lang = m.group(1)
                break
        if detected_lang is None and language and language.lower() in SUPPORTED_LANGS:
            detected_lang = language.lower()

        text = self.tokenizer.decode(generated, skip_special_tokens=True).strip()
        # Clean any stray Cohere control tokens if emitted inline
        text = re.sub(r"<\|[^|]+\|>", "", text).strip()
        total_ms = (time.perf_counter() - t0) * 1000.0
        return {
            "text": text,
            "language": detected_lang,
            "words": [],
            "elapsed_ms": round(total_ms, 1),
            "enc_ms": round(enc_ms, 1),
            "dec_ms": round(dec_ms, 1),
            "tokens": len(generated),
        }

    def transcribe_wav_bytes(
        self,
        wav_bytes: bytes,
        language: str = "auto",
        mode: str = "clean",
    ) -> dict[str, Any]:
        audio, sr = sf.read(io.BytesIO(wav_bytes), dtype="float32")
        return self.transcribe_array(audio, sr=sr, language=language, mode=mode)


def make_handler(engine: CohereTranscribeNanoCpu):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt: str, *args: Any) -> None:
            pass

        def _send_json(self, code: int, payload: dict[str, Any]) -> None:
            raw = json.dumps(payload).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:
            if self.path in ("/health", "/"):
                self._send_json(
                    200,
                    {
                        "status": "ok",
                        "model": "cohere-transcribe-2-nano",
                        "backend": "onnx-int8-cpu",
                        "vram_mb": 0,
                    },
                )
            elif self.path == "/v1/models":
                self._send_json(
                    200,
                    {
                        "object": "list",
                        "data": [
                            {
                                "id": "cohere-transcribe-2-nano",
                                "object": "model",
                                "owned_by": "cohere-labs",
                                "backend": "onnx-int8-cpu",
                            }
                        ],
                    },
                )
            else:
                self._send_json(404, {"error": "not_found"})

        def do_POST(self) -> None:
            if not self.path.startswith("/v1/audio/transcriptions"):
                self._send_json(404, {"error": "not_found"})
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length) if length > 0 else b""
            ctype = (self.headers.get("Content-Type") or "").lower()
            try:
                if "application/json" in ctype or raw.lstrip().startswith(b"{"):
                    req = json.loads(raw.decode("utf-8"))
                    b64 = req.get("audio_wav_base64") or ""
                    wav_bytes = base64.b64decode(b64)
                    lang = req.get("language", "auto")
                    mode = req.get("mode", "clean")
                else:
                    wav_bytes = raw
                    lang = "auto"
                    mode = "clean"
                res = engine.transcribe_wav_bytes(wav_bytes, language=lang, mode=mode)
                print(
                    f"[cohere-asr] {res['elapsed_ms']}ms ({res.get('tokens', 0)} tok, lang={res.get('language')}) -> {res['text']!r}",
                    flush=True,
                )
                self._send_json(200, res)
            except Exception as exc:
                self._send_json(500, {"error": str(exc)})

    return Handler


def main() -> None:
    parser = argparse.ArgumentParser(description="Cohere Transcribe 2 Nano INT8 CPU ASR server")
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8091)
    parser.add_argument("--model-dir", default=os.environ.get("COHERE_ASR_MODEL_DIR", DEFAULT_MODEL_DIR))
    parser.add_argument("--threads", type=int, default=8)
    parser.add_argument("--test-wav", default=None, help="Transcribe one WAV file and exit")
    args = parser.parse_args()

    engine = CohereTranscribeNanoCpu(Path(args.model_dir), threads=args.threads)
    if args.test_wav:
        wav_bytes = Path(args.test_wav).read_bytes()
        res = engine.transcribe_wav_bytes(wav_bytes, language="auto", mode="clean")
        print(json.dumps(res, ensure_ascii=False, indent=2))
        return

    server = ThreadingHTTPServer((args.host, args.port), make_handler(engine))
    print(f"[cohere-asr] listening on http://{args.host}:{args.port}/v1/audio/transcriptions", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
