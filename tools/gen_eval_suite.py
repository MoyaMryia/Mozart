#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = [
#   "edge-tts>=6.1.0",
# ]
# ///
"""Generate reproducible 48 kHz 2-ch S16_LE WAV test suite from manifest.

Synthesizes each text chunk separately via edge-tts, trims TTS boundary padding,
normalizes chunk RMS, stitches exact silence gaps via ffmpeg, mixes controlled
transient interference bursts when configured, and records ffprobe-measured
chunk/pause/interference timestamps into manifest_resolved.json.
"""

from __future__ import annotations

import argparse
from array import array
import asyncio
import hashlib
import json
import math
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import wave

import edge_tts

DEFAULT_MANIFEST = Path(__file__).resolve().parent / "test_suite_manifest.json"
DEFAULT_OUT_DIR = Path(__file__).resolve().parents[2] / "assets" / "20261206_test_suite"

TARGET_SPEECH_RMS = 0.10  # ~ -20 dBFS RMS for consistent speaker/loopback level


def run_cmd(cmd: list[str]) -> str:
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(f"command failed ({proc.returncode}): {' '.join(cmd)}\n{proc.stderr}")
    return proc.stdout.strip()


def ffprobe_duration_ms(path: Path) -> float:
    out = run_cmd(
        [
            "ffprobe",
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            str(path),
        ]
    )
    return float(out) * 1000.0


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


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            blk = fh.read(65536)
            if not blk:
                break
            h.update(blk)
    return h.hexdigest()


async def synthesize_edge_tts(text: str, voice: str, rate: str, mp3_path: Path) -> None:
    last_err: Exception | None = None
    for attempt in range(4):
        try:
            comm = edge_tts.Communicate(text=text, voice=voice, rate=rate)
            await comm.save(str(mp3_path))
            if mp3_path.is_file() and mp3_path.stat().st_size > 0:
                return
        except Exception as exc:  # noqa: BLE001 - network retry for TTS endpoint
            last_err = exc
            await asyncio.sleep(1.5 * (attempt + 1))
    raise RuntimeError(f"edge-tts failed after retries for {text!r}: {last_err}")


def render_clean_chunk(
    mp3_path: Path,
    raw_wav: Path,
    norm_wav: Path,
    sample_rate: int,
    channels: int,
) -> float:
    # Decode + trim leading/trailing edge-tts silence padding (< -48 dB),
    # leaving short 15 ms edges via afade to avoid clicks.
    af_trim = (
        "silenceremove=start_periods=1:start_duration=0.02:start_threshold=-48dB:"
        "detection=peak,"
        "areverse,"
        "silenceremove=start_periods=1:start_duration=0.02:start_threshold=-48dB:"
        "detection=peak,"
        "areverse,"
        "afade=t=in:ss=0:d=0.008,"
        "afade=t=out:st=0:d=0.001"
    )
    # Apply only start fade + silence removal first, then measure duration for end fade.
    af_stage1 = (
        "silenceremove=start_periods=1:start_duration=0.02:start_threshold=-48dB:"
        "detection=peak,"
        "areverse,"
        "silenceremove=start_periods=1:start_duration=0.02:start_threshold=-48dB:"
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
            str(mp3_path),
            "-af",
            af_stage1,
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
    dur_s = ffprobe_duration_ms(raw_wav) / 1000.0
    if dur_s < 0.05:
        # Fallback without silenceremove if extremely short clip was over-trimmed.
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-i",
                str(mp3_path),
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
        dur_s = ffprobe_duration_ms(raw_wav) / 1000.0

    gain = TARGET_SPEECH_RMS / max(cur_rms, 1e-4)
    # Cap gain so quiet very short words don't over-amplify into clipping.
    gain = min(gain, 4.0)
    fade_out_start = max(0.0, dur_s - 0.008)
    af_norm = (
        f"volume={gain:.5f},"
        f"afade=t=in:ss=0:d=0.008,"
        f"afade=t=out:st={fade_out_start:.4f}:d=0.008,"
        f"alimiter=limit=0.95"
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
    _ = af_trim  # kept for documentation clarity
    return ffprobe_duration_ms(norm_wav)


def make_silence_wav(path: Path, duration_ms: int, sample_rate: int, channels: int) -> float:
    dur_s = duration_ms / 1000.0
    cl = "stereo" if channels == 2 else "mono"
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"anullsrc=r={sample_rate}:cl={cl}",
            "-t",
            f"{dur_s:.6f}",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(path),
        ]
    )
    return ffprobe_duration_ms(path)


def make_interference_wav(
    path: Path,
    kind: str,
    duration_ms: int,
    snr_db: float,
    speech_rms: float,
    sample_rate: int,
    channels: int,
) -> None:
    dur_s = duration_ms / 1000.0
    target_rms = max(0.02, speech_rms * (10.0 ** (snr_db / 20.0)))
    target_rms = min(target_rms, 0.45)
    cl = "stereo" if channels == 2 else "mono"
    tmp_raw = path.with_suffix(".raw.wav")
    if kind == "low_freq_bump":
        # 90 Hz thump + low-passed pink noise simulating desk/mic knock
        expr = (
            f"aevalsrc='0.7*sin(2*PI*95*t)*exp(-18*t)+0.3*sin(2*PI*55*t)*exp(-10*t)':"
            f"s={sample_rate}:c={cl}:d={dur_s:.6f}"
        )
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                expr,
                "-af",
                f"afade=t=in:ss=0:d=0.005,afade=t=out:st={max(0.0, dur_s - 0.020):.4f}:d=0.020",
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(tmp_raw),
            ]
        )
    elif kind == "broadband_burst":
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                f"anoisesrc=color=white:r={sample_rate}:d={dur_s:.6f}:seed=42",
                "-af",
                f"afade=t=in:ss=0:d=0.010,afade=t=out:st={max(0.0, dur_s - 0.015):.4f}:d=0.015",
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(tmp_raw),
            ]
        )
    elif kind in ("keyboard_knocks", "click", "sudden_pop"):
        if kind == "keyboard_knocks":
            expr = (
                "0.55*sin(2*PI*190*t)*exp(-85*t)"
                "+0.35*sin(2*PI*720*t)*exp(-120*t)"
                "+0.25*sin(2*PI*2400*t)*exp(-160*t)"
            )
        elif kind == "click":
            expr = (
                "0.75*sin(2*PI*3100*t)*exp(-210*t)"
                "+0.40*sin(2*PI*1350*t)*exp(-170*t)"
            )
        else:
            expr = (
                "0.80*sin(2*PI*115*t)*exp(-55*t)"
                "+0.35*sin(2*PI*420*t)*exp(-75*t)"
            )
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                f"aevalsrc='{expr}':s={sample_rate}:c={cl}:d={dur_s:.6f}",
                "-af",
                f"afade=t=in:ss=0:d=0.002,afade=t=out:st={max(0.0, dur_s - 0.008):.4f}:d=0.008",
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(tmp_raw),
            ]
        )
    else:
        raise ValueError(f"unsupported interference type: {kind}")

    cur_rms = wav_rms(tmp_raw)
    gain = target_rms / max(cur_rms, 1e-5)
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(tmp_raw),
            "-af",
            f"volume={gain:.5f},alimiter=limit=0.95",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(path),
        ]
    )


async def build_clean_stitched_wav(
    case: dict,
    sample_rate: int,
    channels: int,
    leading_ms: int,
    trailing_ms: int,
    cache_dir: Path,
    case_tmp: Path,
    force: bool,
) -> tuple[Path, float, float, list[dict]]:
    concat_parts: list[Path] = []
    lead_wav = case_tmp / "000_lead.wav"
    lead_actual_ms = make_silence_wav(lead_wav, leading_ms, sample_rate, channels)
    concat_parts.append(lead_wav)

    cursor_ms = lead_actual_ms
    resolved_chunks: list[dict] = []

    for idx, chunk in enumerate(case["chunks"]):
        text = chunk["text"]
        voice = chunk.get("voice") or case["voice"]
        rate = chunk.get("rate") or case.get("rate", "+0%")
        key_hash = hashlib.sha256(f"{voice}|{rate}|{text}".encode("utf-8")).hexdigest()[:16]
        mp3_path = cache_dir / f"{key_hash}.mp3"
        if force or not mp3_path.is_file() or mp3_path.stat().st_size == 0:
            await synthesize_edge_tts(text, voice, rate, mp3_path)

        raw_wav = case_tmp / f"chunk_{idx:02d}_raw.wav"
        norm_wav = case_tmp / f"chunk_{idx:02d}.wav"
        chunk_dur_ms = render_clean_chunk(mp3_path, raw_wav, norm_wav, sample_rate, channels)
        chunk_start_ms = cursor_ms
        chunk_end_ms = chunk_start_ms + chunk_dur_ms
        concat_parts.append(norm_wav)
        cursor_ms = chunk_end_ms

        pause_ms = int(chunk.get("pause_after_ms", 0))
        pause_start_ms = None
        pause_end_ms = None
        actual_pause_ms = 0.0
        if pause_ms > 0:
            sil_wav = case_tmp / f"pause_{idx:02d}.wav"
            actual_pause_ms = make_silence_wav(sil_wav, pause_ms, sample_rate, channels)
            pause_start_ms = cursor_ms
            pause_end_ms = cursor_ms + actual_pause_ms
            concat_parts.append(sil_wav)
            cursor_ms = pause_end_ms

        resolved_chunks.append(
            {
                "index": idx,
                "text": text,
                "voice": voice,
                "start_ms": round(chunk_start_ms, 2),
                "end_ms": round(chunk_end_ms, 2),
                "duration_ms": round(chunk_dur_ms, 2),
                "pause_after_requested_ms": pause_ms,
                "pause_after_actual_ms": round(actual_pause_ms, 2),
                "pause_start_ms": round(pause_start_ms, 2) if pause_start_ms is not None else None,
                "pause_end_ms": round(pause_end_ms, 2) if pause_end_ms is not None else None,
                "pause_type": chunk.get("pause_type", ""),
                "should_split": bool(chunk.get("should_split", True)),
            }
        )

    trail_wav = case_tmp / "999_trail.wav"
    trail_actual_ms = make_silence_wav(trail_wav, trailing_ms, sample_rate, channels)
    concat_parts.append(trail_wav)

    concat_list = case_tmp / "concat.txt"
    concat_list.write_text(
        "".join(f"file '{p.resolve()}'\n" for p in concat_parts),
        encoding="utf-8",
    )

    clean_wav = case_tmp / "clean_stitched.wav"
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-f",
            "concat",
            "-safe",
            "0",
            "-i",
            str(concat_list),
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(clean_wav),
        ]
    )
    return clean_wav, lead_actual_ms, trail_actual_ms, resolved_chunks


def read_wav_i16(path: Path) -> tuple[array, int, int]:
    with wave.open(str(path), "rb") as wf:
        ch = wf.getnchannels()
        sr = wf.getframerate()
        raw = wf.readframes(wf.getnframes())
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    return samples, sr, ch


def write_wav_i16(path: Path, samples: array, sr: int, ch: int) -> None:
    out = array("h", samples)
    if sys.byteorder != "little":
        out.byteswap()
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(ch)
        wf.setsampwidth(2)
        wf.setframerate(sr)
        wf.writeframes(out.tobytes())


def apply_steady_noise_hum(
    in_wav: Path,
    out_wav: Path,
    spec: dict,
    step_dir: Path,
    speech_rms: float,
    sample_rate: int,
    channels: int,
) -> dict:
    dur_s = ffprobe_duration_ms(in_wav) / 1000.0
    cl = "stereo" if channels == 2 else "mono"
    color = str(spec.get("noise_color", "pink"))
    seed = int(spec.get("seed", 101))
    snr_db = float(spec.get("snr_db", 12.0))
    hum_freqs = [float(f) for f in spec.get("hum_freqs_hz", [50.0, 100.0])]
    hum_snr_db = float(spec.get("hum_snr_db", 18.0))

    raw_noise = step_dir / "steady_noise_raw.wav"
    scaled_noise = step_dir / "steady_noise_scaled.wav"
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            f"anoisesrc=color={color}:r={sample_rate}:d={dur_s:.6f}:seed={seed}",
            "-af",
            f"afade=t=in:ss=0:d=0.05,afade=t=out:st={max(0.0, dur_s - 0.05):.4f}:d=0.05",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(raw_noise),
        ]
    )
    target_noise_rms = speech_rms * (10.0 ** (-snr_db / 20.0))
    noise_gain = target_noise_rms / max(wav_rms(raw_noise), 1e-5)
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(raw_noise),
            "-af",
            f"volume={noise_gain:.6f}",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(scaled_noise),
        ]
    )

    inputs = ["-i", str(in_wav), "-i", str(scaled_noise)]
    if hum_freqs:
        hum_terms = "+".join(f"sin(2*PI*{f}*t)" for f in hum_freqs)
        raw_hum = step_dir / "steady_hum_raw.wav"
        scaled_hum = step_dir / "steady_hum_scaled.wav"
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                f"aevalsrc='{hum_terms}':s={sample_rate}:c={cl}:d={dur_s:.6f}",
                "-af",
                f"afade=t=in:ss=0:d=0.05,afade=t=out:st={max(0.0, dur_s - 0.05):.4f}:d=0.05",
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(raw_hum),
            ]
        )
        target_hum_rms = speech_rms * (10.0 ** (-hum_snr_db / 20.0))
        hum_gain = target_hum_rms / max(wav_rms(raw_hum), 1e-5)
        run_cmd(
            [
                "ffmpeg",
                "-y",
                "-v",
                "error",
                "-i",
                str(raw_hum),
                "-af",
                f"volume={hum_gain:.6f}",
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(scaled_hum),
            ]
        )
        inputs.extend(["-i", str(scaled_hum)])

    n_in = len(inputs) // 2
    mix_lbls = "".join(f"[{i}:a]" for i in range(n_in))
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            *inputs,
            "-filter_complex",
            f"{mix_lbls}amix=inputs={n_in}:duration=first:normalize=0,alimiter=limit=0.98[outa]",
            "-map",
            "[outa]",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(out_wav),
        ]
    )
    return {
        "type": "steady_noise_hum",
        "noise_color": color,
        "snr_db": snr_db,
        "hum_freqs_hz": hum_freqs,
        "hum_snr_db": hum_snr_db,
        "description": spec.get("description", ""),
    }


def apply_reverb_echo(
    in_wav: Path,
    out_wav: Path,
    spec: dict,
    step_dir: Path,
    sample_rate: int,
    channels: int,
) -> dict:
    in_gain = float(spec.get("in_gain", 0.78))
    out_gain = float(spec.get("out_gain", 0.85))
    delays = "|".join(str(int(d)) for d in spec.get("delays_ms", [38, 74, 125]))
    decays = "|".join(str(float(d)) for d in spec.get("decays", [0.42, 0.28, 0.16]))

    base_rms = wav_rms(in_wav)
    echo_raw = step_dir / "reverb_raw.wav"
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(in_wav),
            "-af",
            f"aecho={in_gain}:{out_gain}:{delays}:{decays}",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(echo_raw),
        ]
    )
    gain = base_rms / max(wav_rms(echo_raw), 1e-5)
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(echo_raw),
            "-af",
            f"volume={gain:.6f},alimiter=limit=0.98",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(out_wav),
        ]
    )
    return {
        "type": "reverb_echo",
        "delays_ms": spec.get("delays_ms", [38, 74, 125]),
        "decays": spec.get("decays", [0.42, 0.28, 0.16]),
        "description": spec.get("description", ""),
    }


def apply_farfield_dynamics(in_wav: Path, out_wav: Path, spec: dict) -> dict:
    attenuation_db = float(spec.get("attenuation_db", -10.0))
    swing_db = float(spec.get("swing_db", 5.0))
    freq_hz = float(spec.get("freq_hz", 0.25))
    samples, sr, ch = read_wav_i16(in_wav)
    n_frames = len(samples) // ch
    two_pi_f = 2.0 * math.pi * freq_hz / float(sr)
    out = array("h", samples)
    for f in range(n_frames):
        db = attenuation_db + swing_db * math.sin(two_pi_f * f)
        g = 10.0 ** (db / 20.0)
        base = f * ch
        for c in range(ch):
            val = int(round(samples[base + c] * g))
            if val > 32767:
                val = 32767
            elif val < -32768:
                val = -32768
            out[base + c] = val
    write_wav_i16(out_wav, out, sr, ch)
    return {
        "type": "farfield_dynamics",
        "attenuation_db": attenuation_db,
        "swing_db": swing_db,
        "freq_hz": freq_hz,
        "description": spec.get("description", ""),
    }


def apply_clipping_bandlimit(
    in_wav: Path,
    out_wav: Path,
    spec: dict,
    step_dir: Path,
    sample_rate: int,
    channels: int,
) -> dict:
    hp_hz = int(spec.get("highpass_hz", 280))
    lp_hz = int(spec.get("lowpass_hz", 3400))
    drive_db = float(spec.get("drive_db", 12.0))
    clip_thresh = float(spec.get("clip_threshold", 0.35))

    base_rms = wav_rms(in_wav)
    bp_wav = step_dir / "bandpass.wav"
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(in_wav),
            "-af",
            f"highpass=f={hp_hz},lowpass=f={lp_hz}",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(bp_wav),
        ]
    )
    samples, sr, ch = read_wav_i16(bp_wav)
    drive = 10.0 ** (drive_db / 20.0)
    thresh_i16 = clip_thresh * 32768.0
    clipped = array("h", samples)
    for i, s in enumerate(samples):
        v = float(s) * drive
        if v > thresh_i16:
            v = thresh_i16
        elif v < -thresh_i16:
            v = -thresh_i16
        clipped[i] = int(round(v))
    write_wav_i16(step_dir / "clipped_raw.wav", clipped, sr, ch)
    cur_rms = wav_rms(step_dir / "clipped_raw.wav")
    norm_gain = base_rms / max(cur_rms, 1e-5)
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(step_dir / "clipped_raw.wav"),
            "-af",
            f"volume={norm_gain:.6f},alimiter=limit=0.98",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(out_wav),
        ]
    )
    return {
        "type": "clipping_bandlimit",
        "highpass_hz": hp_hz,
        "lowpass_hz": lp_hz,
        "drive_db": drive_db,
        "clip_threshold": clip_thresh,
        "description": spec.get("description", ""),
    }


async def apply_competing_speech(
    in_wav: Path,
    out_wav: Path,
    spec: dict,
    step_dir: Path,
    cases_by_id: dict[str, dict],
    sample_rate: int,
    channels: int,
    leading_ms: int,
    trailing_ms: int,
    out_dir: Path,
    cache_dir: Path,
    force: bool,
    speech_rms: float,
) -> dict:
    xtalk_id = spec["crosstalk_case_id"]
    snr_db = float(spec.get("snr_db", 9.0))
    offset_ms = float(spec.get("offset_ms", 400.0))
    xtalk_cand = out_dir / cases_by_id[xtalk_id]["wav_filename"]
    if not xtalk_cand.is_file():
        xtalk_tmp = step_dir / f"xtalk_{xtalk_id}"
        xtalk_tmp.mkdir(parents=True, exist_ok=True)
        xtalk_cand, _, _, _ = await build_clean_stitched_wav(
            cases_by_id[xtalk_id],
            sample_rate,
            channels,
            leading_ms,
            trailing_ms,
            cache_dir,
            xtalk_tmp,
            force,
        )

    dur_s = ffprobe_duration_ms(in_wav) / 1000.0
    xtalk_scaled = step_dir / "xtalk_scaled.wav"
    xtalk_rms = wav_rms(xtalk_cand)
    target_xtalk_rms = speech_rms * (10.0 ** (-snr_db / 20.0))
    gain = target_xtalk_rms / max(xtalk_rms, 1e-5)
    delay_int = max(0, int(round(offset_ms)))
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-stream_loop",
            "-1",
            "-i",
            str(xtalk_cand),
            "-t",
            f"{dur_s:.6f}",
            "-af",
            f"volume={gain:.6f},afade=t=in:ss=0:d=0.10,afade=t=out:st={max(0.0, dur_s - 0.15):.4f}:d=0.15",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(xtalk_scaled),
        ]
    )
    run_cmd(
        [
            "ffmpeg",
            "-y",
            "-v",
            "error",
            "-i",
            str(in_wav),
            "-i",
            str(xtalk_scaled),
            "-filter_complex",
            f"[1:a]adelay={delay_int}|{delay_int}[xt];[0:a][xt]amix=inputs=2:duration=first:normalize=0,alimiter=limit=0.98[outa]",
            "-map",
            "[outa]",
            "-ar",
            str(sample_rate),
            "-ac",
            str(channels),
            "-c:a",
            "pcm_s16le",
            str(out_wav),
        ]
    )
    return {
        "type": "competing_speech",
        "crosstalk_case_id": xtalk_id,
        "snr_db": snr_db,
        "offset_ms": offset_ms,
        "description": spec.get("description", ""),
    }


def apply_packet_dropout(
    in_wav: Path,
    out_wav: Path,
    resolved_chunks: list[dict],
    spec: dict,
) -> list[dict]:
    samples, sr, ch = read_wav_i16(in_wav)
    n_frames = len(samples) // ch
    out = array("h", samples)
    ramp_frames = max(1, int(round(0.002 * sr)))
    records: list[dict] = []
    for drop in spec.get("dropouts", []):
        anchor = drop.get("anchor", "chunk_start")
        offset_ms = float(drop.get("offset_ms", 0))
        if anchor == "chunk_start":
            base_ms = resolved_chunks[int(drop["chunk_index"])]["start_ms"]
        elif anchor == "chunk_end":
            base_ms = resolved_chunks[int(drop["chunk_index"])]["end_ms"]
        else:
            base_ms = 0.0
        start_ms = max(0.0, base_ms + offset_ms)
        dur_ms = int(drop.get("duration_ms", 90))
        f_start = max(0, min(n_frames, int(round(start_ms * sr / 1000.0))))
        f_end = max(f_start, min(n_frames, int(round((start_ms + dur_ms) * sr / 1000.0))))
        for f in range(f_start, f_end):
            if f - f_start < ramp_frames:
                scale = 1.0 - (f - f_start + 1) / float(ramp_frames)
            elif f_end - f <= ramp_frames:
                scale = 1.0 - (f_end - f) / float(ramp_frames)
            else:
                scale = 0.0
            base = f * ch
            for c in range(ch):
                out[base + c] = int(round(out[base + c] * scale))
        records.append(
            {
                "type": "packet_dropout",
                "start_ms": round(start_ms, 2),
                "end_ms": round(start_ms + dur_ms, 2),
                "duration_ms": dur_ms,
                "description": drop.get("description", ""),
            }
        )
    write_wav_i16(out_wav, out, sr, ch)
    return records


async def build_case(
    case: dict,
    cases_by_id: dict[str, dict],
    sample_rate: int,
    channels: int,
    leading_ms: int,
    trailing_ms: int,
    out_dir: Path,
    cache_dir: Path,
    work_dir: Path,
    force: bool,
) -> dict:
    case_id = case["id"]
    out_wav = out_dir / case["wav_filename"]
    case_tmp = work_dir / case_id
    case_tmp.mkdir(parents=True, exist_ok=True)

    # Support inheriting speech chunks from base_case_id so perturbed variants
    # reuse cached TTS chunks deterministically without redundant TTS calls.
    effective_case = dict(case)
    if effective_case.get("base_case_id"):
        base_case = cases_by_id[effective_case["base_case_id"]]
        for inherit_key in ("chunks", "voice", "rate", "language", "target_language", "reference_text", "expected_segments", "expected_segment_count", "expected_segment_range", "short_response"):
            if inherit_key not in effective_case and inherit_key in base_case:
                effective_case[inherit_key] = base_case[inherit_key]

    clean_wav, lead_actual_ms, trail_actual_ms, resolved_chunks = await build_clean_stitched_wav(
        effective_case,
        sample_rate,
        channels,
        leading_ms,
        trailing_ms,
        cache_dir,
        case_tmp,
        force,
    )

    resolved_interference: list[dict] = []
    cur_wav = clean_wav

    if effective_case.get("interference"):
        inter_wav = case_tmp / "step_interference.wav"
        cmd = ["ffmpeg", "-y", "-v", "error", "-i", str(cur_wav)]
        filter_parts: list[str] = []
        mix_labels: list[str] = ["[0:a]"]
        for i_idx, item in enumerate(effective_case["interference"]):
            anchor = item.get("anchor", "absolute_ms")
            offset_ms = float(item.get("offset_ms", 0))
            if anchor == "chunk_start":
                base_ms = resolved_chunks[int(item["chunk_index"])]["start_ms"]
            elif anchor == "chunk_end":
                base_ms = resolved_chunks[int(item["chunk_index"])]["end_ms"]
            else:
                base_ms = 0.0
            start_ms = max(0.0, base_ms + offset_ms)
            dur_ms = int(item["duration_ms"])
            snr_db = float(item["snr_db"])
            burst_wav = case_tmp / f"burst_{i_idx:02d}.wav"
            make_interference_wav(
                burst_wav,
                item["type"],
                dur_ms,
                snr_db,
                TARGET_SPEECH_RMS,
                sample_rate,
                channels,
            )
            cmd.extend(["-i", str(burst_wav)])
            delay_int = int(round(start_ms))
            in_idx = i_idx + 1
            lbl = f"[b{i_idx}]"
            filter_parts.append(f"[{in_idx}:a]adelay={delay_int}|{delay_int}{lbl}")
            mix_labels.append(lbl)
            resolved_interference.append(
                {
                    "type": item["type"],
                    "start_ms": round(start_ms, 2),
                    "end_ms": round(start_ms + dur_ms, 2),
                    "duration_ms": dur_ms,
                    "snr_db": snr_db,
                    "description": item.get("description", ""),
                }
            )
        n_inputs = len(mix_labels)
        filter_complex = ";".join(filter_parts) + f";{''.join(mix_labels)}amix=inputs={n_inputs}:duration=first:normalize=0,alimiter=limit=0.98[outa]"
        cmd.extend(
            [
                "-filter_complex",
                filter_complex,
                "-map",
                "[outa]",
                "-ar",
                str(sample_rate),
                "-ac",
                str(channels),
                "-c:a",
                "pcm_s16le",
                str(inter_wav),
            ]
        )
        run_cmd(cmd)
        cur_wav = inter_wav

    for p_idx, pspec in enumerate(effective_case.get("perturbations") or []):
        p_kind = pspec["type"]
        step_dir = case_tmp / f"pert_{p_idx:02d}_{p_kind}"
        step_dir.mkdir(parents=True, exist_ok=True)
        next_wav = case_tmp / f"step_pert_{p_idx:02d}.wav"
        if p_kind == "steady_noise_hum":
            rec = apply_steady_noise_hum(cur_wav, next_wav, pspec, step_dir, TARGET_SPEECH_RMS, sample_rate, channels)
            resolved_interference.append(rec)
        elif p_kind == "reverb_echo":
            rec = apply_reverb_echo(cur_wav, next_wav, pspec, step_dir, sample_rate, channels)
            resolved_interference.append(rec)
        elif p_kind == "farfield_dynamics":
            rec = apply_farfield_dynamics(cur_wav, next_wav, pspec)
            resolved_interference.append(rec)
        elif p_kind == "clipping_bandlimit":
            rec = apply_clipping_bandlimit(cur_wav, next_wav, pspec, step_dir, sample_rate, channels)
            resolved_interference.append(rec)
        elif p_kind == "competing_speech":
            rec = await apply_competing_speech(
                cur_wav,
                next_wav,
                pspec,
                step_dir,
                cases_by_id,
                sample_rate,
                channels,
                leading_ms,
                trailing_ms,
                out_dir,
                cache_dir,
                force,
                TARGET_SPEECH_RMS,
            )
            resolved_interference.append(rec)
        elif p_kind == "packet_dropout":
            recs = apply_packet_dropout(cur_wav, next_wav, resolved_chunks, pspec)
            resolved_interference.extend(recs)
        else:
            raise ValueError(f"unsupported perturbation type: {p_kind}")
        cur_wav = next_wav

    shutil.copy2(cur_wav, out_wav)

    total_ms = ffprobe_duration_ms(out_wav)
    overall_rms = wav_rms(out_wav)

    resolved_case = dict(effective_case)
    resolved_case["condition"] = effective_case.get(
        "condition",
        "interfered" if resolved_interference else "clean",
    )
    resolved_case["interference_type"] = effective_case.get("interference_type", "none")
    resolved_case["leading_silence_actual_ms"] = round(lead_actual_ms, 2)
    resolved_case["trailing_silence_actual_ms"] = round(trail_actual_ms, 2)
    resolved_case["chunks_resolved"] = resolved_chunks
    resolved_case["interference_resolved"] = resolved_interference
    resolved_case["total_duration_ms"] = round(total_ms, 2)
    resolved_case["total_duration_s"] = round(total_ms / 1000.0, 3)
    resolved_case["overall_rms"] = round(overall_rms, 5)
    resolved_case["wav_bytes"] = out_wav.stat().st_size
    resolved_case["wav_sha256"] = sha256_file(out_wav)
    return resolved_case


async def async_main(args: argparse.Namespace) -> int:
    manifest_path = Path(args.manifest).resolve()
    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    sample_rate = int(manifest.get("sample_rate_hz", 48000))
    channels = int(manifest.get("channels", 2))
    leading_ms = int(manifest.get("leading_silence_ms", 1000))
    trailing_ms = int(manifest.get("trailing_silence_ms", 2500))

    all_cases = manifest["cases"]
    cases_by_id = {c["id"]: c for c in all_cases}
    cases = all_cases
    if args.case:
        wanted = set(args.case)
        cases = [c for c in cases if c["id"] in wanted]
        if not cases:
            raise ValueError(f"no matching cases for {args.case}")

    cache_dir = Path(args.cache_dir).resolve() if args.cache_dir else out_dir / ".tts_cache"
    cache_dir.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="build_", dir=str(out_dir)) as tmp_str:
        work_dir = Path(tmp_str)
        resolved_cases: list[dict] = []
        for idx, case in enumerate(cases, 1):
            print(f"[{idx}/{len(cases)}] generating {case['id']} ({case['language']} -> {case['target_language']})...", flush=True)
            resolved = await build_case(
                case,
                cases_by_id,
                sample_rate,
                channels,
                leading_ms,
                trailing_ms,
                out_dir,
                cache_dir,
                work_dir,
                args.force,
            )
            resolved_cases.append(resolved)
            print(
                f"    -> {case['wav_filename']}: {resolved['total_duration_s']}s, "
                f"{resolved['wav_bytes']} B, rms={resolved['overall_rms']}",
                flush=True,
            )

    resolved_manifest = {
        "schema_version": manifest.get("schema_version", 1),
        "suite_name": manifest.get("suite_name", "mozart_eval_suite"),
        "sample_rate_hz": sample_rate,
        "channels": channels,
        "sample_format": manifest.get("sample_format", "S16_LE"),
        "leading_silence_ms": leading_ms,
        "trailing_silence_ms": trailing_ms,
        "source_manifest": str(manifest_path.name),
        "cases": resolved_cases,
    }
    resolved_path = out_dir / "manifest_resolved.json"
    resolved_path.write_text(json.dumps(resolved_manifest, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    print(f"Wrote {len(resolved_cases)} WAVs and {resolved_path}", flush=True)
    return 0


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Generate Mozart 48 kHz stereo WAV evaluation suite")
    p.add_argument("--manifest", default=str(DEFAULT_MANIFEST), help="Path to test_suite_manifest.json")
    p.add_argument("--out-dir", default=str(DEFAULT_OUT_DIR), help="Output directory for WAVs and manifest_resolved.json")
    p.add_argument("--cache-dir", default="", help="Optional TTS MP3 cache directory")
    p.add_argument("--case", action="append", default=[], help="Generate only specific case ID(s)")
    p.add_argument("--force", action="store_true", help="Re-download TTS audio even if cached")
    return p.parse_args()


if __name__ == "__main__":
    sys.exit(asyncio.run(async_main(parse_args())))
