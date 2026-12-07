#!/usr/bin/env python3
"""Opaque-box E2E Broadcast anti-feedback, double-talk, post-TTS breathy release,
and RVC loudspeaker anti-howling smoke harness for Mozart on Jetson.

Never executes live audio playback or capture on the host machine.
Use `--dry-run` for offline deterministic simulation via FakeJetsonTransport.
"""

from __future__ import annotations

import abc
import argparse
from array import array
import copy
from dataclasses import dataclass, field
from datetime import datetime, timezone
import json
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
try:
    import tomllib
except ImportError:  # pragma: no cover - Python < 3.11 fallback
    tomllib = None  # type: ignore[assignment]
from typing import Any, Sequence
import wave

TOOLS_DIR = Path(__file__).resolve().parent
if str(TOOLS_DIR) not in sys.path:
    sys.path.insert(0, str(TOOLS_DIR))

import score_breathy_suite  # noqa: E402

# MCTL SOCK_SEQPACKET wire protocol constants (core/src/ctl.rs)
MCTL_MAGIC = 0x4C54434D
MCTL_VERSION = 1
MCTL_HEADER_STRUCT = struct.Struct("<IHHII")
MCTL_HEADER_BYTES = MCTL_HEADER_STRUCT.size  # 16 bytes
MCTL_MAX_BODY_BYTES = 65536

DAEMON_GET_STATUS = 0x0102
DAEMON_MUTE_SET = 0x0104
DAEMON_TRANSLATE_SET = 0x0106
DAEMON_SPEECH_SET = 0x0107  # Guarded: NEVER invoke after mode broadcast (causes mode::unmanage)
DAEMON_SPEECH_CLEAR = 0x0109
DAEMON_CONFIG_SET = 0x011A
DAEMON_DEVICE_USE = 0x0121
DAEMON_OUTPUT_MODE_SET = 0x0122
DAEMON_MIC_MIXER_SET = 0x0125
PRE_GET_STATUS = 0x0204
PRE_SET_AEC = 0x020A
PRE_SET_MIC_MIXER = 0x020C
TTS_GET_STATUS = 0x0602
TTS_JOB_SUBMIT = 0x0610
TTS_JOB_REPLY = 0x0611
TTS_JOB_STOP = 0x0612

DEFAULT_RUNTIME_DIR = "~/mozart-runtime"
DEFAULT_SUBTITLES_PATH = "~/.local/state/mozart/subtitles.jsonl"
DEFAULT_BREATHY_MANIFEST = TOOLS_DIR / "breathy_suite_manifest.json"
DEFAULT_BREATHY_WAV_DIR = Path(__file__).resolve().parents[2] / "assets" / "20261207_breathy_suite"
DEFAULT_OUT_BASE = Path(__file__).resolve().parents[2] / "assets" / "out"
DMIX_PLAYBACK_DEVICE = "dmix:CARD=Device,DEV=0"
VRAM_SAFE_THRESHOLD_MIB = 700.0
DEFAULT_DAEMON_POLL_INTERVAL_MS = 1000
E4_FAST_POLL_INTERVAL_MS = 50
DEFAULT_GAINS = (9, 60, 100)
DEFAULT_RELEASE_MS = (250, 400)
ALL_ROUNDS = ("E1", "E2", "E3", "E4", "E5")
MODE_TO_ROUNDS: dict[str, tuple[str, ...]] = {
    "all": ALL_ROUNDS,
    "broadcast": ("E1", "E2"),
    "double-talk": ("E3",),
    "post-tts-breathy": ("E4",),
    "rvc": ("E5",),
}

SSH_BASE_OPTS = [
    "-o", "BatchMode=yes",
    "-o", "ConnectTimeout=10",
    "-o", "ServerAliveInterval=5",
    "-o", "ServerAliveCountMax=3",
    "-o", "ControlMaster=auto",
    "-o", "ControlPersist=120",
    "-o", "ControlPath=~/.ssh/mozart-cm-%C",
]

REMOTE_SEQPACKET_PY = r"""
import json, os, socket, struct, sys

MAGIC = 0x4C54434D
VERSION = 1
HDR = struct.Struct("<IHHII")


def _emit_err(kind, detail):
    print(json.dumps({"__mctl_transport_error__": True, "kind": kind, "detail": str(detail)}))


def _main():
    sock_path = os.path.expanduser(sys.argv[1])
    cmd_type = int(sys.argv[2], 0)
    req_id = int(sys.argv[3], 0)
    body_bytes = sys.stdin.buffer.read()

    if len(body_bytes) > 65536:
        _emit_err("protocol", f"body_too_large:{len(body_bytes)}")
        return

    frame = HDR.pack(MAGIC, VERSION, cmd_type, req_id, len(body_bytes)) + body_bytes
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    sock.settimeout(20.0)
    try:
        sock.connect(sock_path)
        sock.sendall(frame)
        reply = sock.recv(65536 + 16)
    finally:
        sock.close()

    if len(reply) < 16:
        _emit_err("protocol", f"short_reply:{len(reply)}")
        return
    magic, ver, rtype, rreq_id, blen = HDR.unpack_from(reply, 0)
    if magic != MAGIC or ver != VERSION:
        _emit_err("protocol", f"bad_header:{magic:#x}:{ver}")
        return
    if blen > 65536 or len(reply) != 16 + blen:
        _emit_err("protocol", f"bad_body_len:{blen}:reply_len={len(reply)}")
        return
    payload = reply[16:16 + blen]
    body = json.loads(payload.decode("utf-8"))
    print(json.dumps({"reply_type": rtype, "request_id": rreq_id, "body": body}))


try:
    _main()
except OSError as exc:
    _emit_err("oserror", f"{type(exc).__name__}: {exc}")
except json.JSONDecodeError as exc:
    _emit_err("json", f"{type(exc).__name__}: {exc}")
except (ValueError, struct.error, SystemExit) as exc:
    _emit_err("protocol", f"{type(exc).__name__}: {exc}")
"""


class MctlProtocolError(ValueError):
    """Raised when MCTL wire framing or envelope validation fails."""


class HarnessControlError(RuntimeError):
    """Raised when a critical control, SSH, or hardware precondition fails."""

    def __init__(self, message: str, *, restore_errors: list[dict[str, str]] | None = None) -> None:
        super().__init__(message)
        self.restore_errors = list(restore_errors or [])


HarnessAbortError = HarnessControlError
_RESTORE_EXCS = (
    HarnessControlError,
    MctlProtocolError,
    OSError,
    ValueError,
    subprocess.SubprocessError,
    json.JSONDecodeError,
    KeyError,
    TypeError,
)


def pack_mctl_frame(cmd_type: int, request_id: int, body: dict[str, Any]) -> bytes:
    if not (0 <= cmd_type <= 0xFFFF):
        raise ValueError(f"cmd_type out of u16 range: {cmd_type}")
    if not (0 <= request_id <= 0xFFFFFFFF):
        raise ValueError(f"request_id out of u32 range: {request_id}")
    payload = json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
    if len(payload) > MCTL_MAX_BODY_BYTES:
        raise MctlProtocolError(
            f"MCTL body length {len(payload)} exceeds max {MCTL_MAX_BODY_BYTES}"
        )
    header = MCTL_HEADER_STRUCT.pack(
        MCTL_MAGIC,
        MCTL_VERSION,
        cmd_type,
        request_id,
        len(payload),
    )
    return header + payload


def unpack_mctl_frame(raw: bytes) -> tuple[int, int, dict[str, Any]]:
    if len(raw) < MCTL_HEADER_BYTES:
        raise MctlProtocolError(f"Short MCTL frame: {len(raw)} < {MCTL_HEADER_BYTES}")
    magic, version, cmd_type, request_id, body_len = MCTL_HEADER_STRUCT.unpack_from(raw, 0)
    if magic != MCTL_MAGIC:
        raise MctlProtocolError(f"Bad MCTL magic: {magic:#010x} != {MCTL_MAGIC:#010x}")
    if version != MCTL_VERSION:
        raise MctlProtocolError(f"Bad MCTL version: {version} != {MCTL_VERSION}")
    if body_len > MCTL_MAX_BODY_BYTES:
        raise MctlProtocolError(
            f"MCTL body_len {body_len} exceeds limit {MCTL_MAX_BODY_BYTES}"
        )
    expected_total = MCTL_HEADER_BYTES + body_len
    if len(raw) != expected_total:
        raise MctlProtocolError(
            f"MCTL frame length mismatch: got {len(raw)}, expected {expected_total}"
        )
    try:
        decoded = json.loads(raw[MCTL_HEADER_BYTES:expected_total].decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise MctlProtocolError(f"Invalid MCTL JSON body: {exc}") from exc
    if not isinstance(decoded, dict):
        raise MctlProtocolError("MCTL JSON body must be an object")
    return cmd_type, request_id, decoded


# Clean aliases preserved for existing callers
encode_mctl_frame = pack_mctl_frame
decode_mctl_frame = unpack_mctl_frame


def send_mctl_rpc(
    sock: socket.socket,
    cmd_type: int,
    request_id: int,
    body: dict[str, Any],
    expected_reply_types: tuple[int, ...] | None = None,
    timeout_s: float = 15.0,
) -> tuple[int, dict[str, Any]]:
    frame = pack_mctl_frame(cmd_type, request_id, body)
    sock.settimeout(timeout_s)
    sock.sendall(frame)
    raw_reply = sock.recv(MCTL_HEADER_BYTES + MCTL_MAX_BODY_BYTES)
    reply_type, reply_req_id, reply_body = unpack_mctl_frame(raw_reply)
    if reply_req_id != request_id:
        raise MctlProtocolError(
            f"MCTL request_id mismatch: sent {request_id}, got {reply_req_id}"
        )
    allowed = expected_reply_types if expected_reply_types is not None else (cmd_type,)
    if reply_type not in allowed:
        raise MctlProtocolError(
            f"MCTL reply_type {reply_type:#06x} not in expected {[hex(t) for t in allowed]}"
        )
    return reply_type, reply_body


def build_tts_job_payload(
    text: str,
    utterance_id: str,
    issued_ns: int | None = None,
    voice_params: dict[str, Any] | None = None,
) -> dict[str, Any]:
    if not isinstance(text, str) or not text.strip():
        raise MctlProtocolError("TTS_JOB_SUBMIT text must be a non-empty string")
    if not isinstance(utterance_id, str) or not utterance_id:
        raise MctlProtocolError("TTS_JOB_SUBMIT utterance_id must be a non-empty string")
    payload: dict[str, Any] = {
        "text": text,
        "utterance_id": utterance_id,
    }
    if issued_ns is not None:
        if isinstance(issued_ns, bool) or not isinstance(issued_ns, int) or issued_ns <= 0:
            raise MctlProtocolError("TTS_JOB_SUBMIT issued_ns must be a positive integer")
        payload["issued_ns"] = issued_ns
    if voice_params is not None:
        if not isinstance(voice_params, dict):
            raise MctlProtocolError("TTS_JOB_SUBMIT voice_params must be a dict")
        payload["voice_params"] = voice_params
    return payload


def build_mic_mixer_payload(
    volume_percent: int | None = None,
    agc_enabled: bool | None = None,
) -> dict[str, Any]:
    if volume_percent is None and agc_enabled is None:
        raise MctlProtocolError("DAEMON_MIC_MIXER_SET requires volume_percent or agc_enabled")
    payload: dict[str, Any] = {}
    if volume_percent is not None:
        if isinstance(volume_percent, bool) or not isinstance(volume_percent, int):
            raise MctlProtocolError("volume_percent must be an integer")
        if not (0 <= volume_percent <= 100):
            raise MctlProtocolError(f"volume_percent must be within 0..=100, got {volume_percent}")
        payload["volume_percent"] = volume_percent
    if agc_enabled is not None:
        if not isinstance(agc_enabled, bool):
            raise MctlProtocolError("agc_enabled must be a bool")
        payload["agc_enabled"] = agc_enabled
    return payload


def parse_gains_arg(raw: str) -> list[int]:
    parts = [p.strip() for p in raw.split(",") if p.strip()]
    if not parts:
        raise ValueError("--gains must contain at least one integer in 0..=100")
    gains: list[int] = []
    for part in parts:
        try:
            val = int(part)
        except ValueError as exc:
            raise ValueError(f"Invalid gain value {part!r}: must be integer 0..=100") from exc
        if not (0 <= val <= 100):
            raise ValueError(f"Gain {val} out of valid range 0..=100")
        gains.append(val)
    return gains


def parse_release_ms_arg(raw: str) -> list[int]:
    parts = [p.strip() for p in str(raw).split(",") if p.strip()]
    if not parts:
        raise ValueError("--release-ms must contain at least one non-negative integer")
    delays: list[int] = []
    for part in parts:
        try:
            val = int(part)
        except ValueError as exc:
            raise ValueError(f"Invalid release-ms value {part!r}: must be integer >= 0") from exc
        if val < 0:
            raise ValueError(f"release-ms {val} must be >= 0")
        delays.append(val)
    return delays


def parse_rounds_arg(raw: str) -> list[str]:
    parts = [p.strip().upper() for p in raw.split(",") if p.strip()]
    if not parts:
        raise ValueError("--rounds must specify at least one round from E1..E5")
    for p in parts:
        if p not in ALL_ROUNDS:
            raise ValueError(f"Unknown round {p!r}; expected subset of {ALL_ROUNDS}")
    return parts


def extract_bridge_target_language(toml_text: str) -> str:
    section = ""
    for line in toml_text.splitlines():
        m_sec = re.match(r"^\s*(\[\[[^\]]+\]\]|\[[^\]]+\])\s*(?:#.*)?$", line)
        if m_sec:
            hdr = m_sec.group(1)
            section = hdr if hdr.startswith("[[") else hdr[1:-1].strip()
            continue
        if section == "bridge":
            m_kv = re.match(r"^\s*target_language\s*=\s*['\"]([A-Za-z0-9_-]+)['\"]", line)
            if m_kv:
                return m_kv.group(1).lower()
    return "en"


def extract_daemon_poll_interval_ms(
    toml_text: str,
    default_ms: int = DEFAULT_DAEMON_POLL_INTERVAL_MS,
) -> int:
    if tomllib is not None:
        try:
            parsed = tomllib.loads(toml_text)
        except ValueError:
            parsed = None
        if isinstance(parsed, dict):
            daemon_sec = parsed.get("daemon")
            if isinstance(daemon_sec, dict):
                val = daemon_sec.get("poll_interval_ms")
                if isinstance(val, int) and not isinstance(val, bool) and val > 0:
                    return val
            return default_ms

    section = ""
    for line in toml_text.splitlines():
        m_sec = re.match(r"^\s*(\[\[[^\]]+\]\]|\[[^\]]+\])\s*(?:#.*)?$", line)
        if m_sec:
            hdr = m_sec.group(1)
            section = hdr if hdr.startswith("[[") else hdr[1:-1].strip()
            continue
        if section == "daemon":
            m_kv = re.match(r"^\s*poll_interval_ms\s*=\s*([0-9_]+)\s*(?:#.*)?$", line)
            if m_kv:
                val = int(m_kv.group(1).replace("_", ""))
                if val > 0:
                    return val
    return default_ms


def parse_meminfo_available_mib(meminfo_text: str) -> float | None:
    for line in meminfo_text.splitlines():
        if line.startswith("MemAvailable:"):
            parts = line.split()
            if len(parts) >= 2:
                try:
                    kb = float(parts[1])
                except ValueError:
                    return None
                return round(kb / 1024.0, 2)
    return None


def parse_amixer_mic_output(amixer_text: str) -> dict[str, Any]:
    """Parse `amixer -c <card> sget <control>` output for capture volume, dB, and switch."""
    ctrl_match = re.search(r"Simple mixer control '([^']+)'", amixer_text)
    limits_match = re.search(r"Limits:\s*Capture\s+(-?\d+)\s*-\s*(-?\d+)", amixer_text)
    cap_matches = re.findall(
        r"Capture\s+(-?\d+)\s+\[(\d+)%\](?:\s+\[([+-]?\d+(?:\.\d+)?)dB\])?(?:\s+\[(on|off)\])?",
        amixer_text,
        flags=re.IGNORECASE,
    )
    raw_values = [int(m[0]) for m in cap_matches]
    pct_values = [int(m[1]) for m in cap_matches]
    db_values = [float(m[2]) for m in cap_matches if m[2]]
    switch_values = [m[3].lower() == "on" for m in cap_matches if m[3]]
    capture_switch_on: bool | None = all(switch_values) if switch_values else None

    return {
        "control": ctrl_match.group(1) if ctrl_match else None,
        "min_raw": int(limits_match.group(1)) if limits_match else None,
        "max_raw": int(limits_match.group(2)) if limits_match else None,
        "raw_values": raw_values,
        "raw": raw_values[0] if raw_values else None,
        "percent_values": pct_values,
        "volume_percent": pct_values[0] if pct_values else None,
        "gain_db": db_values[0] if db_values else None,
        "capture_switches": switch_values,
        "capture_switch_on": capture_switch_on,
        "raw_text": amixer_text.strip(),
    }


def trim_wav_leading_silence(
    src_wav: Path,
    dst_wav: Path,
    leading_silence_ms: int,
) -> int:
    """Write a copy of `src_wav` skipping up to `leading_silence_ms` of leading frames."""
    if leading_silence_ms <= 0:
        shutil.copyfile(src_wav, dst_wav)
        return 0
    with wave.open(str(src_wav), "rb") as wf_in:
        params = wf_in.getparams()
        sr = wf_in.getframerate()
        nframes = wf_in.getnframes()
        min_keep = min(nframes, max(1, int(sr * 0.1)))
        skip_frames = min(int(round(sr * leading_silence_ms / 1000.0)), max(0, nframes - min_keep))
        wf_in.setpos(skip_frames)
        remaining = wf_in.readframes(nframes - skip_frames)
    dst_wav.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(dst_wav), "wb") as wf_out:
        wf_out.setparams(params)
        wf_out.writeframes(remaining)
    return int(round(skip_frames * 1000.0 / max(1, sr)))


def prepare_dmix_wav(
    src_wav: Path,
    dst_wav: Path,
    *,
    leading_silence_ms: int = 0,
    target_rms: float | None = None,
) -> int:
    """Trim leading silence and optionally boost quiet loopback-normalized WAVs for acoustic dmix playback."""
    trimmed_ms = trim_wav_leading_silence(src_wav, dst_wav, leading_silence_ms)
    if target_rms is None or target_rms <= 0.0:
        return trimmed_ms
    with wave.open(str(dst_wav), "rb") as wf:
        if wf.getsampwidth() != 2:
            return trimmed_ms
        params = wf.getparams()
        raw = wf.readframes(wf.getnframes())
    if not raw:
        return trimmed_ms
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    active_sq = [float(s) * float(s) / (32768.0 * 32768.0) for s in samples if abs(s) > 3]
    if not active_sq:
        return trimmed_ms
    cur_rms = math.sqrt(sum(active_sq) / len(active_sq))
    peak = max(abs(s) for s in samples) / 32768.0
    if cur_rms <= 1e-5 or cur_rms >= target_rms or peak <= 1e-5:
        return trimmed_ms
    gain = min(target_rms / cur_rms, 0.92 / peak)
    if gain <= 1.02:
        return trimmed_ms
    scaled = array("h", (max(-32767, min(32767, int(round(s * gain)))) for s in samples))
    if sys.byteorder != "little":
        scaled.byteswap()
    with wave.open(str(dst_wav), "wb") as wf_out:
        wf_out.setparams(params)
        wf_out.writeframes(scaled.tobytes())
    return trimmed_ms


def compute_wav_rms_series_db(wav_path: Path, frame_ms: float = 50.0) -> list[float]:
    """Compute per-window RMS levels in dBFS from a PCM16 WAV file."""
    with wave.open(str(wav_path), "rb") as wf:
        if wf.getsampwidth() != 2:
            raise ValueError(f"Expected 16-bit PCM WAV, got sampwidth={wf.getsampwidth()}")
        sr = wf.getframerate()
        ch = max(1, wf.getnchannels())
        raw = wf.readframes(wf.getnframes())
    if not raw:
        return []
    samples = array("h")
    samples.frombytes(raw)
    if sys.byteorder != "little":
        samples.byteswap()
    step = max(1, int(round(sr * frame_ms / 1000.0))) * ch
    series: list[float] = []
    for idx in range(0, len(samples), step):
        seg = samples[idx : idx + step]
        if not seg:
            continue
        mean_sq = sum(float(s) * float(s) for s in seg) / (len(seg) * 32768.0 * 32768.0)
        db = 10.0 * math.log10(max(mean_sq, 1e-12))
        series.append(round(db, 2))
    return series


def parse_subtitles_jsonl(text: str) -> tuple[list[dict[str, Any]], int]:
    rows: list[dict[str, Any]] = []
    malformed = 0
    for raw in text.splitlines():
        s = raw.strip()
        if not s:
            continue
        try:
            obj = json.loads(s)
        except json.JSONDecodeError:
            malformed += 1
            continue
        if not isinstance(obj, dict):
            malformed += 1
            continue
        rows.append(obj)
    return rows, malformed


def extract_final_subtitles(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Return latest finalized subtitle record per utterance_id in appearance order."""
    by_uid: dict[str, dict[str, Any]] = {}
    order: list[str] = []
    for row in rows:
        if row.get("final") is not True:
            continue
        uid = row.get("utterance_id")
        key = str(uid) if uid else f"__anon_{len(order)}"
        if key not in by_uid:
            by_uid[key] = row
            order.append(key)
        else:
            prev = by_uid[key]
            rev = row.get("revision")
            prev_rev = prev.get("revision")
            if rev is None or not isinstance(prev_rev, (int, float)) or (
                isinstance(rev, (int, float)) and rev >= prev_rev
            ):
                by_uid[key] = row
    return [by_uid[k] for k in order]


def join_subtitle_texts(final_rows: list[dict[str, Any]], field: str = "zh") -> str:
    parts = [str(r.get(field) or "").strip() for r in final_rows]
    parts = [p for p in parts if p]
    if not parts:
        return ""
    out = parts[0]
    for nxt in parts[1:]:
        if out and nxt and out[-1].isascii() and out[-1].isalnum() and nxt[0].isascii() and nxt[0].isalnum():
            out += " " + nxt
        else:
            out += nxt
    return out


def extract_aec_metrics(
    timeline: list[dict[str, Any]],
    aec_start: dict[str, Any] | None,
    aec_end: dict[str, Any] | None,
) -> dict[str, Any]:
    erle_vals = [float(p["erle_db"]) for p in timeline if p.get("erle_db") is not None]
    erl_vals = [float(p["erl_db"]) for p in timeline if p.get("erl_db") is not None]
    res_vals = [
        float(p["residual_echo_likelihood"])
        for p in timeline
        if p.get("residual_echo_likelihood") is not None
    ]
    div_vals = [
        float(p["divergent_fraction"])
        for p in timeline
        if p.get("divergent_fraction") is not None
    ]
    delay_offsets = [
        abs(int(p["delay_ms"]) - int(p["stream_delay_ms"]))
        for p in timeline
        if p.get("delay_ms") is not None and p.get("stream_delay_ms") is not None
    ]

    def min_max_end(vals: list[float], end_val: Any) -> list[float] | None:
        if not vals:
            if end_val is None:
                return None
            v = float(end_val)
            return [v, v, v]
        ev = float(end_val) if end_val is not None else vals[-1]
        return [min(vals), max(vals), ev]

    end_erle = (aec_end or {}).get("erle_db")
    end_erl = (aec_end or {}).get("erl_db")
    end_delay = (aec_end or {}).get("delay_ms")
    end_stream_delay = (aec_end or {}).get("stream_delay_ms")

    return {
        "erle_db_min_max_end": min_max_end(erle_vals, end_erle),
        "erl_db_min_max_end": min_max_end(erl_vals, end_erl),
        "residual_echo_max": max(res_vals) if res_vals else (
            float((aec_end or {}).get("residual_echo_likelihood"))
            if (aec_end or {}).get("residual_echo_likelihood") is not None
            else None
        ),
        "divergent_fraction_max": max(div_vals) if div_vals else (
            float((aec_end or {}).get("divergent_fraction"))
            if (aec_end or {}).get("divergent_fraction") is not None
            else None
        ),
        "delay_ms": end_delay if end_delay is not None else (aec_start or {}).get("delay_ms"),
        "stream_delay_ms": (
            end_stream_delay if end_stream_delay is not None else (aec_start or {}).get("stream_delay_ms")
        ),
        "delay_offset_max_ms": max(delay_offsets) if delay_offsets else (
            abs(int(end_delay) - int(end_stream_delay))
            if end_delay is not None and end_stream_delay is not None
            else None
        ),
    }


def detect_howling_rms(
    rms_series_db: list[float],
    window: int = 10,
    growth_db: float = 12.0,
    sustained_high_db: float = -6.0,
    oscillation_swing_db: float = 10.0,
    sustained_floor_db: float = -28.0,
) -> dict[str, Any]:
    """Detect acoustic feedback howling via monotonic growth, saturation, or sustained oscillation."""
    if not rms_series_db:
        return {
            "howling_detected": False,
            "reasons": [],
            "max_db": None,
            "min_db": None,
            "growth_db": None,
        }

    reasons: list[str] = []
    max_db = max(rms_series_db)
    min_db = min(rms_series_db)
    win = max(2, min(window, len(rms_series_db) // 2 if len(rms_series_db) >= 4 else len(rms_series_db)))

    start_avg = sum(rms_series_db[:win]) / win
    end_avg = sum(rms_series_db[-win:]) / win
    observed_growth = round(end_avg - start_avg, 2)
    if observed_growth >= growth_db and end_avg >= -18.0:
        reasons.append(f"rms_growth:{observed_growth:.2f}dB>={growth_db:.1f}dB")

    consec_req = max(3, win // 2)
    run = 0
    for val in rms_series_db:
        if val >= sustained_high_db:
            run += 1
            if run >= consec_req:
                reasons.append(f"sustained_high_rms:{val:.2f}dBFS>={sustained_high_db:.1f}dBFS")
                break
        else:
            run = 0

    # Oscillation howling requires sustained high-floor energy (>= sustained_floor_db)
    # without dropping into normal speech-pause silence gaps (< -35 dBFS).
    active_segments: list[list[float]] = []
    cur_seg: list[float] = []
    for val in rms_series_db:
        if val >= sustained_floor_db:
            cur_seg.append(val)
        else:
            if len(cur_seg) >= 6:
                active_segments.append(cur_seg)
            cur_seg = []
    if len(cur_seg) >= 6:
        active_segments.append(cur_seg)

    for seg in active_segments:
        diffs = [seg[i + 1] - seg[i] for i in range(len(seg) - 1)]
        sign_flips = sum(
            1
            for i in range(len(diffs) - 1)
            if (diffs[i] > 1.5 and diffs[i + 1] < -1.5) or (diffs[i] < -1.5 and diffs[i + 1] > 1.5)
        )
        seg_max = max(seg)
        seg_swing = seg_max - min(seg)
        if sign_flips >= 3 and seg_swing >= oscillation_swing_db and seg_max >= -20.0:
            reasons.append(f"oscillation:flips={sign_flips},swing={seg_swing:.2f}dB")
            break

    return {
        "howling_detected": len(reasons) > 0,
        "reasons": reasons,
        "max_db": round(max_db, 2),
        "min_db": round(min_db, 2),
        "growth_db": observed_growth,
    }


def score_broadcast_antifeedback_round(
    round_data: dict[str, Any],
    *,
    aec_expected: bool,
    min_mem_mib: float = VRAM_SAFE_THRESHOLD_MIB,
) -> dict[str, Any]:
    reasons: list[str] = []
    tts_frames = int(round_data.get("tts_frames_played_delta") or 0)
    asr_finals = int(round_data.get("asr_finals_delta") or 0)
    bridge_deliv = int(round_data.get("bridge_speech_delivered_delta") or 0)
    clips = int(round_data.get("aec_capture_clips_delta") or 0)
    final_subs = extract_final_subtitles(round_data.get("subtitles_delta") or [])
    mem_min = round_data.get("mem_available_min_mib")

    if tts_frames <= 0:
        reasons.append("tts_frames_played_delta<=0")
    if mem_min is None or float(mem_min) < min_mem_mib:
        reasons.append(f"mem_available_below_{min_mem_mib:.0f}_mib:{mem_min}")

    if aec_expected:
        if asr_finals != 0:
            reasons.append(f"asr_echo_leak_finals:{asr_finals}")
        if bridge_deliv != 0:
            reasons.append(f"bridge_speech_delivered_leak:{bridge_deliv}")
        if len(final_subs) != 0:
            reasons.append(f"final_subtitles_leak:{len(final_subs)}")
        if clips != 0:
            reasons.append(f"aec_capture_clips:{clips}")
    else:
        coupling_observed = asr_finals >= 1 or bridge_deliv >= 1 or len(final_subs) >= 1
        if not coupling_observed:
            reasons.append("aec_off_zero_physical_coupling")

    return {
        "passed": len(reasons) == 0,
        "fail_reasons": reasons,
        "final_subtitles_count": len(final_subs),
        "physical_coupling_verified": (asr_finals >= 1 or bridge_deliv >= 1 or len(final_subs) >= 1),
    }


def score_double_talk_round(
    round_data: dict[str, Any],
    expected_keywords: list[str],
    *,
    language: str = "zh",
    forbidden_echo_tokens: list[str] | None = None,
    min_mem_mib: float = VRAM_SAFE_THRESHOLD_MIB,
) -> dict[str, Any]:
    reasons: list[str] = []
    tts_frames = int(round_data.get("tts_frames_played_delta") or 0)
    asr_finals = int(round_data.get("asr_finals_delta") or 0)
    final_subs = extract_final_subtitles(round_data.get("subtitles_delta") or [])
    hyp_text = join_subtitle_texts(final_subs)
    hyp_tokens = score_breathy_suite.tokenize_for_lang(hyp_text, language)
    mem_min = round_data.get("mem_available_min_mib")

    if tts_frames <= 0:
        reasons.append("tts_frames_played_delta<=0")
    if asr_finals < 1:
        reasons.append("no_bargein_asr_finals")
    if not hyp_tokens:
        reasons.append("empty_bargein_transcript")

    expected_norm = [
        tok
        for kw in expected_keywords
        for tok in score_breathy_suite.tokenize_for_lang(kw, language)
    ]
    matched_kw = [tok for tok in expected_norm if tok in hyp_tokens]
    kw_recall = round(len(matched_kw) / max(1, len(expected_norm)), 4) if expected_norm else 1.0
    if expected_norm and kw_recall < 0.5:
        reasons.append(f"bargein_keywords_missing:{kw_recall:.2f}<0.50")

    echo_leak_hits: list[str] = []
    if forbidden_echo_tokens:
        echo_norm = [
            tok
            for tk in forbidden_echo_tokens
            for tok in score_breathy_suite.tokenize_for_lang(tk, language)
        ]
        echo_leak_hits = [tok for tok in echo_norm if tok in hyp_tokens]
        if len(echo_leak_hits) >= max(2, len(echo_norm) // 2 + 1):
            reasons.append("tts_echo_leak_during_double_talk")

    if mem_min is None or float(mem_min) < min_mem_mib:
        reasons.append(f"mem_available_below_{min_mem_mib:.0f}_mib:{mem_min}")

    return {
        "passed": len(reasons) == 0,
        "fail_reasons": reasons,
        "hypothesis_text": hyp_text,
        "keyword_recall": kw_recall,
        "echo_leak_hits": echo_leak_hits,
    }


def score_post_tts_breathy_round(
    round_data: dict[str, Any],
    case: dict[str, Any],
    *,
    min_recall: float = 0.85,
    min_mem_mib: float = VRAM_SAFE_THRESHOLD_MIB,
) -> dict[str, Any]:
    final_subs = extract_final_subtitles(round_data.get("subtitles_delta") or [])
    hyp_text = join_subtitle_texts(final_subs)
    breathy_score = score_breathy_suite.score_breathy_case(case, hyp_text, min_recall=min_recall)
    reasons = list(breathy_score["fail_reasons"])

    if int(round_data.get("tts_frames_played_delta") or 0) <= 0:
        reasons.append("tts_burst_frames_played_delta<=0")
    mem_min = round_data.get("mem_available_min_mib")
    if mem_min is None or float(mem_min) < min_mem_mib:
        reasons.append(f"mem_available_below_{min_mem_mib:.0f}_mib:{mem_min}")

    return {
        "passed": len(reasons) == 0,
        "fail_reasons": reasons,
        "hypothesis_text": hyp_text,
        "onset_preserved": breathy_score["onset_preserved"],
        "tail_preserved": breathy_score["tail_preserved"],
        "breathy_token_recall": breathy_score["breathy_token_recall"],
        "breathy_score": breathy_score,
    }


def score_rvc_smoke_round(
    round_data: dict[str, Any],
    *,
    expected_speech_tokens: list[str] | None = None,
    language: str = "zh",
    min_mem_mib: float = VRAM_SAFE_THRESHOLD_MIB,
    rms_series_db: list[float] | None = None,
) -> dict[str, Any]:
    reasons: list[str] = []
    speaker_state = round_data.get("speaker_state")
    playout_policy = round_data.get("playout_policy")
    if speaker_state != "realtime":
        reasons.append(f"unexpected_speaker_state:{speaker_state}")
    if playout_policy != "realtime_only":
        reasons.append(f"unexpected_playout_policy:{playout_policy}")

    resets_raw = round_data.get("aec_resets_delta")
    if resets_raw is None:
        resets_raw = round_data.get("quiet_aec_resets_delta")
    resets = int(resets_raw or 0)

    clips_raw = round_data.get("aec_capture_clips_delta")
    if clips_raw is None:
        clips_raw = round_data.get("quiet_aec_capture_clips_delta")
    clips = int(clips_raw or 0)

    quiet_finals_raw = round_data.get("quiet_hold_asr_finals_delta")
    if quiet_finals_raw is None:
        quiet_finals_raw = round_data.get("quiet_asr_finals_delta")
    quiet_finals = int(quiet_finals_raw or 0)

    div_max = round_data.get("divergent_fraction_max")
    if div_max is None:
        div_max = round_data.get("quiet_divergent_fraction_max")

    rvc_frames_out = int(round_data.get("rvc_frames_out_delta") or 0)
    rvc_last_error = round_data.get("rvc_last_error")
    mem_min = round_data.get("mem_available_min_mib")

    if resets != 0:
        reasons.append(f"aec_resets_delta:{resets}")
    if clips != 0:
        reasons.append(f"aec_capture_clips_delta:{clips}")
    if quiet_finals != 0:
        reasons.append(f"quiet_hold_spurious_asr_finals:{quiet_finals}")
    if div_max is not None and float(div_max) > 0.25:
        reasons.append(f"divergent_fraction_high:{float(div_max):.3f}>0.25")
    if rvc_frames_out <= 0:
        reasons.append(f"rvc_frames_out_stalled:{rvc_frames_out}")
    if rvc_last_error is not None:
        reasons.append(f"rvc_last_error:{rvc_last_error}")
    if mem_min is None or float(mem_min) < min_mem_mib:
        reasons.append(f"mem_available_below_{min_mem_mib:.0f}_mib:{mem_min}")

    howling_info = detect_howling_rms(rms_series_db or [])
    rms_analysis_mode = "wav_pcm_rms" if rms_series_db else "telemetry_only"
    howling_info["rms_analysis_mode"] = rms_analysis_mode
    if howling_info["howling_detected"]:
        reasons.extend(f"howling:{r}" for r in howling_info["reasons"])

    breathy_recall: float | None = None
    passthrough_preserved = rvc_frames_out > 0 and rvc_last_error is None
    if expected_speech_tokens:
        subs_src = round_data.get("speech_subtitles_delta")
        if subs_src is None:
            subs_src = round_data.get("subtitles_delta") or []
        final_subs = extract_final_subtitles(subs_src)
        hyp_text = join_subtitle_texts(final_subs)
        hyp_tokens = score_breathy_suite.tokenize_for_lang(hyp_text, language)
        exp_norm = [
            tok
            for raw in expected_speech_tokens
            for tok in score_breathy_suite.tokenize_for_lang(raw, language)
        ]
        if exp_norm:
            matched = sum(1 for tok in exp_norm if tok in hyp_tokens)
            breathy_recall = round(matched / len(exp_norm), 4)
            if breathy_recall < 0.5:
                passthrough_preserved = False
                reasons.append(f"rvc_breathy_passthrough_low:{breathy_recall:.2f}<0.50")

    return {
        "passed": len(reasons) == 0,
        "fail_reasons": reasons,
        "howling_check": howling_info,
        "rms_analysis_mode": rms_analysis_mode,
        "breathy_passthrough_recall": breathy_recall,
        "rvc_breathy_passthrough_preserved": passthrough_preserved,
    }


def _round_comparison_snapshot(rd: dict[str, Any]) -> dict[str, Any]:
    erle = rd.get("erle_db_min_max_end")
    erl = rd.get("erl_db_min_max_end")
    aec_end = rd.get("aec_end") or {}
    delay_ms = rd.get("delay_ms")
    if delay_ms is None:
        delay_ms = aec_end.get("delay_ms")
    stream_delay_ms = rd.get("stream_delay_ms")
    if stream_delay_ms is None:
        stream_delay_ms = aec_end.get("stream_delay_ms")
    return {
        "round": rd.get("round"),
        "asr_finals_delta": rd.get("asr_finals_delta"),
        "bridge_speech_submitted_delta": rd.get("bridge_speech_submitted_delta"),
        "bridge_speech_delivered_delta": rd.get("bridge_speech_delivered_delta"),
        "erle_db_min_max_end": erle,
        "erl_db_min_max_end": erl,
        "delay_ms": delay_ms,
        "stream_delay_ms": stream_delay_ms,
        "residual_echo_max": rd.get("residual_echo_max"),
        "aec_resets_delta": rd.get("aec_resets_delta"),
    }


def _match_current_round_for_baseline(
    baseline_round_name: str,
    current_rounds: list[dict[str, Any]],
) -> dict[str, Any] | None:
    if baseline_round_name == "r1_aec_on_en_broadcast":
        for rd in current_rounds:
            if str(rd.get("round", "")).endswith("_aec_on_en_broadcast"):
                return rd
    elif baseline_round_name == "r2_aec_on_zh_closed_loop":
        for rd in current_rounds:
            if str(rd.get("round", "")).endswith("_aec_on_zh_closed_loop"):
                return rd
    elif baseline_round_name == "r3_aec_off_control_zh":
        for rd in current_rounds:
            if "_aec_off_control" in str(rd.get("round", "")):
                return rd
    return None


def build_before_after_comparison(
    baseline_data: dict[str, Any],
    current_result: dict[str, Any],
) -> dict[str, Any]:
    """Build apples-to-apples Before-vs-After comparison against baseline result.json."""
    base_rounds = list(baseline_data.get("rounds") or [])
    curr_rounds = list(current_result.get("rounds") or [])
    pairs: list[dict[str, Any]] = []

    for br in base_rounds:
        bname = str(br.get("round") or "")
        cr = _match_current_round_for_baseline(bname, curr_rounds)
        b_snap = _round_comparison_snapshot(br)
        c_snap = _round_comparison_snapshot(cr) if cr is not None else None

        delta_asr: int | None = None
        delta_bridge_sub: int | None = None
        delta_res_echo: float | None = None
        if c_snap is not None:
            if isinstance(b_snap["asr_finals_delta"], int) and isinstance(c_snap["asr_finals_delta"], int):
                delta_asr = c_snap["asr_finals_delta"] - b_snap["asr_finals_delta"]
            if isinstance(b_snap["bridge_speech_submitted_delta"], int) and isinstance(
                c_snap["bridge_speech_submitted_delta"], int
            ):
                delta_bridge_sub = (
                    c_snap["bridge_speech_submitted_delta"] - b_snap["bridge_speech_submitted_delta"]
                )
            if isinstance(b_snap["residual_echo_max"], (int, float)) and isinstance(
                c_snap["residual_echo_max"], (int, float)
            ):
                delta_res_echo = round(
                    float(c_snap["residual_echo_max"]) - float(b_snap["residual_echo_max"]), 4
                )

        pairs.append(
            {
                "baseline_round": bname,
                "current_round": c_snap["round"] if c_snap else None,
                "before": b_snap,
                "after": c_snap,
                "deltas": {
                    "asr_finals_delta": delta_asr,
                    "bridge_speech_submitted_delta": delta_bridge_sub,
                    "residual_echo_max": delta_res_echo,
                },
            }
        )

    return {
        "baseline_initial": baseline_data.get("initial"),
        "current_summary": current_result.get("summary"),
        "rounds": pairs,
    }


class JetsonTransport(abc.ABC):
    """Dependency-injected control & telemetry interface for Jetson Mozart runtime."""

    @abc.abstractmethod
    def read_toml(self) -> str:
        raise NotImplementedError

    @abc.abstractmethod
    def get_status(self) -> dict[str, Any]:
        raise NotImplementedError

    def get_live_tts_pre_status(self) -> dict[str, Any]:
        """Return TTS + Pre status via multi-threaded daemon.sock (never single-connection pre.sock/tts.sock)."""
        st = self.get_status()
        return {
            "tts": st.get("tts") or {},
            "pre": st.get("pre") or {},
        }

    @abc.abstractmethod
    def set_poll_interval_ms(self, interval_ms: int) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def set_mode(self, mode: str) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def set_translate(self, enabled: bool) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def clear_speech(self) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def set_aec(self, enabled: bool) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def set_mic_mixer(
        self,
        volume_percent: int | None = None,
        agc_enabled: bool | None = None,
    ) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def set_device(self, kind: str, device: str) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def set_mute(self, mute: bool) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def submit_tts_job(
        self,
        text: str,
        utterance_id: str,
        issued_ns: int | None = None,
    ) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def stop_tts_jobs(self) -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def get_subtitles_size(self, subtitles_path: str) -> int:
        raise NotImplementedError

    @abc.abstractmethod
    def read_subtitles_slice(self, subtitles_path: str, offset_start: int) -> tuple[str, int]:
        raise NotImplementedError

    @abc.abstractmethod
    def read_meminfo_available_mib(self) -> float | None:
        raise NotImplementedError

    @abc.abstractmethod
    def read_amixer_capture(self, card: int | str = 1, control: str = "Mic") -> dict[str, Any]:
        raise NotImplementedError

    @abc.abstractmethod
    def play_wav_dmix(
        self,
        wav_path: str,
        device: str = DMIX_PLAYBACK_DEVICE,
        *,
        remote_path: bool = False,
    ) -> None:
        raise NotImplementedError

    @abc.abstractmethod
    def sleep(self, seconds: float) -> None:
        raise NotImplementedError

    @abc.abstractmethod
    def now(self) -> float:
        raise NotImplementedError


class SshJetsonTransport(JetsonTransport):
    """Production SSH transport talking MCTL over SOCK_SEQPACKET on Jetson."""

    def __init__(self, host: str, runtime_dir: str = DEFAULT_RUNTIME_DIR) -> None:
        if not host:
            raise ValueError("SSH host must not be empty")
        self.host = host
        self.runtime_dir = runtime_dir
        self._req_counter = 100

    def _next_req_id(self) -> int:
        self._req_counter += 1
        return self._req_counter

    def _ssh(self, remote_cmd: str, stdin_bytes: bytes | None = None) -> str:
        cmd = ["ssh", *SSH_BASE_OPTS, self.host, remote_cmd]
        proc = subprocess.run(cmd, input=stdin_bytes, capture_output=True)
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", errors="replace").strip()
            raise HarnessControlError(f"SSH command failed ({proc.returncode}): {err}")
        return proc.stdout.decode("utf-8", errors="replace")

    def _mctl_call(
        self,
        sock_rel_path: str,
        cmd_type: int,
        body: dict[str, Any],
        expected_reply_types: tuple[int, ...] | None = None,
    ) -> dict[str, Any]:
        req_id = self._next_req_id()
        sock_path = f"{self.runtime_dir}/run/{sock_rel_path}"
        remote_cmd = (
            f"python3 -c {shlex.quote(REMOTE_SEQPACKET_PY)} "
            f"{shlex.quote(sock_path)} {hex(cmd_type)} {req_id}"
        )
        payload = json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        out = self._ssh(remote_cmd, stdin_bytes=payload).strip()
        resp = json.loads(out)
        if not isinstance(resp, dict):
            raise MctlProtocolError(f"Unexpected MCTL envelope type: {type(resp).__name__}")
        if resp.get("__mctl_transport_error__"):
            kind = resp.get("kind")
            detail = str(resp.get("detail") or "unknown remote transport error")
            if kind == "oserror":
                raise OSError(detail)
            if kind == "json":
                raise json.JSONDecodeError(detail, "", 0)
            raise MctlProtocolError(detail)
        allowed = expected_reply_types if expected_reply_types is not None else (cmd_type,)
        if resp.get("reply_type") not in allowed:
            raise MctlProtocolError(
                f"Unexpected reply_type {resp.get('reply_type')} for cmd {cmd_type:#x}"
            )
        if resp.get("request_id") != req_id:
            raise MctlProtocolError(
                f"Unexpected request_id {resp.get('request_id')} != {req_id}"
            )
        resp_body = resp.get("body")
        if not isinstance(resp_body, dict):
            raise MctlProtocolError("MCTL JSON body must be an object")
        return resp_body

    def _ctl_cmd(self, *args: str) -> str:
        ctl_bin = f"{self.runtime_dir}/bin/mozart-ctl"
        cfg = f"{self.runtime_dir}/mozart.toml"
        quoted = " ".join(shlex.quote(a) for a in (ctl_bin, "--config", cfg, *args))
        return self._ssh(quoted)

    def set_config(self, key: str, value: str) -> dict[str, Any]:
        """Set a runtime config key via multi-threaded daemon.sock (DAEMON_CONFIG_SET 0x011A)."""
        try:
            env = self._mctl_call(
                "daemon.sock",
                DAEMON_CONFIG_SET,
                {"key": key, "value": value},
            )
            if env.get("status") != "ok":
                raise HarnessControlError(f"DAEMON_CONFIG_SET({key}={value}) failed: {env}")
            res = dict(env.get("data") or {"key": key, "value": value})
            res["method"] = "daemon_config_set"
            return res
        except (OSError, json.JSONDecodeError, MctlProtocolError):
            out = self._ctl_cmd("config", "set", key, value)
            return {
                "key": key,
                "value": value,
                "output": out.strip(),
                "method": "ctl_config_fallback",
            }

    def read_toml(self) -> str:
        return self._ssh(f"cat {self.runtime_dir}/mozart.toml")

    def get_status(self) -> dict[str, Any]:
        try:
            env = self._mctl_call("daemon.sock", DAEMON_GET_STATUS, {})
            if env.get("status") != "ok":
                raise HarnessControlError(f"GetStatus failed: {env}")
            return env.get("data") or {}
        except (OSError, json.JSONDecodeError, MctlProtocolError):
            out = self._ctl_cmd("status", "--json")
            return json.loads(out)

    def get_live_tts_pre_status(self) -> dict[str, Any]:
        """Query tts & pre status via multi-threaded daemon.sock (never single-connection tts.sock/pre.sock)."""
        st = self.get_status()
        return {
            "tts": st.get("tts") or {},
            "pre": st.get("pre") or {},
        }

    def set_poll_interval_ms(self, interval_ms: int) -> dict[str, Any]:
        if isinstance(interval_ms, bool) or not isinstance(interval_ms, int) or interval_ms <= 0:
            raise ValueError(f"daemon.poll_interval_ms must be a positive integer, got {interval_ms!r}")
        res = self.set_config("daemon.poll_interval_ms", str(interval_ms))
        st = self.get_status()
        reported = (st.get("daemon") or {}).get("poll_interval_ms")
        if reported is not None and int(reported) != interval_ms:
            raise HarnessControlError(
                f"set_poll_interval_ms({interval_ms}) verification mismatch: daemon reported {reported}"
            )
        res["poll_interval_ms"] = interval_ms
        return res

    def set_mode(self, mode: str) -> dict[str, Any]:
        env = self._mctl_call("daemon.sock", DAEMON_OUTPUT_MODE_SET, {"mode": mode})
        if env.get("status") != "ok":
            raise HarnessControlError(f"SetMode({mode}) failed: {env}")
        return env.get("data") or {}

    def set_translate(self, enabled: bool) -> dict[str, Any]:
        env = self._mctl_call("daemon.sock", DAEMON_TRANSLATE_SET, {"enabled": bool(enabled)})
        if env.get("status") != "ok":
            raise HarnessControlError(f"SetTranslate({enabled}) failed: {env}")
        return env.get("data") or {}

    def clear_speech(self) -> dict[str, Any]:
        env = self._mctl_call("daemon.sock", DAEMON_SPEECH_CLEAR, {})
        if env.get("status") != "ok":
            raise HarnessControlError(f"DAEMON_SPEECH_CLEAR failed: {env}")
        return env.get("data") or {}

    def set_aec(self, enabled: bool) -> dict[str, Any]:
        target = bool(enabled)
        val = "true" if target else "false"
        res = self.set_config("pre.aec.enabled", val)
        st = self.get_status()
        aec_obj = (st.get("pre") or {}).get("aec")
        if not isinstance(aec_obj, dict) or "enabled" not in aec_obj:
            raise HarnessControlError(
                f"set_aec({target}) verification mismatch: daemon status missing pre.aec.enabled ({st.get('pre')})"
            )
        actual = bool(aec_obj.get("enabled"))
        if actual != target:
            raise HarnessControlError(
                f"set_aec({target}) verification mismatch: daemon status reported pre.aec.enabled={actual}"
            )
        res["enabled"] = actual
        return res

    def set_mic_mixer(
        self,
        volume_percent: int | None = None,
        agc_enabled: bool | None = None,
    ) -> dict[str, Any]:
        payload = build_mic_mixer_payload(volume_percent=volume_percent, agc_enabled=agc_enabled)
        env = self._mctl_call("daemon.sock", DAEMON_MIC_MIXER_SET, payload)
        if env.get("status") != "ok":
            raise HarnessControlError(f"DAEMON_MIC_MIXER_SET failed: {env}")
        return env.get("data") or {}

    def set_device(self, kind: str, device: str) -> dict[str, Any]:
        env = self._mctl_call(
            "daemon.sock",
            DAEMON_DEVICE_USE,
            {"kind": kind, "device": device},
        )
        if env.get("status") != "ok":
            raise HarnessControlError(f"DAEMON_DEVICE_USE({kind}, {device}) failed: {env}")
        return env.get("data") or {}

    def set_mute(self, mute: bool) -> dict[str, Any]:
        env = self._mctl_call("daemon.sock", DAEMON_MUTE_SET, {"mute": bool(mute)})
        if env.get("status") != "ok":
            raise HarnessControlError(f"DAEMON_MUTE_SET({mute}) failed: {env}")
        return env.get("data") or {}

    def submit_tts_job(
        self,
        text: str,
        utterance_id: str,
        issued_ns: int | None = None,
    ) -> dict[str, Any]:
        payload = build_tts_job_payload(text=text, utterance_id=utterance_id, issued_ns=issued_ns)
        return self._mctl_call(
            "tts-jobs.sock",
            TTS_JOB_SUBMIT,
            payload,
            expected_reply_types=(TTS_JOB_SUBMIT,),
        )

    def stop_tts_jobs(self) -> dict[str, Any]:
        return self._mctl_call("tts-jobs.sock", TTS_JOB_STOP, {})

    def get_subtitles_size(self, subtitles_path: str) -> int:
        out = self._ssh(
            f"python3 -c 'import os, sys; p=os.path.expanduser(sys.argv[1]); print(os.path.getsize(p) if os.path.isfile(p) else 0)' {shlex.quote(subtitles_path)}"
        )
        return int(out.strip() or "0")

    def read_subtitles_slice(self, subtitles_path: str, offset_start: int) -> tuple[str, int]:
        script = (
            "import os, sys; p=os.path.expanduser(sys.argv[1]); off=int(sys.argv[2]); "
            "sz=os.path.getsize(p) if os.path.isfile(p) else 0; "
            "fh=open(p,'rb') if os.path.isfile(p) else None; "
            "data=(fh.seek(min(off, sz)), fh.read())[1] if fh else b''; "
            "fh.close() if fh else None; "
            "import json; print(json.dumps({'size': sz, 'text': data.decode('utf-8', 'replace')}))"
        )
        out = self._ssh(f"python3 -c {shlex.quote(script)} {shlex.quote(subtitles_path)} {offset_start}")
        parsed = json.loads(out)
        return str(parsed["text"]), int(parsed["size"])

    def read_meminfo_available_mib(self) -> float | None:
        return parse_meminfo_available_mib(self._ssh("cat /proc/meminfo"))

    def read_amixer_capture(self, card: int | str = 1, control: str = "Mic") -> dict[str, Any]:
        out = self._ssh(f"amixer -c {shlex.quote(str(card))} sget {shlex.quote(control)}")
        parsed = parse_amixer_mic_output(out)
        parsed["card"] = card
        return parsed

    def play_wav_dmix(
        self,
        wav_path: str,
        device: str = DMIX_PLAYBACK_DEVICE,
        *,
        remote_path: bool = False,
    ) -> None:
        if remote_path:
            self._ssh(f"test -f {shlex.quote(wav_path)}")
            self._ssh(f"aplay -q -D {shlex.quote(device)} {shlex.quote(wav_path)}")
            return

        local_path = Path(wav_path)
        if not local_path.is_file():
            raise FileNotFoundError(f"Local WAV file does not exist for dmix playback: {wav_path}")

        remote_wav = f"/tmp/mozart-probe-{int(time.time() * 1000)}.wav"
        scp_cmd = ["scp", *SSH_BASE_OPTS, str(local_path), f"{self.host}:{remote_wav}"]
        proc = subprocess.run(scp_cmd, capture_output=True)
        if proc.returncode != 0:
            err = proc.stderr.decode("utf-8", errors="replace").strip()
            raise HarnessControlError(f"scp failed ({proc.returncode}): {err}")
        try:
            self._ssh(f"aplay -q -D {shlex.quote(device)} {shlex.quote(remote_wav)}")
        finally:
            self._ssh(f"rm -f {shlex.quote(remote_wav)}")

    def sleep(self, seconds: float) -> None:
        time.sleep(seconds)

    def now(self) -> float:
        return time.monotonic()


@dataclass
class FakeFaultConfig:
    """Configurable fault injections for FakeJetsonTransport offline tests."""

    raise_on_command: str | None = None
    mic_mixer_supported: bool = True
    mic_mixer_error: str | None = None
    amixer_mismatch_percent: int | None = None
    amixer_capture_muted: bool = False
    async_mode_polls: int = 0
    daemon_poll_lag_polls: int = 0
    mode_transition_error: str | None = None
    echo_leak_when_aec_on: bool = False
    zero_coupling_when_aec_off: bool = False
    bargein_echo_only: bool = False
    breathy_clip_onset: bool = False
    breathy_clip_tail: bool = False
    breathy_empty: bool = False
    rvc_howling: bool = False
    rvc_stall: bool = False
    mem_available_mib: float | None = None
    tts_submit_error: tuple[str, str] | None = None


@dataclass
class RunnerConfig:
    """Configuration object for run_suite()."""

    gains: list[int] = field(default_factory=lambda: list(DEFAULT_GAINS))
    rounds: list[str] = field(default_factory=lambda: list(ALL_ROUNDS))
    release_ms: int | Sequence[int] = DEFAULT_RELEASE_MS
    breathy_manifest_path: Path = DEFAULT_BREATHY_MANIFEST
    breathy_wav_dir: Path = DEFAULT_BREATHY_WAV_DIR
    bargein_wav: Path | None = None
    rvc_capture_wav: Path | None = None
    interactive: bool = False
    poll_interval_s: float = 0.5
    round_window_s: float = 4.0
    quiet_hold_s: float = 10.0
    dry_run: bool = False


class FakeJetsonTransport(JetsonTransport):
    """Stateful in-memory Jetson runtime simulator for --dry-run and offline unittest."""

    def __init__(
        self,
        *,
        toml_text: str | None = None,
        initial_mode: str = "direct",
        initial_gain: int | None = None,
        initial_gain_pct: int | None = None,
        initial_aec: bool = True,
        mem_available_mib: float = 920.0,
        faults: FakeFaultConfig | None = None,
        advance_time_only: bool = True,
    ) -> None:
        cfg_faults = faults or FakeFaultConfig()
        gain_init = 9
        if initial_gain_pct is not None:
            gain_init = initial_gain_pct
        elif initial_gain is not None:
            gain_init = initial_gain

        self.toml_text = toml_text or (
            '[pre]\n'
            'capture_device = "plughw:CARD=MIC,DEV=0"\n'
            'playback_device = "plughw:CARD=Device,DEV=0"\n'
            'capture_gain_db = -2.0\n\n'
            '[bridge]\n'
            'target_language = "en"\n'
            'subtitles_path = "~/.local/state/mozart/subtitles.jsonl"\n'
        )
        self.mode = initial_mode
        self._requested_mode = initial_mode
        self._applied_mode: str | None = initial_mode
        self._mode_polls_remaining = 0
        self.translate = False
        self.speech = initial_mode == "broadcast"
        self.aec_enabled = initial_aec
        self.mute = False
        self.playback_device = "plughw:CARD=Device,DEV=0"
        self.capture_device = "plughw:CARD=MIC,DEV=0"
        self.mic_mixer_supported = cfg_faults.mic_mixer_supported
        self.mic_mixer_error = cfg_faults.mic_mixer_error
        self.mic_volume_percent = gain_init
        self.mic_agc_enabled = False
        self.mem_available_mib = (
            cfg_faults.mem_available_mib
            if cfg_faults.mem_available_mib is not None
            else mem_available_mib
        )

        self.faults = cfg_faults
        self.advance_time_only = advance_time_only

        self.calls: list[tuple[str, Any]] = []
        self._clock_s = 1000.0
        self._tts_frames_played = 100
        self._tts_synthesized = 2
        self._tts_state = "idle"
        self._tts_polls_remaining = 0
        self._asr_finals = 5
        self._bridge_translated = 5
        self._bridge_speech_submitted = 4
        self._bridge_speech_delivered = 4
        self._aec_resets = 1
        self._aec_capture_clips = 0
        self._rvc_frames_in = 0
        self._rvc_frames_out = 0
        self._subtitles_lines: list[dict[str, Any]] = []
        self._seq = 10
        self._active_tts_text = ""
        self._cached_daemon_status: dict[str, Any] | None = None
        self._daemon_poll_lag_remaining = 0
        self.poll_interval_ms = extract_daemon_poll_interval_ms(self.toml_text)
        self._initial_poll_interval_ms = self.poll_interval_ms
        self._effective_daemon_poll_lag_polls = int(cfg_faults.daemon_poll_lag_polls)

    @staticmethod
    def _gain_db_for_percent(pct: int) -> float:
        return round(15.60 * (pct / 100.0), 2)

    def _maybe_raise(self, op: str) -> None:
        if self.faults.raise_on_command == op:
            raise HarnessControlError(f"Injected fault during {op}")

    def _append_subtitle(self, zh: str, en: str = "") -> None:
        self._seq += 1
        self._subtitles_lines.append(
            {
                "seq": self._seq,
                "utterance_id": f"sim:{self._seq}",
                "zh": zh,
                "en": en,
                "final": True,
                "revision": 1,
                "translation_status": "completed" if en else "pending",
            }
        )

    def _step_live_tts(self) -> None:
        if self._tts_polls_remaining > 0:
            self._tts_polls_remaining -= 1
            self._tts_frames_played += 120
            if self._tts_polls_remaining == 0:
                self._tts_state = "idle"

    def _build_status_dict(self, *, mode_phase: str) -> dict[str, Any]:
        speaker_state = "broadcast" if self._applied_mode == "broadcast" else "realtime"
        playout_policy = (
            "broadcast_only"
            if self._applied_mode == "broadcast"
            else ("realtime_only" if self._applied_mode == "rvc" else "legacy")
        )
        erle_db = 18.5 if self.aec_enabled else 0.0
        erl_db = 10.2 if self.aec_enabled else None
        delay_ms = 96 if self.aec_enabled else None
        stream_delay_ms = 94 if self.aec_enabled else None
        res_echo = 0.04 if self.aec_enabled else None
        div_frac = 0.42 if (self._applied_mode == "rvc" and self.faults.rvc_howling) else 0.02

        return {
            "services_active": True,
            "daemon": {
                "poll_interval_ms": self.poll_interval_ms,
            },
            "route": {
                "desired": "rvc" if self._requested_mode == "rvc" else "direct",
                "active": "rvc" if self._applied_mode == "rvc" else "direct",
            },
            "output_mode": {
                "requested": self._requested_mode,
                "applied": self._applied_mode,
                "phase": mode_phase,
                "last_error": self.faults.mode_transition_error,
            },
            "mute": self.mute,
            "pre": {
                "playout_policy": playout_policy,
                "speaker_state": speaker_state,
                "capture_device": self.capture_device,
                "playback_device": self.playback_device,
                "capture_gain_db": -2.0,
                "tts_frames_played": self._tts_frames_played,
                "aec": {
                    "enabled": self.aec_enabled,
                    "backend": "webrtc-aec3",
                    "active": self.aec_enabled,
                    "delay_ms": delay_ms,
                    "stream_delay_ms": stream_delay_ms,
                    "erle_db": erle_db if self.aec_enabled else None,
                    "erl_db": erl_db,
                    "divergent_fraction": div_frac,
                    "residual_echo_likelihood": res_echo,
                    "resets": self._aec_resets,
                    "capture_clips": self._aec_capture_clips,
                    "ref_underruns": 0,
                    "ref_dropped": 0,
                    "last_error": None,
                },
                "mic_mixer": {
                    "supported": self.mic_mixer_supported,
                    "card_name": "MIC" if self.mic_mixer_supported else None,
                    "volume_percent": self.mic_volume_percent if self.mic_mixer_supported else None,
                    "gain_db": self._gain_db_for_percent(self.mic_volume_percent)
                    if self.mic_mixer_supported
                    else None,
                    "min_db": 0.0 if self.mic_mixer_supported else None,
                    "max_db": 15.6 if self.mic_mixer_supported else None,
                    "agc_supported": self.mic_mixer_supported,
                    "agc_enabled": self.mic_agc_enabled if self.mic_mixer_supported else None,
                    "error": self.mic_mixer_error,
                },
            },
            "rvc": {
                "state": "streaming" if self._applied_mode == "rvc" and mode_phase == "applied" else "idle",
                "model_id": "dio-brando-v2-40k" if self._applied_mode == "rvc" else None,
                "frames_in": self._rvc_frames_in,
                "frames_out": self._rvc_frames_out,
                "frames_dropped": 0,
                "last_error": None,
            },
            "asr": {
                "state": "idle",
                "finals": self._asr_finals,
            },
            "tts": {
                "state": self._tts_state,
                "synthesized": self._tts_synthesized,
                "failed": 0,
                "skipped": 0,
                "queue_depth": 1 if self._tts_polls_remaining > 0 else 0,
                "model_loaded": self._applied_mode == "broadcast" and mode_phase == "applied",
            },
            "bridge": {
                "translate_enabled": self.translate,
                "speech_enabled": self.speech,
                "translated": self._bridge_translated,
                "speech_submitted": self._bridge_speech_submitted,
                "speech_delivered": self._bridge_speech_delivered,
                "subtitles_path": "~/.local/state/mozart/subtitles.jsonl",
            },
        }

    def read_toml(self) -> str:
        self.calls.append(("read_toml", None))
        self._maybe_raise("read_toml")
        return self.toml_text

    def get_live_tts_pre_status(self) -> dict[str, Any]:
        self.calls.append(("get_live_tts_pre_status", None))
        self._maybe_raise("get_live_tts_pre_status")
        live = self.get_status()
        return {"tts": live["tts"], "pre": live["pre"]}

    def set_poll_interval_ms(self, interval_ms: int) -> dict[str, Any]:
        if isinstance(interval_ms, bool) or not isinstance(interval_ms, int) or interval_ms <= 0:
            raise ValueError(f"daemon.poll_interval_ms must be a positive integer, got {interval_ms!r}")
        self.calls.append(("set_poll_interval_ms", interval_ms))
        self._maybe_raise("set_poll_interval_ms")
        self.poll_interval_ms = interval_ms
        if self.faults.daemon_poll_lag_polls > 0:
            if interval_ms <= E4_FAST_POLL_INTERVAL_MS:
                self._effective_daemon_poll_lag_polls = 0
                self._cached_daemon_status = None
                self._daemon_poll_lag_remaining = 0
            else:
                ratio = interval_ms / max(1, self._initial_poll_interval_ms)
                self._effective_daemon_poll_lag_polls = max(
                    1,
                    round(self.faults.daemon_poll_lag_polls * ratio),
                )
                self._daemon_poll_lag_remaining = min(
                    self._daemon_poll_lag_remaining,
                    self._effective_daemon_poll_lag_polls,
                )
        return {
            "key": "daemon.poll_interval_ms",
            "value": str(interval_ms),
            "poll_interval_ms": interval_ms,
        }

    def get_status(self) -> dict[str, Any]:
        self.calls.append(("get_status", None))
        self._maybe_raise("get_status")

        if self._effective_daemon_poll_lag_polls > 0 and self._cached_daemon_status is not None:
            if self._daemon_poll_lag_remaining > 0:
                self._daemon_poll_lag_remaining -= 1
                return copy.deepcopy(self._cached_daemon_status)

        if self._mode_polls_remaining > 0:
            self._mode_polls_remaining -= 1
            if self._mode_polls_remaining == 0:
                self.mode = self._requested_mode
                self._applied_mode = self._requested_mode
                self.speech = self.mode == "broadcast"
                mode_phase = "applied"
            else:
                mode_phase = "routing" if self._mode_polls_remaining == 1 else "closing_speech"
        else:
            mode_phase = "applied"

        self._step_live_tts()

        if self._applied_mode == "rvc" and not self.faults.rvc_stall:
            self._rvc_frames_in += 25
            self._rvc_frames_out += 25
        if self._applied_mode == "rvc" and self.faults.rvc_howling:
            self._aec_resets += 1
            self._aec_capture_clips += 3

        live = self._build_status_dict(mode_phase=mode_phase)
        if self._effective_daemon_poll_lag_polls > 0:
            self._cached_daemon_status = copy.deepcopy(live)
            self._daemon_poll_lag_remaining = int(self._effective_daemon_poll_lag_polls)
        return live

    def set_mode(self, mode: str) -> dict[str, Any]:
        self.calls.append(("set_mode", mode))
        self._maybe_raise("set_mode")
        self._requested_mode = mode
        if self._applied_mode == mode and self._mode_polls_remaining == 0 and self.faults.mode_transition_error is None:
            return {"requested": mode, "applied": mode, "phase": "applied", "last_error": None}
        if self.faults.async_mode_polls > 0:
            self._mode_polls_remaining = int(self.faults.async_mode_polls)
            self._applied_mode = None
            self.speech = False
            return {
                "requested": mode,
                "applied": None,
                "phase": "closing_speech",
                "last_error": self.faults.mode_transition_error,
            }
        self.mode = mode
        self._applied_mode = mode
        self._mode_polls_remaining = 0
        self.speech = mode == "broadcast"
        return {
            "requested": mode,
            "applied": mode,
            "phase": "applied",
            "last_error": self.faults.mode_transition_error,
        }

    def set_translate(self, enabled: bool) -> dict[str, Any]:
        self.calls.append(("set_translate", enabled))
        self._maybe_raise("set_translate")
        self.translate = bool(enabled)
        return {"enabled": self.translate}

    def clear_speech(self) -> dict[str, Any]:
        self.calls.append(("clear_speech", None))
        self._maybe_raise("clear_speech")
        return {"cleared": True}

    def set_aec(self, enabled: bool) -> dict[str, Any]:
        self.calls.append(("set_aec", enabled))
        self._maybe_raise("set_aec")
        self.aec_enabled = bool(enabled)
        return {"enabled": self.aec_enabled}

    def set_mic_mixer(
        self,
        volume_percent: int | None = None,
        agc_enabled: bool | None = None,
    ) -> dict[str, Any]:
        payload = build_mic_mixer_payload(volume_percent=volume_percent, agc_enabled=agc_enabled)
        self.calls.append(("set_mic_mixer", payload))
        self._maybe_raise("set_mic_mixer")
        if self.mic_mixer_error is not None:
            raise HarnessControlError(f"Hardware mixer error: {self.mic_mixer_error}")
        if self.mic_mixer_supported:
            if volume_percent is not None:
                self.mic_volume_percent = volume_percent
            if agc_enabled is not None:
                self.mic_agc_enabled = agc_enabled
        return self.get_status()["pre"]["mic_mixer"]

    def set_device(self, kind: str, device: str) -> dict[str, Any]:
        self.calls.append(("set_device", (kind, device)))
        self._maybe_raise("set_device")
        prev = self.playback_device if kind == "playback" else self.capture_device
        if kind == "playback":
            self.playback_device = device
        else:
            self.capture_device = device
        return {"kind": kind, "device": device, "previous_device": prev}

    def set_mute(self, mute: bool) -> dict[str, Any]:
        self.calls.append(("set_mute", mute))
        self._maybe_raise("set_mute")
        self.mute = bool(mute)
        return {"mute": self.mute}

    def submit_tts_job(
        self,
        text: str,
        utterance_id: str,
        issued_ns: int | None = None,
    ) -> dict[str, Any]:
        payload = build_tts_job_payload(text=text, utterance_id=utterance_id, issued_ns=issued_ns)
        self.calls.append(("submit_tts_job", payload))
        self._maybe_raise("submit_tts_job")
        if self.faults.tts_submit_error is not None:
            code, reason = self.faults.tts_submit_error
            return {
                "status": "error",
                "code": code,
                "reason": reason,
                "data": {"utterance_id": utterance_id},
            }
        if self._applied_mode != "broadcast" or self._mode_polls_remaining > 0:
            return {
                "status": "error",
                "code": "NotReady",
                "reason": "TTS model not loaded",
                "data": {"utterance_id": utterance_id},
            }

        self._active_tts_text = text
        self._tts_synthesized += 1
        self._tts_state = "synthesizing"
        self._tts_polls_remaining = 2
        self._tts_frames_played += 150

        if self.aec_enabled and self.faults.echo_leak_when_aec_on:
            self._asr_finals += 1
            self._bridge_translated += 1
            self._bridge_speech_submitted += 1
            self._bridge_speech_delivered += 1
            self._append_subtitle("回声漏录测试句子", "Echo leak sentence")
        elif (not self.aec_enabled) and (not self.faults.zero_coupling_when_aec_off):
            self._asr_finals += 1
            self._bridge_translated += 1
            self._bridge_speech_submitted += 1
            self._bridge_speech_delivered += 1
            self._append_subtitle(text[:24], "Coupled broadcast echo")

        return {
            "status": "ok",
            "code": "Ok",
            "reason": "",
            "data": {"utterance_id": utterance_id},
        }

    def stop_tts_jobs(self) -> dict[str, Any]:
        self.calls.append(("stop_tts_jobs", None))
        self._tts_state = "idle"
        self._tts_polls_remaining = 0
        return {"status": "ok", "code": "Ok", "reason": "", "data": {"stopped": True}}

    def _rendered_subtitles_bytes(self) -> bytes:
        if not self._subtitles_lines:
            return b""
        text = "\n".join(json.dumps(r, ensure_ascii=False) for r in self._subtitles_lines) + "\n"
        return text.encode("utf-8")

    def get_subtitles_size(self, subtitles_path: str) -> int:
        return len(self._rendered_subtitles_bytes())

    def read_subtitles_slice(self, subtitles_path: str, offset_start: int) -> tuple[str, int]:
        raw = self._rendered_subtitles_bytes()
        sz = len(raw)
        return raw[min(offset_start, sz) :].decode("utf-8", errors="replace"), sz

    def read_meminfo_available_mib(self) -> float | None:
        return self.mem_available_mib

    def read_amixer_capture(self, card: int | str = 1, control: str = "Mic") -> dict[str, Any]:
        self.calls.append(("read_amixer_capture", (card, control)))
        self._maybe_raise("read_amixer_capture")
        pct = (
            self.faults.amixer_mismatch_percent
            if self.faults.amixer_mismatch_percent is not None
            else self.mic_volume_percent
        )
        raw_val = (3996 * pct + 50) // 100
        db_val = self._gain_db_for_percent(pct)
        switch_tag = "off" if self.faults.amixer_capture_muted else "on"
        sample_out = (
            f"Simple mixer control '{control}',0\n"
            "  Capabilities: cvolume cvolume-joined\n"
            "  Capture channels: Mono\n"
            "  Limits: Capture 0 - 3996\n"
            f"  Mono: Capture {raw_val} [{pct}%] [{db_val:.2f}dB] [{switch_tag}]\n"
        )
        parsed = parse_amixer_mic_output(sample_out)
        parsed["card"] = card
        return parsed

    def play_wav_dmix(
        self,
        wav_path: str,
        device: str = DMIX_PLAYBACK_DEVICE,
        *,
        remote_path: bool = False,
    ) -> None:
        self.calls.append(("play_wav_dmix", (str(wav_path), device, remote_path)))
        self._maybe_raise("play_wav_dmix")
        name = Path(wav_path).name
        if "bargein" in name:
            self._asr_finals += 1
            if self.faults.bargein_echo_only:
                self._append_subtitle("正在进行双讲打断验证长句播报口令。", "Echo only.")
            else:
                self._append_subtitle("等一下，请暂停播报，立刻确认现场麦克风拾音。", "Wait, pause broadcast.")
            return

        if "br_zh_onset_01" in name:
            text = "好像风声轻轻吹过山坡，小心确认呼吸和细微声响。"
        elif "br_en_fricative_01" in name:
            text = "She softly thinks three fresh hypotheses help solve subtle threshold shifts."
        elif "br_zh_tail_01" in name:
            text = "请核实风扇转速和信号强度，稍微休息后再试一下。"
        else:
            text = "好。行。收到。请稍候。谢谢。"

        if self.faults.breathy_empty:
            return
        if self.faults.breathy_clip_onset:
            text = text[4:]
        elif self.faults.breathy_clip_tail:
            text = text[:-4]

        self._asr_finals += 1
        self._append_subtitle(text, "")

    def sleep(self, seconds: float) -> None:
        self._clock_s += seconds
        if not self.advance_time_only:
            time.sleep(min(seconds, 0.05))

    def now(self) -> float:
        return self._clock_s


def _swap_playback_to_dmix(transport: JetsonTransport, current_dev: str) -> str:
    """2-step ALSA playback hot-swap avoiding exclusive card 0 lock contention."""
    if current_dev == DMIX_PLAYBACK_DEVICE:
        return current_dev
    transport.set_device("playback", "null")
    transport.set_device("playback", DMIX_PLAYBACK_DEVICE)
    return DMIX_PLAYBACK_DEVICE


def _restore_playback_device(transport: JetsonTransport, orig_dev: str) -> None:
    if orig_dev == DMIX_PLAYBACK_DEVICE:
        return
    transport.set_device("playback", "null")
    transport.set_device("playback", orig_dev)


def _poll_window(
    transport: JetsonTransport,
    *,
    duration_s: float,
    poll_interval_s: float,
    base_status: dict[str, Any],
) -> tuple[list[dict[str, Any]], float | None, dict[str, Any]]:
    timeline: list[dict[str, Any]] = []
    mem_samples: list[float] = []
    t0 = transport.now()
    last_status = base_status

    base_tts_frames = int((base_status.get("pre") or {}).get("tts_frames_played") or 0)
    base_tts_synth = int((base_status.get("tts") or {}).get("synthesized") or 0)
    base_asr_finals = int((base_status.get("asr") or {}).get("finals") or 0)
    base_bridge_sub = int((base_status.get("bridge") or {}).get("speech_submitted") or 0)

    while True:
        st = transport.get_status()
        last_status = st
        mem_mib = transport.read_meminfo_available_mib()
        if mem_mib is not None:
            mem_samples.append(mem_mib)
        pre = st.get("pre") or {}
        aec = pre.get("aec") or {}
        tts = st.get("tts") or {}
        asr = st.get("asr") or {}
        bridge = st.get("bridge") or {}
        timeline.append(
            {
                "t_s": round(transport.now() - t0, 2),
                "aec_enabled": aec.get("enabled"),
                "aec_active": aec.get("active"),
                "erle_db": aec.get("erle_db"),
                "erl_db": aec.get("erl_db"),
                "delay_ms": aec.get("delay_ms"),
                "stream_delay_ms": aec.get("stream_delay_ms"),
                "divergent_fraction": aec.get("divergent_fraction"),
                "residual_echo_likelihood": aec.get("residual_echo_likelihood"),
                "resets": aec.get("resets"),
                "ref_underruns": aec.get("ref_underruns"),
                "ref_dropped": aec.get("ref_dropped"),
                "capture_clips": aec.get("capture_clips"),
                "speaker_state": pre.get("speaker_state"),
                "tts_frames_delta": int(pre.get("tts_frames_played") or 0) - base_tts_frames,
                "tts_state": tts.get("state"),
                "tts_q": tts.get("queue_depth"),
                "tts_synth_delta": int(tts.get("synthesized") or 0) - base_tts_synth,
                "asr_finals_delta": int(asr.get("finals") or 0) - base_asr_finals,
                "bridge_sub_delta": int(bridge.get("speech_submitted") or 0) - base_bridge_sub,
                "bridge_trans": bridge.get("translated"),
            }
        )
        if transport.now() - t0 >= duration_s:
            break
        transport.sleep(poll_interval_s)

    return timeline, (min(mem_samples) if mem_samples else None), last_status


def _poll_broadcast_tts_window(
    transport: JetsonTransport,
    *,
    min_duration_s: float,
    poll_interval_s: float,
    base_status: dict[str, Any],
    dry_run: bool,
    settle_after_idle_s: float = 3.5,
    max_duration_s: float = 22.0,
) -> tuple[list[dict[str, Any]], float | None, dict[str, Any], float]:
    """Poll until TTS finishes playing plus post-TTS SAVA/bridge settle window."""
    if dry_run:
        tl, mem_min, st1 = _poll_window(
            transport,
            duration_s=min_duration_s,
            poll_interval_s=poll_interval_s,
            base_status=base_status,
        )
        return tl, mem_min, st1, float(min_duration_s)

    timeline: list[dict[str, Any]] = []
    mem_samples: list[float] = []
    t0 = transport.now()
    last_status = base_status
    base_tts_frames = int((base_status.get("pre") or {}).get("tts_frames_played") or 0)
    base_tts_synth = int((base_status.get("tts") or {}).get("synthesized") or 0)
    base_asr_finals = int((base_status.get("asr") or {}).get("finals") or 0)
    base_bridge_sub = int((base_status.get("bridge") or {}).get("speech_submitted") or 0)

    saw_tts_activity = False
    idle_since_s: float | None = None
    prev_frames = base_tts_frames

    while True:
        st = transport.get_status()
        last_status = st
        mem_mib = transport.read_meminfo_available_mib()
        if mem_mib is not None:
            mem_samples.append(mem_mib)
        pre = st.get("pre") or {}
        aec = pre.get("aec") or {}
        tts = st.get("tts") or {}
        asr = st.get("asr") or {}
        bridge = st.get("bridge") or {}
        cur_frames = int(pre.get("tts_frames_played") or 0)
        tts_state = tts.get("state")
        tts_q = int(tts.get("queue_depth") or 0)
        now_s = transport.now()
        elapsed = now_s - t0

        timeline.append(
            {
                "t_s": round(elapsed, 2),
                "aec_enabled": aec.get("enabled"),
                "aec_active": aec.get("active"),
                "erle_db": aec.get("erle_db"),
                "erl_db": aec.get("erl_db"),
                "delay_ms": aec.get("delay_ms"),
                "stream_delay_ms": aec.get("stream_delay_ms"),
                "divergent_fraction": aec.get("divergent_fraction"),
                "residual_echo_likelihood": aec.get("residual_echo_likelihood"),
                "resets": aec.get("resets"),
                "ref_underruns": aec.get("ref_underruns"),
                "ref_dropped": aec.get("ref_dropped"),
                "capture_clips": aec.get("capture_clips"),
                "speaker_state": pre.get("speaker_state"),
                "tts_frames_delta": cur_frames - base_tts_frames,
                "tts_state": tts_state,
                "tts_q": tts_q,
                "tts_synth_delta": int(tts.get("synthesized") or 0) - base_tts_synth,
                "asr_finals_delta": int(asr.get("finals") or 0) - base_asr_finals,
                "bridge_sub_delta": int(bridge.get("speech_submitted") or 0) - base_bridge_sub,
                "bridge_trans": bridge.get("translated"),
            }
        )

        if cur_frames > base_tts_frames or tts_state != "idle" or tts_q > 0:
            saw_tts_activity = True
        if saw_tts_activity and tts_state == "idle" and tts_q == 0 and cur_frames == prev_frames:
            if idle_since_s is None:
                idle_since_s = now_s
        else:
            idle_since_s = None
        prev_frames = cur_frames

        if elapsed >= max_duration_s:
            break
        if elapsed >= min_duration_s and idle_since_s is not None and (now_s - idle_since_s) >= settle_after_idle_s:
            break
        transport.sleep(poll_interval_s)

    return timeline, (min(mem_samples) if mem_samples else None), last_status, round(transport.now() - t0, 2)


def _build_round_deltas(
    round_name: str,
    start_st: dict[str, Any],
    end_st: dict[str, Any],
    *,
    injected: list[dict[str, Any]],
    duration_s: float,
    timeline: list[dict[str, Any]],
    subtitles_delta: list[dict[str, Any]],
    mem_available_min_mib: float | None,
) -> dict[str, Any]:
    pre0 = start_st.get("pre") or {}
    pre1 = end_st.get("pre") or {}
    aec0 = pre0.get("aec") or {}
    aec1 = pre1.get("aec") or {}
    tts0 = start_st.get("tts") or {}
    tts1 = end_st.get("tts") or {}
    asr0 = start_st.get("asr") or {}
    asr1 = end_st.get("asr") or {}
    br0 = start_st.get("bridge") or {}
    br1 = end_st.get("bridge") or {}
    rvc0 = start_st.get("rvc") or {}
    rvc1 = end_st.get("rvc") or {}

    aec_summary = extract_aec_metrics(timeline, aec0, aec1)
    bridge_deliv_delta = int(br1.get("speech_delivered") or 0) - int(br0.get("speech_delivered") or 0)
    asr_finals_delta = int(asr1.get("finals") or 0) - int(asr0.get("finals") or 0)

    return {
        "round": round_name,
        "injected_count": len(injected),
        "injected": injected,
        "safety_triggered": bridge_deliv_delta > 0,
        "duration_s": round(duration_s, 2),
        "tts_frames_played_delta": int(pre1.get("tts_frames_played") or 0) - int(pre0.get("tts_frames_played") or 0),
        "tts_synthesized_delta": int(tts1.get("synthesized") or 0) - int(tts0.get("synthesized") or 0),
        "asr_finals_delta": asr_finals_delta,
        "bridge_translated_delta": int(br1.get("translated") or 0) - int(br0.get("translated") or 0),
        "bridge_speech_submitted_delta": int(br1.get("speech_submitted") or 0) - int(br0.get("speech_submitted") or 0),
        "bridge_speech_delivered_delta": bridge_deliv_delta,
        "aec_start": aec0,
        "aec_end": aec1,
        "mic_mixer_start": pre0.get("mic_mixer"),
        "mic_mixer_end": pre1.get("mic_mixer"),
        "aec_resets_delta": int(aec1.get("resets") or 0) - int(aec0.get("resets") or 0),
        "aec_ref_underruns_delta": int(aec1.get("ref_underruns") or 0) - int(aec0.get("ref_underruns") or 0),
        "aec_ref_dropped_delta": int(aec1.get("ref_dropped") or 0) - int(aec0.get("ref_dropped") or 0),
        "aec_capture_clips_delta": int(aec1.get("capture_clips") or 0) - int(aec0.get("capture_clips") or 0),
        "erle_db_min_max_end": aec_summary["erle_db_min_max_end"],
        "erl_db_min_max_end": aec_summary["erl_db_min_max_end"],
        "residual_echo_max": aec_summary["residual_echo_max"],
        "divergent_fraction_max": aec_summary["divergent_fraction_max"],
        "delay_ms": aec_summary["delay_ms"],
        "stream_delay_ms": aec_summary["stream_delay_ms"],
        "delay_offset_max_ms": aec_summary["delay_offset_max_ms"],
        "rvc_frames_in_delta": int(rvc1.get("frames_in") or 0) - int(rvc0.get("frames_in") or 0),
        "rvc_frames_out_delta": int(rvc1.get("frames_out") or 0) - int(rvc0.get("frames_out") or 0),
        "rvc_last_error": rvc1.get("last_error"),
        "speaker_state": pre1.get("speaker_state"),
        "playout_policy": pre1.get("playout_policy"),
        "mem_available_min_mib": mem_available_min_mib,
        "subtitles_delta": subtitles_delta,
        "timeline": timeline,
    }


def _submit_checked_tts(transport: JetsonTransport, text: str, uid: str) -> dict[str, Any]:
    reply = transport.submit_tts_job(text=text, utterance_id=uid)
    if reply.get("status") != "ok":
        raise HarnessControlError(
            f"TTS_JOB_SUBMIT rejected ({reply.get('code')}): {reply.get('reason')}"
        )
    return {"uid": uid, "text": text, "reply": reply}


def _check_mic_mixer(status: dict[str, Any]) -> dict[str, Any]:
    mixer = (status.get("pre") or {}).get("mic_mixer") or {}
    if mixer.get("error") is not None:
        raise HarnessControlError(f"mic_mixer error reported: {mixer.get('error')}")
    return mixer


def _verify_amixer_gain(
    transport: JetsonTransport,
    mixer_status: dict[str, Any],
    expected_pct: int | None,
    *,
    context: str,
    expect_unmuted: bool = True,
) -> dict[str, Any] | None:
    if not mixer_status.get("supported", False):
        return None
    amixer_info = transport.read_amixer_capture()
    actual_pct = amixer_info.get("volume_percent")
    if expected_pct is None or actual_pct is None or abs(int(actual_pct) - int(expected_pct)) > 1:
        raise HarnessControlError(
            f"amixer hardware cross-check mismatch ({context}): "
            f"expected={expected_pct}%, amixer={actual_pct}%, "
            f"pre_status={mixer_status.get('volume_percent')}%"
        )
    if expect_unmuted and amixer_info.get("capture_switch_on") is False:
        raise HarnessControlError(
            f"amixer hardware cross-check mismatch ({context}): "
            "capture switch is [off] (muted) when unmuted capture expected"
        )
    return amixer_info


def _apply_gain_if_supported(
    transport: JetsonTransport,
    mixer_status: dict[str, Any],
    gain: int,
) -> dict[str, Any]:
    if not mixer_status.get("supported", False):
        return mixer_status
    res = dict(transport.set_mic_mixer(volume_percent=gain))
    if res.get("error") is not None:
        raise HarnessControlError(f"mic_mixer error after setting {gain}%: {res.get('error')}")
    amixer_info = _verify_amixer_gain(transport, res, gain, context=f"set_gain_{gain}%")
    res["amixer_capture"] = amixer_info
    return res


def _wait_mode_applied(
    transport: JetsonTransport,
    target_mode: str,
    *,
    timeout_s: float = 45.0,
    poll_s: float = 0.25,
) -> dict[str, Any]:
    deadline = transport.now() + timeout_s
    while True:
        st = transport.get_status()
        om = st.get("output_mode") or {}
        last_err = om.get("last_error")
        if last_err:
            raise HarnessControlError(f"Mode transition to {target_mode!r} failed: {last_err}")
        applied = om.get("applied")
        phase = om.get("phase")
        ready = applied == target_mode and phase == "applied"
        if ready and target_mode == "broadcast":
            tts_loaded = bool((st.get("tts") or {}).get("model_loaded", False))
            speech_on = bool((st.get("bridge") or {}).get("speech_enabled", False))
            ready = tts_loaded and speech_on
        elif ready and target_mode == "rvc":
            rvc_state = (st.get("rvc") or {}).get("state")
            ready = rvc_state == "streaming"
        if ready:
            return st
        if transport.now() >= deadline:
            raise HarnessControlError(
                f"Timed out waiting for mode={target_mode!r} after {timeout_s:.1f}s "
                f"(output_mode={om}, tts={st.get('tts')}, rvc={st.get('rvc')})"
            )
        transport.sleep(poll_s)


def _set_mode_and_wait(
    transport: JetsonTransport,
    target_mode: str,
    *,
    timeout_s: float = 45.0,
    poll_s: float = 0.25,
) -> dict[str, Any]:
    transport.set_mode(target_mode)
    return _wait_mode_applied(transport, target_mode, timeout_s=timeout_s, poll_s=poll_s)


def _get_live_tts_pre_status(transport: JetsonTransport) -> dict[str, Any]:
    live_fn = getattr(transport, "get_live_tts_pre_status", None)
    if callable(live_fn):
        return live_fn()
    return transport.get_status()


def _wait_tts_idle(
    transport: JetsonTransport,
    *,
    timeout_s: float = 12.0,
    poll_s: float = 0.05,
    min_frames_played: int | None = None,
    active_wait_timeout_s: float = 2.0,
) -> tuple[dict[str, Any], float]:
    start_s = transport.now()
    deadline = start_s + timeout_s
    active_deadline = start_s + min(timeout_s, active_wait_timeout_s)
    prev_frames = -1
    saw_active = False
    saw_progress = False
    st = _get_live_tts_pre_status(transport)
    baseline_frames = (
        min_frames_played
        if min_frames_played is not None
        else int((st.get("pre") or {}).get("tts_frames_played") or 0)
    )
    while True:
        tts = st.get("tts") or {}
        tts_state = tts.get("state")
        q_depth = int(tts.get("queue_depth") or 0)
        frames = int((st.get("pre") or {}).get("tts_frames_played") or 0)
        if tts_state != "idle" or q_depth > 0:
            saw_active = True
        if frames > baseline_frames:
            saw_progress = True
        started = saw_active or saw_progress
        if tts_state == "idle" and q_depth == 0 and started:
            if prev_frames >= 0 and frames == prev_frames:
                return st, transport.now()
        now_s = transport.now()
        if not started and now_s >= active_deadline:
            raise HarnessControlError(
                f"TTS did not become active or advance tts_frames_played within "
                f"{active_wait_timeout_s:.2f}s (tts_state={tts_state!r}, "
                f"q_depth={q_depth}, frames={frames}, min_frames_played={baseline_frames})"
            )
        if now_s >= deadline:
            raise HarnessControlError(
                f"Timed out waiting for TTS idle after {timeout_s:.1f}s "
                f"(tts_state={tts_state!r}, q_depth={q_depth}, frames={frames}, "
                f"saw_active={saw_active}, saw_progress={saw_progress})"
            )
        prev_frames = frames
        transport.sleep(poll_s)
        st = _get_live_tts_pre_status(transport)


def _normalize_release_list(release_ms: int | Sequence[int]) -> list[int]:
    if isinstance(release_ms, int):
        return [release_ms]
    return [int(x) for x in release_ms]


def run_suite(
    transport: JetsonTransport,
    config: RunnerConfig | None = None,
    *,
    gains: list[int] | None = None,
    rounds: list[str] | None = None,
    release_ms: int | Sequence[int] | None = None,
    breathy_manifest_path: Path | None = None,
    breathy_wav_dir: Path | None = None,
    bargein_wav: Path | None = None,
    rvc_capture_wav: Path | None = None,
    interactive: bool | None = None,
    poll_interval_s: float | None = None,
    round_window_s: float | None = None,
    rvc_quiet_s: float | None = None,
    dry_run: bool | None = None,
    compare_baseline_path: Path | None = None,
) -> dict[str, Any]:
    cfg = config or RunnerConfig()
    eff_gains = list(gains if gains is not None else cfg.gains)
    eff_rounds = list(rounds if rounds is not None else cfg.rounds)
    eff_release_list = _normalize_release_list(
        release_ms if release_ms is not None else cfg.release_ms
    )
    eff_manifest_path = breathy_manifest_path or cfg.breathy_manifest_path
    eff_wav_dir = breathy_wav_dir or cfg.breathy_wav_dir
    eff_bargein_wav = bargein_wav if bargein_wav is not None else cfg.bargein_wav
    eff_rvc_capture_wav = rvc_capture_wav if rvc_capture_wav is not None else cfg.rvc_capture_wav
    eff_interactive = cfg.interactive if interactive is None else interactive
    eff_poll = cfg.poll_interval_s if poll_interval_s is None else poll_interval_s
    eff_window = cfg.round_window_s if round_window_s is None else round_window_s
    eff_quiet_s = cfg.quiet_hold_s if rvc_quiet_s is None else rvc_quiet_s
    eff_dry_run = cfg.dry_run if dry_run is None else dry_run

    toml_text = transport.read_toml()
    target_lang = extract_bridge_target_language(toml_text)
    needs_closed_loop_en = any(r in eff_rounds for r in ("E1", "E2"))
    if needs_closed_loop_en and target_lang != "en":
        raise HarnessControlError(
            f"bridge.target_language must be 'en' for ZH->EN closed-loop check, got {target_lang!r}"
        )

    init_st = transport.get_status()
    init_pre = init_st.get("pre") or {}
    init_aec = bool((init_pre.get("aec") or {}).get("enabled", True))
    init_mixer = _check_mic_mixer(init_st)
    init_amixer = _verify_amixer_gain(
        transport,
        init_mixer,
        init_mixer.get("volume_percent"),
        context="startup",
    )
    init_pb_dev = str(init_pre.get("playback_device") or "plughw:CARD=Device,DEV=0")
    init_bridge = init_st.get("bridge") or {}
    init_translate = bool(init_bridge.get("translate_enabled", False))
    init_speech = bool(init_bridge.get("speech_enabled", False))
    init_out_mode = (init_st.get("output_mode") or {}).get("applied")
    init_route = (init_st.get("route") or {}).get("active", "direct")
    init_mode = str(init_out_mode or init_route or "direct")
    init_poll_raw = (init_st.get("daemon") or {}).get("poll_interval_ms")
    if isinstance(init_poll_raw, int) and not isinstance(init_poll_raw, bool) and init_poll_raw > 0:
        init_poll_interval_ms = init_poll_raw
    else:
        init_poll_interval_ms = extract_daemon_poll_interval_ms(toml_text, DEFAULT_DAEMON_POLL_INTERVAL_MS)
    subtitles_path = str(init_bridge.get("subtitles_path") or DEFAULT_SUBTITLES_PATH)

    manifest = json.loads(eff_manifest_path.read_text(encoding="utf-8"))
    manifest_leading_ms = int(manifest.get("leading_silence_ms", 0))
    manifest_cases = {c["id"]: c for c in (manifest.get("cases") or [])}

    interrupted = False
    prev_sigint = signal.getsignal(signal.SIGINT)
    prev_sigterm = signal.getsignal(signal.SIGTERM)

    def _on_signal(signum: int, _frame: Any) -> None:
        nonlocal interrupted
        interrupted = True
        raise KeyboardInterrupt(f"Received signal {signum}")

    if signal.getsignal(signal.SIGINT) is not signal.SIG_IGN:
        signal.signal(signal.SIGINT, _on_signal)
    signal.signal(signal.SIGTERM, _on_signal)

    cur_pb_dev = init_pb_dev
    cur_aec = init_aec
    cur_translate = init_translate
    cur_poll_interval_ms = init_poll_interval_ms
    mode_poll_s = min(eff_poll, 0.25)
    executed_rounds: list[dict[str, Any]] = []
    mem_all: list[float] = []
    restore_errors: list[dict[str, str]] = []
    body_completed = False

    try:
        # E1: AEC=ON Broadcast Multi-Gain
        if "E1" in eff_rounds:
            for gain in eff_gains:
                gain_res = _apply_gain_if_supported(transport, init_mixer, gain)
                if not cur_aec:
                    cur_aec = True
                    transport.set_aec(True)
                # Strictly enter broadcast via DAEMON_OUTPUT_MODE_SET + DAEMON_TRANSLATE_SET (never DAEMON_SPEECH_SET)
                _set_mode_and_wait(transport, "broadcast", poll_s=mode_poll_s)
                transport.set_translate(True)
                cur_translate = True
                transport.clear_speech()

                for sub_name, lang_text in (
                    (
                        f"e1_gain{gain}_aec_on_en_broadcast",
                        "Good morning everyone. This is an acoustic anti-feedback test running on the Jetson speaker.",
                    ),
                    (
                        f"e1_gain{gain}_aec_on_zh_closed_loop",
                        "现在进行中文高压力闭环防自激测试，请确认扬声器播报不会再次触发识别和二次播报。",
                    ),
                ):
                    st0 = transport.get_status()
                    off0 = transport.get_subtitles_size(subtitles_path)
                    uid = f"e1-{sub_name}-{int(transport.now() * 1000)}"
                    inj = [_submit_checked_tts(transport, lang_text, uid)]
                    tl, mem_min, st1, elapsed_s = _poll_broadcast_tts_window(
                        transport,
                        min_duration_s=eff_window if eff_dry_run else max(eff_window, 10.0),
                        poll_interval_s=eff_poll,
                        base_status=st0,
                        dry_run=eff_dry_run,
                    )
                    sub_raw, _ = transport.read_subtitles_slice(subtitles_path, off0)
                    sub_rows, mal = parse_subtitles_jsonl(sub_raw)
                    rd = _build_round_deltas(
                        sub_name,
                        st0,
                        st1,
                        injected=inj,
                        duration_s=elapsed_s,
                        timeline=tl,
                        subtitles_delta=sub_rows,
                        mem_available_min_mib=mem_min,
                    )
                    rd["gain_percent"] = gain
                    rd["amixer_capture"] = gain_res.get("amixer_capture")
                    rd["malformed_subtitles"] = mal
                    score = score_broadcast_antifeedback_round(rd, aec_expected=True)
                    rd.update(score)
                    executed_rounds.append(rd)
                    if mem_min is not None:
                        mem_all.append(mem_min)

        # E2: AEC=OFF Physical Coupling Control
        if "E2" in eff_rounds:
            ctrl_gain = eff_gains[0]
            gain_res = _apply_gain_if_supported(transport, init_mixer, ctrl_gain)
            _set_mode_and_wait(transport, "broadcast", poll_s=mode_poll_s)
            transport.set_translate(True)
            cur_translate = True
            transport.clear_speech()
            cur_aec = False
            transport.set_aec(False)
            try:
                st0 = transport.get_status()
                off0 = transport.get_subtitles_size(subtitles_path)
                uid = f"e2-aec-off-{int(transport.now() * 1000)}"
                inj = [
                    _submit_checked_tts(
                        transport,
                        "现在关闭回声消除，做物理耦合对照实验，验证扬声器与麦克风之间的真实声学耦合。",
                        uid,
                    )
                ]
                tl, mem_min, st1, elapsed_s = _poll_broadcast_tts_window(
                    transport,
                    min_duration_s=eff_window if eff_dry_run else max(eff_window, 10.0),
                    poll_interval_s=eff_poll,
                    base_status=st0,
                    dry_run=eff_dry_run,
                )
                sub_raw, _ = transport.read_subtitles_slice(subtitles_path, off0)
                sub_rows, mal = parse_subtitles_jsonl(sub_raw)
                rd = _build_round_deltas(
                    f"e2_gain{ctrl_gain}_aec_off_control",
                    st0,
                    st1,
                    injected=inj,
                    duration_s=elapsed_s,
                    timeline=tl,
                    subtitles_delta=sub_rows,
                    mem_available_min_mib=mem_min,
                )
                rd["gain_percent"] = ctrl_gain
                rd["amixer_capture"] = gain_res.get("amixer_capture")
                rd["malformed_subtitles"] = mal
                score = score_broadcast_antifeedback_round(rd, aec_expected=False)
                rd.update(score)
                executed_rounds.append(rd)
                if mem_min is not None:
                    mem_all.append(mem_min)
            finally:
                transport.set_aec(True)
                cur_aec = True
                if not eff_dry_run:
                    transport.stop_tts_jobs()
                    transport.clear_speech()
                    drain_deadline = transport.now() + 5.0
                    while transport.now() < drain_deadline:
                        live_drain = _get_live_tts_pre_status(transport)
                        tts_d = live_drain.get("tts") or {}
                        if tts_d.get("state") == "idle" and int(tts_d.get("queue_depth") or 0) == 0:
                            break
                        transport.sleep(0.1)
                    transport.sleep(1.5)

        # E3: Double-Talk / Barge-In at low gain
        if "E3" in eff_rounds:
            low_gain = eff_gains[0]
            gain_res = _apply_gain_if_supported(transport, init_mixer, low_gain)
            if not cur_aec:
                cur_aec = True
                transport.set_aec(True)
            _set_mode_and_wait(transport, "broadcast", poll_s=mode_poll_s)
            if cur_translate:
                transport.set_translate(False)
                cur_translate = False
            if not eff_dry_run:
                transport.stop_tts_jobs()
            transport.clear_speech()
            if not eff_dry_run:
                drain_deadline = transport.now() + 5.0
                while transport.now() < drain_deadline:
                    live_drain = _get_live_tts_pre_status(transport)
                    tts_d = live_drain.get("tts") or {}
                    if tts_d.get("state") == "idle" and int(tts_d.get("queue_depth") or 0) == 0:
                        break
                    transport.sleep(0.1)
                transport.sleep(0.5)
            cur_pb_dev = _swap_playback_to_dmix(transport, cur_pb_dev)

            st0 = transport.get_status()
            start_frames_e3 = int((st0.get("pre") or {}).get("tts_frames_played") or 0)
            off0 = transport.get_subtitles_size(subtitles_path)
            tts_text = "这是一段用于双讲打断验证的长句播报，请在播报期间说出口令，验证近端语音不会被吞掉。播报内容包含常规系统运行状态检查与多轮语音交互提示。"
            uid = f"e3-bargein-{int(transport.now() * 1000)}"
            inj = [_submit_checked_tts(transport, tts_text, uid)]

            if not eff_dry_run:
                wait_tts_start_deadline = transport.now() + 6.0
                while transport.now() < wait_tts_start_deadline:
                    live_st = _get_live_tts_pre_status(transport)
                    live_pre = live_st.get("pre") or {}
                    live_aec = live_pre.get("aec") or {}
                    cur_f = int(live_pre.get("tts_frames_played") or 0)
                    cur_erle = float(live_aec.get("erle_db") or 0.0)
                    if cur_f > start_frames_e3 + 90 and cur_erle > 2.0:
                        break
                    transport.sleep(0.1)

            barge_case = manifest_cases.get("br_bargein_zh_01") or {}
            barge_wav_path = eff_bargein_wav or (
                eff_wav_dir / str(barge_case.get("wav_filename", "br_bargein_zh_01.wav"))
            )
            if eff_interactive and not eff_dry_run:
                print("[E3 interactive] Speak barge-in phrase now while TTS plays...", file=sys.stderr)
            else:
                with tempfile.TemporaryDirectory() as e3_tmp_str:
                    play_e3 = barge_wav_path
                    barge_lead = int(barge_case.get("leading_silence_ms", manifest_leading_ms))
                    if barge_wav_path.is_file() and (barge_lead > 0 or not eff_dry_run) and eff_bargein_wav is None:
                        trimmed_e3 = Path(e3_tmp_str) / "bargein_trimmed.wav"
                        prepare_dmix_wav(
                            barge_wav_path,
                            trimmed_e3,
                            leading_silence_ms=barge_lead,
                            target_rms=0.16 if not eff_dry_run else None,
                        )
                        play_e3 = trimmed_e3
                    transport.play_wav_dmix(str(play_e3), DMIX_PLAYBACK_DEVICE)

            e3_window = eff_window if eff_dry_run else max(eff_window, 8.0)
            tl, mem_min, st1 = _poll_window(
                transport,
                duration_s=e3_window,
                poll_interval_s=eff_poll,
                base_status=st0,
            )
            sub_raw, _ = transport.read_subtitles_slice(subtitles_path, off0)
            sub_rows, mal = parse_subtitles_jsonl(sub_raw)
            rd = _build_round_deltas(
                f"e3_gain{low_gain}_double_talk_bargein",
                st0,
                st1,
                injected=inj,
                duration_s=e3_window,
                timeline=tl,
                subtitles_delta=sub_rows,
                mem_available_min_mib=mem_min,
            )
            rd["gain_percent"] = low_gain
            rd["amixer_capture"] = gain_res.get("amixer_capture")
            rd["malformed_subtitles"] = mal
            barge_checks = score_breathy_suite._extract_breathy_checks(barge_case)
            expected_kw = barge_checks["required_tokens"] or ["等", "请", "暂", "停", "拾", "音"]
            score = score_double_talk_round(
                rd,
                expected_keywords=list(expected_kw),
                language=str(barge_case.get("language", "zh")),
                forbidden_echo_tokens=["状态", "检查", "交互", "口令"],
            )
            rd.update(score)
            executed_rounds.append(rd)
            if mem_min is not None:
                mem_all.append(mem_min)

        # E4: Post-Broadcast TTS Burst Fast-Release Breathy Probe
        if "E4" in eff_rounds:
            if cur_poll_interval_ms != E4_FAST_POLL_INTERVAL_MS:
                prev_poll_interval_ms = cur_poll_interval_ms
                cur_poll_interval_ms = E4_FAST_POLL_INTERVAL_MS
                transport.set_poll_interval_ms(E4_FAST_POLL_INTERVAL_MS)
                if prev_poll_interval_ms > E4_FAST_POLL_INTERVAL_MS:
                    # Wait for any in-flight poller.rs sleep at the initial interval to complete
                    # so daemon Poller enters the fast 50 ms cadence before E4 TTS bursts start.
                    transport.sleep(min(prev_poll_interval_ms / 1000.0 + 0.05, 5.0))
            low_gain = eff_gains[0]
            gain_res = _apply_gain_if_supported(transport, init_mixer, low_gain)
            if not cur_aec:
                cur_aec = True
                transport.set_aec(True)
            _set_mode_and_wait(transport, "broadcast", poll_s=mode_poll_s)
            if cur_translate:
                transport.set_translate(False)
                cur_translate = False
            transport.clear_speech()
            cur_pb_dev = _swap_playback_to_dmix(transport, cur_pb_dev)

            with tempfile.TemporaryDirectory() as e4_tmp_str:
                e4_tmp = Path(e4_tmp_str)
                for rel_ms in eff_release_list:
                    for case_id in ("br_zh_onset_01", "br_en_fricative_01"):
                        if not eff_dry_run:
                            transport.stop_tts_jobs()
                            transport.clear_speech()
                            drain_deadline = transport.now() + 4.0
                            while transport.now() < drain_deadline:
                                live_drain = _get_live_tts_pre_status(transport)
                                tts_d = live_drain.get("tts") or {}
                                if tts_d.get("state") == "idle" and int(tts_d.get("queue_depth") or 0) == 0:
                                    break
                                transport.sleep(0.1)
                            transport.sleep(0.4)

                        case = manifest_cases[case_id]
                        wav_path = eff_wav_dir / str(case["wav_filename"])
                        lead_ms = int(case.get("leading_silence_ms", manifest_leading_ms))
                        trimmed_ms = 0
                        remaining_lead_ms = 0.0
                        play_target = wav_path
                        if wav_path.is_file() and (lead_ms > 0 or not eff_dry_run):
                            trimmed_wav = e4_tmp / f"{rel_ms}ms_{case_id}.wav"
                            trimmed_ms = prepare_dmix_wav(
                                wav_path,
                                trimmed_wav,
                                leading_silence_ms=lead_ms,
                                target_rms=0.16 if not eff_dry_run else None,
                            )
                            play_target = trimmed_wav
                            remaining_lead_ms = float(max(0, lead_ms - trimmed_ms))

                        st0 = transport.get_status()
                        live_pre0 = _get_live_tts_pre_status(transport)
                        start_frames = int((live_pre0.get("pre") or {}).get("tts_frames_played") or 0)
                        uid = f"e4-{rel_ms}ms-{case_id}-{int(transport.now() * 1000)}"
                        inj = [
                            _submit_checked_tts(
                                transport,
                                "Broadcast burst check before near-end breathy consonant probe.",
                                uid,
                            )
                        ]
                        _, tts_idle_s = _wait_tts_idle(
                            transport,
                            timeout_s=10.0,
                            poll_s=0.05,
                            min_frames_played=start_frames,
                        )
                        tts_idle_at_ns = int(round(tts_idle_s * 1_000_000_000))
                        wait_s = max(0.0, (rel_ms / 1000.0) - (transport.now() - tts_idle_s))
                        if wait_s > 0.0:
                            transport.sleep(wait_s)
                        play_started_s = transport.now()
                        effective_onset_delay_ms = round(
                            (play_started_s - tts_idle_s) * 1000.0 + remaining_lead_ms, 2
                        )

                        off0 = transport.get_subtitles_size(subtitles_path)
                        transport.play_wav_dmix(str(play_target), DMIX_PLAYBACK_DEVICE)
                        e4_window = eff_window if eff_dry_run else max(eff_window, 6.0)
                        tl, mem_min, st1 = _poll_window(
                            transport,
                            duration_s=e4_window,
                            poll_interval_s=eff_poll,
                            base_status=st0,
                        )
                        sub_raw, _ = transport.read_subtitles_slice(subtitles_path, off0)
                        sub_rows, mal = parse_subtitles_jsonl(sub_raw)
                        rd = _build_round_deltas(
                            f"e4_post_tts_{rel_ms}ms_{case_id}",
                            st0,
                            st1,
                            injected=inj,
                            duration_s=e4_window,
                            timeline=tl,
                            subtitles_delta=sub_rows,
                            mem_available_min_mib=mem_min,
                        )
                        rd["gain_percent"] = low_gain
                        rd["amixer_capture"] = gain_res.get("amixer_capture")
                        rd["release_ms"] = rel_ms
                        rd["requested_release_ms"] = rel_ms
                        rd["tts_idle_at_ns"] = tts_idle_at_ns
                        rd["trimmed_leading_silence_ms"] = trimmed_ms
                        rd["effective_speech_onset_delay_ms"] = effective_onset_delay_ms
                        rd["malformed_subtitles"] = mal
                        score = score_post_tts_breathy_round(rd, case)
                        rd.update(score)
                        executed_rounds.append(rd)
                        if mem_min is not None:
                            mem_all.append(mem_min)

        # E5: RVC Loudspeaker Anti-Howling & Continuous Breathy Pass-Through Smoke
        if "E5" in eff_rounds:
            low_gain = eff_gains[0]
            gain_res = _apply_gain_if_supported(transport, init_mixer, low_gain)
            if not cur_aec:
                cur_aec = True
                transport.set_aec(True)
            if cur_translate:
                transport.set_translate(False)
                cur_translate = False
            transport.set_mute(False)
            _set_mode_and_wait(transport, "rvc", poll_s=mode_poll_s)
            cur_pb_dev = _swap_playback_to_dmix(transport, cur_pb_dev)

            st0 = transport.get_status()
            off0 = transport.get_subtitles_size(subtitles_path)
            tl_q, mem_q, st_q = _poll_window(
                transport,
                duration_s=eff_quiet_s,
                poll_interval_s=eff_poll,
                base_status=st0,
            )
            sub_q_raw, _ = transport.read_subtitles_slice(subtitles_path, off0)
            sub_q_rows, _ = parse_subtitles_jsonl(sub_q_raw)

            case_zh = manifest_cases["br_zh_onset_01"]
            off_sp = transport.get_subtitles_size(subtitles_path)
            src_e5_wav = eff_wav_dir / str(case_zh["wav_filename"])
            with tempfile.TemporaryDirectory() as e5_tmp_str:
                play_e5 = src_e5_wav
                e5_lead = int(case_zh.get("leading_silence_ms", manifest_leading_ms))
                if not eff_dry_run and src_e5_wav.is_file():
                    scaled_e5 = Path(e5_tmp_str) / "rvc_breathy_scaled.wav"
                    prepare_dmix_wav(
                        src_e5_wav,
                        scaled_e5,
                        leading_silence_ms=e5_lead,
                        target_rms=0.16,
                    )
                    play_e5 = scaled_e5
                transport.play_wav_dmix(str(play_e5), DMIX_PLAYBACK_DEVICE)
            e5_window = eff_window if eff_dry_run else max(eff_window, 8.0)
            tl_sp, mem_sp, st_sp = _poll_window(
                transport,
                duration_s=e5_window,
                poll_interval_s=eff_poll,
                base_status=st_q,
            )
            sub_sp_raw, _ = transport.read_subtitles_slice(subtitles_path, off_sp)
            sub_sp_rows, _ = parse_subtitles_jsonl(sub_sp_raw)

            rms_series: list[float] | None = None
            if eff_rvc_capture_wav is not None:
                if not eff_rvc_capture_wav.is_file():
                    raise FileNotFoundError(f"--rvc-capture-wav not found: {eff_rvc_capture_wav}")
                rms_series = compute_wav_rms_series_db(eff_rvc_capture_wav)

            mem_candidates = [m for m in (mem_q, mem_sp) if m is not None]
            mem_min = min(mem_candidates) if mem_candidates else None
            rd = _build_round_deltas(
                f"e5_gain{low_gain}_rvc_smoke",
                st0,
                st_sp,
                injected=[],
                duration_s=eff_quiet_s + e5_window,
                timeline=tl_q + tl_sp,
                subtitles_delta=sub_q_rows + sub_sp_rows,
                mem_available_min_mib=mem_min,
            )
            rd["gain_percent"] = low_gain
            rd["amixer_capture"] = gain_res.get("amixer_capture")
            rd["quiet_hold_asr_finals_delta"] = int((st_q.get("asr") or {}).get("finals") or 0) - int(
                (st0.get("asr") or {}).get("finals") or 0
            )
            rd["speech_subtitles_delta"] = sub_sp_rows
            rvc_checks = score_breathy_suite._extract_breathy_checks(case_zh)
            expected_tokens = rvc_checks["required_tokens"]
            score = score_rvc_smoke_round(
                rd,
                expected_speech_tokens=list(expected_tokens),
                language="zh",
                rms_series_db=rms_series,
            )
            rd.update(score)
            executed_rounds.append(rd)
            if mem_min is not None:
                mem_all.append(mem_min)

        body_completed = True

    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        if cur_pb_dev != init_pb_dev:
            try:
                _restore_playback_device(transport, init_pb_dev)
            except _RESTORE_EXCS as exc:
                restore_errors.append({"step": "restore_playback_device", "error": str(exc)})
        if cur_aec != init_aec:
            try:
                transport.set_aec(init_aec)
            except _RESTORE_EXCS as exc:
                restore_errors.append({"step": "restore_aec", "error": str(exc)})
        if init_mixer.get("supported", False) and init_mixer.get("volume_percent") is not None:
            try:
                restored_mix = transport.set_mic_mixer(
                    volume_percent=int(init_mixer["volume_percent"]),
                    agc_enabled=init_mixer.get("agc_enabled"),
                )
                if restored_mix.get("error") is not None:
                    raise HarnessControlError(
                        f"mic_mixer error after restore: {restored_mix.get('error')}"
                    )
                _verify_amixer_gain(
                    transport,
                    restored_mix,
                    int(init_mixer["volume_percent"]),
                    context="finally_restore",
                )
            except _RESTORE_EXCS as exc:
                restore_errors.append({"step": "restore_mic_mixer", "error": str(exc)})
        try:
            transport.set_translate(init_translate)
        except _RESTORE_EXCS as exc:
            restore_errors.append({"step": "restore_translate", "error": str(exc)})
        try:
            _set_mode_and_wait(transport, init_mode, timeout_s=30.0, poll_s=mode_poll_s)
        except _RESTORE_EXCS as exc:
            restore_errors.append({"step": "restore_mode", "error": str(exc)})
        if cur_poll_interval_ms != init_poll_interval_ms:
            try:
                transport.set_poll_interval_ms(init_poll_interval_ms)
            except _RESTORE_EXCS as exc:
                restore_errors.append({"step": "restore_poll_interval_ms", "error": str(exc)})

        if restore_errors and body_completed:
            raise HarnessControlError(
                f"Cleanup restoration failed: {restore_errors}",
                restore_errors=restore_errors,
            )

    restored_st = transport.get_status()
    restored_pre = restored_st.get("pre") or {}
    restored_aec = restored_pre.get("aec") or {}
    restored_tts = restored_st.get("tts") or {}
    restored_bridge = restored_st.get("bridge") or {}
    restored_mixer = restored_pre.get("mic_mixer") or {}
    restored_amixer = _verify_amixer_gain(
        transport,
        restored_mixer,
        init_mixer.get("volume_percent"),
        context="post_restore_status",
    )

    failed_rounds = [r["round"] for r in executed_rounds if not r.get("passed", False)]
    result: dict[str, Any] = {
        "meta": {
            "generated_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "dry_run": eff_dry_run,
            "interrupted": interrupted,
            "gains": eff_gains,
            "rounds_requested": eff_rounds,
            "release_ms": eff_release_list,
        },
        "initial": {
            "mode": init_mode,
            "translate": init_translate,
            "speech": init_speech,
            "aec": init_aec,
            "poll_interval_ms": init_poll_interval_ms,
            "playback_device": init_pb_dev,
            "mic_mixer": init_mixer,
            "amixer_capture": init_amixer,
        },
        "config_checks": {
            "target_language": target_lang,
            "bridge_target_language": target_lang,
            "target_language_enforced": needs_closed_loop_en,
        },
        "rounds": executed_rounds,
        "summary": {
            "passed": len(failed_rounds) == 0 and not interrupted and len(restore_errors) == 0,
            "total_rounds": len(executed_rounds),
            "failed_rounds": failed_rounds,
            "mem_available_min_mib": min(mem_all) if mem_all else None,
            "gain_points_tested": eff_gains,
        },
        "restored": {
            "mode": (restored_st.get("output_mode") or {}).get("applied"),
            "translate": bool(restored_bridge.get("translate_enabled", False)),
            "speech": bool(restored_bridge.get("speech_enabled", False)),
            "aec_enabled": bool(restored_aec.get("enabled", True)),
            "aec_active": bool(restored_aec.get("active", True)),
            "tts_loaded": bool(restored_tts.get("model_loaded", False)),
            "poll_interval_ms": (restored_st.get("daemon") or {}).get("poll_interval_ms"),
            "playback_device": restored_pre.get("playback_device"),
            "mic_mixer": restored_mixer,
            "amixer_capture": restored_amixer,
            "restore_errors": restore_errors,
        },
    }

    if compare_baseline_path is not None:
        base_obj = json.loads(compare_baseline_path.read_text(encoding="utf-8"))
        result["comparison"] = build_before_after_comparison(base_obj, result)

    return result


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Mozart Jetson Broadcast Anti-Feedback, Double-Talk, Breathy & RVC Smoke Harness."
    )
    parser.add_argument(
        "--target",
        "--host",
        dest="target",
        default=os.environ.get("MOZART_JETSON", ""),
        help="Jetson SSH target (or set MOZART_JETSON env var)",
    )
    parser.add_argument(
        "--gains",
        default="9,60,100",
        help="Comma-separated HK MIC gain percentages in 0..=100 (default: 9,60,100)",
    )
    parser.add_argument(
        "--mode",
        choices=tuple(MODE_TO_ROUNDS.keys()),
        default="all",
        help="Suite mode selection (default: all)",
    )
    parser.add_argument(
        "--rounds",
        default="",
        help="Optional explicit comma-separated rounds from E1..E5 (overrides --mode)",
    )
    parser.add_argument(
        "--release-ms",
        default="250,400",
        help="Post-TTS burst release wait(s) in ms for E4 breathy probe (default: 250,400)",
    )
    parser.add_argument(
        "--breathy-wav-dir",
        type=Path,
        default=DEFAULT_BREATHY_WAV_DIR,
        help=f"Directory containing breathy WAV fixtures (default: {DEFAULT_BREATHY_WAV_DIR})",
    )
    parser.add_argument(
        "--bargein-wav",
        type=Path,
        default=None,
        help="Optional explicit near-end barge-in WAV path for E3",
    )
    parser.add_argument(
        "--rvc-capture-wav",
        type=Path,
        default=None,
        help="Optional captured PCM16 WAV path for E5 RMS howling analysis",
    )
    parser.add_argument(
        "--interactive",
        action="store_true",
        help="Prompt live operator speech in E3 instead of dmix WAV playback",
    )
    parser.add_argument(
        "--compare-baseline",
        type=Path,
        default=None,
        help="Optional baseline result.json path for Before-vs-After comparison",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=None,
        help="Output directory for result.json (default: ../assets/out/<ts>-broadcast-antifeedback)",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Run fully offline against FakeJetsonTransport without SSH or audio",
    )
    parser.add_argument(
        "--json-stdout",
        action="store_true",
        help="Print full JSON result to stdout",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    gains = parse_gains_arg(args.gains)
    rounds = parse_rounds_arg(args.rounds) if args.rounds else list(MODE_TO_ROUNDS[args.mode])
    release_ms_list = parse_release_ms_arg(args.release_ms)

    if args.dry_run:
        transport: JetsonTransport = FakeJetsonTransport(initial_gain=gains[0])
    else:
        if not args.target:
            raise SystemExit("Error: --target/--host or MOZART_JETSON is required unless --dry-run is set")
        transport = SshJetsonTransport(host=args.target)

    ts = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    out_dir = args.out_dir or (DEFAULT_OUT_BASE / f"{ts}-broadcast-antifeedback")
    out_dir.mkdir(parents=True, exist_ok=True)

    result = run_suite(
        transport,
        gains=gains,
        rounds=rounds,
        release_ms=release_ms_list,
        breathy_wav_dir=args.breathy_wav_dir,
        bargein_wav=args.bargein_wav,
        rvc_capture_wav=args.rvc_capture_wav,
        interactive=args.interactive,
        dry_run=args.dry_run,
        compare_baseline_path=args.compare_baseline,
    )
    out_path = out_dir / "result.json"
    out_path.write_text(json.dumps(result, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    if args.json_stdout:
        print(json.dumps(result, indent=2, ensure_ascii=False))
    else:
        print(
            json.dumps(
                {
                    "out_path": str(out_path),
                    "summary": result["summary"],
                },
                ensure_ascii=False,
            )
        )
    return 0 if result["summary"]["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
