#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = [
#   "edge-tts>=6.1.0",
# ]
# ///
"""Generate the low-gain breathy-consonant & weak-speech E2E test suite.

Supports three synthesis backends:
  - synthetic-offline : pure-Python deterministic harmonic + fricative envelope
                        generator with gentle weak onset/tail ramps (zero network,
                        zero external packages, suitable for host CI & RMS checks).
  - edge-tts          : neural TTS via edge-tts (`uv run`) + ffmpeg stitching without
                        -48 dB silenceremove clipping (uses -65 dB + 50 ms pad).
  - moss              : invokes a local/Jetson MOSS-TTS-Nano command template
                        to render each chunk, then stitches at exact target_speech_rms.

Delegates scoring helpers to `score_breathy_suite` so there is a single source of truth.
"""

from __future__ import annotations

import argparse
from array import array
import asyncio
from datetime import datetime, timezone
import hashlib
import json
import math
from pathlib import Path
import random
import shlex
import subprocess
import sys
import tempfile
from typing import Any
import wave

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import score_breathy_suite  # noqa: E402

DEFAULT_MANIFEST = TOOLS_DIR / "breathy_suite_manifest.json"
DEFAULT_OUT_DIR = Path(__file__).resolve().parents[2] / "assets" / "20261207_breathy_suite"

BASE_SPEECH_RMS = 0.10  # Reference 0 dB point (~ -20 dBFS), matching gen_eval_suite.py
TRIM_THRESHOLD_DB = -65
TRIM_PAD_MS = 50
VALID_BACKENDS = ("synthetic-offline", "edge-tts", "moss")

# Re-export canonical scoring & tokenization helpers for backward compatibility.
tokenize_for_lang = score_breathy_suite.tokenize_for_lang
evaluate_breathy_case = score_breathy_suite.evaluate_breathy_case


def run_cmd(cmd: list[str]) -> str:
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(f"command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stderr}")
    return proc.stdout.strip()


def wav_rms(path: Path) -> float:
    with wave.open(str(path), "rb") as wf:
        raw = wf.readframes(wf.getnframes())
    if not raw:
        return 0.0
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    if not samples:
        return 0.0
    total_sq = sum(float(s) * float(s) for s in samples)
    return math.sqrt(total_sq / (len(samples) * 32768.0 * 32768.0))


def wav_envelope_stats(
    path: Path,
    leading_silence_ms: int = 1000,
    trailing_silence_ms: int = 2500,
    window_ms: int = 120,
) -> dict[str, Any]:
    """Inspect PCM format, total duration, overall RMS, onset RMS, and tail RMS."""
    with wave.open(str(path), "rb") as wf:
        sr = wf.getframerate()
        ch = wf.getnchannels()
        sw = wf.getsampwidth()
        nframes = wf.getnframes()
        raw = wf.readframes(nframes)

    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()

    mono = [
        sum(float(samples[i + c]) for c in range(ch)) / (ch * 32768.0)
        for i in range(0, len(samples), ch)
    ]

    def slice_rms(lo: int, hi: int) -> float:
        seg = mono[max(0, lo) : min(len(mono), hi)]
        if not seg:
            return 0.0
        return math.sqrt(sum(x * x for x in seg) / len(seg))

    lead_frames = int(sr * leading_silence_ms / 1000)
    trail_frames = int(sr * trailing_silence_ms / 1000)
    win_frames = max(1, int(sr * window_ms / 1000))
    speech_end = max(lead_frames, nframes - trail_frames)
    speech_seg = mono[lead_frames:speech_end]
    active_samples = [x for x in speech_seg if abs(x) > 1e-6]
    active_rms = (
        math.sqrt(sum(x * x for x in active_samples) / len(active_samples))
        if active_samples
        else 0.0
    )

    return {
        "sample_rate_hz": sr,
        "channels": ch,
        "sample_width_bytes": sw,
        "total_frames": nframes,
        "duration_ms": round(nframes * 1000.0 / sr, 2),
        "full_rms": round(slice_rms(0, nframes), 6),
        "leading_silence_rms": round(slice_rms(0, lead_frames), 6),
        "speech_rms": round(slice_rms(lead_frames, speech_end), 6),
        "active_speech_rms": round(active_rms, 6),
        "onset_rms": round(slice_rms(lead_frames, lead_frames + win_frames), 6),
        "tail_rms": round(slice_rms(speech_end - win_frames, speech_end), 6),
        "trailing_silence_rms": round(slice_rms(speech_end, nframes), 6),
    }


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            blk = fh.read(65536)
            if not blk:
                break
            h.update(blk)
    return h.hexdigest()


def target_rms_for_level_db(target_level_db: float) -> float:
    return BASE_SPEECH_RMS * (10.0 ** (target_level_db / 20.0))


def _case_target_rms(case: dict[str, Any]) -> tuple[float, float]:
    if case.get("target_speech_rms") is not None:
        rms = float(case["target_speech_rms"])
        lvl = float(case.get("target_level_db", round(20.0 * math.log10(max(rms, 1e-6) / BASE_SPEECH_RMS), 2)))
        return rms, lvl
    lvl = float(case.get("target_level_db", -12.0))
    return target_rms_for_level_db(lvl), lvl


def _write_stereo_s16le(path: Path, mono_samples: list[float], sample_rate: int, channels: int) -> None:
    interleaved = array("h")
    for val in mono_samples:
        clamped = max(-0.98, min(0.98, val))
        pcm = int(round(clamped * 32767.0))
        for _ in range(channels):
            interleaved.append(pcm)
    if sys.byteorder != "little":
        interleaved.byteswap()
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(channels)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate)
        wf.writeframes(interleaved.tobytes())


def synthesize_synthetic_chunk(
    text: str,
    target_rms: float,
    sample_rate: int,
    seed_key: str,
) -> tuple[list[float], float]:
    """Generate deterministic harmonic + fricative waveform with softer onset & tail."""
    char_count = max(2, len(text.strip()))
    dur_s = max(0.50, min(4.2, 0.30 + char_count * 0.095))
    nframes = int(round(dur_s * sample_rate))
    seed = int.from_bytes(hashlib.sha256(seed_key.encode("utf-8")).digest()[:8], "big")
    rng = random.Random(seed)

    onset_s = min(0.14, dur_s * 0.22)
    tail_s = min(0.16, dur_s * 0.24)
    onset_n = max(1, int(onset_s * sample_rate))
    tail_n = max(1, int(tail_s * sample_rate))

    raw: list[float] = []
    f0 = 155.0 + (seed % 70)
    for i in range(nframes):
        t = i / sample_rate
        # Smooth weak onset ramp & weak tail decay strictly softer than syllabic body.
        if i < onset_n:
            env = 0.16 + 0.64 * (0.5 - 0.5 * math.cos(math.pi * (i / onset_n)))
        elif i >= nframes - tail_n:
            rem = (nframes - 1 - i) / tail_n
            env = 0.14 + 0.66 * (0.5 - 0.5 * math.cos(math.pi * rem))
        else:
            env = 0.80 + 0.20 * math.sin(2.0 * math.pi * 3.8 * t)

        voiced = (
            0.55 * math.sin(2.0 * math.pi * f0 * t)
            + 0.28 * math.sin(2.0 * math.pi * (2.0 * f0) * t + 0.4)
            + 0.14 * math.sin(2.0 * math.pi * (3.0 * f0) * t + 0.9)
        )
        # Constant-power blend: higher breathy fricative ratio at edges, voiced body in middle.
        if i < onset_n or i >= nframes - tail_n:
            carrier = 0.45 * voiced + 0.55 * rng.uniform(-1.0, 1.0)
        else:
            carrier = 0.80 * voiced + 0.25 * rng.uniform(-1.0, 1.0)
        raw.append(env * carrier)

    cur_rms = math.sqrt(sum(x * x for x in raw) / max(1, len(raw)))
    scale = target_rms / max(cur_rms, 1e-6)
    scaled = [max(-0.95, min(0.95, x * scale)) for x in raw]
    return scaled, round(nframes * 1000.0 / sample_rate, 2)


async def _synthesize_edge_tts_async(text: str, voice: str, rate: str, mp3_path: Path) -> None:
    try:
        import edge_tts  # type: ignore[import-not-found]
    except ImportError as exc:
        raise RuntimeError(
            "edge-tts package is not installed in this Python interpreter; "
            "run with `uv run tools/gen_breathy_suite.py --backend edge-tts` "
            "or use `--backend synthetic-offline`."
        ) from exc

    last_err: BaseException | None = None
    for attempt in range(4):
        try:
            comm = edge_tts.Communicate(text=text, voice=voice, rate=rate)
            await comm.save(str(mp3_path))
            if mp3_path.is_file() and mp3_path.stat().st_size > 0:
                return
        except (OSError, RuntimeError, ValueError, TimeoutError) as exc:
            last_err = exc
            await asyncio.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"edge-tts failed after retries for {text!r}: {last_err}")


def _render_tts_audio_without_clipping(
    src_audio: Path,
    raw_wav: Path,
    norm_wav: Path,
    sample_rate: int,
    channels: int,
    target_rms: float,
    trim_threshold_db: int = TRIM_THRESHOLD_DB,
) -> float:
    """Trim deep silence only at -65 dB and keep a 50 ms guard pad so breathy edges survive."""
    af_trim = (
        f"silenceremove=start_periods=1:start_duration=0.02:start_threshold={trim_threshold_db}dB:"
        "detection=peak,"
        "areverse,"
        f"silenceremove=start_periods=1:start_duration=0.02:start_threshold={trim_threshold_db}dB:"
        "detection=peak,"
        "areverse"
    )
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(src_audio),
            "-af",
            af_trim,
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(raw_wav),
        ]
    )
    cur_rms = wav_rms(raw_wav)
    with wave.open(str(raw_wav), "rb") as wf:
        dur_s = wf.getnframes() / float(wf.getframerate())
    if dur_s < 0.05:
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-i",
                str(src_audio),
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(raw_wav),
            ]
        )
        cur_rms = wav_rms(raw_wav)
        with wave.open(str(raw_wav), "rb") as wf:
            dur_s = wf.getnframes() / float(wf.getframerate())

    gain = min(target_rms / max(cur_rms, 1e-5), 4.0)
    fade_out_start = max(0.0, dur_s - 0.008)
    af_norm = (
        f"volume={gain:.5f},"
        f"adelay={TRIM_PAD_MS}|{TRIM_PAD_MS},"
        f"apad=pad_dur={TRIM_PAD_MS / 1000.0:.3f},"
        "afade=t=in:ss=0:d=0.008,"
        f"afade=t=out:st={fade_out_start + (TRIM_PAD_MS * 2) / 1000.0:.4f}:d=0.008,"
        "alimiter=limit=0.95"
    )
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(raw_wav),
            "-af",
            af_norm,
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(norm_wav),
        ]
    )
    with wave.open(str(norm_wav), "rb") as wf:
        return round(wf.getnframes() * 1000.0 / wf.getframerate(), 2)


def _read_mono_float(wav_path: Path) -> list[float]:
    with wave.open(str(wav_path), "rb") as wf:
        ch = wf.getnchannels()
        raw = wf.readframes(wf.getnframes())
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    return [
        sum(float(samples[i + c]) for c in range(ch)) / (ch * 32768.0)
        for i in range(0, len(samples), ch)
    ]


def generate_suite(
    manifest_path: Path,
    out_dir: Path,
    backend: str = "synthetic-offline",
    case_ids: list[str] | None = None,
    moss_cmd: str | None = None,
) -> dict[str, Any]:
    if backend not in VALID_BACKENDS:
        raise ValueError(f"Unsupported backend {backend!r}; expected one of {VALID_BACKENDS}")

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    sample_rate = int(manifest.get("sample_rate_hz", 48000))
    channels = int(manifest.get("channels", 2))
    leading_ms = int(manifest.get("leading_silence_ms", 1000))
    trailing_ms = int(manifest.get("trailing_silence_ms", 2500))
    default_trim_db = int(manifest.get("trim_threshold_db", TRIM_THRESHOLD_DB))
    raw_cases = manifest.get("cases") or []
    if case_ids:
        wanted = set(case_ids)
        selected = [c for c in raw_cases if c.get("id") in wanted]
    else:
        selected = list(raw_cases)

    out_dir.mkdir(parents=True, exist_ok=True)
    resolved_cases: list[dict[str, Any]] = []

    with tempfile.TemporaryDirectory() as tmp_str:
        tmp_dir = Path(tmp_str)
        for case in selected:
            cid = str(case["id"])
            target_rms, target_level_db = _case_target_rms(case)
            trim_db = int(case.get("trim_threshold_db", default_trim_db))
            chunks = case.get("chunks") or [{"text": case["reference_text"], "pause_after_ms": 0}]
            voice = str(case.get("voice", "zh-CN-XiaoxiaoNeural"))
            rate = str(case.get("rate", "+0%"))

            mono_buf: list[float] = [0.0] * int(round(leading_ms * sample_rate / 1000.0))
            chunk_meta: list[dict[str, Any]] = []
            cursor_ms = float(leading_ms)

            for idx, chunk in enumerate(chunks):
                text = str(chunk["text"])
                pause_ms = int(chunk.get("pause_after_ms", 0))
                if backend == "synthetic-offline":
                    chunk_samples, dur_ms = synthesize_synthetic_chunk(
                        text=text,
                        target_rms=target_rms,
                        sample_rate=sample_rate,
                        seed_key=f"{cid}:{idx}:{text}",
                    )
                elif backend == "edge-tts":
                    mp3_path = tmp_dir / f"{cid}_{idx}.mp3"
                    raw_wav = tmp_dir / f"{cid}_{idx}_raw.wav"
                    norm_wav = tmp_dir / f"{cid}_{idx}_norm.wav"
                    asyncio.run(_synthesize_edge_tts_async(text, voice, rate, mp3_path))
                    dur_ms = _render_tts_audio_without_clipping(
                        mp3_path, raw_wav, norm_wav, sample_rate, channels, target_rms, trim_db
                    )
                    chunk_samples = _read_mono_float(norm_wav)
                else:
                    if not moss_cmd:
                        raise RuntimeError(
                            "MOSS backend requires --moss-cmd <template with {text} {out_wav}>"
                        )
                    src_wav = tmp_dir / f"{cid}_{idx}_moss.wav"
                    raw_wav = tmp_dir / f"{cid}_{idx}_raw.wav"
                    norm_wav = tmp_dir / f"{cid}_{idx}_norm.wav"
                    cmd_parts = [
                        part.format(text=text, out_wav=str(src_wav), case_id=cid, idx=idx)
                        for part in shlex.split(moss_cmd)
                    ]
                    run_cmd(cmd_parts)
                    dur_ms = _render_tts_audio_without_clipping(
                        src_wav, raw_wav, norm_wav, sample_rate, channels, target_rms, trim_db
                    )
                    chunk_samples = _read_mono_float(norm_wav)

                mono_buf.extend(chunk_samples)
                chunk_meta.append(
                    {
                        "index": idx,
                        "text": text,
                        "start_ms": round(cursor_ms, 2),
                        "end_ms": round(cursor_ms + dur_ms, 2),
                        "duration_ms": dur_ms,
                        "pause_after_ms": pause_ms,
                    }
                )
                cursor_ms += dur_ms
                if pause_ms > 0:
                    mono_buf.extend([0.0] * int(round(pause_ms * sample_rate / 1000.0)))
                    cursor_ms += pause_ms

            mono_buf.extend([0.0] * int(round(trailing_ms * sample_rate / 1000.0)))
            wav_path = out_dir / str(case["wav_filename"])
            _write_stereo_s16le(wav_path, mono_buf, sample_rate, channels)
            env_stats = wav_envelope_stats(
                wav_path,
                leading_silence_ms=leading_ms,
                trailing_silence_ms=trailing_ms,
            )
            resolved_entry = dict(case)
            resolved_entry["generated"] = {
                "backend": backend,
                "wav_path": str(wav_path),
                "sha256": sha256_file(wav_path),
                "target_level_db": target_level_db,
                "target_speech_rms": round(target_rms, 6),
                "trim_threshold_db": trim_db,
                "trim_pad_ms": TRIM_PAD_MS,
                "chunks": chunk_meta,
                "envelope": env_stats,
            }
            resolved_cases.append(resolved_entry)

    resolved_manifest = {
        "schema_version": manifest.get("schema_version", 1),
        "suite_name": manifest.get("suite_name", "20261207_mozart_breathy_suite"),
        "generated_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "backend": backend,
        "sample_rate_hz": sample_rate,
        "channels": channels,
        "sample_format": manifest.get("sample_format", "S16_LE"),
        "leading_silence_ms": leading_ms,
        "trailing_silence_ms": trailing_ms,
        "trim_threshold_db": default_trim_db,
        "cases": resolved_cases,
    }
    (out_dir / "manifest_resolved.json").write_text(
        json.dumps(resolved_manifest, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
    )
    return resolved_manifest


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Generate 48 kHz 2ch S16_LE breathy-consonant & weak-speech WAV suite."
    )
    parser.add_argument(
        "--manifest",
        type=Path,
        default=DEFAULT_MANIFEST,
        help=f"Path to manifest JSON (default: {DEFAULT_MANIFEST})",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=DEFAULT_OUT_DIR,
        help=f"Output WAV directory outside repo (default: {DEFAULT_OUT_DIR})",
    )
    parser.add_argument(
        "--backend",
        choices=VALID_BACKENDS,
        default="synthetic-offline",
        help="Synthesis backend (default: synthetic-offline)",
    )
    parser.add_argument(
        "--cases",
        default="",
        help="Optional comma-separated subset of case IDs to generate",
    )
    parser.add_argument(
        "--moss-cmd",
        default=None,
        help="Command template for --backend moss using {text} and {out_wav}",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    case_ids = [c.strip() for c in args.cases.split(",") if c.strip()] if args.cases else None
    resolved = generate_suite(
        manifest_path=args.manifest,
        out_dir=args.out_dir,
        backend=args.backend,
        case_ids=case_ids,
        moss_cmd=args.moss_cmd,
    )
    print(
        json.dumps(
            {
                "suite_name": resolved["suite_name"],
                "backend": resolved["backend"],
                "out_dir": str(args.out_dir),
                "cases_generated": len(resolved["cases"]),
            },
            ensure_ascii=False,
        )
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
